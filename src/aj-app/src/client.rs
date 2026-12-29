//! Client-side fold of one session's frame stream: attach blocks, epoch
//! adoption, the entries the client was given, and live application.
//!
//! [`SessionClient`] is the consumer contract a session host has to
//! satisfy. A host sends committed state as entries, by position: in an
//! attach block, in pages of earlier history, and one frame per commit.
//! The client gives them to a [`ClientView`], which puts what they show into
//! the chat model, the same way whenever it was given them, and keeps no
//! message it has shown. What is in
//! flight (stream deltas, tool progress, notices) arrives as
//! events and is folded on top.
//!
//! The client also keeps the state no entry carries: the session's epoch,
//! its position, which agents run as the latest `state` frame said, and
//! the settings. The queue and
//! background-task snapshots a remote frontend cannot read off live handles
//! go into [`ChatState`], which is what every frontend renders from.
//!
//! [`ChatState`] stays outside the client. A frontend can hold it behind
//! widgets it cannot repoint, so the fold takes it as a parameter.
//!
//! Host-level frames are deliberately not this type's business. `list`
//! and `heartbeat` carry no `session` field, so they belong to
//! whatever owns the session directory and the connection, not to one
//! session's fold. Unknown frame kinds never arrive here at all:
//! `aj-wire` decodes them into `DecodedFrame::Unknown`, which an endpoint
//! client discards (only a gateway forwards them).
//!
//! Nothing in the fold can fail. A frame is either applied or dropped, so
//! no operation here returns a `Result`.

use std::collections::BTreeSet;

use aj_agent::events::{AgentEvent, AgentId, AgentSettings};
use aj_wire::{AgentQueue, Cursor, DecodedAgentEvent, Frame};

use crate::chat::{ChatState, ClientView, Redraw, reduce};
use crate::host::PERSISTENCE_FAILED_CODE;
use crate::session::AgentLifecycle;

/// The `error` code a gateway answers for a session whose host it cannot
/// reach. Transient: the host's return is announced with `reset`.
pub const HOST_UNREACHABLE_CODE: &str = "host_unreachable";

/// Why a block without `start` cannot be used by a client that holds
/// nothing of the thread.
const NO_START: &str = "the host's block does not say where it starts";

/// Why a session is withheld and what can ask for it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A rival writer holds the session. Only an explicit user retry reopens it.
    Locked,
    /// The gateway cannot reach the session's host. The `reset` it sends when
    /// the host returns asks again, and the attachment is kept for that.
    Unreachable,
    /// Other codes, including unknown ones, recover when the row leaves and returns.
    Other,
}

impl Refusal {
    /// Classify a peer refusal. Unknown codes use directory-return recovery.
    pub fn from_code(code: &str) -> Self {
        match code {
            "locked" => Self::Locked,
            HOST_UNREACHABLE_CODE => Self::Unreachable,
            _ => Self::Other,
        }
    }
}

/// Where the client stands relative to an attach block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attach {
    /// Outside any block. Every frame is a live one.
    ///
    /// Where a block ends, whether its `caught_up` committed it, a refusal
    /// answered instead or the client could not use it, and where a
    /// client starts. So this says nothing on its
    /// own about whether the client holds an attachment.
    Live,
    /// Inside a block, from the `state` frame that opens it. Its entries
    /// are held and shown together, because the block is atomic: its
    /// `caught_up` commits it.
    Applying,
}

/// What the client knows of the attach block it is applying.
#[derive(Debug, Default)]
struct Block {
    /// Whether the chat was emptied for this block: it builds the
    /// transcript afresh and does not extend the one on screen.
    fresh: bool,
    /// Where the block's entries start to show, when it starts afresh.
    shown_from: Option<u64>,
    /// The notice of a session that is not stored yet, as the block's
    /// opening `state` carried it.
    draft_context: Option<String>,
}

/// Client-side bookkeeping for one attached session.
///
/// Frames are applied through [`SessionClient::apply`], which folds them
/// into a caller-owned [`ChatState`]. Everything else here is the state a
/// remote frontend needs and cannot derive from the transcript.
pub struct SessionClient {
    session: String,
    thread: Option<aj_session::ThreadId>,
    lifecycle: AgentLifecycle,
    /// The entries the client was given under its epoch, and how far it
    /// has shown them. `None` until a block
    /// that starts afresh arrives, and after the attachment is dropped.
    view: Option<ClientView>,
    /// The sub-agents the latest `state` frame said have a turn in flight
    /// or an unfinished foreground assignment: the ones whose run goes on
    /// (see [`ClientView::settle`]).
    live_subs: BTreeSet<usize>,
    block: Block,
    /// The agent the chat showed when it was reset for a block that starts
    /// afresh in the epoch the client is in. Such a block shows the same
    /// thread again, so the chat views this agent again once the block
    /// commits, when the block shows it. A block of another history drops
    /// it: the view is the main agent's then.
    viewed: Option<AgentId>,
    /// The epoch adopted from the last attach block, `None` until the
    /// first one arrives and again after a refusal that drops the attachment.
    /// Session-scoped frames from any other epoch are dropped.
    epoch: Option<String>,
    /// Position of the last entry the client was given: every entry of
    /// its thread up to it is applied. It is what a re-attach offers.
    position: Option<u64>,
    attach: Attach,
    settings: Option<AgentSettings>,
    oracle_settings: Option<AgentSettings>,
    working: bool,
    /// Live Main outcome. Completion and failure remain until acknowledged.
    /// Waiting survives acknowledgment so a yielded goal still reads as idle.
    turn_outcome: Option<aj_wire::TurnOutcome>,
    /// Whether this client observed Main's turn start live, so that the
    /// turn's outcome is one to announce. The `AgentStart` event is that
    /// moment, and is reliable: a `state` that says `working` is lossy and
    /// a short turn's may never arrive.
    awaiting_turn_outcome: bool,
    first_attach_settings: Option<AgentSettings>,
    /// The host-side credential warning carried by the first attach's opening
    /// state, for a frontend to fold once after Caught. A reconnect may carry a
    /// newer answer, but repeating startup warnings on every reconnect is more
    /// noise than help; explicit account actions report their own outcome.
    first_attach_credential_warning: Option<String>,
    /// Whether the block being applied opened on an interrupted turn.
    opening_turn_interrupted: bool,
    /// A committed fresh block owes interruption presentation after the
    /// frontend's startup warnings, before it applies post-Caught events.
    attach_interruption_notice: bool,
    saw_first_attach: bool,
    needs_reattach: bool,
    /// A refusal cleared the epoch while leaving last-known chat visible. The
    /// next block replaces that cache and restores this exact local error ahead
    /// of the new authoritative backfill.
    refusal_error: Option<String>,
    /// Refused, and nothing is asking again yet, carrying the reason so the
    /// directory knows which edge re-asks.
    ///
    /// Set by the `error` arm of [`Self::apply`], which is the one place that
    /// learns a refusal happened, and cleared by [`Self::owe_reattach`] and
    /// [`Self::attach_requested`]. Held here rather than derived from the epoch
    /// because a refusal after an earlier one moves nothing else: the client is
    /// already following nothing, so there is no transition left to read, and a
    /// session refused twice would look attached to anything watching for one.
    withheld: Option<Refusal>,
}

impl SessionClient {
    /// A client that has attached nothing yet.
    pub fn new(session: String) -> Self {
        Self {
            session,
            thread: None,
            lifecycle: AgentLifecycle::default(),
            view: None,
            live_subs: BTreeSet::new(),
            block: Block::default(),
            viewed: None,
            epoch: None,
            position: None,
            attach: Attach::Live,
            settings: None,
            oracle_settings: None,
            working: false,
            turn_outcome: None,
            awaiting_turn_outcome: false,
            first_attach_settings: None,
            first_attach_credential_warning: None,
            opening_turn_interrupted: false,
            attach_interruption_notice: false,
            saw_first_attach: false,
            needs_reattach: false,
            refusal_error: None,
            withheld: None,
        }
    }

    /// Last completed main reply in loaded history and the settings at that entry.
    pub fn last_reply(&self) -> Option<(String, aj_wire::ThreadSettings)> {
        self.view.as_ref()?.last_reply()
    }

    /// The session these frames belong to.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// A fold permanently addressed to one stored Main thread.
    pub fn for_thread(address: aj_wire::ThreadAddress) -> Self {
        let mut client = Self::new(address.session);
        client.thread = Some(address.thread);
        client
    }

    pub fn thread(&self) -> Option<aj_session::ThreadId> {
        self.thread
    }

    pub fn address(&self) -> Option<aj_wire::ThreadAddress> {
        self.thread.map(|thread| aj_wire::ThreadAddress {
            session: self.session.clone(),
            thread,
        })
    }

    /// Record that a stream naming this session was opened.
    ///
    /// Satisfies [`Self::needs_reattach`] and ends a withheld state, since this
    /// is something asking again, which is the one condition [`Self::withheld`]
    /// tracks. It changes nothing about how frames fold: the peer answers with
    /// a block whose opening `state` says it is one, or with an `error`.
    pub fn attach_requested(&mut self) {
        self.needs_reattach = false;
        self.withheld = None;
    }

    /// Fold one frame, updating `chat` and the client's own bookkeeping.
    ///
    /// The frame is consumed so its payloads move into the model instead
    /// of being cloned, as [`reduce`] does. Frames for another session or
    /// from another epoch are dropped. After a successful CaughtUp, present
    /// [`Self::take_attach_interruption_notice`] after any frontend startup
    /// rows and before applying the next frame.
    /// A creation-only view can learn its thread from the runtime epoch it
    /// already follows. It never follows another epoch or changes a bound ID.
    pub fn accepts_initial_binding(&self, frame: &Frame) -> bool {
        if self.thread.is_some()
            || frame.thread().is_none()
            || frame.session() != Some(self.session.as_str())
        {
            return false;
        }
        match frame {
            Frame::State {
                opens_block: true, ..
            } => true,
            Frame::Event { epoch, .. }
            | Frame::Entries { epoch, .. }
            | Frame::State { epoch, .. }
            | Frame::CaughtUp { epoch, .. } => !self.needs_reattach && self.epoch_matches(epoch),
            _ => false,
        }
    }

