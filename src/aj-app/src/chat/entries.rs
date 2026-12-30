//! The chat model's input for committed entries.
//!
//! A client is given a session's committed entries by position: in an
//! attach block, in a page of earlier history, and one frame per commit.
//! [`ClientView`] takes them and puts what they show into a
//! [`ChatState`], the same way however they arrived. So a client that
//! attaches late shows what one that watched shows. What is in flight is
//! the model's other input, [`super::reduce`].
//!
//! ## What an entry shows
//!
//! The match arms of [`Fold::entry`] are the mapping. What they do not
//! say:
//!
//! - **Usage.** A completed response is followed by a usage row with its
//!   own usage and the running total of its agent. A response that failed
//!   or was cancelled reports none: its retry does.
//! - **Tool calls.** Each call of a completed response opens a cell after
//!   the response, in call order. The call's result finishes that cell. A
//!   result whose call is not held gets a cell labelled `tool`. Absent or
//!   malformed details fall back to the result's text.
//! - **Settings notices.** A model, thinking, speed, verbosity, account or
//!   environment change shows a notice only when a message precedes it on
//!   its thread. The entries that seed a session show none.
//! - **Compaction.** The summarized entries still show, in order. The
//!   checkpoint's row carries what the summarizer spent and the stored
//!   estimates of what the model context held before and holds after it.
//!
//! ## Sub-agent runs
//!
//! A run has one box in its parent's transcript, however its entries
//! interleave with other agents'. The box opens at the run's
//! `SubAgentSpawn` entry, which carries the task and the child's settings.
//! A run from before that entry existed leads with the task's user
//! message, and its box opens there with the task taken from the text and
//! default settings. The box closes at the run's `SubAgentEnd` entry.
//! Messages a sub-agent writes after that entry change no box.
//!
//! A run without the entry goes on while the host says so: the caller
//! names the sub-agents the latest `state` frame said run or are
//! assigned. Its box then reads as running. The box of any other such
//! run reads as its last response left it: the report is that response's
//! text, and the conclusion follows its stop reason. This is decided
//! again whenever entries are shown and whenever the host's answer
//! changes ([`ClientView::settle`]), from the entries and that answer
//! alone, so it comes out the same however a client came by them.
//!
//! ## Windows
//!
//! A view holds a window of one thread. Entries before the position it
//! shows from are walked for their effect on the walk's state and show
//! nothing. A run that opened among them and continues after them has its
//! box opened at its first shown entry.
//!
//! A run whose last entry precedes the window is not in the block the
//! view started from, so the walk knows nothing of it: not how it was
//! spawned, not whether it ended, not what it reported. A later entry of
//! such a run cannot be shown as a client that holds the run shows it.
//! [`ClientView::show`] refuses it with [`UnknownRun`], and the client
//! asks for a block that starts afresh, which carries the run because it
//! now reaches into the window.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use aj_agent::events::{AgentId, AgentSettings, SubAgentConclusion};
use aj_agent::message::{AgentMessage, AgentMessageKind, TaskNotification, ToolActivity};
use aj_agent::tool::ToolDetails;
use aj_agent::types::TokenUsage;
use aj_models::types::{
    AssistantContent, AssistantMessage, ErrorCategory, Message, StopReason, ToolResultMessage,
    Usage, UserContent, UserMessage,
};
use aj_session::{
    Entries, LogEntry, LogEntryKind, LogSnapshot, Page, RecordedSettings, ThreadKind,
    UnknownThread, ViewStart, resolve_tool_details,
};
use serde_json::Value;

use crate::chat::model::{
    AssistantEntry, CallKey, ChatState, CompactionEntry, EntryKind, NoticeEntry, NoticeLevel,
    RoundUsageEntry, SubAgentEntry, SubAgentStatus, TaskNotificationEntry, ToolStatus, UserEntry,
    joined_user_text,
};
use crate::chat::reducer::{
    Redraw, end_tool, entry_kind_mut, record_notice, start_tool, take_slot,
};
use crate::session::AgentLifecycle;

/// The entries a client was given of one thread and has not shown yet,
/// and how far it has shown them.
///
/// The walk that shows them keeps its state between calls, so a commit
/// costs its own entries. Once shown, a message is let go: the chat
/// model has what it shows, and nothing reads it again. The state
/// entries are kept, for the pages of earlier history that start after
/// them.
pub struct ClientView {
    /// The threads and positions of everything given, the entries not
    /// shown yet, and every state entry.
    log: LogSnapshot,
    fold: Fold,
    /// The first position not shown yet.
    next: u64,
    /// Entries before this position are walked for their effect and show
    /// nothing: they precede what the client shows.
    shown_from: u64,
}

/// A view was given an entry of a sub-agent's run that it was never given
/// the start of (see the [module docs](self), "Windows").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownRun(pub usize);

impl ClientView {
    /// A view that starts afresh at `start` and holds nothing yet.
    pub fn new(session_id: String, start: &ViewStart) -> Self {
        Self {
            fold: Fold::starting(start.from, &start.usage, &start.sub_usage),
            log: LogSnapshot::for_reader(session_id),
            next: 1,
            shown_from: start.shown_from,
        }
    }

    pub(crate) fn last_reply(&self) -> Option<(String, aj_wire::RecordedSettings)> {
        self.fold.last_reply.clone()
    }

    /// Hold entries of an attach block or a commit. Nothing shows until
    /// [`Self::show`].
    pub fn hold(&mut self, entries: Entries) -> Result<(), UnknownThread> {
        self.log.absorb(entries, false)
    }

    /// Whether the view holds no entry: its session is not stored.
    pub fn holds_nothing(&self) -> bool {
        self.log.last_seq() == 0
    }

