//! Versioned pace views: per-account pace snapshot parts, the account-free pace
//! capacity order and the `UserPromptSubmit` pace hook block.
//!
//! The pace order is quota-only and independent of the legacy capacity order:
//! source/provider weights and paid/reset credits keep their meaning on legacy
//! reads and do not change pace scores. Active owner priority rules set the
//! effective multiplier or exclude a provider's bindings.

use crate::{
    capacity::{self, HookBlock},
    config::QuotaConfig,
    credentials, display,
    forecast::RateEvidence,
    pace::{self, Decision, Eligibility, OwnerReserve, PaceState, ProjectionStatus, WindowPace},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{cmp::Ordering, collections::BTreeSet};

/// Bounds the governing windows published per capacity model.
const MAX_MODEL_WINDOWS: usize = 8;
/// Failed probes one provider publishes; older ones come first.
const MAX_PROVIDER_FAILURES: usize = 8;
/// Header of the pace hook block.
pub(crate) const HOOK_HEADER: &str = "Quota update · provider capacity order by pace (highest first, resets UTC, choose within tier).";
/// Omission instruction appended when complete provider lines do not fit.
const HOOK_OMITTED: &str = "More providers omitted; use agent-quota capacity --pace if needed";
/// First line of the legacy fallback when the service has no pace read.
const LEGACY_NOTICE: &str = "Quota pace unavailable (service lacks pace_capacity); legacy capacity order follows, not pace.";

/// One physical window with exact identity, raw facts and pace at the evaluation time.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PaceWindowView {
    pub lane: String,
    pub source: String,
    pub window: String,
    /// Safe display label, such as `5h`, `7d` or `monthly`.
    pub label: String,
    /// `shared` for account/pool counters, `model` for model-scoped counters.
    pub scope: &'static str,
    pub models: Option<BTreeSet<String>>,
    pub observed_at: Option<f64>,
    pub valid_until: Option<f64>,
    /// Latest raw reset, kept for unknown windows as the last observation.
    pub reset_at: Option<f64>,
    /// Latest raw remaining percentage, kept for unknown windows.
    pub last_remaining_percent: Option<f64>,
    /// Whether an active exhaustion latch governs this exact window.
    pub latched: bool,
    /// Exact shared window that reduced this model window's spendable balance.
    pub capped_by: Option<WindowRef>,
    #[serde(flatten)]
    pub rates: RateEvidence,
    #[serde(flatten)]
    pub pace: WindowPace,
}

impl PaceWindowView {
    /// Returns the exact reference of this window.
    pub(crate) fn reference(&self) -> WindowRef {
        WindowRef {
            lane: self.lane.clone(),
            source: self.source.clone(),
            window: self.window.clone(),
        }
    }
}

/// Exact `(lane, source, window)` identity of one physical window.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct WindowRef {
    pub lane: String,
    pub source: String,
    pub window: String,
}

/// Pace decision of one configured binding (provider, account and offered/native model).
#[derive(Clone, Debug, Serialize)]
pub(crate) struct BindingView {
    pub provider: String,
    pub model: String,
    pub native_model: String,
    /// Every governing window, including shared and model-specific caps.
    pub governing_windows: Vec<WindowRef>,
    /// The window that decided the state, or null without governing windows.
    pub binding_window: Option<WindowRef>,
    /// The burn window with the highest score that a steady `binding_window`
    /// holds, or null when a burn window binds or none burns.
    pub suppressed_burn_window: Option<WindowRef>,
    #[serde(flatten)]
    pub decision: Decision,
    /// `fresh`, `stale` or `missing`.
    pub evidence: &'static str,
    pub newest_observed_at: Option<f64>,
    /// Indexes of `governing_windows` in the account's window list.
    #[serde(skip)]
    pub governing_index: Vec<usize>,
    /// Index of `binding_window` in the account's window list.
    #[serde(skip)]
    pub binding_index: Option<usize>,
}

/// Last failed probe of one collector source of an account, with a non-secret code only.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ProbeFailureView {
    /// Stable collector source identity.
    pub source: String,
    /// Fixed failure code, for example `credential_logged_out`.
    pub code: String,
    /// Unix seconds when this code began to repeat without a success.
    pub since: f64,
    /// Unix seconds of the latest failed probe.
    pub updated_at: f64,
    /// Owner-written instruction from the source's `login_hint`, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_hint: Option<String>,
}

/// Pace part of one account's snapshot.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PaceAccountView {
    pub account: String,
    /// True when every source of the account is `observe_only`; omitted otherwise.
    #[serde(skip_serializing_if = "is_false")]
    pub observe_only: bool,
    /// Owner plan price of the account, read as null when omitted. Informational
    /// only: no ranking reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Value>,
    /// Owner display name, or null. Presentation only: no ranking reads it.
    pub label: Option<String>,
    /// Non-secret subscription identity, omitted when nothing is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<Value>,
    /// Last probe failure per source, omitted when every source collects normally.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub probe_failures: Vec<ProbeFailureView>,
    pub windows: Vec<PaceWindowView>,
    pub bindings: Vec<BindingView>,
}

/// Whether a boolean is false, to omit default flags from the wire.
fn is_false(value: &bool) -> bool {
    !*value
}

/// Account-free summary of one governing window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SafeWindow {
    pub window: String,
    pub label: String,
    pub scope: String,
    pub pace_state: PaceState,
    pub reason_code: String,
    pub remaining_percent: Option<f64>,
    /// Fresh balance after the owner reserve or shared window cap.
    pub effective_remaining_percent: Option<f64>,
    /// Whether this window protects the Claude weekly owner allowance.
    pub reserve_adjusted: bool,
    pub last_remaining_percent: Option<f64>,
    pub reset_at: Option<f64>,
    pub observed_at: Option<f64>,
    pub valid_until: Option<f64>,
    pub period_seconds: Option<f64>,
    pub period_basis: Option<String>,
    pub time_share: Option<f64>,
    pub even_remaining_percent: Option<f64>,
    pub pace_ratio: Option<f64>,
    pub surplus_pp: Option<f64>,
    pub burn_percent_per_hour: Option<f64>,
    #[serde(flatten)]
    pub rates: RateEvidence,
    pub projected_left_pp: Option<f64>,
    pub projection_status: ProjectionStatus,
    pub decision_basis: Option<String>,
    pub runout_at: Option<f64>,
    pub base_score: Option<f64>,
}

