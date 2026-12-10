//! Pure quota forecasts and conservative window scoring.
use crate::pace;
use serde::{Deserialize, Serialize};

/// Minimum evidence span required to use a burn rate for decisions.
pub(crate) const MIN_PROJECTION_SPAN_SECONDS: f64 = 3600.0;
const RECENT_SECONDS: f64 = 24.0 * 3600.0;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Exact identity of a quota window.
pub(crate) struct Key {
    pub runtime: String,
    pub lane: String,
    pub window: String,
    pub target: Option<String>,
    pub source: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
/// One quota observation; times are epoch seconds and remaining is a percentage.
pub(crate) struct Sample {
    pub key: Key,
    pub remaining_percent: Option<f64>,
    pub reset_at: Option<f64>,
    pub observed_at: Option<f64>,
    pub valid_until: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
/// Forecast for one quota window; rates are percentage points per hour.
pub(crate) struct Forecast {
    pub key: Key,
    pub known: bool,
    pub remaining_percent: Option<f64>,
    pub reset_at: Option<f64>,
    pub observed_at: Option<f64>,
    pub warmup: bool,
    pub burn_percent_per_hour: Option<f64>,
    pub sustainable_percent_per_hour: Option<f64>,
    pub risk: String,
    pub burn_span_seconds: Option<f64>,
    #[serde(flatten)]
    pub rates: RateEvidence,
}

/// One measured rate in percentage points per hour and its elapsed seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Rate {
    pub percent_per_hour: f64,
    pub span_seconds: f64,
}

/// Which measurement supplied the existing burn rate fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RateBasis {
    Cycle,
}

/// Optional rate diagnostics shared by dashboard projections.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RateEvidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_recent: Option<Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_cycle: Option<Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_basis: Option<RateBasis>,
}

/// Measures an endpoint-to-endpoint rate, preserving the legacy signed span.
fn measure(latest: &Sample, oldest: Option<&Sample>) -> (Option<f64>, Option<f64>) {
    let Some((start, end, before, after)) = oldest.and_then(|sample| {
        Some((
            sample.observed_at?,
            latest.observed_at?,
            sample.remaining_percent?,
            latest.remaining_percent?,
        ))
    }) else {
        return (None, None);
    };
    let span = end - start;
    let rate = (span > 0.0).then(|| (before - after).max(0.0) / (span / 3600.0));
    (rate, Some(span))
}

