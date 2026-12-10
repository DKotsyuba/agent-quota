//! Last probe failure per account and collector source.
//!
//! A row holds only a fixed allowlisted failure code and when that code began to
//! repeat without interruption. A different code restarts `since`; a success deletes
//! the row. A change (a new code or a cleared row) advances the capacity revision in the
//! same transaction so cached reads refresh; a repeat of the same code only refreshes
//! `updated_at`. No credential material or free-form diagnostic is ever stored.

use super::{QuotaStore, Result, advance_revision, invalid};
use crate::quota::AccountId;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// Rows one account may hold: far above the number of sources a configuration admits.
const MAX_PER_ACCOUNT: i64 = 64;

/// One stored probe failure.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeFailure {
    /// Account the failing source belongs to.
    pub account: String,
    /// Stable collector source identity.
    pub source: String,
    /// Fixed allowlisted failure code.
    pub code: String,
    /// Unix seconds when this code started to repeat without a success.
    pub since: f64,
    /// Unix seconds of the latest report of this code.
    pub updated_at: f64,
}

impl QuotaStore {
    /// Additive schema of the failure table.
    pub(super) fn failure_schema(tx: &Transaction<'_>) -> Result<()> {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS quota_probe_failure (\
             account_id TEXT NOT NULL REFERENCES provider_accounts(account_id),\
             source TEXT NOT NULL CHECK(length(trim(source))>0), code TEXT NOT NULL,\
             since REAL NOT NULL, updated_at REAL NOT NULL, PRIMARY KEY(account_id,source));",
        )?;
        Ok(())
    }

    /// Records one failed probe. The same code keeps `since`; another code or a first
    /// failure starts it at `at`. Returns whether the stored fact changed.
    ///
    /// # Errors
    /// Invalid arguments, an unregistered account and storage failures change nothing.
    pub fn record_probe_failure(
        &mut self,
        account: &AccountId,
        source: &str,
        code: &str,
        at: f64,
    ) -> Result<bool> {
        if source.trim().is_empty()
            || source.len() > 128
            || source.chars().any(char::is_control)
            || code.is_empty()
            || code.len() > 128
            || code.chars().any(char::is_control)
            || !at.is_finite()
            || at < 0.0
        {
            return Err(invalid("invalid probe failure"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored: Option<String> = tx
            .query_row(
                "SELECT code FROM quota_probe_failure WHERE account_id=? AND source=?",
                params![account.as_str(), source],
                |row| row.get(0),
            )
            .optional()?;
        let changed = stored.as_deref() != Some(code);
        if changed {
            let count: i64 = tx.query_row(
                "SELECT count(*) FROM quota_probe_failure WHERE account_id=?",
                [account.as_str()],
                |row| row.get(0),
            )?;
            if stored.is_none() && count >= MAX_PER_ACCOUNT {
                return Err(invalid("too many probe failures"));
            }
            tx.execute(
                "INSERT INTO quota_probe_failure(account_id,source,code,since,updated_at) VALUES(?,?,?,?,?) \
                 ON CONFLICT(account_id,source) DO UPDATE SET code=excluded.code,since=excluded.since,updated_at=excluded.updated_at",
                params![account.as_str(), source, code, at, at],
            )?;
            advance_revision(&tx)?;
        } else {
            tx.execute(
                "UPDATE quota_probe_failure SET updated_at=max(updated_at,?) WHERE account_id=? AND source=?",
                params![at, account.as_str(), source],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Deletes the failure after a successful collection. Returns whether a row existed.
    ///
    /// # Errors
    /// Storage failures change nothing.
    pub fn clear_probe_failure(&mut self, account: &AccountId, source: &str) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM quota_probe_failure WHERE account_id=? AND source=?",
            params![account.as_str(), source],
        )?;
        if removed != 0 {
            advance_revision(&tx)?;
        }
        tx.commit()?;
        Ok(removed != 0)
    }

    /// Reads every stored failure ordered by account and source.
    ///
    /// # Errors
    /// Returns a SQLite error if the database cannot be read.
    pub fn probe_failures(&self) -> Result<Vec<ProbeFailure>> {
        probe_failures_on(&self.conn, None)
    }
}

/// Reads the failures of one account, or of all accounts without a filter.
pub(super) fn probe_failures_on(
    conn: &rusqlite::Connection,
    account: Option<&AccountId>,
) -> Result<Vec<ProbeFailure>> {
    let mut stmt = conn.prepare(
        "SELECT account_id,source,code,since,updated_at FROM quota_probe_failure \
         WHERE (?1 IS NULL OR account_id=?1) ORDER BY account_id,source LIMIT 4096",
    )?;
    let rows = stmt.query_map([account.map(AccountId::as_str)], |row| {
        Ok(ProbeFailure {
            account: row.get(0)?,
            source: row.get(1)?,
            code: row.get(2)?,
            since: row.get(3)?,
            updated_at: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Isolated store assertions")]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Opens a store in a private directory, with two registered accounts.
    fn open() -> (tempfile::TempDir, QuotaStore, AccountId, AccountId) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut store = QuotaStore::open(&dir.path().join("quota.sqlite")).unwrap();
        let (one, two): (AccountId, AccountId) = ("one".parse().unwrap(), "two".parse().unwrap());
        store.register_account(&one).unwrap();
        store.register_account(&two).unwrap();
        (dir, store, one, two)
    }

    /// `since` survives repeats and restarts, another code restarts it, a success deletes
    /// the row, and only real changes advance the revision.
    #[test]
    fn failures_keep_their_start_across_repeats_and_reopen() {
        let (dir, mut store, one, two) = open();
        let revision = |store: &QuotaStore| store.read_account(&one).unwrap().revision;
        let base = revision(&store);
        assert!(
            store
                .record_probe_failure(&one, "src", "credential_logged_out", 100.0)
                .unwrap()
        );
        assert_eq!(revision(&store), base + 1);
        // The same code is not a change: `since` and the revision stay, `updated_at` moves.
        assert!(
            !store
                .record_probe_failure(&one, "src", "credential_logged_out", 400.0)
                .unwrap()
        );
        assert!(
            !store
                .record_probe_failure(&one, "src", "credential_logged_out", 300.0)
                .unwrap()
        );
        assert_eq!(revision(&store), base + 1);
        let stored = store.read_account(&one).unwrap().probe_failures;
        assert_eq!(stored.len(), 1);
        assert_eq!(
            (
                stored[0].since,
                stored[0].updated_at,
                stored[0].code.as_str()
            ),
            (100.0, 400.0, "credential_logged_out")
        );
        // Other accounts and sources are separate rows.
        store
            .record_probe_failure(&two, "src", "credential_expired", 500.0)
            .unwrap();
        store
            .record_probe_failure(&one, "other", "credential_unavailable", 600.0)
            .unwrap();
        assert_eq!(store.read_account(&one).unwrap().probe_failures.len(), 2);
        assert_eq!(store.probe_failures().unwrap().len(), 3);
        drop(store);
        let mut store = QuotaStore::open(&dir.path().join("quota.sqlite")).unwrap();
        let reopened = store.read_account(&one).unwrap().probe_failures;
        assert_eq!(reopened[1].since, 100.0);
        // Another code starts a new run; a success removes the row once.
        assert!(
            store
                .record_probe_failure(&one, "src", "credential_expired", 700.0)
                .unwrap()
        );
        assert_eq!(
            store.read_account(&one).unwrap().probe_failures[1].since,
            700.0
        );
        let before = revision(&store);
        assert!(store.clear_probe_failure(&one, "src").unwrap());
        assert!(!store.clear_probe_failure(&one, "src").unwrap());
        assert_eq!(revision(&store), before + 1);
        assert_eq!(store.probe_failures().unwrap().len(), 2);
    }

    /// Bad arguments, unknown accounts and a runaway row count are refused without a change.
    #[test]
    fn invalid_failures_are_refused() {
        let (_dir, mut store, one, _two) = open();
        let ghost: AccountId = "ghost".parse().unwrap();
        for (source, code, at) in [
            ("", "credential_expired", 1.0),
            ("src", "", 1.0),
            ("src", "line\nbreak", 1.0),
            ("src", "credential_expired", f64::NAN),
            ("src", "credential_expired", -1.0),
        ] {
            assert!(store.record_probe_failure(&one, source, code, at).is_err());
        }
        assert!(
            store
                .record_probe_failure(&ghost, "src", "credential_expired", 1.0)
                .is_err()
        );
        for index in 0..MAX_PER_ACCOUNT {
            store
                .record_probe_failure(&one, &format!("src-{index}"), "credential_expired", 1.0)
                .unwrap();
        }
        assert!(
            store
                .record_probe_failure(&one, "overflow", "credential_expired", 1.0)
                .is_err()
        );
        // An existing row can still change at the limit.
        assert!(
            store
                .record_probe_failure(&one, "src-0", "credential_logged_out", 2.0)
                .unwrap()
        );
        assert_eq!(
            store.probe_failures().unwrap().len(),
            MAX_PER_ACCOUNT as usize
        );
    }
}
