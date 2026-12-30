//! The chat model: transcripts of typed entries plus the bookkeeping
//! the reducer maintains around them.
//!
//! Everything here is backend-neutral data. Entries are keyed by a
//! stable [`EntryId`], never a container index. Ids are minted
//! monotonically and never reused, so a recorded id either names the
//! entry it was minted for or nothing at all ([`ChatState::quiesce`]
//! drops the unfinalized streaming entries).
//!
//! The entry a row is of is spelled `Option<String>` throughout: the id
//! of the log entry, or `None` for a row no entry stands behind. Nothing
//! here uses an empty string for "no entry", because several rows can
//! carry one and a key on it would alias them.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aj_agent::events::{AgentId, AgentSettings, CompactionPhase};
use aj_agent::goal::{Goal, GoalStatus};
use aj_agent::message::{TaskNotificationKind, TaskOutcome};
use aj_agent::tool::{TaskId, TaskKind, TaskStatus, ToolDetails};
use aj_agent::types::TokenUsage;
use aj_models::types::{AssistantMessage, UserContent};
use aj_wire::{AgentQueue, QueueState, TaskTable, WaitingNotifications};
use chrono::Utc;
use serde::Serialize;
use serde_json::Value;

use crate::footer::AgentFooters;
use crate::session::AgentLifecycle;

/// Opaque, per-transcript entry id, stable for the session.
///
/// Minted from a monotonically increasing counter, so ids within one
/// transcript are ordered by position. Cheap and future-proof
/// against any later reordering, and it reads clearly in the
/// bookkeeping maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntryId(u64);

/// One transcript row: a stable id plus the typed payload.
#[derive(Debug)]
pub struct Entry {
    pub id: EntryId,
    pub kind: EntryKind,
}

/// The typed payload of a transcript entry.
#[derive(Debug)]
pub enum EntryKind {
    User(UserEntry),
    Assistant(AssistantEntry),
    Tool(ToolEntry),
    SubAgent(SubAgentEntry),
    Compaction(CompactionEntry),
    Notice(NoticeEntry),
    RoundUsage(RoundUsageEntry),
    /// A background task's task notification (see
    /// [`TaskNotificationEntry`]). Distinct from [`EntryKind::Notice`],
    /// which is an unrelated transient UI notice (level + text).
    TaskNotification(TaskNotificationEntry),
}

/// A user message, from its entry.
#[derive(Debug)]
pub struct UserEntry {
    /// Id of the originating user `AgentMessage`, which is also its log
    /// entry id, used to anchor thread operations. `Some` for a row
    /// shown from an entry, which every stored message is.
    pub message_id: Option<String>,
    /// The authoritative wire content blocks.
    pub content: Vec<UserContent>,
    /// Recorded thread context carried by this message, absent on older hosts.
    pub recorded_settings: Option<aj_wire::RecordedSettings>,
}

impl UserEntry {
    /// The entry's text blocks joined with `\n`, so legacy multi-block
    /// user messages render as one blob. Image blocks are skipped.
    pub fn joined_text(&self) -> String {
        joined_user_text(&self.content)
    }
}

/// A background task's task notification, from its entry.
///
/// Carries the structured fields for rich rendering (an outcome-tinted
/// bubble). The [`Self::body`] is the pre-rendered notice text, the
/// same text projected to the model.
#[derive(Debug)]
pub struct TaskNotificationEntry {
    /// Id of the originating notice `AgentMessage`, which is also its
    /// log entry id.
    pub message_id: Option<String>,
    /// Command line (bash) or task description (agent).
    pub label: String,
    /// What kind of work ran.
    pub kind: TaskNotificationKind,
    /// Terminal outcome, which drives the bubble tint.
    pub outcome: TaskOutcome,
    /// Pre-rendered notice body (exit status + output tail, or the
    /// agent report).
    pub body: String,
}

