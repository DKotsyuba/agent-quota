//! Bounded local IPC authenticated by operating-system credentials. Reads are open to
//! allowed peers; ingestion, redemption requests and launcher steps have their own grants.
//! Priority, plan and label writes reach the service with the peer UID, which it checks
//! against the configured writers.
//!
//! The socket directory and service UID are trusted administration boundaries.
//! Callers must signal shutdown and await `serve`; dropping its future is not a
//! substitute for joining synchronous handlers that have already started.

use std::fs::{self, File, Metadata, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout, timeout_at};

const MAX_REQUEST: usize = 64 * 1024;
const MAX_OWNER_REQUEST: usize = 4 * 1024 * 1024;
/// Maximum sample size per filter in the scope options response.
pub(crate) const SCOPE_SAMPLE_SIZE: usize = 6;

const MAX_REPLY: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
const DEADLINE: Duration = Duration::from_secs(5);
static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

/// One protocol-v1 request; empty snapshot scope means all configured accounts.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub version: u8,
    /// `op` is accepted as an alias of this key.
    #[serde(alias = "op")]
    pub method: String,
    #[serde(default)]
    pub accounts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<Value>,
    /// Redemption target account, the account whose request a launcher claims,
    /// or the account targeted by a plan or label write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Inventory credit to redeem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_id: Option<String>,
    /// Client-chosen version-4 UUID that makes a redemption request idempotent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Executor verdict submitted by the owner-only `redeem_report`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Value>,
    /// Provider alias targeted by `priority_set` or `priority_clear`; `model`
    /// then narrows the write to that model's rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Owner factor of `priority_set`, 0.5–3.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    /// `true` for a "do not use" rule of `priority_set`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded: Option<bool>,
    /// `until_reset`, `day` or `forever`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<String>,
    /// Optional short owner note of `priority_set`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Compare-and-set priority revision of a priority write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    /// Page size of `priority_audit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Audit cursor: return entries with a smaller `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<i64>,
    /// Price in US dollars of `plan_set`, above zero with at most two decimals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_usd: Option<f64>,
    /// Billing period of `plan_set`: `month`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    /// Optional short owner note of `plan_set`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Display name of `label_set`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Authenticated peer UID, set by the server after accepting the connection.
    #[serde(skip)]
    pub peer_uid: Option<u32>,
}

/// Bounds a text field without allocating or interpreting its value.
fn bounded_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

/// Methods restricted to UIDs named by `--allow-redeem-uid`.
fn redeem_method(method: &str) -> bool {
    matches!(method, "redeem_reset_credit" | "redeem_status")
}

/// Methods restricted to the service's own UID, like `ingest`.
fn owner_method(method: &str) -> bool {
    matches!(method, "ingest" | "redeem_claim" | "redeem_report")
}

/// Methods that can change state, so a lost reply leaves the outcome unknown.
fn mutating_method(method: &str) -> bool {
    matches!(
        method,
        "ingest"
            | "redeem_reset_credit"
            | "redeem_claim"
            | "redeem_report"
            | "priority_set"
            | "priority_clear"
            | "plan_set"
            | "plan_clear"
            | "label_set"
            | "label_clear"
    )
}

/// Exactly one result or fixed safe error; clients additionally validate version.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Reply {
    Result { version: u8, result: Value },
    Error { version: u8, error: String },
}

impl Reply {
    /// Wraps an already redacted application result in protocol version one.
    pub(crate) fn ok(result: Value) -> Self {
        Self::Result { version: 1, result }
    }

    /// Rejects unrecognized messages so arbitrary diagnostics cannot reach peers.
    pub(crate) fn error(code: &str) -> Self {
        Self::Error {
            version: 1,
            error: if safe_error(code) {
                code
            } else {
                "internal_error"
            }
            .into(),
        }
    }

    /// Checks the envelope independently of application-specific result fields.
    fn valid(&self) -> bool {
        match self {
            Self::Result { version, .. } => *version == 1,
            Self::Error { version, error } => *version == 1 && safe_error(error),
        }
    }
}

/// Enumerates public protocol/domain failures without exposing their private cause.
fn safe_error(code: &str) -> bool {
    matches!(
        code,
        "invalid_request"
            | "unsupported_version"
            | "unsupported_method"
            | "unauthorized"
            | "busy"
            | "unavailable"
            | "internal_error"
            | "response_too_large"
            | "unknown_account"
            | "unknown_model"
            | "storage_error"
            | "invalid_scope"
            | "history_too_large"
            | "config_changed"
            | "invalid_observation"
            | "unsupported_source"
            | "outcome_unknown"
            | "unknown_request"
            | "request_conflict"
            | "priority_writes_disabled"
            | "unknown_provider"
            | "reset_unavailable"
    )
}