    /// Put what every held entry that was not shown yet shows into
    /// `chat`, in the order of the entries, and [`Self::settle`] the
    /// runs without an end record by `live_subs`.
    ///
    /// Refused, with nothing shown, when one of those entries belongs to
    /// a sub-agent's run the view was never given the start of. The view
    /// is of no use after that: its holder starts afresh.
    ///
    /// The block a view starts from is never refused: it carries the
    /// first entry of every run it carries, and a run stored before runs
    /// had a spawn entry starts with a message. After it, the host a
    /// view follows starts every run with its spawn entry.
    pub fn show(
        &mut self,
        chat: &mut ChatState,
        lifecycle: &mut AgentLifecycle,
        live_subs: &BTreeSet<usize>,
    ) -> Result<Redraw, UnknownRun> {
        if self.next > 1 {
            self.fold.knows_runs(&self.log, self.next)?;
        }
        let mut out = Out {
            chat,
            lifecycle,
            only: None,
            redraw: false,
        };
        let shown_after = self.shown_from.max(self.next) - 1;
        let range = self.next..u64::MAX;
        self.fold.walk(&self.log, range, shown_after, &mut out);
        self.next = self.log.last_seq() + 1;
        // What the entries show is in `chat` now, and the walk keeps
        // what it needs of them.
        self.log.release_messages();
        let settled = self.fold.settle(out.chat, live_subs);
        Ok(Redraw(out.redraw || settled))
    }

    /// State every local run without an end record whose box `chat` shows:
    /// running when `live_subs` names its sub-agent, and else as its last
    /// response left it. `live_subs` is the sub-agents the host's latest
    /// `state` frame said run or are assigned. Returns whether a box
    /// changed.
    ///
    /// A box that reads as ended this way is not closed for good: when
    /// the host says the sub-agent runs again, it reads as running again.
    /// Only the run's end record closes it.
    pub fn settle(&mut self, chat: &mut ChatState, live_subs: &BTreeSet<usize>) -> Redraw {
        Redraw(self.fold.settle(chat, live_subs))
    }

    /// Hold a page of earlier history and put what it shows of its agent
    /// into `older`, a model of its own that the caller puts in front of
    /// what it shows ([`ChatState::prepend_history`]). A sub-agent's box
    /// belongs to its parent's page, and what the sub-agent did to its
    /// own.
    ///
    /// The page is walked from the state its window starts in: the walk
    /// passes the state entries held before the page, then the page's
    /// own entries. So a page costs its entries and those few. A run the page leaves without an end record reads
    /// as the page's entries leave it. One that goes on past the page's
    /// end needs no care here: the client already shows its box, and that
    /// box takes the place of the page's. The caller settles `chat` once
    /// the page is in front of it, for a run whose box only the page
    /// shows.
    pub fn show_page(
        &mut self,
        older: &mut ChatState,
        page: Page,
        live_subs: &BTreeSet<usize>,
    ) -> Result<(), UnknownThread> {
        self.log.absorb(page.entries, true)?;
        // The page is history: its lifecycle describes the past.
        let mut out = Out {
            chat: older,
            lifecycle: &mut AgentLifecycle::default(),
            only: Some(page.agent),
            redraw: false,
        };
        let shown_after = page.start.saturating_sub(1);
        // A page of the main agent is a window that starts at it. A
        // sub-agent's page brings its runs whole.
        let mut fold = match &page.usage {
            Some(usage) => Fold::starting(page.start, usage, &page.sub_usage),
            None => Fold::default(),
        };
        fold.walk(&self.log, 1..page.end, shown_after, &mut out);
        fold.settle(out.chat, live_subs);
        if page.agent == AgentId::Main && self.fold.last_reply.is_none() {
            self.fold.last_reply = fold.last_reply;
        }
        self.log.release_messages();
        Ok(())
    }
}

/// Where a walk puts what entries show.
struct Out<'a> {
    chat: &'a mut ChatState,
    lifecycle: &'a mut AgentLifecycle,
    /// A page shows the rows of one agent's transcript.
    only: Option<AgentId>,
    redraw: bool,
}

impl Out<'_> {
    /// Whether a row of `agent`'s transcript is shown. `keep` is whether
    /// its entry is: one before the position the view shows from is not.
    fn shows(&mut self, keep: bool, agent: AgentId) -> bool {
        let shows = keep && self.only.is_none_or(|only| only == agent);
        self.redraw |= shows;
        shows
    }
}

/// How a sub-agent's run started: what its box and its footer are made
/// from.
#[derive(Clone, Debug)]
struct SubStart {
    task: String,
    description: Option<String>,
    /// Originating tool name, for display identity only. Empty is
    /// unspecified.
    tool_name: String,
    /// The parent's tool call that spawned the run, whose place the box
    /// takes. `None` for a run that names none.
    call_id: Option<CallKey>,
    background: bool,
    settings: AgentSettings,
}

/// One sub-agent run whose spawn or message a walk has met and whose end
/// record it has not. Several can be open at once: a background
/// sub-agent's entries interleave with its parent's.
#[derive(Default)]
struct OpenRun {
    /// Whether the run's box was opened. False while every entry of the
    /// run so far was walked without showing, which is what tells a later
    /// shown entry of the run to open it.
    start_delivered: bool,
    /// Text of the run's most recent response: its report while nobody
    /// runs it.
    report: String,
    /// How the run reads while nobody runs it. Every message of the run
    /// decides it afresh (see [`Fold::bracket`]).
    conclusion: SubAgentConclusion,
}

#[derive(Clone)]
struct OpenCall {
    inherited_from: Option<aj_session::ThreadId>,
    name: String,
    args: Value,
}

