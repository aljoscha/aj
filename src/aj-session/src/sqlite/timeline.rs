//! Runtime cursors concatenate the immutable prefixes of a user thread's
//! ancestors, then its own sequence. A child shares its owner's positions.
//! Whole-session tools instead project every sequence in creation order.

use super::{Connection, SqliteError, ThreadId, unsigned_column};
use rusqlite::params;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};

#[derive(Clone, Default)]
pub(crate) struct Timeline(Arc<RwLock<Layout>>);

#[derive(Default)]
struct Layout {
    loaded: HashSet<uuid::Uuid>,
    selected: Option<(uuid::Uuid, ThreadId)>,
    owners: HashMap<ThreadId, ThreadId>,
    first: HashMap<ThreadId, u64>,
    streams: HashMap<ThreadId, Vec<Run>>,
    by_cursor: BTreeMap<(uuid::Uuid, u64), ThreadId>,
}

#[derive(Clone, Copy)]
struct Run {
    first: u64,
    last: u64,
    offset: u64,
}

impl Layout {
    fn append(&mut self, session: uuid::Uuid, owner: ThreadId, first: u64, last: u64, cursor: u64) {
        let runs = self.streams.entry(owner).or_default();
        let offset = cursor - first;
        if let Some(run) = runs.last_mut()
            && run.offset == offset
        {
            run.last = last;
        } else {
            runs.push(Run {
                first,
                last,
                offset,
            });
            self.by_cursor.insert((session, cursor), owner);
        }
    }

    fn local(&self, thread: ThreadId, cursor: u64) -> u64 {
        let owner = self.owners.get(&thread).unwrap_or(&thread);
        let Some(runs) = self.streams.get(owner) else {
            return 0;
        };
        let end = runs.partition_point(|r| r.first + r.offset <= cursor);
        runs[..end]
            .last()
            .map_or(0, |r| r.last.min(cursor - r.offset))
    }
}

#[derive(Default)]
pub(super) struct Changes {
    pub threads: Vec<(ThreadId, Option<ThreadId>)>,
    pub entries: Vec<(ThreadId, u64, u64)>,
}

/// Follow only parent links to find the frozen user prefixes. Descend
/// from each prefix only through sub-agent edges, never through forks.
/// A run can start later than its anchor, so use its first actual entry
/// to decide whether it was already present at the cut.
pub(super) const HISTORY: &str = "
    WITH RECURSIVE path(id,parent,forked_at,upto) AS (
        SELECT id,parent,forked_at,clock FROM threads
         WHERE id=?2 AND session=?1 AND kind='main' AND NOT history_only
        UNION
        SELECT t.id,t.parent,t.forked_at,p.forked_at
          FROM path p JOIN threads t ON t.id=p.parent
         WHERE t.session=?1 AND t.kind='main'
    ), history(id,upto) AS (
        SELECT id,upto FROM path
        UNION ALL
        SELECT t.id,h.upto FROM history h
          JOIN threads t INDEXED BY threads_runs ON t.parent=h.id
         WHERE t.kind='sub' AND t.session=?1 AND t.forked_at<=h.upto
           AND EXISTS(SELECT 1 FROM entries WHERE thread=t.id AND seq<=h.upto)
    )";

impl Timeline {
    pub(crate) fn selected(&self, session: uuid::Uuid) -> Option<ThreadId> {
        self.0
            .read()
            .unwrap()
            .selected
            .filter(|(s, _)| *s == session)
            .map(|(_, thread)| thread)
    }

    pub(super) fn select(
        &self,
        db: &Connection,
        session: uuid::Uuid,
        thread: ThreadId,
    ) -> Result<(), SqliteError> {
        let mut layout = Layout {
            selected: Some((session, thread)),
            ..Default::default()
        };
        let mut stmt = db.prepare_cached(&format!(
            "{HISTORY}
            SELECT t.id,t.kind,t.parent,CASE WHEN t.kind='main' THEN h.upto ELSE 0 END,
                   CASE WHEN t.kind='sub' THEN
                     (SELECT seq FROM entries WHERE thread=t.id ORDER BY seq LIMIT 1)
                   END
              FROM history h CROSS JOIN threads t ON t.id=h.id ORDER BY t.ordinal"
        ))?;
        Self::project(&mut layout, session, stmt.query(params![session, thread])?)?;
        *self.0.write().unwrap() = layout;
        Ok(())
    }

    pub(super) fn load(&self, db: &Connection, session: uuid::Uuid) -> Result<(), SqliteError> {
        if self.0.read().unwrap().loaded.contains(&session) {
            return Ok(());
        }
        let mut stmt = db.prepare_cached(
            "SELECT id,kind,parent,clock,
                    CASE WHEN kind='sub' THEN
                      (SELECT seq FROM entries WHERE thread=threads.id ORDER BY seq LIMIT 1)
                    END
             FROM threads WHERE session=?1 ORDER BY ordinal",
        )?;
        let mut layout = self.0.write().unwrap();
        if layout.loaded.contains(&session) {
            return Ok(());
        }
        Self::project(&mut layout, session, stmt.query([session])?)
    }

