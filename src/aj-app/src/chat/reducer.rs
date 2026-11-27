//! The chat model's input for what is in flight: folds one [`AgentEvent`]
//! into the [`ChatState`].
//!
//! One arm per event variant. Routing is by the event's agent id into
//! that agent's transcript and render bookkeeping. The reducer takes
//! the event by value so payloads (the assistant `partial`, tool
//! `content`) move into the model instead of being cloned.
//!
//! Nothing is rebuilt from an event. What an event paints of a response
//! or a tool call is finished by the entry of that response or result
//! (see [`super::entries`]).

use std::collections::btree_map::Entry as BTreeMapEntry;
use std::sync::Arc;
use std::time::Instant;

use aj_agent::events::{AgentEvent, AgentId};
use aj_agent::tool::{TaskStatus, ToolDetails};
use aj_models::streaming::AssistantMessageEvent;
use aj_models::types::UserContent;
use serde_json::Value;

use crate::chat::model::{
    AssistantEntry, ChatState, EntryId, EntryKind, NoticeEntry, NoticeLevel, TaskInfo, ToolEntry,
    ToolStatus,
};
use crate::session::AgentLifecycle;

/// Whether the reduced event changed renderable state. The host turns
/// `Redraw(true)` into a redraw request. `Redraw(false)` means the
/// event was a pure no-op (or bookkeeping-only) for the view.
#[must_use]
pub struct Redraw(pub bool);

/// Fold `event` into the model, updating the set of compacting agents
/// alongside it. An event names no entry: what it shows is appended.
pub fn reduce(state: &mut ChatState, lifecycle: &mut AgentLifecycle, event: AgentEvent) -> Redraw {
    match event {
        // ---- Lifecycle ----------------------------------------------------
        //
        // Which agents run is not folded from these: a client reads it
        // from the latest `state` frame, and a sub-agent's box follows
        // that (see [`super::ClientView::settle`]). What is left is the
        // moment itself.
        AgentEvent::AgentStart { .. } => Redraw(false),
        AgentEvent::AgentEnd { agent_id, .. } => {
            // Each agent owns its streaming bookkeeping, so an agent's
            // end clears only its own entry. The main agent's pending
            // `agent` tool call (whose body is a sub-agent run) is
            // unaffected. The index of cells by call id stays: an event or
            // an entry of a call finds the call's cell, whichever turn it
            // came from.
            if let Some(render) = state.render.get_mut(&agent_id) {
                render.current_assistant = None;
            }
            Redraw(false)
        }
        AgentEvent::RoundStart { agent_id } => {
            // Each new round opens a fresh assistant entry.
            if let Some(render) = state.render.get_mut(&agent_id) {
                render.current_assistant = None;
            }
            Redraw(false)
        }

        // ---- Message lifecycle ----------------------------------------------
        AgentEvent::MessageStart { .. } => {
            // The first `MessageUpdate` that paints opens the entry.
            Redraw(false)
        }
        AgentEvent::MessageUpdate {
            agent_id, event, ..
        } => reduce_message_update(state, agent_id, event),
        // ---- Tool execution -------------------------------------------------
        //
        // A call's cell opens after the message that makes the call, when
        // that message's entry is shown, and the entry of the call's
        // result finishes it. What is announced finds the cell by call id
        // and updates it in place: the start and progress. A start for a
        // call with no cell yet, one whose response this client does not
        // hold, opens it at the end, and whatever follows for that call
        // finds it there, so a call never has two.
        //
        // The parent's delegation tool call is represented by the
        // sub-agent box, not a tool cell, so its events paint nothing, to
        // avoid duplicating the report. Its start keeps the place the box
        // takes. Oracle failures before spawning have no child box and are
        // rendered from the tool's error result, in that place.
        AgentEvent::ToolExecutionStart {
            agent_id,
            call_id,
            tool,
            args,
        } => {
            start_tool(state, agent_id, call_id, tool, args);
            Redraw(true)
        }
        AgentEvent::ToolExecutionUpdate {
            agent_id,
            call_id,
            tool,
            partial,
            content,
            ..
        } => {
            if tool == "agent" || tool == "oracle" {
                return Redraw(false);
            }
            let Some(id) = indexed_tool(state, agent_id, &call_id) else {
                // No cell for this call in this transcript: a snapshot
                // for a call this client never saw open. The result's
                // entry builds the cell, so only this partial view of it
                // is lost.
                return Redraw(false);
            };
            // A cumulative snapshot paints a running cell only. Once the
            // call concluded, its result's entry put the result there,
            // and a snapshot arriving late (one that was in flight at an
            // attach boundary) must not overwrite it with a partial.
            // Correctness never depends on a lossy frame, so dropping it
            // is the only safe reading.
            match state.tool_entry_mut(agent_id, id) {
                Some(cell) if cell.status == ToolStatus::Running => {
                    cell.details = Some(partial);
                    cell.content = content;
                    Redraw(true)
                }
                _ => Redraw(false),
            }
        }
        AgentEvent::ToolExecutionEnd { .. } => {
            // Announced after the result was stored, so the result's
            // entry came first on the one ordered stream and finished the
            // cell. The event is a host's signal and shows nothing.
            Redraw(false)
        }

        // ---- Notices --------------------------------------------------------
        AgentEvent::Notice { agent_id, text } => {
            record_notice(state, agent_id, NoticeLevel::Info, text, None);
            Redraw(true)
        }
        AgentEvent::Warning { agent_id, text } => {
            record_notice(state, agent_id, NoticeLevel::Warning, text, None);
            Redraw(true)
        }
        AgentEvent::Error { agent_id, text } => {
            record_notice(state, agent_id, NoticeLevel::Error, text, None);
            Redraw(true)
        }
        AgentEvent::StreamRetry {
            agent_id,
            attempt,
            delay,
            ..
        } => {
            // The failed attempt's error already rendered in-band from
            // its entry, so this line carries only the retry
            // cadence.
            let text = format!(
                "Retrying inference (attempt {attempt}, in {}ms)…",
                delay.as_millis()
            );
            record_notice(state, agent_id, NoticeLevel::Warning, text, None);
            Redraw(true)
        }

        // ---- Compaction lifecycle ----------------------------------------------
        //
        // Compaction is host-orchestrated and does not bracket itself
        // with `AgentStart`/`AgentEnd`, so busy-ness is tracked through
        // the separate `compacting` set. The phase label is model
        // state (`compaction_phase`) the view reads for its spinner.
        AgentEvent::CompactionStart { agent_id } => {
            lifecycle.mark_compacting(agent_id);
            state.compaction_phase.remove(&agent_id);
            Redraw(true)
        }
        AgentEvent::CompactionProgress { agent_id, phase } => {
            state.compaction_phase.insert(agent_id, phase);
            Redraw(true)
        }
        AgentEvent::CompactionEnd { agent_id } => {
            // Announced for a compaction that was cancelled and wrote
            // nothing. One that wrote ends with its entry.
            lifecycle.clear_compacting(agent_id);
            state.compaction_phase.remove(&agent_id);
            let text = "Compaction canceled.".to_string();
            record_notice(state, agent_id, NoticeLevel::Info, text, None);
            Redraw(true)
        }

        // ---- Background tasks -------------------------------------------------
        //
        // A task is announced and is no entry, so this table holds what
        // the events and the task table of `caught_up` said. A launch
        // cell shown from its result's entry carries its task-id badge
        // (from the `ToolDetails::Bash` payload) whether or not the table
        // knows the task, so nothing below may assume an entry exists
        // for a cell that carries a badge.
        AgentEvent::TaskStart {
            agent_id,
            task_id,
            call_id,
            kind,
            label,
        } => {
            // The launch cell is the owner's tool cell for the launching
            // `call_id`. `TaskStart` is unordered relative to the
            // launch's own result, but either side of that
            // race leaves the cell in `tool_index`, which outlives the
            // turn, so one lookup covers both. An agent-kind task has no
            // cell at all (its `agent` tool renders as a sub-agent box),
            // so it misses and stays unbadged.
            if let Some(id) = indexed_tool(state, agent_id, &call_id)
                && let Some(cell) = state.tool_entry_mut(agent_id, id)
            {
                cell.task = Some(task_id);
            }
            match state.tasks.entry(task_id) {
                BTreeMapEntry::Vacant(slot) => {
                    slot.insert(TaskInfo {
                        kind,
                        label,
                        owner: agent_id,
                        call_id,
                        status: TaskStatus::Running,
                        started_at: Instant::now(),
                        finished_at: None,
                    });
                }
                // A start for a task the table knows, one that was held
                // behind an attach block whose `caught_up` listed the
                // task, refreshes what the event carries and nothing
                // else: overwriting the whole entry would un-finish a
                // task that already ended and restart its runtime clock.
                BTreeMapEntry::Occupied(mut slot) => {
                    let info = slot.get_mut();
                    info.kind = kind;
                    info.label = label;
                    info.owner = agent_id;
                    info.call_id = call_id;
                }
            }
            Redraw(true)
        }
        AgentEvent::TaskEnd {
            task_id, status, ..
        } => {
            // A `TaskEnd` for a task the table does not know is inert.
            // The cell's badge status is read from this entry.
            if let Some(info) = state.tasks.get_mut(&task_id) {
                info.status = status;
                info.finished_at = Some(Instant::now());
            }
            Redraw(true)
        }

        // ---- Queue snapshots ---------------------------------------------------
        AgentEvent::QueueUpdate { .. } => {
            // Redraw ping only: the payload is applied by the fold around this
            // reducer, which is the single writer of `ChatState::queue`. The
            // pending box renders that snapshot, so a local and a remote
            // frontend read the same field.
            Redraw(true)
        }
    }
}

/// Handle an assistant streaming update.
fn reduce_message_update(
    state: &mut ChatState,
    agent_id: AgentId,
    event: AssistantMessageEvent,
) -> Redraw {
    // Early-out for events that don't paint into the assistant entry,
    // BEFORE materializing it. Tool calls render through the dedicated
    // `ToolExecution*` events. `Start` / `Done` / `Error` are
    // lifecycle markers between the response's `MessageStart` and its
    // entry. Returning here keeps tool-use-only messages from
    // materializing an empty assistant entry.
    let partial = match event {
        AssistantMessageEvent::TextStart { partial, .. }
        | AssistantMessageEvent::TextDelta { partial, .. }
        | AssistantMessageEvent::TextEnd { partial, .. }
        | AssistantMessageEvent::ThinkingStart { partial, .. }
        | AssistantMessageEvent::ThinkingDelta { partial, .. }
        | AssistantMessageEvent::ThinkingEnd { partial, .. } => partial,
        AssistantMessageEvent::ToolCallStart { .. }
        | AssistantMessageEvent::ToolCallDelta { .. }
        | AssistantMessageEvent::ToolCallEnd { .. }
        | AssistantMessageEvent::Start { .. }
        | AssistantMessageEvent::Done { .. }
        | AssistantMessageEvent::Error { .. } => return Redraw(false),
    };

    // `partial` is the cumulative message-so-far, so we replace the
    // stored snapshot wholesale. This is simpler than a per-block
    // open/append/close state machine and self-heals a dropped delta.
    // In particular a `ThinkingEnd` whose `content` field is empty
    // (the shape the agent emits when the provider finalizes a
    // thinking block without an authoritative snapshot) cannot wipe
    // anything: only the cumulative `partial` is consulted.
    match state
        .render
        .get(&agent_id)
        .and_then(|r| r.current_assistant)
    {
        Some(id) => {
            if let Some(EntryKind::Assistant(entry)) = state
                .transcripts
                .get_mut(&agent_id)
                .and_then(|t| t.get_mut(id))
                .map(|e| &mut e.kind)
            {
                entry.message = partial;
            }
        }
        None => {
            let id = state
                .transcripts
                .entry(agent_id)
                .or_default()
                .append(EntryKind::Assistant(AssistantEntry {
                    // A partial is no entry and has no id. The
                    // response's entry fills it in.
                    message_id: None,
                    message: partial,
                    finalized: false,
                }));
            state.render.entry(agent_id).or_default().current_assistant = Some(id);
        }
    }
    Redraw(true)
}

/// The cell a tool event belongs to in `agent_id`'s transcript.
///
/// A non-empty `call_id` is the call's identity and resolves through the
/// index, which outlives the turn, so an event and an entry of one call
/// meet in one cell. The id is assumed unique for the session, which
/// holds because providers mint one per call.
///
/// An empty `call_id` is not an identity: the OpenAI adapter builds a
/// `ToolCall` with an empty id and fills it in only when the wire delta
/// carries one, so indexing it would collapse every id-less call in the
/// session onto a single cell. Such a call is instead correlated only
/// while it runs, which is enough for live flow (its update and its
/// result arrive before it concludes) and is all that can be done.
fn indexed_tool(state: &ChatState, agent_id: AgentId, call_id: &str) -> Option<EntryId> {
    if call_id.is_empty() {
        return running_unidentified_cell(state, agent_id);
    }
    state
        .render
        .get(&agent_id)?
        .tool_index
        .get(call_id)
        .copied()
}

/// The most recent still-running cell with no `call_id`.
fn running_unidentified_cell(state: &ChatState, agent_id: AgentId) -> Option<EntryId> {
    state
        .transcript(agent_id)?
        .entries()
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Tool(cell)
                if cell.call_id.is_empty() && cell.status == ToolStatus::Running =>
            {
                Some(entry.id)
            }
            _ => None,
        })
}