/// What a walk carries from one entry to the next.
#[derive(Default)]
struct Fold {
    /// Recorded settings on the main path, including silent seeds and
    /// the entries before the shown ones. Sub-agent entries never
    /// contribute.
    recorded_settings: RecordedSettings,
    /// Keep the last complete reply and its settings after releasing messages.
    last_reply: Option<(String, aj_wire::RecordedSettings)>,
    inherited_from: Option<aj_session::ThreadId>,
    /// A fork can answer an inherited call. Match in conversation order
    /// and keep the execution owner from the call, not the result.
    tool_calls: HashMap<(AgentId, String), OpenCall>,
    /// What each agent's accounted operations reported so far. A usage
    /// row shows the total before its own operation.
    usage: HashMap<AgentId, Usage>,
    /// The sub-agent runs without an end record so far.
    open_runs: BTreeMap<usize, OpenRun>,
    /// The runs whose end record the walk has passed.
    ended: HashSet<usize>,
    /// How each sub-agent's run started, updated by its settings entries
    /// and kept after the run closes, so a settings entry that trails the
    /// run still has settings to change.
    spawned: HashMap<usize, SubStart>,
    /// Agents with a message walked. A settings entry shows a notice only
    /// for these: the entries that seed a thread stay silent.
    seen_message: HashSet<AgentId>,
    /// Last goal walked, including entries before the visible window.
    goal_id: Option<String>,
    /// Responses before this position are not counted: the walk started
    /// with what they reported (see [`Self::starting`]).
    counted_from: u64,
}

impl Fold {
    /// The state a walk of a window that starts at `from` starts in:
    /// what the responses before it reported, the main agent's and those
    /// of each sub-agent whose run reaches into the window. The walk
    /// meets some of those responses and counts none of them.
    fn starting(from: u64, main: &Usage, subs: &BTreeMap<usize, Usage>) -> Self {
        let subs = subs
            .iter()
            .map(|(n, usage)| (AgentId::Sub(*n), usage.clone()));
        Self {
            counted_from: from,
            usage: subs.chain([(AgentId::Main, main.clone())]).collect(),
            ..Self::default()
        }
    }

    /// Walk the entries of `log`'s thread at the positions in `range`.
    /// Those after `shown_after` show in `out`.
    fn walk(
        &mut self,
        log: &LogSnapshot,
        range: std::ops::Range<u64>,
        shown_after: u64,
        out: &mut Out,
    ) {
        for (seq, owner, entry) in log.shown_with_owner(range.start, range.end) {
            self.inherited_from = out
                .chat
                .bound_thread
                .and_then(|bound| owner.filter(|owner| *owner != bound));
            let keep = seq > shown_after;
            self.bracket(entry, keep, out);
            self.entry(entry, seq, keep, out);
        }
    }

    /// Check that every sub-agent's entry of `log`'s thread from position
    /// `from` on belongs to a run this walk has met, or follows the spawn
    /// entry that starts its run.
    fn knows_runs(&self, log: &LogSnapshot, from: u64) -> Result<(), UnknownRun> {
        let mut spawned = HashSet::new();
        for (_, entry) in log.shown(from, u64::MAX) {
            let Some(AgentId::Sub(n)) = entry.agent() else {
                continue;
            };
            if matches!(entry.entry, LogEntryKind::SubAgentSpawn { .. }) {
                spawned.insert(n);
            }
            let known = self.open_runs.contains_key(&n) || self.ended.contains(&n);
            if !known && !spawned.contains(&n) {
                return Err(UnknownRun(n));
            }
        }
        Ok(())
    }

    /// State the box of every run without an end record (see
    /// [`ClientView::settle`]). A run with no box is one whose entries all
    /// precede what the view shows, and stays without.
    fn settle(&self, chat: &mut ChatState, live_subs: &BTreeSet<usize>) -> bool {
        let mut changed = false;
        for (n, run) in &self.open_runs {
            let Some(b) = chat.sub_box_mut(*n) else {
                continue;
            };
            // The fork did not inherit this run's execution. Neither a live
            // update nor a partial reply can tell us how the run ended.
            if b.status == SubAgentStatus::AtFork {
                continue;
            }
            if live_subs.contains(n) {
                changed |= b.status != SubAgentStatus::Running;
                b.status = SubAgentStatus::Running;
                b.finished_at = None;
                continue;
            }
            let status = box_status(run.conclusion);
            let report = Some(&run.report);
            changed |= b.status != status || b.report.as_ref() != report;
            b.status = status;
            b.report = report.cloned();
            b.finished_at.get_or_insert_with(Instant::now);
        }
        changed
    }

    /// Open and close the box of a sub-agent's run around its entries,
    /// before `entry` itself shows.
    ///
    /// A spawn or a message of a sub-agent with no run open opens one.
    /// The run's end record closes it for good.
    fn bracket(&mut self, entry: &LogEntry, keep: bool, out: &mut Out) {
        let Some(AgentId::Sub(n)) = entry.agent() else {
            return;
        };
        if let LogEntryKind::SubAgentEnd { conclusion, report } = &entry.entry {
            self.deliver_start(n, keep, out);
            self.open_runs.remove(&n);
            self.ended.insert(n);
            if out.shows(keep, AgentId::Main) {
                end_sub(out.chat, n, report.clone(), *conclusion);
            }
            return;
        }
        // The settings advance also for an entry that does not show: a
        // box opened later starts from them.
        if let Some(start) = self.spawned.get_mut(&n) {
            match &entry.entry {
                LogEntryKind::ModelChange {
                    provider,
                    model_id,
                    context_window,
                } => {
                    start.settings.provider.clone_from(provider);
                    start.settings.model_id.clone_from(model_id);
                    start.settings.context_window = *context_window;
                }
                LogEntryKind::ThinkingChange { level } => {
                    start.settings.thinking.clone_from(level);
                }
                _ => {}
            }
        }
        let spawn = match &entry.entry {
            LogEntryKind::SubAgentSpawn {
                inherit_context: _,
                task,
                tool_name,
                call_id,
                background,
                settings,
            } => Some(SubStart {
                task: task.clone(),
                description: call_id
                    .as_ref()
                    .and_then(|id| {
                        self.tool_calls
                            .get(&(AgentId::Main, id.clone()))
                            .filter(|call| call.inherited_from == self.inherited_from)
                    })
                    .and_then(|call| aj_tools::call_description(&call.args))
                    .map(str::to_owned),
                tool_name: tool_name.clone(),
                call_id: call_id.clone().map(|id| (self.inherited_from, id)),
                background: *background,
                settings: settings.clone(),
            }),
            // A state entry opens no run and no box: a settings change
            // can trail a run that nobody runs any more. A run that goes
            // on opens its box at its next message.
            kind if !kind.is_message() => return,
            _ => None,
        };
        if self.ended.contains(&n) {
            // A later prompt to a finished sub-agent continues its thread
            // and changes no box.
            return;
        }
        let opened = self.open_runs.contains_key(&n);
        let run = self.open_runs.entry(n).or_default();
        if entry.entry.is_message() {
            // Every message of the run decides its conclusion afresh: a
            // response overwrites this from its stop reason (see
            // `capture_sub_report`), while a user or tool-result message
            // leaves the clean end a run cut between inferences
            // deserves.
            run.conclusion = SubAgentConclusion::Completed;
        }
        if opened {
            self.deliver_start(n, keep, out);
            return;
        }
        // A run without a spawn entry opens at its first message, which
        // is the task.
        let start = spawn.or_else(|| self.spawned.get(&n).cloned());
        let start = start.unwrap_or_else(|| SubStart {
            task: subagent_task(entry),
            description: None,
            tool_name: String::new(),
            call_id: None,
            background: false,
            settings: AgentSettings {
                context_window: 0,
                provider: String::new(),
                model_id: String::new(),
                thinking: "off".to_string(),
                thinking_display: String::new(),
                speed: "standard".to_string(),
                verbosity: "default".to_string(),
            },
        });
        run.start_delivered = keep;
        if out.shows(keep, AgentId::Main) {
            start_sub(out.chat, n, start.clone(), self.inherited_from.is_some());
        }
        self.spawned.insert(n, start);
    }