    pub fn apply(&mut self, chat: &mut ChatState, frame: Frame) -> Redraw {
        if frame
            .session()
            .is_some_and(|session| session != self.session)
        {
            return Redraw(false);
        }
        match (self.thread, frame.thread()) {
            (Some(expected), Some(actual)) if expected != actual => return Redraw(false),
            (Some(_), None) if !matches!(frame, Frame::Reset { .. } | Frame::Error { .. }) => {
                return Redraw(false);
            }
            (None, Some(thread)) if self.accepts_initial_binding(&frame) => {
                self.thread = Some(thread);
            }
            (None, Some(_)) => return Redraw(false),
            _ => {}
        }
        chat.bound_thread = self.thread;
        match frame {
            Frame::Event {
                session,
                epoch,
                event,
                ..
            } => {
                if !self.is_ours(&session) || !self.epoch_matches(&epoch) {
                    return Redraw(false);
                }
                // What a block's entries show comes before anything else
                // the block carries.
                let shown = self.show_block(chat);
                // An event type this build does not know is skipped.
                let DecodedAgentEvent::Known(known) = event else {
                    return shown;
                };
                let event = known.into_value();
                if self.attach == Attach::Live
                    && matches!(
                        event,
                        AgentEvent::AgentStart {
                            agent_id: AgentId::Main,
                            ..
                        }
                    )
                {
                    self.awaiting_turn_outcome = true;
                    self.turn_outcome = None;
                }
                if let AgentEvent::QueueUpdate {
                    agent_id,
                    steering,
                    follow_up,
                } = &event
                {
                    // The reducer treats this event as a pure redraw ping and
                    // drops the payload, so the snapshot is kept here instead.
                    // This is the single writer of the chat's queue model, which
                    // is what every frontend's pending box renders.
                    chat.note_queue(AgentQueue {
                        agent_id: *agent_id,
                        steering: steering.clone(),
                        follow_up: follow_up.clone(),
                    });
                }
                let redraw = reduce(chat, &mut self.lifecycle, event);
                Redraw(shown.0 || redraw.0)
            }
            Frame::Entries {
                session,
                epoch,
                start,
                entries,
                ..
            } => {
                if !self.is_ours(&session) || !self.epoch_matches(&epoch) {
                    return Redraw(false);
                }
                let last = entries.last_seq();
                let entries = match entries.read() {
                    Ok(entries) => entries,
                    Err(error) => {
                        // An entry this build cannot read. Showing the
                        // rest would show a session with a hole.
                        tracing::warn!(%session, "an entry could not be read: {error}");
                        return self.give_up(chat, "it was written by a newer aj. Update aj");
                    }
                };
                if self.attach == Attach::Applying {
                    if let Some(start) = start {
                        // The block starts afresh, whatever the client
                        // offered, so nothing held or shown so far stays.
                        if !self.block.fresh {
                            self.reset_in_epoch(chat);
                            self.block.fresh = true;
                        }
                        self.position = None;
                        self.block.shown_from = Some(start.shown_from);
                        self.view = Some(ClientView::new(self.session.clone(), &start));
                    }
                    return match self.hold(entries) {
                        Ok(()) => Redraw(false),
                        Err(why) => self.give_up_unexpected(chat, why),
                    };
                }
                // A commit. Its entries show at once.
                let messaged: std::collections::HashSet<AgentId> = entries
                    .entries
                    .iter()
                    .filter(|placed| {
                        matches!(placed.entry.entry, aj_session::LogEntryKind::Message { .. })
                    })
                    .map(|placed| placed.entry.agent_id.map_or(AgentId::Main, AgentId::Sub))
                    .collect();
                if self.hold(entries).is_err() {
                    // The client no longer follows its session. A block
                    // that starts afresh tells it every thread again.
                    self.lose_track();
                    return Redraw(true);
                }
                let view = self.view.as_mut().expect("held above");
                let Ok(redraw) = view.show(chat, &mut self.lifecycle, &self.live_subs) else {
                    // An entry of a sub-agent's run from before what the
                    // client was given. A block that starts afresh now
                    // carries the run.
                    self.lose_track();
                    return Redraw(true);
                };
                if let Some(last) = last {
                    self.position = Some(self.position.map_or(last, |at| at.max(last)));
                    chat.note_log_end(last);
                }
                // A response's entry finalized its partial. What is still a
                // partial of an agent whose message was committed was cut off
                // mid-stream: it is no entry, and nothing is kept of it.
                for agent in messaged {
                    chat.drop_partials(agent);
                }
                redraw
            }
            Frame::State {
                session,
                epoch,
                opens_block,
                working,
                turn_outcome,
                turn_interrupted,
                settings,
                oracle_settings,
                goal,
                credential_warning,
                sub_agents,
                task_notifications,
                draft_context,
                ..
            } => {
                if !self.is_ours(&session) {
                    return Redraw(false);
                }
                // Only the frame says whether it opens a block. The host sends
                // `state` on every change as well, and one of those must
                // neither adopt an epoch nor quiesce.
                if opens_block {
                    self.open_attach_block(chat, epoch);
                    self.opening_turn_interrupted = turn_interrupted;
                } else if !self.epoch_matches(&epoch) {
                    return Redraw(false);
                }
                if opens_block && !self.saw_first_attach {
                    self.first_attach_settings = Some(settings.clone());
                    self.first_attach_credential_warning = credential_warning.clone();
                }
                // The host is authoritative for all of these, at every
                // emission: none is derivable from entries. Which agents
                // run is this frame's answer and nothing else's, so a
                // frame that was lost or coalesced leaves nothing to
                // repair: the next one says it whole.
                chat.footers_mut()
                    .note_settings(AgentId::Main, settings.clone());
                chat.note_task_notifications(task_notifications);
                self.lifecycle.set_running(working, &sub_agents.running);
                let goal_working = working || !sub_agents.running.is_empty();
                let aj_wire::LiveSubAgents { running, assigned } = sub_agents;
                self.live_subs = running.into_iter().chain(assigned).collect();
                // A block's entries show with its `caught_up`, and are
                // settled then.
                if self.attach == Attach::Live {
                    if let Some(view) = self.view.as_mut() {
                        let _ = view.settle(chat, &self.live_subs);
                    }
                    self.show_draft_context(chat, draft_context.as_deref());
                } else {
                    // A block's rows show with its entries.
                    self.block.draft_context = draft_context;
                }
                self.settings = Some(settings);
                self.oracle_settings = oracle_settings;
                chat.note_goal(goal, goal_working, std::time::Instant::now());
                if opens_block {
                    self.awaiting_turn_outcome = false;
                    self.turn_outcome = None;
                } else if self.attach == Attach::Live {
                    if working {
                        self.awaiting_turn_outcome = true;
                        self.turn_outcome = None;
                    } else if self.awaiting_turn_outcome {
                        self.turn_outcome = turn_outcome;
                        self.awaiting_turn_outcome = false;
                    }
                }
                // Waiting is current runtime state, not an attention signal.
                // Preserve it through attach and its post-CaughtUp repair so
                // an active but yielded goal does not look like ongoing work.
                if !working && turn_outcome == Some(aj_wire::TurnOutcome::Waiting) {
                    self.turn_outcome = turn_outcome;
                }
                self.working = working;
                Redraw(true)
            }
            Frame::CaughtUp {
                session,
                epoch,
                last_seq,
                tasks,
                queues,
                ..
            } => {
                // Only an opened block ends here. A `caught_up` outside one
                // names a position whose entries the client never applied, and
                // committing it would silently skip them.
                if !self.is_ours(&session)
                    || !self.epoch_matches(&epoch)
                    || self.attach != Attach::Applying
                {
                    return Redraw(false);
                }
                if self.view.is_none() {
                    // The block neither started afresh nor continued
                    // something this client holds, so it says nothing of
                    // where its entries belong. Its position is not taken.
                    return self.give_up_unexpected(chat, NO_START);
                }
                let _ = self.show_block(chat);
                if self.view.is_none() {
                    // The block's entries could not be shown, and a block
                    // that starts afresh is owed. This one commits nothing.
                    return Redraw(true);
                }
                // The block was applied whole, so the client holds every
                // entry of its thread up to the block's position.
                self.position = Some(last_seq);
                self.attach = Attach::Live;
                // The first attach's presentation belongs to the first block
                // that commits, not the first opening State observed. A block
                // interrupted after State is replaced by the retry's answer,
                // so its settings and credential warning cannot go stale.
                self.saw_first_attach = true;
                // Neither task events nor queue updates are replayable, so the
                // block's own tables replace whatever the client held. An event
                // racing the host's snapshot arrives after this and re-applies
                // idempotently.
                chat.replace_tasks(tasks);
                chat.replace_queue(queues);
                // Only a block that started afresh says where it starts. One
                // that continued from our position leaves the start we hold.
                let fresh = self.block.shown_from.take();
                if let Some(start) = fresh {
                    chat.set_history_start(start);
                }
                chat.note_log_end(last_seq);
                // The block shows the thread the chat showed before it was
                // reset, so the view returns to the agent it was on. An
                // agent the block does not show leaves the view on Main.
                if let Some(viewed) = self.viewed.take()
                    && chat.transcript(viewed).is_some()
                {
                    chat.set_active_view(viewed);
                }
                // The notice is not an entry, so a transcript built afresh
                // lacks it. One continued from a position still shows it.
                if fresh.is_some() {
                    self.attach_interruption_notice = self.opening_turn_interrupted;
                }
                Redraw(true)
            }
            Frame::Error {
                session,
                code,
                message,
                ..
            } => {
                if !self.is_ours(&session) {
                    return Redraw(false);
                }
                // Not filtered by epoch, the way `reset` is not: the epoch
                // filter applies to frames that carry state under one, and
                // a refusal for a session the server cannot resolve names none.
                //
                // An error answers in place of a block, so no block is open
                // after it whatever the code.
                self.attach = Attach::Live;
                let refusal = Refusal::from_code(&code);
                let was_attached = self.holds_attachment();
                if refusal == Refusal::Unreachable {
                    // Nothing was said about the session, only that its host
                    // is out of reach for now, so the epoch and the cursor
                    // stay: the host's return then costs an incremental
                    // catch-up rather than a full backfill. The gateway's
                    // `reset` for that return is what asks again.
                    self.needs_reattach = false;
                    self.withheld = Some(refusal);
                } else {
                    // Every other code drops the attachment, a code this build
                    // has never heard of included, codes being additive. The
                    // code decides only which edge asks again: a refused client
                    // is following nothing either way.
                    self.drop_attachment(refusal, message.clone());
                }
                // A followed session whose log failed is asked for once more
                // straight away: the host rebuilds it from disk, so the user
                // sees what was saved without waiting for a directory edge the
                // row may never show. A re-ask answered the same way arrives
                // with no attachment held and settles like any refusal, which
                // keeps a broken disk from turning into a retry loop.
                if code == PERSISTENCE_FAILED_CODE && was_attached {
                    self.owe_reattach();
                }
                // The message verbatim: an error's message is always a
                // sufficient human sentence on its own, so a code this build
                // has never heard of still reads.
                reduce(
                    chat,
                    &mut self.lifecycle,
                    AgentEvent::Error {
                        agent_id: AgentId::Main,
                        text: message,
                    },
                )
            }
            Frame::Reset { session, .. } => {
                if !self.is_ours(&session) {
                    return Redraw(false);
                }
                // Continuity is broken, but the cursor stays valid to
                // offer: the server decides whether it can resume from it.
                // A block cut short stays open: its cursor never advanced, and
                // the next block's opening replaces it.
                //
                // A link reset does not retry an attachment the user must
                // explicitly request. Other sessions still recover normally.
                if self.withheld == Some(Refusal::Locked) {
                    return Redraw(false);
                }
                self.owe_reattach();
                Redraw(true)
            }
            Frame::List { .. } | Frame::Heartbeat => Redraw(false),
        }
    }

