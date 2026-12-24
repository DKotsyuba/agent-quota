//! Persistence of owner priority rules and their append-only audit.
//!
//! The priority revision is the revision of the newest audit entry (0 before the
//! first change). A change commits the rule, its revision and its audit entry in
//! one immediate transaction. Audit rows are never updated or deleted; each one
//! also binds its request id to the actor and payload for idempotent replay.

use super::{QuotaStore, Result};
use crate::priority::{self, AuditEntry, Change, Rule};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;

/// Outcome of a write that can be refused without a storage failure.
#[derive(Debug)]
pub enum PriorityError {
    /// The request id is already bound to another actor or payload.
    Conflict,
    /// SQLite or data failure.
    Store,
}

impl From<rusqlite::Error> for PriorityError {
    /// Hides SQLite details behind one fixed failure.
    fn from(_: rusqlite::Error) -> Self {
        Self::Store
    }
}

impl From<super::StoreError> for PriorityError {
    /// Hides storage details behind one fixed failure.
    fn from(_: super::StoreError) -> Self {
        Self::Store
    }
}

/// Reads the current priority revision.
fn current_revision(conn: &rusqlite::Connection) -> rusqlite::Result<u64> {
    conn.query_row(
        "SELECT coalesce(max(revision),0) FROM quota_priority_audit",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| u64::try_from(value).unwrap_or(0))
}

/// Decodes a stored rule, rejecting corrupt JSON as a storage failure.
fn decode(text: Option<String>) -> std::result::Result<Option<Rule>, PriorityError> {
    text.map(|text| serde_json::from_str(&text).map_err(|_| PriorityError::Store))
        .transpose()
}

/// Reads one stored provider rule, or with `model` that model's rule.
fn rule(
    tx: &Transaction<'_>,
    provider: &str,
    model: Option<&str>,
) -> std::result::Result<Option<Rule>, PriorityError> {
    let text = match model {
        None => tx.query_row(
            "SELECT rule_json FROM quota_priority_rules WHERE provider=?",
            [provider],
            |row| row.get(0),
        ),
        Some(model) => tx.query_row(
            "SELECT rule_json FROM quota_priority_model_rules WHERE provider=? AND model=?",
            [provider, model],
            |row| row.get(0),
        ),
    };
    decode(text.optional()?)
}