    /// Open run `n`'s box when every entry of the run so far was walked
    /// without showing: the run's spawn is
    /// before what the view shows.
    fn deliver_start(&mut self, n: usize, keep: bool, out: &mut Out) {
        let Some(run) = self.open_runs.get_mut(&n) else {
            return;
        };
        if !keep || run.start_delivered {
            return;
        }
        run.start_delivered = true;
        if let Some(start) = self.spawned.get(&n)
            && out.shows(keep, AgentId::Main)
        {
            start_sub(out.chat, n, start.clone(), self.inherited_from.is_some());
        }
    }

    /// Show what `entry` shows.
    fn entry(&mut self, entry: &LogEntry, seq: u64, keep: bool, out: &mut Out) {
        if entry.thread == ThreadKind::Main {
            // A user message's row keeps the settings recorded before it.
            // Seed entries count like visible changes.
            self.recorded_settings.apply(&entry.entry);
        }
        // The one meta entry with a face: the session's opening notice,
        // on the main agent and ahead of every message.
        if let LogEntryKind::Context { context } = &entry.entry {
            if out.shows(keep, AgentId::Main) {
                out.chat.show_context(context.notice(), &entry.id);
            }
            return;
        }
        // Other meta entries are framing and show nothing.
        let Some(agent) = entry.agent() else {
            return;
        };
        let kind = &entry.entry;
        match kind {
            LogEntryKind::ModelChange {
                provider, model_id, ..
            }
            | LogEntryKind::OracleModelChange { provider, model_id } => {
                let label = match kind {
                    LogEntryKind::OracleModelChange { .. } => "Oracle model",
                    _ => "Model",
                };
                let text = format!("{label} set to {provider}/{model_id}.");
                self.settings_notice(agent, entry, text, keep, out);
            }
            LogEntryKind::AccountChange { provider, account } => {
                let label = match account.as_deref() {
                    None => "Provider default",
                    Some("") => "Unnamed account",
                    Some(label) => label,
                };
                let text = format!("{provider} account: {label}.");
                self.state_notice(agent, entry, text, keep, out);
            }
            LogEntryKind::ThinkingChange { level }
            | LogEntryKind::OracleThinkingChange { level } => {
                let label = match kind {
                    LogEntryKind::OracleThinkingChange { .. } => "Oracle thinking effort",
                    _ => "Thinking effort",
                };
                let text = format!("{label} set to {level}.");
                self.settings_notice(agent, entry, text, keep, out);
            }
            LogEntryKind::SpeedChange { speed } | LogEntryKind::OracleSpeedChange { speed } => {
                let label = match kind {
                    LogEntryKind::OracleSpeedChange { .. } => "Oracle speed",
                    _ => "Speed",
                };
                let text = format!("{label} set to {speed}.");
                self.state_notice(agent, entry, text, keep, out);
            }
            LogEntryKind::VerbosityChange { verbosity }
            | LogEntryKind::OracleVerbosityChange { verbosity } => {
                let label = match kind {
                    LogEntryKind::OracleVerbosityChange { .. } => "Oracle output verbosity",
                    _ => "Output verbosity",
                };
                let text = format!("{label} set to {verbosity}.");
                self.state_notice(agent, entry, text, keep, out);
            }
            // The notice names the keys only.
            LogEntryKind::EnvChange { env } => {
                let keys = env
                    .keys()
                    .map(|key| format!("\"{}\"", key.escape_default()))
                    .collect::<Vec<_>>()
                    .join(", ");
                let text = format!("Environment set to [{keys}].");
                self.state_notice(agent, entry, text, keep, out);
            }
            LogEntryKind::GoalChange { goal } => {
                let next_id = goal.as_ref().map(|goal| goal.id.clone());
                if next_id != self.goal_id
                    && let Some(goal) = goal
                    && out.shows(keep, agent)
                {
                    record_notice(
                        out.chat,
                        agent,
                        NoticeLevel::Info,
                        format!("Goal:\n{}", goal.objective),
                        Some(&entry.id),
                    );
                }
                self.goal_id = next_id;
            }
            // Model-facing or host state. A run's spawn and end show as
            // its box (see `bracket`).
            LogEntryKind::SystemPrompt { .. }
            | LogEntryKind::CodeModeStore { .. }
            | LogEntryKind::Context { .. }
            | LogEntryKind::SubAgentSpawn { .. }
            | LogEntryKind::SubAgentEnd { .. } => {}
            LogEntryKind::CompactionFailed { error, .. } => {
                if out.shows(keep, agent) {
                    let entry = &entry.id;
                    show_compaction_failed(out.chat, out.lifecycle, agent, entry, error.clone());
                }
            }
            LogEntryKind::Compaction {
                tokens_before,
                tokens_after,
                summary,
                usage,
                ..
            } => {
                // One checkpoint carries both spend and reduced occupancy.
                // They describe different populations: the summarizer's
                // request and the model's retained context.
                let usage = self.account_usage(agent, usage);
                if out.shows(keep, agent) {
                    let tokens = (*tokens_before, *tokens_after);
                    show_compaction(
                        out.chat,
                        out.lifecycle,
                        agent,
                        &entry.id,
                        tokens,
                        summary.clone(),
                        usage,
                    );
                }
            }
            LogEntryKind::Message { message } => {
                self.seen_message.insert(agent);
                self.message(agent, message, seq, keep, out);
            }
        }
    }

