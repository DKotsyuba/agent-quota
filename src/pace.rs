//! Pure quota pace metrics, window states and binding decisions (pace policy version 1).
//!
//! A window's pace compares its fresh remaining balance with even use until its
//! reset. Every function here is pure: it reads one observation, an optional
//! hysteresis anchor recorded at ingest and an evaluation clock. Reads never write
//! history or start collection; only ingest stores anchors.

use crate::forecast::{self, Forecast, Key, Sample};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Wire schema of the `pace_snapshot` and `pace_capacity` results.
pub(crate) const SCHEMA_VERSION: u8 = 1;
/// Version of the thresholds, scores and reserve rule below.
pub(crate) const POLICY_VERSION: u8 = 1;
/// Owner reserve of the shared Claude weekly window: no new start at or below it.
pub(crate) const OWNER_RESERVE_PERCENT: f64 = 10.0;
/// Upper bound between pace evaluations while scores drift with time.
pub(crate) const REFRESH_CAP_SECONDS: f64 = 300.0;
/// Accepted clock skew between a reset and its fixed period (2%).
const CLOCK_TOLERANCE: f64 = 0.02;
/// Monthly windows without provider metadata use a marked 30-day estimate.
const MONTH_ESTIMATE_SECONDS: f64 = 30.0 * 86_400.0;
/// The monthly estimate accepts resets up to 31 days away.
const MONTH_ESTIMATE_LIMIT_SECONDS: f64 = 31.0 * 86_400.0;
/// Quota's existing projection evidence rule: one hour of same-cycle history.
const MIN_PROJECTION_SPAN_SECONDS: f64 = 3600.0;
/// Conserve when at or below this pace ratio.
const CONSERVE_ENTRY_RATIO: f64 = 0.75;
/// A conserving window leaves conserve only at or above this ratio.
const CONSERVE_EXIT_RATIO: f64 = 0.90;
/// Burn entry ratio, together with [`BURN_ENTRY_SURPLUS_PP`].
const BURN_ENTRY_RATIO: f64 = 1.30;
/// Shortest cycle that may ask to burn surplus: weekly and longer windows only.
///
/// Burning a short (e.g. 5 h) window every cycle would exhaust the weekly allowance,
/// so short windows are at most steady (owner decision, 2026-12-03).
pub(crate) const MIN_BURN_PERIOD_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
/// Burn entry surplus above even use, in percentage points.
const BURN_ENTRY_SURPLUS_PP: f64 = 5.0;
/// A burning window holds burn while its ratio stays above this value.
const BURN_HOLD_RATIO: f64 = 1.15;
/// A burning window holds burn while its surplus stays at or above this value.
const BURN_HOLD_SURPLUS_PP: f64 = 3.0;
/// Upper bound of a provider-declared `min<N>` window, one leap year in minutes.
const MAX_PROVIDER_MINUTES: u64 = 527_040;

/// Pace state of one physical window or one binding decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PaceState {
    /// An active exhaustion latch or a fresh 0% balance.
    Exhausted,
    /// Missing, stale, future-dated, expired or unusable evidence.
    Unknown,
    /// Behind even use or projected to run out before reset.
    Conserve,
    /// Clear surplus that is likely to expire unused.
    Burn,
    /// Pace-computable and near even use.
    Steady,
}

impl PaceState {
    /// Returns the wire spelling, which is also the stored anchor value.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Exhausted => "exhausted",
            Self::Unknown => "unknown",
            Self::Conserve => "conserve",
            Self::Burn => "burn",
            Self::Steady => "steady",
        }
    }

    /// Parses a stored anchor value; unknown text yields no anchor.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "exhausted" => Self::Exhausted,
            "unknown" => Self::Unknown,
            "conserve" => Self::Conserve,
            "burn" => Self::Burn,
            "steady" => Self::Steady,
            _ => return None,
        })
    }
}

/// Whether a binding may receive a recommendation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Eligibility {
    /// Fresh complete evidence and every applicable owner policy permit a start.
    Eligible,
    /// Pace is unknown; only an unverified fallback for a verified owner policy.
    Unverified,
    /// Exhaustion or an owner policy blocks new starts.
    Blocked,
}

/// Projection evidence quality of one window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProjectionStatus {
    /// At least one hour of valid same-cycle burn history.
    Reliable,
    /// Thin or missing burn history; decisions are balance-only.
    InsufficientHistory,
    /// No pace-computable balance, reset or finite projection.
    Unavailable,
}

/// Cycle length of a recognized window name.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Period {
    /// Full cycle length in seconds.
    pub seconds: f64,
    /// `standard`, `provider_window` or `estimated_30d`.
    pub basis: &'static str,
    /// Largest accepted time to reset, including clock tolerance.
    pub limit: f64,
}

/// Returns the period of a normalized window name, or `None` when unrecognized.
///
/// `five_hour` and `seven_day` are fixed; Codex's provider-declared `min<N>`
/// windows use their stated minutes; `monthly` uses the marked 30-day estimate.
/// A period is never inferred from observed reset times.
pub(crate) fn period(window: &str) -> Option<Period> {
    let fixed = |seconds: f64, basis| Period {
        seconds,
        basis,
        limit: seconds * (1.0 + CLOCK_TOLERANCE),
    };
    match window {
        "five_hour" => Some(fixed(5.0 * 3600.0, "standard")),
        "seven_day" => Some(fixed(168.0 * 3600.0, "standard")),
        "monthly" => Some(Period {
            seconds: MONTH_ESTIMATE_SECONDS,
            basis: "estimated_30d",
            limit: MONTH_ESTIMATE_LIMIT_SECONDS,
        }),
        other => {
            let digits = other.strip_prefix("min")?;
            if digits.is_empty()
                || digits.starts_with('0')
                || !digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let minutes: u64 = digits.parse().ok()?;
            (1..=MAX_PROVIDER_MINUTES)
                .contains(&minutes)
                .then(|| fixed(minutes as f64 * 60.0, "provider_window"))
        }
    }
}

/// Safe public label of a window name.
pub(crate) fn label(window: &str) -> &str {
    match window {
        "five_hour" => "5h",
        "seven_day" => "7d",
        other => other,
    }
}

/// One latest physical-window observation and its evaluation context.
#[derive(Clone, Debug, Default)]
pub(crate) struct WindowInput<'a> {
    /// Normalized provider window name.
    pub window: &'a str,
    /// Latest raw remaining percentage.
    pub remaining_percent: Option<f64>,
    /// Protects the Claude shared weekly owner allowance.
    pub reserve_adjusted: bool,
    /// Fresh usable balance of a governing shared window, in percentage points.
    pub shared_cap_percent: Option<f64>,
    /// Latest raw reset time.
    pub reset_at: Option<f64>,
    /// Observation time of the latest sample.
    pub observed_at: Option<f64>,
    /// Validity bound of the latest sample.
    pub valid_until: Option<f64>,
    /// Same-cycle burn rate from the existing forecast, in pp/h.
    pub burn_percent_per_hour: Option<f64>,
    /// Span of that burn evidence in seconds.
    pub burn_span_seconds: Option<f64>,
    /// `Some(reset)` when an active exhaustion latch governs this exact window.
    pub latch: Option<Option<f64>>,
    /// State recorded at ingest for this exact window, sample and reset cycle.
    pub prior: Option<PaceState>,
}

/// Pace metrics, state and reason of one window at one evaluation time.
///
/// Every published number is finite; `None` means unknown or inapplicable.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct WindowPace {
    pub pace_state: PaceState,
    pub reason_code: &'static str,
    /// Fresh raw remaining percentage, or zero under an exhaustion latch.
    pub remaining_percent: Option<f64>,
    /// Fresh balance after the owner reserve or shared window cap.
    pub effective_remaining_percent: Option<f64>,
    /// Whether this window protects the Claude weekly owner allowance.
    pub reserve_adjusted: bool,
    pub period_seconds: Option<f64>,
    pub period_basis: Option<&'static str>,
    pub time_share: Option<f64>,
    pub even_remaining_percent: Option<f64>,
    pub pace_ratio: Option<f64>,
    pub surplus_pp: Option<f64>,
    pub burn_percent_per_hour: Option<f64>,
    /// Signed projected balance at reset; negative means run-out before reset.
    pub projected_left_pp: Option<f64>,
    pub projection_status: ProjectionStatus,
    /// `projection` or `balance_only` for a pace-computable window.
    pub decision_basis: Option<&'static str>,
    /// Projected run-out time from positive burn only.
    pub runout_at: Option<f64>,
    /// Dimensionless base score of a usable window.
    pub base_score: Option<f64>,
    /// Exclusive time at which evidence expires or a threshold can be crossed.
    pub state_until: Option<f64>,
}