/// Join a user message's text blocks with `\n`, skipping images.
pub(crate) fn joined_user_text(content: &[UserContent]) -> String {
    content
        .iter()
        .filter_map(|b| match b {
            UserContent::Text(t) => Some(t.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// An assistant message, streamed or from its entry.
#[derive(Debug)]
pub struct AssistantEntry {
    /// Id of the originating assistant `AgentMessage`, which is also its
    /// log entry id. `None` while the response is still streaming: only
    /// its entry has the id.
    pub message_id: Option<String>,
    /// The latest `AssistantMessage` snapshot. `MessageUpdate` carries
    /// a cumulative `partial: AssistantMessage`, so the reducer stores
    /// the snapshot rather than replaying deltas. Once the response's
    /// entry is shown this is the stored message.
    ///
    /// Redacted thinking needs no reducer-side transformation: the
    /// snapshot carries each `ThinkingContent` with its `redacted`
    /// flag, and the view formats the placeholder at draw time.
    pub message: AssistantMessage,
    pub finalized: bool,
}

/// Execution status of a tool cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ToolStatus {
    /// The call has no result: it runs, waits to run, or its turn ended
    /// without one. A client cannot tell these apart from entries, and
    /// the host answers a call that was left open when it settles the
    /// turn.
    Running,
    Done {
        is_error: bool,
    },
}

/// Provider IDs only identify calls within one agent and execution owner.
/// None denotes the current thread, including events before a draft binds.
pub(crate) type CallKey = (Option<aj_session::ThreadId>, String);

/// One tool call's transcript cell, from the message that makes the call
/// through its finalized result. A call has one cell, found by call id.
#[derive(Debug)]
pub struct ToolEntry {
    /// An inherited call cannot link to the current thread's task table.
    pub inherited_from: Option<aj_session::ThreadId>,
    /// `tool_use_id` correlating the streaming tool events.
    pub call_id: String,
    pub tool: String,
    /// The call's arguments. An empty object for a cell that was made
    /// for the call's result, which carries none.
    pub args: Value,
    pub status: ToolStatus,
    /// Structured payload: a cumulative partial while running, the
    /// final result once done. `None` until the first update or the
    /// result lands (a freshly started call has only `tool` + `args`).
    pub details: Option<ToolDetails>,
    /// Wire content blocks (for inline images). Shared, so a view that
    /// holds it bumps a refcount and copies no image bytes.
    pub content: Arc<[UserContent]>,
    /// Set when a background task attaches to this cell. The badge's
    /// terminal status comes from [`ChatState::tasks`] when tracked,
    /// or from the `ToolDetails::Bash` payload's `task_id` on a
    /// resumed cell with no task tracking.
    pub task: Option<TaskId>,
}

/// Assignment or independent continuation status of a sub-agent box.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum SubAgentStatus {
    /// The inherited transcript stops before any recorded end of this run.
    AtFork,
    /// An outstanding assignment or an independent continuation.
    Running,
    /// Finished cleanly.
    Done,
    /// Finished, but the final report hit the model's token cap and is
    /// partial (`SubAgentConclusion::Truncated`).
    Truncated,
    /// The run failed (error or abort). For a live run `report` holds the
    /// failure text. A resumed run shows whatever the failing turn's
    /// terminal message carried, usually empty for a pre-stream error, and
    /// the status is reconstructed from that message's stop reason.
    Failed,
}

/// The parent-transcript box representing a sub-agent run. The sub's
/// own entries live in the `Sub(child)` transcript.
#[derive(Debug)]
pub struct SubAgentEntry {
    /// The `n` in `Sub(n)`. The transcript key is `AgentId::Sub(child)`.
    pub child: usize,
    /// Task description supplied by the parent.
    pub task: String,
    /// Optional short description from the originating tool call.
    pub description: Option<String>,
    /// Originating tool name for display identity. Empty is unspecified.
    pub tool_name: String,
    pub status: SubAgentStatus,
    /// Final report, set at the run's end.
    pub report: Option<String>,
    /// When the box was opened.
    pub started_at: Instant,
    /// When the run finished, freezing the displayed runtime. `None` while
    /// it is outstanding or cut off at a fork.
    pub finished_at: Option<Instant>,
    /// Whether the sub was spawned to run in the background, concurrent with
    /// the parent's turn, rather than blocking it. From the run's spawn
    /// entry, so it stays accurate after a resume.
    pub background: bool,
    /// One-line summary of the sub-agent's most recent live activity: its
    /// last assistant line, or the tool it just started. Shown under a
    /// `Running` box. It stays `None` on a box built from entries alone,
    /// which shows its report instead, and a `Done` box
    /// ignores it. Never read from the sub's transcript.
    pub latest_activity: Option<String>,
}

/// A completed compaction's summary row.
#[derive(Debug)]
pub struct CompactionEntry {
    pub tokens_before: u64,
    /// `None` for a checkpoint stored without it.
    pub tokens_after: Option<u64>,
    pub summary: String,
    /// The compaction checkpoint log entry this row reports on.
    pub entry: Option<String>,
}

/// Severity of a transient notice row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// A transient notice line (info, warning, error, retry cadence).
#[derive(Debug)]
pub struct NoticeEntry {
    pub level: NoticeLevel,
    pub text: String,
    /// The entry this notice is of: the log entry whose notice this is,
    /// or the response behind an in-band error line. `None` for a notice
    /// no entry stands for: an announced one, and every locally raised
    /// one.
    pub entry: Option<String>,
}

/// A notice row its raiser may rewrite, minted by [`ChatState::push_notice`].
///
/// Bound to the incarnation of the model that minted it (see
/// [`ChatState::generation`]): entry ids restart with the transcript, so the
/// bare id could name an unrelated row of a later incarnation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoticeRow {
    generation: u64,
    agent: AgentId,
    id: EntryId,
}

/// One accounted usage delta, stored structured so views format it without
/// reparsing. Most rows follow assistant messages; compaction rows follow their
/// checkpoint.
#[derive(Debug)]
pub struct RoundUsageEntry {
    /// The emitting agent, for the sub-agent line prefix.
    pub agent_id: AgentId,
    pub usage: TokenUsage,
    /// The response or compaction checkpoint this row reports on, by its
    /// entry's id. `None` for a row no entry is named for.
    pub source_entry: Option<String>,
}

impl RoundUsageEntry {
    /// Render the `Token Usage - ...` line for this delta. Sub-agents
    /// get a leading `(sub agent N)` tag so their per-response counts stay
    /// distinguishable in a shared scrollback.
    pub fn line(&self) -> String {
        format_round_usage_line(self.agent_id, &self.usage)
    }
}

/// Render the `Token Usage - ...` line for one usage event.
fn format_round_usage_line(agent_id: AgentId, usage: &TokenUsage) -> String {
    // `format_tokens` renders the accumulated total bare when the operation
    // contributed nothing (e.g. a cached read of an existing tool
    // result), or `acc+turn` so the operation's delta is visible at a
    // glance.
    let format_tokens = |acc: u64, turn: u64| -> String {
        if turn == 0 {
            format!("{acc}")
        } else {
            format!("{acc}+{turn}")
        }
    };
    let input_str = format_tokens(usage.accumulated_input, usage.turn_input);
    let output_str = format_tokens(usage.accumulated_output, usage.turn_output);
    let cache_creation_str = format_tokens(usage.accumulated_cache_write, usage.turn_cache_write);
    let cache_read_str = format_tokens(usage.accumulated_cache_read, usage.turn_cache_read);
    let body = format!(
        "Token Usage - Input: {input_str} | Output: {output_str} | Cache Creation: {cache_creation_str} | Cache Read: {cache_read_str}",
    );
    match agent_id {
        AgentId::Main => body,
        AgentId::Sub(n) => format!("(sub agent {n}) {body}"),
    }
}

/// One agent's transcript: an append-only list of entries.
///
/// "Append-only" holds for the reducer. [`ChatState::quiesce`] is the
/// one operation that drops entries, and it only ever drops the
/// unfinalized streaming assistant entry, whose message is rendered
/// again from its entry.
#[derive(Debug)]
pub struct Transcript {
    pub(crate) entries: Vec<Entry>,
    /// Mints the next [`EntryId`].
    next_id: u64,
    /// The lowest id in use, placed or reserved. Earlier history goes
    /// below it.
    first_id: u64,
}

/// The first id a transcript mints. Earlier history is prepended under
/// lower ids (see [`ChatState::prepend_history`]), so ids stay ordered by
/// position and this leaves room for it.
const FIRST_ENTRY_ID: u64 = 1 << 40;

impl Default for Transcript {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            next_id: FIRST_ENTRY_ID,
            first_id: FIRST_ENTRY_ID,
        }
    }
}

impl Transcript {
    /// The entries in append order.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Append `kind` and return the minted id.
    pub fn append(&mut self, kind: EntryKind) -> EntryId {
        let id = EntryId(self.next_id);
        self.next_id += 1;
        self.entries.push(Entry { id, kind });
        id
    }