/// Mutable payload of entry `id` in `agent_id`'s transcript.
pub(super) fn entry_kind_mut(
    state: &mut ChatState,
    agent_id: AgentId,
    id: EntryId,
) -> Option<&mut EntryKind> {
    state
        .transcripts
        .get_mut(&agent_id)
        .and_then(|t| t.get_mut(id))
        .map(|e| &mut e.kind)
}

/// Keep a place in `agent_id`'s transcript for what delegation call
/// `call_id` shows, unless it has one.
fn reserve_slot(state: &mut ChatState, agent_id: AgentId, call_id: String) {
    if call_id.is_empty() {
        return;
    }
    let slots = &mut state.render.entry(agent_id).or_default().slots;
    if !slots.contains_key(&call_id) {
        let id = state.transcripts.entry(agent_id).or_default().reserve();
        let render = state.render.entry(agent_id).or_default();
        render.slots.insert(call_id, id);
    }
}

/// The place kept for delegation call `call_id`, for the one row that
/// takes it.
pub(super) fn take_slot(
    state: &mut ChatState,
    agent_id: AgentId,
    call_id: &str,
) -> Option<EntryId> {
    state.render.get_mut(&agent_id)?.slots.remove(call_id)
}

/// Add a running tool cell to `agent_id`'s transcript and record the
/// live bookkeeping: at the place kept for the call when there is one,
/// at the end otherwise. Shared by a start and by a result whose call
/// has no cell.
fn append_tool_entry(
    state: &mut ChatState,
    agent_id: AgentId,
    call_id: String,
    tool: String,
    args: Value,
) -> EntryId {
    let header_only = state.header_only_for(agent_id);
    let kind = EntryKind::Tool(ToolEntry {
        call_id: call_id.clone(),
        tool,
        args,
        status: ToolStatus::Running,
        details: None,
        content: Arc::from(Vec::<UserContent>::new()),
        task: None,
        header_only,
    });
    let slot = take_slot(state, agent_id, &call_id);
    let transcript = state.transcripts.entry(agent_id).or_default();
    let id = match slot {
        Some(id) => {
            transcript.place(id, kind);
            id
        }
        None => transcript.append(kind),
    };
    let render = state.render.entry(agent_id).or_default();
    if !call_id.is_empty() {
        render.tool_index.insert(call_id, id);
    }
    // A tool call that arrives mid-round means the assistant message
    // that emitted it is finished as far as the stream is concerned.
    // Drop the streaming target so post-tool assistant text opens a
    // fresh entry *after* the tool.
    render.current_assistant = None;
    id
}

/// Append a notice row. `origin` is the entry the notice is of, `None`
/// for one no entry stands for. An entry is shown once and no event names
/// one, so nothing else speaks of the entry's notice and the row is not
/// looked up.
pub(super) fn record_notice(
    state: &mut ChatState,
    agent_id: AgentId,
    level: NoticeLevel,
    text: String,
    origin: Option<&str>,
) {
    state
        .transcripts
        .entry(agent_id)
        .or_default()
        .append(EntryKind::Notice(NoticeEntry {
            level,
            text,
            entry: origin.map(str::to_string),
        }));
}

/// A tool call starts: open its cell, or refresh the one it has.
pub(super) fn start_tool(
    state: &mut ChatState,
    agent_id: AgentId,
    call_id: String,
    tool: String,
    args: Value,
) {
    if tool == "agent" || tool == "oracle" {
        reserve_slot(state, agent_id, call_id);
        return;
    }
    // A sub-agent's tool start is its latest live activity. Main's
    // own tool calls are not sub-agent activity, and gating on
    // `Sub(n)` excludes them (the parent's `agent` tool is already
    // skipped above).
    if let AgentId::Sub(n) = agent_id
        && let Some(b) = state.sub_box_mut(n)
    {
        b.latest_activity = Some(tool.clone());
    }
    // A `call_id` we already render is the same call: a start given
    // again refreshes the cell rather than adding a second one. Status
    // and result stay untouched, so a start that arrives after the call
    // finished cannot un-finish it.
    if let Some(id) = indexed_tool(state, agent_id, &call_id)
        && let Some(cell) = state.tool_entry_mut(agent_id, id)
    {
        cell.tool = tool;
        cell.args = args;
    } else {
        append_tool_entry(state, agent_id, call_id, tool, args);
    }
}

