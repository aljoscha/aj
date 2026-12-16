//! The entry: one committed item of a thread, as it is stored, exported
//! and sent.

use std::collections::BTreeMap;

use aj_agent::events::{AgentId, AgentSettings, CompactionReason};
use aj_agent::message::{AgentMessage, AgentMessageKind};
use aj_models::types::Message;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A unique identifier for a [LogEntry] within a single
/// `SessionLog`. Parent-child links between entries use this id.
///
/// Ids are only unique within one session and are not meaningful outside
/// of it. They are random 128-bit tokens (minted by
/// `SessionLog::mint_id`, or adopted from a message's own id), not a
/// counter. The store refuses an id the session already holds, and a
/// draft is checked for one before the entry joins it.
pub type EntryId = String;

/// Which thread within a session log an entry belongs to.
///
/// Entries name the first two `user` and `subagent`, the words the JSONL
/// format has always used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadKind {
    /// Part of the main thread (root + any branches).
    #[serde(rename = "user")]
    Main,
    /// Part of a sub-agent exchange. Disambiguated by `agent_id`.
    #[serde(rename = "subagent")]
    Sub,
    /// Log-level metadata that is not part of any agent's thread
    /// (e.g. the [LogEntryKind::SystemPrompt] root entry).
    /// A `Meta` entry is no agent's (see [`LogEntry::agent`]). A thread
    /// may start under one, and a branch is not followed through one that
    /// itself has a main or sub entry for a parent: no writer produces
    /// that.
    Meta,
}

/// An entry in a session log: one stored row, and one line of an
/// exported `.jsonl` file.
///
/// The framing fields (`id`, `parent_id`, `thread`, `agent_id`) live at the
/// top level of the serialized line alongside the payload, thanks to
/// `#[serde(flatten)]` on `entry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    /// Unique within the file. A random, collision-resistant token, not
    /// an ordered counter: append order is tracked separately (by
    /// `SessionLog`'s `order`), so ids need not sort.
    pub id: EntryId,

    /// The immediate predecessor in this entry's thread. `None` only for
    /// the very first entry of the file (the user root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<EntryId>,

    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,

    /// Which thread this entry belongs to.
    pub thread: ThreadKind,

    /// Present only when `thread == Sub`. Scopes the subagent
    /// subtree within the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<usize>,

    /// The payload. Continues to use `#[serde(tag = "type")]` so its
    /// `type` discriminator sits at the top level of the line.
    #[serde(flatten)]
    pub entry: LogEntryKind,
}

impl LogEntry {
    /// The agent whose entry this is: the main agent or a sub-agent.
    /// `None` for a meta entry, which is the session's. The stored
    /// `thread` and `agent_id` fields say it, and this is the one place
    /// that reads them as an agent.
    pub fn agent(&self) -> Option<AgentId> {
        match (self.thread, self.agent_id) {
            (ThreadKind::Main, _) => Some(AgentId::Main),
            (ThreadKind::Sub, Some(n)) => Some(AgentId::Sub(n)),
            (ThreadKind::Sub, None) | (ThreadKind::Meta, _) => None,
        }
    }

    /// The entry `text` holds: a stored row, or what a host sent a
    /// client.
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        let mut entry: Self = serde_json::from_str(text)?;
        // A message is stored without its id, which is its entry's.
        if let LogEntryKind::Message { message } = &mut entry.entry {
            message.set_id(entry.id.clone());
        }
        Ok(entry)
    }
}