    /// Mint an id and keep its place free. [`Self::place`] puts an entry
    /// there later, between the entries appended before and after this
    /// call. An id that is never used shows nothing.
    pub(crate) fn reserve(&mut self) -> EntryId {
        let id = EntryId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Put `kind` at the place `id` was reserved for. An id that already
    /// names an entry keeps that entry.
    pub(crate) fn place(&mut self, id: EntryId, kind: EntryKind) {
        if let Err(at) = self.entries.binary_search_by_key(&id, |e| e.id) {
            self.entries.insert(at, Entry { id, kind });
        }
    }

    /// Entry by id, if present.
    pub fn get(&self, id: EntryId) -> Option<&Entry> {
        // Ids are minted monotonically and earlier history is prepended
        // under lower ids, so the vector is sorted by id and a binary
        // search suffices.
        self.entries
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .map(|i| &self.entries[i])
    }

    /// Mutable entry by id, if present.
    pub fn get_mut(&mut self, id: EntryId) -> Option<&mut Entry> {
        self.entries
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .map(|i| &mut self.entries[i])
    }

    /// Drop every entry `keep` rejects.
    ///
    /// A removal keeps the remaining ids monotone, so the binary search
    /// in [`Self::get`] stays valid, and the counter never reuses a
    /// removed id, so a stale [`EntryId`] resolves to `None` forever
    /// rather than to a different entry.
    ///
    /// Every owner of an [`EntryId`] still owes its own bookkeeping, and
    /// that inventory is per-owner rather than one list: the reducer's
    /// own indexes (see [`ChatState::quiesce`], the only caller), and on
    /// the TUI side the image store and the render / text caches, which
    /// key on [`EntryId`] as well. Those are inert under a removal,
    /// because ids are never reused, so a stale key simply never
    /// resolves. What a removal does shift is anything keyed on the
    /// *positional* index, which is how a transcript view's focus cursor
    /// addresses rows. Reconciling that cursor is a client-side concern
    /// (phase 1d), not this method's.
    pub(crate) fn retain(&mut self, keep: impl FnMut(&Entry) -> bool) {
        self.entries.retain(keep);
    }
}

/// Per-agent streaming bookkeeping. One per agent, so streaming events
/// route to the right entry inside that agent's own transcript.
///
/// The indexes by call id outlive a turn, so a live event and an entry
/// of one call find the one cell or place it has. Streaming state
/// ([`Self::current_assistant`]) is per-turn and cleared on `AgentEnd`.
#[derive(Debug, Default)]
pub struct AgentRender {
    /// The in-flight assistant entry for this agent, or `None` between
    /// rounds.
    ///
    /// The lazy materialization this drives (the first painting
    /// `MessageUpdate` opens the entry) rests on a stream contract: no
    /// `MessageUpdate` for a message may arrive after that message's
    /// entry was shown. Otherwise the
    /// update opens a second, unfinalized copy of a message that is
    /// already rendered, and nothing later removes it. Live flow honors
    /// this because the accumulator emits the updates before the end.
    /// Across an attach boundary it is the server's job: the host drops
    /// the lossy frames that were in flight when the attach was served,
    /// exactly so a stale snapshot cannot land after the backfill.
    pub(crate) current_assistant: Option<EntryId>,
    /// `tool_use_id` -> the tool entry it maps to, in this agent's
    /// transcript.
    pub(crate) tool_index: HashMap<CallKey, EntryId>,
    /// `tool_use_id` -> the place kept for what a delegation call shows.
    /// Such a call has no cell: its sub-agent's box stands for it, and
    /// takes this place when the run starts, so the box sits in the order
    /// of the calls and not where the run happened to start.
    pub(crate) slots: HashMap<CallKey, EntryId>,
}

/// One background task tracked from `TaskStart` / `TaskEnd`. Drives a
/// footer's task count, a picker's task rows, and the routing of task
/// events to the launching tool call's transcript cell.
#[derive(Debug)]
pub struct TaskInfo {
    pub kind: TaskKind,
    /// Display label: the command line for bash tasks, the task
    /// description for agent-backed ones.
    pub label: String,
    /// The agent that launched the task. Its transcript holds the
    /// launch cell.
    pub owner: AgentId,
    /// `tool_use_id` of the originating tool call, correlating task
    /// events with the cell.
    pub call_id: String,
    pub status: TaskStatus,
    /// When the reducer saw `TaskStart`, for a picker's runtime column.
    pub started_at: Instant,
    /// When the reducer saw `TaskEnd`, freezing the displayed
    /// runtime.
    pub finished_at: Option<Instant>,
}

/// A known agent, snapshotted for the agent picker: the main agent or a
/// sub-agent with the task that spawned it and its run status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentEntry {
    pub id: AgentId,
    /// Originating tool name. Empty for Main or an unspecified child origin.
    pub tool_name: String,
    /// The sub-agent's task description. `None` for the main agent.
    pub task: Option<String>,
    /// The sub-agent's run status. `None` for the main agent.
    pub status: Option<SubAgentStatus>,
    /// Elapsed run time, frozen at the sub's end for a finished sub.
    /// `None` for the main agent or a run cut off at a fork.
    pub runtime: Option<Duration>,
    /// Whether the sub runs as a background task (concurrent with the
    /// parent) rather than blocking the parent's turn. Sourced from the
    /// run's spawn entry, so it is accurate live and after a resume.
    /// `false` for the main agent.
    pub background: bool,
}

/// The chat view's data model. Mutated only by [`crate::chat::reduce`]
/// and the explicit setters here. Views read it at draw time.
pub struct ChatState {
    /// Permanent thread identity assigned by the client. Unlike reconstructible
    /// history, it survives detachment so a retained view can keep its editor.
    pub(crate) bound_thread: Option<aj_session::ThreadId>,
    /// Authoritative thread-local Main goal from the host state snapshot.
    pub goal: Option<Goal>,
    /// Presentation-only origin for extrapolating an active Main goal between
    /// host snapshots. Never written back to the goal or its persisted usage.
    goal_clock: Option<Instant>,
    /// Per-agent transcripts. Main is always present, a `Sub(n)`
    /// transcript is created when its run's box opens. A sub-agent's entries
    /// live in its own transcript. The parent transcript holds a
    /// [`SubAgentEntry`] pointing at it.
    pub(crate) transcripts: HashMap<AgentId, Transcript>,
    /// Which agent's transcript the chat view currently shows.
    pub(crate) active_view: AgentId,
    /// Per-agent streaming bookkeeping.
    pub(crate) render: HashMap<AgentId, AgentRender>,
    /// Background tasks, keyed by task id. Entries are kept (with
    /// their terminal status) after `TaskEnd` so a picker's "all"
    /// scope can list finished tasks. Task events are transient, so a
    /// resumed session starts with an empty map.
    pub(crate) tasks: BTreeMap<TaskId, TaskInfo>,
    /// Pending messages as reported by queue frames and reads.
    queue: QueueState,
    /// The task notifications that wait for each agent, as the latest
    /// `state` frame said them.
    task_notifications: Vec<WaitingNotifications>,
    /// Per-agent footer store (model line + context occupancy).
    pub(crate) footers: AgentFooters,
    /// Locates the `Sub(n)` box entry: the parent transcript that
    /// holds it plus the entry id inside it.
    pub(crate) sub_boxes: HashMap<usize, (AgentId, EntryId)>,
    /// The row of the notice a session that is not stored opens with
    /// (see [`Self::show_draft_context`]).
    draft_context: Option<EntryId>,
    /// Last reported phase of an in-flight compaction, present only
    /// after the first `CompactionProgress`. Whether a compaction is
    /// in flight at all is the lifecycle's `compacting` set. A
    /// compacting agent with no entry here is still in its starting
    /// phase.
    pub(crate) compaction_phase: HashMap<AgentId, CompactionPhase>,

