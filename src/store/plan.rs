//! Persistence of owner plan prices and their append-only audit.
//!
//! The plan revision is the revision of the newest audit entry (0 before the
//! first change). A change commits the plan, its revision and its audit entry in
//! one immediate transaction. Audit rows are never updated or deleted; each one
//! also binds its request id to the actor and payload for idempotent replay.
//! The pattern is the one of [`super::priority`].

use super::{PriorityError, QuotaStore, Result};
use crate::plan::{self, AuditEntry, Change, Plan};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;

/// Reads the current plan revision.
fn current_revision(conn: &rusqlite::Connection) -> rusqlite::Result<u64> {
    conn.query_row(
        "SELECT coalesce(max(revision),0) FROM quota_plan_audit",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| u64::try_from(value).unwrap_or(0))
}

/// Decodes a stored plan, rejecting corrupt JSON as a storage failure.
fn decode(text: Option<String>) -> std::result::Result<Option<Plan>, PriorityError> {
    text.map(|text| serde_json::from_str(&text).map_err(|_| PriorityError::Store))
        .transpose()
}

/// Reads one account's stored plan.
fn stored(tx: &Transaction<'_>, account: &str) -> std::result::Result<Option<Plan>, PriorityError> {
    decode(
        tx.query_row(
            "SELECT plan_json FROM quota_plans WHERE account=?",
            [account],
            |row| row.get(0),
        )
        .optional()?,
    )
}

/// Returns the stored result of a matching replay, or a conflict for another actor or payload.
fn replay(
    tx: &Transaction<'_>,
    change: &Change,
    actor: u32,
) -> std::result::Result<Option<Value>, PriorityError> {
    let stored: Option<(i64, String, String)> = tx
        .query_row(
            "SELECT actor_uid,payload,result_json FROM quota_plan_audit WHERE request_id=?",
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
    /// Creates the additive plan and audit tables; older binaries ignore them.
    pub(super) fn plan_schema(tx: &Transaction<'_>) -> Result<()> {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS quota_plans (\
             account TEXT PRIMARY KEY NOT NULL, plan_json TEXT NOT NULL);\
             CREATE TABLE IF NOT EXISTS quota_plan_audit (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, revision INTEGER NOT NULL UNIQUE,\
             at REAL NOT NULL, actor_uid INTEGER NOT NULL, request_id TEXT NOT NULL UNIQUE,\
             action TEXT NOT NULL, account TEXT NOT NULL, payload TEXT NOT NULL,\
             old_json TEXT, new_json TEXT, result_json TEXT NOT NULL);",
        )?;
        Ok(())
    }

    /// Reads the plan revision and every stored plan, by account.
    pub fn plans(&self) -> std::result::Result<(u64, Vec<Plan>), PriorityError> {
        let revision = current_revision(&self.conn)?;
        let mut statement = self
            .conn
            .prepare("SELECT plan_json FROM quota_plans ORDER BY account")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut plans = Vec::new();
        for row in rows {
            if let Some(plan) = decode(Some(row?))? {
                plans.push(plan);
            }
        }
        Ok((revision, plans))
    }

    /// Returns the stored result when `request_id` was already applied for this actor
    /// and payload, `None` for a new id, or a conflict.
    pub fn plan_replay(
        &mut self,
        change: &Change,
        actor: u32,
    ) -> std::result::Result<Option<Value>, PriorityError> {
        let tx = self.conn.transaction()?;
        let found = replay(&tx, change, actor)?;
        tx.commit()?;
        Ok(found)
    }

    /// Applies one set or clear under compare-and-set on the plan revision.
    ///
    /// A matching replay returns the original result even when its expected
    /// revision is now stale. A stale expected revision of a new request returns
    /// an unstored `conflict` result.
    pub fn plan_write(
        &mut self,
        change: &Change,
        actor: u32,
        at: f64,
    ) -> std::result::Result<Value, PriorityError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(result) = replay(&tx, change, actor)? {
            tx.commit()?;
            return Ok(result);
        }
        let current = current_revision(&tx)?;
        let previous = stored(&tx, &change.account)?;
        if current != change.expected_revision {
            tx.commit()?;
            return Ok(plan::conflict(change, current, previous.as_ref()));
        }
        let revision = current.checked_add(1).ok_or(PriorityError::Store)?;
        let stored_revision = i64::try_from(revision).map_err(|_| PriorityError::Store)?;
        let new = change.set.as_ref().map(|set| Plan {
            account: change.account.clone(),
            price_usd: set.price_usd,
            period: set.period,
            note: set.note.clone(),
            set_at: at,
            set_by_uid: actor,
            revision,
        });
        let encode = |plan: &Option<Plan>| {
            plan.as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|_| PriorityError::Store)
        };
        let (old_json, new_json) = (encode(&previous)?, encode(&new)?);
        match &new_json {
            Some(json) => tx.execute(
                "INSERT INTO quota_plans(account,plan_json) VALUES(?1,?2) \
                 ON CONFLICT(account) DO UPDATE SET plan_json=excluded.plan_json",
                params![change.account, json],
            )?,
            None => tx.execute("DELETE FROM quota_plans WHERE account=?", [&change.account])?,
        };
        tx.execute(
            "INSERT INTO quota_plan_audit(revision,at,actor_uid,request_id,action,account,payload,old_json,new_json,result_json) \
             VALUES(?,?,?,?,?,?,?,?,?,'')",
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
        let result = plan::applied(change, revision, audit_id, previous.as_ref(), new.as_ref());
        tx.execute(
            "UPDATE quota_plan_audit SET result_json=? WHERE id=?",
            params![result.to_string(), audit_id],
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Reads one audit page, newest first, of entries older than `before`.
    pub fn plan_audit(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> std::result::Result<Vec<AuditEntry>, PriorityError> {
        let mut statement = self.conn.prepare(
            "SELECT id,revision,at,actor_uid,request_id,action,account,old_json,new_json \
             FROM quota_plan_audit WHERE id < ? ORDER BY id DESC LIMIT ?",
        )?;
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