impl WindowPace {
    /// An evidence-free result with a fixed state and reason.
    fn bare(state: PaceState, reason: &'static str) -> Self {
        Self {
            pace_state: state,
            reason_code: reason,
            remaining_percent: None,
            effective_remaining_percent: None,
            reserve_adjusted: false,
            period_seconds: None,
            period_basis: None,
            time_share: None,
            even_remaining_percent: None,
            pace_ratio: None,
            surplus_pp: None,
            burn_percent_per_hour: None,
            projected_left_pp: None,
            projection_status: ProjectionStatus::Unavailable,
            decision_basis: None,
            runout_at: None,
            base_score: None,
            state_until: None,
        }
    }
}

/// Returns `Some(value)` only for finite numbers.
fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// Rounds an ordering score to the three published decimals.
pub(crate) fn round_score(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Base score of a usable state: steady 1, conserve `0.5 + 0.25 min(1, r)`,
/// burn `1 + min(3, r - 1)(1 - time_share)`.
pub(crate) fn base_score(state: PaceState, ratio: f64, time_share: f64) -> Option<f64> {
    let score = match state {
        PaceState::Steady => 1.0,
        PaceState::Conserve => 0.5 + 0.25 * ratio.min(1.0),
        PaceState::Burn => 1.0 + (ratio - 1.0).min(3.0) * (1.0 - time_share),
        PaceState::Exhausted | PaceState::Unknown => return None,
    };
    finite(score)
}

/// Earliest future time at which a pure read could change this window's state.
///
/// With a fixed effective balance, each threshold has one crossing time.
/// `allowance` is the maximum spendable balance in percentage points.
fn next_crossing(
    remaining: f64,
    allowance: f64,
    reset: f64,
    period: f64,
    burn: Option<f64>,
    at: f64,
) -> Option<f64> {
    let mut candidates = vec![reset - period];
    for ratio in [
        CONSERVE_ENTRY_RATIO,
        CONSERVE_EXIT_RATIO,
        BURN_HOLD_RATIO,
        BURN_ENTRY_RATIO,
    ] {
        candidates.push(reset - remaining * period / (allowance * ratio));
    }
    for surplus in [BURN_HOLD_SURPLUS_PP, BURN_ENTRY_SURPLUS_PP] {
        if remaining > surplus {
            candidates.push(reset - (remaining - surplus) * period / allowance);
        }
    }
    if let Some(rate) = burn.filter(|rate| *rate > 0.0) {
        candidates.push(reset - 3600.0 * remaining / rate);
    }
    candidates
        .into_iter()
        .filter(|time| time.is_finite() && *time > at)
        .min_by(f64::total_cmp)
}

/// Evaluates raw exhaustion and freshness before pacing the spendable balance.
pub(crate) fn evaluate(input: &WindowInput<'_>, at: f64) -> WindowPace {
    use PaceState::{Burn, Conserve, Exhausted, Steady, Unknown};
    if let Some(reset) = input.latch {
        let mut pace = WindowPace::bare(Exhausted, "exhaustion_latched");
        pace.remaining_percent = Some(0.0);
        pace.effective_remaining_percent = Some(0.0);
        pace.reserve_adjusted = input.reserve_adjusted;
        pace.state_until = reset.and_then(finite);
        return pace;
    }
    if !at.is_finite() {
        return WindowPace::bare(Unknown, "invalid_metric");
    }
    let Some(observed) = input.observed_at.and_then(finite) else {
        return WindowPace::bare(Unknown, "missing_observation");
    };
    if observed > at {
        return WindowPace::bare(Unknown, "future_observation");
    }
    let Some(valid_until) = input
        .valid_until
        .and_then(finite)
        .filter(|v| *v >= observed)
    else {
        return WindowPace::bare(Unknown, "missing_observation");
    };
    if valid_until < at {
        return WindowPace::bare(Unknown, "stale_observation");
    }
    let reset = match input.reset_at {
        Some(value) if !value.is_finite() || value < 0.0 => {
            return WindowPace::bare(Unknown, "invalid_reset");
        }
        Some(value) if value <= at => return WindowPace::bare(Unknown, "reset_elapsed"),
        other => other,
    };
    let Some(remaining) = input
        .remaining_percent
        .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
    else {
        return WindowPace::bare(Unknown, "missing_balance");
    };
    let until = reset.map_or(valid_until, |reset| valid_until.min(reset));
    if remaining == 0.0 {
        let mut pace = WindowPace::bare(Exhausted, "no_remaining");
        pace.remaining_percent = Some(0.0);
        pace.effective_remaining_percent = Some(0.0);
        pace.reserve_adjusted = input.reserve_adjusted;
        pace.state_until = Some(until);
        return pace;
    }
    let mut pace = WindowPace::bare(Unknown, "missing_reset");
    pace.remaining_percent = Some(remaining);
    let reserve = if input.reserve_adjusted {
        OWNER_RESERVE_PERCENT
    } else {
        0.0
    };
    let allowance = 100.0 - reserve;
    let effective = (remaining - reserve).max(0.0);
    let effective = input
        .shared_cap_percent
        .map_or(effective, |cap| effective.min(cap));
    pace.effective_remaining_percent = Some(effective);
    pace.reserve_adjusted = input.reserve_adjusted;
    let Some(reset) = reset else {
        if remaining >= 99.5 {
            let ratio = remaining / 100.0;
            pace.pace_state = Steady;
            pace.reason_code = "idle_window";
            if let Some(period) = period(input.window) {
                pace.period_seconds = Some(period.seconds);
                pace.period_basis = Some(period.basis);
            }
            pace.time_share = Some(1.0);
            pace.even_remaining_percent = Some(100.0);
            pace.pace_ratio = Some(ratio);
            pace.surplus_pp = Some(remaining - 100.0);
            pace.decision_basis = Some("balance_only");
            pace.base_score = base_score(Steady, ratio, 1.0);
            pace.state_until = Some(until);
        }
        return pace;
    };
    let Some(period) = period(input.window) else {
        pace.reason_code = "missing_period";
        return pace;
    };
    pace.period_seconds = Some(period.seconds);
    pace.period_basis = Some(period.basis);
    let hours_left = (reset - at) / 3600.0;
    if reset - at > period.limit {
        pace.reason_code = "reset_outside_period";
        return pace;
    }
    let time_share = ((reset - at) / period.seconds).min(1.0);
    let even = allowance * time_share;
    let (Some(time_share), Some(even), Some(ratio), Some(surplus)) = (
        finite(time_share),
        finite(even),
        finite(effective / even),
        finite(effective - even),
    ) else {
        pace.reason_code = "invalid_metric";
        return pace;
    };
    pace.time_share = Some(time_share);
    pace.even_remaining_percent = Some(even);
    pace.pace_ratio = Some(ratio);
    pace.surplus_pp = Some(surplus);
    let burn = input
        .burn_percent_per_hour
        .filter(|rate| rate.is_finite() && *rate >= 0.0);
    pace.burn_percent_per_hour = burn;
    let reliable = burn.is_some()
        && input
            .burn_span_seconds
            .is_some_and(|span| span.is_finite() && span >= MIN_PROJECTION_SPAN_SECONDS);
    let projected = burn.and_then(|rate| finite(effective - rate * hours_left));
    pace.projected_left_pp = projected;
    pace.projection_status = match (reliable, projected) {
        (true, Some(_)) => ProjectionStatus::Reliable,
        _ => ProjectionStatus::InsufficientHistory,
    };
    pace.runout_at = burn
        .filter(|rate| *rate > 0.0)
        .and_then(|rate| finite(at + effective / rate * 3600.0));
    let reliable_projection = projected.filter(|_| reliable);
    pace.decision_basis = Some(if reliable_projection.is_some() {
        "projection"
    } else {
        "balance_only"
    });
    let negative = reliable_projection.is_some_and(|left| left < 0.0);
    let (state, reason) = if negative {
        (Conserve, "projected_runout")
    } else if ratio <= CONSERVE_ENTRY_RATIO
        || (input.prior == Some(Conserve) && ratio < CONSERVE_EXIT_RATIO)
    {
        (Conserve, "behind_even_pace")
    } else if period.seconds >= MIN_BURN_PERIOD_SECONDS
        && ((ratio >= BURN_ENTRY_RATIO && surplus >= BURN_ENTRY_SURPLUS_PP)
            || (input.prior == Some(Burn)
                && ratio > BURN_HOLD_RATIO
                && surplus >= BURN_HOLD_SURPLUS_PP))
    {
        (Burn, "surplus_before_reset")
    } else {
        (Steady, "on_pace")
    };
    pace.pace_state = state;
    pace.reason_code = reason;
    pace.base_score = base_score(state, ratio, time_share);
    if pace.base_score.is_none() {
        pace.pace_state = Unknown;
        pace.reason_code = "invalid_metric";
        return pace;
    }
    pace.state_until = Some(
        next_crossing(effective, allowance, reset, period.seconds, burn, at)
            .map_or(until, |crossing| crossing.min(until)),
    );
    pace
}

/// Builds the evaluation input of `latest` from its same-cycle forecast.
fn input_from<'a>(
    window: &'a str,
    latest: &Sample,
    forecast: &Forecast,
    prior: Option<PaceState>,
) -> WindowInput<'a> {
    WindowInput {
        window,
        remaining_percent: latest.remaining_percent,
        reset_at: latest.reset_at,
        observed_at: latest.observed_at,
        valid_until: latest.valid_until,
        burn_percent_per_hour: forecast.burn_percent_per_hour.filter(|_| forecast.known),
        burn_span_seconds: forecast.burn_span_seconds.filter(|_| forecast.known),
        latch: None,
        prior,
        ..Default::default()
    }
}