/// Validates each method's field set before application or UID-specific authorization.
fn validate_request(request: &Request) -> Result<(), &'static str> {
    if request.version != 1 {
        return Err("unsupported_version");
    }
    let no_scope = request.accounts.is_empty() && request.model.is_none();
    let unscoped = no_scope && request.observation.is_none();
    let no_credit_or_outcome = request.credit_id.is_none() && request.outcome.is_none();
    let no_redeem = no_credit_or_outcome && request.account.is_none();
    let no_priority_values = request.multiplier.is_none()
        && request.excluded.is_none()
        && request.expiry.is_none()
        && request.reason.is_none();
    let no_priority = no_priority_values && request.provider.is_none();
    let no_plan = request.price_usd.is_none() && request.period.is_none() && request.note.is_none();
    let no_write_metadata = request.request_id.is_none() && request.expected_revision.is_none();
    let no_page = request.limit.is_none() && request.before.is_none();
    let no_label = request.label.is_none();
    let plain = no_redeem && no_priority && no_plan && no_label && no_write_metadata && no_page;
    let audit = unscoped && no_redeem && no_priority && no_plan && no_label;
    let valid_page = request.limit.is_none_or(|limit| limit >= 1)
        && request.before.is_none_or(|before| before >= 1);
    let short = |text: Option<&str>| text.is_some_and(|text| bounded_text(text, 128));
    let write_metadata =
        || no_page && request.expected_revision.is_some() && short(request.request_id.as_deref());
    let model = || {
        request
            .model
            .as_deref()
            .is_none_or(|model| bounded_text(model, 256))
    };
    let valid = match request.method.as_str() {
        "status" | "scope_options" | "plan_list" | "label_list" | "priority_list" => {
            plain && unscoped
        }
        "snapshot" | "pace_snapshot" => {
            plain && request.accounts.len() <= 256 && request.observation.is_none() && model()
        }
        "capacity" | "pace_capacity" => {
            plain && request.accounts.is_empty() && request.observation.is_none() && model()
        }
        "ingest" => plain && no_scope && request.observation.is_some(),
        "redeem_reset_credit" => {
            unscoped
                && request.outcome.is_none()
                && short(request.account.as_deref())
                && short(request.credit_id.as_deref())
                && short(request.request_id.as_deref())
        }
        "redeem_status" => unscoped && no_redeem && short(request.request_id.as_deref()),
        "redeem_claim" => {
            unscoped
                && no_credit_or_outcome
                && request.request_id.is_none()
                && short(request.account.as_deref())
        }
        "redeem_report" => {
            unscoped
                && request.account.is_none()
                && request.credit_id.is_none()
                && request.request_id.is_none()
                && request.outcome.is_some()
        }
        // Unlike priority_audit, plan_audit has always ignored optional write
        // metadata; label_audit follows it.
        "plan_audit" | "label_audit" => audit && valid_page,
        "priority_audit" => audit && valid_page && no_write_metadata,
        "plan_set" | "plan_clear" => {
            unscoped
                && no_credit_or_outcome
                && no_priority
                && no_label
                && short(request.account.as_deref())
                && write_metadata()
                && if request.method == "plan_clear" {
                    no_plan
                } else {
                    request.price_usd.is_some()
                        && short(request.period.as_deref())
                        && request.note.as_ref().is_none_or(|note| note.len() <= 1024)
                }
        }
        "label_set" | "label_clear" => {
            unscoped
                && no_credit_or_outcome
                && no_priority
                && no_plan
                && short(request.account.as_deref())
                && write_metadata()
                && if request.method == "label_clear" {
                    no_label
                } else {
                    request
                        .label
                        .as_ref()
                        .is_some_and(|label| label.len() <= 1024)
                }
        }
        "priority_set" | "priority_clear" => {
            request.accounts.is_empty()
                && request.observation.is_none()
                && model()
                && no_redeem
                && no_plan
                && no_label
                && short(request.provider.as_deref())
                && write_metadata()
                && if request.method == "priority_clear" {
                    no_priority_values
                } else {
                    short(request.expiry.as_deref())
                        && (request.multiplier.is_some() || request.excluded.is_some())
                        && request
                            .reason
                            .as_ref()
                            .is_none_or(|reason| reason.len() <= 1024)
                }
        }
        _ if plain => return Err("unsupported_method"),
        _ => false,
    };
    valid.then_some(()).ok_or("invalid_request")
}

/// Retrieves the service identity without reading environment or credentials.
pub(crate) fn owner_uid() -> u32 {
    agent_mcp_fs::effective_uid()
}

/// Authorizes only the owning UID or an explicitly configured additional UID.
fn authorized(owner: u32, allowed: &[u32], peer: u32) -> bool {
    owner == peer || allowed.contains(&peer)
}

/// Serializes directly into a capped buffer, including the terminating newline.
fn encode<T: Serialize>(value: &T, limit: usize) -> Result<Vec<u8>, ()> {
    let mut output = LimitedBuffer {
        bytes: Vec::new(),
        limit: limit.saturating_sub(1),
    };
    serde_json::to_writer(&mut output, value).map_err(|_| ())?;
    output.bytes.push(b'\n');
    Ok(output.bytes)
}

/// Enforces the allocation budget while serde writes its output.
struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for LimitedBuffer {
    /// Refuses a write in full when it would exceed the frame budget.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("frame_limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// Memory-backed output has nothing to flush.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads one newline-terminated frame with a fixed allocation ceiling.
async fn read_frame(stream: &mut UnixStream, limit: usize) -> Result<Vec<u8>, ()> {
    let mut frame = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let remaining = limit.saturating_sub(frame.len());
        if remaining == 0 {
            return Err(());
        }
        let size = remaining.min(chunk.len());
        let count = stream.read(&mut chunk[..size]).await.map_err(|_| ())?;
        if count == 0 {
            return Err(());
        }
        if let Some(end) = chunk[..count].iter().position(|byte| *byte == b'\n') {
            // One request per connection; reject already-buffered pipelined data.
            if end + 1 != count {
                return Err(());
            }
            frame.extend_from_slice(&chunk[..end]);
            return Ok(frame);
        }
        frame.extend_from_slice(&chunk[..count]);
    }
}

/// Performs a bounded request and verifies both socket owner and peer against the expected UID.
/// A possible ingest write with a lost response returns outcome_unknown and is never retried.
pub(crate) async fn request(
    path: &Path,
    req: &Request,
    expected_uid: u32,
) -> Result<Reply, String> {
    validate_request(req).map_err(str::to_owned)?;
    let mutation = mutating_method(&req.method);
    let bytes = encode(
        req,
        if req.method == "ingest" {
            MAX_OWNER_REQUEST
        } else {
            MAX_REQUEST
        },
    )
    .map_err(|_| "invalid_request".to_owned())?;
    let mut may_have_effect = false;
    let result = timeout(DEADLINE, async {
        let before = fs::symlink_metadata(path).map_err(|_| "unavailable")?;
        if !before.file_type().is_socket()
            || before.mode() & 0o007 != 0
            || before.uid() != expected_uid
        {
            return Err("unavailable");
        }
        let mut stream = UnixStream::connect(path).await.map_err(|_| "unavailable")?;
        let peer = stream.peer_cred().map_err(|_| "unavailable")?;
        let after = fs::symlink_metadata(path).map_err(|_| "unavailable")?;
        if !same_inode(&before, &after) || peer.uid() != expected_uid {
            return Err("unavailable");
        }
        may_have_effect = mutation;
        let after_write = if mutation {
            "outcome_unknown"
        } else {
            "unavailable"
        };
        stream.write_all(&bytes).await.map_err(|_| after_write)?;
        let frame = read_frame(&mut stream, MAX_REPLY)
            .await
            .map_err(|_| after_write)?;
        let reply: Reply = serde_json::from_slice(&frame).map_err(|_| after_write)?;
        if !reply.valid() {
            return Err(after_write);
        }
        Ok(reply)
    })
    .await;
    match result {
        Ok(result) => result.map_err(str::to_owned),
        Err(_) if may_have_effect => Err("outcome_unknown".into()),
        Err(_) => Err("unavailable".into()),
    }
}

/// Owns a locked service endpoint; the lock file deliberately survives shutdown.
struct Endpoint {
    path: PathBuf,
    identity: Metadata,
    _lock: File,
}