/// Exposes only rate measurements that have finite wire values.
fn rate_evidence(rate: Option<f64>, span: Option<f64>) -> Option<Rate> {
    let percent_per_hour = rate.filter(|value| value.is_finite())?;
    let span_seconds = span.filter(|value| value.is_finite())?;
    Some(Rate {
        percent_per_hour,
        span_seconds,
    })
}
/// Returns whether observations belong to the same reset cycle.
pub(crate) fn same_cycle(sample: &Sample, latest: &Sample) -> bool {
    match (sample.reset_at, latest.reset_at) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a == b || ((a - b).abs() <= 1.0 && latest.observed_at.is_some_and(|t| a.min(b) > t))
        }
        _ => false,
    }
}
/// Mirrors Python's `forecast._is_fresh`: a missing `valid_until` or `observed_at`
/// is an absent bound, not a failed one -- history rows built straight from
/// already-validated storage may omit them without becoming unknown evidence.
fn forecast_fresh(s: &Sample, at: f64) -> bool {
    s.valid_until.is_none_or(|v| v >= at)
        && s.observed_at.is_none_or(|v| v <= at)
        && s.reset_at.is_none_or(|v| v > at)
}
/// Builds a forecast from a newest-first history for one exact capacity key.
///
/// The newest sample is the sole freshness gate; older samples from its reset
/// cycle remain usable as burn evidence even when their own validity has
/// expired. All decisions use the oldest same-cycle measurement to avoid
/// extrapolating a short burst over a long cycle. The last 24 hours of a
/// day-or-longer window provide a separate diagnostic rate.
pub(crate) fn forecast(key: &Key, samples: &[Sample], at: f64) -> Forecast {
    let unknown = Forecast {
        key: key.clone(),
        known: false,
        remaining_percent: None,
        reset_at: None,
        observed_at: None,
        warmup: true,
        burn_percent_per_hour: None,
        sustainable_percent_per_hour: None,
        risk: "unknown".into(),
        burn_span_seconds: None,
        rates: RateEvidence::default(),
    };
    let Some(latest) = samples
        .first()
        .filter(|s| forecast_fresh(s, at) && s.remaining_percent.is_some())
    else {
        return unknown;
    };
    let remaining = latest.remaining_percent.unwrap_or(0.0);
    let matching = samples.iter().skip(1).filter(|s| same_cycle(s, latest));
    let (burn, span) = measure(latest, matching.clone().next_back());
    let rate_cycle = rate_evidence(burn, span);
    let rate_recent = if pace::period(&key.window).is_some_and(|p| p.seconds >= RECENT_SECONDS) {
        let oldest_recent = latest.observed_at.and_then(|observed| {
            matching.rev().find(|sample| {
                sample.remaining_percent.is_some()
                    && sample.observed_at.is_some_and(|earlier| {
                        earlier >= observed - RECENT_SECONDS && earlier < observed
                    })
            })
        });
        let (rate, span) = measure(latest, oldest_recent);
        rate_evidence(rate, span)
    } else {
        rate_cycle
    };
    let sustainable = latest
        .reset_at
        .filter(|r| *r > at)
        .map(|r| remaining / ((r - at) / 3600.0));
    let risk = if remaining <= 10.0 {
        "high"
    } else if remaining <= 30.0 {
        "medium"
    } else if span.is_some_and(|s| s >= MIN_PROJECTION_SPAN_SECONDS) {
        match (burn, sustainable) {
            (Some(b), Some(s)) if b > s * 1.5 => "high",
            (Some(b), Some(s)) if b > s => "medium",
            _ => "low",
        }
    } else {
        "low"
    };
    Forecast {
        key: key.clone(),
        known: true,
        remaining_percent: Some(remaining),
        reset_at: latest.reset_at,
        observed_at: latest.observed_at,
        warmup: burn.is_none(),
        burn_percent_per_hour: burn,
        sustainable_percent_per_hour: sustainable,
        risk: risk.into(),
        burn_span_seconds: span,
        rates: RateEvidence {
            rate_recent,
            rate_cycle,
            rate_basis: rate_cycle.map(|_| RateBasis::Cycle),
        },
    }
}
/// Scoring evidence for one exact governing quota window.
///
/// Mirrors Python's `CapacityWindowExplanation`. `marker` is `"projected"` for
/// reliable burn evidence or one of `"warmup"`, `"thin_evidence"`, and
/// `"no_reset"` for the centered remaining-percent fallback.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WindowExplanation {
    pub key: Key,
    pub remaining_percent: f64,
    pub burn_percent_per_hour: Option<f64>,
    pub burn_span_seconds: Option<f64>,
    pub reset_at: Option<f64>,
    pub projected_percent: Option<f64>,
    pub slack: f64,
    pub marker: String,
    pub risk: String,
}