    fn project(
        layout: &mut Layout,
        session: uuid::Uuid,
        mut rows: rusqlite::Rows<'_>,
    ) -> Result<(), SqliteError> {
        let mut cursor = 0;
        while let Some(row) = rows.next()? {
            let id: ThreadId = row.get(0)?;
            let parent: Option<ThreadId> = row.get(2)?;
            let main = row.get_ref(1)?.as_str().ok() == Some("main") || parent.is_none();
            let owner = if main {
                id
            } else {
                *layout
                    .owners
                    .get(&parent.unwrap())
                    .ok_or_else(|| SqliteError::Invalid("missing spawning thread".into()))?
            };
            layout.owners.insert(id, owner);
            if row.get::<_, Option<i64>>(4)?.is_some() {
                let seq = unsigned_column(row, 4)?;
                layout.first.insert(id, seq);
            }
            let n = unsigned_column(row, 3)?;
            if n > 0 {
                layout.append(session, owner, 1, n, cursor + 1);
                cursor += n;
            }
        }
        layout.loaded.insert(session);
        Ok(())
    }

    pub(super) fn end(&self, session: uuid::Uuid) -> u64 {
        let layout = self.0.read().unwrap();
        layout
            .by_cursor
            .range((session, 0)..=(session, u64::MAX))
            .next_back()
            .and_then(|(_, owner)| layout.streams[owner].last())
            .map_or(0, |run| run.last + run.offset)
    }

    pub(super) fn reset(&self) {
        *self.0.write().unwrap() = Layout::default();
    }

    pub(super) fn commit(&self, session: uuid::Uuid, changes: Changes) {
        let mut layout = self.0.write().unwrap();
        layout.loaded.insert(session);
        for (id, parent) in changes.threads {
            let owner = parent.map_or(id, |p| layout.owners[&p]);
            layout.owners.insert(id, owner);
        }
        for (thread, local, cursor) in changes.entries {
            let owner = layout.owners[&thread];
            if owner != thread {
                layout.first.entry(thread).or_insert(local);
            }
            layout.append(session, owner, local, local, cursor);
        }
    }

    /// A run can be spawned well after the entry it continues from.
    pub(crate) fn first_run_entry(&self, thread: ThreadId) -> Option<u64> {
        let local = *self.0.read().unwrap().first.get(&thread)?;
        Some(self.cursor(thread, local))
    }

    pub(super) fn cursor(&self, thread: ThreadId, seq: u64) -> u64 {
        if seq == 0 {
            return 0;
        }
        let layout = self.0.read().unwrap();
        let owner = layout.owners.get(&thread).unwrap_or(&thread);
        let Some(runs) = layout.streams.get(owner) else {
            return u64::MAX;
        };
        let start = runs.partition_point(|r| r.last < seq);
        runs.get(start).map_or(u64::MAX, |r| r.offset + seq)
    }

    pub(crate) fn local(&self, thread: ThreadId, cursor: u64) -> u64 {
        self.0.read().unwrap().local(thread, cursor)
    }

    pub(super) fn address(&self, session: uuid::Uuid, cursor: u64) -> Option<(ThreadId, u64)> {
        let layout = self.0.read().unwrap();
        let (_, &owner) = layout
            .by_cursor
            .range((session, 0)..=(session, cursor))
            .next_back()?;
        let local = layout.local(owner, cursor);
        let run = layout.streams.get(&owner)?.last()?;
        (cursor <= run.last + run.offset).then_some((owner, local))
    }
}

impl Timeline {
    /// Legacy metadata can name a parent in a later stream. Merge only
    /// when necessary, taking each stream in order and never emitting
    /// an entry before its parent. Keep the original cursor on each row
    /// for the exporter to translate fork points to file offsets.
    pub(super) fn order_for_export(
        &self,
        rows: &mut [(u64, ThreadId, super::LogEntry)],
    ) -> Result<(), SqliteError> {
        use std::cmp::Reverse;
        use std::collections::{BinaryHeap, HashMap};
        let indices: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.2.id.as_str(), i))
            .collect();
        if !rows.iter().enumerate().any(|(i, row)| {
            row.2
                .parent_id
                .as_deref()
                .is_some_and(|id| indices.get(id).is_some_and(|p| *p > i))
        }) {
            return Ok(());
        }
        let layout = self.0.read().unwrap();
        let mut tips = HashMap::new();
        let mut dependencies = vec![0u8; rows.len()];
        let mut children = vec![Vec::new(); rows.len()];
        let mut ready = BinaryHeap::new();
        for (i, (_, thread, entry)) in rows.iter().enumerate() {
            let prev = tips.insert(layout.owners[thread], i);
            let parent = entry
                .parent_id
                .as_deref()
                .and_then(|id| indices.get(id))
                .copied();
            for before in [prev, parent].into_iter().flatten() {
                children[before].push(i);
                dependencies[i] += 1;
            }
            if dependencies[i] == 0 {
                ready.push(Reverse(i));
            }
        }
        drop(layout);
        let mut rank = HashMap::new();
        while let Some(Reverse(i)) = ready.pop() {
            rank.insert(rows[i].0, rank.len());
            for &child in &children[i] {
                dependencies[child] -= 1;
                if dependencies[child] == 0 {
                    ready.push(Reverse(child));
                }
            }
        }
        if rank.len() != rows.len() {
            return Err(SqliteError::Invalid("cyclic export ancestry".into()));
        }
        rows.sort_unstable_by_key(|r| rank[&r.0]);
        Ok(())
    }
}