    /// Which incarnation of the model this is, unique for the life of the
    /// process (see [`Self::generation`]).
    generation: u64,
    /// Log position the attach block started at: every agent's transcript
    /// covers the log from here on. Above `1`, earlier history exists on the
    /// host.
    history_start: u64,
    /// Where an agent's transcript starts once pages of its earlier history
    /// were fetched: below `history_start`, and `1` when it is whole.
    history_starts: HashMap<AgentId, u64>,
    /// Log position of the latest entry the transcripts cover.
    log_end: u64,
}

/// The table belongs only to the addressed user thread and its own agents.
/// A task number in inherited history is display data, never a live link.
fn launch_badges(
    tasks: &BTreeMap<TaskId, TaskInfo>,
) -> impl Fn(AgentId, &ToolEntry) -> Option<TaskId> + '_ {
    let by_call: HashMap<_, _> = tasks
        .iter()
        .filter(|(_, info)| !info.call_id.is_empty())
        .map(|(&id, info)| ((info.owner, info.call_id.as_str()), id))
        .collect();
    move |agent, cell| {
        if cell.inherited_from.is_some() {
            return None;
        }
        by_call.get(&(agent, cell.call_id.as_str())).copied()
    }
}

/// Source of [`ChatState::generation`] values.
///
/// Process-global and never reused, which is the whole point: a fresh model in
/// a reused cell must not be able to look like the one it replaced, and a
/// per-model counter starting at zero would do exactly that.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);

impl ChatState {
    /// Build a fresh model seeded with the main agent's settings snapshot.
    pub fn new(main_settings: AgentSettings) -> Self {
        let mut transcripts = HashMap::new();
        transcripts.insert(AgentId::Main, Transcript::default());
        Self {
            bound_thread: None,
            goal: None,
            goal_clock: None,
            transcripts,
            active_view: AgentId::Main,
            render: HashMap::new(),
            tasks: BTreeMap::new(),
            queue: QueueState::default(),
            task_notifications: Vec::new(),
            footers: AgentFooters::new(main_settings),
            sub_boxes: HashMap::new(),
            draft_context: None,
            compaction_phase: HashMap::new(),
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            history_start: 1,
            history_starts: HashMap::new(),
            log_end: 0,
        }
    }

    /// How many log entries the main transcript covers and how many precede
    /// them unfetched, for a view that estimates the extent of the latter.
    pub fn history_extent(&self) -> (u64, u64) {
        let start = self.history_start(AgentId::Main);
        (
            (self.log_end + 1).saturating_sub(start),
            start.saturating_sub(1),
        )
    }

    /// Record that the transcripts cover the log up to position `seq`.
    pub fn note_log_end(&mut self, seq: u64) {
        self.log_end = self.log_end.max(seq);
    }

    /// Log position `agent`'s transcript covers the log from. `1` when it
    /// holds the agent's whole history.
    pub fn history_start(&self, agent: AgentId) -> u64 {
        let fetched = self.history_starts.get(&agent);
        fetched.copied().unwrap_or(self.history_start)
    }

    /// Record that every transcript begins at log position `start`, as a
    /// fresh attach block reports.
    pub fn set_history_start(&mut self, start: u64) {
        self.history_start = start;
        self.history_starts.clear();
    }

    /// Put a page of `agent`'s earlier history in front of its transcript.
    ///
    /// `page` is a fresh model that the page's entries were shown in, and
    /// `start` the log position the page begins at. Its entries get ids
    /// below the ones already minted, in order, so ids held outside stay
    /// valid and ids stay ordered by position. Only positions shift.
    ///
    /// A sub-agent whose run crosses the page boundary has a box on both
    /// sides. The one already shown carries the run's state, and the page's
    /// marks where the run began, so the shown box moves there and takes
    /// the page entry's id. A tool call issued in the page and answered
    /// after it is likewise one cell: the shown one, at the page's place.
    pub fn prepend_history(&mut self, mut page: ChatState, agent: AgentId, start: u64) {
        if let Some(older) = page.transcripts.remove(&agent) {
            let mut entries = older.entries;
            let shown = self.transcripts.entry(agent).or_default();
            // Every id either side minted counts, a reserved place included.
            let base = shown.first_id - (older.next_id - FIRST_ENTRY_ID);
            shown.first_id = base;
            let renumber = |id: EntryId| EntryId(base + (id.0 - FIRST_ENTRY_ID));
            // History may arrive after the task table. Resolve it the same
            // way as an initial window, including launches without a stored ID.
            let badges = launch_badges(&self.tasks);
            for entry in &mut entries {
                entry.id = renumber(entry.id);
                if let EntryKind::Tool(cell) = &mut entry.kind {
                    cell.task = badges(agent, cell);
                }
            }
            let mut answered = Vec::new();
            for entry in &mut entries {
                let EntryKind::Tool(cell) = &entry.kind else {
                    continue;
                };
                // Only an unanswered call can straddle the page boundary.
                if cell.status != ToolStatus::Running {
                    continue;
                }
                let index = self.render.get(&agent).map(|render| &render.tool_index);
                let key = (cell.inherited_from, cell.call_id.clone());
                let Some(id) = index.and_then(|index| index.get(&key)) else {
                    continue;
                };
                let shown = self.transcripts.entry(agent).or_default();
                // The index points to the latest use of the ID. The page's
                // call takes the first result, not a later reuse.
                if let Some(at) = shown.entries.iter().position(|row| matches!(&row.kind,
                    EntryKind::Tool(tool) if tool.inherited_from == cell.inherited_from && tool.call_id == cell.call_id
                )) {
                    if shown.entries[at].id == *id {
                        answered.push((key, entry.id));
                    }
                    entry.kind = shown.entries.remove(at).kind;
                }
            }
            if let Some(render) = self.render.get_mut(&agent) {
                render.tool_index.extend(answered);
            }
            for entry in &mut entries {
                let EntryKind::SubAgent(sub) = &entry.kind else {
                    continue;
                };
                let child = sub.child;
                let moved = self.sub_boxes.get(&child).and_then(|(parent, id)| {
                    let shown = self.transcripts.get_mut(parent)?;
                    let at = shown.entries.binary_search_by_key(id, |e| e.id).ok()?;
                    Some(shown.entries.remove(at).kind)
                });
                if let Some(kind) = moved {
                    entry.kind = kind;
                }
                self.sub_boxes.insert(child, (agent, entry.id));
                self.transcripts.entry(AgentId::Sub(child)).or_default();
            }
            self.transcripts
                .entry(agent)
                .or_default()
                .entries
                .splice(0..0, entries);
            if let Some(older) = page.render.get(&agent) {
                let render = self.render.entry(agent).or_default();
                for (key, id) in &older.tool_index {
                    render
                        .tool_index
                        .entry(key.clone())
                        .or_insert_with(|| renumber(*id));
                }
                for (key, id) in &older.slots {
                    render
                        .slots
                        .entry(key.clone())
                        .or_insert_with(|| renumber(*id));
                }
            }
        }
        // A sub-agent seen only in the page still needs its own footer.
        self.footers.adopt_missing(page.footers);
        self.history_starts.insert(agent, start);
    }