    fn message(
        &mut self,
        agent: AgentId,
        message: &AgentMessage,
        seq: u64,
        keep: bool,
        out: &mut Out,
    ) {
        match &message.kind {
            AgentMessageKind::Wire(Message::User(_))
            | AgentMessageKind::TaskNotification(_)
            | AgentMessageKind::InternalContext(_) => {
                if out.shows(keep, agent) {
                    // The settings recorded on a prompt's path, for the
                    // main agent's own prompts.
                    let prompt = matches!(message.as_stored_wire(), Some(Message::User(_)));
                    let settings = (agent == AgentId::Main && prompt)
                        .then(|| recorded_settings(self.recorded_settings.clone()));
                    show_message(out.chat, agent, message.clone(), settings);
                }
            }
            AgentMessageKind::Wire(Message::Assistant(response)) => {
                if agent == AgentId::Main
                    && response.stop_reason == StopReason::Stop
                    && response.error.is_none()
                    && let Some(id) = durable_id(message.id())
                {
                    self.last_reply = Some((id, recorded_settings(self.recorded_settings.clone())));
                }
                let shows = out.shows(keep, agent);
                if shows {
                    show_message(out.chat, agent, message.clone(), None);
                }
                self.capture_sub_report(agent, response);
                // Only an inference that completed reports usage. One that
                // failed or was cancelled stored the partial it had, and
                // its retry is what reports. The discriminator cannot be
                // the token counts: a completed response may report zero.
                let completed = response.stop_reason.completed();
                if completed && seq >= self.counted_from {
                    let usage = self.account_usage(agent, &response.usage);
                    if shows {
                        show_usage(out.chat, agent, usage, durable_id(message.id()));
                    }
                }
                // A call's cell belongs after the message that makes it,
                // in the order of the calls, whether or not the call has
                // started. The calls of a response that failed or was
                // cancelled never run, so none gets a cell.
                self.tool_calls(agent, response, completed && shows, out);
            }
            AgentMessageKind::Wire(Message::ToolResult(result)) => {
                self.tool_result(agent, result, keep, out);
            }
            AgentMessageKind::ToolActivity(ToolActivity { message, .. }) => match message {
                Message::ToolResult(result) => self.tool_result(agent, result, keep, out),
                // Audit calls are not inferences: they report no usage and
                // are no sub-agent's report. Their cells open here so an
                // unfinished call stays visible.
                Message::Assistant(calls) => {
                    let shows = out.shows(keep, agent);
                    self.tool_calls(agent, calls, shows, out);
                }
                // A malformed audit payload shows nothing.
                Message::User(_) => {}
            },
        }
    }

    /// Remember the tool calls `message` makes and, with `open`, open
    /// their cells.
    fn tool_calls(
        &mut self,
        agent: AgentId,
        message: &AssistantMessage,
        open: bool,
        out: &mut Out,
    ) {
        for block in &message.content {
            let AssistantContent::ToolCall(call) = block else {
                continue;
            };
            let known = OpenCall {
                inherited_from: self.inherited_from,
                name: call.name.clone(),
                args: call.arguments.clone(),
            };
            self.tool_calls.insert((agent, call.id.clone()), known);
            if open {
                let (id, name) = (call.id.clone(), call.name.clone());
                // A live start may already have opened this cell. Only a
                // finished cell belongs to a previous use of the ID.
                let key = (self.inherited_from, id);
                if let Some(&row) = out
                    .chat
                    .render
                    .get(&agent)
                    .and_then(|r| r.tool_index.get(&key))
                    && let Some(cell) = out.chat.tool_entry_mut(agent, row)
                    && matches!(cell.status, ToolStatus::Done { .. })
                {
                    out.chat
                        .render
                        .entry(agent)
                        .or_default()
                        .tool_index
                        .remove(&key);
                }
                start_tool(out.chat, agent, key, name, call.arguments.clone());
            }
        }
    }

    /// Finish the cell of the call `result` answers. The stored details
    /// are resolved through the session's codec, and the result's text
    /// stands in for details that are absent or malformed.
    fn tool_result(
        &mut self,
        agent: AgentId,
        result: &ToolResultMessage,
        keep: bool,
        out: &mut Out,
    ) {
        let key = (agent, result.tool_call_id.clone());
        // A call is answered once, so its result takes what was kept of
        // it. An empty id names no call: calls that share it are told
        // apart by nothing, and the last one's stays.
        let call = match key.1.is_empty() {
            true => self.tool_calls.get(&key).cloned(),
            false => self.tool_calls.remove(&key),
        };
        if !out.shows(keep, agent) {
            return;
        }
        // A call that is not held (a truncated log) gets a generic name
        // and, in a cell made for the result, no arguments.
        let owner = call
            .as_ref()
            .map_or(self.inherited_from, |call| call.inherited_from);
        let id = (owner, key.1);
        let tool = call.as_ref().map_or("tool", |call| &call.name).to_string();
        let details = result.details.as_ref();
        let details = details
            .and_then(|value| resolve_tool_details(value, &result.content))
            .unwrap_or_else(|| text_fallback(&tool, &result.content));
        if let Some(call) = call {
            start_tool(out.chat, agent, id.clone(), call.name, call.args);
        }
        let content = Arc::from(result.content.clone().into_boxed_slice());
        end_tool(out.chat, agent, id, tool, details, content, result.is_error);
    }

