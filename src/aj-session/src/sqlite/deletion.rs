//! Reclaim a continuation without changing any surviving branch.
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use aj_agent::events::AgentId;
use rusqlite::params;

use super::{SqliteError, ThreadId, ThreadRow};
use crate::{ProjectSessions, SessionError};

/// What committing a preview will remove. Threads count selectable Main
/// continuations, including archived ones. Agents count lost transcripts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deletion {
    pub session_deleted: bool,
    pub threads: u64,
    pub entries: u64,
    pub agents: u64,
    pub revision: String,
}

impl ProjectSessions {
    /// Preview with None, then pass that same preview to commit. The host
    /// must hold the session lock and exclude live writers during deletion.
    /// No legacy files are read, imported or removed.
    pub fn delete(
        &self,
        session: &str,
        thread: Option<i64>,
        confirm: Option<&Deletion>,
    ) -> Result<Deletion, SessionError> {
        self.sqlite_writer()?
            .delete(session, thread, confirm)
            .map_err(|error| match error {
                SqliteError::Invalid(reason) => SessionError::DeletionConflict(reason),
                other => other.into(),
            })
    }
}

// Missing means remove the thread. ALL keeps the whole transcript.
const ALL: u64 = u64::MAX;

fn retained(rows: &[ThreadRow], target: Option<ThreadId>) -> BTreeMap<ThreadId, u64> {
    let mut keep = BTreeMap::new();
    if let Some(target) = target {
        // Parents always precede children. Propagate the furthest needed
        // fork point up the tree, even through already hidden ancestors.
        for row in rows.iter().rev() {
            if row.owner == AgentId::Main && !row.history_only && row.id != target {
                keep.insert(row.id, ALL);
            }
            if keep.contains_key(&row.id)
                && let Some((parent, at)) = row.parent
            {
                let end = keep.entry(parent).or_default();
                *end = (*end).max(at);
            }
        }
        // Child history is shared at the parent's spawn anchor, not at
        // the time the child wrote its first (or last) entry.
        for row in rows {
            if row.owner != AgentId::Main
                && (keep.contains_key(&row.id)
                    || row.parent.is_some_and(|(parent, at)| {
                        keep.get(&parent).is_some_and(|end| *end >= at)
                    }))
            {
                keep.insert(row.id, ALL);
            }
        }
    }
    keep
}