/// A tool call has its result: finish its cell.
pub(super) fn end_tool(
    state: &mut ChatState,
    agent_id: AgentId,
    call_id: String,
    tool: String,
    result: ToolDetails,
    content: Arc<[UserContent]>,
    is_error: bool,
) {
    if tool == "agent"
        || (tool == "oracle" && (!is_error || matches!(result, ToolDetails::SubAgentReport { .. })))
    {
        return;
    }
    // A call without a cell gets one now so the result is visible. The
    // result names no arguments, so the cell has none. The cell is
    // indexed and the streaming target cleared as for a start, so text
    // that follows opens a fresh entry after the tool.
    let id = match indexed_tool(state, agent_id, &call_id) {
        Some(id) => id,
        None => append_tool_entry(
            state,
            agent_id,
            call_id,
            tool,
            Value::Object(Default::default()),
        ),
    };
    // The result of a background launch is all its cell ever
    // shows of the task besides the status: nothing paints the
    // task's output into the transcript.
    if let Some(cell) = state.tool_entry_mut(agent_id, id) {
        cell.status = ToolStatus::Done { is_error };
        cell.content = content;
        cell.details = Some(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::model::{AgentEntry, RoundUsageEntry, SubAgentStatus, joined_user_text};
    use aj_agent::events::SubAgentConclusion;
    use aj_models::types::{
        AssistantContent, AssistantMessage, ErrorCategory, Message, StopReason,
    };

    use std::time::Duration;

    use aj_agent::events::{AgentSettings, CompactionPhase};
    use aj_agent::message::{AgentMessage, TaskNotification, TaskNotificationKind, TaskOutcome};
    use aj_agent::tool::{TaskKind, ToolDetails};
    use aj_models::types::{
        AssistantError, TextContent, ThinkingContent, ToolCall, Usage, UserMessage,
    };
    use aj_session::{LogEntryKind, ProjectSessions};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use crate::chat::model::Entry;
    use crate::test_support::{
        CanonicalState, HostState, Sent, SpawnOf, View, Watcher, assert_no_dangling,
        dangling_entry_ids, scripted_run_config,
    };

    fn main_settings() -> AgentSettings {
        AgentSettings {
            context_window: 0,
            provider: "anthropic".into(),
            model_id: "claude-main".into(),
            thinking: "off".into(),
            thinking_display: "default".into(),
            speed: "standard".into(),
            verbosity: "default".into(),
        }
    }

    fn state() -> ChatState {
        ChatState::new(AgentSettings {
            context_window: 200_000,
            ..main_settings()
        })
    }

    fn message(agent_id: AgentId, message: AgentMessage) -> Sent {
        Sent::message(agent_id, message)
    }

    fn sub_end(n: usize, report: &str, conclusion: SubAgentConclusion) -> Sent {
        Sent::run_end(AgentId::Sub(n), report, conclusion)
    }

    /// Give a watching client one thing its host sends: an entry the host
    /// stored, or an event it announces. The redraw signal is discarded.
    fn apply(state: &mut ChatState, host: &mut Watcher, sent: impl Into<Sent>) {
        let _ = host.give(state, sent);
    }

    /// The client lost its connection and attaches again, to a host that
    /// says `now`.
    fn reattach(state: &mut ChatState, host: &mut Watcher, now: HostState) {
        assert!(host.client().holds_attachment(), "the client was attached");
        host.attach_now(state, &now);
    }

    fn entries(state: &ChatState, id: AgentId) -> &[Entry] {
        state
            .transcript(id)
            .map(|t| t.entries())
            .unwrap_or_default()
    }

    /// Assistant partial with the scripted-provider identity and the
    /// given content blocks. The reducer stores this snapshot
    /// wholesale, so tests hand it the cumulative content the real
    /// streaming accumulator would carry.
    fn partial_with(content: Vec<AssistantContent>) -> AssistantMessage {
        AssistantMessage {
            content,
            api: "scripted".into(),
            provider: "scripted".into(),
            model: "scripted".into(),
            account: None,
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        }
    }

    fn empty_partial() -> AssistantMessage {
        partial_with(Vec::new())
    }

    fn text_partial(text: &str) -> AssistantMessage {
        partial_with(vec![AssistantContent::Text(TextContent {
            text: text.into(),
            text_signature: None,
        })])
    }

    fn thinking_partial(thinking: &str) -> AssistantMessage {
        partial_with(vec![AssistantContent::Thinking(ThinkingContent {
            thinking: thinking.into(),
            thinking_signature: None,
            redacted: false,
        })])
    }

    fn message_update(event: AssistantMessageEvent) -> AgentEvent {
        AgentEvent::MessageUpdate {
            agent_id: AgentId::Main,
            message: AgentMessage::wire(Message::Assistant(empty_partial())),
            event,
        }
    }

    fn response(assistant: AssistantMessage) -> Sent {
        message(
            AgentId::Main,
            AgentMessage::wire(Message::Assistant(assistant)),
        )
    }

    fn prompt(text: &str) -> Sent {
        message(
            AgentId::Main,
            AgentMessage::wire(Message::User(UserMessage::text(text))),
        )
    }

    /// The stored task notification of a bash task with `label` and
    /// `outcome`, as its entry reaches a client.
    fn task_notification(label: &str, outcome: TaskOutcome) -> Sent {
        let body = match outcome {
            TaskOutcome::Succeeded => "exit code 0".to_string(),
            TaskOutcome::Failed { code: Some(c) } => format!("exit code {c}"),
            TaskOutcome::Failed { code: None } => "killed by signal".to_string(),
            TaskOutcome::Killed => "killed".to_string(),
        };
        message(
            AgentId::Main,
            AgentMessage::task_notification(TaskNotification::new(
                label.to_string(),
                TaskNotificationKind::Bash,
                outcome,
                body,
            )),
        )
    }

    fn failed_response(category: ErrorCategory, message: &str, stop: StopReason) -> Sent {
        let mut m = empty_partial();
        m.stop_reason = stop;
        m.error = Some(AssistantError::new(category, message));
        response(m)
    }

    fn assistant_text(entry: &Entry) -> &str {
        match &entry.kind {
            EntryKind::Assistant(a) => match &a.message.content[..] {
                [AssistantContent::Text(t)] => &t.text,
                other => panic!("expected one text block, got {other:?}"),
            },
            other => panic!("expected assistant entry, got {other:?}"),
        }
    }

    fn count_kind(state: &ChatState, id: AgentId, pred: fn(&EntryKind) -> bool) -> usize {
        entries(state, id).iter().filter(|e| pred(&e.kind)).count()
    }

    fn sub_settings(provider: &str, model_id: &str) -> AgentSettings {
        AgentSettings {
            context_window: 0,
            provider: provider.into(),
            model_id: model_id.into(),
            thinking: "off".into(),
            thinking_display: "default".into(),
            speed: "standard".into(),
            verbosity: "default".into(),
        }
    }

    /// What the spawn entry of a foreground run of sub-agent `n` records,
    /// with `settings`.
    fn started(n: usize, settings: AgentSettings) -> SpawnOf {
        SpawnOf {
            task: format!("task {n}"),
            tool_name: "agent".into(),
            background: false,
            settings,
        }
    }

    /// The main agent delegates to sub-agent `n`: its response that calls
    /// `agent`, and the run's spawn entry for that call.
    fn spawn(state: &mut ChatState, host: &mut Watcher, n: usize, settings: AgentSettings) {
        spawn_as(state, host, n, started(n, settings));
    }

    fn spawn_as(state: &mut ChatState, host: &mut Watcher, n: usize, start: SpawnOf) {
        let call = host.delegate(state, AgentId::Sub(n), start);
        assert_eq!(call, format!("spawn-{n}"));
    }

    /// A completed response of `agent` that makes `calls`, each an id and
    /// its tool, and says nothing.
    fn calls(agent: AgentId, calls: &[(&str, &str)]) -> Sent {
        let calls: Vec<_> = calls
            .iter()
            .map(|(id, tool)| (*id, *tool, serde_json::json!({})))
            .collect();
        Sent::calls(agent, &calls)
    }

    /// A completed response that reported `turn`: input, output, cache
    /// write and cache read.
    fn response_using(text: &str, turn: [u64; 4]) -> AssistantMessage {
        let mut response = text_partial(text);
        response.usage.input = turn[0];
        response.usage.output = turn[1];
        response.usage.cache_write = turn[2];
        response.usage.cache_read = turn[3];
        response
    }

    /// Sub-agent `n`'s box.
    fn sub_box(state: &ChatState, n: usize) -> &crate::chat::model::SubAgentEntry {
        let rows = entries(state, AgentId::Main).iter();
        let mut boxes = rows.filter_map(|row| match &row.kind {
            EntryKind::SubAgent(b) if b.child == n => Some(b),
            _ => None,
        });
        let found = boxes.next().expect("the run has a box");
        assert!(boxes.next().is_none(), "the run has one box");
        found
    }

    /// A sub-agent's stored response carrying a single text block, the
    /// shape its concluding report takes.
    fn sub_response(n: usize, text: &str) -> Sent {
        message(
            AgentId::Sub(n),
            AgentMessage::wire(Message::Assistant(text_partial(text))),
        )
    }

    fn bash_task_details(stdout: &str, task_id: Option<usize>) -> ToolDetails {
        ToolDetails::Bash {
            command: "sleep 5".into(),
            stdout: stdout.into(),
            stderr: String::new(),
            exit_code: None,
            truncated: false,
            full_output_path: None,
            stdout_truncation: None,
            stderr_truncation: None,
            task_id,
        }
    }

    fn tool_start(agent_id: AgentId, call_id: &str, tool: &str) -> AgentEvent {
        tool_start_with_args(agent_id, call_id, tool, serde_json::json!({}))
    }

    fn tool_start_with_args(
        agent_id: AgentId,
        call_id: &str,
        tool: &str,
        args: Value,
    ) -> AgentEvent {
        AgentEvent::ToolExecutionStart {
            agent_id,
            call_id: call_id.into(),
            tool: tool.into(),
            args,
        }
    }

    /// A `ToolExecutionUpdate`: the lossy cumulative snapshot a running
    /// tool paints its cell with.
    fn tool_update(
        agent_id: AgentId,
        call_id: &str,
        tool: &str,
        partial: ToolDetails,
    ) -> AgentEvent {
        AgentEvent::ToolExecutionUpdate {
            agent_id,
            call_id: call_id.into(),
            tool: tool.into(),
            args: serde_json::json!({}),
            partial,
            content: Arc::from(Vec::<UserContent>::new()),
        }
    }

    /// The entry of the result of a call that succeeded, without content.
    fn tool_result(agent_id: AgentId, call_id: &str, tool: &str, result: ToolDetails) -> Sent {
        Sent::tool_result(agent_id, call_id, tool, &result, Vec::new(), false)
    }

    #[test]
    fn a_stream_paints_one_row_and_the_response_s_entry_finalizes_it() {
        let mut s = state();
        let mut host = Watcher::default();

        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextStart {
                content_index: 0,
                partial: empty_partial(),
            }),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "Hel".into(),
                partial: text_partial("Hel"),
            }),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "lo".into(),
                partial: text_partial("Hello"),
            }),
        );

        let rows = entries(&s, AgentId::Main);
        assert_eq!(rows.len(), 1, "streaming builds exactly one entry");
        assert_eq!(assistant_text(&rows[0]), "Hello");
        match &rows[0].kind {
            EntryKind::Assistant(a) => assert!(!a.finalized),
            other => panic!("unexpected kind: {other:?}"),
        }

        // The response's entry finalizes the row with what was stored and
        // clears the streaming target, so a next turn opens fresh.
        apply(&mut s, &mut host, response(text_partial("Hello!")));
        let rows = entries(&s, AgentId::Main);
        assert_eq!(
            count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::Assistant(_))),
            1,
            "the entry finalizes the streamed row and adds none",
        );
        assert_eq!(assistant_text(&rows[0]), "Hello!");
        match &rows[0].kind {
            EntryKind::Assistant(a) => assert!(a.finalized),
            other => panic!("unexpected kind: {other:?}"),
        }
        assert_eq!(
            s.render
                .get(&AgentId::Main)
                .and_then(|r| r.current_assistant),
            None,
        );
    }

    #[test]
    fn tool_use_only_turn_leaves_no_assistant_entry() {
        // A turn where the model emitted only a `tool_use` block must
        // not materialize an empty assistant entry: none of the
        // tool-call `MessageUpdate`s paint, and the response's entry
        // carries no Text / Thinking block.
        let mut s = state();
        let mut host = Watcher::default();

        apply(&mut s, &mut host, prompt("please run a tool"));
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ToolCallStart {
                content_index: 0,
                partial: empty_partial(),
            }),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ToolCallDelta {
                content_index: 0,
                delta: "{\"cmd\":\"ls\"}".into(),
                partial: empty_partial(),
            }),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ToolCallEnd {
                content_index: 0,
                tool_call: ToolCall {
                    is_raw: false,
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "ls"}),
                },
                partial: empty_partial(),
            }),
        );
        let mut tool_only = empty_partial();
        tool_only.content = vec![AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "call-1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"cmd": "ls"}),
        })];
        tool_only.stop_reason = StopReason::ToolUse;
        apply(&mut s, &mut host, response(tool_only));
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Main, "call-1", "bash"),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "call-1",
                "bash",
                ToolDetails::Text {
                    summary: "bash".into(),
                    body: "ok".into(),
                },
            ),
        );

        assert_eq!(
            count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::Assistant(_))),
            0,
            "tool-use-only turn must not leave an assistant entry",
        );
        assert_eq!(
            count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::Tool(_))),
            1,
        );
    }

    #[test]
    fn thinking_stream_survives_empty_snapshot_stop_event() {
        // The agent emits `ThinkingEnd` with an empty `content` field
        // when the provider finalizes a thinking block without an
        // authoritative snapshot. The reducer must consult only the
        // cumulative `partial`, so the accumulated thinking survives.
        let mut s = state();
        let mut host = Watcher::default();

        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ThinkingStart {
                content_index: 0,
                partial: empty_partial(),
            }),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "first let me reason about the".into(),
                partial: thinking_partial("first let me reason about the"),
            }),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: " inputs carefully".into(),
                partial: thinking_partial("first let me reason about the inputs carefully"),
            }),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ThinkingEnd {
                content_index: 0,
                content: String::new(),
                partial: thinking_partial("first let me reason about the inputs carefully"),
            }),
        );

        let rows = entries(&s, AgentId::Main);
        assert_eq!(rows.len(), 1);
        match &rows[0].kind {
            EntryKind::Assistant(a) => match &a.message.content[..] {
                [AssistantContent::Thinking(t)] => {
                    assert_eq!(t.thinking, "first let me reason about the inputs carefully");
                }
                other => panic!("expected one thinking block, got {other:?}"),
            },
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn a_failed_response_appends_an_inband_error_row() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            failed_response(
                ErrorCategory::Auth,
                "anthropic provider: no credentials for provider \"anthropic\"",
                StopReason::Error,
            ),
        );
        let rows = entries(&s, AgentId::Main);
        assert_eq!(rows.len(), 1, "exactly one error row");
        match &rows[0].kind {
            EntryKind::Notice(n) => {
                assert_eq!(n.level, NoticeLevel::Error);
                assert!(
                    n.text
                        .starts_with("Error: anthropic provider: no credentials")
                );
            }
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn retryable_terminal_error_renders_in_band() {
        // Rendering keys off "any non-abort error", not
        // retryable-vs-not, so an exhausted retryable attempt's error
        // still shows.
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            failed_response(
                ErrorCategory::Transient,
                "stream ended without a terminal event",
                StopReason::Error,
            ),
        );
        match &entries(&s, AgentId::Main)[0].kind {
            EntryKind::Notice(n) => {
                assert_eq!(n.text, "Error: stream ended without a terminal event");
            }
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn an_aborted_response_appends_no_error_row() {
        // Cancellations are confirmed on the turn-completion path, so
        // an aborted response must not append an error row (that
        // would duplicate the cancel notice). Both abort shapes are
        // skipped: the aborted stop reason and the aborted category.
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            failed_response(
                ErrorCategory::Aborted,
                "turn aborted by client",
                StopReason::Aborted,
            ),
        );
        // A cancel the provider reported: the stream failed, and only the
        // category says it was an abort.
        let mut aborted_category_only = empty_partial();
        aborted_category_only.stop_reason = StopReason::Error;
        aborted_category_only.error = Some(AssistantError::new(
            ErrorCategory::Aborted,
            "aborted mid-flight",
        ));
        apply(&mut s, &mut host, response(aborted_category_only));
        assert!(
            entries(&s, AgentId::Main).is_empty(),
            "an aborted response must append nothing",
        );
    }

    #[test]
    fn errored_stop_without_detail_renders_generic_line() {
        let mut s = state();
        let mut host = Watcher::default();
        let mut m = empty_partial();
        m.stop_reason = StopReason::Error;
        apply(&mut s, &mut host, response(m));
        match &entries(&s, AgentId::Main)[0].kind {
            EntryKind::Notice(n) => {
                assert_eq!(n.level, NoticeLevel::Error);
                assert_eq!(n.text, "Error: the model stream failed");
            }
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn an_empty_user_message_shows_nothing_and_a_notification_its_typed_row() {
        let mut s = state();
        let mut host = Watcher::default();

        apply(&mut s, &mut host, prompt(""));
        assert!(entries(&s, AgentId::Main).is_empty(), "empty text skipped");

        apply(&mut s, &mut host, prompt("hello"));
        apply(
            &mut s,
            &mut host,
            task_notification("cargo build", TaskOutcome::Failed { code: Some(1) }),
        );

        let rows = entries(&s, AgentId::Main);
        assert_eq!(rows.len(), 2);
        match &rows[0].kind {
            EntryKind::User(u) => assert_eq!(u.joined_text(), "hello"),
            other => panic!("unexpected kind: {other:?}"),
        }
        // The notice lands as a typed `TaskNotification` entry, not a
        // user prompt, so navigation and export can branch on it.
        match &rows[1].kind {
            EntryKind::TaskNotification(n) => {
                assert_eq!(n.label, "cargo build");
                assert_eq!(n.kind, TaskNotificationKind::Bash);
                assert_eq!(n.outcome, TaskOutcome::Failed { code: Some(1) });
                assert_eq!(n.body, "exit code 1");
            }
            other => panic!("expected TaskNotification, got {other:?}"),
        }
    }

    #[test]
    fn a_user_message_row_keeps_its_message_id() {
        let mut s = state();
        let mut host = Watcher::default();

        // A message's id is its entry's.
        let message = AgentMessage::wire(Message::User(UserMessage::text("hello")));
        let expected_id = message.id().to_string();
        assert!(!expected_id.is_empty(), "a message mints a non-empty id");

        let stored = host.message(&mut s, AgentId::Main, message);
        assert_eq!(stored.id, expected_id);

        let rows = entries(&s, AgentId::Main);
        assert_eq!(rows.len(), 1);
        match &rows[0].kind {
            EntryKind::User(u) => assert_eq!(u.message_id.as_deref(), Some(expected_id.as_str())),
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn tool_start_clears_current_assistant_so_post_tool_text_opens_fresh() {
        let mut s = state();
        let mut host = Watcher::default();

        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "let me think".into(),
                partial: thinking_partial("let me think"),
            }),
        );
        apply(&mut s, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 1,
                delta: "done".into(),
                partial: text_partial("done"),
            }),
        );

        let rows = entries(&s, AgentId::Main);
        assert_eq!(rows.len(), 3);
        assert!(matches!(rows[0].kind, EntryKind::Assistant(_)));
        assert!(matches!(rows[1].kind, EntryKind::Tool(_)));
        assert!(matches!(rows[2].kind, EntryKind::Assistant(_)));
        assert_eq!(assistant_text(&rows[2]), "done");
    }

    #[test]
    fn text_after_a_tool_result_opens_a_fresh_row_after_the_cell() {
        // A client that was not sent the call's start still shows the
        // call: the response's entry opens the cell and the result's
        // finishes it. Text streamed after that belongs to the next
        // response and must not land in the row above the tool.
        let mut s = state();
        let mut host = Watcher::default();

        apply(&mut s, &mut host, prompt("please run a tool"));
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "let me think".into(),
                partial: thinking_partial("let me think"),
            }),
        );
        let mut calling = thinking_partial("let me think");
        calling.content.push(AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "call-1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "echo"}),
        }));
        calling.stop_reason = StopReason::ToolUse;
        apply(&mut s, &mut host, response(calling));
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "call-1",
                "bash",
                ToolDetails::Text {
                    summary: "bash".into(),
                    body: "hello from aj".into(),
                },
            ),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "Done.".into(),
                partial: text_partial("Done."),
            }),
        );

        let rows = entries(&s, AgentId::Main);
        let kinds: Vec<&str> = rows
            .iter()
            .map(|row| match &row.kind {
                EntryKind::User(_) => "user",
                EntryKind::Assistant(_) => "assistant",
                EntryKind::RoundUsage(_) => "usage",
                EntryKind::Tool(_) => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["user", "assistant", "usage", "tool", "assistant"]);
        let cell = only_tool(&s, AgentId::Main);
        assert_eq!(cell.status, ToolStatus::Done { is_error: false });
        assert_eq!(cell.args, serde_json::json!({"command": "echo"}));
        assert_eq!(
            assistant_text(&rows[4]),
            "Done.",
            "post-tool text must open a fresh entry after the tool",
        );
    }

    #[test]
    fn an_agent_call_shows_a_box_and_no_cell_and_the_run_s_tools_show_in_its_transcript() {
        let mut s = state();
        let mut host = Watcher::default();

        // Main calls the `agent` tool: no cell anywhere.
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Main, "spawn-1", "agent"),
        );
        // The sub-agent's own tool routes into its transcript.
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Sub(1), &[("c-bash", "bash")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Sub(1), "c-bash", "bash"),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Sub(1),
                "c-bash",
                "bash",
                ToolDetails::Text {
                    summary: String::new(),
                    body: "ok".into(),
                },
            ),
        );
        apply(
            &mut s,
            &mut host,
            sub_end(1, "done", aj_agent::events::SubAgentConclusion::Completed),
        );

        assert_eq!(
            count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::Tool(_))),
            0,
            "the `agent` tool call must not create a cell",
        );
        assert_eq!(
            count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::SubAgent(_))),
            1,
            "the box represents the sub-agent in the parent transcript",
        );
        let cell = only_tool(&s, AgentId::Sub(1));
        assert!(
            cell.header_only,
            "sub tools are header-only while unobserved"
        );
        let b = sub_box(&s, 1);
        assert_eq!(b.status, SubAgentStatus::Done);
        assert_eq!(b.report.as_deref(), Some("done"));
    }

    #[test]
    fn oracle_results_use_child_boxes_but_errors_stay_visible() {
        for result in [
            ToolDetails::SubAgentReport {
                agent_id: 1,
                task: "review".into(),
                report: "evidence".into(),
            },
            ToolDetails::Text {
                summary: "agent 1 started in background (task #1)".into(),
                body: String::new(),
            },
        ] {
            let mut s = state();
            let mut host = Watcher::default();
            let consultation = SpawnOf {
                tool_name: "oracle".into(),
                ..started(1, sub_settings("advisor", "model"))
            };
            apply(
                &mut s,
                &mut host,
                calls(AgentId::Main, &[("consult", "oracle")]),
            );
            apply(
                &mut s,
                &mut host,
                tool_start(AgentId::Main, "consult", "oracle"),
            );
            let consulted = Sent::spawn(AgentId::Sub(1), "consult", consultation);
            apply(&mut s, &mut host, consulted);
            apply(
                &mut s,
                &mut host,
                sub_end(1, "evidence", SubAgentConclusion::Completed),
            );
            apply(
                &mut s,
                &mut host,
                tool_result(AgentId::Main, "consult", "oracle", result),
            );
            assert_eq!(sub_box(&s, 1).tool_name, "oracle");
            assert_eq!(
                count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::Tool(_))),
                0,
                "the box stands for the consultation",
            );

            apply(
                &mut s,
                &mut host,
                calls(AgentId::Main, &[("invalid", "oracle")]),
            );
            apply(
                &mut s,
                &mut host,
                tool_start(AgentId::Main, "invalid", "oracle"),
            );
            apply(
                &mut s,
                &mut host,
                Sent::tool_result(
                    AgentId::Main,
                    "invalid",
                    "oracle",
                    &ToolDetails::Text {
                        summary: "Oracle configuration".into(),
                        body: "unknown model".into(),
                    },
                    vec![UserContent::text("unknown model")],
                    true,
                ),
            );
            let error = only_tool(&s, AgentId::Main);
            assert_eq!(error.status, ToolStatus::Done { is_error: true });
            assert_eq!(joined_user_text(&error.content), "unknown model");
            sub_box(&s, 1);
        }
    }

    #[test]
    fn set_active_view_reconciles_header_only_hints() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Sub(1), "c1", "read_file"),
        );

        let header_only = |s: &ChatState| match &entries(s, AgentId::Sub(1))[0].kind {
            EntryKind::Tool(t) => t.header_only,
            other => panic!("unexpected kind: {other:?}"),
        };
        assert!(header_only(&s), "collected on Main: header-only");

        s.set_active_view(AgentId::Sub(1));
        assert!(!header_only(&s), "observing the sub expands its tools");

        // A tool collected while observing arrives with a full body.
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Sub(1), "c2", "read_file"),
        );
        match &entries(&s, AgentId::Sub(1))[1].kind {
            EntryKind::Tool(t) => assert!(!t.header_only),
            other => panic!("unexpected kind: {other:?}"),
        }

        s.set_active_view(AgentId::Main);
        assert!(header_only(&s), "returning to Main re-collapses");
    }

    #[test]
    fn continuation_agent_start_reruns_box_and_agent_end_finishes_it() {
        // A continuation re-prompt stores no spawn and no end, so the box
        // status is driven purely by `AgentStart(Sub n)` and
        // `AgentEnd(Sub n)`.
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));

        let box_status = |s: &mut ChatState| s.sub_box_mut(1).expect("box").status;

        for _ in 0..2 {
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentStart {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                },
            );
            assert_eq!(box_status(&mut s), SubAgentStatus::Running);
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentEnd {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                    waiting: false,
                },
            );
            assert_eq!(box_status(&mut s), SubAgentStatus::Done);
        }
    }

    #[test]
    fn a_prompt_to_a_finished_sub_agent_leaves_its_box_alone() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        apply(&mut s, &mut host, sub_response(1, "first result"));
        apply(
            &mut s,
            &mut host,
            sub_end(1, "first result", SubAgentConclusion::Completed),
        );

        // The user talks to the sub-agent again. Nothing of that reaches
        // the parent, so the box keeps standing for the delegated run.
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
            },
        );
        assert!(
            host.lifecycle().is_running(AgentId::Sub(1)),
            "the sub-agent reads as busy"
        );
        assert_eq!(s.sub_box_mut(1).expect("box").status, SubAgentStatus::Done);
        apply(&mut s, &mut host, sub_response(1, "second result"));
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
                waiting: false,
            },
        );
        let b = s.sub_box_mut(1).expect("box");
        assert_eq!(b.status, SubAgentStatus::Done);
        assert_eq!(b.report.as_deref(), Some("first result"));
    }

    #[test]
    fn a_run_s_end_sets_the_box_status_from_its_conclusion() {
        // Each conclusion maps to a distinct box status. `AgentEnd(Sub n)`
        // marks the still-running box `Done`. The run's end entry carries
        // the conclusion and must set the final `Truncated`/`Failed`.
        for (conclusion, expected) in [
            (SubAgentConclusion::Completed, SubAgentStatus::Done),
            (SubAgentConclusion::Truncated, SubAgentStatus::Truncated),
            (SubAgentConclusion::Failed, SubAgentStatus::Failed),
        ] {
            let mut s = state();
            let mut host = Watcher::default();
            spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentStart {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                },
            );
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentEnd {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                    waiting: false,
                },
            );
            apply(&mut s, &mut host, sub_end(1, "r", conclusion));
            assert_eq!(
                s.sub_box_mut(1).expect("box").status,
                expected,
                "conclusion {conclusion:?} maps to {expected:?}",
            );
        }
    }

    #[test]
    fn agent_end_does_not_clobber_a_concluded_box() {
        // An agent stores a run's end before it announces the run's turn
        // ended, so the end entry lands before `AgentEnd`. The conclusion
        // has to survive that.
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        apply(
            &mut s,
            &mut host,
            sub_end(1, "r", SubAgentConclusion::Failed),
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
                waiting: false,
            },
        );
        assert_eq!(
            s.sub_box_mut(1).expect("box").status,
            SubAgentStatus::Failed,
        );
    }

    #[test]
    fn a_later_turn_does_not_reopen_a_run_that_ended_failed_or_truncated() {
        // A continuation's `AgentStart(Sub n)` opens a box again, but not
        // one whose conclusion is terminal. Re-opening it would let the
        // next `AgentEnd(Sub n)` conclude it `Done` and rewrite a failure
        // into a success.
        for conclusion in [SubAgentConclusion::Failed, SubAgentConclusion::Truncated] {
            let mut s = state();
            let mut host = Watcher::default();
            spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
            apply(&mut s, &mut host, sub_end(1, "how it ended", conclusion));
            let concluded = sub_box(&s, 1).status;
            assert_ne!(concluded, SubAgentStatus::Done);

            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentStart {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                },
            );
            apply(&mut s, &mut host, sub_response(1, "a later line"));
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentEnd {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                    waiting: false,
                },
            );

            let b = sub_box(&s, 1);
            assert_eq!(b.status, concluded, "the conclusion stands");
            assert_eq!(
                b.report.as_deref(),
                Some("how it ended"),
                "and so does the report it came with",
            );
        }
    }

    /// A session whose sub-agent run has no end entry and stopped with
    /// `stop`, which the client has not been given.
    fn unseen_run_without_an_end(host: &mut Watcher, stop: StopReason) {
        let delegating = with_id(calls(AgentId::Main, &[("spawn-1", "agent")]), "m-spawn-1");
        host.store_unseen(delegating);
        let start = started(1, sub_settings("scripted", "scripted"));
        host.store_unseen(Sent::spawn(AgentId::Sub(1), "spawn-1", start));
        let mut last = text_partial("how it ended");
        last.stop_reason = stop;
        let last = AgentMessage::wire(Message::Assistant(last));
        host.store_unseen(message(AgentId::Sub(1), last));
    }

    #[test]
    fn a_later_turn_of_a_run_without_an_end_entry_shows_as_a_fresh_attach_shows_it() {
        // A run without an end entry that the host does not run reads as
        // its last response left it. Nothing ended the run, so a later
        // turn of the sub-agent is the run going on: its box reads as
        // running while the host says so, and then as the later response
        // leaves it. A client that attaches afterwards shows the same.
        for (stop, left) in [
            (StopReason::Error, SubAgentStatus::Failed),
            (StopReason::Length, SubAgentStatus::Truncated),
        ] {
            let mut s = state();
            let mut host = Watcher::default();
            unseen_run_without_an_end(&mut host, stop);
            host.attach_now(&mut s, &HostState::default());
            assert_eq!(sub_box(&s, 1).status, left);
            assert_eq!(sub_box(&s, 1).report.as_deref(), Some("how it ended"));

            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentStart {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                },
            );
            let again = AgentMessage::wire(Message::User(UserMessage::text("go on")));
            apply(&mut s, &mut host, message(AgentId::Sub(1), again));
            assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Running);
            apply(&mut s, &mut host, sub_response(1, "a later line"));
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentEnd {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                    waiting: false,
                },
            );

            let late = View::attaching(host.log());
            for shown in [&s, &late.chat] {
                let b = sub_box(shown, 1);
                assert_eq!(b.status, SubAgentStatus::Done);
                assert_eq!(b.report.as_deref(), Some("a later line"));
            }
        }
    }

    #[test]
    fn a_reattach_closes_a_run_without_an_end_entry_as_a_fresh_attach_does() {
        for stop in [StopReason::Error, StopReason::Length] {
            // One client watches the run, loses its connection and
            // attaches again. The other attaches then for the first time.
            // The host runs nothing.
            let mut s = state();
            let mut host = Watcher::default();
            spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
            let mut last = text_partial("how it ended");
            last.stop_reason = stop.clone();
            let last = AgentMessage::wire(Message::Assistant(last));
            apply(&mut s, &mut host, message(AgentId::Sub(1), last));
            reattach(&mut s, &mut host, HostState::default());

            let mut late = state();
            let mut late_host = Watcher::default();
            unseen_run_without_an_end(&mut late_host, stop);
            late_host.attach_now(&mut late, &HostState::default());

            assert_ne!(sub_box(&late, 1).status, SubAgentStatus::Done);
            assert_eq!(sub_box(&s, 1).status, sub_box(&late, 1).status);
            assert_eq!(sub_box(&s, 1).report, sub_box(&late, 1).report);
        }
    }

    /// The box of a run without an end entry follows the latest `state`:
    /// running while the host names the sub-agent as running or assigned,
    /// and else as the run's last response left it. Nothing is kept from
    /// the frames before, so one that was lost or coalesced away leaves
    /// the box right at the next.
    #[test]
    fn a_box_without_an_end_entry_follows_the_latest_state() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        let mut last = text_partial("how it ended");
        last.stop_reason = StopReason::Length;
        let last = AgentMessage::wire(Message::Assistant(last));
        apply(&mut s, &mut host, message(AgentId::Sub(1), last));
        assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Running);
        assert!(host.lifecycle().is_running(AgentId::Sub(1)));

        let says = |running: &[usize], assigned: &[usize]| HostState {
            sub_agents: aj_wire::LiveSubAgents {
                running: running.to_vec(),
                assigned: assigned.to_vec(),
            },
            ..HostState::default()
        };
        // The host runs nothing of it now. Whatever it said in between
        // never arrived.
        host.host_says(&mut s, says(&[], &[]));
        assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Truncated);
        assert_eq!(sub_box(&s, 1).report.as_deref(), Some("how it ended"));
        assert!(sub_box(&s, 1).finished_at.is_some());
        assert!(!host.lifecycle().is_running(AgentId::Sub(1)));

        // Between the turns of an assignment the box stays open and the
        // sub-agent does not run.
        host.host_says(&mut s, says(&[], &[1]));
        assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Running);
        assert!(sub_box(&s, 1).finished_at.is_none());
        assert!(!host.lifecycle().is_running(AgentId::Sub(1)));

        host.host_says(&mut s, says(&[1], &[]));
        assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Running);
        assert!(host.lifecycle().is_running(AgentId::Sub(1)));

        // The run's end entry closes the box for good, whatever the host
        // says of the sub-agent afterwards.
        apply(
            &mut s,
            &mut host,
            sub_end(1, "the report", SubAgentConclusion::Completed),
        );
        host.host_says(&mut s, says(&[1], &[]));
        assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Done);
        assert_eq!(sub_box(&s, 1).report.as_deref(), Some("the report"));
        assert!(host.lifecycle().is_running(AgentId::Sub(1)));
    }

    #[test]
    fn a_response_after_the_run_ended_does_not_change_the_box_s_report() {
        // A response a sub-agent stores after its run ended arrives with
        // no `AgentStart(Sub n)` before it, so the box stays `Done`. The
        // report is the run's end entry's and must survive, otherwise the
        // box would flip to the thread-order last assistant text.
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
            },
        );
        apply(&mut s, &mut host, sub_response(1, "resume value"));
        apply(
            &mut s,
            &mut host,
            sub_end(
                1,
                "resume value",
                aj_agent::events::SubAgentConclusion::Completed,
            ),
        );
        {
            let b = s.sub_box_mut(1).expect("box");
            assert_eq!(b.status, SubAgentStatus::Done);
            assert_eq!(b.report.as_deref(), Some("resume value"));
        }

        // A later response of the sub-agent with no `AgentStart` before it.
        apply(&mut s, &mut host, sub_response(1, "materialized text"));

        let b = s.sub_box_mut(1).expect("box");
        assert_eq!(
            b.status,
            SubAgentStatus::Done,
            "a later response leaves the box Done",
        );
        assert_eq!(
            b.report.as_deref(),
            Some("resume value"),
            "the Done box report is not rewritten",
        );
    }

    #[test]
    fn sub_activity_updates_latest_activity() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        {
            let b = s.sub_box_mut(1).expect("box");
            assert_eq!(b.latest_activity, None);
        }

        // A sub assistant conclusion sets the collapsed one-line activity.
        apply(&mut s, &mut host, sub_response(1, "line one\n  line two"));
        {
            let b = s.sub_box_mut(1).expect("box");
            assert_eq!(b.latest_activity.as_deref(), Some("line one line two"));
        }

        // A sub tool start sets the tool name.
        apply(&mut s, &mut host, tool_start(AgentId::Sub(1), "c1", "grep"));
        let b = s.sub_box_mut(1).expect("box");
        assert_eq!(b.latest_activity.as_deref(), Some("grep"));
    }

    fn agent_row(s: &ChatState, id: AgentId) -> AgentEntry {
        s.agents()
            .into_iter()
            .find(|a| a.id == id)
            .expect("agent row present")
    }

    #[test]
    fn a_run_s_end_freezes_the_runtime() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));

        // Running: no end recorded, and the snapshot reports a (ticking) runtime.
        assert!(s.sub_box_mut(1).expect("box").finished_at.is_none());
        assert!(
            agent_row(&s, AgentId::Sub(1)).runtime.is_some(),
            "a running sub has a runtime"
        );

        apply(
            &mut s,
            &mut host,
            sub_end(1, "done", aj_agent::events::SubAgentConclusion::Completed),
        );
        // Ended: the end is stamped and the reported runtime no longer moves.
        assert!(s.sub_box_mut(1).expect("box").finished_at.is_some());
        let r1 = agent_row(&s, AgentId::Sub(1)).runtime;
        let r2 = agent_row(&s, AgentId::Sub(1)).runtime;
        assert_eq!(r1, r2, "a finished sub's runtime is frozen");
    }

    #[test]
    fn agents_flag_background_subs_from_the_spawn_entry() {
        let mut s = state();
        let mut host = Watcher::default();
        // Sub 1 spawned blocking (foreground), sub 2 spawned background.
        // The flag comes from each run's own spawn entry, so it does not
        // depend on the transient task registry and survives a resume.
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        let background = SpawnOf {
            background: true,
            ..started(2, sub_settings("scripted", "scripted"))
        };
        spawn_as(&mut s, &mut host, 2, background);
        assert!(!agent_row(&s, AgentId::Sub(1)).background, "blocking sub");
        assert!(agent_row(&s, AgentId::Sub(2)).background, "background sub");

        // The classification survives the sub finishing.
        apply(
            &mut s,
            &mut host,
            sub_end(2, "done", aj_agent::events::SubAgentConclusion::Completed),
        );
        assert!(
            agent_row(&s, AgentId::Sub(2)).background,
            "still background after it ends"
        );
    }

    #[test]
    fn agents_main_row_has_no_runtime_or_background() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        let main = agent_row(&s, AgentId::Main);
        assert_eq!(main.runtime, None);
        assert!(!main.background);
    }

    #[test]
    fn a_launch_cell_keeps_the_call_s_result_and_task_end_sets_its_status() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Main,
                assignment_pending: false,
            },
        );
        apply(&mut s, &mut host, calls(AgentId::Main, &[("c1", "bash")]));
        apply(&mut s, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        apply(
            &mut s,
            &mut host,
            tool_result(AgentId::Main, "c1", "bash", bash_task_details("", Some(1))),
        );
        // The detached driver races the tool future's return, so
        // `TaskStart` can land on either side of the call's result.
        // This test feeds the post-result order.
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                kind: TaskKind::Bash {
                    command: "sleep 5".into(),
                },
                label: "sleep 5".into(),
            },
        );

        let cell_details = |s: &ChatState| -> String {
            let details = only_tool(s, AgentId::Main).details.as_ref();
            match details.expect("details") {
                ToolDetails::Bash { stdout, .. } => stdout.clone(),
                other => panic!("expected bash details, got {other:?}"),
            }
        };
        assert_eq!(
            only_tool(&s, AgentId::Main).task,
            Some(1),
            "cell carries the task badge"
        );

        // The owning turn ends. A background task outlives it, and its
        // end still has to reach the launch cell's badge.
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Main,
                assignment_pending: false,
                waiting: false,
            },
        );
        assert_eq!(s.tasks()[&1].status, TaskStatus::Running);

        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                status: TaskStatus::Exited(Some(0)),
                label: "sleep 5".into(),
            },
        );
        let info = s.tasks().get(&1).expect("tracked task");
        assert_eq!(info.status, TaskStatus::Exited(Some(0)));
        assert!(info.finished_at.is_some(), "TaskEnd freezes the runtime");
        // The body is the launch's result. The task paints nothing into it.
        assert_eq!(cell_details(&s), "");
    }

    #[test]
    fn task_start_after_owner_agent_end_still_finds_the_launch_cell() {
        // The detached driver emits `TaskStart` and in the extreme it
        // lands only after the owner's turn is over. The badge has to
        // keep working across that boundary.
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Main,
                assignment_pending: false,
            },
        );
        apply(&mut s, &mut host, calls(AgentId::Main, &[("c1", "bash")]));
        apply(&mut s, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        apply(
            &mut s,
            &mut host,
            tool_result(AgentId::Main, "c1", "bash", bash_task_details("", Some(1))),
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Main,
                assignment_pending: false,
                waiting: false,
            },
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                kind: TaskKind::Bash {
                    command: "sleep 5".into(),
                },
                label: "sleep 5".into(),
            },
        );

        // The cell got its task linkage.
        assert_eq!(
            only_tool(&s, AgentId::Main).task,
            Some(1),
            "cell carries the task badge"
        );

        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                status: TaskStatus::Exited(Some(0)),
                label: "sleep 5".into(),
            },
        );
        let info = s.tasks().get(&1).expect("tracked task");
        assert_eq!(info.status, TaskStatus::Exited(Some(0)));
    }

    #[test]
    fn agent_task_start_does_not_claim_a_bash_cell_shown_from_its_result() {
        // Task ids restart at 1 per session world, so a resumed
        // session's first background task can collide with a task id
        // in a replayed launch cell. The `agent` tool has no cell (it
        // renders as a sub-agent box), so a background agent task's
        // `TaskStart` misses the live `tool_index`, and the fallback,
        // keyed by the launching `call_id`, must not hand it the
        // stale bash cell either.
        let mut s = state();
        let mut host = Watcher::default();
        // The stored launch and its result, with no start announced: the
        // call ran under an earlier host, whose task had this id.
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Main, &[("c-resumed", "bash")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "c-resumed",
                "bash",
                bash_task_details("", Some(1)),
            ),
        );
        // Live: a background agent spawn mints task id 1 in the
        // fresh registry.
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c-agent".into(),
                kind: TaskKind::Agent {
                    agent_id: 1,
                    task: "explore".into(),
                },
                label: "agent 1".into(),
            },
        );

        // The agent task tracks no cell, and the replayed bash cell
        // stays unclaimed.
        assert!(s.tasks().contains_key(&1), "the task is tracked");
        assert_eq!(
            only_tool(&s, AgentId::Main).task,
            None,
            "the earlier launch's cell stays unclaimed"
        );
    }

    #[test]
    fn resumed_launch_cell_and_unknown_task_end_are_inert() {
        // Resume fidelity: task events are transient, so replay only
        // delivers the persisted launch result. The cell carries its
        // badge in the Bash payload while the model tracks no task.
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Main, &[("c-resumed", "bash")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "c-resumed",
                "bash",
                bash_task_details("", Some(7)),
            ),
        );
        let cell = only_tool(&s, AgentId::Main);
        assert_eq!(cell.task, None, "no TaskStart, no tracked badge");
        match cell.details.as_ref().expect("details") {
            ToolDetails::Bash { task_id, .. } => assert_eq!(*task_id, Some(7)),
            other => panic!("expected bash details, got {other:?}"),
        }
        assert!(s.tasks().is_empty());
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 7,
                call_id: "c-resumed".into(),
                status: TaskStatus::Exited(Some(0)),
                label: "sleep 5".into(),
            },
        );
        assert!(s.tasks().is_empty(), "unknown TaskEnd tracks nothing");
    }

    #[test]
    fn agent_end_clears_only_that_agents_render_bookkeeping() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));

        // In-flight state on both agents.
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Main, "c-main", "bash"),
        );
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "hi".into(),
                partial: text_partial("hi"),
            }),
        );
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Sub(1), "c-sub", "bash"),
        );

        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
                waiting: false,
            },
        );

        let sub = s.render.get(&AgentId::Sub(1)).expect("sub render");
        assert_eq!(sub.current_assistant, None, "streaming is per-turn");
        assert_eq!(
            sub.tool_index.len(),
            1,
            "the durable-identity index outlives the turn",
        );
        let main = s.render.get(&AgentId::Main).expect("main render");
        assert_eq!(main.tool_index.len(), 1, "main bookkeeping untouched");
        assert!(main.current_assistant.is_some());
    }

    #[test]
    fn lifecycle_sets_track_agent_and_compaction_events() {
        let mut s = state();
        let mut host = Watcher::default();
        let first = host.message(
            &mut s,
            AgentId::Main,
            AgentMessage::wire(Message::User(UserMessage::text("a long story"))),
        );
        apply(&mut s, &mut host, response(text_partial("and its answer")));

        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Main,
                assignment_pending: false,
            },
        );
        assert!(host.lifecycle().is_running(AgentId::Main));
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Main,
                assignment_pending: false,
                waiting: false,
            },
        );
        assert!(!host.lifecycle().is_running(AgentId::Main));

        apply(
            &mut s,
            &mut host,
            AgentEvent::CompactionStart {
                agent_id: AgentId::Main,
            },
        );
        assert!(host.lifecycle().is_compacting(AgentId::Main));
        assert_eq!(s.compaction_phase(AgentId::Main), None, "starting phase");

        apply(
            &mut s,
            &mut host,
            AgentEvent::CompactionProgress {
                agent_id: AgentId::Main,
                phase: CompactionPhase::Saving,
            },
        );
        assert_eq!(
            s.compaction_phase(AgentId::Main),
            Some(CompactionPhase::Saving),
        );

        let checkpoint = compact(&mut s, &mut host, &first, "did stuff", 1_200, 900);
        assert!(!host.lifecycle().is_compacting(AgentId::Main));
        assert_eq!(s.compaction_phase(AgentId::Main), None);
        let row = compaction_row(&s);
        assert_eq!(row.tokens_before, 1_200);
        assert_eq!(row.summary, "did stuff");
        let usage = usage_rows(&s, AgentId::Main);
        let last = usage.last().expect("the checkpoint's usage row");
        assert_eq!(last.source_entry.as_deref(), Some(checkpoint.id.as_str()));
        assert_eq!(last.usage.turn_input, 900);
        // The summarizer's prompt is spend, not the model's retained context.
        assert_eq!(row.tokens_after, Some(300), "the stored estimate");
        assert_eq!(
            s.footers().context_usage(AgentId::Main).tokens,
            row.tokens_after
        );
    }

    /// The main agent's context is compacted from the entry `first_kept`
    /// on: the checkpoint is stored, with `spent` input tokens of the
    /// summarizer and a quarter of `tokens_before` as what it leaves, and
    /// the client is sent the commit.
    fn compact(
        state: &mut ChatState,
        host: &mut Watcher,
        first_kept: &aj_session::EntryRef,
        summary: &str,
        tokens_before: u64,
        spent: u64,
    ) -> aj_session::EntryRef {
        let usage = Usage {
            input: spent,
            ..Usage::default()
        };
        let checkpoint = host.log().append_compaction(
            AgentId::Main,
            summary.to_string(),
            first_kept.id.clone(),
            Vec::new(),
            tokens_before,
            Some(tokens_before / 4),
            None,
            usage,
        );
        let checkpoint = checkpoint.expect("store the checkpoint");
        let _ = host.deliver(state);
        checkpoint
    }

    /// The one compaction row of the main agent's transcript.
    fn compaction_row(state: &ChatState) -> &crate::chat::model::CompactionEntry {
        let rows = entries(state, AgentId::Main).iter();
        let mut rows = rows.filter_map(|row| match &row.kind {
            EntryKind::Compaction(row) => Some(row),
            _ => None,
        });
        let row = rows.next().expect("a compaction row");
        assert!(rows.next().is_none(), "one compaction row");
        row
    }

    #[test]
    fn a_failed_compaction_and_a_cancelled_one_show_notices() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(&mut s, &mut host, prompt("a long story"));
        let failed = LogEntryKind::CompactionFailed {
            reason: aj_agent::events::CompactionReason::Manual,
            tokens_before: 1_200,
            error: "summarizer failed".into(),
        };
        apply(&mut s, &mut host, Sent::Entry(AgentId::Main, failed));
        apply(
            &mut s,
            &mut host,
            AgentEvent::CompactionEnd {
                agent_id: AgentId::Main,
            },
        );
        assert_eq!(
            notices(&s, AgentId::Main),
            vec![
                (
                    NoticeLevel::Warning,
                    "Compaction failed: summarizer failed".to_string()
                ),
                (NoticeLevel::Info, "Compaction canceled.".to_string()),
            ]
        );
    }

    #[test]
    fn stream_retry_appends_warning_with_cadence_line() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            AgentEvent::StreamRetry {
                agent_id: AgentId::Main,
                attempt: 3,
                delay: Duration::from_millis(250),
                error: "overloaded".into(),
            },
        );
        match &entries(&s, AgentId::Main)[0].kind {
            EntryKind::Notice(n) => {
                assert_eq!(n.level, NoticeLevel::Warning);
                assert_eq!(n.text, "Retrying inference (attempt 3, in 250ms)…");
            }
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    #[test]
    fn notice_warning_error_append_leveled_rows() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: "info".into(),
            },
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::Warning {
                agent_id: AgentId::Main,
                text: "warn".into(),
            },
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::Error {
                agent_id: AgentId::Main,
                text: "err".into(),
            },
        );
        let levels: Vec<NoticeLevel> = entries(&s, AgentId::Main)
            .iter()
            .map(|e| match &e.kind {
                EntryKind::Notice(n) => n.level,
                other => panic!("unexpected kind: {other:?}"),
            })
            .collect();
        assert_eq!(
            levels,
            vec![NoticeLevel::Info, NoticeLevel::Warning, NoticeLevel::Error],
        );
    }

    #[test]
    fn a_response_s_usage_appends_a_structured_row_and_folds_into_the_footer() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            response(response_using("answer", [1_000, 999, 50, 200])),
        );
        let rows = usage_rows(&s, AgentId::Main);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent_id, AgentId::Main);
        assert_eq!(
            rows[0].line(),
            "Token Usage - Input: 0+1000 | Output: 0+999 | Cache Creation: 0+50 | Cache Read: 0+200",
        );
        // Occupancy numerator: turn_input + cache_read + cache_write.
        assert_eq!(s.footers().context_usage(AgentId::Main).tokens, Some(1_250),);
    }

    #[test]
    fn sub_agent_capacity_comes_from_its_snapshot_even_for_the_main_model() {
        let mut s = state();
        let mut host = Watcher::default();
        for (n, capacity) in [(1, 400_000), (2, 0)] {
            let mut settings = sub_settings("anthropic", "claude-main");
            settings.context_window = capacity;
            spawn(&mut s, &mut host, n, settings);
            assert_eq!(
                s.footers().context_usage(AgentId::Sub(n)).context_window,
                capacity
            );
        }
    }

    #[test]
    fn queue_update_pings_redraw_and_turn_events_do_not() {
        let mut s = state();
        let mut host = Watcher::default();
        let redraw = host.announce(
            &mut s,
            AgentEvent::QueueUpdate {
                agent_id: AgentId::Main,
                steering: Vec::new(),
                follow_up: Vec::new(),
            },
        );
        assert!(redraw.0, "QueueUpdate is a redraw ping");
        assert!(entries(&s, AgentId::Main).is_empty(), "no entry appended");

        let redraw = host.announce(
            &mut s,
            AgentEvent::RoundStart {
                agent_id: AgentId::Main,
            },
        );
        assert!(!redraw.0, "RoundStart is bookkeeping only");
    }

    /// End-to-end: drive a real scripted agent and give a client what its
    /// session's stream carried, so the model is exercised against the
    /// entries the agent stores and the exact event shapes it announces
    /// (including the accumulator-built `partial` snapshots).
    #[tokio::test]
    async fn a_client_that_watched_a_scripted_turn_shows_the_prompt_and_one_finalized_response() {
        use crate::test_support::finalized_text_message;

        let dir = TempDir::new().expect("tempdir");
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let run_config = scripted_run_config(vec![finalized_text_message("hello from scripted")]);
        let (mut agent, _log, _journal, mut stream) =
            crate::test_support::build_tagged_test_agent(&persistence, &run_config);
        agent
            .prompt("hi".into(), CancellationToken::new())
            .await
            .expect("scripted turn");
        let items = std::iter::from_fn(|| stream.try_recv().ok());
        let watched = View::watching(items);
        let s = &watched.chat;

        assert!(
            !watched.client.lifecycle().is_running(AgentId::Main),
            "turn settled idle"
        );
        let rows = entries(s, AgentId::Main);
        let user = rows
            .iter()
            .find_map(|e| match &e.kind {
                EntryKind::User(u) => Some(u),
                _ => None,
            })
            .expect("a user entry");
        assert_eq!(user.joined_text(), "hi");
        let assistants: Vec<&AssistantEntry> = rows
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Assistant(a) => Some(a),
                _ => None,
            })
            .collect();
        assert_eq!(assistants.len(), 1, "one assistant entry for one turn");
        assert!(assistants[0].finalized);
        match &assistants[0].message.content[..] {
            [AssistantContent::Text(t)] => assert_eq!(t.text, "hello from scripted"),
            other => panic!("expected one text block, got {other:?}"),
        }
    }

    // ---- One cell per call, one box per run ------------------------------
    //
    // A live event and an entry both speak of a tool call, a sub-agent's
    // run or a task, and a live event can be given more than once: one
    // that was queued behind an attach block is sent after it. Each finds
    // its cell, box or task by its key and leaves one. The canonical form
    // is the oracle: it is what the equivalence harness compares.

    fn canon(state: &ChatState, host: &Watcher) -> CanonicalState {
        CanonicalState::of(state, host.client())
    }

    /// The single tool cell in `id`'s transcript.
    fn only_tool(state: &ChatState, id: AgentId) -> &ToolEntry {
        let tools: Vec<&ToolEntry> = entries(state, id)
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Tool(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 1, "expected exactly one tool cell");
        tools[0]
    }

    #[test]
    fn a_tool_start_given_again_updates_the_cell_in_place() {
        let mut s = state();
        let mut host = Watcher::default();
        let start = tool_start(AgentId::Main, "c1", "bash");
        apply(&mut s, &mut host, start.clone());
        let before = canon(&s, &host);

        apply(&mut s, &mut host, start);

        assert_eq!(canon(&s, &host), before, "re-applied start changed state");
        let cell = only_tool(&s, AgentId::Main);
        assert_eq!(cell.call_id, "c1");
        assert_eq!(
            cell.status,
            ToolStatus::Running,
            "the cell the index names is the one that is still running",
        );
        assert_no_dangling(&s);
    }

    #[test]
    fn a_run_a_later_turn_opens_again_reuses_its_box_and_keeps_its_footer() {
        // A re-attach to a host that does not run the sub-agent leaves its
        // run, which has no end entry, closed. The sub-agent's next turn
        // opens the run again, from the task, run mode and settings its
        // spawn recorded. The box and the footer it seeded have to
        // survive that.
        let mut s = state();
        let mut host = Watcher::default();
        let mut settings = sub_settings("openai", "gpt-sub");
        settings.context_window = 400_000;
        spawn(&mut s, &mut host, 1, settings);
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
            },
        );
        let working = response_using("working on it", [1_000, 10, 0, 0]);
        let working = AgentMessage::wire(Message::Assistant(working));
        apply(&mut s, &mut host, message(AgentId::Sub(1), working));
        reattach(&mut s, &mut host, HostState::default());
        assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Done);
        let box_id = s.sub_boxes.get(&1).copied().expect("sub box recorded");
        let rows = entries(&s, AgentId::Main).len();

        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
            },
        );
        let again = AgentMessage::wire(Message::User(UserMessage::text("go on")));
        apply(&mut s, &mut host, message(AgentId::Sub(1), again));

        assert_eq!(sub_box(&s, 1).status, SubAgentStatus::Running);
        assert_eq!(
            s.sub_boxes.get(&1).copied(),
            Some(box_id),
            "the box is reused, not re-appended",
        );
        assert_eq!(entries(&s, AgentId::Main).len(), rows);
        assert_eq!(
            s.footers().model_line(AgentId::Sub(1)).as_deref(),
            Some("gpt-sub off"),
            "the sub keeps its model line",
        );
        assert_eq!(
            s.footers().context_usage(AgentId::Sub(1)),
            crate::footer::ContextUsage {
                tokens: Some(1_000),
                context_window: 400_000,
            },
            "and its occupancy accounting",
        );
        assert_no_dangling(&s);
    }

    /// Give a message an id a test can name. Its entry takes it.
    fn with_id(sent: Sent, id: &str) -> Sent {
        let Sent::Entry(agent_id, LogEntryKind::Message { mut message }) = sent else {
            panic!("with_id expects a message");
        };
        message.set_id(id.to_string());
        Sent::message(agent_id, message)
    }

    fn notices(state: &ChatState, id: AgentId) -> Vec<(NoticeLevel, String)> {
        entries(state, id)
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Notice(n) => Some((n.level, n.text.clone())),
                _ => None,
            })
            .collect()
    }

    fn usage_rows(state: &ChatState, id: AgentId) -> Vec<&RoundUsageEntry> {
        entries(state, id)
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::RoundUsage(u) => Some(u),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_tool_start_given_again_does_not_unfinish_a_done_cell() {
        // A start that was queued behind an attach block is sent after
        // the block, which may carry the call's result. The start
        // refreshes tool and args only.
        let mut s = state();
        let mut host = Watcher::default();
        let args = serde_json::json!({"command": "ls"});
        let start = tool_start_with_args(AgentId::Main, "c1", "bash", args.clone());
        let call = Sent::calls(AgentId::Main, &[("c1", "bash", args)]);
        apply(&mut s, &mut host, call);
        apply(&mut s, &mut host, start.clone());
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "c1",
                "bash",
                bash_task_details("the result", None),
            ),
        );
        let before = canon(&s, &host);

        apply(&mut s, &mut host, start);

        assert_eq!(canon(&s, &host), before, "the start alone changed state");
        let cell = only_tool(&s, AgentId::Main);
        assert_eq!(
            cell.status,
            ToolStatus::Done { is_error: false },
            "a re-served start must not un-finish the call",
        );
        assert!(cell.details.is_some(), "and must not drop its result");
    }

    #[test]
    fn a_tool_use_only_turn_has_one_usage_row() {
        // The message renders no row. Its usage row names the message's
        // entry all the same.
        let mut s = state();
        let mut host = Watcher::default();
        let mut tools_only = response_using("", [100, 10, 0, 0]);
        tools_only.content = vec![AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "c1".into(),
            name: "get_goal".into(),
            arguments: serde_json::json!({}),
        })];
        tools_only.stop_reason = StopReason::ToolUse;
        apply(&mut s, &mut host, with_id(response(tools_only), "m-tools"));
        assert_eq!(
            count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::Assistant(_))),
            0,
            "the message renders no row",
        );

        let rows = usage_rows(&s, AgentId::Main);
        assert_eq!(rows.len(), 1, "one usage row for one message");
        assert_eq!(rows[0].source_entry.as_deref(), Some("m-tools"));
        assert_eq!(rows[0].usage.turn_input, 100);
    }

    #[test]
    fn a_late_tool_update_cannot_repaint_a_concluded_cell() {
        // A cumulative snapshot is lossy, so correctness never depends on
        // one. One that arrives after the call's authoritative result must
        // therefore be dropped, not painted.
        let mut s = state();
        let mut host = Watcher::default();
        let authoritative = ToolDetails::Text {
            summary: "get_goal".into(),
            body: "AUTHORITATIVE RESULT".into(),
        };
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Main, &[("c1", "get_goal")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Main, "c1", "get_goal"),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(AgentId::Main, "c1", "get_goal", authoritative.clone()),
        );
        let before = canon(&s, &host);

        let redraw = host.announce(
            &mut s,
            tool_update(
                AgentId::Main,
                "c1",
                "get_goal",
                ToolDetails::Text {
                    summary: "get_goal".into(),
                    body: "stale partial".into(),
                },
            ),
        );

        assert!(!redraw.0, "a dropped snapshot is not a redraw");
        assert_eq!(canon(&s, &host), before, "the stale snapshot landed");
        let cell = only_tool(&s, AgentId::Main);
        assert_eq!(cell.status, ToolStatus::Done { is_error: false });
        assert_eq!(
            cell.details
                .as_ref()
                .map(|d| serde_json::to_value(d).unwrap()),
            Some(serde_json::to_value(&authoritative).unwrap()),
            "the result stands",
        );
    }

    #[test]
    fn a_background_launch_s_start_given_again_keeps_the_task_s_badge_and_status() {
        // A background launch's cell is `Done` the moment the spawn
        // returns, and its badge then follows the task. The launch's
        // start given again must not take the badge off or reopen the
        // task.
        let mut s = state();
        let mut host = Watcher::default();
        let launch = tool_result(AgentId::Main, "c1", "bash", bash_task_details("", Some(1)));
        apply(&mut s, &mut host, calls(AgentId::Main, &[("c1", "bash")]));
        apply(&mut s, &mut host, tool_start(AgentId::Main, "c1", "bash"));
        apply(&mut s, &mut host, launch);
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                kind: TaskKind::Bash {
                    command: "sleep 5".into(),
                },
                label: "sleep 5".into(),
            },
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                status: TaskStatus::Exited(Some(3)),
                label: "sleep 5".into(),
            },
        );

        apply(&mut s, &mut host, tool_start(AgentId::Main, "c1", "bash"));

        let cell = only_tool(&s, AgentId::Main);
        assert_eq!(cell.task, Some(1), "the badge survives");
        assert!(matches!(
            cell.details,
            Some(ToolDetails::Bash {
                task_id: Some(1),
                ..
            })
        ));
        assert_eq!(s.tasks()[&1].status, TaskStatus::Exited(Some(3)));
    }

    #[test]
    fn a_background_launch_s_wire_content_lands_whichever_order_task_start_arrives_in() {
        // The launching tool's driver races its own return, so `TaskStart`
        // lands on either side of the launch's result. The structured body
        // is contested (the task's snapshots own it) but the wire content
        // is not, so the cell must read the same either way.
        let launch = Sent::tool_result(
            AgentId::Main,
            "c1",
            "bash",
            &bash_task_details("", Some(1)),
            vec![UserContent::text("Started background task #1")],
            false,
        );
        let start = Sent::Event(AgentEvent::TaskStart {
            agent_id: AgentId::Main,
            task_id: 1,
            call_id: "c1".into(),
            kind: TaskKind::Bash {
                command: "sleep 5".into(),
            },
            label: "sleep 5".into(),
        });

        let content_of = |events: Vec<Sent>| {
            let mut s = state();
            let mut host = Watcher::default();
            apply(&mut s, &mut host, calls(AgentId::Main, &[("c1", "bash")]));
            apply(&mut s, &mut host, tool_start(AgentId::Main, "c1", "bash"));
            for event in events {
                apply(&mut s, &mut host, event);
            }
            joined_user_text(&only_tool(&s, AgentId::Main).content)
        };

        assert_eq!(
            content_of(vec![start.clone(), launch.clone()]),
            content_of(vec![launch, start]),
        );
    }

    #[test]
    fn a_task_start_cannot_paint_another_agents_cell_with_the_same_call_id() {
        // Call ids are unique per provider run, not per session, so two
        // agents can hold the same one, and an `EntryId` is a per
        // transcript counter, so the same id names an unrelated entry in
        // another transcript. A task's launch cell therefore has to be
        // resolved in the owner's own transcript.
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        // The sub's own first row, so its "dup" cell lands on the same
        // entry id as Main's unrelated `read_file` cell below.
        apply(&mut s, &mut host, sub_response(1, "on it"));
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Sub(1), &[("dup", "bash")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Sub(1), "dup", "bash"),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Sub(1),
                "dup",
                "bash",
                bash_task_details("", Some(1)),
            ),
        );
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Main, &[("c-read", "read_file")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Main, "c-read", "read_file"),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "c-read",
                "read_file",
                ToolDetails::Text {
                    summary: "read_file".into(),
                    body: "file contents".into(),
                },
            ),
        );
        // The hazard only exists while the two ids collide, so the setup
        // asserts that it does.
        let sub_cell = s
            .render
            .get(&AgentId::Sub(1))
            .and_then(|r| r.tool_index.get("dup").copied())
            .expect("the sub's launch cell");
        let main_read = s
            .render
            .get(&AgentId::Main)
            .and_then(|r| r.tool_index.get("c-read").copied())
            .expect("main's read cell");
        assert_eq!(
            sub_cell, main_read,
            "the two transcripts really do share this entry id",
        );

        // Main launches nothing under "dup", so its task resolves no cell.
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "dup".into(),
                kind: TaskKind::Bash {
                    command: "sleep 5".into(),
                },
                label: "sleep 5".into(),
            },
        );

        let main_cell = only_tool(&s, AgentId::Main);
        assert_eq!(main_cell.tool, "read_file");
        assert_eq!(main_cell.task, None, "the unrelated cell keeps no badge");
        match main_cell.details.as_ref().expect("details") {
            ToolDetails::Text { body, .. } => assert_eq!(body, "file contents"),
            other => panic!("expected text details, got {other:?}"),
        }
    }

    #[test]
    fn a_task_start_given_again_does_not_resurrect_a_finished_task() {
        let mut s = state();
        let mut host = Watcher::default();
        let start = AgentEvent::TaskStart {
            agent_id: AgentId::Main,
            task_id: 1,
            call_id: "c1".into(),
            kind: TaskKind::Bash {
                command: "sleep 5".into(),
            },
            label: "sleep 5".into(),
        };
        apply(&mut s, &mut host, start.clone());
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskEnd {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c1".into(),
                status: TaskStatus::Exited(Some(0)),
                label: "sleep 5".into(),
            },
        );
        let (started_at, finished_at) = {
            let info = s.tasks().get(&1).expect("tracked task");
            (info.started_at, info.finished_at)
        };

        apply(&mut s, &mut host, start);

        let info = s.tasks().get(&1).expect("tracked task");
        assert_eq!(
            info.status,
            TaskStatus::Exited(Some(0)),
            "a re-applied start must not un-finish the task",
        );
        assert_eq!(info.finished_at, finished_at, "nor unfreeze its runtime");
        assert_eq!(info.started_at, started_at, "nor restart its clock");
    }

    #[test]
    fn a_redelivered_agent_bracket_does_not_rewrite_a_terminal_sub_conclusion() {
        // `AgentStart(Sub n)` re-opens a box for a continuation re-run,
        // which is a `Done` box. Re-opening a failed one would let the
        // paired `AgentEnd` conclude it `Done` and lose the failure.
        for (conclusion, expected) in [
            (SubAgentConclusion::Failed, SubAgentStatus::Failed),
            (SubAgentConclusion::Truncated, SubAgentStatus::Truncated),
        ] {
            let mut s = state();
            let mut host = Watcher::default();
            spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentStart {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                },
            );
            apply(&mut s, &mut host, sub_end(1, "it broke", conclusion));
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentEnd {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                    waiting: false,
                },
            );
            let before = canon(&s, &host);

            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentStart {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                },
            );
            apply(
                &mut s,
                &mut host,
                AgentEvent::AgentEnd {
                    agent_id: AgentId::Sub(1),
                    assignment_pending: false,
                    waiting: false,
                },
            );

            let b = s.sub_box_mut(1).expect("the box");
            assert_eq!(b.status, expected, "a terminal conclusion is terminal");
            assert_eq!(b.report.as_deref(), Some("it broke"));
            assert!(b.finished_at.is_some(), "and stays frozen");
            assert_eq!(
                canon(&s, &host),
                before,
                "the re-delivered bracket changed state",
            );
        }
    }

    #[test]
    fn an_empty_call_id_does_not_collapse_tool_cells() {
        // The OpenAI adapter builds a `ToolCall` with an empty id and
        // fills it only when the wire delta carries one. The index now
        // outlives the turn, so keying on an empty id would make every
        // id-less call in the session share one cell. The bracket of one
        // such call still has to correlate, which it does through the
        // cell that is still running.
        let mut s = state();
        let mut host = Watcher::default();
        for tool in ["bash", "read_file"] {
            apply(&mut s, &mut host, calls(AgentId::Main, &[("", tool)]));
            apply(&mut s, &mut host, tool_start(AgentId::Main, "", tool));
            apply(
                &mut s,
                &mut host,
                tool_result(
                    AgentId::Main,
                    "",
                    tool,
                    ToolDetails::Text {
                        summary: tool.into(),
                        body: format!("{tool} output"),
                    },
                ),
            );
        }

        let cells: Vec<&ToolEntry> = entries(&s, AgentId::Main)
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Tool(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(cells.len(), 2, "one cell per call");
        assert_eq!(cells[0].tool, "bash");
        assert_eq!(cells[1].tool, "read_file");
        assert!(
            s.render
                .get(&AgentId::Main)
                .is_none_or(|r| r.tool_index.is_empty()),
            "an id with no identity is not indexed",
        );
        assert_no_dangling(&s);
    }

    #[test]
    fn a_checkpoint_s_spend_is_not_the_footer_s_occupancy_and_a_later_response_s_usage_is() {
        let mut s = state();
        let mut host = Watcher::default();
        let first = host.message(
            &mut s,
            AgentId::Main,
            AgentMessage::wire(Message::User(UserMessage::text("a long story"))),
        );
        apply(
            &mut s,
            &mut host,
            response(response_using("its answer", [100, 0, 0, 0])),
        );
        assert_eq!(s.footers().context_usage(AgentId::Main).tokens, Some(100));

        compact(&mut s, &mut host, &first, "summary", 100, 900);
        let kept = compaction_row(&s).tokens_after;
        assert_eq!(kept, Some(25), "the stored estimate, not the spend");
        assert_eq!(
            s.footers().context_usage(AgentId::Main),
            crate::footer::ContextUsage {
                tokens: kept,
                context_window: 200_000,
            }
        );

        apply(
            &mut s,
            &mut host,
            response(response_using("more", [400, 0, 0, 0])),
        );
        assert_eq!(
            s.footers().context_usage(AgentId::Main).tokens,
            Some(400),
            "a later assistant-origin update still replaces occupancy"
        );
    }

    #[test]
    fn a_settings_entry_shows_one_row_and_an_announced_notice_appends() {
        let mut s = state();
        let mut host = Watcher::default();
        let notice = |text: &str| AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: text.to_string(),
        };
        apply(&mut s, &mut host, prompt("hello"));
        let change = LogEntryKind::ModelChange {
            provider: "openai".into(),
            model_id: "gpt-5".into(),
            context_window: 0,
        };
        // The entry shows the change, as it does for a client that
        // attaches later. Nothing is announced beside it.
        host.store(&mut s, AgentId::Main, change);
        assert_eq!(
            notices(&s, AgentId::Main),
            vec![(NoticeLevel::Info, "Model set to openai/gpt-5.".to_string())],
            "one row per settings entry",
        );

        // A notice names no entry and appends: each one is a distinct
        // line.
        apply(&mut s, &mut host, notice("Restored settings."));
        apply(&mut s, &mut host, notice("Restored settings."));
        assert_eq!(notices(&s, AgentId::Main).len(), 3);
    }

    /// What a session that is not stored shows of itself is state: the
    /// context notice, from the `state` frame of a draft. A client that
    /// watched the draft and one that attaches to it show the same one
    /// row. When the session is stored its `Context` entry takes that
    /// row, so the notice stays where it was and shows once, and a client
    /// that attaches then shows it from the entry.
    #[test]
    fn a_draft_s_context_shows_once_as_state_and_then_as_its_entry() {
        let mut s = state();
        let mut host = Watcher::default();
        let context = aj_session::SessionContext {
            system_prompt: None,
            files: Vec::new(),
            skills: Vec::new(),
        };
        let text = context.notice();
        let entry = LogEntryKind::Context { context };
        host.log().set_system_prompt("p".into()).expect("a prompt");
        let drafted = host.log().append(AgentId::Main, entry).expect("drafted");
        assert!(!drafted.is_stored(), "the entry joined a draft");
        let row = |text: &str| (NoticeLevel::Info, text.to_string());

        host.attach_now(&mut s, &HostState::default());
        assert_eq!(notices(&s, AgentId::Main), vec![row(&text)]);
        // Every `state` of the draft carries it, and it stays one row.
        host.host_says(&mut s, HostState::default());
        reattach(&mut s, &mut host, HostState::default());
        assert_eq!(notices(&s, AgentId::Main), vec![row(&text)]);
        let late = View::attaching(host.log());
        assert_eq!(notices(&late.chat, AgentId::Main), vec![row(&text)]);

        // The confirmation of a change this client made on the draft: a
        // notice of its own, from the command's answer.
        let confirmation = "Thinking effort set to low.";
        host.raise(
            &mut s,
            AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: confirmation.to_string(),
            },
        );

        // The first prompt stores the session.
        apply(&mut s, &mut host, prompt("hello"));
        assert_eq!(
            notices(&s, AgentId::Main),
            vec![row(&text), row(confirmation)],
            "the entry took the row the draft's notice had",
        );
        let late = View::attaching(host.log());
        assert_eq!(notices(&late.chat, AgentId::Main), vec![row(&text)]);
        assert_no_dangling(&s);
    }

    // ---- A re-attach into the same epoch ---------------------------------
    //
    // The client lost its connection and attaches again. The block carries
    // the entries after its position, so what it painted of what was in
    // flight goes first, and what entries showed stays.

    #[test]
    fn a_reattach_drops_the_streaming_row_and_keeps_finalized_ones() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "first".into(),
                partial: text_partial("first"),
            }),
        );
        apply(&mut s, &mut host, response(text_partial("first")));
        // A second turn is mid-stream when the connection drops.
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "half".into(),
                partial: text_partial("half"),
            }),
        );
        assert_eq!(
            count_kind(&s, AgentId::Main, |k| matches!(k, EntryKind::Assistant(_))),
            2,
        );

        let working = HostState {
            working: true,
            ..HostState::default()
        };
        reattach(&mut s, &mut host, working);

        let assistants: Vec<&AssistantEntry> = entries(&s, AgentId::Main)
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Assistant(a) => Some(a),
                _ => None,
            })
            .collect();
        assert_eq!(assistants.len(), 1, "only the finalized row survives");
        assert_eq!(assistant_text(&entries(&s, AgentId::Main)[0]), "first");
        assert_eq!(
            s.render
                .get(&AgentId::Main)
                .and_then(|r| r.current_assistant),
            None,
        );
        assert_no_dangling(&s);
    }

    #[test]
    fn a_reattach_keeps_a_running_tool_cell_and_clears_only_its_partial_result() {
        // A tool that has not finished has no result entry, so dropping
        // its cell would lose the sight of the call until its result is
        // stored. Only the partial result the lossy `ToolExecutionUpdate`
        // painted goes.
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Main, &[("c-done", "bash")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Main, "c-done", "bash"),
        );
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "c-done",
                "bash",
                bash_task_details("finished", None),
            ),
        );
        let args = serde_json::json!({"command": "sleep 5"});
        let call = Sent::calls(AgentId::Main, &[("c-running", "bash", args.clone())]);
        apply(&mut s, &mut host, call);
        apply(
            &mut s,
            &mut host,
            tool_start_with_args(AgentId::Main, "c-running", "bash", args),
        );
        apply(
            &mut s,
            &mut host,
            tool_update(
                AgentId::Main,
                "c-running",
                "bash",
                bash_task_details("half way there\n", None),
            ),
        );

        let working = HostState {
            working: true,
            ..HostState::default()
        };
        reattach(&mut s, &mut host, working);

        let cells: Vec<&ToolEntry> = entries(&s, AgentId::Main)
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Tool(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(cells.len(), 2, "both cells survive");
        assert_eq!(cells[1].call_id, "c-running");
        assert_eq!(cells[1].status, ToolStatus::Running);
        assert_eq!(
            cells[1].args,
            serde_json::json!({"command": "sleep 5"}),
            "the running call keeps its arguments",
        );
        assert!(
            cells[1].details.is_none(),
            "and loses the partial result a snapshot painted",
        );
        let render = s.render.get(&AgentId::Main).expect("main render");
        assert!(
            render.tool_index.contains_key("c-running"),
            "the surviving cell keeps its index entry",
        );
        assert!(render.tool_index.contains_key("c-done"));
        assert_no_dangling(&s);

        // The call's result is stored, and finishes the cell that was kept.
        apply(
            &mut s,
            &mut host,
            tool_result(
                AgentId::Main,
                "c-running",
                "bash",
                bash_task_details("late result", None),
            ),
        );
        let rebuilt: Vec<&ToolEntry> = entries(&s, AgentId::Main)
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Tool(t) if t.call_id == "c-running" => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(rebuilt.len(), 1, "exactly one cell for the call");
        assert_eq!(rebuilt[0].status, ToolStatus::Done { is_error: false });
        assert_eq!(
            rebuilt[0].args,
            serde_json::json!({"command": "sleep 5"}),
            "still with its arguments",
        );
        assert_no_dangling(&s);
    }

    #[test]
    fn a_reattach_clears_a_running_sub_box_s_activity_and_keeps_it_running() {
        let mut s = state();
        let mut host = Watcher::default();
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        apply(
            &mut s,
            &mut host,
            AgentEvent::AgentStart {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
            },
        );
        apply(&mut s, &mut host, sub_response(1, "still going"));
        assert_eq!(
            sub_box(&s, 1).latest_activity.as_deref(),
            Some("still going")
        );
        let sub_entries = entries(&s, AgentId::Sub(1)).len();
        assert!(sub_entries > 0, "the sub built a transcript");

        // The host still runs the sub-agent, and says so.
        let running = HostState {
            working: true,
            sub_agents: aj_wire::LiveSubAgents {
                running: vec![1],
                assigned: vec![1],
            },
            ..HostState::default()
        };
        reattach(&mut s, &mut host, running);

        let b = sub_box(&s, 1);
        assert_eq!(b.status, SubAgentStatus::Running, "the host concludes it");
        assert_eq!(b.latest_activity, None, "transient detail is dropped");
        assert_eq!(b.report.as_deref(), Some("still going"), "the report stays");
        assert_eq!(
            entries(&s, AgentId::Sub(1)).len(),
            sub_entries,
            "the child transcript is untouched",
        );
        assert!(
            host.lifecycle().is_running(AgentId::Sub(1)),
            "the sub-agent the host runs stays in the running set",
        );
        assert_no_dangling(&s);
    }

    #[test]
    fn a_reattach_keeps_a_usage_row() {
        // A usage row is its entry's, not a partial: a re-attach is not
        // given the entry again, so the row has to stay.
        let mut s = state();
        let mut host = Watcher::default();
        let answer = response(response_using("answer", [100, 10, 0, 0]));
        apply(&mut s, &mut host, with_id(answer, "m-answer"));

        reattach(&mut s, &mut host, HostState::default());

        let rows = usage_rows(&s, AgentId::Main);
        assert_eq!(rows.len(), 1, "one usage row for one message");
        assert_eq!(rows[0].source_entry.as_deref(), Some("m-answer"));
        assert_eq!(rows[0].usage.turn_input, 100);
    }

    #[test]
    fn a_reattach_clears_the_compaction_indicator() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            AgentEvent::CompactionStart {
                agent_id: AgentId::Main,
            },
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::CompactionProgress {
                agent_id: AgentId::Main,
                phase: CompactionPhase::Saving,
            },
        );
        apply(
            &mut s,
            &mut host,
            AgentEvent::CompactionStart {
                agent_id: AgentId::Sub(1),
            },
        );

        reattach(&mut s, &mut host, HostState::default());

        assert_eq!(s.compaction_phase(AgentId::Main), None);
        assert!(!host.lifecycle().is_compacting(AgentId::Main));
        assert!(
            !host.lifecycle().is_compacting(AgentId::Sub(1)),
            "every agent's mark is cleared, not just the viewed one",
        );
        assert!(host.lifecycle().compacting_agents().is_empty());
    }

    #[test]
    fn a_reattach_leaves_no_dangling_entry_ids() {
        let mut s = state();
        let mut host = Watcher::default();
        // A finalized message, a sub-agent box, and a running bash cell a
        // background task routes through: every index that names an entry
        // has to still resolve afterwards.
        apply(&mut s, &mut host, prompt("run something"));
        spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
        apply(
            &mut s,
            &mut host,
            calls(AgentId::Main, &[("c-bash", "bash")]),
        );
        apply(
            &mut s,
            &mut host,
            tool_start(AgentId::Main, "c-bash", "bash"),
        );
        let kind = TaskKind::Bash {
            command: "sleep 5".into(),
        };
        apply(
            &mut s,
            &mut host,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "c-bash".into(),
                kind: kind.clone(),
                label: "sleep 5".into(),
            },
        );
        // A second response is mid-stream when the connection drops, so
        // the re-attach has an entry to actually drop.
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "half".into(),
                partial: text_partial("half"),
            }),
        );
        let launch_cell = |s: &ChatState| {
            let cell = s.render.get(&AgentId::Main)?.tool_index.get("c-bash")?;
            Some((*cell, only_tool(s, AgentId::Main).task))
        };
        let cell = launch_cell(&s).expect("the launch cell");
        assert_eq!(cell.1, Some(1), "the cell carries the task's badge");
        let streaming = |s: &ChatState| {
            count_kind(
                s,
                AgentId::Main,
                |k| matches!(k, EntryKind::Assistant(a) if !a.finalized),
            )
        };
        assert_eq!(streaming(&s), 1);

        // The host still runs the task and the sub-agent, and says so.
        let task = aj_wire::TaskSummary {
            id: 1,
            owner: AgentId::Main,
            call_id: "c-bash".into(),
            kind,
            label: "sleep 5".into(),
            status: TaskStatus::Running,
            started_at: Default::default(),
        };
        let now = HostState {
            working: true,
            sub_agents: aj_wire::LiveSubAgents {
                running: vec![1],
                assigned: vec![1],
            },
            tasks: aj_wire::TaskTable { tasks: vec![task] },
            ..HostState::default()
        };
        reattach(&mut s, &mut host, now);

        assert_eq!(streaming(&s), 0, "the streaming row went");
        assert_eq!(
            launch_cell(&s),
            Some(cell),
            "the running launch cell, and its task badge, survive",
        );
        assert_no_dangling(&s);
    }

    /// The dangling check is only worth running if it can fail. Nothing
    /// a client does produces a dangling id (which is why a re-attach
    /// needs no index pruning), so the state is built by hand: an
    /// unfinalized assistant entry recorded in `tool_index`, which the
    /// re-attach then drops.
    #[test]
    fn the_dangling_check_fires_on_a_stale_index_entry() {
        let mut s = state();
        let mut host = Watcher::default();
        apply(
            &mut s,
            &mut host,
            message_update(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "half".into(),
                partial: text_partial("half"),
            }),
        );
        let streaming = s
            .render
            .get(&AgentId::Main)
            .and_then(|r| r.current_assistant)
            .expect("the streaming entry");
        s.render
            .entry(AgentId::Main)
            .or_default()
            .tool_index
            .insert("c-stale".to_string(), streaming);
        assert!(
            dangling_entry_ids(&s).is_empty(),
            "the index resolves before the entry goes"
        );

        reattach(&mut s, &mut host, HostState::default());

        assert_eq!(
            dangling_entry_ids(&s),
            vec!["tool_index[c-stale] for Main dangles".to_string()],
            "the checker names the stale index entry",
        );
    }

    // ---- The canonical form itself --------------------------------------

    #[test]
    fn canonical_form_ignores_instants_and_active_view() {
        // Both clients are given the same entries and events, so their
        // durable content matches while every wall-clock stamp differs.
        let given = vec![
            Sent::Event(AgentEvent::AgentStart {
                agent_id: AgentId::Sub(1),
                assignment_pending: false,
            }),
            sub_response(1, "done here"),
            sub_end(1, "done here", SubAgentConclusion::Completed),
            prompt("hello"),
            response(response_using("hi", [10, 1, 0, 0])),
        ];
        let watch = |given: Vec<Sent>| {
            let mut s = state();
            let mut host = Watcher::default();
            spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
            for sent in given {
                apply(&mut s, &mut host, sent);
            }
            (s, host)
        };
        let (first, first_host) = watch(given.clone());
        let (mut second, second_host) = watch(given);
        let started = |state: &ChatState| sub_box(state, 1).started_at;
        second.sub_box_mut(1).expect("box").started_at = started(&first) - Duration::from_secs(1);
        assert_ne!(
            started(&first),
            started(&second),
            "the two clients really do carry different instants",
        );

        second.set_active_view(AgentId::Sub(1));

        assert_eq!(canon(&first, &first_host), canon(&second, &second_host));
    }

    #[test]
    fn canonical_form_separates_states_that_differ_only_in_hidden_settings() {
        // The footer's model line renders model id plus thinking, so a
        // difference in provider, speed or verbosity would be invisible to
        // an oracle built on that string. The wire's `state` frame carries
        // all four, and a mid-session joiner learns its settings from that
        // frame alone, so the oracle carries the snapshot.
        let life = AgentLifecycle::default();
        let reference = CanonicalState::of_reduced(&state(), &life);
        let mutations: [fn(&mut AgentSettings); 3] = [
            |s| s.provider = "openai".into(),
            |s| s.speed = "fast".into(),
            |s| s.verbosity = "high".into(),
        ];
        for mutate in mutations {
            let mut settings = main_settings();
            mutate(&mut settings);
            let variant = ChatState::new(settings.clone());
            assert_ne!(
                CanonicalState::of_reduced(&variant, &life),
                reference,
                "{settings:?} reads as the same state",
            );
        }
    }

    #[test]
    fn canonical_form_separates_states_that_differ_in_covered_fields() {
        // One base, then one variant per covered field. Each has to read
        // as a different state, otherwise the oracle is blind to that
        // field.
        let base = || {
            let mut s = state();
            let mut host = Watcher::default();
            spawn(&mut s, &mut host, 1, sub_settings("scripted", "scripted"));
            apply(&mut s, &mut host, calls(AgentId::Main, &[("c1", "bash")]));
            apply(&mut s, &mut host, tool_start(AgentId::Main, "c1", "bash"));
            (s, host)
        };
        let (s, host) = base();
        let reference = canon(&s, &host);

        let (mut tool_done, mut tool_done_host) = base();
        apply(
            &mut tool_done,
            &mut tool_done_host,
            tool_result(AgentId::Main, "c1", "bash", bash_task_details("out", None)),
        );
        assert_ne!(
            canon(&tool_done, &tool_done_host),
            reference,
            "tool status is covered",
        );

        let (mut concluded, mut concluded_host) = base();
        apply(
            &mut concluded,
            &mut concluded_host,
            sub_end(1, "failed hard", SubAgentConclusion::Failed),
        );
        assert_ne!(
            canon(&concluded, &concluded_host),
            reference,
            "a sub-agent's conclusion is covered",
        );

        // The same response under the same id, reporting different usage.
        let used = |turn| {
            let (mut used, mut used_host) = base();
            let answer = response(response_using("answer", turn));
            apply(&mut used, &mut used_host, with_id(answer, "m-answer"));
            let rows = usage_rows(&used, AgentId::Main).len();
            (canon(&used, &used_host), rows)
        };
        let (used_some, rows) = used([10, 1, 0, 0]);
        assert_eq!(rows, usage_rows(&s, AgentId::Main).len() + 1);
        assert_ne!(used_some, reference, "a usage row is covered");
        let mut silent = text_partial("answer");
        silent.stop_reason = StopReason::Aborted;
        let (mut unused, mut unused_host) = base();
        apply(
            &mut unused,
            &mut unused_host,
            with_id(response(silent), "m-answer"),
        );
        assert_eq!(
            usage_rows(&unused, AgentId::Main).len(),
            usage_rows(&s, AgentId::Main).len(),
            "a response that was cut off reports none",
        );
        assert_ne!(
            used([20, 1, 0, 0]).0,
            used_some,
            "and so is what a usage row reports",
        );

        let (mut noticed, mut noticed_host) = base();
        apply(
            &mut noticed,
            &mut noticed_host,
            AgentEvent::Warning {
                agent_id: AgentId::Main,
                text: "heads up".into(),
            },
        );
        assert_ne!(
            canon(&noticed, &noticed_host),
            reference,
            "a notice is covered",
        );

        // The same text under different message ids reads as different
        // states: branch targets resolve through that id.
        let mut left = state();
        let mut left_host = Watcher::default();
        apply(&mut left, &mut left_host, prompt("hello"));
        let mut right = state();
        let mut right_host = Watcher::default();
        apply(&mut right, &mut right_host, prompt("hello"));
        assert_ne!(
            canon(&left, &left_host),
            canon(&right, &right_host),
            "a message id is covered",
        );
    }
}