    /// A spawned sub-agent's model and thinking changes show with its
    /// settings, also before its first message. Other state entries keep
    /// the seed gate of [`Self::state_notice`].
    fn settings_notice(
        &self,
        agent: AgentId,
        entry: &LogEntry,
        text: String,
        keep: bool,
        out: &mut Out,
    ) {
        let own = matches!(
            entry.entry,
            LogEntryKind::ModelChange { .. } | LogEntryKind::ThinkingChange { .. }
        );
        if own
            && let AgentId::Sub(n) = agent
            && let Some(start) = self.spawned.get(&n)
        {
            if out.shows(keep, agent) {
                let footers = &mut out.chat.footers;
                footers.note_settings(agent, start.settings.clone());
                record_notice(out.chat, agent, NoticeLevel::Info, text, Some(&entry.id));
            }
        } else {
            self.state_notice(agent, entry, text, keep, out);
        }
    }

    /// Show the notice of a state entry, when a message precedes it on
    /// its thread.
    fn state_notice(
        &self,
        agent: AgentId,
        entry: &LogEntry,
        text: String,
        keep: bool,
        out: &mut Out,
    ) {
        if self.seen_message.contains(&agent) && out.shows(keep, agent) {
            record_notice(out.chat, agent, NoticeLevel::Info, text, Some(&entry.id));
        }
    }

    /// Take `response`'s text as its sub-agent run's report and its stop
    /// reason as the run's conclusion, for a run that is open. Both
    /// overwrite: the last response of a run speaks for it.
    fn capture_sub_report(&mut self, agent: AgentId, response: &AssistantMessage) {
        let AgentId::Sub(n) = agent else { return };
        let Some(run) = self.open_runs.get_mut(&n) else {
            return;
        };
        run.report = response_text(response);
        // A run without an end record tells a failed, truncated or
        // interrupted run from a clean one by its last response. That
        // one stops on `ToolUse` only when the run was interrupted before
        // its tools answered.
        run.conclusion = match response.stop_reason {
            StopReason::Length => SubAgentConclusion::Truncated,
            StopReason::Error | StopReason::Aborted | StopReason::ToolUse => {
                SubAgentConclusion::Failed
            }
            StopReason::Stop => SubAgentConclusion::Completed,
        };
    }

    /// The usage row of an operation that reported `delta`: the agent's
    /// total before it, and the delta, which then joins the total.
    fn account_usage(&mut self, agent: AgentId, delta: &Usage) -> TokenUsage {
        let accumulated = self.usage.entry(agent).or_default();
        let usage = TokenUsage {
            accumulated_input: accumulated.input,
            turn_input: delta.input,
            accumulated_output: accumulated.output,
            turn_output: delta.output,
            accumulated_cache_write: accumulated.cache_write,
            turn_cache_write: delta.cache_write,
            accumulated_cache_read: accumulated.cache_read,
            turn_cache_read: delta.cache_read,
        };
        accumulated.accumulate(delta);
        usage
    }
}

/// The text blocks of `response`, concatenated.
fn response_text(response: &AssistantMessage) -> String {
    let blocks = response.content.iter();
    let texts = blocks.filter_map(|block| match block {
        AssistantContent::Text(text) => Some(text.text.as_str()),
        _ => None,
    });
    texts.collect()
}

/// Details for a result that stored none this build reads: the tool's
/// name as the summary and the result's text as the body, with a
/// `[image: <mime>]` line for each image.
fn text_fallback(tool_name: &str, content: &[UserContent]) -> ToolDetails {
    let mut body = String::new();
    for block in content {
        match block {
            UserContent::Text(t) => body.push_str(&t.text),
            UserContent::Image(img) => {
                if !body.is_empty() && !body.ends_with('\n') {
                    body.push('\n');
                }
                body.push_str(&format!("[image: {}]", img.mime_type));
                body.push('\n');
            }
        }
    }
    // A trailing newline comes from an image line. The renderer adds its
    // own separation.
    if body.ends_with('\n') {
        body.pop();
    }
    ToolDetails::Text {
        summary: tool_name.to_string(),
        body,
    }
}

/// A sub-agent's task as its first message states it, for a run without
/// a spawn entry: the text of the user prompt, empty for any other shape.
fn subagent_task(entry: &LogEntry) -> String {
    let LogEntryKind::Message { message } = &entry.entry else {
        return String::new();
    };
    let Some(Message::User(u)) = message.as_stored_wire() else {
        return String::new();
    };
    let texts = u.content.iter().filter_map(|block| match block {
        UserContent::Text(t) => Some(t.text.as_str()),
        UserContent::Image(_) => None,
    });
    texts.collect()
}

/// The settings an entry recorded, as a user message's row keeps them.
fn recorded_settings(settings: RecordedSettings) -> aj_wire::RecordedSettings {
    aj_wire::RecordedSettings {
        oracle_model: settings
            .oracle_model
            .map(|(api, name)| aj_wire::RecordedModel { api, name }),
        oracle_thinking: settings.oracle_thinking,
        oracle_speed: settings.oracle_speed,
        oracle_verbosity: settings.oracle_verbosity,
        model: settings
            .model
            .map(|(api, name)| aj_wire::RecordedModel { api, name }),
        thinking: settings.thinking,
        speed: settings.speed,
        verbosity: settings.verbosity,
        accounts: settings.accounts,
    }
}

// ---- What an entry shows, as operations on the model ---------------------
//
// The walk above is made of these. An entry is given once, by position,
// so each appends its row. What a live event and an entry both speak of
// meets in one row found by a key: a call's cell and a sub-agent's box by
// the call id and the sub-agent, a response's row through the slot its
// stream opened, a notice by its entry.