    /// Take the goal as the host reports it at `now`. `working` says
    /// whether an agent of the session has a turn in flight.
    ///
    /// The clock restarts only when the report changed. The host's
    /// subtotal is as of the last entry it counted, so a report that
    /// repeats it says nothing new, and restarting on it would take back
    /// the time shown since.
    pub(crate) fn note_goal(&mut self, goal: Option<Goal>, working: bool, now: Instant) {
        let active = |goal: &Goal| goal.status == GoalStatus::Active;
        if !(working && goal.as_ref().is_some_and(active)) {
            self.goal_clock = None;
        } else if self.goal != goal || self.goal_clock.is_none() {
            self.goal_clock = Some(now);
        }
        self.goal = goal;
    }

    /// Display runtime at `now`: the host's subtotal, plus the time since
    /// it was reported while the goal is active and an agent works. That
    /// addition is an approximation of what the host will count, and the
    /// host's next subtotal replaces it. The host counts no time an agent
    /// spent waiting for the user, so the display does not either. The
    /// host does count the time a background task ran while no agent
    /// worked, which the display shows only once the task's notification
    /// is stored and the host reports the larger subtotal.
    pub fn goal_runtime_seconds(&self, now: Instant) -> u64 {
        self.goal.as_ref().map_or(0, |goal| {
            goal.time_used_seconds.saturating_add(
                self.goal_clock
                    .map_or(0, |start| now.saturating_duration_since(start).as_secs()),
            )
        })
    }

    /// Which incarnation of the model this is.
    ///
    /// Entry ids are positions in a transcript, so they restart at 0 whenever
    /// the transcript does: on [`Self::reset`], and on a fresh model swapped
    /// into a reused cell. Anything caching per-entry work keyed on an entry id
    /// therefore has to know which incarnation the id belonged to, or an entry
    /// of the new one collides with the old one's slot. This is that answer,
    /// and it is unique for the life of the process, so no two incarnations
    /// ever share one.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The transcript for `id`, if one exists.
    pub fn transcript(&self, id: AgentId) -> Option<&Transcript> {
        self.transcripts.get(&id)
    }

    /// Append a locally raised notice row to `agent`'s transcript, answering
    /// the handle that rewrites it through [`Self::rewrite_notice`].
    ///
    /// For a frontend notice that reports an ongoing condition and should
    /// stay one row however often the condition changes.
    pub fn push_notice(&mut self, agent: AgentId, level: NoticeLevel, text: String) -> NoticeRow {
        let id = self
            .transcripts
            .entry(agent)
            .or_default()
            .append(EntryKind::Notice(NoticeEntry {
                level,
                text,
                entry: None,
            }));
        NoticeRow {
            generation: self.generation,
            agent,
            id,
        }
    }

    /// Show `text` as the notice a session that is not stored yet opens
    /// with, in one row of the main agent's transcript. Returns whether
    /// anything changed.
    ///
    /// The row stands for no entry: a draft has none to give a client, so
    /// a client shows it from the host's `state`. When the session is
    /// stored, its `Context` entry takes the row ([`Self::show_context`]).
    pub fn show_draft_context(&mut self, text: &str) -> bool {
        let transcript = self.transcripts.entry(AgentId::Main).or_default();
        let shown = self.draft_context.and_then(|id| transcript.get_mut(id));
        match shown.map(|row| &mut row.kind) {
            Some(EntryKind::Notice(notice)) if notice.text == text => false,
            Some(EntryKind::Notice(notice)) => {
                notice.text = text.to_string();
                true
            }
            _ => {
                let row = EntryKind::Notice(NoticeEntry {
                    level: NoticeLevel::Info,
                    text: text.to_string(),
                    entry: None,
                });
                self.draft_context = Some(transcript.append(row));
                true
            }
        }
    }

    /// Show the notice of the session's `Context` entry `entry`. It takes
    /// the row that stood for it while the session was a draft, when this
    /// model shows one, so the notice stays where it was and shows once.
    /// Any other model appends it.
    pub(crate) fn show_context(&mut self, text: String, entry: &str) {
        let transcript = self.transcripts.entry(AgentId::Main).or_default();
        let shown = self.draft_context.take();
        let shown = shown.and_then(|id| transcript.get_mut(id));
        if let Some(EntryKind::Notice(notice)) = shown.map(|row| &mut row.kind) {
            notice.text = text;
            notice.entry = Some(entry.to_string());
            return;
        }
        transcript.append(EntryKind::Notice(NoticeEntry {
            level: NoticeLevel::Info,
            text,
            entry: Some(entry.to_string()),
        }));
    }