/// The different types of log entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LogEntryKind {
    /// A wire-level message (user / assistant / tool_result), wrapped
    /// in [`AgentMessage`]. The message is nested under a `message`
    /// key (rather than flattened) so its own `timestamp` field
    /// doesn't collide with the framing `timestamp` on
    /// [`LogEntry`].
    Message { message: AgentMessage },
    /// The fully-assembled system prompt for this thread, frozen at
    /// thread creation time. Persisted as a [ThreadKind::Meta] root
    /// entry so resuming the thread later (potentially across UTC date
    /// rollovers, working-directory changes, or context-file edits)
    /// reuses the exact prompt the model already cached, instead of
    /// re-deriving a slightly different one and busting the prompt
    /// cache.
    SystemPrompt { text: String },
    /// The active model changed (or was first recorded). `provider`
    /// and `model_id` key into the model catalog.
    ModelChange {
        provider: String,
        model_id: String,
        /// Capacity of the resolved bundle at the change. Zero is unknown.
        #[serde(default)]
        context_window: u64,
    },
    /// Oracle model choice on the user branch, keyed into the model catalog.
    OracleModelChange { provider: String, model_id: String },
    /// Oracle thinking effort, with the same values as [`Self::ThinkingChange`].
    OracleThinkingChange { level: String },
    /// Oracle speed, with the same values as [`Self::SpeedChange`].
    OracleSpeedChange { speed: String },
    /// Oracle output verbosity, with the same values as [`Self::VerbosityChange`].
    OracleVerbosityChange { verbosity: String },
    /// A session-wide account choice on the user branch. `None` removes the
    /// provider's pin, `Some("")` pins its unnamed account, and any other label
    /// pins that exact account. Sub-agent snapshots do not store account choices.
    AccountChange {
        provider: String,
        account: Option<String>,
    },
    /// The active thinking effort changed (or was first recorded).
    /// `level` is one of "off", "minimal", "low", "medium", "high",
    /// "xhigh", "max". Stored as a string so the on-disk
    /// format stays stable if the effort enum evolves; unknown values
    /// are tolerated on restore.
    ThinkingChange { level: String },
    /// The active speed changed (or was first recorded). `speed` is
    /// "standard" or "fast". Stored as a string so the on-disk format
    /// stays stable; unknown values are tolerated on restore.
    SpeedChange { speed: String },
    /// The active output verbosity changed (or was first recorded).
    /// `verbosity` is "default" (server default), "low", "medium", or
    /// "high". Stored as a string so the on-disk format stays stable;
    /// unknown values are tolerated on restore. Verbosity changes the
    /// produced answer, so it's tracked here alongside model/thinking/
    /// speed. `thinking_display` also affects inference, but remains a
    /// live-only session setting and is deliberately not recorded.
    VerbosityChange { verbosity: String },
    /// A complete environment replacement on the user branch.
    ///
    /// An empty map is explicit, distinct from no entry. Legacy root-parented
    /// Meta entries provide a session baseline. Values remain on disk for
    /// restore but are never included in the notice a client shows.
    EnvChange { env: BTreeMap<String, String> },
    /// The goal of the user branch from here on. `None` explicitly clears it.
    GoalChange { goal: Option<crate::GoalRecord> },
    /// Committed code-mode writes on this agent's thread. Keys overwrite earlier
    /// values on the selected ancestry, independently of transcript compaction.
    CodeModeStore {
        writes: BTreeMap<String, serde_json::Value>,
    },
    /// The context the session was created with, as the user sees it: the base
    /// system prompt, the instruction files stitched into it, and the skills
    /// discovered for it. Written once as root-parented [`ThreadKind::Meta`]
    /// metadata beside the frozen [`Self::SystemPrompt`], so the listing and
    /// the prompt it describes stay in step for the session's life however the
    /// files on disk change. A client shows it as the session's opening notice.
    Context { context: SessionContext },
    /// The structural root of a sub-agent thread, written when the
    /// sub-agent is spawned and anchored at the parent thread's head
    /// (the assistant message carrying the spawning tool call). It
    /// carries the task, the child's run mode, and its settings snapshot,
    /// so the log is self-describing about what each sub-agent ran with and
    /// a client can open the run's box without look-ahead.
    SubAgentSpawn {
        /// Inherit model context through this thread's immutable parent anchor.
        /// Absent in older sessions, whose children start fresh.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inherit_context: bool,
        task: String,
        /// Originating tool name for display identity. Empty is unspecified.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tool_name: String,
        /// The id of the parent's tool call that spawned the sub-agent.
        /// An open finds the sub-agent an unanswered call waited for by
        /// it. `None` in an entry that predates the field, whose call is
        /// then tied to no sub-agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        /// Whether the sub was spawned to run in the background, concurrent
        /// with the parent's turn, rather than blocking it. `#[serde(default)]`
        /// so logs written before mode tracking still deserialize (missing ->
        /// `false`, i.e. foreground).
        #[serde(default)]
        background: bool,
        settings: AgentSettings,
    },
    /// How a sub-agent's run ended: the last entry the run itself writes
    /// on its thread. `report` is what the parent was handed, the run's
    /// final text or the failure. A later prompt to the same sub-agent
    /// continues the thread and writes no second one. A run that was cut
    /// short gets one saying it was interrupted: from its host, when the
    /// turn that ran it ended without ending it, or from the next process
    /// to open the session. Runs recorded before this existed, and runs
    /// an older host dropped with their parent's cancelled turn, have none.
    SubAgentEnd {
        conclusion: aj_agent::events::SubAgentConclusion,
        report: String,
    },
    /// A durable transcript error, not a checkpoint. It changes neither model
    /// context nor compaction accounting and does not describe a current hold.
    CompactionFailed {
        reason: CompactionReason,
        tokens_before: u64,
        error: String,
    },
    /// A compaction checkpoint: the thread's history before
    /// `first_kept_entry_id` was summarized into `summary`. Projection
    /// (`ThreadHistory::agent_messages` / `ThreadHistory::messages`)
    /// replaces that prefix with selected original user messages and a
    /// summary, and keeps everything from `first_kept_entry_id` onward
    /// verbatim. All original entries stay on disk. Compaction changes
    /// only the projection, never deletes lines.
    Compaction {
        /// LLM-generated structured summary that stands in for the
        /// summarized prefix.
        summary: String,
        /// First entry in the retained suffix. Earlier history is represented
        /// by `summary` and the selected original user messages.
        first_kept_entry_id: EntryId,
        /// Original user messages retained before the summary, in addition to
        /// the tail. IDs must identify distinct user messages on this ancestry
        /// strictly before `first_kept_entry_id`. An absent field retains none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        retained_user_entry_ids: Vec<EntryId>,
        /// Estimated context tokens before this compaction ran. Carried
        /// for the UI ("freed ~N tokens") and telemetry; not used by
        /// projection.
        tokens_before: u64,
        /// Estimated context tokens once this compaction is the branch's
        /// last: its summary, the user messages it retains and the suffix
        /// it keeps. The host estimates it when it compacts, where it has
        /// all of them. Absent on an entry written before it was stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
        /// Files read / modified in the summarized range, surfaced so
        /// the model knows what was touched without parsing the prose.
        /// `None` when extraction found nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<CompactionDetails>,
        /// What the summarizer itself cost, priced by the provider that
        /// produced it, summed over the one or two calls a compaction
        /// makes. This is out-of-band spend: the summarizer exchange is
        /// never a message entry, so the log has no other entry of it,
        /// and a session's totals would omit it entirely.
        #[serde(default)]
        usage: aj_models::types::Usage,
    },
}