/// A stored message: a prompt, a response, a task notification or host
/// context with a notice. A tool result shows in its call's cell and
/// makes no row here.
fn show_message(
    state: &mut ChatState,
    agent_id: AgentId,
    message: AgentMessage,
    recorded_settings: Option<aj_wire::RecordedSettings>,
) {
    // A message's id is its entry's.
    let message_id = durable_id(message.id());
    match message.kind {
        AgentMessageKind::InternalContext(context) => {
            if let Some(notice) = context.notice {
                let (level, origin) = (NoticeLevel::Info, message_id.as_deref());
                record_notice(state, agent_id, level, notice, origin);
            }
        }
        AgentMessageKind::Wire(Message::User(user)) => {
            show_user(state, agent_id, user, message_id, recorded_settings);
        }
        AgentMessageKind::Wire(Message::Assistant(assistant)) => {
            show_assistant(state, agent_id, assistant, message_id);
        }
        AgentMessageKind::Wire(Message::ToolResult(_)) | AgentMessageKind::ToolActivity(_) => {}
        AgentMessageKind::TaskNotification(notification) => {
            show_task_notification(state, agent_id, notification, message_id);
        }
    }
}

/// The usage row of the response or checkpoint `source_entry`, which
/// also moves the agent's footer.
fn show_usage(
    state: &mut ChatState,
    agent_id: AgentId,
    usage: TokenUsage,
    source_entry: Option<String>,
) {
    state.footers.record_round_usage(agent_id, &usage);
    append_usage_row(state, agent_id, usage, source_entry);
}

/// The start of sub-agent `n`'s run: its transcript, its footer and its
/// box in the main agent's transcript.
///
/// A box the model holds for `n` already is left as it is.
fn start_sub(state: &mut ChatState, n: usize, start: SubStart, inherited: bool) {
    let (parent, child) = (AgentId::Main, AgentId::Sub(n));
    state.transcripts.entry(child).or_default();
    if !state.sub_boxes.contains_key(&n) {
        let kind = EntryKind::SubAgent(SubAgentEntry {
            child: n,
            task: start.task,
            description: start.description,
            tool_name: start.tool_name,
            status: if inherited {
                SubAgentStatus::AtFork
            } else {
                SubAgentStatus::Running
            },
            report: None,
            started_at: Instant::now(),
            finished_at: None,
            background: start.background,
            latest_activity: None,
        });
        // The box stands for the call that spawned the run, so it takes
        // the call's place among its message's calls.
        let slot = start.call_id;
        let slot = slot.and_then(|call| take_slot(state, parent, &call));
        let transcript = state.transcripts.entry(parent).or_default();
        let id = match slot {
            Some(id) => {
                transcript.place(id, kind);
                id
            }
            None => transcript.append(kind),
        };
        state.sub_boxes.insert(n, (parent, id));
    }
    // The child's footer shows its model line from its settings.
    state.footers.note_settings(child, start.settings);
}

/// The end of sub-agent `n`'s run: its box is concluded with `report`.
fn end_sub(state: &mut ChatState, n: usize, report: String, conclusion: SubAgentConclusion) {
    if let Some(b) = state.sub_box_mut(n) {
        b.status = box_status(conclusion);
        b.report = Some(report);
        b.finished_at = Some(Instant::now());
    }
}

/// How a box reads for a run that concluded as `conclusion`.
fn box_status(conclusion: SubAgentConclusion) -> SubAgentStatus {
    match conclusion {
        SubAgentConclusion::Completed => SubAgentStatus::Done,
        SubAgentConclusion::Truncated => SubAgentStatus::Truncated,
        SubAgentConclusion::Failed => SubAgentStatus::Failed,
    }
}

/// A compaction that failed: it ends the compaction in flight and shows
/// a warning.
fn show_compaction_failed(
    state: &mut ChatState,
    lifecycle: &mut AgentLifecycle,
    agent_id: AgentId,
    entry: &str,
    error: String,
) {
    lifecycle.clear_compacting(agent_id);
    state.compaction_phase.remove(&agent_id);
    let text = format!("Compaction failed: {error}");
    record_notice(state, agent_id, NoticeLevel::Warning, text, Some(entry));
}

/// A compaction's checkpoint: it ends the compaction in flight and shows
/// the summary row, keyed by `entry`, with what the summarizer spent.
/// `tokens` is the estimated context occupancy before and after, as the
/// checkpoint stores it. One stored without the latter leaves the footer
/// to the next response's usage.
fn show_compaction(
    state: &mut ChatState,
    lifecycle: &mut AgentLifecycle,
    agent_id: AgentId,
    entry: &str,
    (tokens_before, tokens_after): (u64, Option<u64>),
    summary: String,
    usage: TokenUsage,
) {
    lifecycle.clear_compacting(agent_id);
    state.compaction_phase.remove(&agent_id);
    let row = CompactionEntry {
        tokens_before,
        tokens_after,
        summary,
        entry: Some(entry.to_owned()),
    };
    let transcript = state.transcripts.entry(agent_id).or_default();
    transcript.append(EntryKind::Compaction(row));
    append_usage_row(state, agent_id, usage, Some(entry.to_owned()));
    // Summarizer spend does not describe the retained model context.
    if let Some(tokens_after) = tokens_after {
        state.footers.set_context_tokens(agent_id, tokens_after);
    }
}

/// A user's message: its row, with the settings recorded before it.
fn show_user(
    state: &mut ChatState,
    agent_id: AgentId,
    user: UserMessage,
    message_id: Option<String>,
    recorded_settings: Option<aj_wire::RecordedSettings>,
) {
    let text = joined_user_text(&user.content);
    if text.is_empty() {
        return;
    }
    state
        .transcripts
        .entry(agent_id)
        .or_default()
        .append(EntryKind::User(UserEntry {
            message_id,
            content: user.content,
            recorded_settings,
        }));
}