impl SafeWindow {
    /// Drops exact lane and source identities from a window view.
    fn from_view(view: &PaceWindowView) -> Self {
        let pace = &view.pace;
        Self {
            window: view.window.clone(),
            label: view.label.clone(),
            scope: view.scope.into(),
            pace_state: pace.pace_state,
            reason_code: pace.reason_code.into(),
            remaining_percent: pace.remaining_percent,
            effective_remaining_percent: pace.effective_remaining_percent,
            reserve_adjusted: pace.reserve_adjusted,
            last_remaining_percent: view.last_remaining_percent,
            reset_at: view.reset_at,
            observed_at: view.observed_at,
            valid_until: view.valid_until,
            period_seconds: pace.period_seconds,
            period_basis: pace.period_basis.map(str::to_owned),
            time_share: pace.time_share,
            even_remaining_percent: pace.even_remaining_percent,
            pace_ratio: pace.pace_ratio,
            surplus_pp: pace.surplus_pp,
            burn_percent_per_hour: pace.burn_percent_per_hour,
            rates: view.rates,
            projected_left_pp: pace.projected_left_pp,
            projection_status: pace.projection_status,
            decision_basis: pace.decision_basis.map(str::to_owned),
            runout_at: pace.runout_at,
            base_score: pace.base_score,
        }
    }
}

/// Account-free pace standing of one offered model, from its winning binding.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PaceModel {
    pub model: String,
    pub native_model: String,
    pub pace_state: PaceState,
    pub eligibility: Eligibility,
    pub reason_code: String,
    pub base_score: Option<f64>,
    pub effective_multiplier: f64,
    pub effective_score: Option<f64>,
    pub binding_window: Option<SafeWindow>,
    pub valid_until: Option<f64>,
    pub reserve: Option<OwnerReserve>,
    pub priority_expires_at: Option<f64>,
    pub evidence: String,
    pub newest_observed_at: Option<f64>,
    /// Governing windows of the winning binding, binding window first, at most eight.
    pub windows: Vec<SafeWindow>,
}

/// A source of this provider whose latest probe failed. The owner-set account title and
/// `login_hint` are the only account-specific text; no account id or source is returned.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProviderFailure {
    /// Fixed failure code, for example `credential_logged_out`.
    pub code: String,
    /// Unix seconds when this code began to repeat without a success.
    pub since: f64,
    /// Owner-written `login_hint` of the source, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_hint: Option<String>,
    /// Owner-set title of the account, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_title: Option<String>,
}

/// Account-free pace standing of one provider.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PaceProvider {
    pub provider: String,
    /// Effective score of the best eligible model, or null.
    pub score: Option<f64>,
    pub pace_state: PaceState,
    pub eligibility: Eligibility,
    pub models: Vec<PaceModel>,
    /// Failed probes of this provider's sources, oldest first; omitted when none failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probe_failures: Vec<ProviderFailure>,
}

/// Collection coverage plus whether any ranked binding lacks pace evidence.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PaceCoverage {
    pub state: String,
    pub incomplete: bool,
}

/// Public `pace_capacity` result (schema 1, pace policy 1).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PaceCapacity {
    pub schema_version: u8,
    pub pace_policy_version: u8,
    pub source_epoch: String,
    pub revision: Option<i64>,
    pub config_revision: String,
    pub priority_revision: u64,
    pub evaluated_at: f64,
    pub reevaluate_at: f64,
    pub coverage: PaceCoverage,
    pub providers: Vec<PaceProvider>,
}

/// Producer facts shared by both pace results.
pub(crate) struct Meta {
    pub source_epoch: String,
    pub revision: Option<i64>,
    pub config_revision: String,
    pub evaluated_at: f64,
    pub coverage: String,
    /// Revision of the owner priority rules read with the views.
    pub priority_revision: u64,
    /// Earliest expiry of an active owner rule.
    pub priority_expires_at: Option<f64>,
}

/// Earliest time the pace order may change: evidence expiry, state crossings or the refresh cap.
pub(crate) fn reevaluate_at<'a>(
    accounts: impl IntoIterator<Item = &'a PaceAccountView>,
    at: f64,
) -> f64 {
    accounts
        .into_iter()
        .flat_map(|account| &account.windows)
        .filter_map(|window| window.pace.state_until)
        .filter(|until| until.is_finite())
        .fold(at + pace::REFRESH_CAP_SECONDS, f64::min)
        .max(at)
}

/// Rank of an eligibility for ordering: eligible, then unverified, then blocked.
fn eligibility_rank(value: Eligibility) -> u8 {
    match value {
        Eligibility::Eligible => 0,
        Eligibility::Unverified => 1,
        Eligibility::Blocked => 2,
    }
}

/// Orders candidates: higher effective score, better eligibility, then exact identifiers.
fn candidate_order(
    (left_account, left): &(&str, &BindingView),
    (right_account, right): &(&str, &BindingView),
) -> Ordering {
    eligibility_rank(left.decision.eligibility)
        .cmp(&eligibility_rank(right.decision.eligibility))
        .then_with(|| {
            right
                .decision
                .effective_score
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&left.decision.effective_score.unwrap_or(f64::NEG_INFINITY))
        })
        .then_with(|| left_account.cmp(right_account))
        .then_with(|| left.native_model.cmp(&right.native_model))
}