/// Convert one forecast to conservative scoring evidence.
///
/// Unknown, malformed, future-observed, or already-reset forecasts return
/// `None` so the caller defers their route. Reliable projection requires a
/// nonnegative burn rate, at least one hour of evidence, and a future reset;
/// all other known evidence uses the centered remaining-percent fallback.
/// Mirrors Python's `_window`.
pub(crate) fn window_explanation(forecast: &Forecast, now: f64) -> Option<WindowExplanation> {
    if !forecast.known {
        return None;
    }
    let remaining = forecast.remaining_percent?;
    if !remaining.is_finite() || !(0.0..=100.0).contains(&remaining) {
        return None;
    }
    let observed = forecast.observed_at?;
    if !observed.is_finite() || observed > now {
        return None;
    }
    let nonneg = |value: Option<f64>| -> Option<Option<f64>> {
        match value {
            None => Some(None),
            Some(v) if v.is_finite() && v >= 0.0 => Some(Some(v)),
            Some(_) => None,
        }
    };
    let burn = nonneg(forecast.burn_percent_per_hour)?;
    let span = nonneg(forecast.burn_span_seconds)?;
    let reset = nonneg(forecast.reset_at)?;
    if reset.is_some_and(|r| r <= now) {
        return None;
    }
    let (projected, slack, marker) = match (burn, span, reset) {
        (Some(b), Some(s), Some(r)) if s >= MIN_PROJECTION_SPAN_SECONDS => {
            let projected = remaining - b * ((r - now) / 3600.0);
            (
                Some(projected),
                (projected / 100.0).clamp(-1.0, 1.0),
                "projected",
            )
        }
        _ => {
            let slack = (2.0 * remaining / 100.0 - 1.0).clamp(-1.0, 1.0);
            let marker = if reset.is_none() {
                "no_reset"
            } else if burn.is_none() || forecast.warmup {
                "warmup"
            } else {
                "thin_evidence"
            };
            (None, slack, marker)
        }
    };
    Some(WindowExplanation {
        key: forecast.key.clone(),
        remaining_percent: remaining,
        burn_percent_per_hour: burn,
        burn_span_seconds: span,
        reset_at: reset,
        projected_percent: projected,
        slack,
        marker: marker.into(),
        risk: forecast.risk.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds the exact key used by the source reset-identity fixtures.
    fn key() -> Key {
        Key {
            runtime: "codex".into(),
            lane: "requests".into(),
            window: "5h".into(),
            target: Some("gpt-5.6-sol".into()),
            source: "app_server".into(),
        }
    }

    /// Builds a sample with optional reset, observation, and expiry epochs.
    fn sample(
        remaining: f64,
        reset: Option<f64>,
        observed: Option<f64>,
        valid: Option<f64>,
    ) -> Sample {
        Sample {
            key: key(),
            remaining_percent: Some(remaining),
            reset_at: reset,
            observed_at: observed,
            valid_until: valid,
        }
    }

    /// Empty, stale, future and reset-boundary evidence remains unknown.
    #[test]
    fn unknown_and_freshness_boundaries() {
        let now = 1_000_000.0;
        let empty = forecast(&key(), &[], now);
        assert!(!empty.known);
        assert_eq!(empty.risk, "unknown");
        assert!(empty.warmup);
        for latest in [
            sample(50.0, None, Some(now), Some(now - 1.0)),
            sample(80.0, Some(now + 900.0), Some(now + 60.0), None),
            sample(80.0, Some(now), Some(now - 60.0), None),
        ] {
            assert!(
                !forecast(
                    &key(),
                    &[latest, sample(60.0, None, Some(now - 3600.0), None)],
                    now
                )
                .known
            );
        }
        assert!(forecast(&key(), &[sample(50.0, None, None, Some(now))], now).known);
    }

    /// Reset jitter groups only open cycles; stale old evidence still counts.
    #[test]
    fn reset_cycles_and_old_expiry() {
        let now = 4600.0;
        let mut old = sample(90.0, Some(11799.5), Some(1000.0), Some(1001.0));
        let latest = sample(70.0, Some(11800.0), Some(now), None);
        assert!(same_cycle(&old, &latest));
        let f = forecast(&key(), &[latest.clone(), old.clone()], now);
        assert_eq!(f.burn_percent_per_hour, Some(20.0));
        assert_eq!(f.burn_span_seconds, Some(3600.0));
        assert_eq!(f.sustainable_percent_per_hour, Some(35.0));
        old.reset_at = Some(1000.0);
        assert!(forecast(&key(), &[latest, old], now).warmup);
        assert!(!same_cycle(
            &sample(90.0, Some(1999.5), Some(900.0), None),
            &sample(80.0, Some(2000.5), Some(2000.0), None)
        ));
    }

    /// Risk thresholds and the one-hour burn evidence gate match source fixtures.
    #[test]
    fn risk_boundaries_and_history() {
        let now = 1_000_000.0;
        for (remaining, expected) in [
            (10.0, "high"),
            (10.1, "medium"),
            (30.0, "medium"),
            (30.1, "low"),
        ] {
            assert_eq!(
                forecast(&key(), &[sample(remaining, None, Some(now), None)], now).risk,
                expected
            );
        }
        let reset = Some(now + 7200.0);
        for (old, expected) in [
            (80.0, "low"),
            (90.0, "low"),
            (95.0, "medium"),
            (105.0, "medium"),
            (160.0, "high"),
        ] {
            let f = forecast(
                &key(),
                &[
                    sample(60.0, reset, Some(now), None),
                    sample(old, reset, Some(now - 3600.0), None),
                ],
                now,
            );
            assert_eq!(f.risk, expected);
        }
        let thin = forecast(
            &key(),
            &[
                sample(99.0, Some(now + 48.0 * 3600.0), Some(now), None),
                sample(100.0, Some(now + 48.0 * 3600.0), Some(now - 600.0), None),
            ],
            now,
        );
        assert_eq!(thin.risk, "low");
        assert_eq!(
            window_explanation(&thin, now).map(|w| w.marker),
            Some("thin_evidence".into())
        );
    }

    /// Reversed timestamps preserve negative spans; invalid scoring data is rejected.
    #[test]
    fn negative_span_and_window_validation() {
        let now = 4600.0;
        let f = forecast(
            &key(),
            &[
                sample(70.0, Some(11800.0), Some(1000.0), None),
                sample(90.0, Some(11800.0), Some(now), None),
            ],
            now,
        );
        assert_eq!(f.burn_span_seconds, Some(-3600.0));
        assert!(f.warmup);
        assert!(window_explanation(&f, now).is_none());
        let f = forecast(
            &key(),
            &[
                sample(70.0, Some(11800.0), Some(now), None),
                sample(90.0, Some(11800.0), Some(1000.0), None),
            ],
            now,
        );
        let w = window_explanation(&f, now);
        assert_eq!(w.as_ref().map(|w| w.marker.as_str()), Some("projected"));
        assert_eq!(w.and_then(|w| w.projected_percent), Some(30.0));
    }
}