impl super::SqliteStore {
    pub(super) fn delete(
        &self,
        name: &str,
        target: Option<ThreadId>,
        confirm: Option<&Deletion>,
    ) -> Result<Deletion, SqliteError> {
        let (tx, session) = self.write(name)?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE thread IN (SELECT id FROM threads WHERE session = ?1))",
            [session],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(SqliteError::Invalid(
                "session has recorded background tasks. Open it and settle them before deleting"
                    .into(),
            ));
        }
        let rows = self.threads(name)?;
        let visible = |r: &&ThreadRow| r.owner == AgentId::Main && !r.history_only;
        if let Some(id) = target
            && !rows.iter().filter(visible).any(|row| row.id == id)
        {
            return Err(SqliteError::NoThread(format!("branch {id} in {name}")));
        }
        let keep = retained(&rows, target);
        let mut revision = DefaultHasher::new();
        (&self.project_id, name, session, target).hash(&mut revision);
        tx.query_row(
            "SELECT archived FROM sessions WHERE id = ?1",
            [session],
            |r| r.get::<_, bool>(0),
        )?
        .hash(&mut revision);
        let mut annotations =
            tx.prepare("SELECT label, archived FROM threads WHERE session = ?1 ORDER BY id")?;
        for annotation in annotations.query_map([session], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, bool>(1)?))
        })? {
            annotation?.hash(&mut revision);
        }
        drop(annotations);
        let mut plan = Deletion {
            session_deleted: keep.is_empty(),
            threads: if target.is_some() {
                1
            } else {
                u64::try_from(rows.iter().filter(visible).count()).expect("thread count fits u64")
            },
            agents: 0,
            entries: 0,
            revision: String::new(),
        };
        // Include pending input identities: accepting a prompt need not
        // advance any thread's tip.
        let mut pending = tx.prepare("SELECT thread, id FROM pending WHERE thread IN (SELECT id FROM threads WHERE session = ?1) ORDER BY thread, id")?;
        for id in pending.query_map([session], |r| {
            Ok((r.get::<_, ThreadId>(0)?, r.get::<_, String>(1)?))
        })? {
            id?.hash(&mut revision);
        }
        drop(pending);
        for row in &rows {
            (row.id, row.last_seq, &row.last_entry_id, row.history_only).hash(&mut revision);
            let end = keep.get(&row.id).copied().unwrap_or(0);
            if end == ALL {
                continue;
            }
            if row.owner != AgentId::Main {
                plan.agents += 1;
            }
            // Creation metadata belongs to the session, not the root's
            // continuation. Keep it even for a fork at the system prompt.
            plan.entries += tx
                .prepare_cached(
                    "SELECT COUNT(*) FROM entries WHERE thread = ?1 AND position > ?2
                 AND (?2 = 0 OR json_extract(entry, '$.thread') IS NOT 'meta')",
                )?
                .query_row(params![row.id, super::integer(end)?], |r| {
                    super::unsigned_column(r, 0)
                })?;
        }
        plan.revision = format!("{:016x}", revision.finish());
        let Some(expected) = confirm else {
            return Ok(plan);
        };
        if expected != &plan {
            return Err(SqliteError::Invalid(
                "session changed. Preview deletion again".into(),
            ));
        }

        if let Some(last) = rows.last() {
            tx.execute(
                "UPDATE retired_ids SET highest = MAX(highest, ?1)",
                [last.id],
            )?;
        }
        // A removed writer's publication positions must never be reused.
        // Transfer its boundary only, not its head or local sequence.
        if let Some(root) = keep.keys().next() {
            let (last, cursor, at): (ThreadId, i64, Option<String>) = tx.query_row(
                "SELECT id, published, updated_at FROM threads WHERE session = ?1 ORDER BY published DESC LIMIT 1",
                [session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            )?;
            if !keep.contains_key(&last) {
                tx.execute(
                    "UPDATE threads SET published = ?2, updated_at = ?3 WHERE id = ?1",
                    params![root, cursor, at],
                )?;
            }
        }
        // Children first: never rely on a recursive cascade down an
        // arbitrarily deep fork tree. Cascades remove entries and inputs.
        for row in rows.iter().rev() {
            match keep.get(&row.id).copied() {
                None => {
                    tx.execute("DELETE FROM threads WHERE id = ?1", [row.id])?;
                }
                Some(ALL) if row.owner == AgentId::Main => continue,
                Some(ALL) => {
                    if row
                        .parent
                        .is_none_or(|(parent, _)| keep.get(&parent) == Some(&ALL))
                    {
                        continue;
                    }
                    tx.execute("UPDATE threads SET turn = 'idle' WHERE id = ?1", [row.id])?;
                }
                Some(end) => {
                    tx.execute(
                        "DELETE FROM entries WHERE thread = ?1 AND position > ?2
                                AND json_extract(entry, '$.thread') IS NOT 'meta'",
                        params![row.id, super::integer(end)?],
                    )?;
                    tx.execute(
                        "UPDATE threads SET history_only = 1, label = NULL, archived = 0,
                                last_seq = ?2, turn = 'idle' WHERE id = ?1",
                        params![row.id, super::integer(end)?],
                    )?;
                }
            }
            tx.execute("DELETE FROM pending WHERE thread = ?1", [row.id])?;
        }
        if plan.session_deleted {
            tx.execute(
                "UPDATE retired_ids SET session = MAX(session, ?1)",
                [session],
            )?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", [session])?;
        }
        tx.commit()?;
        Ok(plan)
    }
}