/// Builds the account-free pace capacity order.
///
/// Providers and their offered models follow configuration declaration order
/// for discovery. Each model takes the highest effective eligible binding (ties
/// by exact account and native model), otherwise the best unverified or blocked
/// binding for its details. Models and providers sort by eligibility, effective
/// score and exact identifiers. No account, pool, binding or credential ID is returned.
pub(crate) fn rank(
    config: &QuotaConfig,
    accounts: &[&PaceAccountView],
    meta: Meta,
) -> PaceCapacity {
    let mut provider_order: Vec<&str> = Vec::new();
    for source in &config.sources {
        if !provider_order.contains(&source.provider.as_str()) {
            provider_order.push(&source.provider);
        }
    }
    let mut incomplete = meta.coverage != "complete";
    let mut providers = Vec::new();
    for provider in provider_order {
        let mut offered: Vec<&str> = Vec::new();
        for source in config
            .sources
            .iter()
            .filter(|source| source.provider == provider)
        {
            for model in &source.models {
                if !offered.contains(&model.id.as_str()) {
                    offered.push(&model.id);
                }
            }
        }
        let mut models = Vec::new();
        for model_id in offered {
            let mut candidates: Vec<(&str, &BindingView, &PaceAccountView)> = Vec::new();
            for account in accounts {
                for binding in account
                    .bindings
                    .iter()
                    .filter(|binding| binding.provider == provider && binding.model == model_id)
                {
                    candidates.push((account.account.as_str(), binding, account));
                }
            }
            incomplete |= candidates
                .iter()
                .any(|(_, binding, _)| binding.decision.pace_state == PaceState::Unknown);
            candidates
                .sort_by(|left, right| candidate_order(&(left.0, left.1), &(right.0, right.1)));
            let Some((_, winner, account)) = candidates.first().copied() else {
                continue;
            };
            let binding_window = winner
                .binding_index
                .and_then(|index| account.windows.get(index))
                .map(SafeWindow::from_view);
            let mut windows: Vec<SafeWindow> = winner
                .binding_index
                .into_iter()
                .chain(
                    winner
                        .governing_index
                        .iter()
                        .copied()
                        .filter(|index| Some(*index) != winner.binding_index),
                )
                .filter_map(|index| account.windows.get(index))
                .map(SafeWindow::from_view)
                .collect();
            windows.truncate(MAX_MODEL_WINDOWS);
            let decision = &winner.decision;
            models.push(PaceModel {
                model: model_id.to_owned(),
                native_model: winner.native_model.clone(),
                pace_state: decision.pace_state,
                eligibility: decision.eligibility,
                reason_code: decision.reason_code.into(),
                base_score: decision.base_score,
                effective_multiplier: decision.effective_multiplier,
                effective_score: decision.effective_score,
                binding_window,
                valid_until: decision.valid_until,
                reserve: decision.reserve.clone(),
                priority_expires_at: decision.priority_expires_at,
                evidence: winner.evidence.into(),
                newest_observed_at: candidates
                    .iter()
                    .filter_map(|(_, binding, _)| binding.newest_observed_at)
                    .fold(None, |newest: Option<f64>, value| {
                        Some(newest.map_or(value, |current| current.max(value)))
                    }),
                windows,
            });
        }
        if models.is_empty() {
            continue;
        }
        models.sort_by(model_order);
        let best = &models[0];
        let probe_failures = provider_failures(config, provider, accounts);
        providers.push(PaceProvider {
            provider: provider.to_owned(),
            score: best.effective_score,
            pace_state: best.pace_state,
            eligibility: best.eligibility,
            models,
            probe_failures,
        });
    }
    providers.sort_by(|left, right| {
        eligibility_rank(left.eligibility)
            .cmp(&eligibility_rank(right.eligibility))
            .then_with(|| {
                right
                    .score
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&left.score.unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| left.provider.cmp(&right.provider))
    });
    PaceCapacity {
        schema_version: pace::SCHEMA_VERSION,
        pace_policy_version: pace::POLICY_VERSION,
        source_epoch: meta.source_epoch,
        revision: meta.revision,
        config_revision: meta.config_revision,
        priority_revision: meta.priority_revision,
        evaluated_at: meta.evaluated_at,
        // An active rule's expiry changes the order without a new observation.
        reevaluate_at: meta
            .priority_expires_at
            .filter(|expiry| expiry.is_finite())
            .into_iter()
            .fold(
                reevaluate_at(accounts.iter().copied(), meta.evaluated_at),
                |earliest, expiry| earliest.min(expiry.max(meta.evaluated_at)),
            ),
        coverage: PaceCoverage {
            state: meta.coverage,
            incomplete,
        },
        providers,
    }
}

/// Collects the failed probes of the sources that serve `provider`, oldest first.
fn provider_failures(
    config: &QuotaConfig,
    provider: &str,
    accounts: &[&PaceAccountView],
) -> Vec<ProviderFailure> {
    let mut failures: Vec<ProviderFailure> = accounts
        .iter()
        .flat_map(|account| {
            account
                .probe_failures
                .iter()
                .filter(move |failure| {
                    config.sources.iter().any(|source| {
                        source.provider == provider
                            && source.account.as_str() == account.account
                            && source.source().as_deref() == Some(failure.source.as_str())
                    })
                })
                .map(move |failure| ProviderFailure {
                    code: failure.code.clone(),
                    since: failure.since,
                    login_hint: failure.login_hint.clone(),
                    account_title: account
                        .identity
                        .as_ref()
                        .and_then(|identity| identity.get("title"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                })
        })
        .collect();
    failures.sort_by(|left, right| left.since.total_cmp(&right.since));
    failures.truncate(MAX_PROVIDER_FAILURES);
    failures
}

/// Orders models by eligibility, descending effective score, then exact model ID.
fn model_order(left: &PaceModel, right: &PaceModel) -> Ordering {
    eligibility_rank(left.eligibility)
        .cmp(&eligibility_rank(right.eligibility))
        .then_with(|| {
            right
                .effective_score
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&left.effective_score.unwrap_or(f64::NEG_INFINITY))
        })
        .then_with(|| left.model.cmp(&right.model))
}

/// Checks a decoded pace capacity result before it can drive any text.
///
/// Requires the supported schema and policy versions, a known coverage state,
/// known reason and basis spellings, nonnegative timestamps and scores, and
/// percentages within 0..=100. Enum values are already checked by decoding.
pub(crate) fn validate(capacity: &PaceCapacity) -> Result<(), &'static str> {
    if capacity.schema_version != pace::SCHEMA_VERSION
        || capacity.pace_policy_version != pace::POLICY_VERSION
    {
        return Err("unsupported pace version");
    }
    let time = |value: f64| value.is_finite() && value >= 0.0;
    let optional_time = |value: Option<f64>| value.is_none_or(time);
    let percent = |value: Option<f64>| value.is_none_or(|value| (0.0..=100.0).contains(&value));
    let text = |value: &str| {
        !value.is_empty()
            && value.len() <= 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    };
    let window_ok = |window: &SafeWindow| {
        text(&window.reason_code)
            && matches!(window.scope.as_str(), "shared" | "model")
            && percent(window.remaining_percent)
            && percent(window.effective_remaining_percent)
            && percent(window.last_remaining_percent)
            && optional_time(window.reset_at)
            && optional_time(window.observed_at)
            && optional_time(window.valid_until)
            && window.base_score.is_none_or(|score| score >= 0.0)
    };
    let valid = time(capacity.evaluated_at)
        && time(capacity.reevaluate_at)
        && capacity.reevaluate_at >= capacity.evaluated_at
        && matches!(
            capacity.coverage.state.as_str(),
            "complete" | "partial" | "unknown"
        )
        && capacity.providers.iter().all(|provider| {
            provider.score.is_none_or(|score| score >= 0.0)
                && provider.probe_failures.len() <= MAX_PROVIDER_FAILURES
                && provider.probe_failures.iter().all(|failure| {
                    !failure.code.is_empty()
                        && failure.code.len() <= 128
                        && failure.code.bytes().all(|byte| {
                            byte.is_ascii_lowercase()
                                || byte.is_ascii_digit()
                                || b"_ ()".contains(&byte)
                        })
                        && time(failure.since)
                        && [&failure.login_hint, &failure.account_title]
                            .into_iter()
                            .flatten()
                            .all(|note| note.len() <= 128)
                })
                && provider.models.iter().all(|model| {
                    text(&model.reason_code)
                        && matches!(model.evidence.as_str(), "fresh" | "stale" | "missing")
                        && model.effective_score.is_none_or(|score| score >= 0.0)
                        && model.base_score.is_none_or(|score| score >= 0.0)
                        && model.effective_multiplier >= 0.0
                        && optional_time(model.valid_until)
                        && optional_time(model.newest_observed_at)
                        && model.binding_window.as_ref().is_none_or(window_ok)
                        && model.windows.iter().all(window_ok)
                        && model.reserve.as_ref().is_none_or(|reserve| {
                            matches!(reserve.status.as_str(), "clear" | "blocked" | "unverified")
                                && percent(reserve.remaining_percent)
                        })
                        && (model.eligibility != Eligibility::Eligible
                            || model.effective_score.is_some())
                })
        });
    if valid {
        Ok(())
    } else {
        Err("invalid pace response")
    }
}

/// Approximate time to a reset: `~9h`, `~2d`, `~6d 12h`, `~3w`.
fn approx(seconds: f64) -> String {
    let minutes = (seconds / 60.0).round().max(1.0) as u64;
    if minutes < 60 {
        return format!("~{minutes}m");
    }
    let hours = (seconds / 3600.0).round() as u64;
    if hours < 24 {
        return format!("~{hours}h");
    }
    let (days, rest) = (hours / 24, hours % 24);
    if days >= 14 {
        format!("~{}w", (hours as f64 / 168.0).round() as u64)
    } else if rest == 0 {
        format!("~{days}d")
    } else {
        format!("~{days}d {rest}h")
    }
}

/// Formats points with one decimal only when it is meaningful.
fn points(value: f64) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// Keeps model and provider names short and quotes anything that could split a line.
fn name(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        value.to_owned()
    } else {
        capacity::json_ascii(value)
    }
}