impl Endpoint {
    /// Removes only this endpoint's inode, preserving replacements and other files.
    fn cleanup(&self) -> Result<(), String> {
        match fs::symlink_metadata(&self.path) {
            Ok(current)
                if same_inode(&self.identity, &current) && current.file_type().is_socket() =>
            {
                fs::remove_file(&self.path).map_err(|_| "socket_cleanup_failed".to_owned())
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("socket_cleanup_failed".into()),
        }
    }
}

impl Drop for Endpoint {
    /// Provides best-effort inode-checked cleanup on early return or unwinding.
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Matches both filesystem identity and owner, never only a pathname.
fn same_inode(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino() && left.uid() == right.uid()
}

/// Requires an existing real owner-controlled directory; never changes its mode.
/// Kept local rather than the shared `agent-mcp-fs` directory policy, which also
/// refuses a symlink in any ancestor; trusted aliases above the socket directory
/// (macOS `/var`, `/tmp`) stay accepted here.
fn directory(path: &Path, shared: bool) -> Result<Metadata, String> {
    let metadata = fs::symlink_metadata(path).map_err(|_| "unsafe_socket_directory")?;
    if !metadata.is_dir() || metadata.uid() != owner_uid() || metadata.mode() & 0o022 != 0 {
        return Err("unsafe_socket_directory".into());
    }
    if shared && metadata.mode() & 0o2010 != 0o2010 {
        return Err("shared_socket_directory_requires_setgid_and_group_execute".into());
    }
    Ok(metadata)
}

/// Opens a stable no-follow owner-private regular lock and refuses concurrent owners.
fn lock_endpoint(path: &Path) -> Result<File, String> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    let path = PathBuf::from(name);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| "unsafe_socket_lock")?;
    let opened = file.metadata().map_err(|_| "unsafe_socket_lock")?;
    let named = fs::symlink_metadata(&path).map_err(|_| "unsafe_socket_lock")?;
    if !opened.is_file()
        || opened.uid() != owner_uid()
        || opened.mode() & 0o077 != 0
        || opened.nlink() != 1
        || !same_inode(&opened, &named)
    {
        return Err("unsafe_socket_lock".into());
    }
    file.try_lock_exclusive()
        .map_err(|_| "socket_already_owned")?;
    Ok(file)
}

/// Removes a same-owner socket only after a positive connection-refused result.
async fn remove_stale(path: &Path) -> Result<(), String> {
    let old = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("unsafe_socket_path".into()),
    };
    if !old.file_type().is_socket() || old.uid() != owner_uid() {
        return Err("unsafe_socket_path".into());
    }
    match timeout(DEADLINE, UnixStream::connect(path)).await {
        Ok(Err(error)) if error.raw_os_error() == Some(libc::ECONNREFUSED) => {}
        _ => return Err("socket_already_active".into()),
    }
    let current = fs::symlink_metadata(path).map_err(|_| "socket_changed")?;
    if !same_inode(&old, &current) || !current.file_type().is_socket() {
        return Err("socket_changed".into());
    }
    fs::remove_file(path).map_err(|_| "socket_cleanup_failed".into())
}

/// Temporary owner-only bind directory prevents publication with permissive mode.
struct Staging {
    path: PathBuf,
}

impl Staging {
    /// Allocates a private sibling directory without replacing existing entries.
    fn new(parent: &Path) -> Result<Self, String> {
        for _ in 0..32 {
            let name = format!(".q{:x}", NEXT_STAGE.fetch_add(1, Ordering::Relaxed));
            let path = parent.join(name);
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("socket_bind_failed".into()),
            }
        }
        Err("socket_bind_failed".into())
    }
}

impl Drop for Staging {
    /// Removes only the private staging entry and empty directory, never recursively.
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path.join("s"));
        let _ = fs::remove_dir(&self.path);
    }
}

/// Publishes a fully permissioned socket without overwriting any competing entry.
/// Both parents are opened once and the exclusive rename of `agent-mcp-fs` is issued
/// relative to them, so a later rename of a parent cannot redirect the publication.
/// The parents keep the trust they had before: an opened ancestor may be an alias.
pub(crate) fn publish(source: &Path, destination: &Path) -> Result<(), String> {
    // One fixed code for every failure, an occupied destination and an unsupported
    // host included; the syscall detail never reaches a caller.
    let failure = || Err("socket_publish_failed".to_owned());
    let (Some(source_name), Some(destination_name)) = (source.file_name(), destination.file_name())
    else {
        return failure();
    };
    let (Some(source_parent), Some(destination_parent)) = (source.parent(), destination.parent())
    else {
        return failure();
    };
    let (Ok(source_dir), Ok(destination_dir)) =
        (File::open(source_parent), File::open(destination_parent))
    else {
        return failure();
    };
    agent_mcp_fs::rename_noreplace_at(&source_dir, source_name, &destination_dir, destination_name)
        .map_err(|_| "socket_publish_failed".to_owned())
}

/// Acquires ownership, recovers a stale socket and publishes the protected endpoint.
async fn bind(path: &Path, shared: bool) -> Result<(UnixListener, Endpoint), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or("unsafe_socket_directory")?;
    let parent_identity = directory(parent, shared)?;
    let lock = lock_endpoint(path)?;
    remove_stale(path).await?;
    let stage = Staging::new(parent)?;
    let temporary = stage.path.join("s");
    let listener = UnixListener::bind(&temporary).map_err(|_| "socket_bind_failed")?;
    fs::set_permissions(
        &temporary,
        fs::Permissions::from_mode(if shared { 0o660 } else { 0o600 }),
    )
    .map_err(|_| "socket_permissions_failed")?;
    let identity = fs::symlink_metadata(&temporary).map_err(|_| "socket_bind_failed")?;
    if identity.uid() != owner_uid() || (shared && identity.gid() != parent_identity.gid()) {
        return Err("socket_permissions_failed".into());
    }
    let current_parent = directory(parent, shared)?;
    if !same_inode(&parent_identity, &current_parent) {
        return Err("socket_directory_changed".into());
    }
    publish(&temporary, path)?;
    Ok((
        listener,
        Endpoint {
            path: path.into(),
            identity,
            _lock: lock,
        },
    ))
}