/// A task notification: its typed row, which a view renders as an
/// outcome-tinted bubble rather than a user prompt.
fn show_task_notification(
    state: &mut ChatState,
    agent_id: AgentId,
    notification: TaskNotification,
    message_id: Option<String>,
) {
    state
        .transcripts
        .entry(agent_id)
        .or_default()
        .append(EntryKind::TaskNotification(TaskNotificationEntry {
            message_id,
            label: notification.label,
            kind: notification.kind,
            outcome: notification.outcome,
            body: notification.body,
        }));
}

/// The durable identity of a wire id, or `None` when it has none.
///
/// An empty id is never an identity: several messages can carry one (a
/// message deserialized outside the log's backfill path), so keying on it
/// would alias unrelated rows.
fn durable_id(id: &str) -> Option<String> {
    (!id.is_empty()).then(|| id.to_string())
}

/// Append the usage row of the response or checkpoint `source_entry`.
fn append_usage_row(
    state: &mut ChatState,
    agent_id: AgentId,
    usage: TokenUsage,
    source_entry: Option<String>,
) {
    let row = RoundUsageEntry {
        agent_id,
        usage,
        source_entry,
    };
    let transcript = state.transcripts.entry(agent_id).or_default();
    transcript.append(EntryKind::RoundUsage(row));
}

/// A response: finalize the row its stream painted, or make its row, then
/// show the error it carries.
fn show_assistant(
    state: &mut ChatState,
    agent_id: AgentId,
    assistant: AssistantMessage,
    message_id: Option<String>,
) {
    // A failed turn carries its error in-band on the stored response.
    // It is rendered here, so it lands in transcript order right after
    // the turn's partial content rather than out-of-band from the turn's
    // return value.
    //
    // Cancellations are confirmed on the turn-completion path (a
    // cancel can return without an aborted response), so every abort
    // shape is skipped here to avoid a duplicate notice.
    let is_abort = matches!(assistant.stop_reason, StopReason::Aborted)
        || assistant
            .error
            .as_ref()
            .is_some_and(|e| e.category == ErrorCategory::Aborted);
    let error_line = if is_abort {
        None
    } else if let Some(err) = &assistant.error {
        Some(format!("Error: {}", err.message))
    } else if matches!(assistant.stop_reason, StopReason::Error) {
        Some("Error: the model stream failed".to_string())
    } else {
        None
    };

    // Two cases share this path:
    //
    // 1. Live streaming already opened the entry through the painting
    //    `MessageUpdate`s. The stored response replaces the last
    //    partial (self-healing any dropped update) and unbinds the
    //    streaming target.
    //
    // 2. Nothing was streamed to this client, so no entry exists. One
    //    is made from the stored response, but only when it carries at
    //    least one Text / Thinking block: tool-use-only messages render
    //    entirely through the tool cells, and an empty assistant entry
    //    would add a spurious gap.
    let has_renderable = assistant
        .content
        .iter()
        .any(|b| matches!(b, AssistantContent::Text(_) | AssistantContent::Thinking(_)));
    // The sub-agent box renders its report, sourced from the sub's latest
    // response, so capture that text before `assistant` moves into the
    // transcript entry below. Only sub-agents need it.
    let is_sub = matches!(agent_id, AgentId::Sub(_));
    let conclusion: Option<String> = is_sub.then(|| response_text(&assistant));
    // The row the response's stream opened, which this entry finalizes
    // and releases.
    let target = state
        .render
        .get_mut(&agent_id)
        .and_then(|r| r.current_assistant.take());
    // Defensive: a target that no longer resolves to an assistant entry
    // falls through to the append below, so a stored response always
    // lands somewhere renderable. Nothing produces that state today
    // (quiesce drops only unfinalized entries, and it clears the
    // streaming slot that names them in the same pass).
    let target = target.filter(|&id| {
        matches!(
            state.transcript(agent_id).and_then(|t| t.get(id)),
            Some(entry) if matches!(entry.kind, EntryKind::Assistant(_))
        )
    });
    match target {
        Some(id) => {
            if let Some(EntryKind::Assistant(entry)) = entry_kind_mut(state, agent_id, id) {
                entry.message = assistant;
                entry.finalized = true;
                entry.message_id = message_id.clone();
            }
        }
        None if has_renderable => {
            state
                .transcripts
                .entry(agent_id)
                .or_default()
                .append(EntryKind::Assistant(AssistantEntry {
                    message_id: message_id.clone(),
                    message: assistant,
                    finalized: true,
                }));
        }
        None => {}
    }
    // A sub-agent's box renders its report, not the sub's transcript, so keep
    // the report fresh from the sub's latest conclusion while it runs.
    //
    // We refresh only while the box is `Running`. A box whose run ended
    // has the report its end carries, and showing the sub-agent's earlier
    // history must leave it: a tool-concluding or interleaved sub's last
    // response in thread order differs from that report. A prompt to a
    // sub-agent whose run ended leaves the box as it is, so its messages
    // do not reach the report either.
    //
    // The report tracks the last response's text even when empty, as
    // `Fold::capture_sub_report` does, so a tool-concluding sub shows a
    // thin box. We keep the last non-empty `latest_activity` line though.
    if let AgentId::Sub(n) = agent_id
        && let Some(conclusion) = conclusion
        && let Some(b) = state.sub_box_mut(n)
        && b.status == SubAgentStatus::Running
    {
        if !conclusion.is_empty() {
            b.latest_activity = Some(one_line(&conclusion));
        }
        b.report = Some(conclusion);
    }
    if let Some(line) = error_line {
        // The row names the response it is the error of. Nothing else
        // speaks of that error, so it is appended and not looked up.
        let row = NoticeEntry {
            level: NoticeLevel::Error,
            text: line,
            entry: message_id,
        };
        let transcript = state.transcripts.entry(agent_id).or_default();
        transcript.append(EntryKind::Notice(row));
    }
}

/// Collapse `s`'s runs of whitespace into single spaces, yielding one line.
/// Used for the sub-agent box's single-line latest-activity string.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
#[path = "entries_tests.rs"]
mod tests;