impl LogEntryKind {
    /// What kind of message this is, as the store files it: `None` for a
    /// state entry.
    pub fn message_type(&self) -> Option<&'static str> {
        let Self::Message { message } = self else {
            return None;
        };
        Some(match &message.kind {
            AgentMessageKind::Wire(Message::User(_)) => "user",
            AgentMessageKind::Wire(Message::Assistant(_)) => "assistant",
            AgentMessageKind::Wire(Message::ToolResult(_)) => "tool_result",
            AgentMessageKind::ToolActivity(_) => "tool_activity",
            AgentMessageKind::TaskNotification(_) => "task_notification",
            AgentMessageKind::InternalContext(_) => "internal_context",
        })
    }

    /// The type the store files this entry under: what kind of message it
    /// is, or the entry's own type for a state entry.
    pub fn row_type(&self) -> &'static str {
        match self {
            Self::Message { .. } => self.message_type().expect("a message"),
            Self::SystemPrompt { .. } => "system_prompt",
            Self::ModelChange { .. } => "model_change",
            Self::OracleModelChange { .. } => "oracle_model_change",
            Self::OracleThinkingChange { .. } => "oracle_thinking_change",
            Self::OracleSpeedChange { .. } => "oracle_speed_change",
            Self::OracleVerbosityChange { .. } => "oracle_verbosity_change",
            Self::AccountChange { .. } => "account_change",
            Self::ThinkingChange { .. } => "thinking_change",
            Self::SpeedChange { .. } => "speed_change",
            Self::VerbosityChange { .. } => "verbosity_change",
            Self::EnvChange { .. } => "env_change",
            Self::GoalChange { .. } => "goal_change",
            Self::CodeModeStore { .. } => "code_mode_store",
            Self::Context { .. } => "context",
            Self::SubAgentSpawn { .. } => "sub_agent_spawn",
            Self::SubAgentEnd { .. } => "sub_agent_end",
            Self::CompactionFailed { .. } => "compaction_failed",
            Self::Compaction { .. } => "compaction",
        }
    }

    pub fn is_message(&self) -> bool {
        matches!(self, Self::Message { .. })
    }

    /// Whether this kind is work on a thread: a message, a goal, a
    /// compaction, a Code Mode write. Framing and settings (the system
    /// prompt, state entries) are not.
    ///
    /// Work appended at a draft creates the session or branch with it (see
    /// the module docs of `aj_session::log`). Framing and settings wait in the draft,
    /// so a session the user opens and abandons before submitting anything
    /// stores nothing.
    pub fn is_work(&self) -> bool {
        match self {
            Self::Message { .. }
            | Self::Compaction { .. }
            | Self::CompactionFailed { .. }
            | Self::CodeModeStore { .. }
            | Self::SubAgentEnd { .. }
            | Self::GoalChange { .. } => true,
            Self::SystemPrompt { .. }
            | Self::ModelChange { .. }
            | Self::OracleModelChange { .. }
            | Self::OracleThinkingChange { .. }
            | Self::OracleSpeedChange { .. }
            | Self::OracleVerbosityChange { .. }
            | Self::AccountChange { .. }
            | Self::ThinkingChange { .. }
            | Self::SpeedChange { .. }
            | Self::VerbosityChange { .. }
            | Self::EnvChange { .. }
            | Self::Context { .. }
            | Self::SubAgentSpawn { .. } => false,
        }
    }
}

