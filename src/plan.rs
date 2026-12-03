//! Owner plan prices per account: the subscription price a dashboard uses to
//! show task cost in subscription terms.
//!
//! A plan is informational only: it takes no part in capacity, pace capacity or
//! the hook. Every committed change advances the plan revision and appends one
//! audit entry.

use crate::priority;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Smallest accepted price in US dollars.
pub(crate) const MIN_PRICE_USD: f64 = 0.01;
/// Largest accepted price in US dollars.
pub(crate) const MAX_PRICE_USD: f64 = 10_000.0;
/// Number of audit entries per page when the request names none.
pub(crate) const AUDIT_DEFAULT_LIMIT: usize = 50;
/// Largest accepted audit page size.
pub(crate) const AUDIT_MAX_LIMIT: usize = 200;

/// Billing period of a plan price. Only `month` exists; the field is kept so a
/// later `year` can be added without a protocol change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Period {
    /// Price per month.
    Month,
}

impl Period {
    /// Parses the wire spelling.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "month" => Some(Self::Month),
            _ => None,
        }
    }
}

/// One stored account plan as committed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Plan {
    pub account: String,
    pub price_usd: f64,
    pub period: Period,
    pub note: Option<String>,
    /// Server commit time in Unix seconds.
    pub set_at: f64,
    /// Peer UID that committed the plan.
    pub set_by_uid: u32,
    /// Plan revision created by this plan.
    pub revision: u64,
}

impl Plan {
    /// The plan as published on an account of `snapshot` and `pace_snapshot`.
    pub(crate) fn exposed(&self) -> Value {
        json!({"price_usd":self.price_usd,"period":self.period,"set_at":self.set_at,
            "revision":self.revision})
    }
}

/// A validated write request, before the server assigns time and revision.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Change {
    pub account: String,
    /// `None` clears the account's plan.
    pub set: Option<SetPlan>,
    pub expected_revision: u64,
    pub request_id: String,
}

/// Requested value of a `plan_set`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetPlan {
    pub price_usd: f64,
    pub period: Period,
    pub note: Option<String>,
}

impl Change {
    /// Canonical request payload; a replayed request id must match it exactly.
    pub(crate) fn payload(&self) -> String {
        let set = self
            .set
            .as_ref()
            .map(|set| json!({"price_usd":set.price_usd,"period":set.period,"note":set.note}));
        json!({"account":self.account,"set":set,"expected_revision":self.expected_revision})
            .to_string()
    }
}

/// Validates a `plan_set` value: a price above zero, at most 10 000, with at
/// most two decimals, a known period and an optional bounded note.
pub(crate) fn set_plan(
    price_usd: f64,
    period: Option<&str>,
    note_text: Option<&str>,
) -> Result<SetPlan, &'static str> {
    if !price_usd.is_finite()
        || !(MIN_PRICE_USD..=MAX_PRICE_USD).contains(&price_usd)
        || (price_usd * 100.0 - (price_usd * 100.0).round()).abs() >= 1e-6
    {
        return Err("invalid_request");
    }
    let period = period.and_then(Period::parse).ok_or("invalid_request")?;
    let note = priority::reason(note_text)?;
    Ok(SetPlan {
        price_usd,
        period,
        note,
    })
}

/// Result of an applied write, stored verbatim for idempotent replay.
pub(crate) fn applied(
    change: &Change,
    revision: u64,
    audit_id: i64,
    previous: Option<&Plan>,
    plan: Option<&Plan>,
) -> Value {
    json!({"status":"applied","request_id":change.request_id,"account":change.account,
        "plan_revision":revision,"audit_id":audit_id,"previous":previous,"plan":plan,
        "replayed":false})
}

/// Result of a write refused by a stale expected revision; nothing was stored.
pub(crate) fn conflict(change: &Change, revision: u64, current: Option<&Plan>) -> Value {
    json!({"status":"conflict","request_id":change.request_id,"account":change.account,
        "expected_revision":change.expected_revision,"plan_revision":revision,
        "plan":current,"replayed":false})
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
    pub account: String,
    pub old: Option<Plan>,
    pub new: Option<Plan>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Explicit regression assertions")]
mod tests {
    use super::*;

    /// The price is bounded to two decimals, the period is known and the note is checked.
    #[test]
    fn set_plan_validation() {
        assert_eq!(
            set_plan(20.0, Some("month"), None).unwrap(),
            SetPlan {
                price_usd: 20.0,
                period: Period::Month,
                note: None
            }
        );
        assert_eq!(
            set_plan(199.99, Some("month"), Some(" Max "))
                .unwrap()
                .note
                .as_deref(),
            Some("Max")
        );
        assert!(set_plan(10_000.0, Some("month"), None).is_ok());
        for price in [0.0, -5.0, 0.001, 19.999, 10_000.01, f64::NAN, f64::INFINITY] {
            assert_eq!(set_plan(price, Some("month"), None), Err("invalid_request"));
        }
        assert_eq!(set_plan(20.0, Some("year"), None), Err("invalid_request"));
        assert_eq!(set_plan(20.0, None, None), Err("invalid_request"));
        assert_eq!(
            set_plan(20.0, Some("month"), Some("a\nb")),
            Err("invalid_request")
        );
        assert_eq!(
            set_plan(20.0, Some("month"), Some("  ")).unwrap().note,
            None
        );
        let long = "я".repeat(priority::MAX_REASON_BYTES / 2 + 1);
        assert_eq!(
            set_plan(20.0, Some("month"), Some(&long)),
            Err("invalid_request")
        );
    }
}
