//! Opt-in Bridge Pull v1 producer that answers one prompt or session-start request.
//!
//! Delivery state lives in the caller's last-delivered cookie; this module never
//! reads or writes the legacy hook ledger and performs the same work in both
//! `deliver` and `shadow` modes.

use crate::{HookFetch, Host, fetch_hook_block};
use bridge_protocol::{
    NativeAddress,
    pull::{
        PullAnswer, PullCookie, PullCookieUpdate, PullItem, PullRequestV1, PullServeError,
        PullStatus, serve_stdio,
    },
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const ITEM_CAPACITY: &str = "quota.capacity";
const ITEM_UNAVAILABLE: &str = "quota.unavailable";
const COOKIE_UNAVAILABLE: &str = "u";
const SESSION_START_EMPTY: &str = "startup";

/// Last delivery state decoded from the caller's cookie.
enum Previous {
    Absent,
    Unavailable,
    Quota(String),
}

/// Prior cookie plus whether the last delivery is still in the native context.
struct Prior {
    state: Previous,
    same_context: bool,
}

/// Closes stdin/stdout through `serve_stdio` with one answer per valid request.
pub(crate) fn serve(
    host: Host,
    socket: Option<PathBuf>,
    server_uid: Option<u32>,
) -> Result<PullStatus, PullServeError> {
    let started = Instant::now();
    serve_stdio(move |request| answer(host, socket, server_uid, started, request))
}

/// Maps the CLI host flag to its canonical native harness name.
fn harness(host: Host) -> &'static str {
    match host {
        Host::Claude => "claude-code",
        Host::Codex => "codex",
    }
}

/// Refuses requests outside the root prompt/session-start contract for one host.
fn refusal(host: Host, request: &PullRequestV1) -> Option<&'static str> {
    if !matches!(
        request.event.name.as_str(),
        "UserPromptSubmit" | "SessionStart"
    ) {
        return Some("unsupported_event");
    }
    if request.actor.role != "root" {
        return Some("not_root");
    }
    let expected = harness(host);
    if request.actor.harness != expected {
        return Some("harness_mismatch");
    }
    let Ok(address) = NativeAddress::parse(&request.actor.address) else {
        return Some("invalid_address");
    };
    if address.harness.as_str() != expected || request.actor.address != address.canonical() {
        return Some("harness_mismatch");
    }
    let Some(session) = request
        .native
        .get("session_id")
        .and_then(|value| value.as_str())
    else {
        return Some("session_mismatch");
    };
    if session != address.session {
        return Some("session_mismatch");
    }
    if let Some(event) = request.native.get("hook_event_name")
        && event.as_str() != Some(request.event.name.as_str())
    {
        return Some("event_mismatch");
    }
    None
}

/// Returns the static empty reason for session starts that leave the block to the prompt.
fn ignored_session_start(request: &PullRequestV1) -> Option<&'static str> {
    if request.event.name != "SessionStart" {
        return None;
    }
    match request
        .native
        .get("source")
        .and_then(|value| value.as_str())
    {
        Some("compact" | "clear" | "resume") => None,
        _ => Some(SESSION_START_EMPTY),
    }
}

/// Decodes only the producer's own `u` or full-digest `q:` cookie forms.
fn prior_cookie(request: &PullRequestV1) -> Option<Prior> {
    let Some(last) = request.last_delivered.as_ref() else {
        return Some(Prior {
            state: Previous::Absent,
            same_context: false,
        });
    };
    let same_context = last.same_context;
    let Some(cookie) = last.cookie.as_ref() else {
        return Some(Prior {
            state: Previous::Absent,
            same_context,
        });
    };
    let value = cookie.as_str();
    if value == COOKIE_UNAVAILABLE {
        return Some(Prior {
            state: Previous::Unavailable,
            same_context,
        });
    }
    let digest = value.strip_prefix("q:")?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some(Prior {
        state: Previous::Quota(value.to_owned()),
        same_context,
    })
}

