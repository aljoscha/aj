//! Agent event protocol.
//!
//! The agent announces what is in flight as typed events: lifecycle
//! markers (agent start/end, round start), a response's stream (start,
//! update), tool execution (start, update, end), background tasks, queue
//! snapshots, and transient notices. Listeners subscribed via the agent's
//! bus see every event in registration order. What the agent stores is not
//! announced: it reaches a reader as the entry.
//!
//! Every variant carries an [`AgentId`] so listeners can route
//! sub-agent activity into nested transcripts.

use std::sync::Arc;
use std::time::Duration;

use aj_models::streaming::AssistantMessageEvent;
use aj_models::types::UserContent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::message::AgentMessage;
use crate::tool::{TaskId, TaskKind, TaskStatus, ToolDetails};

/// Serialize an `Arc<[UserContent]>` as a JSON sequence so the
/// event's wire shape matches a plain `Vec<UserContent>` for
/// listeners that ship events out-of-process (the remote-control wire).
fn serialize_content_arc<S>(content: &Arc<[UserContent]>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(content.len()))?;
    for block in content.iter() {
        seq.serialize_element(block)?;
    }
    seq.end()
}

fn deserialize_content_arc<'de, D>(deserializer: D) -> Result<Arc<[UserContent]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<UserContent>::deserialize(deserializer).map(Arc::from)
}

/// Snapshot of an agent's bundle identity and inference settings.
///
/// `thinking` uses the "off" / "minimal" / "low" / "medium" / "high"
/// / "xhigh" / "max" vocabulary. `speed` is the requested catalog mode, or "default" when unset.
/// Sub-agent spawn entries persist the inference identity except for
/// `thinking_display`, which is live-only session state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSettings {
    /// Context capacity from the owning host's resolved model bundle.
    /// Zero means unavailable. Consumers must not substitute their own catalog.
    #[serde(default)]
    pub context_window: u64,
    /// Provider of the model bundle (e.g. "anthropic").
    pub provider: String,
    /// Catalog id of the model.
    pub model_id: String,
    /// Thinking effort: one of "off", "minimal", "low", "medium",
    /// "high", "xhigh", "max".
    pub thinking: String,
    /// Reasoning display mode: "default", "summarized", "detailed", or
    /// "omitted". Empty is the backward-compatible value for snapshots
    /// written before this field existed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thinking_display: String,
    /// Requested speed preference. Providers resolve model-specific fallbacks.
    pub speed: String,
    /// Output verbosity: "default", "low", "medium", or "high". Default
    /// stays unresolved and uses the model catalog default, then server default.
    /// `#[serde(default)]` so logs and events written before
    /// verbosity tracking still deserialize (missing -> empty string,
    /// treated as the default on restore).
    #[serde(default)]
    pub verbosity: String,
}

/// How a sub-agent run concluded, delivered to the parent alongside its
/// report and used to set the parent box's status. The session records
/// it with the run's end. For a run without that record, a reader of the
/// entries reconstructs it from the sub's final message stop reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentConclusion {
    /// Normal stop. The report is the sub-agent's complete final answer.
    #[default]
    Completed,
    /// The final message hit the model's token cap, so the report is the
    /// partial answer. The parent still delivers it but flags the tool
    /// result as incomplete.
    Truncated,
    /// The run failed (error or abort). On the live path the report holds
    /// the failure text. On resume it holds the failing turn's terminal
    /// message text, which is usually empty for a pre-stream error.
    Failed,
}

/// Identifier for the agent emitting an event.
///
/// `Main` is the top-level agent in a session; `Sub(n)` is the n-th
/// sub-agent spawned through the `agent` tool. Sub-agent indices are
/// assigned by the parent's session state and are stable for the
/// lifetime of the parent.
///
/// JSON shape (used by the remote-control wire and any other listener
/// that serializes events): `"main"` for [`AgentId::Main`] and
/// `{"sub": N}` for [`AgentId::Sub`]. Variant names are lowercased to
/// match the rest of the event protocol's serde convention.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentId {
    /// The top-level agent.
    Main,
    /// A sub-agent identified by its assignment index.
    ///
    /// This index is the authoritative sub-agent id. The raw `usize`
    /// agent ids carried on [`crate::tool::SpawnedAgent`],
    /// [`crate::tool::SpawnResult::Started`],
    /// [`crate::tool::ToolDetails::SubAgentReport`], and
    /// [`crate::tool::TaskKind::Agent`] are all "the `n` from a
    /// `Sub(n)`". They carry the same value, kept as a bare `usize` on
    /// those types so the persisted shapes stay plain integers. The
    /// relationship is by convention, not a shared newtype.
    Sub(usize),
}