    /// Replace the text of the notice row `row` names, answering `false` when
    /// this model no longer holds that row (it was reset or replaced since),
    /// in which case nothing changed.
    pub fn rewrite_notice(&mut self, row: NoticeRow, text: String) -> bool {
        if row.generation != self.generation {
            return false;
        }
        match self
            .transcripts
            .get_mut(&row.agent)
            .and_then(|transcript| transcript.get_mut(row.id))
            .map(|entry| &mut entry.kind)
        {
            Some(EntryKind::Notice(notice)) => {
                notice.text = text;
                true
            }
            _ => false,
        }
    }

    /// The agent whose transcript the chat view currently shows.
    pub fn active_view(&self) -> AgentId {
        self.active_view
    }

    /// Whether the active view holds any message, meaning at least
    /// one user or assistant entry.
    ///
    /// Leading `Notice` rows (the startup config, restore, and auth
    /// diagnostics) are chrome, not messages, so a transcript that holds
    /// only notices still reads as empty. The empty-state splash gate reads
    /// this to choose between the splash and the transcript view.
    pub fn has_messages(&self) -> bool {
        self.transcripts.get(&self.active_view).is_some_and(|t| {
            t.entries()
                .iter()
                .any(|e| matches!(e.kind, EntryKind::User(_) | EntryKind::Assistant(_)))
        })
    }

    /// Switch the viewed transcript to `id`.
    pub fn set_active_view(&mut self, id: AgentId) {
        self.active_view = id;
    }

    /// The tracked background tasks, in id order.
    pub fn tasks(&self) -> &BTreeMap<TaskId, TaskInfo> {
        &self.tasks
    }

    /// Replaces the background-task model from an authoritative table, the
    /// one an attach block's `caught_up` carries.
    pub fn replace_tasks(&mut self, table: TaskTable) {
        let wall_now = Utc::now();
        let now = Instant::now();
        self.tasks = table
            .tasks
            .into_iter()
            .map(|task| {
                let age = wall_now
                    .signed_duration_since(task.started_at)
                    .to_std()
                    .unwrap_or_default();
                let started_at = now.checked_sub(age).unwrap_or(now);
                let finished_at = task.status.is_terminal().then_some(now);
                (
                    task.id,
                    TaskInfo {
                        kind: task.kind,
                        label: task.label,
                        owner: task.owner,
                        call_id: task.call_id,
                        status: task.status,
                        started_at,
                        finished_at,
                    },
                )
            })
            .collect();
        self.rebadge_launch_cells();
    }

    /// Re-attach the task badges the replaced table implies to the launch
    /// cells that carry them.
    ///
    /// A live client badges a cell from `TaskStart`, which is transient: a
    /// client that attached after the launch never sees it, so without this
    /// its launch cell would stay unbadged even though it knows the task
    /// exists. The table is authoritative for this user thread, so a badge
    /// naming a task it does not list is stale and goes.
    fn rebadge_launch_cells(&mut self) {
        let badges = launch_badges(&self.tasks);
        for (&agent, transcript) in &mut self.transcripts {
            for entry in &mut transcript.entries {
                if let EntryKind::Tool(cell) = &mut entry.kind {
                    cell.task = badges(agent, cell);
                }
            }
        }
    }

    /// Pending steering and follow-up messages known to this client.
    pub fn queue(&self) -> &QueueState {
        &self.queue
    }

    /// Replaces the queue model from an authoritative snapshot, the one an
    /// attach block's `caught_up` carries.
    pub fn replace_queue(&mut self, queue: QueueState) {
        self.queue = queue;
    }

    /// Applies one agent's full queue snapshot from a `QueueUpdate` event.
    pub fn note_queue(&mut self, updated: AgentQueue) {
        match self
            .queue
            .queues
            .iter_mut()
            .find(|queue| queue.agent_id == updated.agent_id)
        {
            Some(existing) => *existing = updated,
            None => self.queue.queues.push(updated),
        }
    }

    /// How many task notifications wait for `agent`: tasks that ended and
    /// that the agent has not been told of yet.
    pub fn task_notifications(&self, agent: AgentId) -> usize {
        let waiting = self.task_notifications.iter();
        waiting
            .filter(|waiting| waiting.agent_id == agent)
            .map(|waiting| waiting.count)
            .sum()
    }

    /// Replaces the waiting task notifications with what a `state` frame
    /// says, which names every agent that has any.
    pub fn note_task_notifications(&mut self, waiting: Vec<WaitingNotifications>) {
        self.task_notifications = waiting;
    }

    /// Snapshot of every known agent for the agent picker: the main
    /// agent first, then each sub-agent in ascending index order with
    /// the task that spawned it and its run status.
    ///
    /// A sub-agent is "known" once its parent transcript holds its box
    /// entry (recorded in `sub_boxes` when the run's box opens). The task and
    /// status are read from that [`SubAgentEntry`], which the reducer
    /// keeps current.
    pub fn agents(&self) -> Vec<AgentEntry> {
        // A single `now` for every still-running sub's elapsed time, so the
        // snapshot's runtimes are consistent with each other.
        let now = Instant::now();
        let mut out = vec![AgentEntry {
            id: AgentId::Main,
            tool_name: String::new(),
            task: None,
            status: None,
            runtime: None,
            background: false,
        }];
        let mut subs: Vec<usize> = self.sub_boxes.keys().copied().collect();
        subs.sort_unstable();
        for n in subs {
            let Some(&(parent, id)) = self.sub_boxes.get(&n) else {
                continue;
            };
            if let Some(entry) = self.transcripts.get(&parent).and_then(|t| t.get(id))
                && let EntryKind::SubAgent(sub) = &entry.kind
            {
                out.push(AgentEntry {
                    id: AgentId::Sub(n),
                    tool_name: sub.tool_name.clone(),
                    task: Some(sub.task.clone()),
                    status: Some(sub.status),
                    runtime: (sub.status != SubAgentStatus::AtFork).then(|| {
                        sub.finished_at
                            .unwrap_or(now)
                            .duration_since(sub.started_at)
                    }),
                    background: sub.background,
                });
            }
        }
        out
    }

    /// The per-agent footer store.
    pub fn footers(&self) -> &AgentFooters {
        &self.footers
    }

    /// Mutable footer store, for host-side reconciliation (settings
    /// changes flow from the host, not the event stream).
    pub fn footers_mut(&mut self) -> &mut AgentFooters {
        &mut self.footers
    }

    /// Last reported phase of `id`'s in-flight compaction, `None`
    /// while it is still in its starting phase (or not compacting at
    /// all, check the lifecycle's `compacting` set for that).
    pub fn compaction_phase(&self, id: AgentId) -> Option<CompactionPhase> {
        self.compaction_phase.get(&id).copied()
    }