/// Handles one authorized read; synchronous work remains joined even after timeout.
async fn connection<F>(
    mut stream: UnixStream,
    handler: Arc<F>,
    mut stop: watch::Receiver<bool>,
    peer_uid: u32,
    is_owner: bool,
    may_redeem: bool,
) -> Result<(), &'static str>
where
    F: Fn(Request) -> Reply + Send + Sync + 'static,
{
    let deadline = Instant::now() + DEADLINE;
    let frame = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        result = timeout_at(deadline, read_frame(&mut stream, if is_owner { MAX_OWNER_REQUEST } else { MAX_REQUEST })) => result,
    };
    let reply = match frame {
        Ok(Ok(frame)) => match serde_json::from_slice::<Request>(&frame) {
            Ok(request)
                if request.method != "ingest" && frame.len().saturating_add(1) > MAX_REQUEST =>
            {
                Reply::error("invalid_request")
            }
            Ok(mut request) => match validate_request(&request) {
                Ok(()) if owner_method(&request.method) && !is_owner => {
                    Reply::error("unauthorized")
                }
                Ok(()) if redeem_method(&request.method) && !may_redeem => {
                    Reply::error("unauthorized")
                }
                Ok(()) => {
                    if Instant::now() >= deadline || *stop.borrow() {
                        return Ok(());
                    }
                    request.peer_uid = Some(peer_uid);
                    // Keep this handle until actual completion; a started blocking
                    // closure cannot be cancelled by a Tokio deadline or abort.
                    tokio::task::spawn_blocking(move || handler(request))
                        .await
                        .map_err(|_| "ipc_handler_failed")?
                }
                Err(code) => Reply::error(code),
            },
            Err(_) => Reply::error("invalid_request"),
        },
        Ok(Err(())) => Reply::error("invalid_request"),
        Err(_) => return Ok(()),
    };
    if *stop.borrow() {
        return Ok(());
    }
    let reply = if reply.valid() {
        reply
    } else {
        Reply::error("internal_error")
    };
    let bytes = encode(&reply, MAX_REPLY)
        .or_else(|_| encode(&Reply::error("response_too_large"), MAX_REPLY))
        .map_err(|_| "ipc_encode_failed")?;
    tokio::select! {
        biased;
        _ = stop.changed() => {},
        _ = timeout_at(deadline, stream.write_all(&bytes)) => {},
    }
    Ok(())
}

/// Serves owner/allowlisted peers, with at most 32 connections and five-second I/O.
/// The read-only handler must bound its own synchronous work. Shutdown stops
/// admission, closes idle connections, and joins every started handler before
/// removing this socket inode. Keep awaiting this future after signaling shutdown.
#[cfg(test)]
pub(crate) async fn serve<F, S>(
    path: &Path,
    allowed_uids: Vec<u32>,
    handler: F,
    shutdown: S,
) -> Result<(), String>
where
    F: Fn(Request) -> Reply + Send + Sync + 'static,
    S: Future<Output = ()> + Send,
{
    serve_inner(path, allowed_uids, Vec::new(), handler, shutdown, None).await
}

/// Serves reads and reports readiness only after the owned socket is published.
/// `redeem_uids` may additionally request and read reset-credit redemptions; they
/// still need the owner UID or an `allowed_uids` entry to connect at all.
pub(crate) async fn serve_ready<F, S>(
    path: &Path,
    allowed_uids: Vec<u32>,
    redeem_uids: Vec<u32>,
    handler: F,
    shutdown: S,
    ready: oneshot::Sender<()>,
) -> Result<(), String>
where
    F: Fn(Request) -> Reply + Send + Sync + 'static,
    S: Future<Output = ()> + Send,
{
    serve_inner(
        path,
        allowed_uids,
        redeem_uids,
        handler,
        shutdown,
        Some(ready),
    )
    .await
}