/// Why a compaction ran: asked for, at the occupancy threshold, or to
/// recover from a context overflow. Stored with a compaction that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
}

/// Stage of an in-flight compaction, carried on
/// [`AgentEvent::CompactionProgress`] so a renderer can label the
/// in-progress indicator with the step currently running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    /// Summarizing the history before the cut point — the main
    /// summarizer inference and the longest part of a compaction.
    Summarizing,
    /// Summarizing the prefix of a turn the cut split, so the retained
    /// suffix keeps its setup. Only emitted for a split-turn cut.
    SummarizingTurnPrefix,
    /// Persisting the compaction entry and reseeding the transcript.
    Saving,
}

/// What an agent announces of work in flight: lifecycle, stream deltas,
/// tool progress, tasks, notices. A renderer folds it on top of the
/// committed entries it is given.
///
/// What is stored is never announced. A message, the start and the end
/// of a sub-agent's run, what a response reported as usage and a
/// compaction's checkpoint or failure are entries, and a reader is given
/// the entry.
///
/// Every variant carries an `agent_id` so a single listener can serve
/// both the main agent and any nested sub-agents.
///
/// Serialization shape (used by any listener that ships events
/// out-of-process): an internally tagged
/// JSON object with the variant discriminator under `"type"` and the
/// payload fields lifted to the top level. Round-tripping through JSON is
/// part of the contract.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    // --- Lifecycle ---------------------------------------------------------
    /// Emitted once when [`Agent::prompt`](crate::Agent) starts a turn.
    AgentStart {
        agent_id: AgentId,
        /// Whether a foreground caller owns this agent's assignment.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        assignment_pending: bool,
    },
    /// Emitted once when a turn completes.
    AgentEnd {
        agent_id: AgentId,
        /// A successful explicit yield. Resume on real input rather than
        /// manufacturing another turn. This is transient, not a goal status.
        #[serde(default)]
        waiting: bool,
        /// Whether a foreground caller still owns this agent's assignment.
        /// Ending a turn does not necessarily deliver that caller's report.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        assignment_pending: bool,
    },
    /// Beginning of a round (one inference + any tool calls it
    /// triggers). A retry of the round's inference announces no second
    /// one. Nothing announces a round's end: its response and tool
    /// results are entries, and the next round or the turn's end follows.
    RoundStart { agent_id: AgentId },

    // --- Message lifecycle -------------------------------------------------
    /// A response begins. The agent announces it once at the top of a
    /// streaming inference, before any content. The response's entry
    /// finalizes its row.
    MessageStart { agent_id: AgentId },
    /// Streaming update for an assistant message in flight. Carries
    /// the underlying provider [`AssistantMessageEvent`] (with its
    /// own `partial: AssistantMessage` snapshot) so listeners can
    /// drive incremental rendering. Only fires after the response's
    /// [`MessageStart`] and before its entry is committed.
    MessageUpdate {
        agent_id: AgentId,
        message: AgentMessage,
        event: AssistantMessageEvent,
    },

    // --- Tool execution lifecycle -----------------------------------------
    /// A tool call is about to execute. `args` is the input the model
    /// gave, before a hook can rewrite it. A reader that holds the entry
    /// of the response that makes the call has both already. One that
    /// does not opens the call's cell from these.
    ToolExecutionStart {
        agent_id: AgentId,
        call_id: String,
        tool: String,
        args: Value,
    },
    /// Optional progress update from a long-running tool. `partial`
    /// is a cumulative snapshot, not a delta, so renderers can drop
    /// stale frames without losing state.
    ToolExecutionUpdate {
        agent_id: AgentId,
        call_id: String,
        tool: String,
        args: Value,
        partial: ToolDetails,
        /// Cumulative partial wire content blocks. Empty for tools
        /// that only stream [`ToolDetails`] snapshots without
        /// surfacing partial wire content. `Arc<[…]>` keeps the
        /// event cheap to clone across the bus when an image block
        /// (which can be multiple megabytes of base64) is attached.
        #[serde(
            serialize_with = "serialize_content_arc",
            deserialize_with = "deserialize_content_arc"
        )]
        content: Arc<[UserContent]>,
    },
    /// A tool call has ended, announced after its result was stored. It
    /// carries no result: the result is the stored tool-result message,
    /// and a reader is given that entry, which finishes the call's cell.
    /// `is_error` is that message's flag. A host counts tool activity by
    /// this.
    ToolExecutionEnd {
        agent_id: AgentId,
        call_id: String,
        tool: String,
        is_error: bool,
    },

    // --- Background tasks ----------------------------------------------------
    /// A background task has been registered and its detached driver
    /// started. Transient — not persisted. `call_id` correlates the
    /// task with the originating tool call's transcript cell.
    ///
    /// Ordering: the driver emits this as its first act, so it always
    /// precedes the same task's `TaskEnd`. It is
    /// unordered relative to the originating `ToolExecutionEnd` (the
    /// driver races the tool future's return) and may even trail the
    /// owner's `AgentEnd`.
    TaskStart {
        agent_id: AgentId,
        task_id: TaskId,
        call_id: String,
        kind: TaskKind,
        label: String,
    },
    /// A background task reached a terminal status. Transient — not
    /// persisted; the task notification drained into the owner's
    /// transcript is the persisted record.
    TaskEnd {
        agent_id: AgentId,
        task_id: TaskId,
        call_id: String,
        status: TaskStatus,
        label: String,
    },

    // --- Notices -----------------------------------------------------------
    /// Informational notice. Transient — not persisted.
    Notice { agent_id: AgentId, text: String },
    /// Warning notice. Transient — not persisted.
    Warning { agent_id: AgentId, text: String },
    /// Error notice. Transient — not persisted; the persisted error
    /// state lives on the relevant `AssistantMessage.error`.
    Error { agent_id: AgentId, text: String },
    /// A transient retry of a streaming inference. Surfaces backoff
    /// state so the UI can render a "retrying…" indicator.
    StreamRetry {
        agent_id: AgentId,
        attempt: u32,
        delay: Duration,
        error: String,
    },

    // --- Compaction --------------------------------------------------------
    /// Compaction has started for this agent. Renderers show a
    /// "compacting…" indicator. Transient — not persisted.
    CompactionStart { agent_id: AgentId },
    /// Compaction advanced to a new [`CompactionPhase`]. Renderers
    /// update the in-progress indicator's label; carries no occupancy
    /// figures. Transient — not persisted.
    CompactionProgress {
        agent_id: AgentId,
        phase: CompactionPhase,
    },
    /// A compaction ended without writing: it was cancelled before the
    /// persist step. A renderer stops the in-progress indicator. A
    /// compaction that wrote a checkpoint or recorded a failure announces
    /// no end: its entry is the end.
    CompactionEnd { agent_id: AgentId },

    // --- Queue snapshots ---------------------------------------------------
    /// Full snapshot of both pending-message queues. Fired whenever
    /// either queue changes so listeners can render a single state
    /// from a single event.
    QueueUpdate {
        agent_id: AgentId,
        steering: Vec<AgentMessage>,
        follow_up: Vec<AgentMessage>,
    },
}