    /// Mutable access to the `Sub(n)` box entry, if one exists.
    pub(crate) fn sub_box_mut(&mut self, n: usize) -> Option<&mut SubAgentEntry> {
        let &(parent, id) = self.sub_boxes.get(&n)?;
        match &mut self.transcripts.get_mut(&parent)?.get_mut(id)?.kind {
            EntryKind::SubAgent(entry) => Some(entry),
            _ => None,
        }
    }

    /// Mutable access to the tool entry at `id` in `owner`'s
    /// transcript, if present and actually a tool cell.
    pub(crate) fn tool_entry_mut(&mut self, owner: AgentId, id: EntryId) -> Option<&mut ToolEntry> {
        match &mut self.transcripts.get_mut(&owner)?.get_mut(id)?.kind {
            EntryKind::Tool(entry) => Some(entry),
            _ => None,
        }
    }

    /// Drop the transient-derived in-flight detail before a re-attach
    /// backfill is applied (re-attach reconciliation).
    ///
    /// This clears transient *detail* and never durable identity or
    /// structure. The unfinalized streaming assistant entry goes, since
    /// the message it renders concludes either in the suffix or live. A
    /// running tool cell stays, keeping its `call_id`, tool name and
    /// arguments, and loses only the partial result the lossy
    /// `ToolExecutionUpdate` painted: the cell is its call's place in the
    /// transcript, and a backfill that continues from the cursor does not
    /// carry the response that opened it again. A running
    /// sub-agent box keeps its status, report and child transcript and
    /// loses its activity line, because concluding it would show a
    /// finished box for a live sub and dropping it would orphan the child
    /// transcript. The host is authoritative for concluding sub boxes.
    ///
    /// NOTE: clearing `compaction_phase` costs the phase label of a
    /// compaction that is still running. Nothing re-seeds it: the `state`
    /// frame carries `working`, which is already true during a compaction
    /// (it runs as a tracked turn), so only the label is missing and only
    /// until the next `CompactionProgress`. Surfacing it would be a client
    /// concern, not a wire one.
    pub fn quiesce(&mut self, lifecycle: &mut AgentLifecycle) {
        for transcript in self.transcripts.values_mut() {
            // The streaming entry is the only transcript structure that
            // is purely transient: it carries no durable identity and no
            // index names it, so dropping it needs no bookkeeping beyond
            // the streaming slot below.
            transcript
                .retain(|entry| !matches!(&entry.kind, EntryKind::Assistant(a) if !a.finalized));
            for entry in &mut transcript.entries {
                if let EntryKind::Tool(tool) = &mut entry.kind
                    && tool.status == ToolStatus::Running
                {
                    tool.details = None;
                    tool.content = Arc::from(Vec::<UserContent>::new());
                }
            }
        }
        for render in self.render.values_mut() {
            render.current_assistant = None;
        }

        for n in self.sub_boxes.keys().copied().collect::<Vec<_>>() {
            if let Some(b) = self.sub_box_mut(n)
                && b.status == SubAgentStatus::Running
            {
                b.latest_activity = None;
            }
        }

        self.compaction_phase.clear();
        for agent in lifecycle.compacting_agents() {
            lifecycle.clear_compacting(agent);
        }
    }

    /// Drop what is left of `agent`'s responses that were streamed and
    /// never finalized. A client calls this when a message of the agent was
    /// committed: a response is committed before anything that follows it,
    /// so one that is still a partial then was cut off and is no entry.
    pub fn drop_partials(&mut self, agent: AgentId) {
        if let Some(transcript) = self.transcripts.get_mut(&agent) {
            transcript
                .retain(|entry| !matches!(&entry.kind, EntryKind::Assistant(a) if !a.finalized));
        }
        if let Some(render) = self.render.get_mut(&agent) {
            render.current_assistant = None;
        }
    }

    /// The permanent thread assigned to this view, retained across history resets.
    pub fn bound_thread(&self) -> Option<aj_session::ThreadId> {
        self.bound_thread
    }

