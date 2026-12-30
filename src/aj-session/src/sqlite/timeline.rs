//! Runtime cursors concatenate the immutable prefixes of a user thread's
//! ancestors, then its own sequence. A child shares its owner's positions.
//! Whole-session tools instead project every sequence in creation order.

use super::{Connection, SqliteError, ThreadId, unsigned_column};
use rusqlite::params;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

#[derive(Clone, Default)]
pub(crate) struct Timeline(Arc<RwLock<Layout>>);

/// Each user thread contributes exactly one segment. Sub-agents share
/// the segment of their owner. Only the last segment can grow.
#[derive(Default)]
struct Layout {
    session: Option<uuid::Uuid>,
    selected: Option<ThreadId>,
    segments: Vec<Segment>,
    index: HashMap<ThreadId, usize>,
    first: HashMap<ThreadId, u64>,
}

struct Segment {
    owner: ThreadId,
    offset: u64,
    len: u64,
}

impl Layout {
    fn end(&self) -> u64 {
        self.segments.last().map_or(0, |s| s.offset + s.len)
    }

    fn segment(&self, id: ThreadId) -> Option<&Segment> {
        self.index.get(&id).map(|i| &self.segments[*i])
    }

    fn push(&mut self, owner: ThreadId, len: u64) {
        self.index.insert(owner, self.segments.len());
        self.segments.push(Segment {
            owner,
            offset: self.end(),
            len,
        });
    }
}

#[derive(Default)]
pub(super) struct Changes {
    pub root: Option<ThreadId>,
    pub children: Vec<ThreadId>,
    pub entries: Vec<(ThreadId, u64, u64)>,
}

/// Follow only parent links to find the frozen user prefixes. Descend
/// from each prefix only through sub-agent edges, never through forks.
/// A run can start later than its anchor, so use its first actual entry
/// to decide whether it was already present at the cut. At the system
/// prompt, retain the shared context and legacy environment prologue.
pub(super) const HISTORY: &str = "
    WITH RECURSIVE path(id,parent,forked_at,upto) AS (
        SELECT id,parent,forked_at,clock FROM threads
         WHERE id=?2 AND session=?1 AND kind='main' AND NOT history_only
        UNION
        SELECT t.id,t.parent,t.forked_at,
               CASE WHEN t.parent IS NULL AND p.forked_at=1 THEN
                 COALESCE((SELECT MIN(e.seq)-1 FROM entries e WHERE e.thread=t.id
                           AND e.seq>1 AND e.type NOT IN ('context','env_change')),t.clock)
               ELSE p.forked_at END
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
        let layout = self.0.read().unwrap();
        layout.selected.filter(|_| layout.session == Some(session))
    }

    pub(super) fn select(
        &self,
        db: &Connection,
        session: uuid::Uuid,
        thread: ThreadId,
    ) -> Result<(), SqliteError> {
        let mut layout = Layout {
            selected: Some(thread),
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
        if self.0.read().unwrap().session == Some(session) {
            return Ok(());
        }
        let mut stmt = db.prepare_cached(
            "SELECT id,kind,parent,clock,
                    CASE WHEN kind='sub' THEN
                      (SELECT seq FROM entries WHERE thread=threads.id ORDER BY seq LIMIT 1)
                    END
             FROM threads WHERE session=?1 ORDER BY ordinal",
        )?;
        let mut layout = Layout::default();
        Self::project(&mut layout, session, stmt.query([session])?)?;
        *self.0.write().unwrap() = layout;
        Ok(())
    }

    fn project(
        layout: &mut Layout,
        session: uuid::Uuid,
        mut rows: rusqlite::Rows<'_>,
    ) -> Result<(), SqliteError> {
        layout.session = Some(session);
        while let Some(row) = rows.next()? {
            let id: ThreadId = row.get(0)?;
            match row.get::<_, Option<ThreadId>>(2)? {
                Some(parent) if row.get_ref(1)?.as_str().ok() == Some("sub") => {
                    let index = *layout
                        .index
                        .get(&parent)
                        .ok_or_else(|| SqliteError::Invalid("missing spawning thread".into()))?;
                    layout.index.insert(id, index);
                    if row.get::<_, Option<i64>>(4)?.is_some() {
                        layout
                            .first
                            .insert(id, layout.segments[index].offset + unsigned_column(row, 4)?);
                    }
                }
                _ => layout.push(id, unsigned_column(row, 3)?),
            }
        }
        Ok(())
    }

    pub(super) fn end(&self) -> u64 {
        self.0.read().unwrap().end()
    }

    pub(super) fn reset(&self) {
        *self.0.write().unwrap() = Layout::default();
    }

    pub(super) fn commit(&self, changes: Changes) {
        let mut layout = self.0.write().unwrap();
        if let Some(root) = changes.root {
            layout.push(root, 0);
            layout.selected = Some(root);
        }
        // Unscoped tools take a fresh snapshot after a write. Creating
        // a fork never advances the source writer's projection.
        let Some(owner) = layout.selected else {
            *layout = Layout::default();
            return;
        };
        let Some(&tail) = layout.index.get(&owner) else {
            return;
        };
        for id in changes.children {
            layout.index.insert(id, tail);
        }
        for (thread, local, cursor) in changes.entries {
            if layout.index.get(&thread) != Some(&tail) {
                continue;
            }
            if thread != owner {
                layout.first.entry(thread).or_insert(cursor);
            }
            layout.segments[tail].len = local;
        }
    }

    /// Frozen local clocks in inheritance order, excluding the growing owner.
    pub(crate) fn predecessors(&self) -> Vec<(ThreadId, u64)> {
        let layout = self.0.read().unwrap();
        layout
            .segments
            .iter()
            .take_while(|s| Some(s.owner) != layout.selected)
            .map(|s| (s.owner, s.len))
            .collect()
    }

    pub(crate) fn first_run_entry(&self, thread: ThreadId) -> Option<u64> {
        self.0.read().unwrap().first.get(&thread).copied()
    }

    pub(super) fn cursor(&self, thread: ThreadId, seq: u64) -> u64 {
        if seq == 0 {
            return 0;
        }
        self.0
            .read()
            .unwrap()
            .segment(thread)
            .filter(|s| seq <= s.len)
            .map_or(u64::MAX, |s| s.offset + seq)
    }

    pub(crate) fn local(&self, thread: ThreadId, cursor: u64) -> u64 {
        self.0
            .read()
            .unwrap()
            .segment(thread)
            .map_or(0, |s| cursor.saturating_sub(s.offset).min(s.len))
    }

    pub(super) fn address(&self, cursor: u64) -> Option<(ThreadId, u64)> {
        let layout = self.0.read().unwrap();
        let index = layout
            .segments
            .partition_point(|s| s.offset + s.len < cursor);
        let s = layout.segments.get(index)?;
        (cursor > s.offset).then(|| (s.owner, cursor - s.offset))
    }
}
