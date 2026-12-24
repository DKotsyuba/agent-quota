//! Owner plan prices per account: the subscription price a dashboard uses to
//! show task cost in subscription terms.
//!
//! A plan is informational only: it takes no part in capacity, pace capacity or
//! the hook. Every committed change advances the plan revision and appends one
//! audit entry.

use crate::priority;
use crate::setting::AccountSetting;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Smallest accepted price in US dollars.
pub(crate) const MIN_PRICE_USD: f64 = 0.01;
/// Largest accepted price in US dollars.
pub(crate) const MAX_PRICE_USD: f64 = 10_000.0;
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

/// Requested value of a `plan_set`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetPlan {
    pub price_usd: f64,
    pub period: Period,
    pub note: Option<String>,
}

impl AccountSetting for SetPlan {
    const KIND: &'static str = "plan";
    type Record = Plan;

    /// The requested price, period and note.
    fn payload(&self) -> Value {
        json!({"price_usd":self.price_usd,"period":self.period,"note":self.note})
    }

    /// The plan as committed.
    fn record(&self, account: &str, set_at: f64, set_by_uid: u32, revision: u64) -> Plan {
        Plan {
            account: account.to_owned(),
            price_usd: self.price_usd,
            period: self.period,
            note: self.note.clone(),
            set_at,
            set_by_uid,
            revision,
        }
    }

    /// The priced account.
    fn account(record: &Plan) -> &str {
        &record.account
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