    /// Drop the history and transient activity the frame stream built.
    ///
    /// A client calls this when it adopts a different epoch for the session
    /// after a host restart, or discards detached history.
    /// Nothing it derived from the old epoch's entries describes the
    /// history it is about to be served, so the fold restarts from the full
    /// backfill.
    ///
    /// Main's footer keeps its settings seed, which the stream never wrote:
    /// a client reads the host's active settings off the `state` frame.
    /// The waiting task notifications stay for the same reason: the frame
    /// that opens a block says them before the block's entries ask for
    /// this, and no later frame repeats what did not change.
    /// Every other agent's footer goes with its transcript, and Main's
    /// occupancy numerator goes with the responses it measured.
    pub fn reset(&mut self, lifecycle: &mut AgentLifecycle) {
        // Entry ids restart here, so this is a new incarnation and nothing
        // keyed on an id of the old one may survive it.
        self.generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.transcripts.clear();
        self.transcripts
            .insert(AgentId::Main, Transcript::default());
        self.active_view = AgentId::Main;
        self.render.clear();
        self.tasks.clear();
        self.queue = QueueState::default();
        self.goal = None;
        self.goal_clock = None;
        self.sub_boxes.clear();
        self.draft_context = None;
        self.compaction_phase.clear();
        self.history_start = 1;
        self.history_starts.clear();
        self.log_end = 0;
        self.footers.retain_main();
        for agent in lifecycle.compacting_agents() {
            lifecycle.clear_compacting(agent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a TokenUsage carrying the supplied per-response deltas and
    /// the running accumulator state observed before this turn was
    /// folded in (`already`), as a usage row carries them.
    fn token_usage(turn: [u64; 4], already: [u64; 4]) -> TokenUsage {
        TokenUsage {
            accumulated_input: already[0],
            turn_input: turn[0],
            accumulated_output: already[1],
            turn_output: turn[1],
            accumulated_cache_write: already[2],
            turn_cache_write: turn[2],
            accumulated_cache_read: already[3],
            turn_cache_read: turn[3],
        }
    }

    #[test]
    fn format_round_usage_line_emits_acc_plus_turn_for_main_agent() {
        // First turn: the accumulator is still zero, so each field
        // prints `0+turn`.
        let usage = token_usage([100, 50, 30, 5], [0, 0, 0, 0]);
        let line = format_round_usage_line(AgentId::Main, &usage);
        assert_eq!(
            line,
            "Token Usage - Input: 0+100 | Output: 0+50 | Cache Creation: 0+30 | Cache Read: 0+5",
        );
    }

    #[test]
    fn format_round_usage_line_drops_turn_part_when_turn_is_zero() {
        // The `+turn` suffix is hidden when the turn contributed
        // nothing, so routine cache hits don't show `+0` rows.
        let usage = token_usage([0, 0, 0, 0], [200, 80, 0, 14]);
        let line = format_round_usage_line(AgentId::Main, &usage);
        assert_eq!(
            line,
            "Token Usage - Input: 200 | Output: 80 | Cache Creation: 0 | Cache Read: 14",
        );
    }

    #[test]
    fn format_round_usage_line_prefixes_sub_agent_id() {
        let usage = token_usage([10, 5, 1, 0], [0, 0, 0, 0]);
        let line = format_round_usage_line(AgentId::Sub(2), &usage);
        assert_eq!(
            line,
            "(sub agent 2) Token Usage - Input: 0+10 | Output: 0+5 | Cache Creation: 0+1 | Cache Read: 0",
        );
    }

    #[test]
    fn transcript_lookup_by_id_survives_appends() {
        let mut t = Transcript::default();
        let a = t.append(EntryKind::Notice(NoticeEntry {
            level: NoticeLevel::Info,
            text: "one".into(),
            entry: None,
        }));
        let b = t.append(EntryKind::Notice(NoticeEntry {
            level: NoticeLevel::Warning,
            text: "two".into(),
            entry: None,
        }));
        assert_ne!(a, b);
        match &t.get(a).expect("entry a").kind {
            EntryKind::Notice(n) => assert_eq!(n.text, "one"),
            other => panic!("unexpected kind: {other:?}"),
        }
        match &t.get_mut(b).expect("entry b").kind {
            EntryKind::Notice(n) => assert_eq!(n.text, "two"),
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    fn chat_state() -> ChatState {
        ChatState::new(AgentSettings {
            context_window: 0,
            provider: "scripted".into(),
            model_id: "scripted".into(),
            thinking: "off".into(),
            thinking_display: "default".into(),
            speed: "standard".into(),
            verbosity: "default".into(),
        })
    }

    /// A launch cell for `call_id`, as a client that only ever saw the
    /// tool bracket holds it: badgeless, because `TaskStart` is transient.
    fn launch_cell(chat: &mut ChatState, agent: AgentId, call_id: &str) {
        chat.transcripts
            .entry(agent)
            .or_default()
            .append(EntryKind::Tool(ToolEntry {
                inherited_from: None,
                call_id: call_id.to_string(),
                tool: "bash".into(),
                args: Value::Null,
                status: ToolStatus::Done { is_error: false },
                details: None,
                content: Arc::from(Vec::new()),
                task: None,
            }));
    }

    fn task_row(id: TaskId, owner: AgentId, call_id: &str) -> aj_wire::TaskSummary {
        aj_wire::TaskSummary {
            id,
            owner,
            call_id: call_id.to_string(),
            kind: TaskKind::Bash {
                command: "sleep 1".into(),
            },
            label: "sleep 1".into(),
            status: TaskStatus::Running,
            started_at: Utc::now(),
        }
    }

    /// The badge a live client gets from `TaskStart` is re-derived from a
    /// replaced task table, so a client that attached after the launch renders
    /// the same cell. A badge the table does not account for is stale and goes.
    #[test]
    fn replacing_the_task_table_rebadges_the_launch_cells() {
        let mut chat = chat_state();
        launch_cell(&mut chat, AgentId::Main, "call-live");
        launch_cell(&mut chat, AgentId::Sub(1), "call-sub");

        chat.replace_tasks(TaskTable {
            tasks: vec![
                task_row(4, AgentId::Main, "call-live"),
                task_row(9, AgentId::Sub(1), "call-sub"),
            ],
        });

        let badge = |chat: &ChatState, agent: AgentId| {
            chat.transcript(agent)
                .expect("a transcript")
                .entries()
                .iter()
                .find_map(|entry| match &entry.kind {
                    EntryKind::Tool(cell) => Some(cell.task),
                    _ => None,
                })
                .expect("a launch cell")
        };
        assert_eq!(badge(&chat, AgentId::Main), Some(4));
        assert_eq!(
            badge(&chat, AgentId::Sub(1)),
            Some(9),
            "badges are keyed by owner as well as call, not by call alone",
        );

        // A later read that no longer lists the task clears the badge rather
        // than leaving one that resolves to nothing.
        chat.replace_tasks(TaskTable::default());
        assert_eq!(badge(&chat, AgentId::Main), None);
        assert_eq!(badge(&chat, AgentId::Sub(1)), None);
    }

    /// A page's rows go in front of the shown ones under ids below
    /// theirs, also when the page kept a place free that nothing took.
    #[test]
    fn a_prepended_page_with_a_free_place_keeps_ids_in_order() {
        let notice = |text: &str| {
            EntryKind::Notice(NoticeEntry {
                level: NoticeLevel::Info,
                text: text.into(),
                entry: None,
            })
        };
        let mut chat = chat_state();
        let shown = chat.transcripts.entry(AgentId::Main).or_default();
        let later = shown.append(notice("later"));

        let mut page = chat_state();
        let older = page.transcripts.entry(AgentId::Main).or_default();
        let _free = older.reserve();
        older.append(notice("earlier"));
        chat.prepend_history(page, AgentId::Main, 1);

        let transcript = chat.transcript(AgentId::Main).expect("main transcript");
        let ids: Vec<EntryId> = transcript.entries().iter().map(|e| e.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids[0] < ids[1], "ids follow positions: {ids:?}");
        assert_eq!(ids[1], later, "a shown row keeps its id");
        for id in ids {
            assert!(transcript.get(id).is_some());
        }
    }

    #[test]
    fn has_messages_ignores_leading_notices() {
        let mut chat = chat_state();
        assert!(!chat.has_messages(), "a fresh model is empty");

        chat.transcripts
            .get_mut(&AgentId::Main)
            .expect("main transcript")
            .append(EntryKind::Notice(NoticeEntry {
                level: NoticeLevel::Warning,
                text: "startup warning".into(),
                entry: None,
            }));
        assert!(
            !chat.has_messages(),
            "leading notices are chrome, not messages"
        );

        chat.transcripts
            .get_mut(&AgentId::Main)
            .expect("main transcript")
            .append(EntryKind::User(UserEntry {
                message_id: None,
                content: Vec::new(),
                recorded_settings: None,
            }));
        assert!(
            chat.has_messages(),
            "a user entry after the notices counts as a message"
        );
    }
}