/// Hysteresis anchor stored at ingest for one exact physical window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Anchor {
    /// Observation time of the sample the state belongs to.
    pub observed_at: f64,
    /// Reset identity of that sample.
    pub reset_at: Option<f64>,
    /// State at that observation time.
    pub state: PaceState,
}

impl Anchor {
    /// Returns the anchored state when it belongs to exactly this sample and reset cycle.
    pub(crate) fn prior_for(
        &self,
        observed_at: Option<f64>,
        reset_at: Option<f64>,
    ) -> Option<PaceState> {
        (observed_at == Some(self.observed_at) && reset_at == self.reset_at).then_some(self.state)
    }
}

/// Computes the anchor to store for an accepted observation `new` of one window.
///
/// `old` is the window's newest-first history before `new` and `anchor` its
/// stored anchor. The old sample's state is first advanced to the new
/// observation time, using its own anchor; that state then anchors the new
/// sample. A reset identity change or a validity gap clears the anchor. Returns
/// `None` when `new` is older than the stored latest sample, which keeps the anchor.
pub(crate) fn ingest_anchor(
    key: &Key,
    old: &[Sample],
    anchor: Option<Anchor>,
    new: &Sample,
) -> Option<Anchor> {
    let at = new.observed_at.and_then(finite)?;
    let window = key.window.as_str();
    let prior = match old.first() {
        None => None,
        Some(latest) if latest.observed_at.is_some_and(|observed| observed > at) => return None,
        Some(latest) => {
            let continuous = latest.valid_until.is_some_and(|valid| valid >= at)
                && forecast::same_cycle(latest, new);
            continuous.then(|| {
                let prior =
                    anchor.and_then(|anchor| anchor.prior_for(latest.observed_at, latest.reset_at));
                let predicted = forecast::forecast(key, old, at);
                evaluate(&input_from(window, latest, &predicted, prior), at).pace_state
            })
        }
    };
    let mut history = Vec::with_capacity(old.len() + 1);
    history.push(new.clone());
    history.extend_from_slice(old);
    let predicted = forecast::forecast(key, &history, at);
    let state = evaluate(&input_from(window, new, &predicted, prior), at).pace_state;
    Some(Anchor {
        observed_at: at,
        reset_at: new.reset_at,
        state,
    })
}

/// One governing window offered to [`binding_selection`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Governing<'a> {
    /// Exact `(lane, source, window)` identity, used as the final tie-break.
    pub key: (&'a str, &'a str, &'a str),
    /// Reset of the window, when known.
    pub reset_at: Option<f64>,
    /// Pace of the window at the evaluation time.
    pub pace: &'a WindowPace,
}

/// Orders windows by earliest reset (unknown last), then exact key.
fn reset_then_key(left: &Governing<'_>, right: &Governing<'_>) -> Ordering {
    left.reset_at
        .is_none()
        .cmp(&right.reset_at.is_none())
        .then_with(|| {
            left.reset_at
                .unwrap_or(f64::INFINITY)
                .total_cmp(&right.reset_at.unwrap_or(f64::INFINITY))
        })
        .then_with(|| left.key.cmp(&right.key))
}

/// The windows a binding decision is derived from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    /// Index of the window that decides the binding, or `None` without windows.
    pub binding: Option<usize>,
    /// Index of the burn window with the highest score that the steady binding
    /// window holds, or `None` when a burn window binds or none burns.
    pub suppressed_burn: Option<usize>,
}

/// Returns whether `other` governs a longer cycle than `window`.
///
/// The comparison is strict, so equal periods never block each other. An
/// unknown period on either side counts as longer, to be conservative.
fn longer_than(other: &Governing<'_>, window: &Governing<'_>) -> bool {
    match (other.pace.period_seconds, window.pace.period_seconds) {
        (Some(longer), Some(shorter)) => longer > shorter,
        _ => true,
    }
}

/// Returns whether the burn window at `index` may bind: every longer governing
/// window burns too.
fn burn_released(windows: &[Governing<'_>], index: usize) -> bool {
    let window = &windows[index];
    windows
        .iter()
        .filter(|other| longer_than(other, window))
        .all(|other| other.pace.pace_state == PaceState::Burn)
}

/// Orders burn windows by highest score, then earliest reset and exact key.
fn highest_burn(windows: &[Governing<'_>], left: usize, right: usize) -> Ordering {
    let score = |window: &Governing<'_>| window.pace.base_score.unwrap_or(0.0);
    score(&windows[right])
        .total_cmp(&score(&windows[left]))
        .then_with(|| reset_then_key(&windows[left], &windows[right]))
}

/// Selects the window that decides a binding and the burn window it holds.
///
/// Exhausted applies first, then unknown, then conserve (lowest score). A burn
/// window binds only when every longer governing window burns too, and the
/// highest burn score binds then. Otherwise the longest steady window binds
/// (earliest reset among equal periods) and holds the burn window with the
/// highest score. Ties use the earliest reset, then the exact key.
pub(crate) fn binding_selection(windows: &[Governing<'_>]) -> Selection {
    let in_state = |state: PaceState| {
        windows
            .iter()
            .enumerate()
            .filter(move |(_, window)| window.pace.pace_state == state)
    };
    for state in [PaceState::Exhausted, PaceState::Unknown] {
        if let Some((index, _)) =
            in_state(state).min_by(|(_, left), (_, right)| reset_then_key(left, right))
        {
            return Selection {
                binding: Some(index),
                suppressed_burn: None,
            };
        }
    }
    let score = |window: &Governing<'_>| window.pace.base_score.unwrap_or(0.0);
    if let Some((index, _)) = in_state(PaceState::Conserve).min_by(|(_, left), (_, right)| {
        score(left)
            .total_cmp(&score(right))
            .then_with(|| reset_then_key(left, right))
    }) {
        return Selection {
            binding: Some(index),
            suppressed_burn: None,
        };
    }
    let burning: Vec<usize> = in_state(PaceState::Burn).map(|(index, _)| index).collect();
    // A burn window may bind only when every longer governing window burns too.
    if let Some(index) = burning
        .iter()
        .copied()
        .filter(|index| burn_released(windows, *index))
        .min_by(|left, right| highest_burn(windows, *left, *right))
    {
        return Selection {
            binding: Some(index),
            suppressed_burn: None,
        };
    }
    let Some(binding) = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| window.pace.pace_state != PaceState::Burn)
        // The longest window decides a steady binding (owner: priority always comes
        // from the larger window); ties use the earliest reset.
        .min_by(|(_, left), (_, right)| {
            let period =
                |window: &Governing<'_>| window.pace.period_seconds.unwrap_or(f64::INFINITY);
            period(right)
                .total_cmp(&period(left))
                .then_with(|| reset_then_key(left, right))
        })
        .map(|(index, _)| index)
    else {
        return Selection {
            binding: None,
            suppressed_burn: None,
        };
    };
    // The held burn is the one that would have bound: the highest burn score.
    Selection {
        binding: Some(binding),
        suppressed_burn: burning
            .iter()
            .copied()
            .min_by(|left, right| highest_burn(windows, *left, *right)),
    }
}

/// Claude owner reserve evidence of one subscription.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct OwnerReserve {
    /// Reserve threshold; starts are blocked at or below it.
    pub threshold_percent: f64,
    /// `clear`, `blocked` or `unverified`.
    pub status: String,
    /// Fresh raw remaining percentage of the shared weekly window.
    pub remaining_percent: Option<f64>,
    /// Signed points above the reserve now.
    pub headroom_pp: Option<f64>,
    /// Signed points above the reserve at reset, from a reliable projection.
    pub projected_headroom_pp: Option<f64>,
}

/// Evaluates the owner reserve from the shared weekly windows of a Claude subscription.
///
/// Every candidate must be fresh; otherwise the reserve is unverified. The most
/// constrained fresh counter decides, and raw remaining at or below the
/// threshold blocks new starts independently of pace.
pub(crate) fn owner_reserve(candidates: &[&WindowPace]) -> OwnerReserve {
    let unverified = OwnerReserve {
        threshold_percent: OWNER_RESERVE_PERCENT,
        status: "unverified".into(),
        remaining_percent: None,
        headroom_pp: None,
        projected_headroom_pp: None,
    };
    if candidates.is_empty()
        || candidates
            .iter()
            .any(|pace| pace.pace_state == PaceState::Unknown || pace.remaining_percent.is_none())
    {
        return unverified;
    }
    let Some(window) = candidates.iter().min_by(|left, right| {
        left.remaining_percent
            .unwrap_or(0.0)
            .total_cmp(&right.remaining_percent.unwrap_or(0.0))
    }) else {
        return unverified;
    };
    let remaining = window.remaining_percent.unwrap_or(0.0);
    let projected = window
        .projected_left_pp
        .filter(|_| window.projection_status == ProjectionStatus::Reliable);
    OwnerReserve {
        threshold_percent: OWNER_RESERVE_PERCENT,
        status: if remaining <= OWNER_RESERVE_PERCENT {
            "blocked"
        } else {
            "clear"
        }
        .into(),
        remaining_percent: Some(remaining),
        headroom_pp: finite(remaining - OWNER_RESERVE_PERCENT),
        projected_headroom_pp: projected.and_then(|left| {
            // The adjusted projection starts at max(raw - reserve, 0).
            if window.reserve_adjusted {
                finite(left + (remaining - OWNER_RESERVE_PERCENT).min(0.0))
            } else {
                finite(left - OWNER_RESERVE_PERCENT)
            }
        }),
    }
}

/// Decision of one binding (provider, account and offered/native model).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Decision {
    pub pace_state: PaceState,
    pub eligibility: Eligibility,
    pub reason_code: &'static str,
    pub base_score: Option<f64>,
    /// Active owner priority factor; 1 without a rule or for an exclusion.
    pub effective_multiplier: f64,
    /// Rounded `base_score * effective_multiplier` of an eligible binding.
    pub effective_score: Option<f64>,
    /// Exclusive time until which every governing window keeps its evidence and state.
    pub valid_until: Option<f64>,
    /// Owner reserve applicable to this binding.
    pub reserve: Option<OwnerReserve>,
    /// Expiry of the active owner priority rule; null without a rule or for `forever`.
    pub priority_expires_at: Option<f64>,
}