/// Files touched in a summarized range, surfaced so the model knows
/// what was read or modified without parsing the summary prose. The
/// lists are carried forward across successive compactions.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CompactionDetails {
    #[serde(default)]
    pub read_files: Vec<String>,
    #[serde(default)]
    pub modified_files: Vec<String>,
}

/// What a session's system prompt was assembled from, recorded for the user
/// rather than the model: the model's copy is the frozen prompt text itself.
///
/// Paths are display strings as the host shows them (home abbreviated to `~`),
/// since they name files on the host that created the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContext {
    /// The override file the base prompt was read from, or `None` for the
    /// builtin prompt.
    pub system_prompt: Option<String>,
    /// Instruction files stitched into the prompt, in the order they were.
    pub files: Vec<ContextFileRecord>,
    /// Skills discovered for the session, listed or not.
    pub skills: Vec<ContextSkillRecord>,
}

/// One instruction file in a [`SessionContext`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextFileRecord {
    pub path: String,
    /// The file's kind as shown to the user (`project instructions`, ...).
    pub kind: String,
}

/// One discovered skill in a [`SessionContext`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSkillRecord {
    pub path: String,
    pub name: String,
    /// `false` when the user's `disabled_skills` config excluded it.
    pub enabled: bool,
    /// `false` when the skill's own frontmatter kept it out of the model's
    /// listing.
    pub model_invocation: bool,
}

