use std::collections::BTreeMap;
use std::path::PathBuf;

use aj_models::types::Usage;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::RecordedSettings;

/// Raw session facts returned by `GET /v1/sessions/{id}/info`.
/// Counts and usage span all recorded threads and their ancestry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    /// Path of the database that stores the session, on the host.
    pub path: PathBuf,
    /// The project the session is stored under. Empty from a host that does
    /// not send it.
    #[serde(default)]
    pub project: String,
    /// Creation time parsed from the session id, if available.
    pub created_at: Option<DateTime<Utc>>,
    /// Most recent timestamped message, if any.
    pub last_activity: Option<DateTime<Utc>>,
    /// Summed size of the session's stored entries, absent when it is not
    /// stored.
    pub size_bytes: Option<u64>,
    pub total_entries: usize,
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_results: usize,
    pub tool_calls: usize,
    /// Tool name and count, ordered by count descending then name ascending.
    pub tool_call_counts: Vec<(String, usize)>,
    pub subagents: usize,
    pub compactions: usize,
    /// Total recorded usage, including compaction summaries.
    pub usage: Usage,
    /// Assistant usage grouped by provider, model, account, and served speed.
    /// Ordered by cost and tokens descending then the full key ascending.
    pub usage_breakdown: Vec<UsageBucket>,
    /// The compaction-summary share of total usage.
    pub compaction_usage: Usage,
    /// Recorded settings at the addressed user thread head, without runtime defaults.
    pub settings: RecordedSettings,
    /// Complete addressed-thread environment. None differs from a recorded empty map.
    pub thread_env: Option<BTreeMap<String, String>>,
}

/// Recorded assistant usage for one provider, model, account, and served speed key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UsageBucket {
    pub provider: String,
    pub model: String,
    /// None is unlabelled, while an empty string identifies the unnamed account.
    pub account: Option<String>,
    /// Homogeneous recorded usage, with the bucket's served speed in `served_speed`.
    /// An absent served speed means the server did not report it, not standard speed.
    pub usage: Usage,
    pub responses: usize,
    /// Responses with tokens but no recorded cost.
    pub unpriced_responses: usize,
}
