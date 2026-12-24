//! Owner settings keyed by account: plan prices and display names.
//!
//! Both follow one contract: a stored record per account, a revision of its own,
//! compare-and-set, an idempotent request id and an append-only audit. A kind of
//! setting implements [`AccountSetting`]; its requests, results and tables are
//! derived from [`AccountSetting::KIND`].

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

/// Number of audit entries per page when the request names none.
pub(crate) const AUDIT_DEFAULT_LIMIT: usize = 50;
/// Largest accepted audit page size.
pub(crate) const AUDIT_MAX_LIMIT: usize = 200;

/// A requested value of one kind of account setting.
pub(crate) trait AccountSetting {
    /// Name of the kind: it names the tables (`quota_{KIND}s`,
    /// `quota_{KIND}_audit`), the result keys (`{KIND}`, `{KIND}_revision`) and
    /// must therefore stay a fixed identifier.
    const KIND: &'static str;
    /// The record as committed and published.
    type Record: Serialize + DeserializeOwned;

    /// The requested fields, part of the canonical replay payload.
    fn payload(&self) -> Value;

    /// The record this request commits.
    fn record(&self, account: &str, set_at: f64, set_by_uid: u32, revision: u64) -> Self::Record;

    /// The account a stored record belongs to.
    fn account(record: &Self::Record) -> &str;
}

/// A validated write request, before the server assigns time and revision.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Change<S> {
    pub account: String,
    /// `None` clears the account's record.
    pub set: Option<S>,
    pub expected_revision: u64,
    pub request_id: String,
}

impl<S: AccountSetting> Change<S> {
    /// Canonical request payload; a replayed request id must match it exactly.
    pub(crate) fn payload(&self) -> String {
        let set = self.set.as_ref().map(AccountSetting::payload);
        json!({"account":self.account,"set":set,"expected_revision":self.expected_revision})
            .to_string()
    }

    /// Result of an applied write, stored verbatim for idempotent replay.
    pub(crate) fn applied(
        &self,
        revision: u64,
        audit_id: i64,
        previous: Option<&S::Record>,
        record: Option<&S::Record>,
    ) -> Value {
        let mut value = json!({"status":"applied","request_id":self.request_id,
            "account":self.account,"audit_id":audit_id,"previous":previous,"replayed":false});
        value[format!("{}_revision", S::KIND)] = json!(revision);
        value[S::KIND] = json!(record);
        value
    }

    /// Result of a write refused by a stale expected revision; nothing was stored.
    pub(crate) fn conflict(&self, revision: u64, current: Option<&S::Record>) -> Value {
        let mut value = json!({"status":"conflict","request_id":self.request_id,
            "account":self.account,"expected_revision":self.expected_revision,"replayed":false});
        value[format!("{}_revision", S::KIND)] = json!(revision);
        value[S::KIND] = json!(current);
        value
    }
}

/// One append-only audit entry.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct AuditEntry<R> {
    pub id: i64,
    pub revision: u64,
    /// Server commit time in Unix seconds.
    pub at: f64,
    pub actor_uid: u32,
    pub request_id: String,
    /// `set` or `clear`.
    pub action: String,
    pub account: String,
    pub old: Option<R>,
    pub new: Option<R>,
}