impl SessionContext {
    /// The `Context:` notice: a header and one `  - <path> (<label>)` row per
    /// prompt source, file and skill. A skill excluded from the model's listing
    /// says why, and a skill the user disabled is struck (SGR 9), which the
    /// transcript renders as a struck span and a plain terminal shows as is.
    pub fn notice(&self) -> String {
        let mut lines = vec!["Context:".to_string()];
        lines.push(match &self.system_prompt {
            Some(path) => format!("  - {path} (system prompt)"),
            None => {
                "  - builtin (system prompt; override with ~/.agents/SYSTEM_PROMPT.md)".to_string()
            }
        });
        for file in &self.files {
            lines.push(format!("  - {} ({})", file.path, file.kind));
        }
        for skill in &self.skills {
            let marker = if !skill.enabled {
                ", disabled"
            } else if !skill.model_invocation {
                ", model-invocation disabled"
            } else {
                ""
            };
            let row = format!("{} (skill: {}{marker})", skill.path, skill.name);
            if skill.enabled {
                lines.push(format!("  - {row}"));
            } else {
                lines.push(format!("  - \x1b[9m{row}\x1b[29m"));
            }
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_settings() -> aj_agent::events::AgentSettings {
        aj_agent::events::AgentSettings {
            context_window: 0,
            provider: "anthropic".to_string(),
            model_id: "claude-x".to_string(),
            thinking: "high".to_string(),
            thinking_display: String::new(),
            speed: "fast".to_string(),
            verbosity: "high".to_string(),
        }
    }

    #[test]
    fn legacy_model_change_capacity_is_unknown() {
        let entry: LogEntryKind = serde_json::from_value(serde_json::json!({
            "type": "model_change", "provider": "anthropic", "model_id": "claude-x"
        }))
        .expect("legacy model change");
        assert!(matches!(
            entry,
            LogEntryKind::ModelChange {
                context_window: 0,
                ..
            }
        ));
    }

    #[test]
    fn subagent_spawn_without_metadata_defaults_to_ordinary_foreground() {
        // Resume deserializes whole `LogEntry` lines, and
        // the spawn kind is `#[serde(flatten)]`-ed into that wrapper over an
        // internally-tagged enum. That flatten + tag + `#[serde(default)]`
        // combination is the real read path (and a known serde trap), so we
        // exercise it through the wrapper rather than the kind in isolation.
        let record = LogEntry {
            id: "0000abcd".to_string(),
            parent_id: Some("00000001".to_string()),
            timestamp: None,
            thread: ThreadKind::Sub,
            agent_id: Some(1),
            entry: LogEntryKind::SubAgentSpawn {
                inherit_context: false,
                task: "t".to_string(),
                tool_name: "oracle".into(),
                call_id: Some("call-9".into()),
                background: true,
                settings: spawn_settings(),
            },
        };
        let mut json = serde_json::to_value(&record).expect("serialize entry");
        assert!(
            json.as_object_mut()
                .expect("entry is a JSON object")
                .remove("background")
                .is_some(),
            "background sits at the flattened top level before removal"
        );
        assert_eq!(
            json.as_object_mut().unwrap().remove("tool_name"),
            Some(serde_json::json!("oracle"))
        );
        assert_eq!(
            json.as_object_mut().unwrap().remove("call_id"),
            Some(serde_json::json!("call-9"))
        );
        let restored: LogEntry = serde_json::from_value(json).expect("legacy line deserializes");
        match restored.entry {
            LogEntryKind::SubAgentSpawn {
                background,
                inherit_context,
                tool_name,
                call_id,
                ..
            } => {
                assert!(
                    !inherit_context,
                    "old sessions must retain fresh-context behavior"
                );
                assert!(!background, "missing background must default to foreground");
                assert!(tool_name.is_empty(), "missing origin is unspecified");
                assert_eq!(call_id, None, "a missing call names no call");
            }
            other => panic!("expected SubAgentSpawn, got {other:?}"),
        }
    }

    #[test]
    fn a_compaction_line_carrying_usage_parses_the_recorded_spend() {
        // The positive half, and the only test that pins the on-disk KEY.
        // A round-trip cannot: serde renames serializing and deserializing
        // together, so a renamed field still round-trips in one binary
        // while orphaning the usage on every file already written. This
        // line is the writer's own output with the ids and timestamp
        // normalized, so the names below are the names on disk.
        let line = r#"{"id":"00000001","parent_id":"00000000","timestamp":"2026-07-01T00:00:00Z","thread":"user","type":"compaction","summary":"older summary","first_kept_entry_id":"00000000","tokens_before":4321,"usage":{"input":40000,"output":900,"cache_read":1200,"cache_write":300,"total_tokens":42400,"cost":{"input":0.12,"output":0.0135,"cache_read":0.0004,"cache_write":0.001,"total":0.1349}}}"#;

        let entry: LogEntry =
            serde_json::from_str(line).expect("a compaction line with usage parses");
        match entry.entry {
            LogEntryKind::Compaction { usage, .. } => {
                // Each count by name: a rename inside `Usage` orphans the
                // field it names just as silently as one on the outside.
                assert_eq!(usage.input, 40_000);
                assert_eq!(usage.output, 900);
                assert_eq!(usage.cache_read, 1_200);
                assert_eq!(usage.cache_write, 300);
                assert_eq!(usage.total_tokens, 42_400);
                assert!(
                    (usage.cost.total - 0.1349).abs() < 1e-9,
                    "the recorded dollars survive the read, got {}",
                    usage.cost.total
                );
            }
            other => panic!("expected a Compaction entry, got {other:?}"),
        }
    }
}