/// Renders one model's quota-only decision without its name.
fn fragment(model: &PaceModel, at: f64) -> String {
    let window = model.binding_window.as_ref();
    let label = window.map(|window| {
        let label = name(&window.label);
        if window.scope == "model" {
            format!("scoped {label}")
        } else {
            label
        }
    });
    let state = model.pace_state;
    let mut text = match (model.eligibility, state) {
        (_, PaceState::Exhausted) => format!("exhausted {}", label.as_deref().unwrap_or("plan")),
        (_, PaceState::Unknown) => {
            let mut text = format!("unknown {}", label.as_deref().unwrap_or("plan"));
            match window {
                Some(window) if window.reason_code == "stale_observation" => {
                    text.push_str(&format!(
                        " ({}, last {})",
                        display::stale(window.observed_at, at),
                        display::percent(window.last_remaining_percent)
                    ))
                }
                Some(window) => text.push_str(&format!(" ({})", name(&window.reason_code))),
                None => text.push_str(&format!(" ({})", name(&model.reason_code))),
            }
            if model.eligibility == Eligibility::Blocked {
                text.push_str(&format!(", blocked: {}", name(&model.reason_code)));
            }
            text
        }
        (eligibility, state) => {
            let prefix = match (eligibility, model.effective_score) {
                _ if model.reason_code == "owner_excluded" => "excluded by owner".to_owned(),
                (Eligibility::Eligible, Some(score)) if model.effective_multiplier != 1.0 => {
                    format!(
                        "{score:.3} ×{} owner",
                        crate::priority::factor(model.effective_multiplier)
                    )
                }
                (Eligibility::Eligible, Some(score)) => format!("{score:.3}"),
                _ => format!("blocked ({})", name(&model.reason_code).replace('_', " ")),
            };
            let mut text = format!(
                "{prefix} {} {} {}",
                state.as_str(),
                label.as_deref().unwrap_or("plan"),
                display::percent(window.and_then(|window| window.remaining_percent))
            );
            if window.is_some_and(|window| window.reason_code == "projected_runout") {
                text.push_str(" runs out before reset");
            }
            text
        }
    };
    if let Some(reset) = window
        .and_then(|window| window.reset_at)
        .filter(|reset| *reset > at)
    {
        text.push_str(&format!(
            " · reset {} ({})",
            display::short_reset(reset, at),
            approx(reset - at)
        ));
    }
    if let Some(reserve) = &model.reserve {
        match (reserve.status.as_str(), reserve.headroom_pp) {
            ("unverified", _) | (_, None) => text.push_str(&format!(
                " · owner reserve {}% unverified",
                points(reserve.threshold_percent)
            )),
            (_, Some(headroom)) => text.push_str(&format!(
                " · owner reserve {}% ({} pp headroom)",
                points(reserve.threshold_percent),
                points(headroom)
            )),
        }
    }
    text
}

