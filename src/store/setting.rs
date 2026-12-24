//! Persistence of account-keyed owner settings (plan prices and labels) and
//! their append-only audit.
//!
//! Each kind has its own two tables and revision: the revision of its newest
//! audit entry (0 before the first change). A change commits the record, its
//! revision and its audit entry in one immediate transaction. Audit rows are
//! never updated or deleted; each one also binds its request id to the actor and
//! payload for idempotent replay. The pattern is the one of [`super::priority`].
//!
//! Table names come only from [`AccountSetting::KIND`], a fixed identifier.

use super::{PriorityError, QuotaStore, Result};
use crate::setting::{AccountSetting, AuditEntry, Change};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Reads the current revision of one kind of setting.
fn current_revision<S: AccountSetting>(conn: &rusqlite::Connection) -> rusqlite::Result<u64> {
    conn.query_row(
        &format!(
            "SELECT coalesce(max(revision),0) FROM quota_{}_audit",
            S::KIND
        ),
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| u64::try_from(value).unwrap_or(0))
}

/// Decodes a stored record, rejecting corrupt JSON as a storage failure.
fn decode<R: DeserializeOwned>(
    text: Option<String>,
) -> std::result::Result<Option<R>, PriorityError> {
    text.map(|text| serde_json::from_str(&text).map_err(|_| PriorityError::Store))
        .transpose()
}

