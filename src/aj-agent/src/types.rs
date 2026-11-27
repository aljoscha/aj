//! Display-oriented data types carried on events.
//!
//! [`TokenUsage`] is a structured token-count snapshot the renderer formats.
//! A reader of a session's entries builds one for each accounted response
//! and each committed compaction.

use serde::{Deserialize, Serialize};

/// Per-operation token-usage snapshot suitable for an at-a-glance
/// renderer. Carries both operation-local and accumulated counts so the
/// caller doesn't need to subtract.
///
/// Every accounted operation adds its [`aj_models::types::Usage`] into
/// a running total. The snapshot here is taken *before* that add, so
/// `accumulated_*` reflects the running total **observed before this
/// operation was folded in**. Together with `turn_*`, a single event
/// answers the question "what was there before, and what is this
/// operation adding" — the running total afterwards is exactly
/// `accumulated_* + turn_*`. Field names mirror the unified usage
/// shape (`input`, `output`, `cache_read`, `cache_write`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenUsage {
    pub accumulated_input: u64,
    pub turn_input: u64,
    pub accumulated_output: u64,
    pub turn_output: u64,
    pub accumulated_cache_write: u64,
    pub turn_cache_write: u64,
    pub accumulated_cache_read: u64,
    pub turn_cache_read: u64,
}
