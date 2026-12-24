//! Owner priority rules per provider: a factor in 0.5–3.0 or an exclusion, with
//! an expiry, applied to pace decisions at evaluation time. A rule may instead
//! name one model of the provider; it can only exclude that model.
//!
//! Rules are stored with their concrete expiry timestamp; an expired rule stops
//! applying without any background job and is reported as `expired`. Every
//! committed change advances the priority revision and appends one audit entry.

use crate::pace::PriorityRule;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Smallest accepted owner factor.
pub(crate) const MIN_MULTIPLIER: f64 = 0.5;
/// Largest accepted owner factor.
pub(crate) const MAX_MULTIPLIER: f64 = 3.0;
/// Upper bound of the optional reason, in UTF-8 bytes.
pub(crate) const MAX_REASON_BYTES: usize = 256;
/// Lifetime of a `day` rule.
pub(crate) const DAY_SECONDS: f64 = 86_400.0;
/// Number of audit entries per page when the request names none.
pub(crate) const AUDIT_DEFAULT_LIMIT: usize = 50;
/// Largest accepted audit page size.
pub(crate) const AUDIT_MAX_LIMIT: usize = 200;

/// How long a rule lasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Expiry {
    /// Until the reset of the provider's binding window, captured at set time.
    UntilReset,
    /// 24 hours from commit.
    Day,
    /// Until replaced or cleared.
    Forever,
}

impl Expiry {
    /// Parses the wire spelling.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "until_reset" => Some(Self::UntilReset),
            "day" => Some(Self::Day),
            "forever" => Some(Self::Forever),
            _ => None,
        }
    }
}

/// One stored provider or model rule as committed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Rule {
    pub provider: String,
    /// Model id the rule is limited to; absent for a provider rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Factor, or null for an exclusion.
    pub multiplier: Option<f64>,
    pub excluded: bool,
    pub expiry: Expiry,
    /// Exclusive Unix-seconds end, or null for `forever`.
    pub expires_at: Option<f64>,
    pub reason: Option<String>,
    /// Server commit time in Unix seconds.
    pub set_at: f64,
    /// Peer UID that committed the rule.
    pub set_by_uid: u32,
    /// Priority revision created by this rule.
    pub revision: u64,
}

impl Rule {
    /// Whether the rule applies at `at`.
    pub(crate) fn active(&self, at: f64) -> bool {
        self.expires_at.is_none_or(|end| at < end)
    }

    /// The rule as evaluated by pace, when active at `at`.
    pub(crate) fn effective(&self, at: f64) -> Option<PriorityRule> {
        self.active(at).then(|| PriorityRule {
            multiplier: self.multiplier.unwrap_or(1.0),
            excluded: self.excluded,
            expires_at: self.expires_at,
        })
    }

    /// The rule with its status at `at` for `priority_list`.
    pub(crate) fn listed(&self, at: f64) -> Value {
        let mut value = json!(self);
        value["status"] = json!(if self.active(at) { "active" } else { "expired" });
        value
    }
}

/// A validated write request, before the server assigns time and revision.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Change {
    pub provider: String,
    /// `None` addresses the provider rule, otherwise that model's rule.
    pub model: Option<String>,
    /// `None` clears the addressed rule.
    pub set: Option<SetRule>,
    pub expected_revision: u64,
    pub request_id: String,
}

/// Requested value of a `priority_set`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetRule {
    pub multiplier: Option<f64>,
    pub excluded: bool,
    pub expiry: Expiry,
    pub reason: Option<String>,
}

impl Change {
    /// Canonical request payload; a replayed request id must match it exactly.
    pub(crate) fn payload(&self) -> String {
        let set = self.set.as_ref().map(|set| {
            json!({"multiplier":set.multiplier,"excluded":set.excluded,
                "expiry":set.expiry,"reason":set.reason})
        });
        with_model(
            json!({"provider":self.provider,"set":set,"expected_revision":self.expected_revision}),
            self.model.as_deref(),
        )
        .to_string()
    }
}

/// Validates the optional reason: trimmed, nonempty, bounded and without controls.
pub(crate) fn reason(value: Option<&str>) -> Result<Option<String>, &'static str> {
    let Some(text) = value.map(str::trim) else {
        return Ok(None);
    };
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > MAX_REASON_BYTES || text.chars().any(char::is_control) {
        return Err("invalid_request");
    }
    Ok(Some(text.to_owned()))
}