/// Aggregates governing windows and the optional owner reserve into one decision.
///
/// Returns the decision and the [`Selection`] of its binding window.
pub(crate) fn decide(
    windows: &[Governing<'_>],
    reserve: Option<OwnerReserve>,
) -> (Decision, Selection) {
    let selection = binding_selection(windows);
    let (state, reason, base) = match selection.binding.map(|index| windows[index].pace) {
        Some(pace) => (pace.pace_state, pace.reason_code, pace.base_score),
        None => (PaceState::Unknown, "missing_observation", None),
    };
    let valid_until = if matches!(state, PaceState::Unknown) {
        None
    } else {
        windows
            .iter()
            .filter_map(|window| window.pace.state_until)
            .min_by(f64::total_cmp)
    };
    let reserve_status = reserve.as_ref().map(|reserve| reserve.status.as_str());
    let (eligibility, reason) = match (state, reserve_status) {
        (PaceState::Exhausted, _) => (Eligibility::Blocked, reason),
        (_, Some("blocked")) => (Eligibility::Blocked, "owner_reserve"),
        (_, Some("clear") | None) if state == PaceState::Unknown => {
            (Eligibility::Unverified, reason)
        }
        (_, Some("clear") | None) => (Eligibility::Eligible, reason),
        (_, Some(_)) => (Eligibility::Blocked, "owner_reserve_unverified"),
    };
    let multiplier = 1.0;
    let effective_score = (eligibility == Eligibility::Eligible)
        .then(|| base.map(|score| round_score(score * multiplier)))
        .flatten()
        .and_then(finite);
    (
        Decision {
            pace_state: state,
            eligibility,
            reason_code: reason,
            base_score: base,
            effective_multiplier: multiplier,
            effective_score,
            valid_until,
            reserve,
            priority_expires_at: None,
        },
        selection,
    )
}

/// An owner priority rule that is active at the evaluation time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PriorityRule {
    /// Factor in 0.5..=3.0 applied to the base score; ignored when excluded.
    pub multiplier: f64,
    /// "Do not use": blocks the binding and takes precedence over any factor.
    pub excluded: bool,
    /// Exclusive end of the rule, or none for a rule without expiry.
    pub expires_at: Option<f64>,
}