/// Encodes the full 32-byte quota digest as the producer's cookie.
fn quota_cookie(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut cookie = String::with_capacity(2 + 64);
    cookie.push_str("q:");
    for &byte in digest {
        cookie.push(char::from(HEX[usize::from(byte >> 4)]));
        cookie.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    cookie
}

/// Builds one `ok` item reply replacing the cookie, or a safe refusal.
fn item_answer(kind: &str, text: String, cookie: &str) -> PullAnswer {
    let Ok(item) = PullItem::new(kind, text) else {
        return PullAnswer::unavailable("invalid_item");
    };
    let Ok(cookie) = PullCookie::new(cookie) else {
        return PullAnswer::unavailable("invalid_cookie");
    };
    PullAnswer::ok(vec![item], "ok").with_cookie(PullCookieUpdate::Replace(cookie))
}

/// Answers a reachable quota read with change-only delivery and full-digest state.
///
/// Refuses UTF-8 text over the request's `max_bytes` without truncating or
/// advancing the cookie.
fn reachable(block: crate::capacity::HookBlock, prior: &Prior, max_bytes: usize) -> PullAnswer {
    let crate::capacity::HookBlock { text, digest } = block;
    let cookie = quota_cookie(&digest);
    let deliver = match &prior.state {
        Previous::Absent | Previous::Unavailable => true,
        Previous::Quota(previous) => previous != &cookie || !prior.same_context,
    };
    if !deliver {
        return PullAnswer::empty("unchanged").with_cookie(PullCookieUpdate::Keep);
    }
    if text.len() > max_bytes {
        return PullAnswer::unavailable("budget_exceeded");
    }
    item_answer(ITEM_CAPACITY, text, &cookie)
}

/// Emits one outage notice and `u` only after a previously delivered quota block.
fn outage(prior: &Prior, max_bytes: usize) -> PullAnswer {
    if !matches!(prior.state, Previous::Quota(_)) {
        return PullAnswer::empty("outage_quiet").with_cookie(PullCookieUpdate::Keep);
    }
    let notice = crate::hook::unavailable_notice();
    if notice.len() > max_bytes {
        return PullAnswer::unavailable("budget_exceeded");
    }
    item_answer(ITEM_UNAVAILABLE, notice, COOKIE_UNAVAILABLE)
}

/// Validates one request and answers it within its remaining deadline budget.
///
/// The shared renderer keeps the `HOOK_DEFAULT_CHARS` ceiling and renders at
/// most `max_bytes` characters; text whose UTF-8 length still exceeds
/// `max_bytes` fails `reachable` without advancing the cookie.
fn answer(
    host: Host,
    socket: Option<PathBuf>,
    server_uid: Option<u32>,
    started: Instant,
    request: &PullRequestV1,
) -> PullAnswer {
    if let Some(code) = refusal(host, request) {
        return PullAnswer::unavailable(code);
    }
    let Some(prior) = prior_cookie(request) else {
        return PullAnswer::unavailable("invalid_cookie");
    };
    if let Some(code) = ignored_session_start(request) {
        return PullAnswer::empty(code).with_cookie(PullCookieUpdate::Keep);
    }
    let max_bytes = usize::try_from(request.max_bytes).unwrap_or(usize::MAX);
    let render_limit = crate::capacity::HOOK_DEFAULT_CHARS.min(max_bytes);
    let budget = Duration::from_millis(u64::from(request.deadline_ms));
    let fetch = match budget.checked_sub(started.elapsed()) {
        Some(remaining) if !remaining.is_zero() => {
            let deadline = tokio::time::Instant::now() + remaining;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(fetch_hook_block(
                    socket,
                    server_uid,
                    render_limit,
                    deadline,
                ))
            })
        }
        _ => HookFetch::Outage,
    };
    match fetch {
        HookFetch::Rendered(Some(block)) => reachable(block, &prior, max_bytes),
        HookFetch::Rendered(None) => PullAnswer::empty("empty").with_cookie(PullCookieUpdate::Keep),
        HookFetch::Outage => outage(&prior, max_bytes),
        HookFetch::Other => PullAnswer::unavailable("service_error"),
    }
}