    /// Hold `entries` in the view. An error says why they were not
    /// taken: the client has no view to hold them in, or was never told
    /// of a thread they name.
    fn hold(&mut self, entries: aj_session::Entries) -> Result<(), &'static str> {
        let view = self.view.as_mut().ok_or(NO_START)?;
        let held = view.hold(entries);
        held.map_err(|_| "the host sent an entry of a thread it did not announce")
    }

    /// End the attachment over a block or a commit this client cannot
    /// use, as a refusal from the host ends it: the client is out of the
    /// block, follows nothing and shows `why`.
    ///
    /// Nothing is owed a re-attach. The host would answer with the same
    /// entries, so asking again by itself would never end. What asks again
    /// is what asks after any refusal that names no edge of its own
    /// ([`Refusal::Other`]).
    /// [`Self::give_up`] over a block that breaks the protocol. The user can
    /// do nothing with which rule it broke, so `cause` goes to the log.
    fn give_up_unexpected(&mut self, chat: &mut ChatState, cause: &str) -> Redraw {
        tracing::warn!(session = %self.session, "a block could not be used: {cause}");
        self.give_up(chat, "the host sent data this client did not expect")
    }

    fn give_up(&mut self, chat: &mut ChatState, why: &str) -> Redraw {
        let message = format!("This session cannot be shown: {why}.");
        self.attach = Attach::Live;
        self.drop_attachment(Refusal::Other, message.clone());
        let error = AgentEvent::Error {
            agent_id: AgentId::Main,
            text: message,
        };
        reduce(chat, &mut self.lifecycle, error)
    }

    /// Stop following the session's entries after being given some that
    /// could not be placed: let go of what is held and ask for a block
    /// that starts afresh.
    fn lose_track(&mut self) {
        self.view = None;
        self.position = None;
        self.owe_reattach();
    }

    /// Turn the entries held of the block being applied into what the chat
    /// shows. A host sends a block's entries before anything else of it,
    /// so this runs when the block's first other frame arrives.
    fn show_block(&mut self, chat: &mut ChatState) -> Redraw {
        if self.attach != Attach::Applying {
            return Redraw(false);
        }
        let Some(view) = self.view.as_mut() else {
            return Redraw(false);
        };
        let Ok(redraw) = view.show(chat, &mut self.lifecycle, &self.live_subs) else {
            // The block continues from the client's position with an
            // entry of a sub-agent's run from before what the client was
            // given. The client leaves the block, and a block that starts
            // afresh carries the run.
            self.attach = Attach::Live;
            self.lose_track();
            return Redraw(true);
        };
        let draft_context = self.block.draft_context.take();
        self.show_draft_context(chat, draft_context.as_deref());
        redraw
    }

    /// Show the notice a session that is not stored yet opens with, as a
    /// `state` carries it: one row, while the client holds no entry. The
    /// first entries it is given store the session, and the `Context`
    /// entry among them takes the row. A `state` that still says the
    /// session is a draft can arrive after them, and shows nothing then.
    /// So the notice shows once, in whichever order the two arrive.
    fn show_draft_context(&self, chat: &mut ChatState, draft_context: Option<&str>) {
        let draft = self.view.as_ref().is_some_and(ClientView::holds_nothing);
        if let Some(text) = draft_context.filter(|_| draft) {
            let _ = chat.show_draft_context(text);
        }
    }

    /// Fold an event the client raised itself, outside the stream.
    ///
    /// A frontend still has notices of its own: a config diagnostic, the
    /// outcome of a login, a refused gesture. They carry no envelope, so
    /// the epoch and cursor rules have nothing to say about them, and no
    /// entry, so they are appended.
    ///
    /// Only for events with no host behind them. An event the host
    /// published belongs in [`Self::apply`], envelope and all.
    pub fn apply_local(&mut self, chat: &mut ChatState, event: AgentEvent) -> Redraw {
        reduce(chat, &mut self.lifecycle, event)
    }

    /// The cursor to offer on re-attach, absent until a block under a
    /// known epoch has been applied.
    pub fn cursor(&self) -> Option<Cursor> {
        Some(Cursor {
            epoch: self.epoch.clone()?,
            seq: self.position?,
        })
    }

    /// Position of the last entry this client was given, for fixture
    /// settlement. Tests must also observe the relevant lifecycle endings.
    #[cfg(feature = "test-support")]
    pub fn applied_seq_for_test(&self) -> Option<u64> {
        self.position
    }

    /// Whether the attach block arriving is rebuilding the projection from
    /// nothing rather than extending a committed one.
    ///
    /// A block into the epoch already applied carries only the entries past
    /// the cursor, so the transcript on screen stays and grows. A first attach,
    /// a new epoch (which an accepted Head mints), and the block after a refusal
    /// all reset the chat at their opening `state` and build the transcript
    /// afresh, and until their `caught_up` commits, it is partial. A view that
    /// paints between frames reads this to keep a partial history off the screen.
    pub fn rebuilding(&self) -> bool {
        self.attach == Attach::Applying && self.cursor().is_none()
    }

    /// Which agents are running, as the latest `state` frame said, and
    /// which are compacting.
    pub fn lifecycle(&self) -> &AgentLifecycle {
        &self.lifecycle
    }

    /// The active settings, as of the last `state` frame.
    pub fn settings(&self) -> Option<&AgentSettings> {
        self.settings.as_ref()
    }

    /// Oracle settings staged for the next main turn, as of the last `state` frame.
    /// Absent when unresolved or when the host has no Oracle support.
    pub fn oracle_settings(&self) -> Option<&AgentSettings> {
        self.oracle_settings.as_ref()
    }

    /// The interruption notice owed by a committed fresh attach block, once.
    /// Fold it after frontend startup rows and before applying post-Caught
    /// events so the host's recovery notices stay beside it.
    pub fn take_attach_interruption_notice(&mut self) -> Option<&'static str> {
        std::mem::take(&mut self.attach_interruption_notice)
            .then_some(crate::session_setup::TURN_INTERRUPTED_NOTICE)
    }

    /// Takes the settings carried by the first attach state exactly once.
    ///
    /// A frontend that resumed an existing session can render its local
    /// restored-settings summary from this without the host publishing a
    /// notice that would repeat on every reconnect.
    pub fn take_first_attach_settings(&mut self) -> Option<AgentSettings> {
        self.first_attach_settings.take()
    }

    /// Takes the host-side credential warning carried by the first attach
    /// state exactly once. `None` means the host reported no problem or was an
    /// older build that did not carry the observation.
    pub fn take_first_attach_credential_warning(&mut self) -> Option<String> {
        self.first_attach_credential_warning.take()
    }

    /// Whether the host reported a turn of the main agent in flight, as of
    /// the last `state` frame.
    pub fn working(&self) -> bool {
        self.working
    }

    /// Main's live outcome, excluding acknowledged completion or failure.
    /// Attach history never creates an outcome, and a new turn replaces it.
    pub fn turn_outcome(&self) -> Option<aj_wire::TurnOutcome> {
        self.turn_outcome
    }

    /// Acknowledge completion or failure. Waiting and cancellation carry no
    /// attention indicator and remain until replaced by a new turn.
    pub fn acknowledge_turn_outcome(&mut self) {
        if matches!(
            self.turn_outcome,
            Some(aj_wire::TurnOutcome::Completed | aj_wire::TurnOutcome::Failed)
        ) {
            self.turn_outcome = None;
        }
    }

    /// Whether continuity was broken and the caller owes a re-attach.
    pub fn needs_reattach(&self) -> bool {
        self.needs_reattach
    }

    /// Where this client stands on an attach block: inside one from its opening
    /// `state` until the `caught_up` that commits it or a refusal.
    pub fn attach_phase(&self) -> Attach {
        self.attach
    }

    /// Whether this client holds an attachment: an epoch adopted from an attach
    /// block, which is what its session frames are folded under.
    ///
    /// False before the first block, and false again once a refusal drops the
    /// attachment (see [`Self::apply`]).
    pub fn holds_attachment(&self) -> bool {
        self.epoch.is_some()
    }

    /// The message of the refusal that dropped the attachment, as the
    /// transcript shows it: the host's, or this client's own for a block
    /// it could not use. `None` once a block has opened since.
    pub fn refusal_message(&self) -> Option<&str> {
        self.refusal_error.as_deref()
    }

    /// Why this session was refused, `None` once something is asking again.
    ///
    /// Set from the refusal until something owes the re-attach
    /// ([`Self::owe_reattach`]), so a caller reading it across one folded frame
    /// sees each refusal, including a repeat one. The reason is what names the
    /// edge that re-asks (see [`Refusal`]).
    pub fn withheld(&self) -> Option<Refusal> {
        self.withheld
    }

    /// Owe a re-attach: this client is not following its session, and something
    /// has to ask for it again.
    ///
    /// [`Self::needs_reattach`] is the only record that one is owed, so every
    /// recovery path that intends to ask again ends here. Settled refusals
    /// deliberately leave that obligation withdrawn.
    pub fn owe_reattach(&mut self) {
        self.needs_reattach = true;
        self.withheld = None;
    }

    /// Drop the attachment for a session the server refused.
    ///
    /// Everything the fold holds about the session comes from an attach block
    /// that is not coming: the epoch it applied under and the cursor it would
    /// offer describe a history the server says it cannot resolve, so keeping
    /// either would have the client ask for one nobody has.
    ///
    /// A locked refusal waits for an explicit retry. Other refusals wait for
    /// directory-return evidence. Neither immediately retries the failed attach.
    fn drop_attachment(&mut self, refusal: Refusal, message: String) {
        self.epoch = None;
        self.position = None;
        self.view = None;
        self.refusal_error = Some(message);
        self.needs_reattach = false;
        self.withheld = Some(refusal);
    }

    /// Adopt the epoch of the attach block a `state` frame opens, and prepare
    /// `chat` for the entries that follow.
    fn open_attach_block(&mut self, chat: &mut ChatState, epoch: String) {
        let mut fresh = true;
        if let Some(error) = self.refusal_error.take() {
            // Refusal deliberately keeps the last-known transcript visible but
            // clears its epoch. The next full block can name another thread, so
            // first-attach append semantics would merge two authoritative
            // histories. Replace the cache before applying the new block.
            chat.reset(&mut self.lifecycle);
            self.forget();
            self.viewed = None;
            let _ = reduce(
                chat,
                &mut self.lifecycle,
                AgentEvent::Error {
                    agent_id: AgentId::Main,
                    text: error,
                },
            );
        } else {
            match &self.epoch {
                // A block of this epoch began and never committed. What it
                // left is a tail from a start this block may not repeat,
                // so appending to it could show entries twice.
                Some(current) if *current == epoch && self.position.is_none() => {
                    self.reset_in_epoch(chat);
                    self.forget();
                }
                Some(current) if *current == epoch => {
                    // A re-attach into the epoch we already applied under:
                    // the block carries the entries after our position, some
                    // of which we saw in flight, so the transient detail
                    // painted around them goes first.
                    chat.quiesce(&mut self.lifecycle);
                    fresh = false;
                }
                Some(_) => {
                    // A different epoch. Our positions, and everything we
                    // derived from them, describe a history this session no
                    // longer has, so the fold restarts from a fresh block.
                    chat.reset(&mut self.lifecycle);
                    self.forget();
                    self.viewed = None;
                }
                // A first attach has nothing of its own to quiesce.
                None => {}
            }
        }
        self.epoch = Some(epoch);
        self.attach = Attach::Applying;
        self.block = Block {
            fresh,
            ..Block::default()
        };
    }

    /// Reset `chat` for a block that starts afresh in the epoch the client
    /// is in, and remember the agent it showed. The reset returns the view
    /// to the main agent, and the block's `caught_up` restores it.
    fn reset_in_epoch(&mut self, chat: &mut ChatState) {
        // A block that began and never committed left the view on the main
        // agent. The agent remembered for it still stands.
        if chat.active_view() != AgentId::Main {
            self.viewed = Some(chat.active_view());
        }
        chat.reset(&mut self.lifecycle);
    }

    /// Let go of the entries held and the position they reach.
    fn forget(&mut self) {
        self.view = None;
        self.position = None;
    }

    fn is_ours(&self, session: &str) -> bool {
        session == self.session
    }

    fn epoch_matches(&self, epoch: &str) -> bool {
        self.epoch.as_deref() == Some(epoch)
    }

    /// Put a fetched page of earlier history in front of `chat`. Returns
    /// whether it was applied. A page from another epoch, or one that does
    /// not end where `chat` starts, answers a question this client no
    /// longer asks and is dropped.
    pub fn apply_history(&mut self, chat: &mut ChatState, page: aj_wire::HistoryPage) -> bool {
        // An epoch comes with the settings of the block that set it.
        let Some(settings) = self.settings.clone() else {
            return false;
        };
        // A page with an entry this build cannot read is not applied.
        let aj_wire::HistoryPage { epoch, page } = page;
        let Ok(page) = page.read() else {
            return false;
        };
        let (agent, start) = (page.agent, page.start);
        if !self.epoch_matches(&epoch) || page.end != chat.history_start(agent) || start >= page.end
        {
            return false;
        }
        // The page shows in a model of its own first. It is history, so
        // its footer and usage state describe the past and go with that
        // model. Only its transcripts are kept.
        let mut older = ChatState::new(settings);
        older.bound_thread = self.thread;
        let view = self.view.as_mut();
        let Some(view) = view else {
            return false;
        };
        if view.show_page(&mut older, page, &self.live_subs).is_err() {
            return false;
        }
        chat.prepend_history(older, agent, start);
        // A run whose box only the page shows reads as all its entries
        // leave it, not only the page's.
        let _ = view.settle(chat, &self.live_subs);
        true
    }
}

impl std::fmt::Debug for SessionClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The entries held are not worth rendering.
        f.debug_struct("SessionClient")
            .field("session", &self.session)
            .field("epoch", &self.epoch)
            .field("position", &self.position)
            .field("attach", &self.attach)
            .finish_non_exhaustive()
    }
}

/// The settings recorded on a prompt's parent path, as the chat keeps
/// them. Only what was recorded, never the runtime's current selection.
#[cfg(test)]
mod tests {
    use super::*;

    use aj_agent::message::AgentMessage;
    use aj_agent::tool::{TaskKind, TaskStatus};
    use aj_models::streaming::AssistantMessageEvent;
    use aj_models::types::{
        AssistantContent, AssistantMessage as WireAssistantMessage, Message, StopReason,
        TextContent, Usage, UserMessage,
    };
    use aj_wire::{QueueState, TaskSummary, TaskTable};
    use chrono::Utc;

    use crate::chat::{EntryKind, NoticeLevel};

    const SESSION: &str = "session-1";
    const EPOCH: &str = "epoch-1";

    fn settings() -> AgentSettings {
        AgentSettings {
            context_window: 0,
            provider: "scripted".into(),
            model_id: "scripted".into(),
            thinking: "off".into(),
            thinking_display: "default".into(),
            speed: "standard".into(),
            verbosity: "default".into(),
        }
    }