/// Applies an active owner rule to a decided binding.
///
/// An excluded binding becomes `blocked` with `owner_excluded` and loses its
/// effective score. Otherwise the factor scales the base score of an eligible
/// binding; blocked or unverified bindings keep a null effective score.
pub(crate) fn apply_priority(decision: &mut Decision, rule: Option<&PriorityRule>) {
    let Some(rule) = rule else {
        return;
    };
    decision.priority_expires_at = rule.expires_at;
    if rule.excluded {
        decision.eligibility = Eligibility::Blocked;
        decision.reason_code = "owner_excluded";
        decision.effective_score = None;
        return;
    }
    decision.effective_multiplier = rule.multiplier;
    decision.effective_score = (decision.eligibility == Eligibility::Eligible)
        .then(|| {
            decision
                .base_score
                .map(|score| round_score(score * rule.multiplier))
        })
        .flatten()
        .and_then(finite);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Explicit regression assertions")]
mod tests {
    use super::*;

    const HOUR: f64 = 3600.0;
    const DAY: f64 = 86_400.0;
    const NOW: f64 = 1_800_000_000.0;

    /// A fresh window observed at `NOW` with `remaining` and `hours` to reset.
    fn input(window: &str, remaining: f64, hours: f64) -> WindowInput<'_> {
        WindowInput {
            window,
            remaining_percent: Some(remaining),
            reset_at: Some(NOW + hours * HOUR),
            observed_at: Some(NOW),
            valid_until: Some(NOW + 900.0),
            ..Default::default()
        }
    }

    /// Adds reliable burn history to an input.
    fn with_burn(mut input: WindowInput<'_>, rate: f64) -> WindowInput<'_> {
        input.burn_percent_per_hour = Some(rate);
        input.burn_span_seconds = Some(2.0 * HOUR);
        input
    }

    /// Asserts a value within one thousandth.
    fn close(actual: Option<f64>, expected: f64) {
        let actual = actual.unwrap();
        assert!((actual - expected).abs() < 1e-3, "{actual} != {expected}");
    }

    /// The design's four worked examples, including the reserve-aware Claude case.
    #[test]
    fn worked_examples() {
        let raw = with_burn(input("seven_day", 13.0, 9.0), 0.3);
        let ordinary = evaluate(&raw, NOW);
        assert_eq!(ordinary.pace_state, PaceState::Burn);
        close(ordinary.effective_remaining_percent, 13.0);
        close(ordinary.pace_ratio, 2.427);
        close(ordinary.projected_left_pp, 10.3);
        let claude = evaluate(
            &WindowInput {
                reserve_adjusted: true,
                ..raw
            },
            NOW,
        );
        assert_eq!(claude.pace_state, PaceState::Conserve);
        assert_eq!(claude.reason_code, "behind_even_pace");
        close(claude.even_remaining_percent, 4.821);
        close(claude.pace_ratio, 0.622);
        close(claude.projected_left_pp, 0.3);
        assert_eq!(claude.projection_status, ProjectionStatus::Reliable);
        assert_eq!(claude.decision_basis, Some("projection"));
        close(claude.base_score.map(round_score), 0.656);
        let reserve = owner_reserve(&[&claude]);
        assert_eq!(reserve.status, "clear");
        close(reserve.headroom_pp, 3.0);
        close(reserve.projected_headroom_pp, 0.3);
        let (decision, _) = decide(
            &[Governing {
                key: ("secondary", "src", "seven_day"),
                reset_at: Some(NOW + 9.0 * HOUR),
                pace: &claude,
            }],
            Some(reserve),
        );
        assert_eq!(decision.eligibility, Eligibility::Eligible);
        assert_eq!(decision.effective_score, Some(0.656));

        let glm = evaluate(&input("seven_day", 74.0, 48.0), NOW);
        assert_eq!(glm.pace_state, PaceState::Burn);
        close(glm.even_remaining_percent, 28.571);
        close(glm.pace_ratio, 2.59);
        assert_eq!(glm.decision_basis, Some("balance_only"));
        close(glm.base_score.map(round_score), 2.136);

        let codex = evaluate(&input("seven_day", 95.0, 6.5 * 24.0), NOW);
        assert_eq!(codex.pace_state, PaceState::Steady);
        close(codex.even_remaining_percent, 92.857);
        close(codex.pace_ratio, 1.023);
        assert_eq!(codex.base_score, Some(1.0));

        let opencode = evaluate(&input("monthly", 3.0, 21.0 * 24.0), NOW);
        assert_eq!(opencode.pace_state, PaceState::Conserve);
        assert_eq!(opencode.reason_code, "behind_even_pace");
        assert_eq!(opencode.period_basis, Some("estimated_30d"));
        close(opencode.even_remaining_percent, 70.0);
        close(opencode.pace_ratio, 0.043);
        close(opencode.base_score.map(round_score), 0.511);
    }

    /// Full weekly quota starts at even pace after accounting for the reserve.
    #[test]
    fn full_reserved_window_starts_on_pace() {
        let pace = evaluate(
            &WindowInput {
                reserve_adjusted: true,
                ..input("seven_day", 100.0, 168.0)
            },
            NOW,
        );
        assert_eq!(pace.pace_state, PaceState::Steady);
        assert_eq!(pace.remaining_percent, Some(100.0));
        assert_eq!(pace.effective_remaining_percent, Some(90.0));
        assert_eq!(pace.even_remaining_percent, Some(90.0));
        assert_eq!(pace.pace_ratio, Some(1.0));
    }

    /// Entry thresholds are inclusive at their stated edges.
    #[test]
    fn threshold_edges() {
        // 7d with 84h left: even use is exactly 50%.
        let state = |remaining: f64, prior| {
            let mut value = input("seven_day", remaining, 84.0);
            value.prior = prior;
            evaluate(&value, NOW).pace_state
        };
        assert_eq!(state(37.5, None), PaceState::Conserve); // ratio 0.75
        assert_eq!(state(37.51, None), PaceState::Steady);
        assert_eq!(state(65.0, None), PaceState::Burn); // ratio 1.30, surplus 15
        assert_eq!(state(64.99, None), PaceState::Steady);
        // Conserve exits only at ratio >= 0.90.
        assert_eq!(state(44.99, Some(PaceState::Conserve)), PaceState::Conserve);
        assert_eq!(state(45.0, Some(PaceState::Conserve)), PaceState::Steady);
        // Burn holds while ratio > 1.15 and surplus >= 3.
        assert_eq!(state(57.6, Some(PaceState::Burn)), PaceState::Burn);
        assert_eq!(state(57.5, Some(PaceState::Burn)), PaceState::Steady);
        assert_eq!(state(57.6, Some(PaceState::Steady)), PaceState::Steady);
        // The surplus condition binds near reset: 7d window with 8.4h left (even 5%).
        let near = |remaining: f64, prior| {
            let mut value = input("seven_day", remaining, 8.4);
            value.prior = prior;
            evaluate(&value, NOW).pace_state
        };
        assert_eq!(near(10.0, None), PaceState::Burn); // surplus exactly 5
        assert_eq!(near(9.99, None), PaceState::Steady);
        assert_eq!(near(8.0, Some(PaceState::Burn)), PaceState::Burn); // surplus exactly 3
        assert_eq!(near(7.99, Some(PaceState::Burn)), PaceState::Steady);
        // A conserving anchor does not force conserve once the ratio recovers.
        assert_eq!(near(10.0, Some(PaceState::Conserve)), PaceState::Burn);
        // Burn needs a cycle of at least 7 days: the same 20x ratio near reset
        // stays steady on a shorter window, even one minute short of a week.
        let edge = |window: &'static str, prior| {
            let mut value = input(window, 100.0, 0.05 * period(window).unwrap().seconds / HOUR);
            value.prior = prior;
            evaluate(&value, NOW).pace_state
        };
        assert_eq!(edge("five_hour", Some(PaceState::Burn)), PaceState::Steady);
        assert_eq!(edge("min10079", Some(PaceState::Burn)), PaceState::Steady);
        assert_eq!(edge("min10080", None), PaceState::Burn);
    }

    /// A reliable negative projection conserves immediately, even with surplus.
    #[test]
    fn projection_runout_and_thin_history() {
        let negative = evaluate(&with_burn(input("seven_day", 80.0, 48.0), 2.0), NOW);
        assert_eq!(negative.pace_state, PaceState::Conserve);
        assert_eq!(negative.reason_code, "projected_runout");
        close(negative.projected_left_pp, -16.0);
        close(negative.runout_at, NOW + 40.0 * HOUR);
        let mut prior_burn = with_burn(input("seven_day", 80.0, 48.0), 2.0);
        prior_burn.prior = Some(PaceState::Burn);
        assert_eq!(evaluate(&prior_burn, NOW).pace_state, PaceState::Conserve);
        // Conserve exit requires a nonnegative reliable projection.
        let mut recovering = with_burn(input("seven_day", 50.0, 84.0), 0.7);
        recovering.prior = Some(PaceState::Conserve);
        assert_eq!(evaluate(&recovering, NOW).pace_state, PaceState::Conserve);
        // Thin history: the same rate under one hour is balance-only and burn.
        let mut thin = with_burn(input("seven_day", 80.0, 48.0), 2.0);
        thin.burn_span_seconds = Some(HOUR - 1.0);
        let thin = evaluate(&thin, NOW);
        assert_eq!(thin.pace_state, PaceState::Burn);
        assert_eq!(
            thin.projection_status,
            ProjectionStatus::InsufficientHistory
        );
        assert_eq!(thin.decision_basis, Some("balance_only"));
        // Zero burn publishes no run-out time.
        let idle = evaluate(&with_burn(input("seven_day", 80.0, 48.0), 0.0), NOW);
        assert_eq!(idle.runout_at, None);
        close(idle.projected_left_pp, 80.0);
    }

    /// Exhaustion first, then unknown evidence with preserved reasons.
    #[test]
    fn exhausted_and_unknown_reasons() {
        let mut latched = input("seven_day", 50.0, 10.0);
        latched.latch = Some(Some(NOW + 10.0 * HOUR));
        let latched = evaluate(&latched, NOW);
        assert_eq!(latched.pace_state, PaceState::Exhausted);
        assert_eq!(latched.reason_code, "exhaustion_latched");
        assert_eq!(latched.state_until, Some(NOW + 10.0 * HOUR));
        let zero = evaluate(&input("five_hour", 0.0, 1.0), NOW);
        assert_eq!(
            (zero.pace_state, zero.reason_code),
            (PaceState::Exhausted, "no_remaining")
        );
        let reason = |value: WindowInput<'_>| evaluate(&value, NOW).reason_code;
        let mut stale = input("five_hour", 50.0, 1.0);
        stale.observed_at = Some(NOW - 900.0);
        stale.valid_until = Some(NOW - 1.0);
        assert_eq!(reason(stale), "stale_observation");
        let mut future = input("five_hour", 50.0, 1.0);
        future.observed_at = Some(NOW + 1.0);
        assert_eq!(reason(future), "future_observation");
        let mut missing = input("five_hour", 50.0, 1.0);
        missing.valid_until = None;
        assert_eq!(reason(missing), "missing_observation");
        let mut no_reset = input("five_hour", 50.0, 1.0);
        no_reset.reset_at = None;
        assert_eq!(reason(no_reset), "missing_reset");
        let no_reset = |remaining_percent, valid_until| WindowInput {
            remaining_percent: Some(remaining_percent),
            reset_at: None,
            valid_until: Some(valid_until),
            ..input("five_hour", 100.0, 1.0)
        };
        assert_eq!(reason(no_reset(99.49, NOW + 900.0)), "missing_reset");
        assert_eq!(reason(no_reset(99.5, NOW + 900.0)), "idle_window");
        let stale_idle = WindowInput {
            observed_at: Some(NOW - 900.0),
            ..no_reset(100.0, NOW - 1.0)
        };
        assert_eq!(reason(stale_idle), "stale_observation");
        let mut elapsed = input("five_hour", 0.0, 1.0);
        elapsed.reset_at = Some(NOW);
        assert_eq!(reason(elapsed), "reset_elapsed");
        assert_eq!(reason(input("min60", 100.0, 1.0)), "on_pace");
        assert_eq!(reason(input("hour", 50.0, 1.0)), "missing_period");
        assert_eq!(reason(input("min060", 50.0, 1.0)), "missing_period");
        // 2% tolerance: up to 5.1h is accepted and bounded to share 1, beyond is rejected.
        let edge = evaluate(&input("five_hour", 50.0, 5.09), NOW);
        assert_eq!(edge.time_share, Some(1.0));
        assert_eq!(
            reason(input("five_hour", 50.0, 5.11)),
            "reset_outside_period"
        );
        assert_eq!(reason(input("monthly", 100.0, 31.0 * 24.0)), "on_pace");
        assert_eq!(
            reason(input("monthly", 50.0, 31.0 * 24.0 + 0.1)),
            "reset_outside_period"
        );
        let mut nan = input("five_hour", 50.0, 1.0);
        nan.remaining_percent = Some(f64::NAN);
        assert_eq!(reason(nan), "missing_balance");
    }

    /// Unrepresentable metrics never publish infinities.
    #[test]
    fn overflow_is_unknown_or_unpublished() {
        let mut tiny = input("five_hour", 50.0, 0.0);
        tiny.reset_at = Some(NOW + f64::MIN_POSITIVE);
        tiny.observed_at = Some(NOW);
        let pace = evaluate(&tiny, NOW);
        // NOW + MIN_POSITIVE == NOW, so the reset is already elapsed.
        assert_eq!(pace.reason_code, "reset_elapsed");
        let mut subnormal = input("five_hour", 50.0, 0.0);
        subnormal.reset_at = Some(1e-310);
        subnormal.observed_at = Some(0.0);
        subnormal.valid_until = Some(1.0);
        let pace = evaluate(&subnormal, 0.0);
        assert_eq!(pace.pace_state, PaceState::Unknown);
        assert_eq!(pace.reason_code, "invalid_metric");
        let huge = evaluate(&with_burn(input("seven_day", 50.0, 84.0), f64::MAX), NOW);
        assert_eq!(huge.projected_left_pp, None);
        assert_eq!(
            huge.projection_status,
            ProjectionStatus::InsufficientHistory
        );
        assert!(huge.runout_at.is_some_and(f64::is_finite));
        let infinite = evaluate(
            &with_burn(input("seven_day", 50.0, 84.0), f64::INFINITY),
            NOW,
        );
        assert_eq!(infinite.burn_percent_per_hour, None);
    }

    /// Pure reads change state as time passes; `state_until` bounds the next crossing.
    #[test]
    fn fake_clock_crossings() {
        let mut value = input("seven_day", 30.0, 60.0);
        value.valid_until = Some(NOW + 2.0 * DAY);
        let start = evaluate(&value, NOW);
        assert_eq!(start.pace_state, PaceState::Steady); // ratio 0.84
        // The first crossing is ratio 0.90, reached when H = 30*168/90 h.
        close(start.state_until, NOW + (60.0 - 30.0 * 168.0 / 90.0) * HOUR);
        let at = NOW + (60.0 - 30.0 * 168.0 / 130.0) * HOUR;
        assert_eq!(evaluate(&value, at + 1.0).pace_state, PaceState::Burn);
        assert_eq!(evaluate(&value, at - 1.0).pace_state, PaceState::Steady);
    }

    /// Exhausted, unknown, conserve and burn bind in order, with steady permitting burn.
    #[test]
    fn binding_order_across_windows() {
        let five = evaluate(&input("five_hour", 60.0, 3.0), NOW); // steady
        let week = evaluate(&input("seven_day", 74.0, 48.0), NOW); // burn
        let month = evaluate(&input("monthly", 3.0, 21.0 * 24.0), NOW); // conserve
        let zero = evaluate(&input("five_hour", 0.0, 3.0), NOW);
        let mut stale = input("five_hour", 60.0, 3.0);
        stale.observed_at = Some(NOW - 900.0);
        stale.valid_until = Some(NOW - 1.0);
        let stale = evaluate(&stale, NOW);
        let governing = |items: &[(&'static str, &'static str, &WindowPace)]| {
            let windows: Vec<_> = items
                .iter()
                .map(|(lane, name, pace)| Governing {
                    key: (lane, "src", name),
                    reset_at: Some(NOW),
                    pace,
                })
                .collect();
            let (decision, index) = decide(&windows, None);
            (
                decision,
                index.binding.map(|index| windows[index].key.2.to_owned()),
            )
        };
        let (decision, bound) = governing(&[("p", "five_hour", &five), ("p", "seven_day", &week)]);
        assert_eq!(decision.pace_state, PaceState::Burn);
        assert_eq!(bound.as_deref(), Some("seven_day"));
        let (decision, bound) = governing(&[
            ("p", "five_hour", &five),
            ("p", "seven_day", &week),
            ("p", "monthly", &month),
        ]);
        assert_eq!(decision.pace_state, PaceState::Conserve);
        assert_eq!(bound.as_deref(), Some("monthly"));
        let (decision, bound) = governing(&[("p", "seven_day", &week), ("p", "five_hour", &zero)]);
        assert_eq!(decision.pace_state, PaceState::Exhausted);
        assert_eq!(decision.eligibility, Eligibility::Blocked);
        assert_eq!(bound.as_deref(), Some("five_hour"));
        let (decision, _) = governing(&[("p", "seven_day", &week), ("p", "five_hour", &stale)]);
        assert_eq!(decision.pace_state, PaceState::Unknown);
        assert_eq!(decision.eligibility, Eligibility::Unverified);
        assert_eq!(decision.reason_code, "stale_observation");
        assert_eq!(decision.effective_score, None);
        let (decision, _) = governing(&[]);
        assert_eq!(decision.reason_code, "missing_observation");
        // Equal burn scores tie on the exact key.
        let (_, bound) = governing(&[("b", "seven_day", &week), ("a", "seven_day_b", &week)]);
        assert_eq!(bound.as_deref(), Some("seven_day_b"));
    }

    /// The reserve blocks independently of pace and requires fresh evidence.
    #[test]
    fn owner_reserve_rules() {
        let at_reserve = evaluate(&input("seven_day", 10.0, 4.0), NOW);
        assert_eq!(at_reserve.pace_state, PaceState::Burn);
        let reserve = owner_reserve(&[&at_reserve]);
        assert_eq!(reserve.status, "blocked");
        let window = [Governing {
            key: ("secondary", "src", "seven_day"),
            reset_at: None,
            pace: &at_reserve,
        }];
        let (decision, _) = decide(&window, Some(reserve));
        assert_eq!(decision.pace_state, PaceState::Burn);
        assert_eq!(decision.eligibility, Eligibility::Blocked);
        assert_eq!(decision.reason_code, "owner_reserve");
        assert_eq!(decision.effective_score, None);
        assert!(decision.base_score.is_some());
        let above = evaluate(&input("seven_day", 10.01, 9.0), NOW);
        assert_eq!(owner_reserve(&[&above]).status, "clear");
        let mut stale = input("seven_day", 50.0, 9.0);
        stale.observed_at = Some(NOW - 900.0);
        stale.valid_until = Some(NOW - 1.0);
        let stale = evaluate(&stale, NOW);
        let unverified = owner_reserve(&[&stale]);
        assert_eq!(unverified.status, "unverified");
        assert_eq!(owner_reserve(&[]).status, "unverified");
        let fresh = evaluate(&input("five_hour", 50.0, 1.0), NOW);
        let window = [Governing {
            key: ("primary", "src", "five_hour"),
            reset_at: None,
            pace: &fresh,
        }];
        let (decision, _) = decide(&window, Some(unverified));
        assert_eq!(decision.eligibility, Eligibility::Blocked);
        assert_eq!(decision.reason_code, "owner_reserve_unverified");
        // Unknown Claude pace with a clear reserve stays an unverified fallback.
        let window = [Governing {
            key: ("primary", "src", "five_hour"),
            reset_at: None,
            pace: &stale,
        }];
        let (decision, _) = decide(&window, Some(owner_reserve(&[&above])));
        assert_eq!(decision.eligibility, Eligibility::Unverified);
    }

    /// Ingest advances the old state before the new sample and clears on cycle changes.
    #[test]
    fn ingest_anchor_hysteresis_and_cycles() {
        let key = Key {
            runtime: "acct".into(),
            lane: "primary".into(),
            window: "seven_day".into(),
            target: None,
            source: "src".into(),
        };
        let reset = NOW + 84.0 * HOUR;
        let sample = |remaining: f64, observed: f64, reset: f64| Sample {
            key: key.clone(),
            remaining_percent: Some(remaining),
            reset_at: Some(reset),
            observed_at: Some(observed),
            valid_until: Some(observed + 900.0),
        };
        let first = sample(66.0, NOW, reset);
        let anchor = ingest_anchor(&key, &[], None, &first).unwrap();
        assert_eq!(anchor.state, PaceState::Burn);
        // 10 minutes later at 58%: ratio ~1.16, surplus ~7.9 holds burn.
        let later = NOW + 600.0;
        let second = sample(58.0, later, reset);
        let held =
            ingest_anchor(&key, std::slice::from_ref(&first), Some(anchor), &second).unwrap();
        assert_eq!(held.state, PaceState::Burn);
        // A third sample in the hold band keeps burn only through the stored anchor.
        let third = sample(57.5, NOW + 1200.0, reset);
        let history = [second.clone(), first.clone()];
        assert_eq!(
            ingest_anchor(&key, &history, Some(held), &third)
                .unwrap()
                .state,
            PaceState::Burn
        );
        assert_eq!(
            ingest_anchor(&key, &history, None, &third).unwrap().state,
            PaceState::Steady
        );
        // A validity gap clears the anchor.
        let gap = sample(58.0, NOW + 901.0, reset);
        assert_eq!(
            ingest_anchor(&key, std::slice::from_ref(&first), Some(anchor), &gap)
                .unwrap()
                .state,
            PaceState::Steady
        );
        // A new reset identity clears the anchor.
        let cycle = sample(58.0, later, later + 7.0 * DAY);
        let fresh =
            ingest_anchor(&key, std::slice::from_ref(&first), Some(anchor), &cycle).unwrap();
        assert_eq!(fresh.reset_at, Some(later + 7.0 * DAY));
        assert_eq!(fresh.state, PaceState::Conserve);
        // An older sample never replaces the anchor of a newer one.
        let older = sample(70.0, NOW - 60.0, reset);
        assert!(ingest_anchor(&key, std::slice::from_ref(&first), Some(anchor), &older).is_none());
        // The anchor only applies to its own sample and reset.
        assert_eq!(
            held.prior_for(Some(later), Some(reset)),
            Some(PaceState::Burn)
        );
        assert_eq!(held.prior_for(Some(later + 1.0), Some(reset)), None);
        assert_eq!(held.prior_for(Some(later), Some(reset + 1.0)), None);
    }

    /// One governing window with its evaluated pace.
    struct Held<'a> {
        name: &'a str,
        reset: Option<f64>,
        pace: WindowPace,
    }

    impl<'a> Held<'a> {
        /// Evaluates the pace of `value`, whose window name is `name`.
        fn new(name: &'a str, value: &WindowInput<'_>) -> Self {
            Self {
                name,
                reset: value.reset_at,
                pace: evaluate(value, NOW),
            }
        }

        /// The governing window offered to [`decide`].
        fn governing(&self) -> Governing<'_> {
            Governing {
                key: ("p", "src", self.name),
                reset_at: self.reset,
                pace: &self.pace,
            }
        }
    }

    /// A `name` window with `remaining`, `hours` to reset and an optional prior state.
    fn governed(name: &str, remaining: f64, hours: f64, prior: Option<PaceState>) -> Held<'_> {
        let mut value = input(name, remaining, hours);
        value.prior = prior;
        Held::new(name, &value)
    }

    /// Decides over `windows`: the decision with the bound and the held window names.
    fn decided<'a>(windows: &[Held<'a>]) -> (Decision, Option<&'a str>, Option<&'a str>) {
        let governing: Vec<_> = windows.iter().map(Held::governing).collect();
        let (decision, selection) = decide(&governing, None);
        let name = |index: Option<usize>| index.map(|index| windows[index].name);
        (
            decision,
            name(selection.binding),
            name(selection.suppressed_burn),
        )
    }

    /// The owner case: a full 5h window with 4h left and a 98% week with 150h left.
    fn owner_case(prior: Option<PaceState>) -> Vec<Held<'static>> {
        vec![
            governed("five_hour", 100.0, 4.0, prior),
            governed("seven_day", 98.0, 150.0, None),
        ]
    }

    /// The owner case one level up: a full 7d window with 84h left (even use
    /// 50%) and a 98% month with 640h left.
    fn owner_case_weekly(prior: Option<PaceState>) -> Vec<Held<'static>> {
        vec![
            governed("seven_day", 100.0, 84.0, prior),
            governed("monthly", 98.0, 640.0, None),
        ]
    }

    /// Owner case 1: a weekly burn does not beat a steady month. The month binds
    /// with 1.0 and the weekly burn is reported as held, with or without a prior
    /// state. The owner's 5h window never burns: the same surplus stays steady,
    /// so a steady short window is never a held burn, and with both windows
    /// steady the week decides the binding: priority always comes from the
    /// larger window, never from the one that resets first.
    #[test]
    fn owner_case_holds_the_weekly_burn_behind_the_month() {
        let windows = owner_case_weekly(Some(PaceState::Burn));
        assert_eq!(windows[0].pace.pace_state, PaceState::Burn);
        close(windows[0].pace.pace_ratio, 2.0);
        close(windows[0].pace.surplus_pp, 50.0);
        assert_eq!(windows[1].pace.pace_state, PaceState::Steady);
        close(windows[1].pace.pace_ratio, 1.102);
        for prior in [Some(PaceState::Burn), None] {
            let (decision, bound, held) = decided(&owner_case_weekly(prior));
            assert_eq!(decision.pace_state, PaceState::Steady);
            assert_eq!(decision.reason_code, "on_pace");
            assert_eq!(decision.base_score, Some(1.0));
            assert_eq!(decision.effective_score, Some(1.0));
            assert_eq!((bound, held), (Some("monthly"), Some("seven_day")));
        }
        // Codex names its windows by minutes: min10080 and min43200.
        let windows = [
            governed("min10080", 100.0, 84.0, None),
            governed("min43200", 98.0, 640.0, None),
        ];
        assert_eq!(windows[0].pace.pace_state, PaceState::Burn);
        assert_eq!(windows[1].pace.pace_state, PaceState::Steady);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!((bound, held), (Some("min43200"), Some("min10080")));
        // The owner's 5h case: a full 5h window with 4h left (ratio 1.25,
        // surplus 20) is steady with or without a prior burn state.
        for prior in [Some(PaceState::Burn), None] {
            let windows = owner_case(prior);
            assert_eq!(
                (windows[0].pace.pace_state, windows[0].pace.reason_code),
                (PaceState::Steady, "on_pace")
            );
            close(windows[0].pace.pace_ratio, 1.25);
            close(windows[0].pace.surplus_pp, 20.0);
            close(windows[0].pace.base_score, 1.0);
            let (decision, bound, held) = decided(&windows);
            assert_eq!(decision.pace_state, PaceState::Steady);
            assert_eq!(decision.reason_code, "on_pace");
            assert_eq!(decision.base_score, Some(1.0));
            assert_eq!(bound, Some("seven_day"), "the larger window binds");
            assert_eq!(held, None, "a steady short window is not a held burn");
        }
        // 3.5h left enters burn at ratio 1.43 (100 / 70) on a weekly window; 5h
        // stays steady. Both windows are steady and the week binds, although the
        // 5h window resets first.
        let short = governed("five_hour", 100.0, 3.5, None);
        close(short.pace.pace_ratio, 100.0 / 70.0);
        assert_eq!(short.pace.pace_state, PaceState::Steady);
        let windows = [short, governed("seven_day", 98.0, 150.0, None)];
        assert_eq!(windows[1].pace.pace_state, PaceState::Steady);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!(decision.base_score, Some(1.0));
        assert_eq!((bound, held), (Some("seven_day"), None));
        // Codex `min300` never burns either, and `min10080` binds over it.
        let windows = [
            governed("min300", 100.0, 3.5, None),
            governed("min10080", 98.0, 150.0, None),
        ];
        assert_eq!(windows[0].pace.pace_state, PaceState::Steady);
        assert_eq!(windows[1].pace.pace_state, PaceState::Steady);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!((bound, held), (Some("min10080"), None));
    }

    /// Owner case 2: every longer window burning keeps the highest burn score.
    #[test]
    fn weekly_burn_binds_when_the_month_burns_too() {
        let windows = [
            governed("seven_day", 100.0, 42.0, None),
            governed("monthly", 95.0, 360.0, None),
        ];
        assert_eq!(windows[0].pace.pace_state, PaceState::Burn);
        close(windows[0].pace.base_score, 3.25);
        assert_eq!(windows[1].pace.pace_state, PaceState::Burn);
        close(windows[1].pace.base_score, 1.45);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Burn);
        close(decision.base_score, 3.25);
        assert_eq!((bound, held), (Some("seven_day"), None));
        // The longer window binds when its burn score is the highest.
        let windows = [
            governed("seven_day", 60.0, 72.0, None),
            governed("monthly", 95.0, 36.0, None),
        ];
        close(windows[0].pace.base_score, 1.229);
        close(windows[1].pace.base_score, 3.85);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Burn);
        close(decision.base_score, 3.85);
        assert_eq!((bound, held), (Some("monthly"), None));
    }

    /// Owner case 3: a month in burn hold is still burn, so the weekly burn is allowed.
    #[test]
    fn month_in_burn_hold_allows_the_weekly_burn() {
        let month = governed("monthly", 60.0, 360.0, Some(PaceState::Burn));
        assert_eq!(month.pace.pace_state, PaceState::Burn);
        assert_eq!(
            governed("monthly", 60.0, 360.0, None).pace.pace_state,
            PaceState::Steady
        );
        let windows = [governed("seven_day", 74.0, 48.0, None), month];
        assert_eq!(windows[0].pace.pace_state, PaceState::Burn);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Burn);
        close(decision.base_score, 2.136);
        assert_eq!((bound, held), (Some("seven_day"), None));
    }

    /// Owner case 4: a conserving month still binds before any weekly burn,
    /// without a held burn.
    #[test]
    fn conserving_month_still_binds() {
        let windows = [
            governed("seven_day", 74.0, 48.0, None),
            governed("monthly", 3.0, 21.0 * 24.0, None),
        ];
        assert_eq!(windows[0].pace.pace_state, PaceState::Burn);
        assert_eq!(windows[1].pace.pace_state, PaceState::Conserve);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Conserve);
        assert_eq!((bound, held), (Some("monthly"), None));
    }

    /// Owner case 5: OpenCode Go with a burning 7d above a steady monthly
    /// window, which binds and holds the weekly burn. A surplus 5h window is
    /// steady and, as the shorter window, never takes the binding from the
    /// month although it resets first; the held burn stays the weekly one.
    #[test]
    fn opencode_go_monthly_steady_holds_the_weekly_burn() {
        let windows = [
            governed("seven_day", 100.0, 84.0, None),
            governed("monthly", 60.0, 360.0, None),
        ];
        assert_eq!(windows[0].pace.pace_state, PaceState::Burn);
        assert_eq!(windows[1].pace.pace_state, PaceState::Steady);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!(decision.base_score, Some(1.0));
        assert_eq!((bound, held), (Some("monthly"), Some("seven_day")));
        let windows = [
            governed("five_hour", 100.0, 1.0, None),
            governed("seven_day", 100.0, 84.0, None),
            governed("monthly", 60.0, 360.0, None),
        ];
        assert_eq!(
            (windows[0].pace.pace_state, windows[0].pace.reason_code),
            (PaceState::Steady, "on_pace")
        );
        close(windows[0].pace.surplus_pp, 80.0);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!(decision.reason_code, "on_pace");
        assert_eq!(decision.base_score, Some(1.0));
        assert_eq!((bound, held), (Some("monthly"), Some("seven_day")));
    }

    /// Owner case 6: equal periods never block each other, so behavior is unchanged.
    #[test]
    fn equal_periods_never_block_each_other() {
        // A steady shared 7d and a burning model-scoped 7d.
        let steady = governed("seven_day", 98.0, 150.0, None);
        let burn = Held::new("seven_day", &input("seven_day", 74.0, 48.0));
        assert_eq!(steady.pace.period_seconds, burn.pace.period_seconds);
        assert_eq!(burn.pace.pace_state, PaceState::Burn);
        let (decision, bound, held) = decided(&[steady, burn]);
        assert_eq!(decision.pace_state, PaceState::Burn);
        close(decision.base_score, 2.136);
        assert_eq!((bound, held), (Some("seven_day"), None));
        // `five_hour` and Codex `min300` both last 18000 seconds; neither burns,
        // so the one that resets first binds steady and nothing is held.
        let steady = governed("min300", 100.0, 4.5, None);
        let short = governed("five_hour", 100.0, 1.0, None);
        assert_eq!(steady.pace.period_seconds, short.pace.period_seconds);
        assert_eq!(steady.pace.pace_state, PaceState::Steady);
        assert_eq!(short.pace.pace_state, PaceState::Steady);
        let (decision, bound, held) = decided(&[steady, short]);
        assert_eq!(decision.pace_state, PaceState::Steady);
        close(decision.base_score, 1.0);
        assert_eq!((bound, held), (Some("five_hour"), None));
        // Codex `min10080` and `seven_day` both last 604800 seconds.
        let steady = governed("min10080", 98.0, 150.0, None);
        let burn = governed("seven_day", 74.0, 48.0, None);
        assert_eq!(steady.pace.period_seconds, burn.pace.period_seconds);
        assert_eq!(burn.pace.pace_state, PaceState::Burn);
        let (decision, bound, held) = decided(&[steady, burn]);
        assert_eq!(decision.pace_state, PaceState::Burn);
        close(decision.base_score, 2.136);
        assert_eq!((bound, held), (Some("seven_day"), None));
    }

    /// Owner case 7: the owner factor scales the held binding's steady score, and
    /// an exclusion still blocks it.
    #[test]
    fn owner_priority_scales_the_held_steady_binding() {
        let windows = owner_case(Some(PaceState::Burn));
        let (mut decision, _, _) = decided(&windows);
        apply_priority(
            &mut decision,
            Some(&PriorityRule {
                multiplier: 2.0,
                excluded: false,
                expires_at: None,
            }),
        );
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!(decision.effective_multiplier, 2.0);
        assert_eq!(decision.effective_score, Some(2.0));
        apply_priority(
            &mut decision,
            Some(&PriorityRule {
                multiplier: 2.0,
                excluded: true,
                expires_at: None,
            }),
        );
        assert_eq!(decision.eligibility, Eligibility::Blocked);
        assert_eq!(decision.reason_code, "owner_excluded");
        assert_eq!(decision.effective_score, None);
    }

    /// Owner case 8: `valid_until` is the earliest `state_until` of every governing
    /// window, whichever window binds.
    #[test]
    fn valid_until_is_the_earliest_state_until() {
        let mut week = input("seven_day", 100.0, 84.0);
        week.valid_until = Some(NOW + 600.0);
        let mut month = input("monthly", 60.0, 360.0);
        month.valid_until = Some(NOW + 2400.0);
        let windows = [Held::new("seven_day", &week), Held::new("monthly", &month)];
        assert_eq!(windows[0].pace.state_until, Some(NOW + 600.0));
        assert_eq!(windows[1].pace.state_until, Some(NOW + 2400.0));
        let (decision, bound, held) = decided(&windows);
        assert_eq!((bound, held), (Some("monthly"), Some("seven_day")));
        assert_eq!(decision.valid_until, Some(NOW + 600.0));
        let reversed = [Held::new("monthly", &month), Held::new("seven_day", &week)];
        assert_eq!(decided(&reversed).0.valid_until, Some(NOW + 600.0));
    }

    /// Owner case 9: a steady window with an unknown period counts as longer and
    /// blocks the weekly burn, and as the longest steady window it decides the
    /// binding over a steady month.
    #[test]
    fn steady_window_with_unknown_period_blocks_burn() {
        let fresh = WindowInput {
            window: "weekly_extra",
            remaining_percent: Some(100.0),
            observed_at: Some(NOW),
            valid_until: Some(NOW + 900.0),
            ..Default::default()
        };
        let idle = Held::new("weekly_extra", &fresh);
        assert_eq!(idle.pace.pace_state, PaceState::Steady);
        assert_eq!(idle.pace.reason_code, "idle_window");
        assert_eq!(idle.pace.period_seconds, None);
        let windows = [governed("seven_day", 100.0, 84.0, None), idle];
        assert_eq!(windows[0].pace.pace_state, PaceState::Burn);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!((bound, held), (Some("weekly_extra"), Some("seven_day")));
        // An unknown period counts as the longest: the idle window also decides
        // a steady binding over a steady month.
        let windows = [
            governed("seven_day", 100.0, 84.0, None),
            governed("monthly", 98.0, 640.0, None),
            Held::new("weekly_extra", &fresh),
        ];
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!((bound, held), (Some("weekly_extra"), Some("seven_day")));
    }

    /// A full 5h window with 1h left has ratio 5 and surplus 80 pp, yet it never
    /// burns: it stays steady beside a steady week, with or without a prior burn
    /// state, and the binding is steady with the week, the larger window, even
    /// though the 5h window resets first.
    #[test]
    fn five_hour_full_with_an_hour_left_stays_steady() {
        for prior in [None, Some(PaceState::Burn)] {
            let short = governed("five_hour", 100.0, 1.0, prior);
            assert_eq!(
                (short.pace.pace_state, short.pace.reason_code),
                (PaceState::Steady, "on_pace")
            );
            close(short.pace.pace_ratio, 5.0);
            close(short.pace.surplus_pp, 80.0);
            close(short.pace.base_score, 1.0);
        }
        let windows = [
            governed("five_hour", 100.0, 1.0, Some(PaceState::Burn)),
            governed("seven_day", 98.0, 150.0, None),
        ];
        assert_eq!(windows[1].pace.pace_state, PaceState::Steady);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Steady);
        assert_eq!(decision.reason_code, "on_pace");
        assert_eq!(decision.eligibility, Eligibility::Eligible);
        assert_eq!(decision.effective_score, Some(1.0));
        assert_eq!((bound, held), (Some("seven_day"), None));
    }

    /// A weekly window with a large surplus close to its reset burns and binds
    /// when no monthly window governs: nothing longer holds it.
    #[test]
    fn weekly_surplus_near_reset_binds_without_a_month() {
        let week = governed("seven_day", 100.0, 8.4, None);
        assert_eq!(
            (week.pace.pace_state, week.pace.reason_code),
            (PaceState::Burn, "surplus_before_reset")
        );
        close(week.pace.pace_ratio, 20.0);
        close(week.pace.surplus_pp, 95.0);
        close(week.pace.base_score, 3.85);
        let windows = [governed("five_hour", 100.0, 0.5, None), week];
        assert_eq!(windows[0].pace.pace_state, PaceState::Steady);
        let (decision, bound, held) = decided(&windows);
        assert_eq!(decision.pace_state, PaceState::Burn);
        assert_eq!(decision.reason_code, "surplus_before_reset");
        assert_eq!(decision.eligibility, Eligibility::Eligible);
        close(decision.base_score, 3.85);
        close(decision.effective_score, 3.85);
        assert_eq!((bound, held), (Some("seven_day"), None));
    }
}