/// Returns the stored result of a matching replay, or a conflict for another actor or payload.
fn replay(
    tx: &Transaction<'_>,
    change: &Change,
    actor: u32,
) -> std::result::Result<Option<Value>, PriorityError> {
    let stored: Option<(i64, String, String)> = tx
        .query_row(
            "SELECT actor_uid,payload,result_json FROM quota_priority_audit WHERE request_id=?",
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
    /// Creates the additive rule and audit tables and adds the nullable audit
    /// `model` column to an older audit table. Older binaries ignore both and keep
    /// reading and writing provider rules.
    pub(super) fn priority_schema(tx: &Transaction<'_>) -> Result<()> {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS quota_priority_rules (\
             provider TEXT PRIMARY KEY NOT NULL, rule_json TEXT NOT NULL);\
             CREATE TABLE IF NOT EXISTS quota_priority_audit (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, revision INTEGER NOT NULL UNIQUE,\
             at REAL NOT NULL, actor_uid INTEGER NOT NULL, request_id TEXT NOT NULL UNIQUE,\
             action TEXT NOT NULL, provider TEXT NOT NULL, payload TEXT NOT NULL,\
             old_json TEXT, new_json TEXT, result_json TEXT NOT NULL);\
             CREATE TABLE IF NOT EXISTS quota_priority_model_rules (\
             provider TEXT NOT NULL, model TEXT NOT NULL, rule_json TEXT NOT NULL,\
             PRIMARY KEY(provider,model));",
        )?;
        let has_model: i64 = tx.query_row(
            "SELECT count(*) FROM pragma_table_info('quota_priority_audit') WHERE name='model'",
            [],
            |row| row.get(0),
        )?;
        if has_model == 0 {
            tx.execute_batch("ALTER TABLE quota_priority_audit ADD COLUMN model TEXT;")?;
        }
        Ok(())
    }

    /// Reads the priority revision and every stored rule, expired ones included:
    /// provider rules by provider, then model rules by provider and model.
    pub fn priority_rules(&self) -> std::result::Result<(u64, Vec<Rule>), PriorityError> {
        let revision = current_revision(&self.conn)?;
        let mut rules = Vec::new();
        for query in [
            "SELECT rule_json FROM quota_priority_rules ORDER BY provider",
            "SELECT rule_json FROM quota_priority_model_rules ORDER BY provider,model",
        ] {
            let mut statement = self.conn.prepare(query)?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                if let Some(rule) = decode(Some(row?))? {
                    rules.push(rule);
                }
            }
        }
        Ok((revision, rules))
    }

    /// Returns the stored result when `request_id` was already applied for this actor
    /// and payload, `None` for a new id, or a conflict.
    pub fn priority_replay(
        &mut self,
        change: &Change,
        actor: u32,
    ) -> std::result::Result<Option<Value>, PriorityError> {
        let tx = self.conn.transaction()?;
        let found = replay(&tx, change, actor)?;
        tx.commit()?;
        Ok(found)
    }

    /// Applies one set or clear under compare-and-set on the priority revision.
    ///
    /// A matching replay returns the original result even when its expected
    /// revision is now stale. A stale expected revision of a new request returns
    /// an unstored `conflict` result. `expires_at` is the concrete expiry of a set.
    pub fn priority_write(
        &mut self,
        change: &Change,
        expires_at: Option<f64>,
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
        let previous = rule(&tx, &change.provider, change.model.as_deref())?;
        if current != change.expected_revision {
            tx.commit()?;
            return Ok(priority::conflict(change, current, previous.as_ref()));
        }
        let revision = current.checked_add(1).ok_or(PriorityError::Store)?;
        let stored_revision = i64::try_from(revision).map_err(|_| PriorityError::Store)?;
        let new = change.set.as_ref().map(|set| Rule {
            provider: change.provider.clone(),
            model: change.model.clone(),
            multiplier: set.multiplier,
            excluded: set.excluded,
            expiry: set.expiry,
            expires_at,
            reason: set.reason.clone(),
            set_at: at,
            set_by_uid: actor,
            revision,
        });
        let encode = |rule: &Option<Rule>| {
            rule.as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|_| PriorityError::Store)
        };
        let (old_json, new_json) = (encode(&previous)?, encode(&new)?);
        match (&new_json, change.model.as_deref()) {
            (Some(json), None) => tx.execute(
                "INSERT INTO quota_priority_rules(provider,rule_json) VALUES(?1,?2) \
                 ON CONFLICT(provider) DO UPDATE SET rule_json=excluded.rule_json",
                params![change.provider, json],
            )?,
            (Some(json), Some(model)) => tx.execute(
                "INSERT INTO quota_priority_model_rules(provider,model,rule_json) VALUES(?1,?2,?3) \
                 ON CONFLICT(provider,model) DO UPDATE SET rule_json=excluded.rule_json",
                params![change.provider, model, json],
            )?,
            (None, None) => tx.execute(
                "DELETE FROM quota_priority_rules WHERE provider=?",
                [&change.provider],
            )?,
            (None, Some(model)) => tx.execute(
                "DELETE FROM quota_priority_model_rules WHERE provider=? AND model=?",
                [&change.provider, model],
            )?,
        };
        tx.execute(
            "INSERT INTO quota_priority_audit(revision,at,actor_uid,request_id,action,provider,model,payload,old_json,new_json,result_json) \
             VALUES(?,?,?,?,?,?,?,?,?,?,'')",
            params![
                stored_revision,
                at,
                i64::from(actor),
                change.request_id,
                if new.is_some() { "set" } else { "clear" },
                change.provider,
                change.model,
                change.payload(),
                old_json,
                new_json
            ],
        )?;
        let audit_id = tx.last_insert_rowid();
        let result = priority::applied(change, revision, audit_id, previous.as_ref(), new.as_ref());
        tx.execute(
            "UPDATE quota_priority_audit SET result_json=? WHERE id=?",
            params![result.to_string(), audit_id],
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// Reads one audit page, newest first, of entries older than `before`.
    pub fn priority_audit(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> std::result::Result<Vec<AuditEntry>, PriorityError> {
        let mut statement = self.conn.prepare(
            "SELECT id,revision,at,actor_uid,request_id,action,provider,old_json,new_json,model \
             FROM quota_priority_audit WHERE id < ? ORDER BY id DESC LIMIT ?",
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
                    row.get::<_, Option<String>>(9)?,
                ))
            },
        )?;
        let mut entries = Vec::new();
        for row in rows {
            let (id, revision, at, actor, request_id, action, provider, old, new, model) = row?;
            entries.push(AuditEntry {
                id,
                revision: u64::try_from(revision).map_err(|_| PriorityError::Store)?,
                at,
                actor_uid: u32::try_from(actor).map_err(|_| PriorityError::Store)?,
                request_id,
                action,
                provider,
                model,
                old: decode(old)?,
                new: decode(new)?,
            });
        }
        Ok(entries)
    }
}