/// Owns the listener and every accepted handler until cooperative shutdown.
async fn serve_inner<F, S>(
    path: &Path,
    allowed_uids: Vec<u32>,
    redeem_uids: Vec<u32>,
    handler: F,
    shutdown: S,
    ready: Option<oneshot::Sender<()>>,
) -> Result<(), String>
where
    F: Fn(Request) -> Reply + Send + Sync + 'static,
    S: Future<Output = ()> + Send,
{
    let (listener, endpoint) = bind(path, !allowed_uids.is_empty()).await?;
    if ready.is_some_and(|sender| sender.send(()).is_err()) {
        endpoint.cleanup()?;
        return Err("startup_cancelled".into());
    }
    let handler = Arc::new(handler);
    let (stop, stop_rx) = watch::channel(false);
    let mut connections = JoinSet::new();
    let mut failure = None;
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            outcome = connections.join_next(), if !connections.is_empty() => {
                match outcome {
                    Some(Ok(Ok(()))) => {},
                    _ => { failure = Some("ipc_handler_failed".to_owned()); break; },
                }
            },
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(_) => { failure = Some("socket_accept_failed".to_owned()); break; },
                };
                // Unauthorized and excess peers are closed without parsing their
                // input or spawning additional tasks, keeping admission bounded.
                let peer = match stream.peer_cred() { Ok(peer) => peer, Err(_) => continue };
                if connections.len() >= MAX_CONNECTIONS || !authorized(owner_uid(), &allowed_uids, peer.uid()) {
                    continue;
                }
                connections.spawn(connection(stream, Arc::clone(&handler), stop_rx.clone(), peer.uid(), peer.uid() == owner_uid(), redeem_uids.contains(&peer.uid())));
            },
        }
    }
    drop(listener);
    let _ = stop.send(true);
    while let Some(outcome) = connections.join_next().await {
        if !matches!(outcome, Ok(Ok(()))) {
            failure = Some("ipc_handler_failed".into());
        }
    }
    endpoint.cleanup()?;
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    /// Gives socket fixtures a short private path beneath the prepared TMPDIR.
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("i")
            .tempdir()
            .expect("fixture directory");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .expect("fixture permissions");
        dir
    }

    /// Versioned request and error examples remain accepted by the wire contract.
    #[test]
    fn version_one_wire_fixtures_match() {
        let request_value: Value =
            serde_json::from_str(include_str!("../tests/fixtures/snapshot-request-v1.json"))
                .expect("request fixture");
        let parsed: Request =
            serde_json::from_value(request_value.clone()).expect("request contract");
        assert!(validate_request(&parsed).is_ok());
        assert_eq!(
            serde_json::to_value(parsed).expect("request JSON"),
            request_value
        );
        let error_value: Value =
            serde_json::from_str(include_str!("../tests/fixtures/unknown-account-v1.json"))
                .expect("error fixture");
        assert_eq!(
            serde_json::to_value(Reply::error("unknown_account")).expect("error JSON"),
            error_value
        );
    }

    /// Waits for a real connection, with an outer bound for failed server startup.
    async fn ready(path: &Path) {
        timeout(Duration::from_secs(2), async {
            loop {
                if UnixStream::connect(path).await.is_ok() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("server readiness");
    }

    /// Starts an isolated owner-only server and returns its cooperative stop handle.
    async fn start<F>(
        path: &Path,
        handler: F,
    ) -> (oneshot::Sender<()>, JoinHandle<Result<(), String>>)
    where
        F: Fn(Request) -> Reply + Send + Sync + 'static,
    {
        let (stop, stopped) = oneshot::channel();
        let owned_path = path.to_owned();
        let handle = tokio::spawn(async move {
            serve(&owned_path, vec![], handler, async {
                let _ = stopped.await;
            })
            .await
        });
        ready(path).await;
        (stop, handle)
    }

    /// Exchanges raw bytes to exercise framing before request validation.
    async fn raw(path: &Path, bytes: &[u8]) -> Value {
        timeout(Duration::from_secs(2), async {
            let mut stream = UnixStream::connect(path).await.expect("fixture connect");
            stream.write_all(bytes).await.expect("fixture request");
            let frame = read_frame(&mut stream, MAX_REPLY)
                .await
                .expect("fixture response");
            serde_json::from_slice(&frame).expect("response JSON")
        })
        .await
        .expect("bounded exchange")
    }

    #[tokio::test]
    async fn scoped_snapshot_and_status_roundtrip() {
        let dir = fixture();
        let path = dir.path().join("s");
        let (stop, server) = start(&path, |req| {
            Reply::ok(serde_json::json!({
                "method": req.method, "scope": req.accounts
            }))
        })
        .await;
        for (method, accounts) in [
            ("status", vec![]),
            ("snapshot", vec!["acct-a".into()]),
            ("snapshot", vec![]),
            ("capacity", vec![]),
            ("pace_snapshot", vec!["acct-a".into()]),
            ("pace_capacity", vec![]),
        ] {
            let reply = request(
                &path,
                &Request {
                    version: 1,
                    method: method.into(),
                    accounts: accounts.clone(),
                    model: None,
                    observation: None,
                    ..Default::default()
                },
                owner_uid(),
            )
            .await
            .expect("valid read");
            assert_eq!(
                serde_json::to_value(reply).expect("JSON"),
                serde_json::json!({
                    "version": 1, "result": { "method": method, "scope": accounts }
                })
            );
        }
        let wrong_uid = owner_uid().wrapping_add(1);
        let req = Request {
            version: 1,
            method: "status".into(),
            accounts: vec![],
            model: None,
            observation: None,
            ..Default::default()
        };
        assert!(request(&path, &req, wrong_uid).await.is_err());
        assert_eq!(
            fs::metadata(&path).expect("socket metadata").mode() & 0o777,
            0o600
        );
        stop.send(()).expect("shutdown signal");
        server.await.expect("server task").expect("clean shutdown");
        assert!(!path.exists());
        assert!(dir.path().join("s.lock").is_file());
        assert_eq!(fs::read_dir(dir.path()).expect("directory").count(), 1);
    }

    /// Priority methods reach the handler with the peer UID; their field sets are exact.
    #[tokio::test]
    async fn priority_requests_carry_peer_uid_and_exact_fields() {
        let id = "11111111-1111-4111-8111-111111111111";
        let (mut client, server) = UnixStream::pair().expect("socket pair");
        let handler = Arc::new(|request: Request| {
            Reply::ok(serde_json::json!({"method":request.method,"peer":request.peer_uid}))
        });
        let (_stop, receiver) = watch::channel(false);
        let task = tokio::spawn(connection(server, handler, receiver, 4242, false, false));
        let set = serde_json::json!({"version":1,"method":"priority_set","provider":"glm",
            "multiplier":2.0,"expiry":"day","reason":"burn","expected_revision":3,"request_id":id});
        client
            .write_all(format!("{set}\n").as_bytes())
            .await
            .expect("write");
        let frame = read_frame(&mut client, MAX_REPLY).await.expect("reply");
        let reply: Value = serde_json::from_slice(&frame).expect("reply JSON");
        assert_eq!(
            reply["result"],
            serde_json::json!({"method":"priority_set","peer":4242})
        );
        task.await.expect("joined").expect("clean connection");
        assert!(mutating_method("priority_set") && mutating_method("priority_clear"));
        for good in [
            serde_json::json!({"version":1,"method":"priority_list"}),
            serde_json::json!({"version":1,"method":"priority_audit","limit":10,"before":5}),
            serde_json::json!({"version":1,"method":"priority_set","provider":"glm","excluded":true,
                "expiry":"forever","expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"priority_clear","provider":"glm",
                "expected_revision":0,"request_id":id}),
        ] {
            let request: Request = serde_json::from_value(good).expect("request shape");
            assert_eq!(validate_request(&request), Ok(()));
        }
        for bad in [
            serde_json::json!({"version":1,"method":"priority_list","provider":"glm"}),
            serde_json::json!({"version":1,"method":"priority_audit","limit":0}),
            serde_json::json!({"version":1,"method":"priority_audit","request_id":id}),
            serde_json::json!({"version":1,"method":"priority_set","provider":"glm","multiplier":2.0,
                "expiry":"day","request_id":id}),
            serde_json::json!({"version":1,"method":"priority_set","provider":"glm",
                "expiry":"day","expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"priority_clear","provider":"glm","expiry":"day",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"snapshot","provider":"glm"}),
        ] {
            let request: Request = serde_json::from_value(bad).expect("request shape");
            assert_eq!(validate_request(&request), Err("invalid_request"));
        }
        // The server-set UID cannot be supplied by a client.
        assert!(
            serde_json::from_value::<Request>(
                serde_json::json!({"version":1,"method":"priority_list","peer_uid":0})
            )
            .is_err()
        );
    }

    /// `model` is accepted by priority writes only, and label methods take
    /// exactly the plan fields with `label` as the value.
    #[test]
    fn model_rule_and_label_field_sets_are_exact() {
        let id = "11111111-1111-4111-8111-111111111111";
        let check = |value: Value| {
            let request: Request = serde_json::from_value(value).expect("request shape");
            validate_request(&request)
        };
        assert!(mutating_method("label_set") && mutating_method("label_clear"));
        for good in [
            serde_json::json!({"version":1,"method":"priority_set","provider":"glm","model":"m",
                "excluded":true,"expiry":"day","expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"priority_clear","provider":"glm","model":"m",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"label_list"}),
            serde_json::json!({"version":1,"method":"label_audit","limit":10,"before":5}),
            serde_json::json!({"version":1,"method":"label_set","account":"a","label":"A",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"label_clear","account":"a",
                "expected_revision":0,"request_id":id}),
        ] {
            assert_eq!(check(good.clone()), Ok(()), "{good}");
        }
        for bad in [
            serde_json::json!({"version":1,"method":"priority_list","model":"m"}),
            serde_json::json!({"version":1,"method":"priority_clear","provider":"glm","model":"",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"priority_clear","provider":"glm","label":"A",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"plan_clear","account":"a","label":"A",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"snapshot","label":"A"}),
            serde_json::json!({"version":1,"method":"label_list","account":"a"}),
            serde_json::json!({"version":1,"method":"label_audit","label":"A"}),
            serde_json::json!({"version":1,"method":"label_set","account":"a",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"label_clear","account":"a","label":"A",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"label_set","account":"a","label":"A",
                "note":"n","expected_revision":0,"request_id":id}),
        ] {
            assert_eq!(check(bad.clone()), Err("invalid_request"), "{bad}");
        }
    }

    /// Plan methods reach the handler with the peer UID; their field sets are exact.
    #[tokio::test]
    async fn plan_requests_carry_peer_uid_and_exact_fields() {
        let id = "11111111-1111-4111-8111-111111111111";
        let (mut client, server) = UnixStream::pair().expect("socket pair");
        let handler = Arc::new(|request: Request| {
            Reply::ok(serde_json::json!({"method":request.method,"peer":request.peer_uid}))
        });
        let (_stop, receiver) = watch::channel(false);
        let task = tokio::spawn(connection(server, handler, receiver, 4242, false, false));
        let set = serde_json::json!({"version":1,"method":"plan_set","account":"acct-a",
            "price_usd":20.0,"period":"month","note":"Max","expected_revision":0,"request_id":id});
        client
            .write_all(format!("{set}\n").as_bytes())
            .await
            .expect("write");
        let frame = read_frame(&mut client, MAX_REPLY).await.expect("reply");
        let reply: Value = serde_json::from_slice(&frame).expect("reply JSON");
        assert_eq!(
            reply["result"],
            serde_json::json!({"method":"plan_set","peer":4242})
        );
        task.await.expect("joined").expect("clean connection");
        assert!(mutating_method("plan_set") && mutating_method("plan_clear"));
        for good in [
            serde_json::json!({"version":1,"method":"plan_list"}),
            serde_json::json!({"version":1,"method":"plan_audit","limit":10,"before":5}),
            serde_json::json!({"version":1,"method":"plan_audit","request_id":id,"expected_revision":0}),
            serde_json::json!({"version":1,"method":"plan_set","account":"acct-a","price_usd":20.0,
                "period":"month","expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"plan_clear","account":"acct-a",
                "expected_revision":0,"request_id":id}),
        ] {
            let request: Request = serde_json::from_value(good).expect("request shape");
            assert_eq!(validate_request(&request), Ok(()));
        }
        for bad in [
            serde_json::json!({"version":1,"method":"plan_list","account":"acct-a"}),
            serde_json::json!({"version":1,"method":"plan_audit","price_usd":20.0}),
            serde_json::json!({"version":1,"method":"plan_audit","limit":0}),
            serde_json::json!({"version":1,"method":"plan_set","account":"acct-a","period":"month",
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"plan_set","account":"acct-a","price_usd":20.0,
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"plan_clear","account":"acct-a","price_usd":20.0,
                "expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"plan_set","account":"acct-a","price_usd":20.0,
                "period":"month","provider":"glm","expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"priority_set","account":"acct-a","provider":"glm",
                "excluded":true,"expiry":"day","expected_revision":0,"request_id":id}),
            serde_json::json!({"version":1,"method":"snapshot","price_usd":20.0}),
        ] {
            let request: Request = serde_json::from_value(bad).expect("request shape");
            assert_eq!(validate_request(&request), Err("invalid_request"));
        }
    }

    /// Redemption methods need their own grant; launcher methods need the owner UID.
    /// Being the owner or an allowlisted reader is not enough for either the other way.
    #[tokio::test]
    async fn redemption_methods_are_authorized_separately() {
        let id = "11111111-1111-4111-8111-111111111111";
        let request = |method: &str| match method {
            "redeem_reset_credit" => serde_json::json!({"version":1,"method":method,
                "account":"a","credit_id":"c","request_id":id}),
            "redeem_status" => serde_json::json!({"version":1,"op":method,"request_id":id}),
            "redeem_claim" => serde_json::json!({"version":1,"method":method,"account":"a"}),
            _ => serde_json::json!({"version":1,"method":method,"outcome":{}}),
        };
        for (method, is_owner, may_redeem, allowed) in [
            ("redeem_reset_credit", true, false, false),
            ("redeem_reset_credit", false, true, true),
            ("redeem_status", true, false, false),
            ("redeem_status", false, true, true),
            ("redeem_claim", false, true, false),
            ("redeem_claim", true, false, true),
            ("redeem_report", false, true, false),
            ("redeem_report", true, false, true),
        ] {
            let (mut client, server) = UnixStream::pair().expect("socket pair");
            let handler = Arc::new(|request: Request| Reply::ok(Value::String(request.method)));
            let (_stop, receiver) = watch::channel(false);
            let task = tokio::spawn(connection(
                server, handler, receiver, 0, is_owner, may_redeem,
            ));
            client
                .write_all(format!("{}\n", request(method)).as_bytes())
                .await
                .expect("write");
            let frame = read_frame(&mut client, MAX_REPLY).await.expect("reply");
            let reply: Value = serde_json::from_slice(&frame).expect("reply JSON");
            if allowed {
                assert_eq!(reply["result"], method, "{method}");
            } else {
                assert_eq!(reply["error"], "unauthorized", "{method}");
            }
            task.await.expect("joined").expect("clean connection");
        }
        // Redemption historically ignores fields owned by the priority and plan methods.
        let compatible: Request = serde_json::from_value(serde_json::json!({
            "version":1,"method":"redeem_claim","account":"a","provider":"ignored","price_usd":20.0
        }))
        .expect("request shape");
        assert_eq!(validate_request(&compatible), Ok(()));
        // Read scope and redemption fields remain mutually exclusive.
        for bad in [
            serde_json::json!({"version":1,"method":"snapshot","account":"a"}),
            serde_json::json!({"version":1,"method":"redeem_status","request_id":id,"accounts":["a"]}),
            serde_json::json!({"version":1,"method":"redeem_reset_credit","account":"a","request_id":id}),
            serde_json::json!({"version":1,"method":"redeem_claim","account":""}),
            serde_json::json!({"version":1,"method":"redeem_report"}),
        ] {
            let request: Request = serde_json::from_value(bad).expect("request shape");
            assert_eq!(validate_request(&request), Err("invalid_request"));
        }
    }

    /// An authorized reader UID cannot invoke the owner-only ingestion path.
    #[tokio::test]
    async fn non_owner_ingestion_never_reaches_handler() {
        let (mut client, server) = UnixStream::pair().expect("socket pair");
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&called);
        let handler = Arc::new(move |_: Request| {
            observed.store(true, Ordering::SeqCst);
            Reply::ok(Value::Null)
        });
        let (_stop, receiver) = watch::channel(false);
        let task = tokio::spawn(connection(server, handler, receiver, 0, false, false));
        let req = Request {
            version: 1,
            method: "ingest".into(),
            accounts: vec![],
            model: None,
            observation: Some(serde_json::json!({"version":1})),
            ..Default::default()
        };
        client
            .write_all(&encode(&req, MAX_REQUEST).expect("request"))
            .await
            .expect("write");
        let frame = read_frame(&mut client, MAX_REPLY).await.expect("reply");
        let reply: Value = serde_json::from_slice(&frame).expect("reply JSON");
        assert_eq!(reply["error"], "unauthorized");
        assert!(!called.load(Ordering::SeqCst));
        task.await
            .expect("connection joined")
            .expect("connection result");
    }

    /// A lost ingestion acknowledgement is unknown and is never replayed automatically.
    #[tokio::test]
    async fn lost_ingestion_reply_is_unknown() {
        let dir = fixture();
        let path = dir.path().join("s");
        let listener = UnixListener::bind(&path).expect("listener");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("private socket");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("one request");
            let _ = read_frame(&mut stream, MAX_OWNER_REQUEST)
                .await
                .expect("ingest frame");
        });
        let req = Request {
            version: 1,
            method: "ingest".into(),
            accounts: vec![],
            model: None,
            observation: Some(serde_json::json!({"version":1})),
            ..Default::default()
        };
        assert!(
            matches!(request(&path, &req, owner_uid()).await, Err(code) if code == "outcome_unknown")
        );
        server.await.expect("server joined");
    }

    #[tokio::test]
    async fn malformed_oversized_and_invalid_requests_are_fixed_errors() {
        let dir = fixture();
        let path = dir.path().join("s");
        let (stop, server) =
            start(&path, |_| panic!("invalid requests must not reach handler")).await;
        for (bytes, error) in [
            (b"secret malformed\n".as_slice(), "invalid_request"),
            (
                b"{\"version\":2,\"method\":\"status\"}\n",
                "unsupported_version",
            ),
            (
                b"{\"version\":1,\"method\":\"mutate\"}\n",
                "unsupported_method",
            ),
            (
                b"{\"version\":1,\"method\":\"status\",\"accounts\":[\"a\"]}\n",
                "invalid_request",
            ),
            (
                b"{\"version\":1,\"method\":\"status\",\"secret\":\"private\"}\n",
                "invalid_request",
            ),
            (
                b"{\"version\":1,\"method\":\"capacity\",\"accounts\":[\"a\"]}\n",
                "invalid_request",
            ),
            (
                b"{\"version\":1,\"method\":\"capacity\",\"model\":\"\"}\n",
                "invalid_request",
            ),
            (
                b"{\"version\":1,\"method\":\"capacity\",\"observation\":{}}\n",
                "invalid_request",
            ),
            (
                b"{\"version\":1,\"method\":\"pace_capacity\",\"accounts\":[\"a\"]}\n",
                "invalid_request",
            ),
            (
                b"{\"version\":1,\"method\":\"pace_snapshot\",\"model\":\"\"}\n",
                "invalid_request",
            ),
            (
                b"{\"version\":1,\"method\":\"pace_snapshot\",\"observation\":{}}\n",
                "invalid_request",
            ),
        ] {
            assert_eq!(
                raw(&path, bytes).await,
                serde_json::json!({"version":1,"error":error})
            );
        }
        let oversized = vec![b'x'; MAX_OWNER_REQUEST + 1];
        assert_eq!(raw(&path, &oversized).await["error"], "invalid_request");
        let oversized_read = serde_json::json!({"version":1,"method":"snapshot","accounts":["a".repeat(MAX_REQUEST)]});
        let oversized_read = format!("{oversized_read}\n");
        assert_eq!(
            raw(&path, oversized_read.as_bytes()).await["error"],
            "invalid_request"
        );
        let too_many = Request {
            version: 1,
            method: "snapshot".into(),
            accounts: vec!["a".into(); 257],
            model: None,
            observation: None,
            ..Default::default()
        };
        assert_eq!(
            raw(&path, &encode(&too_many, MAX_REQUEST).expect("encode")).await["error"],
            "invalid_request"
        );
        stop.send(()).expect("shutdown signal");
        server.await.expect("server task").expect("shutdown");
    }

    #[tokio::test]
    async fn refuses_regular_symlink_and_live_socket_without_modification() {
        let dir = fixture();
        let path = dir.path().join("s");
        fs::write(&path, b"preserve").expect("ordinary file");
        assert!(bind(&path, false).await.is_err());
        assert_eq!(fs::read(&path).expect("preserved file"), b"preserve");
        fs::remove_file(&path).expect("remove fixture file");
        let target = dir.path().join("target");
        fs::write(&target, b"preserve").expect("target");
        symlink(&target, &path).expect("symlink");
        assert!(bind(&path, false).await.is_err());
        assert!(
            fs::symlink_metadata(&path)
                .expect("symlink metadata")
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&target).expect("preserved target"), b"preserve");
        fs::remove_file(&path).expect("remove fixture symlink");
        let live = UnixListener::bind(&path).expect("unmanaged fixture listener");
        let before = fs::symlink_metadata(&path).expect("socket metadata");
        assert!(bind(&path, false).await.is_err());
        assert!(same_inode(
            &before,
            &fs::symlink_metadata(&path).expect("unchanged socket")
        ));
        drop(live);
    }

    #[tokio::test]
    async fn second_server_is_locked_and_owned_stale_socket_is_recovered() {
        let dir = fixture();
        let path = dir.path().join("s");
        let stale = UnixListener::bind(&path).expect("stale fixture");
        drop(stale);
        let (listener, endpoint) = bind(&path, false)
            .await
            .expect("recover owned stale socket");
        assert!(matches!(bind(&path, false).await, Err(error) if error == "socket_already_owned"));
        drop(listener);
        endpoint.cleanup().expect("cleanup");
        drop(endpoint);
        let (listener, endpoint) = bind(&path, false).await.expect("reuse retained lock inode");
        drop(listener);
        drop(endpoint);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn shutdown_preserves_replacement_inode_and_closes_idle_connections() {
        let dir = fixture();
        let path = dir.path().join("s");
        let (stop, server) = start(&path, |_| Reply::ok(Value::Null)).await;
        let mut idle = UnixStream::connect(&path).await.expect("idle connection");
        idle.write_all(b"{\"version\":")
            .await
            .expect("partial request");
        fs::remove_file(&path).expect("replace fixture socket");
        fs::write(&path, b"replacement").expect("replacement file");
        stop.send(()).expect("shutdown signal");
        timeout(Duration::from_secs(1), server)
            .await
            .expect("idle shutdown bounded")
            .expect("server task")
            .expect("shutdown");
        assert_eq!(
            fs::read(&path).expect("replacement preserved"),
            b"replacement"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_joins_started_blocking_handler() {
        let dir = fixture();
        let path = dir.path().join("s");
        let (entered, entered_rx) = oneshot::channel();
        let entered = Mutex::new(Some(entered));
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let (stop, server) = start(&path, move |_| {
            entered
                .lock()
                .expect("entry lock")
                .take()
                .expect("first request")
                .send(())
                .expect("entered");
            released
                .lock()
                .expect("release lock")
                .recv_timeout(Duration::from_secs(2))
                .expect("release handler");
            Reply::ok(Value::Null)
        })
        .await;
        let mut stream = UnixStream::connect(&path).await.expect("connect");
        stream
            .write_all(b"{\"version\":1,\"method\":\"status\"}\n")
            .await
            .expect("request");
        entered_rx.await.expect("handler entered");
        stop.send(()).expect("shutdown signal");
        tokio::task::yield_now().await;
        assert!(
            !server.is_finished(),
            "shutdown must not detach the handler"
        );
        release.send(()).expect("release handler");
        server.await.expect("server task").expect("joined shutdown");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn handler_panic_is_joined_and_endpoint_cleaned() {
        let dir = fixture();
        let path = dir.path().join("s");
        let (_stop, server) = start(&path, |_| panic!("synthetic handler panic")).await;
        let req = Request {
            version: 1,
            method: "status".into(),
            accounts: vec![],
            model: None,
            observation: None,
            ..Default::default()
        };
        assert!(request(&path, &req, owner_uid()).await.is_err());
        assert_eq!(
            server.await.expect("supervisor survived"),
            Err("ipc_handler_failed".into())
        );
        assert!(!path.exists());
    }

    #[test]
    fn peer_policy_denies_unlisted_uid_and_errors_never_echo_input() {
        assert!(authorized(1000, &[], 1000));
        assert!(!authorized(1000, &[], 1001));
        assert!(authorized(1000, &[1001], 1001));
        assert!(!authorized(1000, &[1001], 1002));
        assert_eq!(
            serde_json::to_value(Reply::error("private collector secret")).expect("JSON")["error"],
            "internal_error"
        );
        for bad in [
            r#"{"version":1,"result":{},"error":"unavailable"}"#,
            r#"{"version":1,"result":{},"extra":true}"#,
        ] {
            assert!(serde_json::from_str::<Reply>(bad).is_err());
        }
        assert!(
            !serde_json::from_str::<Reply>(r#"{"version":2,"result":{}}"#)
                .expect("decode")
                .valid()
        );
        assert!(
            !serde_json::from_str::<Reply>(r#"{"version":1,"error":"private"}"#)
                .expect("decode")
                .valid()
        );
    }

    #[tokio::test]
    async fn refuses_unsafe_directory_lock_and_unprepared_shared_mode() {
        let dir = fixture();
        let path = dir.path().join("s");
        assert!(bind(&path, true).await.is_err());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770))
            .expect("unsafe mode fixture");
        assert!(bind(&path, false).await.is_err());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .expect("restore fixture mode");
        let target = dir.path().join("target");
        fs::write(&target, b"unchanged").expect("target");
        symlink(&target, dir.path().join("s.lock")).expect("lock symlink");
        assert!(bind(&path, false).await.is_err());
        assert_eq!(fs::read(&target).expect("preserved target"), b"unchanged");
        fs::remove_file(dir.path().join("s.lock")).expect("remove fixture link");
        fs::write(dir.path().join("s.lock"), b"private").expect("unsafe lock");
        fs::set_permissions(dir.path().join("s.lock"), fs::Permissions::from_mode(0o644))
            .expect("unsafe lock mode");
        assert!(bind(&path, false).await.is_err());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn prepared_shared_directory_preserves_group_and_parent_permissions() {
        let dir = fixture();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o2710))
            .expect("prepared shared directory");
        let original = fs::metadata(dir.path()).expect("parent metadata");
        let path = dir.path().join("s");
        let (listener, endpoint) = bind(&path, true).await.expect("shared socket");
        let socket = fs::metadata(&path).expect("socket metadata");
        assert_eq!(socket.mode() & 0o777, 0o660);
        assert_eq!(socket.gid(), original.gid());
        assert_eq!(
            fs::metadata(dir.path()).expect("parent unchanged").mode(),
            original.mode()
        );
        drop(listener);
        drop(endpoint);
    }

    #[tokio::test]
    async fn oversized_reply_is_explicit_and_domain_failure_stays_an_error() {
        let dir = fixture();
        let path = dir.path().join("s");
        let (stop, server) = start(&path, |request| {
            if request.method == "status" {
                Reply::ok(Value::String("x".repeat(MAX_REPLY)))
            } else {
                Reply::error("storage_error")
            }
        })
        .await;
        for (method, expected) in [
            ("status", "response_too_large"),
            ("snapshot", "storage_error"),
        ] {
            let reply = request(
                &path,
                &Request {
                    version: 1,
                    method: method.into(),
                    accounts: vec![],
                    model: None,
                    observation: None,
                    ..Default::default()
                },
                owner_uid(),
            )
            .await
            .expect("well-formed error reply");
            assert_eq!(
                serde_json::to_value(reply).expect("JSON")["error"],
                expected
            );
        }
        stop.send(()).expect("shutdown");
        server.await.expect("server task").expect("joined shutdown");
    }

    #[test]
    fn atomic_publication_preserves_existing_destination() {
        let dir = fixture();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        fs::write(&source, b"new").expect("source");
        fs::write(&destination, b"preserve").expect("destination");
        assert!(publish(&source, &destination).is_err());
        assert_eq!(
            fs::read(&destination).expect("existing destination"),
            b"preserve"
        );
        assert_eq!(fs::read(&source).expect("existing source"), b"new");
    }
}