    fn chat() -> ChatState {
        ChatState::new(aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..settings()
        })
    }

    /// A client that has attached an empty session: the opening `state`,
    /// a block that starts afresh with no entry, and `caught_up` at seq 0.
    /// Every remote client starts here, so the unit tests do too.
    fn attached() -> (SessionClient, ChatState) {
        let mut client = SessionClient::new(SESSION.to_string());
        let mut chat = chat();
        let _ = client.apply(&mut chat, opening(EPOCH, false));
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        (client, chat)
    }

    /// An on-change `state`, as a host sends whenever `working` or the
    /// settings move.
    fn state(epoch: &str, working: bool) -> Frame {
        state_with(epoch, working, settings())
    }

    #[test]
    fn turn_outcomes_require_live_completion_and_acknowledgment_survives_state_refresh() {
        let mut client = SessionClient::new(SESSION.into());
        let mut chat = chat();
        let completed = |mut frame| {
            if let Frame::State { turn_outcome, .. } = &mut frame {
                *turn_outcome = Some(aj_wire::TurnOutcome::Completed);
            }
            frame
        };
        let _ = client.apply(&mut chat, completed(opening(EPOCH, false)));
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert_eq!(client.turn_outcome(), None, "history is not a new result");
        let _ = client.apply(&mut chat, state(EPOCH, true));
        let _ = client.apply(&mut chat, completed(state("stale", false)));
        assert_eq!(client.turn_outcome(), None);
        let _ = client.apply(&mut chat, completed(state(EPOCH, false)));
        assert_eq!(client.turn_outcome(), Some(aj_wire::TurnOutcome::Completed));
        client.acknowledge_turn_outcome();
        let _ = client.apply(&mut chat, completed(state(EPOCH, false)));
        assert_eq!(
            client.turn_outcome(),
            None,
            "settings refresh cannot re-arm a result"
        );
        let _ = client.apply(&mut chat, state(EPOCH, true));
        let _ = client.apply(&mut chat, completed(state(EPOCH, false)));
        assert!(client.turn_outcome().is_some());
        let _ = client.apply(&mut chat, opening(EPOCH, false));
        let _ = client.apply(&mut chat, completed(state(EPOCH, false)));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert_eq!(
            client.turn_outcome(),
            None,
            "catch-up does not announce completion"
        );
        // The host repairs changes during a block after CaughtUp, not before.
        let _ = client.apply(&mut chat, opening(EPOCH, true));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        let _ = client.apply(&mut chat, completed(state(EPOCH, false)));
        assert_eq!(
            client.turn_outcome(),
            None,
            "post-block repair is not live completion"
        );
        // Working snapshots coalesce, but the reliable live start survives.
        let _ = client.apply(
            &mut chat,
            live(
                EPOCH,
                AgentEvent::AgentStart {
                    agent_id: AgentId::Main,
                    assignment_pending: false,
                },
            ),
        );
        let _ = client.apply(&mut chat, completed(state(EPOCH, false)));
        assert_eq!(client.turn_outcome(), Some(aj_wire::TurnOutcome::Completed));
        let mut waiting = opening(EPOCH, false);
        if let Frame::State { turn_outcome, .. } = &mut waiting {
            *turn_outcome = Some(aj_wire::TurnOutcome::Waiting);
        }
        let _ = client.apply(&mut chat, waiting);
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        client.acknowledge_turn_outcome();
        assert_eq!(client.turn_outcome(), Some(aj_wire::TurnOutcome::Waiting));
    }

    #[test]
    fn initial_branch_binding_preserves_the_live_turn_and_never_moves_again() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, state(EPOCH, true));
        let mut stale = state("another-runtime", false);
        stale.set_thread(aj_session::ThreadId::from_u128(99));
        let _ = client.apply(&mut chat, stale);
        assert_eq!(client.thread(), None);
        assert!(client.working());

        let mut bound = state(EPOCH, true);
        bound.set_thread(aj_session::ThreadId::from_u128(7));
        let _ = client.apply(&mut chat, bound);
        assert_eq!(client.thread(), Some(aj_session::ThreadId::from_u128(7)));
        assert!(!client.needs_reattach());
        let mut finished = state(EPOCH, false);
        finished.set_thread(aj_session::ThreadId::from_u128(7));
        if let Frame::State { turn_outcome, .. } = &mut finished {
            *turn_outcome = Some(aj_wire::TurnOutcome::Completed);
        }
        let _ = client.apply(&mut chat, finished);
        assert_eq!(client.turn_outcome(), Some(aj_wire::TurnOutcome::Completed));
        let mut sibling = state(EPOCH, true);
        sibling.set_thread(aj_session::ThreadId::from_u128(8));
        let _ = client.apply(&mut chat, sibling);
        assert_eq!(client.thread(), Some(aj_session::ThreadId::from_u128(7)));
        assert!(
            !client.working(),
            "another thread cannot steal the initial binding"
        );
    }

    fn state_with(epoch: &str, working: bool, settings: AgentSettings) -> Frame {
        state_frame(epoch, false, working, settings, None)
    }

    /// The `state` an attach block opens with.
    fn opening(epoch: &str, working: bool) -> Frame {
        opening_with(epoch, working, settings())
    }

    fn opening_with(epoch: &str, working: bool, settings: AgentSettings) -> Frame {
        opening_with_warning(epoch, working, settings, None)
    }

    fn opening_with_warning(
        epoch: &str,
        working: bool,
        settings: AgentSettings,
        credential_warning: Option<&str>,
    ) -> Frame {
        state_frame(epoch, true, working, settings, credential_warning)
    }

    fn state_frame(
        epoch: &str,
        opens_block: bool,
        working: bool,
        settings: AgentSettings,
        credential_warning: Option<&str>,
    ) -> Frame {
        Frame::State {
            thread: None,
            turn_interrupted: false,
            session: SESSION.to_string(),
            epoch: epoch.to_string(),
            opens_block,
            working,
            settings,
            oracle_settings: None,
            goal: None,
            turn_outcome: None,
            credential_warning: credential_warning.map(str::to_string),
            sub_agents: aj_wire::LiveSubAgents::default(),
            task_notifications: Vec::new(),
            draft_context: None,
        }
    }

    fn caught_up(epoch: &str, last_seq: u64) -> Frame {
        caught_up_with(epoch, last_seq, TaskTable::default(), QueueState::default())
    }

    fn caught_up_with(epoch: &str, last_seq: u64, tasks: TaskTable, queues: QueueState) -> Frame {
        Frame::CaughtUp {
            thread: None,
            session: SESSION.to_string(),
            epoch: epoch.to_string(),
            last_seq,
            tasks,
            queues,
        }
    }

    #[test]
    fn goal_snapshots_replace_clear_and_ignore_other_sessions() {
        use aj_agent::goal::{Goal, GoalStatus};
        let mut client = SessionClient::new(SESSION.into());
        let mut chat = chat();
        let goal = Goal {
            id: "g".into(),
            objective: "finish".into(),
            status: GoalStatus::Paused,
            token_budget: Some(100),
            tokens_used: 20,
            time_used_seconds: 0,
        };
        let mut snapshot = opening(EPOCH, false);
        if let Frame::State { goal: slot, .. } = &mut snapshot {
            *slot = Some(goal.clone());
        }
        let _ = client.apply(&mut chat, snapshot.clone());
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert_eq!(chat.goal, Some(goal));
        let mut foreign = state_with(EPOCH, false, settings());
        if let Frame::State { session, .. } = &mut foreign {
            *session = "other".into();
        }
        let _ = client.apply(&mut chat, foreign);
        assert!(chat.goal.is_some());
        let _ = client.apply(&mut chat, state_with(EPOCH, false, settings()));
        assert!(chat.goal.is_none());
        let _ = client.apply(&mut chat, snapshot);
        assert!(chat.goal.is_some());
        let _ = client.apply(&mut chat, opening("new-head", false));
        assert!(chat.goal.is_none());
    }

    #[test]
    fn goal_runtime_advances_from_host_state_without_changing_reported_usage() {
        use aj_agent::goal::{Goal, GoalStatus};
        use std::time::{Duration, Instant};
        let mut client = SessionClient::new(SESSION.into());
        let mut chat = chat();
        let state = |opens_block, status, working, seconds| {
            let mut frame = if opens_block {
                opening(EPOCH, working)
            } else {
                state_with(EPOCH, working, settings())
            };
            if let Frame::State { goal, .. } = &mut frame {
                *goal = Some(Goal {
                    id: "g".into(),
                    objective: "finish".into(),
                    status,
                    token_budget: None,
                    tokens_used: 20,
                    time_used_seconds: seconds,
                });
            }
            frame
        };
        let _ = client.apply(&mut chat, state(true, GoalStatus::Active, true, 90));
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        let now = Instant::now();
        assert_eq!(
            chat.goal_runtime_seconds(now + Duration::from_secs(10))
                - chat.goal_runtime_seconds(now),
            10
        );
        assert_eq!(chat.goal.as_ref().unwrap().time_used_seconds, 90);

        let _ = client.apply(&mut chat, state(false, GoalStatus::Active, false, 100));
        assert!(!client.working());
        let now = Instant::now();
        assert_eq!(
            chat.goal_runtime_seconds(now + Duration::from_secs(10)),
            100,
            "no time counts while no agent works, though the goal is active"
        );
        assert_eq!(chat.goal.as_ref().unwrap().time_used_seconds, 100);

        for status in [
            GoalStatus::Paused,
            GoalStatus::Blocked,
            GoalStatus::UsageLimited,
            GoalStatus::BudgetLimited,
            GoalStatus::Complete,
        ] {
            let _ = client.apply(&mut chat, state(false, status, true, 125));
            assert_eq!(
                chat.goal_runtime_seconds(Instant::now() + Duration::from_secs(3600)),
                125
            );
        }
        let _ = client.apply(&mut chat, state(false, GoalStatus::Active, true, 5));
        let now = Instant::now();
        let reported = chat.goal_runtime_seconds(now);
        assert!(
            reported < 125,
            "a fresh subtotal replaces the previous timer"
        );
        assert_eq!(
            chat.goal_runtime_seconds(now + Duration::from_secs(10)) - reported,
            10
        );
        let _ = client.apply(&mut chat, state_with(EPOCH, false, settings()));
        assert_eq!(
            chat.goal_runtime_seconds(now + Duration::from_secs(3600)),
            0
        );
    }

    /// The host's subtotal is as of the last entry it counted. A report
    /// that repeats it leaves the clock running, so the display does not
    /// step back in the middle of a tool call. One that changes it
    /// replaces what the clock had added.
    #[test]
    fn a_repeated_goal_report_keeps_the_clock_and_a_changed_one_restarts_it() {
        use aj_agent::goal::{Goal, GoalStatus};
        use std::time::{Duration, Instant};
        let mut chat = chat();
        let reported = |seconds| {
            Some(Goal {
                id: "g".into(),
                objective: "finish".into(),
                status: GoalStatus::Active,
                token_budget: None,
                tokens_used: 20,
                time_used_seconds: seconds,
            })
        };
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        chat.note_goal(reported(90), true, start);
        chat.note_goal(reported(90), true, after(60));
        assert_eq!(chat.goal_runtime_seconds(after(70)), 90 + 70);
        chat.note_goal(reported(150), true, after(70));
        assert_eq!(chat.goal_runtime_seconds(after(80)), 150 + 10);
        // An agent that went idle and works again starts the clock anew.
        chat.note_goal(reported(150), false, after(80));
        chat.note_goal(reported(150), true, after(200));
        assert_eq!(chat.goal_runtime_seconds(after(205)), 150 + 5);
    }

    #[test]
    fn context_capacity_belongs_to_the_host_snapshot() {
        let mut client = SessionClient::new(SESSION.into());
        let mut chat = chat();
        let host_settings = serde_json::from_value(serde_json::json!({
            "provider": "scripted", "model_id": "scripted",
            "thinking": "off", "speed": "standard", "verbosity": "default",
            "context_window": 100_000
        }))
        .unwrap();
        let _ = client.apply(&mut chat, opening_with(EPOCH, false, host_settings));
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert_eq!(
            chat.footers().context_usage(AgentId::Main).context_window,
            100_000
        );
        chat.footers_mut().set_context_tokens(AgentId::Main, 95_000);
        let display = |chat: &ChatState| {
            crate::footer::context_usage_display(chat.footers().context_usage(AgentId::Main))
        };
        let shown = display(&chat).unwrap();
        assert_eq!(shown.percent.as_deref(), Some("(95.0%)"));
        assert_eq!(shown.severity, crate::footer::UsageSeverity::Critical);

        let changed = AgentSettings {
            model_id: "custom-bundle".into(),
            context_window: 400_000,
            ..settings()
        };
        let _ = client.apply(&mut chat, state_with(EPOCH, false, changed));
        let shown = display(&chat).unwrap();
        assert_eq!(shown.percent.as_deref(), Some("(23.8%)"));
        assert_eq!(shown.severity, crate::footer::UsageSeverity::Normal);

        let legacy = serde_json::from_value(serde_json::json!({
            "provider": "scripted", "model_id": "custom-bundle",
            "thinking": "off", "speed": "standard", "verbosity": "default"
        }))
        .unwrap();
        let _ = client.apply(&mut chat, opening_with("new-epoch", false, legacy));
        let _ = client.apply(&mut chat, fresh("new-epoch"));
        let _ = client.apply(&mut chat, caught_up("new-epoch", 0));
        assert!(
            display(&chat).is_none(),
            "missing metadata must clear cached capacity"
        );
    }

    #[test]
    fn oracle_settings_follow_each_accepted_state_without_inference() {
        let mut client = SessionClient::new(SESSION.into());
        let mut chat = chat();
        assert!(client.oracle_settings().is_none());
        let mut oracle = settings();
        oracle.model_id = "oracle-model".into();
        oracle.thinking = "high".into();
        let frame = |session: &str, epoch: &str, opens_block, oracle_settings| Frame::State {
            thread: None,
            turn_interrupted: false,
            session: session.into(),
            epoch: epoch.into(),
            opens_block,
            working: false,
            settings: settings(),
            oracle_settings,
            goal: None,
            turn_outcome: None,
            credential_warning: None,
            sub_agents: aj_wire::LiveSubAgents::default(),
            task_notifications: Vec::new(),
            draft_context: None,
        };
        let opening = |session, epoch, oracle| frame(session, epoch, true, oracle);
        let state = |session, epoch, oracle| frame(session, epoch, false, oracle);
        let _ = client.apply(&mut chat, opening(SESSION, EPOCH, Some(oracle.clone())));
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert_eq!(client.oracle_settings(), Some(&oracle));
        assert_eq!(client.settings(), Some(&settings()));
        for (session, epoch) in [("other-session", EPOCH), (SESSION, "old-epoch")] {
            assert!(!client.apply(&mut chat, state(session, epoch, None)).0);
            assert_eq!(client.oracle_settings(), Some(&oracle));
        }
        oracle.thinking = "low".into();
        let _ = client.apply(&mut chat, state(SESSION, EPOCH, Some(oracle.clone())));
        assert_eq!(client.oracle_settings(), Some(&oracle));
        assert_eq!(client.settings(), Some(&settings()));
        let _ = client.apply(&mut chat, opening(SESSION, "new-epoch", None));
        assert!(
            client.oracle_settings().is_none(),
            "older hosts cannot inherit cached Oracle settings"
        );
        let _ = client.apply(&mut chat, state(SESSION, "new-epoch", Some(oracle.clone())));
        let _ = client.apply(&mut chat, state(SESSION, "new-epoch", None));
        assert!(
            client.oracle_settings().is_none(),
            "every accepted State replaces Oracle settings"
        );
    }

    /// A commit of one entry at `seq`, which shows `event`'s notice.
    fn durable(epoch: &str, seq: u64, entry_id: &str, event: AgentEvent) -> Frame {
        let AgentEvent::Notice { text, .. } = event else {
            panic!("an entry that shows a notice");
        };
        crate::test_support::notice_entry(SESSION, epoch, seq, entry_id, &text)
    }

    /// The frame that says a block starts afresh, from the session's
    /// first entry.
    fn fresh(epoch: &str) -> Frame {
        crate::test_support::fresh_block(SESSION, epoch)
    }

    fn live(epoch: &str, event: AgentEvent) -> Frame {
        Frame::Event {
            thread: None,
            session: SESSION.to_string(),
            epoch: epoch.to_string(),
            event: event.into(),
        }
    }

    /// The text of an entry that shows a notice (see [`durable`]).
    fn notice(text: &str) -> AgentEvent {
        AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: text.to_string(),
        }
    }

    fn compaction_start() -> AgentEvent {
        AgentEvent::CompactionStart {
            agent_id: AgentId::Main,
        }
    }

    /// A painting `MessageUpdate`, which is what opens an unfinalized
    /// streaming row (the thing quiesce drops).
    fn streaming_text(text: &str) -> AgentEvent {
        let partial = WireAssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            api: "scripted".into(),
            provider: "scripted".into(),
            model: "scripted".into(),
            account: None,
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        };
        AgentEvent::MessageUpdate {
            agent_id: AgentId::Main,
            message: AgentMessage::wire(Message::Assistant(partial.clone())),
            event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: text.to_string(),
                partial,
            },
        }
    }

    fn task_summary(id: usize) -> TaskSummary {
        TaskSummary {
            id,
            owner: AgentId::Main,
            call_id: "call-1".into(),
            kind: TaskKind::Bash {
                command: "sleep 1".into(),
            },
            label: "sleep 1".into(),
            status: TaskStatus::Running,
            started_at: Utc::now(),
        }
    }

    fn queued(text: &str) -> AgentMessage {
        AgentMessage::wire(Message::User(UserMessage::text(text)))
    }

    /// The Main transcript's notice rows at `level`.
    fn notices_at(chat: &ChatState, level: NoticeLevel) -> Vec<String> {
        chat.transcript(AgentId::Main)
            .map(|transcript| {
                transcript
                    .entries()
                    .iter()
                    .filter_map(|entry| match &entry.kind {
                        EntryKind::Notice(notice) if notice.level == level => {
                            Some(notice.text.clone())
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The Main transcript's informational rows, which is what the durable
    /// `Notice` frames above land as.
    fn notices(chat: &ChatState) -> Vec<String> {
        notices_at(chat, NoticeLevel::Info)
    }

    /// Whether an unfinalized streaming row is open in the Main
    /// transcript.
    fn streaming(chat: &ChatState) -> bool {
        chat.transcript(AgentId::Main).is_some_and(|transcript| {
            transcript
                .entries()
                .iter()
                .any(|entry| matches!(&entry.kind, EntryKind::Assistant(a) if !a.finalized))
        })
    }

    /// The Main transcript's error rows, which is what a refusal surfaces as.
    fn errors(chat: &ChatState) -> Vec<String> {
        notices_at(chat, NoticeLevel::Error)
    }

    fn refusal(session: &str, code: &str, message: &str) -> Frame {
        Frame::Error {
            thread: None,
            session: session.to_string(),
            code: code.to_string(),
            message: message.to_string(),
        }
    }

    /// A refused attach is surfaced and ends the attachment: the
    /// session is gone, so there is nothing left to offer a cursor for and
    /// nothing to fold.
    #[test]
    fn a_refused_attach_surfaces_and_drops_the_attachment() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 2, "entry-2", notice("one")));
        assert!(client.cursor().is_some(), "the fixture holds a cursor");

        assert!(
            client
                .apply(
                    &mut chat,
                    refusal(SESSION, "unknown_session", "unknown session session-1"),
                )
                .0
        );

        assert_eq!(
            errors(&chat),
            vec!["unknown session session-1"],
            "the host's own sentence reaches the user verbatim",
        );
        assert_eq!(
            client.cursor(),
            None,
            "a cursor for a session the server cannot resolve asks for a history \
             nobody has",
        );
        assert_eq!(
            notices(&chat),
            vec!["one"],
            "and what the session did show stays on screen",
        );

        // Nothing more is folded for it: the epoch it applied under went with
        // the attachment.
        assert!(
            !client
                .apply(&mut chat, durable(EPOCH, 3, "entry-3", notice("after")))
                .0
        );
        assert_eq!(notices(&chat), vec!["one"]);
    }

    /// The refusal is not a `reset`: one says continuity broke and asks for a
    /// re-attach, the other says there is nothing left to attach to. A client
    /// that collapsed them would spin against a session that is gone.
    #[test]
    fn a_refusal_withdraws_the_re_attach_a_reset_asked_for() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(
            &mut chat,
            Frame::Reset {
                thread: None,
                session: SESSION.to_string(),
            },
        );
        assert!(client.needs_reattach(), "the reset asked for one");

        let _ = client.apply(
            &mut chat,
            refusal(SESSION, "unknown_session", "unknown session session-1"),
        );

        assert!(
            !client.needs_reattach(),
            "the re-attach the reset asked for would be refused again",
        );
    }

    /// A followed session whose log failed drops its attachment and owes one
    /// re-ask at once: the host rebuilds the session from disk on that ask,
    /// and the row stays listed throughout, so no directory edge would ever
    /// fire. If that re-ask is answered the same way it settles like any
    /// refusal, so a disk that stays broken never becomes a retry loop.
    #[test]
    fn a_persistence_failure_re_asks_once() {
        let (mut client, mut chat) = attached();
        let failure = || {
            refusal(
                SESSION,
                PERSISTENCE_FAILED_CODE,
                "Could not save this session: no space left on device.",
            )
        };

        let _ = client.apply(&mut chat, failure());

        assert!(client.needs_reattach(), "the re-ask is owed immediately");
        assert_eq!(client.cursor(), None, "the failed epoch is let go of");
        assert!(
            errors(&chat)
                .iter()
                .any(|text| text.starts_with("Could not save this session:")),
            "the message reaches the transcript: {:?}",
            errors(&chat)
        );

        client.attach_requested();
        let _ = client.apply(&mut chat, failure());

        assert!(
            !client.needs_reattach(),
            "a re-ask refused the same way waits for the user",
        );
    }

    /// A `state` without the opening marker never opens a block, however the
    /// client stands: waiting on a re-attach it just asked for, or refused.
    ///
    /// The host sends `state` on every change as well as at a block's start,
    /// so reading one as an opening would adopt its epoch, quiesce, and freeze
    /// the cursor until a `caught_up` nobody is sending.
    #[test]
    fn an_on_change_state_never_opens_a_block() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 1, "entry-1", notice("one")));
        // Asked again, so a block is on its way, and the on-change frame
        // overtakes it.
        client.attach_requested();
        let _ = client.apply(&mut chat, live(EPOCH, streaming_text("half a sen")));
        let _ = client.apply(&mut chat, state(EPOCH, true));
        let _ = client.apply(&mut chat, state("epoch-2", true));
        assert_eq!(client.attach_phase(), Attach::Live);
        assert!(streaming(&chat), "an on-change state quiesced");
        let _ = client.apply(&mut chat, durable(EPOCH, 2, "entry-2", notice("two")));
        let _ = client.apply(&mut chat, durable(EPOCH, 3, "entry-3", notice("three")));
        assert_eq!(
            client.cursor(),
            Some(Cursor {
                epoch: EPOCH.into(),
                seq: 3
            }),
            "live frames under the adopted epoch kept committing",
        );
        assert_eq!(notices(&chat), vec!["one", "two", "three"]);

        // Refused, the client follows nothing, and a stray on-change frame does
        // not bring it back.
        let _ = client.apply(
            &mut chat,
            refusal(SESSION, "unknown_session", "unknown session session-1"),
        );
        let _ = client.apply(&mut chat, state("epoch-2", false));
        assert!(
            !client
                .apply(&mut chat, durable("epoch-2", 1, "entry-1", notice("stray")))
                .0
        );
        assert_eq!(client.cursor(), None);
    }

    /// An error frame for someone else's session is ignored, like every other
    /// session-scoped frame.
    #[test]
    fn a_refusal_for_another_session_is_ignored() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 2, "entry-2", notice("one")));
        let before = client.cursor();

        assert!(
            !client
                .apply(
                    &mut chat,
                    refusal("session-2", "unknown_session", "unknown session session-2"),
                )
                .0
        );

        assert_eq!(errors(&chat), Vec::<String>::new());
        assert_eq!(
            client.cursor(),
            before,
            "another session's refusal drops nothing of ours",
        );
        assert!(
            client
                .apply(&mut chat, durable(EPOCH, 3, "entry-3", notice("after")))
                .0,
            "and the fold carries on",
        );
    }

    #[test]
    fn a_frame_for_another_session_is_ignored() {
        let (mut client, mut chat) = attached();
        let mut frame = durable(EPOCH, 4, "entry-4", notice("elsewhere"));
        if let Frame::Entries { session, .. } = &mut frame {
            *session = "session-2".to_string();
        }

        assert!(!client.apply(&mut chat, frame).0);
        assert!(notices(&chat).is_empty());
        assert_eq!(client.cursor().map(|cursor| cursor.seq), Some(0));
    }

    #[test]
    fn host_level_frames_are_not_one_session_s_business() {
        let (mut client, mut chat) = attached();
        let before = client.cursor();

        for frame in [
            Frame::Heartbeat,
            Frame::List {
                sessions: Vec::new(),
                hosts: Vec::new(),
            },
        ] {
            assert!(!client.apply(&mut chat, frame).0);
        }

        assert_eq!(client.cursor(), before);
    }

    #[test]
    fn an_attach_block_under_a_new_epoch_replaces_earlier_state() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(
            &mut chat,
            durable(EPOCH, 3, "entry-3", notice("under the old epoch")),
        );
        assert_eq!(notices(&chat), vec!["under the old epoch"]);

        // The host restarted, so it serves the whole history under a fresh
        // epoch. Entry 1 is below the old high-water mark and would be
        // dropped as a duplicate if adoption had not reset the cursor.
        let _ = client.apply(&mut chat, opening("epoch-2", false));
        let _ = client.apply(&mut chat, fresh("epoch-2"));
        let _ = client.apply(
            &mut chat,
            durable("epoch-2", 1, "entry-1", notice("under the new epoch")),
        );
        let _ = client.apply(&mut chat, caught_up("epoch-2", 1));

        assert_eq!(
            notices(&chat),
            vec!["under the new epoch"],
            "the old epoch's rows are gone",
        );
        assert_eq!(
            client.cursor(),
            Some(Cursor {
                epoch: "epoch-2".to_string(),
                seq: 1,
            }),
        );
    }

    /// A refusal leaves last-known chat visible, but clears the epoch. The next
    /// full block may represent a thread another writer selected, so it replaces
    /// that cache and restores only the local refusal ahead of new history.
    #[test]
    fn a_refused_cached_session_replaces_old_branch_rows_on_rejoin() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(
            &mut chat,
            durable(EPOCH, 1, "old-thread", notice("old thread only")),
        );
        let reason = "another writer held this session";
        let _ = client.apply(&mut chat, refusal(SESSION, "locked", reason));
        assert_eq!(notices(&chat), vec!["old thread only"]);
        assert_eq!(errors(&chat), vec![reason]);

        client.owe_reattach();
        let _ = client.apply(&mut chat, opening("new-thread", false));
        let _ = client.apply(&mut chat, fresh("new-thread"));
        let _ = client.apply(
            &mut chat,
            durable("new-thread", 1, "new-thread", notice("new thread only")),
        );
        let _ = client.apply(&mut chat, caught_up("new-thread", 1));

        assert_eq!(
            notices(&chat),
            vec!["new thread only"],
            "the old thread survived the authoritative full backfill",
        );
        assert_eq!(
            errors(&chat),
            vec![reason],
            "the action-local refusal vanished with the stale cache",
        );
        assert_eq!(
            client.cursor(),
            Some(Cursor {
                epoch: "new-thread".to_string(),
                seq: 1,
            }),
        );
    }

    #[test]
    fn an_on_change_state_re_emission_keeps_state_and_cursor() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 3, "entry-3", notice("one")));
        let _ = client.apply(&mut chat, durable(EPOCH, 4, "entry-4", notice("two")));
        let cursor = client.cursor();
        assert_eq!(cursor.as_ref().map(|cursor| cursor.seq), Some(4));

        // The host re-emits `state` whenever any of it changes. The client
        // asked for no attach, so nothing is adopted and nothing resets.
        let mut changed = settings();
        changed.model_id = "other-model".to_string();
        let _ = client.apply(&mut chat, state_with(EPOCH, true, changed.clone()));

        assert_eq!(notices(&chat), vec!["one", "two"]);
        assert_eq!(client.cursor(), cursor);
        assert_eq!(client.settings(), Some(&changed));
        assert_eq!(
            chat.footers().settings(AgentId::Main),
            Some(&changed),
            "the authoritative state frame updates what the footer renders",
        );
        assert!(client.working());
        assert!(
            client.lifecycle().is_running(AgentId::Main),
            "every state frame self-heals the main lifecycle mark",
        );
    }

    #[test]
    fn stale_epoch_frames_are_dropped_outside_an_attach_block() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 2, "entry-2", notice("ours")));
        let cursor = client.cursor();

        let mut abandoned = settings();
        abandoned.model_id = "abandoned-thread".to_string();
        let _ = client.apply(
            &mut chat,
            durable("epoch-0", 9, "entry-9", notice("from an abandoned thread")),
        );
        let _ = client.apply(&mut chat, state_with("epoch-0", true, abandoned));
        let _ = client.apply(
            &mut chat,
            caught_up_with(
                "epoch-0",
                99,
                TaskTable {
                    tasks: vec![task_summary(7)],
                },
                QueueState::default(),
            ),
        );

        assert_eq!(notices(&chat), vec!["ours"]);
        assert_eq!(client.cursor(), cursor);
        assert_eq!(client.settings(), Some(&settings()));
        assert!(!client.working());
        assert!(
            chat.tasks().is_empty(),
            "a dropped caught_up replaces no task table",
        );
    }

    #[test]
    fn entries_at_or_below_the_position_held_show_nothing() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 5, "entry-5", notice("first")));

        // The same entry re-delivered. Dropped, so the row keeps the text
        // it was applied with instead of being updated in place.
        let _ = client.apply(&mut chat, durable(EPOCH, 5, "entry-5", notice("second")));
        // And an older entry.
        let _ = client.apply(&mut chat, durable(EPOCH, 4, "entry-4", notice("earlier")));

        assert_eq!(notices(&chat), vec!["first"]);
    }

    /// An entry is applied whole, so the client offers the position of the
    /// last one it was given. A block moves it to the block's own position.
    #[test]
    fn the_cursor_is_the_position_of_the_last_entry_given() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 5, "entry-5", notice("five")));
        let _ = client.apply(&mut chat, durable(EPOCH, 9, "entry-9", notice("nine")));
        assert_eq!(client.cursor().map(|cursor| cursor.seq), Some(9));

        let _ = client.apply(&mut chat, opening(EPOCH, false));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 12));

        assert_eq!(
            client.cursor().map(|cursor| cursor.seq),
            Some(12),
            "a block commits whole",
        );
    }

    /// A block for a client that holds nothing has to say where it starts.
    /// One that does not is not followed: its entries are not shown, its
    /// position is not taken as a cursor, and the attach ends there. Taking
    /// it for the whole thread would show a tail as the session's start.
    /// The client does not ask again by itself, as a host that sent one
    /// such block sends another. A later block that starts afresh is
    /// followed.
    #[test]
    fn a_block_without_a_start_is_not_followed_by_a_client_that_holds_nothing() {
        for with_entry in [false, true] {
            let mut client = SessionClient::new(SESSION.into());
            let mut chat = chat();
            let _ = client.apply(&mut chat, opening(EPOCH, false));
            if with_entry {
                let _ = client.apply(&mut chat, durable(EPOCH, 9, "entry-9", notice("nine")));
            }
            let _ = client.apply(&mut chat, caught_up(EPOCH, 9));
            assert!(notices(&chat).is_empty(), "nothing of the block is shown");
            assert_eq!(client.cursor(), None, "the block's position is not taken");
            assert!(!client.needs_reattach(), "the client does not ask again");
            assert_eq!(client.attach_phase(), Attach::Live, "the attach ended");

            // A block that starts afresh is followed.
            let _ = client.apply(&mut chat, opening(EPOCH, false));
            let _ = client.apply(&mut chat, fresh(EPOCH));
            let _ = client.apply(&mut chat, durable(EPOCH, 9, "entry-9", notice("nine")));
            let _ = client.apply(&mut chat, caught_up(EPOCH, 9));
            assert_eq!(notices(&chat), ["nine"]);
            assert_eq!(client.cursor().map(|cursor| cursor.seq), Some(9));
        }
    }

    /// `frame`, an entries frame, as a host of a later build sends it:
    /// its first entry is of a kind this build cannot read.
    fn unreadable(frame: Frame) -> Frame {
        let mut frame = serde_json::to_value(&frame).expect("a frame");
        frame["entries"][0]["entry"]["type"] = serde_json::json!("kind_from_the_future");
        serde_json::from_value(frame).expect("the envelope still reads")
    }

    /// `frame`, an entries frame, with its first entry filed in a thread
    /// that no frame announced.
    fn of_an_unknown_thread(frame: Frame) -> Frame {
        let mut frame = serde_json::to_value(&frame).expect("a frame");
        frame["entries"][0]["thread"] = serde_json::json!(aj_session::ThreadId::from_u128(99));
        serde_json::from_value(frame).expect("the envelope still reads")
    }

    /// A block this client cannot use ends the attach, as a refusal does:
    /// the client is out of the block, follows nothing, says why, and
    /// does not ask again. Asking again would be answered with the same
    /// block.
    #[test]
    fn a_block_the_client_cannot_use_ends_the_attach_and_says_why() {
        let nine = || durable(EPOCH, 9, "entry-9", notice("nine"));
        let cases: [(&str, Vec<Frame>, &str); 3] = [
            (
                "an entry this build cannot read",
                vec![fresh(EPOCH), unreadable(nine())],
                "newer aj",
            ),
            (
                "an entry of a thread never announced",
                vec![fresh(EPOCH), of_an_unknown_thread(nine())],
                "did not expect",
            ),
            (
                "no start for a client that holds nothing",
                vec![],
                "did not expect",
            ),
        ];
        for (what, block, reason) in cases {
            let mut client = SessionClient::new(SESSION.into());
            let mut chat = chat();
            let _ = client.apply(&mut chat, opening(EPOCH, false));
            for frame in block {
                let _ = client.apply(&mut chat, frame);
            }
            let _ = client.apply(&mut chat, caught_up(EPOCH, 9));
            assert_eq!(
                client.attach_phase(),
                Attach::Live,
                "{what}: the block ended"
            );
            assert!(!client.holds_attachment(), "{what}");
            assert_eq!(client.cursor(), None, "{what}");
            assert!(!client.needs_reattach(), "{what}: nothing asks again");
            assert_eq!(client.withheld(), Some(Refusal::Other), "{what}");
            assert!(
                notices(&chat).is_empty(),
                "{what}: nothing of the block shows"
            );
            let said = errors(&chat);
            assert_eq!(said.len(), 1, "{what}: {said:?}");
            assert!(
                said[0].contains("cannot be shown") && said[0].contains(reason),
                "{what}: {said:?}"
            );
        }
    }

    /// A commit with an entry this build cannot read ends the attachment
    /// too. What the client showed stays, with the reason under it.
    #[test]
    fn a_commit_the_client_cannot_read_ends_the_attachment_and_keeps_what_it_showed() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 1, "entry-1", notice("one")));
        let two = unreadable(durable(EPOCH, 2, "entry-2", notice("two")));
        let _ = client.apply(&mut chat, two);
        assert_eq!(notices(&chat), ["one"]);
        assert!(!client.holds_attachment());
        assert!(!client.needs_reattach(), "nothing asks again");
        let said = errors(&chat);
        assert!(said.len() == 1 && said[0].contains("newer aj"), "{said:?}");
    }

    /// A commit that names a thread the client was never told of is
    /// different: the client lost track, and a block that starts afresh
    /// tells it every thread. So it asks for one.
    #[test]
    fn a_commit_of_an_unknown_thread_asks_for_a_block_that_starts_afresh() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 1, "entry-1", notice("one")));
        let two = of_an_unknown_thread(durable(EPOCH, 2, "entry-2", notice("two")));
        let _ = client.apply(&mut chat, two);
        assert!(client.needs_reattach());
        assert_eq!(client.cursor(), None, "it offers no position");
        assert!(errors(&chat).is_empty());
    }

    /// A block's entries are held until the block ends and shown together,
    /// by position. So one that arrives after a later one is neither lost
    /// nor shown out of place.
    #[test]
    fn a_block_shows_its_entries_by_position_whatever_order_they_arrive_in() {
        let (mut client, mut chat) = attached();

        let _ = client.apply(&mut chat, opening(EPOCH, false));
        let _ = client.apply(&mut chat, durable(EPOCH, 9, "entry-9", notice("nine")));
        let _ = client.apply(&mut chat, durable(EPOCH, 5, "entry-5", notice("five")));
        assert!(
            notices(&chat).is_empty(),
            "a block shows nothing before it ends"
        );
        let _ = client.apply(&mut chat, caught_up(EPOCH, 9));

        assert_eq!(notices(&chat), vec!["five", "nine"]);
        assert_eq!(
            client.cursor().map(|cursor| cursor.seq),
            Some(9),
            "the block committed whole at its own mark, which is also what \
             says this fixture was inside one: a `caught_up` outside a block \
             commits nothing",
        );
    }

    #[test]
    fn a_re_attach_quiesces_once_before_its_block() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, live(EPOCH, streaming_text("half a sen")));
        let _ = client.apply(&mut chat, live(EPOCH, compaction_start()));
        assert!(streaming(&chat), "the fold has transient detail");
        assert!(client.lifecycle().is_compacting(AgentId::Main));

        let _ = client.apply(&mut chat, opening(EPOCH, false));

        assert!(!streaming(&chat), "the block's opening state quiesced");
        assert!(!client.lifecycle().is_compacting(AgentId::Main));

        // Nothing quiesces again inside the block, so what the block
        // applies survives to the end of it. The compaction mark is the
        // witness because quiesce clears it and one event restores it.
        let _ = client.apply(&mut chat, live(EPOCH, compaction_start()));
        let _ = client.apply(
            &mut chat,
            durable(EPOCH, 1, "entry-1", notice("backfilled")),
        );
        let _ = client.apply(&mut chat, caught_up(EPOCH, 1));

        assert!(
            client.lifecycle().is_compacting(AgentId::Main),
            "the block quiesced once, before its frames",
        );
        assert_eq!(notices(&chat), vec!["backfilled"]);

        // An on-change `state` re-emission is not an attach block.
        let _ = client.apply(&mut chat, live(EPOCH, streaming_text("more")));
        let _ = client.apply(&mut chat, state(EPOCH, true));
        assert!(
            streaming(&chat),
            "a re-emitted state frame does not quiesce"
        );
    }

    /// The assistant rows of the Main transcript: text and whether final.
    fn assistant_rows(chat: &ChatState) -> Vec<(String, bool)> {
        let entries = chat.transcript(AgentId::Main).map(|t| t.entries());
        let rows = entries.into_iter().flatten().filter_map(|entry| {
            let EntryKind::Assistant(row) = &entry.kind else {
                return None;
            };
            let text = row.message.content.iter().filter_map(|part| match part {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            });
            Some((text.collect::<String>(), row.finalized))
        });
        rows.collect()
    }

    /// The commit of a response of the main agent at `seq`.
    fn response(seq: u64, text: &str) -> Frame {
        let AgentEvent::MessageUpdate { message, .. } = streaming_text(text) else {
            unreachable!("a streaming update carries its message");
        };
        crate::test_support::message_entry(SESSION, EPOCH, seq, message)
    }

    /// A response that was cut off mid-stream is no entry. Once the turn's
    /// entries arrive, a client that watched it stream shows what one that
    /// attaches afterwards shows: nothing of the partial.
    #[test]
    fn a_response_cut_off_mid_stream_leaves_nothing_once_entries_arrive() {
        let prompt = |seq, text: &str| {
            let message = AgentMessage::wire(Message::User(UserMessage::text(text)));
            crate::test_support::message_entry(SESSION, EPOCH, seq, message)
        };

        // The first attempt streams and is cut off. The retry streams and
        // is committed, with what it ended as and not what was painted.
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, prompt(2, "question"));
        let _ = client.apply(&mut chat, live(EPOCH, streaming_text("half an ans")));
        assert_eq!(assistant_rows(&chat), [("half an ans".into(), false)]);
        let _ = client.apply(
            &mut chat,
            live(
                EPOCH,
                AgentEvent::StreamRetry {
                    agent_id: AgentId::Main,
                    attempt: 1,
                    delay: std::time::Duration::from_millis(100),
                    error: "stream interrupted".into(),
                },
            ),
        );
        let _ = client.apply(
            &mut chat,
            live(
                EPOCH,
                AgentEvent::MessageStart {
                    agent_id: AgentId::Main,
                },
            ),
        );
        let _ = client.apply(&mut chat, live(EPOCH, streaming_text("the ans")));
        assert_eq!(
            assistant_rows(&chat),
            [("the ans".into(), false)],
            "the retry replaces the first attempt's partial response",
        );
        let _ = client.apply(&mut chat, response(3, "the answer"));
        assert_eq!(assistant_rows(&chat), [("the answer".into(), true)]);

        // A response that is cut off with nothing committed for it: the
        // turn's next entry is the next prompt.
        let _ = client.apply(&mut chat, live(EPOCH, streaming_text("never fin")));
        assert!(streaming(&chat));
        let _ = client.apply(&mut chat, prompt(4, "again"));
        assert!(!streaming(&chat), "the partial outlived the turn's entries");
        assert_eq!(assistant_rows(&chat), [("the answer".into(), true)]);

        // What a client shows that was given the same entries in a block.
        let mut late = SessionClient::new(SESSION.to_string());
        let mut attached_late = self::chat();
        let _ = late.apply(&mut attached_late, opening(EPOCH, false));
        let _ = late.apply(&mut attached_late, fresh(EPOCH));
        for frame in [
            prompt(2, "question"),
            response(3, "the answer"),
            prompt(4, "again"),
        ] {
            let _ = late.apply(&mut attached_late, frame);
        }
        let _ = late.apply(&mut attached_late, caught_up(EPOCH, 4));
        assert_eq!(assistant_rows(&attached_late), assistant_rows(&chat));
    }

    /// The commit at `seq` of a response of the main agent that calls
    /// `calls`, each `(call id, tool)`, in that order.
    fn calling(seq: u64, calls: &[(&str, &str)]) -> Frame {
        let AgentEvent::MessageUpdate { event, .. } = streaming_text("on it") else {
            unreachable!("a streaming update carries its event");
        };
        let AssistantMessageEvent::TextDelta { mut partial, .. } = event else {
            unreachable!("a text delta");
        };
        partial.stop_reason = StopReason::ToolUse;
        for (id, tool) in calls {
            let call = aj_models::types::ToolCall {
                is_raw: false,
                id: id.to_string(),
                name: tool.to_string(),
                arguments: serde_json::json!({ "command": id }),
            };
            partial.content.push(AssistantContent::ToolCall(call));
        }
        let message = AgentMessage::wire(Message::Assistant(partial));
        crate::test_support::message_entry(SESSION, EPOCH, seq, message)
    }

    /// The commit at `seq` of the result of call `call`.
    fn result(seq: u64, call: &str, tool: &str) -> Frame {
        let result = aj_models::types::ToolResultMessage::text(call, tool, "done", false);
        let message = AgentMessage::wire(Message::ToolResult(result));
        crate::test_support::message_entry(SESSION, EPOCH, seq, message)
    }

    fn tool_start(call: &str, tool: &str) -> Frame {
        let event = AgentEvent::ToolExecutionStart {
            agent_id: AgentId::Main,
            call_id: call.to_string(),
            tool: tool.to_string(),
            args: serde_json::json!({ "command": call }),
        };
        live(EPOCH, event)
    }

    /// The announcement that call `call` ended, which a host sends after
    /// the commit of the call's result.
    fn tool_end(call: &str, tool: &str) -> Frame {
        let event = AgentEvent::ToolExecutionEnd {
            agent_id: AgentId::Main,
            call_id: call.to_string(),
            tool: tool.to_string(),
            is_error: false,
        };
        live(EPOCH, event)
    }

    /// The main transcript's rows that stand for a call: a cell as its
    /// call id and whether it finished, a sub-agent's box as `sub N`.
    fn call_rows(chat: &ChatState) -> Vec<(String, bool)> {
        let entries = chat.transcript(AgentId::Main).map(|t| t.entries());
        let rows = entries
            .into_iter()
            .flatten()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Tool(cell) => Some((
                    cell.call_id.clone(),
                    cell.status != crate::chat::ToolStatus::Running,
                )),
                EntryKind::SubAgent(sub) => Some((format!("sub {}", sub.child), false)),
                _ => None,
            });
        rows.collect()
    }

    fn waiting(calls: &[&str]) -> Vec<(String, bool)> {
        calls.iter().map(|call| (call.to_string(), false)).collect()
    }

    /// A call's cell opens with the entry of the message that makes it,
    /// before the call starts, and stays in the order of the calls
    /// whatever order the calls start and finish in.
    #[test]
    fn cells_open_with_their_message_and_keep_call_order() {
        let (mut client, mut chat) = attached();
        let calls = [("a", "bash"), ("b", "bash"), ("c", "bash")];
        let _ = client.apply(&mut chat, calling(2, &calls));
        assert_eq!(
            call_rows(&chat),
            waiting(&["a", "b", "c"]),
            "every call shows, waiting, as soon as its message is committed",
        );

        // The calls start and finish backwards, so their results are
        // committed backwards too.
        for call in ["c", "b", "a"] {
            let _ = client.apply(&mut chat, tool_start(call, "bash"));
        }
        let _ = client.apply(&mut chat, result(3, "c", "bash"));
        let _ = client.apply(&mut chat, tool_end("c", "bash"));
        let _ = client.apply(&mut chat, result(4, "b", "bash"));
        assert_eq!(
            call_rows(&chat),
            [("a".into(), false), ("b".into(), true), ("c".into(), true)],
        );
        let _ = client.apply(&mut chat, tool_end("b", "bash"));
        let _ = client.apply(&mut chat, result(5, "a", "bash"));
        let _ = client.apply(&mut chat, tool_end("a", "bash"));
        assert_eq!(
            call_rows(&chat),
            [("a".into(), true), ("b".into(), true), ("c".into(), true)],
        );

        // A client that was given the same entries in a block and saw
        // none of the live events shows the same cells in the same places.
        let mut late = SessionClient::new(SESSION.to_string());
        let mut late_chat = self::chat();
        let _ = late.apply(&mut late_chat, opening(EPOCH, true));
        let _ = late.apply(&mut late_chat, fresh(EPOCH));
        let _ = late.apply(&mut late_chat, calling(2, &calls));
        let _ = late.apply(&mut late_chat, result(3, "b", "bash"));
        let _ = late.apply(&mut late_chat, caught_up(EPOCH, 3));
        assert_eq!(
            call_rows(&late_chat),
            [("a".into(), false), ("b".into(), true), ("c".into(), false)],
            "a call without a result shows where its message asked for it",
        );
    }

    /// One cell per call id, whichever of a call's inputs arrive, arrive
    /// twice, or arrive ahead of the message that makes the call.
    #[test]
    fn a_call_has_one_cell_under_duplicated_and_missing_live_events() {
        let calls = [("a", "bash"), ("b", "bash")];
        let both_done = [("a".to_string(), true), ("b".to_string(), true)];

        // Every live event twice, around the results' entries.
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, calling(2, &calls));
        for (seq, call) in [(3, "a"), (4, "b")] {
            for _ in 0..2 {
                let _ = client.apply(&mut chat, tool_start(call, "bash"));
            }
            let _ = client.apply(&mut chat, result(seq, call, "bash"));
            for _ in 0..2 {
                let _ = client.apply(&mut chat, tool_end(call, "bash"));
            }
        }
        assert_eq!(call_rows(&chat), both_done);
        let _ = client.apply(&mut chat, tool_start("a", "bash"));
        assert_eq!(call_rows(&chat), both_done, "a late start reopens nothing");

        // No live event at all, then only an end, then only a start. An
        // end is an announcement and finishes nothing: the result's entry
        // does.
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, calling(2, &calls));
        let _ = client.apply(&mut chat, tool_end("b", "bash"));
        assert_eq!(call_rows(&chat), waiting(&["a", "b"]));
        let _ = client.apply(&mut chat, result(3, "a", "bash"));
        let _ = client.apply(&mut chat, result(4, "b", "bash"));
        assert_eq!(call_rows(&chat), both_done);

        // The live events of a call arrive before the message that makes
        // it: the cell they opened is the call's cell from then on.
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, tool_start("b", "bash"));
        let _ = client.apply(&mut chat, tool_end("b", "bash"));
        let _ = client.apply(&mut chat, calling(2, &calls));
        let _ = client.apply(&mut chat, tool_start("a", "bash"));
        let _ = client.apply(&mut chat, result(3, "a", "bash"));
        let _ = client.apply(&mut chat, result(4, "b", "bash"));
        let mut rows = call_rows(&chat);
        rows.sort();
        assert_eq!(rows, both_done);
    }

    /// The calls of a response that failed are abandoned output: none of
    /// them runs, so none shows a cell that would wait forever.
    #[test]
    fn the_calls_of_a_failed_response_show_no_cell() {
        let (mut client, mut chat) = attached();
        let Frame::Entries { entries, .. } = calling(2, &[("a", "bash")]) else {
            unreachable!("a commit");
        };
        let mut read = entries.read().expect("entries this build reads");
        let entry = std::sync::Arc::make_mut(&mut read.entries[0].entry);
        let aj_session::LogEntryKind::Message { message } = &mut entry.entry else {
            unreachable!("a message entry");
        };
        let aj_agent::message::AgentMessageKind::Wire(Message::Assistant(response)) =
            &mut message.kind
        else {
            unreachable!("a response");
        };
        response.stop_reason = StopReason::Error;
        let failed = Frame::Entries {
            thread: None,
            session: SESSION.to_string(),
            epoch: EPOCH.to_string(),
            start: None,
            entries: read.sent(),
        };
        let _ = client.apply(&mut chat, failed);
        assert_eq!(call_rows(&chat), []);
    }

    /// The commit at `seq` that starts sub-agent 1's run for call `call`.
    fn spawn(seq: u64, call: &str) -> Frame {
        let entry = aj_session::LogEntry {
            id: format!("spawn-{seq}"),
            parent_id: None,
            timestamp: None,
            thread: aj_session::ThreadKind::Sub,
            agent_id: Some(1),
            entry: aj_session::LogEntryKind::SubAgentSpawn {
                inherit_context: false,
                task: "look into it".into(),
                tool_name: "agent".into(),
                call_id: Some(call.to_string()),
                background: false,
                settings: settings(),
            },
        };
        let main = aj_session::ThreadInfo {
            id: aj_session::ThreadId::from_u128(1),
            sub_agent: None,
            parent: None,
        };
        let run = aj_session::ThreadInfo {
            id: aj_session::ThreadId::from_u128(2),
            sub_agent: Some(1),
            parent: Some((aj_session::ThreadId::from_u128(1), seq - 1)),
        };
        Frame::Entries {
            thread: None,
            session: SESSION.to_string(),
            epoch: EPOCH.to_string(),
            start: None,
            entries: aj_session::Entries {
                threads: vec![main, run],
                entries: vec![aj_session::PlacedEntry {
                    seq,
                    thread: aj_session::ThreadId::from_u128(2),
                    entry: std::sync::Arc::new(entry),
                }],
            }
            .sent(),
        }
    }

    /// A delegation call shows no cell: its sub-agent's box stands for it,
    /// in the call's place among the calls of its message.
    #[test]
    fn a_sub_agent_box_takes_the_place_of_its_call() {
        let (mut client, mut chat) = attached();
        let calls = [("first", "bash"), ("delegate", "agent"), ("last", "bash")];
        let _ = client.apply(&mut chat, calling(2, &calls));
        assert_eq!(call_rows(&chat), waiting(&["first", "last"]));
        let _ = client.apply(&mut chat, tool_start("last", "bash"));
        let _ = client.apply(&mut chat, tool_start("delegate", "agent"));
        let _ = client.apply(&mut chat, spawn(3, "delegate"));
        assert_eq!(call_rows(&chat), waiting(&["first", "sub 1", "last"]));
    }

    /// The entries of several commits as one frame, which says the block
    /// it is in starts afresh and shows from `shown_from` when that is given.
    fn block_of(frames: Vec<Frame>, shown_from: Option<u64>) -> Frame {
        let mut all = aj_wire::Entries::default();
        for frame in frames {
            let Frame::Entries { entries, .. } = frame else {
                unreachable!("a commit");
            };
            all.threads = entries.threads;
            all.entries.extend(entries.entries);
        }
        Frame::Entries {
            thread: None,
            session: SESSION.to_string(),
            epoch: EPOCH.to_string(),
            start: shown_from.map(|shown_from| aj_wire::ViewStart {
                from: 1,
                usage: Default::default(),
                sub_usage: Default::default(),
                shown_from,
            }),
            entries: all,
        }
    }

    #[test]
    fn a_fork_can_reuse_a_provider_call_and_task_number_without_claiming_the_inherited_launch() {
        use crate::test_support::message_entry;
        use aj_agent::tool::ToolDetails;
        use aj_models::types::ToolResultMessage;

        let fork = aj_session::ThreadId::from_u128(2);
        let block = |shown_from| {
            let mut frames = Vec::new();
            for (seq, command) in [(1, "original"), (3, "fork")] {
                let call = crate::test_support::calling(
                    "",
                    "call-1",
                    "bash",
                    serde_json::json!({"command": command}),
                );
                let mut result = ToolResultMessage::text("call-1", "bash", command, false);
                result.details = Some(serde_json::json!({
                    "kind": "bash", "command": command, "stdout": command, "stderr": "", "task_id": 7,
                }));
                for (at, message) in [
                    (seq, Message::Assistant(call)),
                    (seq + 1, Message::ToolResult(result)),
                ] {
                    frames.push(message_entry(
                        SESSION,
                        EPOCH,
                        at,
                        AgentMessage::wire(message),
                    ));
                }
            }
            let mut frame = block_of(frames, Some(shown_from));
            let Frame::Entries { entries, .. } = &mut frame else {
                unreachable!()
            };
            entries.threads.push(aj_wire::ThreadInfo {
                id: fork,
                sub_agent: None,
                parent: Some((entries.threads[0].id, 2)),
            });
            for placed in &mut entries.entries[2..] {
                placed.thread = fork;
            }
            frame
        };

        // Full replay and a page on either side of the fork point must
        // agree, including when a call and its result straddle the page.
        for shown_from in 1..=4 {
            let mut client = SessionClient::for_thread(aj_wire::ThreadAddress {
                session: SESSION.into(),
                thread: fork,
            });
            let mut chat = chat();
            let apply = |client: &mut SessionClient, chat: &mut ChatState, mut frame: Frame| {
                frame.set_thread(fork);
                let _ = client.apply(chat, frame);
            };
            apply(&mut client, &mut chat, opening(EPOCH, false));
            let frame = block(shown_from);
            apply(&mut client, &mut chat, frame.clone());
            let task = task_summary(7);
            let table = TaskTable {
                tasks: vec![task.clone()],
            };
            apply(
                &mut client,
                &mut chat,
                caught_up_with(EPOCH, 4, table, QueueState::default()),
            );
            if shown_from > 1 {
                let Frame::Entries { mut entries, .. } = frame else {
                    unreachable!()
                };
                entries.entries.retain(|p| p.seq < shown_from);
                assert!(client.apply_history(
                    &mut chat,
                    aj_wire::HistoryPage {
                        epoch: EPOCH.into(),
                        page: aj_wire::Page {
                            agent: AgentId::Main,
                            start: 1,
                            end: shown_from,
                            usage: Some(Usage::default()),
                            sub_usage: Default::default(),
                            entries,
                        },
                    }
                ));
            }

            let check = |chat: &ChatState| {
                let cells: Vec<_> = chat
                    .transcript(AgentId::Main)
                    .unwrap()
                    .entries()
                    .iter()
                    .filter_map(|row| match &row.kind {
                        EntryKind::Tool(cell) => Some(cell),
                        _ => None,
                    })
                    .collect();
                assert_eq!(cells.len(), 2, "shown from {shown_from}");
                for (cell, command) in cells.into_iter().zip(["original", "fork"]) {
                    assert_eq!(cell.args["command"], command);
                    assert!(
                        matches!(&cell.details, Some(ToolDetails::Bash { stdout, task_id: Some(7), .. }) if stdout == command)
                    );
                    assert_eq!(
                        cell.launched_task(chat.tasks()).is_some(),
                        command == "fork",
                        "{command}, shown from {shown_from}"
                    );
                }
            };
            check(&chat);
            // Drop all task links on a delta reattach. A delayed start
            // must find the fork's launch even after prepending the page.
            apply(&mut client, &mut chat, opening(EPOCH, false));
            apply(&mut client, &mut chat, caught_up(EPOCH, 4));
            assert!(chat.tasks().is_empty());
            apply(
                &mut client,
                &mut chat,
                live(
                    EPOCH,
                    AgentEvent::TaskStart {
                        agent_id: task.owner,
                        task_id: task.id,
                        call_id: task.call_id,
                        kind: task.kind,
                        label: task.label,
                    },
                ),
            );
            check(&chat);
        }
    }

    /// A call made before the position a client shows from and answered
    /// after it has one cell: where its result is, until the page with
    /// its message arrives, and from then on where the message asked for
    /// it, with the result it had.
    #[test]
    fn a_page_boundary_between_a_call_and_its_result_leaves_one_cell() {
        let calls = [("a", "bash"), ("b", "bash")];
        let prompt = AgentMessage::wire(Message::User(UserMessage::text("go")));
        let prompt = crate::test_support::message_entry(SESSION, EPOCH, 2, prompt);
        let history = || vec![prompt.clone(), calling(3, &calls)];

        let mut client = SessionClient::new(SESSION.to_string());
        let mut chat = chat();
        let _ = client.apply(&mut chat, opening(EPOCH, true));
        let mut held = history();
        held.push(result(4, "a", "bash"));
        let _ = client.apply(&mut chat, block_of(held, Some(4)));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 4));
        assert_eq!(call_rows(&chat), [("a".into(), true)]);
        // The other call's start is announced while its message is not shown.
        let _ = client.apply(&mut chat, tool_start("b", "bash"));
        assert_eq!(call_rows(&chat), [("a".into(), true), ("b".into(), false)]);

        let Frame::Entries { entries, .. } = block_of(history(), None) else {
            unreachable!("entries");
        };
        let page = aj_wire::HistoryPage {
            epoch: EPOCH.to_string(),
            page: aj_wire::Page {
                agent: AgentId::Main,
                start: 1,
                end: 4,
                usage: Some(Usage::default()),
                sub_usage: Default::default(),
                entries,
            },
        };
        assert!(client.apply_history(&mut chat, page));
        let kinds = |chat: &ChatState| -> Vec<&'static str> {
            let entries = chat.transcript(AgentId::Main).expect("main").entries();
            let kinds = entries.iter().map(|entry| match &entry.kind {
                EntryKind::User(_) => "prompt",
                EntryKind::Assistant(_) => "response",
                EntryKind::RoundUsage(_) => "usage",
                EntryKind::Tool(_) => "cell",
                _ => "other",
            });
            kinds.collect()
        };
        assert_eq!(
            kinds(&chat),
            ["prompt", "response", "usage", "cell", "cell"]
        );
        assert_eq!(
            call_rows(&chat),
            [("a".into(), true), ("b".into(), false)],
            "each call keeps the one cell it had, with what it showed",
        );
        let _ = client.apply(&mut chat, result(5, "b", "bash"));
        assert_eq!(
            kinds(&chat),
            ["prompt", "response", "usage", "cell", "cell"]
        );
        assert_eq!(call_rows(&chat), [("a".into(), true), ("b".into(), true)]);
    }

    #[test]
    fn a_first_attach_does_not_quiesce() {
        let mut client = SessionClient::new(SESSION.to_string());
        let mut chat = chat();
        // Transient state this client did not build. Having adopted no
        // epoch, a first attach has nothing of its own to quiesce and
        // leaves it alone.
        let mut local = AgentLifecycle::default();
        let _ = reduce(&mut chat, &mut local, streaming_text("local"));

        let _ = client.apply(&mut chat, opening(EPOCH, false));

        assert!(streaming(&chat));
    }

    /// `frame`, a `state`, saying that the sub-agents `running` have a turn
    /// in flight.
    fn running(mut frame: Frame, running: &[usize]) -> Frame {
        if let Frame::State { sub_agents, .. } = &mut frame {
            sub_agents.running = running.to_vec();
        }
        frame
    }

    /// Which agents run is what the latest `state` frame says, for the
    /// main agent and for sub-agents, and nothing else changes it: not a
    /// lifecycle event, and not a frame that never arrived.
    #[test]
    fn the_running_marks_are_what_the_latest_state_says() {
        let (mut client, mut chat) = attached();
        let marks = |client: &SessionClient| {
            let life = client.lifecycle();
            (
                life.is_running(AgentId::Main),
                life.is_running(AgentId::Sub(1)),
            )
        };
        for agent in [AgentId::Main, AgentId::Sub(1)] {
            let start = AgentEvent::AgentStart {
                agent_id: agent,
                assignment_pending: false,
            };
            let _ = client.apply(&mut chat, live(EPOCH, start));
        }
        assert_eq!(marks(&client), (false, false), "an event marks nothing");

        let both = running(state_with(EPOCH, true, settings()), &[1]);
        let _ = client.apply(&mut chat, both);
        assert_eq!(marks(&client), (true, true));
        for agent in [AgentId::Main, AgentId::Sub(1)] {
            let end = AgentEvent::AgentEnd {
                agent_id: agent,
                assignment_pending: false,
                waiting: false,
            };
            let _ = client.apply(&mut chat, live(EPOCH, end));
        }
        assert_eq!(marks(&client), (true, true), "an event clears nothing");

        // The frames that said the sub-agent ended and another turn of it
        // started were coalesced away. The next one is the whole answer.
        let _ = client.apply(&mut chat, state_with(EPOCH, false, settings()));
        assert_eq!(marks(&client), (false, false));
        assert!(!client.working());
    }

    #[test]
    fn state_working_spins_for_a_joiner_mid_turn() {
        let mut client = SessionClient::new(SESSION.to_string());
        let mut chat = chat();

        let _ = client.apply(&mut chat, opening(EPOCH, true));
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 3));

        assert!(client.lifecycle().is_running(AgentId::Main));
        assert!(client.working());
    }

    #[test]
    fn first_attach_settings_are_available_once_without_reconnect_duplication() {
        let mut client = SessionClient::new(SESSION.to_string());
        let mut chat = chat();
        let _ = client.apply(
            &mut chat,
            opening_with_warning(
                EPOCH,
                false,
                settings(),
                Some("the host has no credentials"),
            ),
        );
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert_eq!(
            client
                .take_first_attach_settings()
                .map(|settings| settings.model_id),
            Some("scripted".to_string()),
        );
        assert!(client.take_first_attach_settings().is_none());
        assert_eq!(
            client.take_first_attach_credential_warning().as_deref(),
            Some("the host has no credentials"),
        );
        assert!(client.take_first_attach_credential_warning().is_none());

        let _ = client.apply(
            &mut chat,
            opening_with_warning(
                EPOCH,
                false,
                settings(),
                Some("a reconnect found another credential problem"),
            ),
        );
        assert!(
            client.take_first_attach_settings().is_none(),
            "a reconnect does not regenerate the local restore summary",
        );
        assert!(
            client.take_first_attach_credential_warning().is_none(),
            "a reconnect does not repeat its credential warning",
        );
    }

    /// First-attach presentation commits with the block. A State from a block
    /// that never reached Caught cannot freeze a stale settings summary or
    /// credential warning ahead of the retry that did.
    #[test]
    fn an_interrupted_first_attach_keeps_the_successful_blocks_presentation() {
        let mut client = SessionClient::new(SESSION.to_string());
        let mut chat = chat();
        let _ = client.apply(
            &mut chat,
            opening_with_warning(EPOCH, false, settings(), Some("stale warning")),
        );
        // The stream carrying that block was lost before its `caught_up`, and
        // the retry's block opens over it.
        let mut current = settings();
        current.model_id = "current-model".into();
        let _ = client.apply(
            &mut chat,
            opening_with_warning(EPOCH, false, current, Some("current warning")),
        );
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));

        assert_eq!(
            client
                .take_first_attach_settings()
                .map(|settings| settings.model_id)
                .as_deref(),
            Some("current-model"),
        );
        assert_eq!(
            client.take_first_attach_credential_warning().as_deref(),
            Some("current warning"),
        );
    }

    #[test]
    fn interruption_presentation_requires_a_committed_fresh_block() {
        let mut client = SessionClient::new(SESSION.to_string());
        let mut chat = chat();
        let mut interrupted = opening(EPOCH, false);
        if let Frame::State {
            turn_interrupted, ..
        } = &mut interrupted
        {
            *turn_interrupted = true;
        }
        let _ = client.apply(&mut chat, interrupted.clone());
        assert!(client.take_attach_interruption_notice().is_none());
        // Retry replaces an uncommitted opening state.
        let _ = client.apply(&mut chat, opening(EPOCH, false));
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert!(client.take_attach_interruption_notice().is_none());
        let _ = client.apply(&mut chat, interrupted.clone());
        let _ = client.apply(&mut chat, fresh(EPOCH));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert_eq!(
            client.take_attach_interruption_notice(),
            Some(crate::session_setup::TURN_INTERRUPTED_NOTICE)
        );
        assert!(client.take_attach_interruption_notice().is_none());
        // Incremental reattach retains the transcript and must not repeat it.
        let _ = client.apply(&mut chat, interrupted);
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert!(client.take_attach_interruption_notice().is_none());
    }

    /// Neither task nor queue events are replayable, so `caught_up` carries
    /// both tables and a same-epoch re-attach replaces what the client held:
    /// a task that ended while it was away reads as ended, and an agent whose
    /// queue drained in the gap shows nothing pending. Events that raced the
    /// host's snapshot replay after it without undoing it.
    #[test]
    fn caught_up_replaces_the_task_table_and_queues() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(
            &mut chat,
            live(
                EPOCH,
                AgentEvent::TaskStart {
                    agent_id: AgentId::Main,
                    task_id: 7,
                    call_id: "call-1".into(),
                    kind: TaskKind::Bash {
                        command: "sleep 1".into(),
                    },
                    label: "sleep 1".into(),
                },
            ),
        );
        let _ = client.apply(
            &mut chat,
            live(
                EPOCH,
                AgentEvent::QueueUpdate {
                    agent_id: AgentId::Sub(1),
                    steering: vec![queued("drained in the gap")],
                    follow_up: Vec::new(),
                },
            ),
        );
        assert_eq!(chat.tasks()[&7].status, TaskStatus::Running);
        assert_eq!(chat.queue().queues.len(), 1);

        let _ = client.apply(&mut chat, opening(EPOCH, false));
        let _ = client.apply(
            &mut chat,
            caught_up_with(
                EPOCH,
                0,
                TaskTable {
                    tasks: vec![TaskSummary {
                        status: TaskStatus::Exited(Some(0)),
                        ..task_summary(7)
                    }],
                },
                QueueState {
                    queues: vec![AgentQueue {
                        agent_id: AgentId::Main,
                        steering: Vec::new(),
                        follow_up: vec![queued("queued in the gap")],
                    }],
                },
            ),
        );

        assert_eq!(chat.tasks()[&7].status, TaskStatus::Exited(Some(0)));
        assert_eq!(chat.queue().queues.len(), 1);
        assert_eq!(chat.queue().queues[0].agent_id, AgentId::Main);

        // A `TaskStart` published before the snapshot replays after it and
        // must not reopen the task.
        let _ = client.apply(
            &mut chat,
            live(
                EPOCH,
                AgentEvent::TaskStart {
                    agent_id: AgentId::Main,
                    task_id: 7,
                    call_id: "call-1".into(),
                    kind: TaskKind::Bash {
                        command: "sleep 1".into(),
                    },
                    label: "sleep 1".into(),
                },
            ),
        );
        assert_eq!(chat.tasks()[&7].status, TaskStatus::Exited(Some(0)));
        assert_eq!(chat.tasks().len(), 1);
    }

    /// A block's opening `state` says which agents run like any other
    /// `state`: a client that was away holds what the host says now,
    /// whatever it held before, and a first attach holds the same.
    #[test]
    fn a_block_s_opening_state_says_which_sub_agents_run() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(
            &mut chat,
            running(state_with(EPOCH, true, settings()), &[1]),
        );
        assert!(client.lifecycle().is_running(AgentId::Sub(1)));

        // The main turn ended in the gap. The background sub goes on.
        let _ = client.apply(&mut chat, running(opening(EPOCH, false), &[1]));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert!(!client.lifecycle().is_running(AgentId::Main));
        assert!(client.lifecycle().is_running(AgentId::Sub(1)));

        // It ended in the next gap, and nothing but the block says so.
        let _ = client.apply(&mut chat, opening(EPOCH, false));
        let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
        assert!(!client.lifecycle().is_running(AgentId::Sub(1)));

        let mut late = SessionClient::new(SESSION.to_string());
        let _ = late.apply(&mut chat, running(opening(EPOCH, false), &[1]));
        assert!(late.lifecycle().is_running(AgentId::Sub(1)));
    }

    /// A draft's context notice shows once however the frames of the
    /// session's creation arrive: the `state` that no longer says draft
    /// before the commit with the `Context` entry, after it, or a late
    /// `state` that still says draft.
    #[test]
    fn a_draft_s_context_shows_once_whichever_of_state_and_commit_arrives_first() {
        let context = aj_session::SessionContext {
            system_prompt: None,
            files: Vec::new(),
            skills: Vec::new(),
        };
        let text = context.notice();
        // A session as a host sets one up: its prompt and context join the
        // draft, and the first message stores it in one commit.
        let dir = tempfile::tempdir().expect("a scratch directory");
        let store = aj_session::ProjectSessions::new(dir.path().to_path_buf());
        let mut log = aj_session::SessionLog::create(&store).expect("a session");
        log.set_system_prompt("p".into()).expect("a prompt");
        let context = aj_session::LogEntryKind::Context { context };
        log.append(AgentId::Main, context).expect("the context");
        assert_eq!(log.last_seq(), 0, "nothing is stored of a draft");
        let prompt = AgentMessage::wire(Message::User(UserMessage::text("hello")));
        let prompt = aj_session::LogEntryKind::Message { message: prompt };
        log.append(AgentId::Main, prompt).expect("the prompt");
        let commit = log.client_read().block(Some(0)).expect("read the commit");
        let created = Frame::Entries {
            thread: None,
            session: SESSION.to_string(),
            epoch: EPOCH.to_string(),
            start: None,
            entries: commit.entries.sent(),
        };
        let draft = |frame: Frame| match frame {
            Frame::State { draft_context, .. } if draft_context.is_some() => unreachable!(),
            mut frame => {
                if let Frame::State { draft_context, .. } = &mut frame {
                    *draft_context = Some(text.clone());
                }
                frame
            }
        };
        for state_first in [true, false] {
            let mut client = SessionClient::new(SESSION.to_string());
            let mut chat = chat();
            let _ = client.apply(&mut chat, draft(opening(EPOCH, false)));
            let _ = client.apply(&mut chat, fresh(EPOCH));
            let _ = client.apply(&mut chat, caught_up(EPOCH, 0));
            assert_eq!(notices(&chat), vec![text.clone()]);
            let _ = client.apply(&mut chat, draft(state_with(EPOCH, false, settings())));
            let _ = client.apply_local(&mut chat, notice("raised locally"));

            let stored = state_with(EPOCH, true, settings());
            let mut frames = vec![stored, created.clone()];
            if !state_first {
                frames.reverse();
            }
            for frame in frames {
                let _ = client.apply(&mut chat, frame);
            }
            let expected = vec![text.clone(), "raised locally".to_string()];
            assert_eq!(notices(&chat), expected, "state first: {state_first}");

            // One that still says draft was in flight.
            let _ = client.apply(&mut chat, draft(state_with(EPOCH, true, settings())));
            assert_eq!(notices(&chat), expected);
        }
    }

    #[test]
    fn a_queue_update_frame_updates_the_queue_snapshot() {
        let (mut client, mut chat) = attached();
        assert!(chat.queue().queues.is_empty());

        assert!(
            client
                .apply(
                    &mut chat,
                    live(
                        EPOCH,
                        AgentEvent::QueueUpdate {
                            agent_id: AgentId::Main,
                            steering: Vec::new(),
                            follow_up: vec![queued("later")],
                        },
                    ),
                )
                .0
        );

        assert_eq!(chat.queue().queues.len(), 1);
        assert_eq!(chat.queue().queues[0].agent_id, AgentId::Main);
        assert_eq!(chat.queue().queues[0].follow_up.len(), 1);

        // Each event carries a full snapshot, so the next one replaces the
        // agent's entry rather than adding to it.
        let _ = client.apply(
            &mut chat,
            live(
                EPOCH,
                AgentEvent::QueueUpdate {
                    agent_id: AgentId::Main,
                    steering: vec![queued("now")],
                    follow_up: Vec::new(),
                },
            ),
        );

        assert_eq!(chat.queue().queues.len(), 1);
        assert_eq!(chat.queue().queues[0].steering.len(), 1);
        assert!(chat.queue().queues[0].follow_up.is_empty());
    }

    #[test]
    fn a_reset_frame_requires_a_re_attach_and_keeps_the_cursor() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 2, "entry-2", notice("one")));
        let _ = client.apply(&mut chat, durable(EPOCH, 3, "entry-3", notice("two")));
        assert!(!client.needs_reattach());

        let _ = client.apply(
            &mut chat,
            Frame::Reset {
                thread: None,
                session: SESSION.to_string(),
            },
        );

        assert!(client.needs_reattach());
        assert_eq!(
            client.cursor(),
            Some(Cursor {
                epoch: EPOCH.to_string(),
                seq: 3,
            }),
            "the cursor stays valid to offer",
        );
        assert_eq!(notices(&chat), vec!["one", "two"]);

        client.attach_requested();
        assert!(
            !client.needs_reattach(),
            "asking for the attach discharges it",
        );
    }

    #[test]
    fn a_local_event_folds_without_an_envelope() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(
            &mut chat,
            durable(EPOCH, 2, "entry-2", notice("from the host")),
        );

        // A frontend's own notice: no epoch, no seq, so neither the epoch
        // filter nor the cursor has anything to say about it.
        assert!(client.apply_local(&mut chat, notice("raised locally")).0);

        assert_eq!(notices(&chat), vec!["from the host", "raised locally"]);
        assert_eq!(
            client.cursor().map(|cursor| cursor.seq),
            Some(2),
            "a local event moves no cursor",
        );
    }

    #[test]
    fn a_caught_up_outside_a_block_commits_nothing() {
        let (mut client, mut chat) = attached();
        let _ = client.apply(&mut chat, durable(EPOCH, 5, "entry-5", notice("five")));
        let cursor = client.cursor();

        // No attach was asked for, so this names entries the client never
        // applied. Committing it would silently skip 6..40 on the next
        // re-attach.
        let _ = client.apply(&mut chat, caught_up(EPOCH, 40));

        assert_eq!(client.cursor(), cursor);
    }

    #[test]
    fn non_contiguous_seqs_apply_without_gap_detection() {
        let (mut client, mut chat) = attached();
        for (seq, text) in [(2, "two"), (3, "three"), (7, "seven")] {
            let _ = client.apply(
                &mut chat,
                durable(EPOCH, seq, &format!("entry-{seq}"), notice(text)),
            );
        }

        assert_eq!(notices(&chat), vec!["two", "three", "seven"]);
        assert_eq!(client.cursor().map(|cursor| cursor.seq), Some(7));

        // Entry 7 is the high-water mark despite the gap below it.
        let _ = client.apply(&mut chat, durable(EPOCH, 7, "entry-7", notice("again")));
        assert_eq!(notices(&chat), vec!["two", "three", "seven"]);
    }
}
