//! Reclaim a user thread without changing any surviving history.
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use aj_agent::events::AgentId;
use rusqlite::params;

use super::{SqliteError, ThreadId, ThreadRow};
use crate::{ProjectSessions, SessionError};

/// What committing a preview will remove. Threads count selectable user
/// threads, including archived ones. Agents count lost transcripts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deletion {
    pub session_deleted: bool,
    pub threads: u64,
    pub entries: u64,
    pub agents: u64,
    pub revision: String,
}

impl ProjectSessions {
    /// Preview with None, then pass that same preview to commit. The caller
    /// must exclude writers of the thread being deleted, or of every user
    /// thread for session deletion. A new fork invalidates a whole-session
    /// preview even if it was created after the caller took those locks.
    /// No legacy files are read, imported or removed.
    pub fn delete(
        &self,
        session: &str,
        thread: Option<ThreadId>,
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

fn retained(
    store: &super::SqliteStore,
    rows: &[ThreadRow],
    target: Option<ThreadId>,
) -> Result<BTreeMap<ThreadId, u64>, SqliteError> {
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
                *end = (*end).max(store.timeline.local(parent, at));
            }
        }
        // A sub-agent shares its owner's sequence. Its spawn anchor can
        // precede the actual spawn, and its own last entry at the cutoff
        // can precede the fork point. Keep exactly its visible prefix.
        let mut tip = store.connection.prepare_cached(
            "SELECT COALESCE(MAX(seq),0) FROM entries WHERE thread=?1 AND seq<=?2",
        )?;
        for row in rows {
            if row.owner == AgentId::Main {
                continue;
            }
            if let Some((parent, _)) = row.parent
                && let Some(&cutoff) = keep.get(&parent)
            {
                if cutoff == ALL {
                    keep.insert(row.id, ALL);
                } else {
                    let seq = tip.query_row(params![row.id, super::integer(cutoff)?], |r| {
                        super::unsigned_column(r, 0)
                    })?;
                    if seq > 0 {
                        let end = keep.entry(row.id).or_default();
                        *end = (*end).max(seq);
                    }
                }
            }
        }
    }
    Ok(keep)
}

impl super::SqliteStore {
    /// The draft's session ID is the original writer's permanent lock
    /// key. Only ordinal 1 uses it, never a later surviving default.
    pub(crate) fn writer_lock_ids(&self, id: uuid::Uuid) -> Result<Vec<String>, SqliteError> {
        let mut query = self.connection.prepare_cached(
            "SELECT CASE WHEN t.ordinal = 1 THEN t.session ELSE t.id END
             FROM threads t JOIN sessions s ON s.id=t.session
             WHERE (t.id=?1 OR t.session=?1) AND s.project=?2
               AND t.kind='main' AND NOT t.history_only
             ORDER BY t.ordinal",
        )?;
        let ids = query.query_map(params![id, self.project_id], |r| {
            Ok(r.get::<_, uuid::Uuid>(0)?.to_string())
        })?;
        Ok(ids.collect::<Result<_, _>>()?)
    }

    pub(super) fn delete(
        &self,
        name: &str,
        target: Option<ThreadId>,
        confirm: Option<&Deletion>,
    ) -> Result<Deletion, SqliteError> {
        let (tx, session) = self.write(name)?;
        let rows = self.threads(name)?;
        let visible = |r: &&ThreadRow| r.owner == AgentId::Main && !r.history_only;
        if let Some(id) = target
            && !rows.iter().filter(visible).any(|row| row.id == id)
        {
            return Err(SqliteError::NoThread(format!("thread {id} in {name}")));
        }
        let keep = retained(self, &rows, target)?;
        let mut revision = DefaultHasher::new();
        (&self.project_id, name, session, target).hash(&mut revision);
        if keep.is_empty() {
            tx.query_row(
                "SELECT archived FROM sessions WHERE id = ?1",
                [session],
                |r| r.get::<_, bool>(0),
            )?
            .hash(&mut revision);
        }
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
        // Only work the operation would remove can block or invalidate
        // it. An unrelated sibling may keep running throughout confirmation.
        for row in &rows {
            let end = keep.get(&row.id).copied().unwrap_or(0);
            if end == ALL {
                continue;
            }
            if tx
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM tasks WHERE thread=?1)")?
                .query_row([row.id], |r| r.get::<_, bool>(0))?
            {
                return Err(SqliteError::Invalid(
                    "thread has recorded background tasks. Open it and settle them before deleting"
                        .into(),
                ));
            }
            (
                row.id,
                end,
                &row.last_entry_id,
                row.history_only,
                &row.tag,
                row.archived,
            )
                .hash(&mut revision);
            // Accepting a prompt need not advance the thread's tip.
            let mut pending =
                tx.prepare_cached("SELECT id FROM pending WHERE thread=?1 ORDER BY id")?;
            for id in pending.query_map([row.id], |r| r.get::<_, uuid::Uuid>(0))? {
                id?.hash(&mut revision);
            }
            if row.owner != AgentId::Main && end == 0 {
                plan.agents += 1;
            }
            // Creation metadata belongs to the session, not the root's
            // continuation. Keep it even for a fork at the system prompt.
            plan.entries += tx
                .prepare_cached(
                    "SELECT COUNT(*) FROM entries WHERE thread = ?1 AND seq > ?2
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

        // Children first: never rely on a recursive cascade down an
        // arbitrarily deep fork tree. Cascades remove entries and inputs.
        for row in rows.iter().rev() {
            match keep.get(&row.id).copied() {
                None => {
                    tx.execute("DELETE FROM threads WHERE id = ?1", [row.id])?;
                }
                Some(ALL) => continue,
                Some(end) => {
                    tx.execute(
                        "DELETE FROM entries WHERE thread = ?1 AND seq > ?2
                                AND json_extract(entry, '$.thread') IS NOT 'meta'",
                        params![row.id, super::integer(end)?],
                    )?;
                    tx.execute(
                        "UPDATE threads SET history_only = (kind = 'main'), label = NULL, archived = 0,
                                last_seq = ?2, turn = 'idle' WHERE id = ?1",
                        params![row.id, super::integer(end)?],
                    )?;
                }
            }
            tx.execute("DELETE FROM pending WHERE thread = ?1", [row.id])?;
        }
        if plan.session_deleted {
            tx.execute("DELETE FROM sessions WHERE id = ?1", [session])?;
        }
        tx.commit()?;
        self.timeline.reset();
        Ok(plan)
    }
}
