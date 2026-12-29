//! File order is independent of every running thread's cursors.
use super::{SqliteError, ThreadId};
/// Legacy metadata can name a parent in a later stream. Merge only
/// when necessary, taking each stream in order and never emitting
/// an entry before its parent. Keep the original cursor on each row
/// for the exporter to translate fork points to file offsets.
pub(super) fn order_for_export(
    threads: &[super::ThreadRow],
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
    let mut owners = HashMap::new();
    for thread in threads {
        let owner = match (thread.owner, thread.parent) {
            (aj_agent::events::AgentId::Sub(_), Some((parent, _))) => *owners
                .get(&parent)
                .ok_or_else(|| SqliteError::Invalid("missing spawning thread".into()))?,
            _ => thread.id,
        };
        owners.insert(thread.id, owner);
    }
    let mut tips = HashMap::new();
    let mut dependencies = vec![0u8; rows.len()];
    let mut children = vec![Vec::new(); rows.len()];
    let mut ready = BinaryHeap::new();
    for (i, (_, thread, entry)) in rows.iter().enumerate() {
        let prev = tips.insert(owners[thread], i);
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