impl AgentEvent {
    /// Borrow the [`AgentId`] this event was emitted from.
    pub fn agent_id(&self) -> AgentId {
        match self {
            Self::AgentStart { agent_id, .. }
            | Self::AgentEnd { agent_id, .. }
            | Self::RoundStart { agent_id }
            | Self::MessageStart { agent_id }
            | Self::MessageUpdate { agent_id, .. }
            | Self::ToolExecutionStart { agent_id, .. }
            | Self::ToolExecutionUpdate { agent_id, .. }
            | Self::ToolExecutionEnd { agent_id, .. }
            | Self::Notice { agent_id, .. }
            | Self::Warning { agent_id, .. }
            | Self::Error { agent_id, .. }
            | Self::StreamRetry { agent_id, .. }
            | Self::CompactionStart { agent_id }
            | Self::CompactionProgress { agent_id, .. }
            | Self::CompactionEnd { agent_id }
            | Self::TaskStart { agent_id, .. }
            | Self::TaskEnd { agent_id, .. }
            | Self::QueueUpdate { agent_id, .. } => *agent_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_id_names_the_agent_an_event_is_about() {
        let main_evt = AgentEvent::RoundStart {
            agent_id: AgentId::Main,
        };
        assert_eq!(main_evt.agent_id(), AgentId::Main);

        let sub_evt = AgentEvent::Notice {
            agent_id: AgentId::Sub(3),
            text: "hello".into(),
        };
        assert_eq!(sub_evt.agent_id(), AgentId::Sub(3));
    }

    /// Pin the JSON shape of an event.
    ///
    /// Listeners that ship events out-of-process rely on this contract,
    /// so we lock the discriminator key (`"type"`), the `snake_case`
    /// renaming of variant names, and the in-tagged shape of nested
    /// enums (`AgentId`, `AssistantMessageEvent`). Adding a new event
    /// or renaming a field shows up here as a test breakage instead
    /// of silently changing the consumer-facing shape.
    #[test]
    fn agent_event_serializes_with_internally_tagged_snake_case_shape() {
        let evt = AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: "hi".into(),
        };
        let json = serde_json::to_value(&evt).expect("notice serializes");
        assert_eq!(json["type"], "notice");
        assert_eq!(json["agent_id"], "main");
        assert_eq!(json["text"], "hi");

        let sub = AgentEvent::Notice {
            agent_id: AgentId::Sub(7),
            text: "from child".into(),
        };
        let json = serde_json::to_value(&sub).expect("sub-tagged notice serializes");
        // Tuple variants of `AgentId` serialize as `{"sub": N}` so a
        // listener can pattern-match on the discriminator key cheaply.
        assert_eq!(json["agent_id"]["sub"], 7);

        // Round-trip an assistant MessageUpdate carrying a TextDelta
        // event so the in-tagged AssistantMessageEvent shape lands
        // verbatim on the wire — the streaming protocol's discriminator
        // ("type": "text_delta") and the per-block index both reach
        // out-of-process consumers without any custom serializer.
        use aj_models::streaming::AssistantMessageEvent;
        use aj_models::types::AssistantMessage;
        let partial = AssistantMessage {
            content: vec![],
            api: "scripted".into(),
            provider: "scripted".into(),
            model: "scripted".into(),
            account: None,
            response_id: None,
            usage: Default::default(),
            stop_reason: aj_models::types::StopReason::Stop,
            error: None,
            timestamp: 0,
        };
        let update = AgentEvent::MessageUpdate {
            agent_id: AgentId::Main,
            message: AgentMessage::wire(aj_models::types::Message::Assistant(partial.clone())),
            event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "abc".into(),
                partial,
            },
        };
        let json = serde_json::to_value(&update).expect("MessageUpdate serializes");
        assert_eq!(json["type"], "message_update");
        assert_eq!(json["event"]["type"], "text_delta");
        assert_eq!(json["event"]["delta"], "abc");
        assert_eq!(json["event"]["content_index"], 0);
        // The cumulative message rides alongside the provider event here.
        // Only the remote-control wire omits it as a duplicate.
        assert_eq!(json["message"]["role"], "assistant");
        assert_eq!(json["message"]["model"], json["event"]["partial"]["model"]);
    }

    /// Lock the JSON shape of the compaction lifecycle events: a stable
    /// discriminator and the `snake_case` phase.
    #[test]
    fn compaction_events_serialize_with_snake_case_phase() {
        let start = AgentEvent::CompactionStart {
            agent_id: AgentId::Main,
        };
        let json = serde_json::to_value(&start).expect("CompactionStart serializes");
        assert_eq!(json["type"], "compaction_start");
        assert_eq!(json["agent_id"], "main");

        let progress = AgentEvent::CompactionProgress {
            agent_id: AgentId::Main,
            phase: CompactionPhase::SummarizingTurnPrefix,
        };
        let json = serde_json::to_value(&progress).expect("CompactionProgress serializes");
        assert_eq!(json["type"], "compaction_progress");
        assert_eq!(json["phase"], "summarizing_turn_prefix");

        let end = AgentEvent::CompactionEnd {
            agent_id: AgentId::Main,
        };
        let json = serde_json::to_value(&end).expect("CompactionEnd serializes");
        assert_eq!(json["type"], "compaction_end");
        let decoded: AgentEvent = serde_json::from_value(json.clone()).expect("the end decodes");
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    }
}