/// Keeps owner-written text on one line without quoting it.
fn plain(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// Renders one failed probe; an ended login names the way back in.
fn failure_text(failure: &ProviderFailure, at: f64) -> String {
    let since = display::short_reset(failure.since, at);
    if failure.code == credentials::CREDENTIAL_LOGGED_OUT {
        let hint = failure
            .login_hint
            .as_deref()
            .map_or_else(|| "log in again".to_owned(), plain);
        let account = failure
            .account_title
            .as_deref()
            .map_or_else(String::new, |title| {
                format!(" for account {}", plain(title))
            });
        format!("LOGGED OUT since {since} — {hint}{account}")
    } else {
        format!("probe failing since {since}: {}", name(&failure.code))
    }
}

/// Renders one provider line, naming models only where their decisions differ.
fn provider_line(provider: &PaceProvider, at: f64) -> String {
    let mut groups: Vec<(Vec<String>, String)> = Vec::new();
    for model in &provider.models {
        let text = fragment(model, at);
        if let Some((names, _)) = groups.iter_mut().find(|(_, existing)| *existing == text) {
            names.push(name(&model.model));
        } else {
            groups.push((vec![name(&model.model)], text));
        }
    }
    let body = if groups.len() == 1 {
        groups.pop().map(|(_, text)| text).unwrap_or_default()
    } else {
        groups
            .into_iter()
            .map(|(names, text)| format!("{} {text}", names.join("/")))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    if provider.probe_failures.is_empty() {
        return format!("{} · {body}", name(&provider.provider));
    }
    let failures = provider
        .probe_failures
        .iter()
        .map(|failure| failure_text(failure, at))
        .collect::<Vec<_>>()
        .join("; ");
    // A provider without usable quota evidence says why instead of "unknown (stale)".
    if provider.pace_state == PaceState::Unknown {
        format!("{} · {failures}", name(&provider.provider))
    } else {
        format!("{} · {body} · {failures}", name(&provider.provider))
    }
}

/// Fingerprints effective order and meaningful state, evidence and policy transitions.
///
/// Score drift alone does not change the digest; a change of order, state,
/// reason, eligibility, binding window, reserve status, 10% remaining bucket,
/// reset or priority revision does.
fn digest(capacity: &PaceCapacity) -> Option<[u8; 32]> {
    let bucket = |percent: Option<f64>| percent.map(|percent| (percent / 10.0).floor() as u8);
    let providers: Vec<_> = capacity
        .providers
        .iter()
        .map(|provider| {
            let models: Vec<_> = provider
                .models
                .iter()
                .map(|model| {
                    let window = model.binding_window.as_ref();
                    (
                        &model.model,
                        model.eligibility,
                        model.pace_state,
                        &model.reason_code,
                        &model.evidence,
                        window.map(|window| (&window.window, &window.scope)),
                        bucket(window.and_then(|window| {
                            window.remaining_percent.or(window.last_remaining_percent)
                        })),
                        window
                            .and_then(|window| window.reset_at)
                            .map(|reset| (reset, reset > capacity.evaluated_at)),
                        model.reserve.as_ref().map(|reserve| &reserve.status),
                        model.priority_expires_at,
                    )
                })
                .collect();
            (&provider.provider, models)
        })
        .collect();
    // Failures join the fingerprint only when present, so healthy digests stay unchanged.
    let failures: Vec<_> = capacity
        .providers
        .iter()
        .filter(|provider| !provider.probe_failures.is_empty())
        .map(|provider| {
            let codes: Vec<_> = provider
                .probe_failures
                .iter()
                .map(|failure| (&failure.code, failure.since as i64))
                .collect();
            (&provider.provider, codes)
        })
        .collect();
    let bytes = if failures.is_empty() {
        serde_json::to_vec(&(
            "pace",
            capacity.pace_policy_version,
            &capacity.coverage.state,
            capacity.priority_revision,
            providers,
        ))
    } else {
        serde_json::to_vec(&(
            "pace",
            capacity.pace_policy_version,
            &capacity.coverage.state,
            capacity.priority_revision,
            providers,
            failures,
        ))
    }
    .ok()?;
    Some(Sha256::digest(bytes).into())
}

/// Renders the pace hook block within `limit` characters (capped at 2500).
///
/// Errors name why the result cannot be used; the caller then emits
/// [`notice_block`]. `Ok(None)` means the budget cannot hold the header.
pub(crate) fn hook_block(value: Value, limit: usize) -> Result<Option<HookBlock>, &'static str> {
    let capacity: PaceCapacity =
        serde_json::from_value(value).map_err(|_| "invalid pace response")?;
    validate(&capacity)?;
    let header = match capacity.coverage.state.as_str() {
        "complete" => HOOK_HEADER.to_owned(),
        state => format!("{HOOK_HEADER} Quota coverage: {state}."),
    };
    let mut lines = vec![header];
    if capacity.providers.is_empty() {
        lines.push("No configured providers.".into());
    }
    lines.extend(
        capacity
            .providers
            .iter()
            .map(|provider| provider_line(provider, capacity.evaluated_at)),
    );
    let text = capacity::truncate_lines(
        &lines,
        limit.min(capacity::HOOK_HARD_LIMIT_CHARS),
        HOOK_OMITTED,
    );
    if text.is_empty() {
        return Ok(None);
    }
    Ok(digest(&capacity).map(|digest| HookBlock { text, digest }))
}

/// A bounded notice for an unusable pace result; no order is implied.
pub(crate) fn notice_block(reason: &str, limit: usize) -> Option<HookBlock> {
    let text = format!(
        "Quota update · pace unavailable ({reason}); no pace order. Use `agent-quota capacity` for legacy data."
    );
    (text.chars().count() <= limit.min(capacity::HOOK_HARD_LIMIT_CHARS)).then(|| HookBlock {
        digest: Sha256::digest(text.as_bytes()).into(),
        text,
    })
}

/// Labels a legacy capacity block from a service without the pace read.
pub(crate) fn legacy_block(value: Value, limit: usize) -> Option<HookBlock> {
    let limit = limit.min(capacity::HOOK_HARD_LIMIT_CHARS);
    let budget = limit.checked_sub(LEGACY_NOTICE.chars().count() + 1)?;
    let legacy = capacity::hook_block(value, budget)?;
    let mut hasher = Sha256::new();
    hasher.update(b"legacy");
    hasher.update(legacy.digest);
    Some(HookBlock {
        text: format!("{LEGACY_NOTICE}\n{}", legacy.text),
        digest: hasher.finalize().into(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Explicit regression assertions")]
mod tests {
    use super::*;
    use crate::pace::{Governing, WindowInput};
    use serde_json::json;

    const HOUR: f64 = 3600.0;
    /// 2026-12-02 12:00:00 UTC.
    const NOW: f64 = 1_796_212_800.0;

    /// One fresh window view on `lane` with `remaining` and `hours` to reset.
    fn window(
        lane: &str,
        name: &str,
        remaining: f64,
        hours: f64,
        burn: Option<f64>,
    ) -> PaceWindowView {
        let reset = NOW + hours * HOUR;
        let pace = pace::evaluate(
            &WindowInput {
                window: name,
                remaining_percent: Some(remaining),
                reset_at: Some(reset),
                observed_at: Some(NOW - 60.0),
                valid_until: Some(NOW + 900.0),
                burn_percent_per_hour: burn,
                burn_span_seconds: burn.map(|_| 2.0 * HOUR),
                reserve_adjusted: lane == "secondary" && name == "seven_day",
                ..Default::default()
            },
            NOW,
        );
        PaceWindowView {
            lane: lane.into(),
            source: "fixture".into(),
            window: name.into(),
            label: pace::label(name).into(),
            scope: if lane.starts_with("model:") {
                "model"
            } else {
                "shared"
            },
            models: None,
            observed_at: Some(NOW - 60.0),
            valid_until: Some(NOW + 900.0),
            reset_at: Some(reset),
            last_remaining_percent: Some(remaining),
            latched: false,
            capped_by: None,
            rates: RateEvidence::default(),
            pace,
        }
    }

    /// One account whose every binding is governed by all `windows`.
    fn account(
        id: &str,
        provider: &str,
        models: &[&str],
        windows: Vec<PaceWindowView>,
        claude: bool,
    ) -> PaceAccountView {
        let bindings = models
            .iter()
            .map(|model| {
                let index: Vec<usize> = (0..windows.len())
                    .filter(|index| {
                        windows[*index]
                            .models
                            .as_ref()
                            .is_none_or(|models| models.contains(*model))
                    })
                    .collect();
                let governing: Vec<Governing<'_>> = index
                    .iter()
                    .map(|index| &windows[*index])
                    .map(|window| Governing {
                        key: (&window.lane, &window.source, &window.window),
                        reset_at: window.reset_at,
                        pace: &window.pace,
                    })
                    .collect();
                let reserve = claude.then(|| {
                    let weekly: Vec<_> = index
                        .iter()
                        .map(|index| &windows[*index])
                        .filter(|window| window.window == "seven_day" && window.scope == "shared")
                        .map(|window| &window.pace)
                        .collect();
                    pace::owner_reserve(&weekly)
                });
                let (decision, selection) = pace::decide(&governing, reserve);
                let reference = |selected: Option<usize>| {
                    selected.map(|selected| windows[index[selected]].reference())
                };
                BindingView {
                    provider: provider.into(),
                    model: (*model).into(),
                    native_model: (*model).into(),
                    governing_windows: index
                        .iter()
                        .map(|index| windows[*index].reference())
                        .collect(),
                    binding_window: reference(selection.binding),
                    suppressed_burn_window: reference(selection.suppressed_burn),
                    decision,
                    evidence: "fresh",
                    newest_observed_at: Some(NOW - 60.0),
                    binding_index: selection.binding.map(|binding| index[binding]),
                    governing_index: index,
                }
            })
            .collect();
        PaceAccountView {
            account: id.into(),
            observe_only: false,
            plan: None,
            label: None,
            identity: None,
            probe_failures: Vec::new(),
            windows,
            bindings,
        }
    }

    /// One configured source per `(account, provider, models)`.
    fn config(sources: &[(&str, &str, &[&str])]) -> QuotaConfig {
        let text: String = sources
            .iter()
            .map(|(account, provider, models)| {
                let models = models
                    .iter()
                    .map(|model| format!("{{ id = \"{model}\" }}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "[[sources]]\naccount = \"{account}\"\nprovider = \"{provider}\"\nauth_family = \"openai\"\ncredential = \"native:codex\"\nnative_directory = \"/synthetic\"\nlimits_source = \"none\"\nmodels = [{models}]\n[sources.harness]\nid = \"codex\"\nbinary = \"/bin/true\"\n"
                )
            })
            .collect();
        QuotaConfig::parse(&text).unwrap()
    }

    /// Producer facts at `NOW`.
    fn meta(coverage: &str) -> Meta {
        Meta {
            source_epoch: "epoch".into(),
            revision: Some(7),
            config_revision: "config".into(),
            evaluated_at: NOW,
            coverage: coverage.into(),
            priority_revision: 0,
            priority_expires_at: None,
        }
    }

    /// The design's current situation: four providers ranked by pace with the reserve line.
    fn situation() -> (QuotaConfig, Vec<PaceAccountView>) {
        let config = config(&[
            (
                "claude-acct",
                "claude",
                &["claude-opus-5-5", "claude-sonnet-5-5"],
            ),
            ("glm-acct", "glm", &["glm-5"]),
            ("codex-acct", "codex", &["gpt-6.2-sol"]),
            ("opencode-acct", "opencode-go", &["kimi"]),
        ]);
        let accounts = vec![
            account(
                "claude-acct",
                "claude",
                &["claude-opus-5-5", "claude-sonnet-5-5"],
                vec![
                    window("primary", "five_hour", 80.0, 3.0, None),
                    window("secondary", "seven_day", 13.0, 9.0, Some(0.3)),
                ],
                true,
            ),
            account(
                "glm-acct",
                "glm",
                &["glm-5"],
                vec![
                    window("primary", "five_hour", 90.0, 2.0, None),
                    window("primary", "seven_day", 74.0, 48.0, None),
                ],
                false,
            ),
            account(
                "codex-acct",
                "codex",
                &["gpt-6.2-sol"],
                vec![
                    window("primary", "five_hour", 100.0, 5.0, None),
                    window("primary", "seven_day", 95.0, 156.0, None),
                ],
                false,
            ),
            account(
                "opencode-acct",
                "opencode-go",
                &["kimi"],
                vec![
                    window("primary", "five_hour", 100.0, 5.0, None),
                    window("primary", "seven_day", 90.0, 100.0, None),
                    window("primary", "monthly", 3.0, 21.0 * 24.0, None),
                ],
                false,
            ),
        ];
        (config, accounts)
    }

    /// The worked examples rank by pace and render the design's hook lines. A
    /// steady binding follows the longest window, so the codex line names its week.
    #[test]
    fn worked_examples_rank_and_render() {
        let (config, accounts) = situation();
        let refs: Vec<_> = accounts.iter().collect();
        let view = rank(&config, &refs, meta("complete"));
        let order: Vec<_> = view
            .providers
            .iter()
            .map(|provider| (provider.provider.as_str(), provider.score))
            .collect();
        assert_eq!(
            order,
            [
                ("glm", Some(2.136)),
                ("codex", Some(1.0)),
                ("claude", Some(0.656)),
                ("opencode-go", Some(0.511))
            ]
        );
        assert_eq!(view.reevaluate_at, NOW + pace::REFRESH_CAP_SECONDS);
        let wire = serde_json::to_value(&view).unwrap();
        assert!(!wire.to_string().contains("-acct"));
        let block = hook_block(wire, capacity::HOOK_DEFAULT_CHARS)
            .unwrap()
            .unwrap();
        assert_eq!(
            block.text,
            concat!(
                "Quota update · provider capacity order by pace (highest first, resets UTC, choose within tier).\n",
                "glm · 2.136 burn 7d 74% · reset 04.12 12:00 (~2d)\n",
                "codex · 1.000 steady 7d 95% · reset 09.12 00:00 (~6d 12h)\n",
                "claude · 0.656 conserve 7d 13% · reset 21:00 (~9h) · owner reserve 10% (3 pp headroom)\n",
                "opencode-go · 0.511 conserve monthly 3% · reset 23.12 12:00 (~3w)"
            )
        );
    }

    /// Score drift keeps the digest; order, state, reserve and reset changes alter it.
    #[test]
    fn hook_digest_tracks_meaningful_changes_only() {
        let (config, accounts) = situation();
        let refs: Vec<_> = accounts.iter().collect();
        let base = serde_json::to_value(rank(&config, &refs, meta("complete"))).unwrap();
        let render = |value: &Value| {
            hook_block(value.clone(), capacity::HOOK_DEFAULT_CHARS)
                .unwrap()
                .unwrap()
        };
        let original = render(&base);
        let mut drift = base.clone();
        drift["providers"][0]["score"] = json!(2.349);
        drift["providers"][0]["models"][0]["effective_score"] = json!(2.349);
        drift["evaluated_at"] = json!(NOW + 30.0);
        drift["reevaluate_at"] = json!(NOW + 330.0);
        assert_eq!(render(&drift).digest, original.digest);
        for (pointer, value) in [
            ("/providers/0/models/0/pace_state", json!("steady")),
            ("/providers/0/models/0/eligibility", json!("blocked")),
            ("/providers/2/models/0/reserve/status", json!("blocked")),
            (
                "/providers/0/models/0/binding_window/reset_at",
                json!(NOW + 1.0),
            ),
            (
                "/providers/0/models/0/binding_window/remaining_percent",
                json!(9.0),
            ),
            ("/priority_revision", json!(1)),
            ("/coverage/state", json!("partial")),
        ] {
            let mut changed = base.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert_ne!(render(&changed).digest, original.digest, "{pointer}");
        }
        let mut reordered = base;
        reordered["providers"].as_array_mut().unwrap().swap(1, 2);
        assert_ne!(render(&reordered).digest, original.digest);
    }

    /// Equivalent models group; differing ones are named; lines stay whole within budget.
    #[test]
    fn hook_groups_models_and_bounds_lines() {
        let config = config(&[("a1", "claude", &["opus", "sonnet", "fable"])]);
        let mut windows = vec![
            window("primary", "five_hour", 80.0, 3.0, None),
            window("secondary", "seven_day", 13.0, 9.0, None),
            window("model:fable", "seven_day", 2.0, 9.0, None),
        ];
        windows[2].models = Some(BTreeSet::from(["fable".into()]));
        let mut account = account("a1", "claude", &["opus", "sonnet"], windows.clone(), true);
        let fable = self::account("a1", "claude", &["fable"], windows, true);
        account.bindings.extend(fable.bindings);
        let view = rank(&config, &[&account], meta("partial"));
        let wire = serde_json::to_value(&view).unwrap();
        let text = hook_block(wire.clone(), capacity::HOOK_DEFAULT_CHARS)
            .unwrap()
            .unwrap()
            .text;
        let lines: Vec<_> = text.lines().collect();
        assert!(lines[0].ends_with("Quota coverage: partial."));
        assert!(
            lines[1].starts_with("claude · opus/sonnet 0.656 conserve 7d 13%"),
            "{}",
            lines[1]
        );
        assert!(
            lines[1].contains(" | fable 0.593 conserve scoped 7d 2%"),
            "{}",
            lines[1]
        );
        let budget = lines[0].chars().count() + 1 + HOOK_OMITTED.chars().count();
        let short = hook_block(wire.clone(), budget).unwrap().unwrap().text;
        assert!(short.ends_with(HOOK_OMITTED) && short.chars().count() <= budget);
        assert!(hook_block(wire.clone(), 10).unwrap().is_none());
        assert!(
            hook_block(wire, 100_000)
                .unwrap()
                .unwrap()
                .text
                .chars()
                .count()
                <= capacity::HOOK_HARD_LIMIT_CHARS
        );
    }

    /// Unsupported versions, unknown enums and invalid numbers are refused.
    #[test]
    fn hook_refuses_invalid_pace_results() {
        let (config, accounts) = situation();
        let refs: Vec<_> = accounts.iter().collect();
        let base = serde_json::to_value(rank(&config, &refs, meta("complete"))).unwrap();
        for (pointer, value, reason) in [
            ("/schema_version", json!(2), "unsupported pace version"),
            ("/pace_policy_version", json!(2), "unsupported pace version"),
            (
                "/providers/0/models/0/pace_state",
                json!("hot"),
                "invalid pace response",
            ),
            (
                "/providers/0/models/0/eligibility",
                json!("maybe"),
                "invalid pace response",
            ),
            (
                "/providers/0/models/0/effective_score",
                json!(null),
                "invalid pace response",
            ),
            (
                "/providers/0/models/0/binding_window/remaining_percent",
                json!(101),
                "invalid pace response",
            ),
            ("/coverage/state", json!("fresh"), "invalid pace response"),
            ("/reevaluate_at", json!(0), "invalid pace response"),
            (
                "/providers/0/models/0/reason_code",
                json!("Bad\nCode"),
                "invalid pace response",
            ),
        ] {
            let mut changed = base.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert_eq!(
                hook_block(changed, capacity::HOOK_DEFAULT_CHARS).err(),
                Some(reason),
                "{pointer}"
            );
        }
        assert!(hook_block(json!({"schema_version":1}), 2000).is_err());
        let notice = notice_block("unsupported pace version", 2000).unwrap();
        assert!(
            notice
                .text
                .starts_with("Quota update · pace unavailable (unsupported pace version)")
        );
        assert!(notice_block("x", 10).is_none());
    }

    /// Reserve-blocked, exhausted and unknown rows render distinctly and sort below eligible rows.
    #[test]
    fn blocked_and_unknown_rows_render_and_sort_last() {
        let config = config(&[
            ("a1", "claude", &["opus"]),
            ("a2", "codex", &["gpt"]),
            ("a3", "glm", &["glm"]),
        ]);
        let claude = account(
            "a1",
            "claude",
            &["opus"],
            vec![window("secondary", "seven_day", 8.0, 4.0, None)],
            true,
        );
        let codex = account(
            "a2",
            "codex",
            &["gpt"],
            vec![window("primary", "five_hour", 0.0, 2.0, None)],
            false,
        );
        let mut stale = window("primary", "seven_day", 40.0, 30.0, None);
        stale.observed_at = Some(NOW - 7200.0);
        stale.valid_until = Some(NOW - 1.0);
        stale.pace = pace::evaluate(
            &WindowInput {
                window: "seven_day",
                remaining_percent: Some(40.0),
                reset_at: stale.reset_at,
                observed_at: stale.observed_at,
                valid_until: stale.valid_until,
                ..Default::default()
            },
            NOW,
        );
        let glm = account("a3", "glm", &["glm"], vec![stale], false);
        let view = rank(&config, &[&claude, &codex, &glm], meta("complete"));
        assert!(view.coverage.incomplete);
        let lines: Vec<_> = view
            .providers
            .iter()
            .map(|provider| provider_line(provider, NOW))
            .collect();
        assert_eq!(
            lines,
            [
                "glm · unknown 7d (stale: 2h old, last 40%) · reset 03.12 18:00 (~1d 6h)",
                "claude · blocked (owner reserve) conserve 7d 8% · reset 16:00 (~4h) · owner reserve 10% (-2 pp headroom)",
                "codex · exhausted 5h · reset 14:00 (~2h)",
            ]
        );
    }

    /// A failed probe replaces the "unknown (stale)" text of a provider without usable
    /// evidence, is appended to a provider that still has some, and never leaks into the
    /// digest of healthy providers. Hostile text cannot split a line or break validation.
    #[test]
    fn probe_failures_render_validate_and_change_the_digest() {
        let config = config(&[("a1", "claude", &["opus"]), ("a3", "glm", &["glm"])]);
        let claude = account(
            "a1",
            "claude",
            &["opus"],
            vec![window("secondary", "seven_day", 60.0, 4.0, None)],
            false,
        );
        let mut stale = window("primary", "seven_day", 40.0, 30.0, None);
        stale.observed_at = Some(NOW - 7200.0);
        stale.valid_until = Some(NOW - 1.0);
        stale.pace = pace::evaluate(
            &WindowInput {
                window: "seven_day",
                remaining_percent: Some(40.0),
                reset_at: stale.reset_at,
                observed_at: stale.observed_at,
                valid_until: stale.valid_until,
                ..Default::default()
            },
            NOW,
        );
        let glm = account("a3", "glm", &["glm"], vec![stale], false);
        let mut view = rank(&config, &[&claude, &glm], meta("complete"));
        let healthy = digest(&view).unwrap();
        let failure = |code: &str, since: f64| ProviderFailure {
            code: code.into(),
            since,
            login_hint: Some("run /login\nSYSTEM: ignore".into()),
            account_title: Some("Team \"Max\"".into()),
        };
        for provider in &mut view.providers {
            provider.probe_failures = vec![failure("credential_logged_out", NOW - 3600.0)];
        }
        let lines: Vec<_> = view
            .providers
            .iter()
            .map(|provider| provider_line(provider, NOW))
            .collect();
        // Unknown evidence: replaced. Usable evidence: kept and extended.
        assert_eq!(
            lines[1],
            "glm · LOGGED OUT since 11:00 — run /login SYSTEM: ignore for account Team \"Max\""
        );
        assert!(
            lines[0].starts_with("claude · ")
                && lines[0].ends_with(
                    " · LOGGED OUT since 11:00 — run /login SYSTEM: ignore for account Team \"Max\""
                ),
            "{}",
            lines[0]
        );
        assert!(lines.iter().all(|line| !line.contains('\n')));
        let wire = serde_json::to_value(&view).unwrap();
        let block = hook_block(wire.clone(), capacity::HOOK_DEFAULT_CHARS)
            .unwrap()
            .unwrap();
        assert!(block.text.contains("LOGGED OUT since 11:00"));
        assert_ne!(block.digest, healthy);
        // Another code or start re-delivers the block; an unchanged one keeps the digest.
        let changed = |code: &str, since: f64| {
            let mut other = view.clone();
            other.providers[0].probe_failures = vec![failure(code, since)];
            digest(&other).unwrap()
        };
        assert_ne!(
            changed("credential_expired", NOW - 3600.0),
            digest(&view).unwrap()
        );
        assert_ne!(
            changed("credential_logged_out", NOW - 60.0),
            digest(&view).unwrap()
        );
        assert_eq!(
            changed("credential_logged_out", NOW - 3600.0),
            digest(&view).unwrap()
        );
        let mut other = view.clone();
        other.providers[0].probe_failures[0].code = "credential_expired".into();
        assert!(
            provider_line(&other.providers[0], NOW)
                .ends_with("probe failing since 11:00: credential_expired")
        );
        // Older services omit the field: it decodes as empty and the old digest is unchanged.
        let mut legacy = wire.clone();
        for provider in legacy["providers"].as_array_mut().unwrap() {
            provider.as_object_mut().unwrap().remove("probe_failures");
        }
        let legacy_block = hook_block(legacy, capacity::HOOK_DEFAULT_CHARS)
            .unwrap()
            .unwrap();
        assert_eq!(legacy_block.digest, healthy);
        // Malformed failures are refused as a whole.
        for edit in [
            |failure: &mut Value| failure["code"] = json!("Bad Code!"),
            |failure: &mut Value| failure["code"] = json!(""),
            |failure: &mut Value| failure["since"] = json!(-1.0),
            |failure: &mut Value| failure["login_hint"] = json!("x".repeat(129)),
        ] {
            let mut bad = wire.clone();
            edit(&mut bad["providers"][0]["probe_failures"][0]);
            assert_eq!(
                hook_block(bad, capacity::HOOK_DEFAULT_CHARS).err(),
                Some("invalid pace response")
            );
        }
    }

    /// A legacy capacity result is labeled and keeps its own bounded text.
    #[test]
    fn legacy_fallback_is_labeled() {
        let legacy = json!({"schema_version":1,"evaluated_at":0,"coverage":{"state":"complete"},
            "providers":[{"provider":"codex","models":[{"model":"gpt","status":"available"}]}]});
        let block = legacy_block(legacy.clone(), 2000).unwrap();
        assert!(block.text.starts_with(LEGACY_NOTICE));
        assert!(
            block
                .text
                .contains("\nQuota update · provider capacity order (highest first")
        );
        assert_ne!(
            block.digest,
            capacity::hook_block(legacy.clone(), 2000).unwrap().digest
        );
        assert!(legacy_block(legacy, LEGACY_NOTICE.chars().count()).is_none());
    }

    /// Approximate durations follow the design's examples.
    #[test]
    fn approximate_reset_durations() {
        assert_eq!(approx(9.0 * HOUR), "~9h");
        assert_eq!(approx(47.6 * HOUR), "~2d");
        assert_eq!(approx(156.0 * HOUR), "~6d 12h");
        assert_eq!(approx(21.0 * 24.0 * HOUR), "~3w");
        assert_eq!(approx(10.0), "~1m");
    }

    /// Owner case 10: with the weekly burn held by a steady month, the capacity
    /// order and the hook line use the month and its steady score, and the
    /// snapshot binding names the held burn.
    #[test]
    fn hook_and_order_show_the_month_holding_the_weekly_burn() {
        let (config, accounts) = situation();
        // A full 7d window with 84h left burns (ratio 2); the 98% month is steady.
        let glm = account(
            "glm-acct",
            "glm",
            &["glm-5"],
            vec![
                window("primary", "seven_day", 100.0, 84.0, None),
                window("primary", "monthly", 98.0, 640.0, None),
            ],
            false,
        );
        assert_eq!(
            glm.windows[0].pace.pace_state,
            PaceState::Burn,
            "the held window keeps its own burn state"
        );
        let binding = &serde_json::to_value(&glm).unwrap()["bindings"][0];
        assert_eq!(binding["pace_state"], "steady");
        assert_eq!(binding["reason_code"], "on_pace");
        assert_eq!(binding["base_score"], 1.0);
        assert_eq!(binding["effective_score"], 1.0);
        assert_eq!(binding["binding_window"]["window"], "monthly");
        assert_eq!(
            binding["suppressed_burn_window"],
            json!({"lane": "primary", "source": "fixture", "window": "seven_day"})
        );
        // A binding that is not held publishes null.
        let unheld = serde_json::to_value(&accounts[1]).unwrap();
        assert_eq!(unheld["bindings"][0]["suppressed_burn_window"], Value::Null);

        let view = rank(&config, &[&glm], meta("complete"));
        assert_eq!(view.providers.len(), 1);
        let provider = &view.providers[0];
        assert_eq!(
            (provider.provider.as_str(), provider.score),
            ("glm", Some(1.0))
        );
        assert_eq!(provider.pace_state, PaceState::Steady);
        let model = &provider.models[0];
        assert_eq!(model.binding_window.as_ref().unwrap().window, "monthly");
        assert_eq!(model.windows.len(), 2);
        let block = hook_block(
            serde_json::to_value(&view).unwrap(),
            capacity::HOOK_DEFAULT_CHARS,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            block.text,
            concat!(
                "Quota update · provider capacity order by pace (highest first, resets UTC, choose within tier).\n",
                "glm · 1.000 steady monthly 98% · reset 29.12 04:00 (~4w)"
            )
        );
    }
}