/// Returns the stored result of a matching replay, or a conflict for another actor or payload.
fn replay<S: AccountSetting>(
    tx: &Transaction<'_>,
    change: &Change<S>,
    actor: u32,
) -> std::result::Result<Option<Value>, PriorityError> {
    let stored: Option<(i64, String, String)> = tx
        .query_row(
            &format!(
                "SELECT actor_uid,payload,result_json FROM quota_{}_audit WHERE request_id=?",
                S::KIND
            ),
            [&change.request_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((stored_actor, payload, result)) = stored else {
        return Ok(None);
    };
    if stored_actor != i64::from(actor) || payload != change.payload() {
        return Err(PriorityError::Conflict);
    }
    let mut value: Value = serde_json::from_str(&result).map_err(|_| PriorityError::Store)?;
    value["replayed"] = Value::Bool(true);
    Ok(Some(value))
}

impl QuotaStore {
    /// Creates the additive record and audit tables of one kind; older binaries ignore them.
    pub(super) fn setting_schema<S: AccountSetting>(tx: &Transaction<'_>) -> Result<()> {
        let kind = S::KIND;
        tx.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS quota_{kind}s (\
             account TEXT PRIMARY KEY NOT NULL, {kind}_json TEXT NOT NULL);\
             CREATE TABLE IF NOT EXISTS quota_{kind}_audit (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, revision INTEGER NOT NULL UNIQUE,\
             at REAL NOT NULL, actor_uid INTEGER NOT NULL, request_id TEXT NOT NULL UNIQUE,\
             action TEXT NOT NULL, account TEXT NOT NULL, payload TEXT NOT NULL,\
             old_json TEXT, new_json TEXT, result_json TEXT NOT NULL);"
        ))?;
        Ok(())
    }

    /// Reads the revision and every stored record of one kind, by account.
    pub fn settings<S: AccountSetting>(
        &self,
    ) -> std::result::Result<(u64, Vec<S::Record>), PriorityError> {
        let revision = current_revision::<S>(&self.conn)?;
        let mut statement = self.conn.prepare(&format!(
            "SELECT {0}_json FROM quota_{0}s ORDER BY account",
            S::KIND
        ))?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut records = Vec::new();
        for row in rows {
            if let Some(record) = decode(Some(row?))? {
                records.push(record);
            }
        }
        Ok((revision, records))
    }

    /// Returns the stored result when `request_id` was already applied for this actor
    /// and payload, `None` for a new id, or a conflict.
    pub fn setting_replay<S: AccountSetting>(
        &mut self,
        change: &Change<S>,
        actor: u32,
    ) -> std::result::Result<Option<Value>, PriorityError> {
        let tx = self.conn.transaction()?;
        let found = replay(&tx, change, actor)?;
        tx.commit()?;
        Ok(found)
    }

    /// Applies one set or clear under compare-and-set on the kind's revision.
    ///
    /// A matching replay returns the original result even when its expected
    /// revision is now stale. A stale expected revision of a new request returns
    /// an unstored `conflict` result.
    pub fn setting_write<S: AccountSetting>(
        &mut self,
        change: &Change<S>,
        actor: u32,
        at: f64,
    ) -> std::result::Result<Value, PriorityError> {
        let kind = S::KIND;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(result) = replay(&tx, change, actor)? {
            tx.commit()?;
            return Ok(result);
        }
        let current = current_revision::<S>(&tx)?;
        let previous: Option<S::Record> = decode(
            tx.query_row(
                &format!("SELECT {kind}_json FROM quota_{kind}s WHERE account=?"),
                [&change.account],
                |row| row.get(0),
            )
            .optional()?,
        )?;
        if current != change.expected_revision {
            tx.commit()?;
            return Ok(change.conflict(current, previous.as_ref()));
        }
        let revision = current.checked_add(1).ok_or(PriorityError::Store)?;
        let stored_revision = i64::try_from(revision).map_err(|_| PriorityError::Store)?;
        let new = change
            .set
            .as_ref()
            .map(|set| set.record(&change.account, at, actor, revision));
        let encode = |record: &Option<S::Record>| {
            record
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|_| PriorityError::Store)
        };
        let (old_json, new_json) = (encode(&previous)?, encode(&new)?);
        match &new_json {
            Some(json) => tx.execute(
                &format!(
                    "INSERT INTO quota_{kind}s(account,{kind}_json) VALUES(?1,?2) \
                     ON CONFLICT(account) DO UPDATE SET {kind}_json=excluded.{kind}_json"
                ),
                params![change.account, json],
            )?,
            None => tx.execute(
                &format!("DELETE FROM quota_{kind}s WHERE account=?"),
                [&change.account],
            )?,
        };
        tx.execute(
            &format!(
                "INSERT INTO quota_{kind}_audit(revision,at,actor_uid,request_id,action,account,payload,old_json,new_json,result_json) \
                 VALUES(?,?,?,?,?,?,?,?,?,'')"
            ),
            params![
                stored_revision,
                at,
                i64::from(actor),
                change.request_id,
                if new.is_some() { "set" } else { "clear" },
                change.account,
                change.payload(),
                old_json,
                new_json
            ],
        )?;
        let audit_id = tx.last_insert_rowid();
        let result = change.applied(revision, audit_id, previous.as_ref(), new.as_ref());
        tx.execute(
            &format!("UPDATE quota_{kind}_audit SET result_json=? WHERE id=?"),
            params![result.to_string(), audit_id],
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Reads one audit page of one kind, newest first, of entries older than `before`.
    pub fn setting_audit<S: AccountSetting>(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> std::result::Result<Vec<AuditEntry<S::Record>>, PriorityError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT id,revision,at,actor_uid,request_id,action,account,old_json,new_json \
             FROM quota_{}_audit WHERE id < ? ORDER BY id DESC LIMIT ?",
            S::KIND
        ))?;
        let rows = statement.query_map(
            params![
                before.unwrap_or(i64::MAX),
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            },
        )?;
        let mut entries = Vec::new();
        for row in rows {
            let (id, revision, at, actor, request_id, action, account, old, new) = row?;
            entries.push(AuditEntry {
                id,
                revision: u64::try_from(revision).map_err(|_| PriorityError::Store)?,
                at,
                actor_uid: u32::try_from(actor).map_err(|_| PriorityError::Store)?,
                request_id,
                action,
                account,
                old: decode(old)?,
                new: decode(new)?,
            });
        }
        Ok(entries)
    }
}