/// Validates a `priority_set` value: exactly one of a factor in range or `excluded: true`.
pub(crate) fn set_rule(
    multiplier: Option<f64>,
    excluded: Option<bool>,
    expiry: Option<&str>,
    reason_text: Option<&str>,
) -> Result<SetRule, &'static str> {
    let expiry = expiry.and_then(Expiry::parse).ok_or("invalid_request")?;
    let reason = reason(reason_text)?;
    match (multiplier, excluded) {
        (Some(value), None | Some(false))
            if value.is_finite() && (MIN_MULTIPLIER..=MAX_MULTIPLIER).contains(&value) =>
        {
            Ok(SetRule {
                multiplier: Some(value),
                excluded: false,
                expiry,
                reason,
            })
        }
        (None, Some(true)) => Ok(SetRule {
            multiplier: None,
            excluded: true,
            expiry,
            reason,
        }),
        _ => Err("invalid_request"),
    }
}

/// Adds `model` to a value about a model rule; provider rules carry no such field.
fn with_model(mut value: Value, model: Option<&str>) -> Value {
    if let Some(model) = model {
        value["model"] = json!(model);
    }
    value
}

/// Restricts a validated set to what a model rule may say: an exclusion for a
/// `day` or `forever`.
pub(crate) fn model_rule(set: SetRule) -> Result<SetRule, &'static str> {
    if set.excluded && set.expiry != Expiry::UntilReset {
        Ok(set)
    } else {
        Err("invalid_request")
    }
}

/// Result of an applied write, stored verbatim for idempotent replay.
pub(crate) fn applied(
    change: &Change,
    revision: u64,
    audit_id: i64,
    previous: Option<&Rule>,
    rule: Option<&Rule>,
) -> Value {
    with_model(
        json!({"status":"applied","request_id":change.request_id,"provider":change.provider,
            "priority_revision":revision,"audit_id":audit_id,"previous":previous,"rule":rule,
            "replayed":false}),
        change.model.as_deref(),
    )
}

/// Result of a write refused by a stale expected revision; nothing was stored.
pub(crate) fn conflict(change: &Change, revision: u64, current: Option<&Rule>) -> Value {
    with_model(
        json!({"status":"conflict","request_id":change.request_id,"provider":change.provider,
            "expected_revision":change.expected_revision,"priority_revision":revision,
            "rule":current,"replayed":false}),
        change.model.as_deref(),
    )
}

/// One append-only audit entry.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct AuditEntry {
    pub id: i64,
    pub revision: u64,
    /// Server commit time in Unix seconds.
    pub at: f64,
    pub actor_uid: u32,
    pub request_id: String,
    /// `set` or `clear`.
    pub action: String,
    pub provider: String,
    /// Model of a model-rule change; absent for a provider rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub old: Option<Rule>,
    pub new: Option<Rule>,
}

impl AuditEntry {
    /// The entry with whether its new rule has expired by `at`.
    pub(crate) fn listed(&self, at: f64) -> Value {
        let mut value = json!(self);
        value["expired"] = json!(self.new.as_ref().is_some_and(|rule| !rule.active(at)));
        value
    }
}

/// Formats a factor compactly for the hook: `2`, `1.5`, `0.75`.
pub(crate) fn factor(value: f64) -> String {
    let text = format!("{value:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Explicit regression assertions")]
mod tests {
    use super::*;

    /// Factors are bounded and exclusive with `excluded`; expiry and reason are checked.
    #[test]
    fn set_rule_validation() {
        assert!(set_rule(Some(0.5), None, Some("day"), None).is_ok());
        assert!(set_rule(Some(3.0), Some(false), Some("forever"), None).is_ok());
        assert!(set_rule(None, Some(true), Some("until_reset"), Some(" x ")).is_ok());
        for (multiplier, excluded, expiry) in [
            (Some(0.49), None, "day"),
            (Some(3.01), None, "day"),
            (Some(f64::NAN), None, "day"),
            (None, None, "day"),
            (None, Some(false), "day"),
            (Some(2.0), Some(true), "day"),
            (Some(2.0), None, "week"),
        ] {
            assert_eq!(
                set_rule(multiplier, excluded, Some(expiry), None),
                Err("invalid_request")
            );
        }
        assert_eq!(
            set_rule(Some(2.0), None, None, None),
            Err("invalid_request")
        );
        let long = "я".repeat(MAX_REASON_BYTES / 2 + 1);
        assert_eq!(
            set_rule(Some(2.0), None, Some("day"), Some(&long)),
            Err("invalid_request")
        );
        assert_eq!(
            set_rule(Some(2.0), None, Some("day"), Some("a\nb")),
            Err("invalid_request")
        );
        assert_eq!(
            set_rule(Some(2.0), None, Some("day"), Some("  "))
                .unwrap()
                .reason,
            None
        );
        assert_eq!(factor(2.0), "2");
        assert_eq!(factor(1.5), "1.5");
        assert_eq!(factor(0.75), "0.75");
    }
}
