//! The client's view of every session a peer offers.
//!
//! One [`SessionDirectory`] holds two very different kinds of knowledge, and
//! keeping them apart is the point of the type:
//!
//! - A row per session the peer reports, from the `list` frames. This is all
//!   a client knows about a session it has never opened, and it is where the
//!   unseen-output glyph comes from.
//! - A [`ThreadClient`] plus a transcript per session in the working set.
//!   Live frames keep arriving for these while they sit in the background,
//!   which is what makes switching to one a view swap rather than a rebuild.
//!
//! Background attachment is a bounded working set, LRU over focus.
//! Retaining a session costs a live driver and a held lock on the
//! host, so browsing the store must not leave one behind per session visited.
//! [`WORKING_SET`] bounds it, the focused session is never the one dropped,
//! and a session that falls out keeps its `list` row and so keeps carrying its
//! attention signal. The set holds no archived session but the one the user is
//! in: archiving says they are done there, and dropping it is what lets the
//! host release it. The bit arrives on a row and the exemption moves with
//! focus, so the rule is applied at both (see
//! [`SessionDirectory::retire_archived`]).
//!
//! Every attached session holds a stable model cell shared with its frontend.
//! Focus selects a session without moving its data, and background frames fold
//! into the same cell its view reads. Detachment clears reconstructible data
//! even when a frontend retains that cell for a later visit.
//!
//! Attaching is not this type's job: it owns no stream and does no IO. The
//! caller attaches the set [`SessionDirectory::attach_requests`] names and
//! reports the open ([`SessionDirectory::attach_requested`]), and a session
//! dropped from the working set is detached by that same reopen leaving it
//! unnamed.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use aj_agent::events::{AgentEvent, AgentId};
use aj_wire::{DirectoryHost, Frame, SessionSummary, ThreadAddress, ThreadSummary};

use crate::chat::{ChatState, Redraw};
use crate::client::{Refusal, ThreadClient};
use crate::host::AttachRequest;

/// What a refused session costs the user, folded once when the refusal lands.
///
/// The peer's own refusal is folded immediately above this and says what
/// happened. This says what it means and what will happen next, because the
/// connection stays healthy either way and a transcript that simply stops
/// reads exactly like one that is quiet.
///
/// The promise is one the directory keeps: the row's return to the peer's list
/// is what asks again (see [`SessionDirectory::rejoin_edges_fired`]). Worded as
/// a condition rather than a reassurance, because a session that never leaves
/// the list never returns to it, and a user watching for that is watching for
/// the right thing.
pub const WITHHELD_NOTICE: &str = "This session is not updating. It resumes if the host lists it \
                                   again.";

/// Guidance for a session that stays selected but is not being followed.
pub const WITHHELD_LOCKED_NOTICE: &str = "In use by another process. Select it again to retry.";

/// What a session whose host a gateway cannot reach is waiting for. The
/// gateway announces the host's return, and the session picks up from where
/// this client left it.
pub const WITHHELD_UNREACHABLE_NOTICE: &str =
    "The session's host is unreachable. It resumes when the host returns.";

/// What to tell the user about a refusal, which is what will end it.
fn withheld_notice(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Locked => WITHHELD_LOCKED_NOTICE,
        Refusal::Unreachable => WITHHELD_UNREACHABLE_NOTICE,
        Refusal::Other => WITHHELD_NOTICE,
    }
}

/// How many sessions a client keeps attached, the focused one included.
///
/// The tradeoff is re-attach cost against what browsing leaves running on the
/// host. Larger, and juggling a working set of sessions never pays for a
/// re-attach, but a walk through a big store piles up live drivers and held
/// locks other processes in the same directory may want.
/// Smaller, and switching among a few sessions starts re-attaching, which
/// costs a full backfill once the host has released one.
///
/// Eight is sized for the juggling the sidebar exists to serve, and caps what
/// a browse can leave behind at eight live sessions.
const WORKING_SET: usize = 8;

/// A stored thread or a creation-only draft that has no thread yet.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ViewKey {
    session: String,
    thread: Option<aj_session::ThreadId>,
}

impl ViewKey {
    fn stored(address: &ThreadAddress) -> Self {
        Self {
            session: address.session.clone(),
            thread: Some(address.thread),
        }
    }
}

/// One session the client folds frames for.
struct Attached {
    session: String,
    client: ThreadClient,
    /// The session-bound model, shared with its view regardless of focus.
    chat: Rc<RefCell<ChatState>>,
    /// The position the stream has carried this session to: that of the
    /// last entry routed into its transcript, `None` until one arrives.
    ///
    /// This is what the user has had on screen while the session was focused,
    /// which is the position [`SessionDirectory::mark_viewed`] records.
    ///
    /// NOTE: deliberately not [`ThreadClient::cursor`], which is what a
    /// client offers a host and is let go with the entries it holds (a
    /// reset, a refused attach). What the user has seen stays seen.
    delivered: Option<u64>,
}

impl Attached {
    fn key(&self) -> ViewKey {
        ViewKey {
            session: self.session.clone(),
            thread: self.client.thread(),
        }
    }
}

/// Every session a peer offers, plus the fold state for the working set.
///
/// Each supplied model cell belongs to one session. Callers must release model
/// borrows before mutating the directory, which may fold frames or reset cells
/// on detachment.
pub struct SessionDirectory {
    /// The working set, most recently focused first, so the focused session is
    /// the first entry and the eviction candidate is the last. Never longer
    /// than [`WORKING_SET`].
    ///
    /// A vector rather than a map plus a recency list: the bound is small
    /// enough that these scans are cheaper than keeping two structures in
    /// step, and ordering by recency here is what makes "the focused session
    /// is never detached" true by construction.
    attached: Vec<Attached>,
    /// The last `list` frame's rows, in the order the peer sent them.
    rows: Vec<SessionSummary>,
    /// The hosts the last `list` frame named, empty on a plain host's frames.
    ///
    /// Held beside the rows rather than derived from them, because a gateway
    /// names hosts it holds no rows for: after a restart it has none for a host
    /// that is down, and it stores none deliberately. Those are
    /// exactly the hosts a scan over the rows cannot find, and they are what
    /// tells "unreachable, contents unknown" from "no such host".
    hosts: Vec<DirectoryHost>,
    /// Each session's durable position as of when the user last looked at it,
    /// compared against a row's `last_seq` to derive unseen output.
    /// Both sides are the host's own sequence numbers, so neither clock enters
    /// and skew cannot make a session look either stale or fresh.
    ///
    /// Kept for sessions dropped from the working set too: being detached does
    /// not make what happened while the user was away seen, and a row outlives
    /// its attachment.
    viewed: HashMap<ViewKey, u64>,
    /// Sessions derived to have output the user has not looked at.
    ///
    /// Latched rather than recomputed per read, because the evidence is
    /// perishable while the attention is not. A cold row carries no
    /// `last_seq`, so a session that moved and then went cold would answer the
    /// quiet way if each read re-derived from the row. The row was only ever
    /// evidence, the attention is this client's own state, so it is derived
    /// where live evidence arrives and cleared where the user looks.
    unseen: HashSet<ViewKey>,
}

impl SessionDirectory {
    /// A directory focused on `session`, sharing its model with the caller.
    ///
    /// The session counts as attached from the start: a frontend reaches this
    /// type having already opened its first stream.
    pub fn new(session: String, chat: Rc<RefCell<ChatState>>) -> Self {
        Self {
            attached: vec![Attached {
                client: ThreadClient::new(session.clone()),
                session,
                chat,
                delivered: None,
            }],
            rows: Vec::new(),
            hosts: Vec::new(),
            viewed: HashMap::new(),
            unseen: HashSet::new(),
        }
    }

    /// Start with only the explicitly addressed thread attached.
    pub fn for_thread(address: ThreadAddress, chat: Rc<RefCell<ChatState>>) -> Self {
        let mut directory = Self::new(address.session.clone(), chat);
        directory.attached[0].client = ThreadClient::for_thread(address);
        directory
    }

    /// The session the frontend is rendering.
    pub fn focused(&self) -> &str {
        &self.focused_entry().session
    }

    pub fn focused_address(&self) -> Option<ThreadAddress> {
        self.focused_entry().client.address()
    }

    pub fn thread_client(&self, address: &ThreadAddress) -> Option<&ThreadClient> {
        self.attached
            .iter()
            .find(|entry| entry.key() == ViewKey::stored(address))
            .map(|entry| &entry.client)
    }

    pub fn thread_chat(&self, address: &ThreadAddress) -> Option<Rc<RefCell<ChatState>>> {
        self.attached
            .iter()
            .find(|entry| entry.key() == ViewKey::stored(address))
            .map(|entry| Rc::clone(&entry.chat))
    }

    /// The initial view that this frame will bind, if no explicit view already
    /// owns its address. Used to move client-local creation presentation once.
    pub fn initial_binding(&self, frame: &Frame) -> Option<ThreadAddress> {
        let address = frame.address()?;
        (self.thread_client(&address).is_none()
            && self
                .attached
                .iter()
                .any(|entry| entry.client.accepts_initial_binding(frame)))
        .then_some(address)
    }

    pub fn is_thread_attached(&self, address: &ThreadAddress) -> bool {
        self.thread_client(address).is_some()
    }

    pub fn apply_thread_history(
        &mut self,
        address: &ThreadAddress,
        page: aj_wire::HistoryPage,
    ) -> bool {
        self.attached
            .iter_mut()
            .find(|entry| entry.key() == ViewKey::stored(address))
            .is_some_and(|entry| {
                entry
                    .client
                    .apply_history(&mut entry.chat.borrow_mut(), page)
            })
    }

    /// The focused session's stable model cell.
    pub fn chat(&self) -> Rc<RefCell<ChatState>> {
        Rc::clone(&self.focused_entry().chat)
    }

    /// One session's model, `None` for a session outside the working set.
    /// Retaining the cell does not retain its attachment or prevent its reset
    /// on eviction or archive retirement.
    pub fn chat_for(&self, session: &str) -> Option<Rc<RefCell<ChatState>>> {
        self.attached
            .iter()
            .find(|attached| attached.session == session)
            .map(|attached| Rc::clone(&attached.chat))
    }

    /// The focused session's fold, and the owner of its agent lifecycle,
    /// cursor, and settings view.
    pub fn client(&self) -> &ThreadClient {
        &self.focused_entry().client
    }

    /// The focused session's fold, mutably.
    pub fn client_mut(&mut self) -> &mut ThreadClient {
        &mut self.attached[0].client
    }

    /// One session's fold, `None` for a session outside the working set.
    pub fn client_for(&self, session: &str) -> Option<&ThreadClient> {
        self.attached
            .iter()
            .find(|attached| attached.session == session)
            .map(|attached| &attached.client)
    }

    /// Put a fetched page of earlier history in front of `session`'s
    /// transcript. Returns whether it was applied (see
    /// [`ThreadClient::apply_history`]).
    pub fn apply_history(&mut self, session: &str, page: aj_wire::HistoryPage) -> bool {
        self.attached
            .iter_mut()
            .find(|attached| attached.session == session)
            .is_some_and(|attached| {
                attached
                    .client
                    .apply_history(&mut attached.chat.borrow_mut(), page)
            })
    }

    /// Whether this client folds frames for `session`.
    pub fn is_attached(&self, session: &str) -> bool {
        self.attached
            .iter()
            .any(|attached| attached.session == session)
    }

    /// The rows from the last `list` frame.
    pub fn rows(&self) -> &[SessionSummary] {
        &self.rows
    }

    /// Sessions in each host's startup project plus any the client has
    /// explicitly attached. Keep the complete directory for ID resolution.
    pub fn project_rows(&self) -> impl Iterator<Item = &SessionSummary> {
        self.rows
            .iter()
            .filter(|row| !row.other_project || self.is_attached(&row.id))
    }

    /// The hosts from the last `list` frame, empty against a plain host.
    ///
    /// A gateway names every host it has enrolled, the ones it holds no rows
    /// for included, each by its id or, while it has none, by its configured
    /// address.
    pub fn hosts(&self) -> &[DirectoryHost] {
        &self.hosts
    }

    /// A runtime's execution directory takes priority over its gateway
    /// host's default. No directory is inferred from a session ID.
    pub fn focused_working_directory(&self) -> Option<&std::path::Path> {
        let row = self.rows.iter().find(|row| row.id == self.focused())?;
        if let Some(address) = self.focused_address()
            && let Some(path) = row
                .threads
                .iter()
                .find(|t| t.id == address.thread)
                .and_then(|t| t.working_directory.as_deref())
        {
            return Some(path);
        }
        let host = row.host.as_deref()?;
        self.hosts
            .iter()
            .find(|candidate| candidate.id.as_deref() == Some(host))?
            .working_directory
            .as_deref()
    }

    /// The working set always holds at least the focused session, which
    /// [`Self::new`] establishes and no operation empties.
    fn focused_entry(&self) -> &Attached {
        self.attached
            .first()
            .expect("the working set always holds the focused session")
    }

    /// Fold one frame.
    ///
    /// A session-scoped frame goes to its own session's fold, writing into that
    /// session's model, regardless of focus. A frame outside the working set is
    /// dropped: the host only sends those for sessions the stream named, so one
    /// arriving here is either a peer bug or the tail of a stream this client
    /// has already replaced, and folding it would need a transcript no gesture
    /// has asked for.
    pub fn apply(&mut self, frame: Frame) -> Redraw {
        let Some(session) = frame.session() else {
            return self.apply_host_frame(frame);
        };
        let thread = frame.thread();
        if thread.is_none() && matches!(frame, Frame::Reset { .. } | Frame::Error { .. }) {
            let targets: Vec<_> = self
                .attached
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| (entry.session == session).then_some(index))
                .collect();
            let mut redraw = false;
            for index in targets {
                redraw |= self.apply_to(index, frame.clone()).0;
            }
            return Redraw(redraw);
        }
        let Some(index) = self
            .attached
            .iter()
            .position(|attached| attached.session == session && attached.client.thread() == thread)
            .or_else(|| {
                self.attached
                    .iter()
                    .position(|attached| attached.client.accepts_initial_binding(&frame))
            })
        else {
            return Redraw(false);
        };
        self.apply_to(index, frame)
    }

    fn apply_to(&mut self, index: usize, frame: Frame) -> Redraw {
        let attached = &mut self.attached[index];
        let previous_key = attached.key();
        // Read off the envelope before the fold consumes the frame.
        let delivered = delivered_seq(&frame);
        let activity = activity_seq(&frame);
        // What the client was waiting on before this frame, so the notice below
        // can be raised on the transition rather than latched beside it. A flag
        // recording "already said" is a second copy of this fact, and it drifts
        // from it on every path that resumes asking without an edge firing: a
        // reconnect asks for the session, a `reset` sends it back, and a refusal
        // after either of those would find the flag still set and say nothing.
        let asked_before = attached.client.withheld();
        let mut chat = attached.chat.borrow_mut();
        let mut redraw = attached.client.apply(&mut chat, frame);
        // A parked session has no foreground startup presentation to wait
        // for. Show its interruption at Caught, before later recovery events.
        if index != 0
            && let Some(text) = attached.client.take_attach_interruption_notice()
        {
            let _ = attached.client.apply_local(
                &mut chat,
                AgentEvent::Notice {
                    agent_id: AgentId::Main,
                    text: text.to_string(),
                },
            );
        }
        // The client raises this when a refusal lands, so this asks the
        // one place that decides what a refusal is rather than matching the
        // frame kind a second time.
        let asked_now = attached.client.withheld();
        if let Some(refusal) = asked_now
            && asked_now != asked_before
        {
            let noticed = attached.client.apply_local(
                &mut chat,
                AgentEvent::Warning {
                    agent_id: AgentId::Main,
                    text: withheld_notice(refusal).to_string(),
                },
            );
            redraw = Redraw(redraw.0 || noticed.0);
        }
        drop(chat);
        let key = attached.key();
        // Naming a draft's first thread preserves the user's previous visit.
        if key != previous_key {
            if let Some(viewed) = self.viewed.remove(&previous_key) {
                self.viewed.insert(key.clone(), viewed);
            }
            if self.unseen.remove(&previous_key) {
                self.unseen.insert(key.clone());
            }
        }
        if let Some(seq) = delivered {
            // Last write wins rather than a maximum. A block re-delivers
            // entries at or below the position already reached and commits the
            // true one in its `caught_up`, and a block under a new epoch
            // restarts the numbering below the old one, which a maximum would
            // never come back down from.
            attached.delivered = Some(seq);
        }
        // Delivery includes inherited history and CaughtUp coverage. Neither
        // is evidence of owned activity, even when a later list arrives.
        if let Some(seq) = activity
            && self.viewed.get(&key).is_some_and(|viewed| seq > *viewed)
        {
            self.unseen.insert(key);
        }
        // A background transcript is off screen. Its row updates separately.
        Redraw(redraw.0 && index == 0)
    }

    /// Reopen non-lock refusals when their row leaves and returns. Locked
    /// sessions stay settled until the user asks, regardless of directory changes.
    fn rejoin_edges_fired(&mut self, sessions: &[SessionSummary]) -> bool {
        let mut asked = false;
        for attached in &mut self.attached {
            if attached.client.withheld() != Some(Refusal::Other) {
                continue;
            }
            let absent = !self.rows.iter().any(|row| row.id == attached.session);
            let present = sessions.iter().any(|row| row.id == attached.session);
            if absent && present {
                attached.client.owe_reattach();
                asked = true;
            }
        }
        asked
    }

    /// Fold a frame carrying no session: the directory's own rows, or a kind
    /// this type has no use for.
    fn apply_host_frame(&mut self, frame: Frame) -> Redraw {
        match frame {
            Frame::List { sessions, hosts } => {
                // The hosts are part of the answer: a host the gateway holds no
                // rows for has no row to carry its label or its reachability,
                // so comparing rows alone would render such a host once and
                // never update it again.
                let changed = self.rows != sessions || self.hosts != hosts;
                let rejoined = self.rejoin_edges_fired(&sessions);
                self.rows = sessions;
                self.hosts = hosts;
                self.latch_unseen();
                // A session archived from anywhere else lands here, so this is
                // where it leaves the set. The session on screen stays: it is
                // the one the user is in, and it goes when they leave it.
                let focused = self.focused_entry().key();
                let retired = self.retire_archived(&focused);
                Redraw(changed || !retired.is_empty() || rejoined)
            }
            // `heartbeat` exists to keep the connection warm, so it is not the
            // directory's to hold.
            _ => Redraw(false),
        }
    }

    /// Move focus to `session` without moving data between models.
    ///
    /// `mint` supplies a model only when the session is outside the working set.
    /// It may return a cell retained by the session's view after detachment.
    /// Models that remain attached are not reset.
    ///
    /// If the admission fills the working set, its least recently focused
    /// session is dropped. Reopening the stream over [`Self::attach_requests`]
    /// then detaches it from the peer. Its row and attention state remain, and
    /// re-attach reconciliation absorbs rebuilding its transcript.
    ///
    /// Focusing the already-focused session leaves everything alone.
    pub fn focus(&mut self, session: &str, mint: impl FnOnce() -> Rc<RefCell<ChatState>>) {
        let target = self
            .attached
            .iter()
            .find(|entry| entry.session == session)
            .map(Attached::key)
            .unwrap_or_else(|| ViewKey {
                session: session.to_owned(),
                thread: None,
            });
        self.focus_key(target, mint);
    }

    /// Select a thread without changing any runtime or another thread's fold.
    pub fn focus_thread(
        &mut self,
        address: &ThreadAddress,
        mint: impl FnOnce() -> Rc<RefCell<ChatState>>,
    ) {
        self.focus_key(ViewKey::stored(address), mint);
    }

    fn focus_key(&mut self, target: ViewKey, mint: impl FnOnce() -> Rc<RefCell<ChatState>>) {
        if target == self.focused_entry().key() {
            return;
        }
        let previous = self.focused_entry().key();
        self.mark_viewed_key(&previous);
        match self.attached.iter().position(|entry| entry.key() == target) {
            Some(index) => {
                let entry = self.attached.remove(index);
                self.attached.insert(0, entry);
            }
            None => {
                let client = match target.thread {
                    Some(thread) => ThreadClient::for_thread(ThreadAddress {
                        session: target.session.clone(),
                        thread,
                    }),
                    None => ThreadClient::new(target.session.clone()),
                };
                self.attached.insert(
                    0,
                    Attached {
                        session: target.session.clone(),
                        client,
                        chat: mint(),
                        delivered: None,
                    },
                );
            }
        }
        self.retire_archived(&target);
        while self.attached.len() > WORKING_SET {
            let evicted = self.attached.pop().expect("working set exceeds its bound");
            Self::clear_detached(&evicted);
        }
    }

    /// Views may retain a detached cell, but not its reconstructible history.
    fn clear_detached(attached: &Attached) {
        // The client's lifecycle is being discarded. Reset only needs an empty
        // lifecycle here to clear the model without retaining that client.
        attached.chat.borrow_mut().reset(&mut Default::default());
    }

    /// Whether the working set may hold `session` while `keep` is the one the
    /// user is on: everything but an archived session the user is not in.
    ///
    /// The one place the rule is written. [`Self::attach_requests`] names the
    /// set the peer should serve and [`Self::retire_archived`] lands the set on
    /// it, so the two answering differently would leave the client folding a
    /// session no stream feeds, or holding a lock for one it has dropped.
    ///
    /// Archived is off the rows and nothing else: the bit is the peer's to
    /// publish, so a session the client has seen no row for is one
    /// it keeps holding.
    fn held(&self, target: &ViewKey, keep: &ViewKey) -> bool {
        target == keep
            || !self
                .rows
                .iter()
                .find(|row| row.id == target.session)
                .is_some_and(|row| {
                    row.archived
                        || target
                            .thread
                            .and_then(|id| row.threads.iter().find(|thread| thread.id == id))
                            .is_some_and(|thread| thread.archived)
                })
    }

    fn retire_archived(&mut self, keep: &ViewKey) -> Vec<ViewKey> {
        let retiring: Vec<_> = self
            .attached
            .iter()
            .map(Attached::key)
            .filter(|key| !self.held(key, keep))
            .collect();
        self.attached.retain(|attached| {
            if retiring.contains(&attached.key()) {
                Self::clear_detached(attached);
                false
            } else {
                true
            }
        });
        retiring
    }

    /// Drop cached attachments and attention for a confirmed deletion. Move
    /// focus off the target first. The next stream must omit its addresses.
    pub fn forget_deleted(&mut self, session: &str, thread: Option<aj_session::ThreadId>) {
        let deleted =
            |key: &ViewKey| key.session == session && (thread.is_none() || key.thread == thread);
        assert!(!deleted(&self.focused_entry().key()));
        self.attached.retain(|entry| !deleted(&entry.key()));
        self.viewed.retain(|key, _| !deleted(key));
        self.unseen.retain(|key| !deleted(key));
        if let Some(thread) = thread {
            if let Some(row) = self.rows.iter_mut().find(|row| row.id == session) {
                row.threads.retain(|t| t.id != thread);
                row.tag = row.threads.first().and_then(|t| t.tag.clone());
            }
        } else {
            self.rows.retain(|row| row.id != session);
        }
        self.client_mut().owe_reattach();
    }

    /// Record the archive bit the peer accepted for `session`.
    ///
    /// The rows are the peer's answer and the next `list` frame overwrites
    /// this. Writing the accepted result in ahead of that frame is what makes
    /// the gesture answer to itself: the peer coalesces its rows on a tick, and
    /// a user pressing the chord twice inside one would otherwise archive an
    /// archived session rather than undoing it.
    ///
    /// Nothing is written for a session the client has no row for, which is a
    /// session the strip is not drawing either.
    pub fn mark_archived(&mut self, session: &str, archived: bool) {
        let Some(row) = self.rows.iter_mut().find(|row| row.id == session) else {
            return;
        };
        row.archived = archived;
        let focused = self.focused_entry().key();
        self.retire_archived(&focused);
    }

    /// Whether focusing `session` would drop anything from the working set.
    ///
    /// The caller reopens its stream on a focus that changes the set, and a
    /// focus onto a session already in the set is otherwise served by the
    /// stream it has. Without this the archived session the user just left
    /// would stay named on that stream, and the host would go on holding it
    /// for a client that has stopped drawing it.
    pub fn would_retire(&self, session: &str) -> bool {
        let keep = self
            .attached
            .iter()
            .find(|entry| entry.session == session)
            .map(Attached::key)
            .unwrap_or_else(|| ViewKey {
                session: session.to_owned(),
                thread: None,
            });
        self.attached
            .iter()
            .any(|attached| !self.held(&attached.key(), &keep))
    }

    pub fn thread_would_retire(&self, address: &ThreadAddress) -> bool {
        let keep = ViewKey::stored(address);
        self.attached
            .iter()
            .any(|attached| !self.held(&attached.key(), &keep))
    }

    pub fn mark_thread_archived(&mut self, address: &ThreadAddress, archived: bool) -> bool {
        if let Some(thread) = self
            .rows
            .iter_mut()
            .find(|row| row.id == address.session)
            .and_then(|row| {
                row.threads
                    .iter_mut()
                    .find(|thread| thread.id == address.thread)
            })
        {
            thread.archived = archived;
        } else {
            return false;
        }
        let focused = self.focused_entry().key();
        self.retire_archived(&focused);
        true
    }

    /// Note that the user has stopped looking at `session`, so its output up to
    /// this point counts as seen.
    ///
    /// Recorded as the user leaves rather than as they arrive. A session's
    /// output climbs while it is the focused one, and all of that was on
    /// screen, so a position taken on arrival would make everything the user
    /// just watched read as unseen the moment they switched away.
    ///
    /// What is recorded is this client's own fold position, never the one the
    /// row reports. `list` frames are coalesced on a tick, so the
    /// row in hand at this moment predates output the user watched arrive, and
    /// recording it would announce that output as unseen.
    #[cfg(test)]
    fn mark_viewed(&mut self, session: &str) {
        if let Some(target) = self
            .attached
            .iter()
            .find(|entry| entry.session == session)
            .map(Attached::key)
        {
            self.mark_viewed_key(&target);
        }
    }

    fn mark_viewed_key(&mut self, target: &ViewKey) {
        let delivered = self
            .attached
            .iter()
            .find(|entry| entry.key() == *target)
            .and_then(|entry| entry.delivered)
            .unwrap_or(0);
        self.viewed.insert(target.clone(), delivered);
        self.unseen.remove(target);
    }

    /// Derive the unseen mark from whatever live evidence is currently in hand,
    /// for every session the user has viewed at least once.
    ///
    /// Only ever sets. Clearing is [`Self::mark_viewed`]'s job, which is what
    /// makes the mark survive its evidence going away.
    fn latch_unseen(&mut self) {
        let mut moved = Vec::new();
        for (session, viewed) in &self.viewed {
            // NOTE: the focused session is not skipped here. It can pick up the
            // mark while the user watches it, which is harmless twice over:
            // `is_unseen` answers no for it whatever this holds, and leaving it
            // runs `mark_viewed`, which discharges the mark on the way out.
            //
            // Stream evidence is latched when entries arrive. Delivery
            // coverage is only a read boundary, never attention evidence.
            let listed = self
                .rows
                .iter()
                .find(|row| row.id == session.session)
                .and_then(|row| match session.thread {
                    Some(id) => row
                        .threads
                        .iter()
                        .find(|thread| thread.id == id)
                        .and_then(|thread| thread.last_seq),
                    None => row.last_seq,
                });
            if listed.is_some_and(|seq| seq > *viewed) {
                moved.push(session.clone());
            }
        }
        self.unseen.extend(moved);
    }

    /// Whether `row` has output the user has not looked at.
    ///
    /// True when the session is idle and its durable position is past the one
    /// recorded at the last view. A working session is excluded because its
    /// glyph says it is working, which is the more useful fact, and the unseen
    /// mark is what remains once it stops.
    ///
    /// The focused session is never unseen: the user is looking at it.
    ///
    /// The caller passes the row rather than a session id because the one
    /// caller walks the whole directory asking about each row, and recovering
    /// a row it already holds would make that walk quadratic.
    pub fn is_unseen(&self, row: &SessionSummary) -> bool {
        if row.id == self.focused() || row.working {
            return false;
        }
        self.unseen.iter().any(|key| key.session == row.id)
    }

    pub fn is_thread_unseen(&self, session: &str, row: &ThreadSummary) -> bool {
        let key = ViewKey {
            session: session.to_owned(),
            thread: Some(row.id),
        };
        key != self.focused_entry().key() && !row.working && self.unseen.contains(&key)
    }

    /// Whether any session in the working set owes a re-attach.
    ///
    /// A `reset` obliges the session it names, and one reopen discharges the
    /// whole set, so the question a caller has to ask is set-wide.
    /// Asking only about the focused session would leave a background session
    /// that was reset folding nothing: every later frame carries an epoch its
    /// fold filters out, so its transcript would freeze on the abandoned thread
    /// and a switch onto it would paint that.
    pub fn needs_reattach(&self) -> bool {
        self.attached
            .iter()
            .any(|attached| attached.client.needs_reattach())
    }

    /// Record that a stream was opened over [`Self::attach_requests`], which
    /// discharges every re-attach that stream asked for
    /// ([`ThreadClient::attach_requested`]).
    ///
    /// Covers exactly the set the requests named, in one call, so a caller
    /// cannot discharge a session it did not ask for.
    pub fn attach_requested(&mut self) {
        for attached in self.attached.iter_mut() {
            if Self::requested(attached) {
                attached.client.attach_requested();
            }
        }
    }

    /// Whether a stream opened now names `attached`. Locked refusals are left
    /// off until an explicit retry.
    fn requested(attached: &Attached) -> bool {
        attached.client.withheld() != Some(Refusal::Locked)
    }

    /// The working set's eligible attach requests, each offering its own cursor.
    /// Locked refusals stay cached but are omitted until an explicit retry
    /// clears their withheld state, including across unrelated stream reopens.
    ///
    /// One stream carries all of them, because a stream serves the set it was
    /// opened with and a client that lost one lost them all. The
    /// focused session comes first because [`Self::focus`] owns that order. Its
    /// catch-up is therefore the first block on a newly opened stream.
    pub fn attach_requests(&self) -> Vec<AttachRequest> {
        self.attached
            .iter()
            .filter(|attached| Self::requested(attached))
            .map(|attached| AttachRequest {
                session: attached.session.clone(),
                thread: attached.client.thread(),
                cursor: attached.client.cursor(),
            })
            .collect()
    }

    /// Point the focused entry at `session`, keeping its fold, its transcript,
    /// and whatever it owes.
    ///
    /// Staging only, for the frontend tests that need a client folding a session
    /// the peer does not have. That is what a permanently refused attach looks
    /// like from this side, and no honest gesture produces it.
    ///
    /// The fold keeps the id it was built with, so it also keeps what it owes,
    /// which is the point: the attach this names will be refused and the
    /// obligation has to survive the refusal.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rename_focused(&mut self, session: String) -> String {
        std::mem::replace(&mut self.attached[0].session, session)
    }
}

/// Main history and directly owned children share the thread's attention
/// signal. The envelope supplies ownership even on a fresh backfill.
fn activity_seq(frame: &Frame) -> Option<u64> {
    let Frame::Entries {
        thread, entries, ..
    } = frame
    else {
        return None;
    };
    entries
        .entries
        .iter()
        .filter(|placed| {
            entries
                .threads
                .iter()
                .find(|info| info.id == placed.thread)
                .is_some_and(|info| {
                    (info.sub_agent.is_none() && thread.is_none_or(|owner| owner == placed.thread))
                        || info.sub_agent.is_some()
                            && info
                                .parent
                                .is_some_and(|(parent, _)| Some(parent) == *thread)
                })
        })
        .map(|placed| placed.seq)
        .max()
}

/// The position of the last entry a frame carries into a transcript, `None`
/// for a frame that carries none.
///
/// A `caught_up` counts: it says the block before it carried every entry up
/// to its position, also when the block carried none.
fn delivered_seq(frame: &Frame) -> Option<u64> {
    match frame {
        Frame::Entries { entries, .. } => entries.last_seq(),
        Frame::CaughtUp { last_seq, .. } => Some(*last_seq),
        _ => None,
    }
}

use aj_session::ThreadId;
/// Labels identify user threads within the peer's directory. Keep the
/// whole address for navigation and the suffix just for display.
#[derive(Clone)]
pub struct ThreadLabels(std::collections::HashMap<ThreadId, usize>);

impl ThreadLabels {
    pub fn new(rows: &[SessionSummary]) -> Self {
        Self::from_ids(rows.iter().flat_map(|row| row.threads.iter().map(|t| t.id)))
    }
    pub(crate) fn from_ids(ids: impl Iterator<Item = ThreadId>) -> Self {
        // Each ID's longest shared suffix is with one of its two neighbors.
        let mut ids: Vec<_> = ids.collect();
        ids.sort_unstable_by_key(|id| id.as_u128().reverse_bits());
        ids.dedup();
        let mut extended = std::collections::HashMap::new();
        for pair in ids.windows(2) {
            let shared =
                usize::try_from((pair[0].as_u128() ^ pair[1].as_u128()).trailing_zeros() / 4)
                    .expect("a UUID has 32 hexadecimal digits");
            if shared >= 8 {
                for &id in pair {
                    let digits = extended.entry(id).or_insert(8);
                    *digits = (*digits).max(shared + 1);
                }
            }
        }
        Self(extended)
    }

    pub fn digits(&self, id: ThreadId) -> usize {
        self.0.get(&id).copied().unwrap_or(8)
    }

    pub fn label(&self, id: ThreadId) -> String {
        thread_label(id, self.digits(id))
    }
}

pub fn thread_label(id: ThreadId, digits: usize) -> String {
    id.simple().to_string()[32 - digits..].to_owned()
}

#[cfg(test)]
mod tests {

    use aj_agent::events::{AgentEvent, AgentId, AgentSettings};
    use aj_agent::message::AgentMessage;
    use aj_agent::tool::TaskKind;
    use aj_models::types::{Message, UserMessage};
    use chrono::DateTime;

    use super::*;
    use crate::chat::EntryKind;

    const FOCUSED: &str = "session-focused";
    const OTHER: &str = "session-other";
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

    fn chat() -> Rc<RefCell<ChatState>> {
        Rc::new(RefCell::new(ChatState::new(
            aj_agent::events::AgentSettings {
                context_window: 200_000,
                ..settings()
            },
        )))
    }

    /// The notices in a transcript, which is what these tests read a fold
    /// off: a notice takes its whole identity from the frame.
    fn notices(chat: &ChatState) -> Vec<String> {
        chat.transcript(AgentId::Main)
            .map(|transcript| {
                transcript
                    .entries()
                    .iter()
                    .filter_map(|entry| match &entry.kind {
                        EntryKind::Notice(notice) => Some(notice.text.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The `state` an attach block opens with.
    fn opening(session: &str) -> Frame {
        Frame::State {
            thread: None,
            turn_interrupted: false,
            session: session.to_string(),
            epoch: EPOCH.to_string(),
            opens_block: true,
            working: false,
            settings: settings(),
            oracle_settings: None,
            goal: None,
            turn_outcome: None,
            credential_warning: None,
            sub_agents: aj_wire::LiveSubAgents::default(),
            task_notifications: Vec::new(),
            draft_context: None,
        }
    }

    fn caught_up(session: &str, last_seq: u64) -> Frame {
        Frame::CaughtUp {
            thread: None,
            session: session.to_string(),
            epoch: EPOCH.to_string(),
            last_seq,
            tasks: Default::default(),
            queues: Default::default(),
        }
    }

    fn durable(session: &str, seq: u64, text: &str) -> Frame {
        crate::test_support::notice_entry(session, EPOCH, seq, &format!("entry-{seq}"), text)
    }

    /// A live row at durable position `last_seq`.
    ///
    /// `last_activity` is fixed, and far enough in the past that any answer
    /// reaching for the local clock would read it as ancient: the unseen mark
    /// is derived from positions, so no test here may turn on the stamp.
    fn row(id: &str, working: bool, last_seq: u64) -> SessionSummary {
        SessionSummary {
            other_project: false,
            threads: Vec::new(),
            id: id.to_string(),
            live: true,
            working,
            last_seq: Some(last_seq),
            last_activity: DateTime::from_timestamp(0, 0).expect("a valid timestamp"),
            tag: None,
            host: None,
            unreachable: false,
            archived: false,
        }
    }

    /// A released session's row: no durable position, which is what makes the
    /// latch load-bearing.
    fn cold_row(id: &str) -> SessionSummary {
        SessionSummary {
            last_seq: None,
            live: false,
            ..row(id, false, 0)
        }
    }

    fn refusal(session: &str, code: &str) -> Frame {
        Frame::Error {
            thread: None,
            session: session.to_string(),
            code: code.to_string(),
            message: format!("this peer will not serve {session}: {code}"),
        }
    }

    fn list(sessions: Vec<SessionSummary>) -> Frame {
        list_of(sessions, Vec::new())
    }

    /// A gateway's `list` frame: rows, and the hosts they came from.
    fn list_of(sessions: Vec<SessionSummary>, hosts: Vec<DirectoryHost>) -> Frame {
        Frame::List { sessions, hosts }
    }

    /// A host the gateway has spoken to, so it knows its id.
    fn learned(id: &str, unreachable: bool) -> DirectoryHost {
        DirectoryHost {
            id: Some(id.to_string()),
            address: None,
            name: None,
            working_directory: None,
            unreachable,
        }
    }

    /// A configured host the gateway has never reached: no id to name it by,
    /// its address instead, and no rows at all.
    fn configured(address: &str) -> DirectoryHost {
        DirectoryHost {
            id: None,
            address: Some(address.to_string()),
            name: None,
            working_directory: None,
            unreachable: true,
        }
    }

    /// What the sidebar asks: the unseen mark for the row the directory holds
    /// under `id`, `false` when there is no such row.
    fn unseen(directory: &SessionDirectory, id: &str) -> bool {
        directory
            .rows()
            .iter()
            .find(|row| row.id == id)
            .is_some_and(|row| directory.is_unseen(row))
    }

    /// A directory focused on `FOCUSED` with `OTHER` attached in the
    /// background, both caught up.
    ///
    /// `OTHER` gets there the way a real client does: a first focus attaches it,
    /// then the user switches back.
    fn two_sessions() -> SessionDirectory {
        let mut directory = SessionDirectory::new(FOCUSED.to_string(), chat());

        directory.focus(OTHER, chat);
        directory.focus(FOCUSED, || panic!("already attached"));

        for session in [FOCUSED, OTHER] {
            let _ = directory.apply(opening(session));
            let _ = directory.apply(crate::test_support::fresh_block(session, EPOCH));
            let _ = directory.apply(caught_up(session, 0));
        }
        directory
    }

    fn scoped(mut frame: Frame, thread: aj_session::ThreadId) -> Frame {
        frame.set_thread(thread);
        if let Frame::Entries { entries, .. } = &mut frame {
            // These fixtures contain only this thread's Main entries.
            for info in &mut entries.threads {
                assert!(info.sub_agent.is_none());
                info.id = thread;
            }
            for placed in &mut entries.entries {
                placed.thread = thread;
            }
        }
        frame
    }

    #[test]
    fn a_background_drafts_first_output_preserves_its_unread_identity() {
        let mut directory = two_sessions();
        let original = directory.chat_for(OTHER).unwrap();
        let _ = directory.apply(scoped(
            durable(OTHER, 1, "first output"),
            aj_session::ThreadId::from_u128(11),
        ));
        let address = ThreadAddress {
            session: OTHER.to_owned(),
            thread: aj_session::ThreadId::from_u128(11),
        };
        let thread = ThreadSummary {
            working_directory: None,
            id: address.thread,
            parent: None,
            tag: None,
            archived: false,
            live: true,
            working: false,
            last_turn: None,
            interrupted: false,
            last_seq: Some(1),
            last_activity: DateTime::from_timestamp(0, 0).unwrap(),
        };
        assert!(directory.is_thread_unseen(OTHER, &thread));
        assert!(Rc::ptr_eq(
            &original,
            &directory.thread_chat(&address).unwrap()
        ));
        directory.focus_thread(&address, || panic!("the draft view is retained"));
        assert!(!directory.is_thread_unseen(OTHER, &thread));
        assert_eq!(notices(&directory.chat().borrow()), ["first output"]);
    }

    fn two_branches() -> (SessionDirectory, ThreadAddress, ThreadAddress) {
        let a = ThreadAddress {
            session: FOCUSED.to_owned(),
            thread: aj_session::ThreadId::from_u128(11),
        };
        let b = ThreadAddress {
            session: FOCUSED.to_owned(),
            thread: aj_session::ThreadId::from_u128(12),
        };
        let mut directory = SessionDirectory::new(FOCUSED.to_owned(), chat());
        for address in [&a, &b] {
            if address == &b {
                directory.focus_thread(address, chat);
            }
            let _ = directory.apply(scoped(opening(FOCUSED), address.thread));
            let _ = directory.apply(scoped(
                crate::test_support::fresh_block(FOCUSED, EPOCH),
                address.thread,
            ));
            let _ = directory.apply(scoped(caught_up(FOCUSED, 0), address.thread));
        }
        directory.focus_thread(&a, || panic!("already attached"));
        (directory, a, b)
    }

    #[test]
    fn sibling_branches_keep_independent_transcripts_and_attachments() {
        let (mut directory, a, b) = two_branches();
        let original_a = directory.thread_chat(&a).unwrap();
        let original_b = directory.thread_chat(&b).unwrap();
        assert!(!Rc::ptr_eq(&original_a, &original_b));
        assert!(
            !directory
                .apply(scoped(durable(FOCUSED, 1, "only B"), b.thread))
                .0
        );
        assert!(notices(&original_a.borrow()).is_empty());
        assert_eq!(notices(&original_b.borrow()), ["only B"]);
        let _ = directory.apply(scoped(durable(FOCUSED, 2, "only A"), a.thread));
        directory.focus_thread(&b, || panic!("view is retained"));
        assert!(Rc::ptr_eq(&directory.chat(), &original_b));
        assert_eq!(notices(&original_a.borrow()), ["only A"]);
        assert_eq!(notices(&directory.chat().borrow()), ["only B"]);
        let requests = directory.attach_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].thread, Some(b.thread));
        assert_eq!(requests[1].thread, Some(a.thread));
        assert!(requests.iter().all(|request| request.session == FOCUSED));
    }

    #[test]
    fn owned_child_attention_survives_reconnect_without_marking_its_fork() {
        use aj_session::{Entries, LogEntry, LogEntryKind, PlacedEntry, ThreadInfo, ThreadKind};
        use std::sync::Arc;

        let (mut directory, owner, fork) = two_branches();
        let threads = vec![
            ThreadInfo {
                id: owner.thread,
                sub_agent: None,
                parent: None,
            },
            ThreadInfo {
                id: fork.thread,
                sub_agent: None,
                parent: Some((owner.thread, 1)),
            },
            ThreadInfo {
                id: aj_session::ThreadId::from_u128(13),
                sub_agent: Some(1),
                parent: Some((owner.thread, 1)),
            },
        ];
        let entry = |seq, thread, agent_id: Option<usize>, kind| PlacedEntry {
            seq,
            thread,
            entry: Arc::new(LogEntry {
                id: format!("owned-{seq}"),
                parent_id: None,
                timestamp: None,
                thread: if agent_id.is_some() {
                    ThreadKind::Sub
                } else {
                    ThreadKind::Main
                },
                agent_id,
                entry: kind,
            }),
        };
        let notice = |text: &str| LogEntryKind::Message {
            message: AgentMessage::internal_context_with_notice(
                String::new(),
                Some(text.to_owned()),
            ),
        };
        let root = entry(1, owner.thread, None, notice("root"));
        let spawn = entry(
            2,
            aj_session::ThreadId::from_u128(13),
            Some(1),
            LogEntryKind::SubAgentSpawn {
                inherit_context: false,
                task: "inspect".into(),
                tool_name: "agent".into(),
                call_id: None,
                background: true,
                settings: settings(),
            },
        );
        let child = entry(
            3,
            aj_session::ThreadId::from_u128(13),
            Some(1),
            notice("child output"),
        );
        let frame = |address: &ThreadAddress, entries: Vec<PlacedEntry>| Frame::Entries {
            session: address.session.clone(),
            thread: Some(address.thread),
            epoch: EPOCH.into(),
            start: None,
            entries: Entries {
                threads: threads.clone(),
                entries,
            }
            .sent(),
        };
        let summary = |id| ThreadSummary {
            working_directory: None,
            id,
            parent: None,
            tag: None,
            archived: false,
            live: false,
            working: false,
            last_turn: None,
            interrupted: false,
            last_seq: None,
            last_activity: DateTime::from_timestamp(0, 0).unwrap(),
        };
        let owner_row = summary(owner.thread);
        let fork_row = summary(fork.thread);
        for address in [&owner, &fork] {
            let _ = directory.apply(frame(address, vec![root.clone(), spawn.clone()]));
            directory.focus_thread(address, || panic!("retained"));
        }
        directory.focus(OTHER, chat);
        for address in [&owner, &fork] {
            let _ = directory.apply(frame(address, vec![child.clone()]));
        }
        assert!(directory.is_thread_unseen(FOCUSED, &owner_row));
        assert!(!directory.is_thread_unseen(FOCUSED, &fork_row));
        for address in [&owner, &fork] {
            let model = directory.thread_chat(address).unwrap();
            assert!(model.borrow().transcript(AgentId::Sub(1)).is_some());
            assert!(!directory.thread_client(address).unwrap().needs_reattach());
            directory.focus_thread(address, || panic!("retained"));
        }
        directory.focus(OTHER, || panic!("retained"));

        // A fresh reconnect replays seen owned entries and carries newer
        // inherited output. Neither that output nor CaughtUp creates attention
        // on the fork. The owner still learns about output missed offline.
        let missed = entry(
            4,
            aj_session::ThreadId::from_u128(13),
            Some(1),
            notice("missed offline"),
        );
        directory.attach_requested();
        for address in [&owner, &fork] {
            let _ = directory.apply(scoped(opening(FOCUSED), address.thread));
            let _ = directory.apply(scoped(
                crate::test_support::fresh_block(FOCUSED, EPOCH),
                address.thread,
            ));
            let _ = directory.apply(frame(
                address,
                vec![root.clone(), spawn.clone(), child.clone()],
            ));
            assert!(!directory.is_thread_unseen(FOCUSED, &summary(address.thread)));
            let _ = directory.apply(frame(address, vec![missed.clone()]));
            let _ = directory.apply(scoped(caught_up(FOCUSED, 4), address.thread));
        }
        assert!(directory.is_thread_unseen(FOCUSED, &owner_row));
        assert!(!directory.is_thread_unseen(FOCUSED, &fork_row));
        let inherited = directory.thread_chat(&fork).unwrap();
        let inherited = inherited.borrow();
        let transcript = inherited.transcript(AgentId::Sub(1)).unwrap();
        assert!(transcript.entries().iter().any(|entry| {
            matches!(&entry.kind, EntryKind::Notice(notice) if notice.text == "missed offline")
        }));
        drop(inherited);

        // A list arriving after CaughtUp must not reinterpret coverage as
        // activity. Cold summaries deliberately carry no position.
        let mut session = cold_row(FOCUSED);
        session.threads = vec![owner_row.clone(), fork_row.clone()];
        let _ = directory.apply(list(vec![session]));
        assert!(!directory.is_thread_unseen(FOCUSED, &fork_row));
        let _ = directory.apply(frame(
            &fork,
            vec![entry(5, fork.thread, None, notice("fork main output"))],
        ));
        assert!(directory.is_thread_unseen(FOCUSED, &fork_row));
    }

    #[test]
    fn sibling_activity_does_not_mark_the_other_branch_unseen() {
        let (mut directory, a, b) = two_branches();
        let thread = |id, last_seq| ThreadSummary {
            working_directory: None,
            id,
            parent: None,
            tag: None,
            archived: false,
            live: true,
            working: false,
            last_turn: None,
            interrupted: false,
            last_seq: Some(last_seq),
            last_activity: DateTime::from_timestamp(0, 0).unwrap(),
        };
        let mut session = row(FOCUSED, false, 100);
        session.threads = vec![thread(a.thread, 0), thread(b.thread, 100)];
        let _ = directory.apply(list(vec![session.clone()]));
        assert!(directory.is_thread_unseen(FOCUSED, &session.threads[1]));
        directory.focus_thread(&b, || panic!("already attached"));
        assert!(!directory.is_thread_unseen(FOCUSED, &session.threads[0]));
        let _ = directory.apply(scoped(durable(FOCUSED, 101, "A progressed"), a.thread));
        assert!(directory.is_thread_unseen(FOCUSED, &session.threads[0]));
    }

    /// A background session's frames fold into its own transcript, never into
    /// the one on screen. Without the per-session routing every attached
    /// session's output would pile into the focused transcript, which is the
    /// whole reason the sidebar can keep sessions attached at all.
    #[test]
    fn a_background_session_folds_into_its_own_transcript() {
        let mut directory = two_sessions();
        let background = directory.chat_for(OTHER).expect("attached");

        let redraw = directory.apply(durable(OTHER, 1, "from the background"));
        assert!(
            !redraw.0,
            "a transcript nobody is looking at does not ask for a repaint",
        );
        assert!(
            notices(&directory.chat().borrow()).is_empty(),
            "the focused transcript is untouched: {:?}",
            notices(&directory.chat().borrow()),
        );
        assert_eq!(notices(&background.borrow()), vec!["from the background"]);

        let redraw = directory.apply(durable(FOCUSED, 1, "in the foreground"));
        assert!(redraw.0, "the focused session's fold does ask for one");
        assert_eq!(
            notices(&directory.chat().borrow()),
            vec!["in the foreground"]
        );
    }

    #[test]
    fn parked_interruption_notice_precedes_post_attach_events() {
        let mut directory = two_sessions();
        let mut state = opening(OTHER);
        if let Frame::State {
            turn_interrupted, ..
        } = &mut state
        {
            *turn_interrupted = true;
        }
        let _ = directory.apply(state);
        let _ = directory.apply(crate::test_support::fresh_block(OTHER, EPOCH));
        let _ = directory.apply(caught_up(OTHER, 0));
        let _ = directory.apply(Frame::Event {
            thread: None,
            session: OTHER.to_string(),
            epoch: EPOCH.to_string(),
            event: AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: "child interruption".into(),
            }
            .into(),
        });
        directory.focus(OTHER, || panic!("already attached"));
        assert_eq!(
            notices(&directory.chat().borrow()),
            vec![
                crate::session_setup::TURN_INTERRUPTED_NOTICE,
                "child interruption",
            ]
        );
        assert!(
            directory
                .client_mut()
                .take_attach_interruption_notice()
                .is_none()
        );
    }

    /// Views keep the same model and its contents while focus selects which
    /// session is on screen. Neither model is moved or rebuilt.
    #[test]
    fn focusing_preserves_session_bound_models_both_ways() {
        let mut directory = two_sessions();
        let foreground = directory.chat();
        let background = directory.chat_for(OTHER).expect("attached");
        assert!(Rc::ptr_eq(
            &foreground,
            &directory.chat_for(FOCUSED).expect("focused is attached"),
        ));
        assert!(!Rc::ptr_eq(&foreground, &background));
        let _ = directory.apply(durable(FOCUSED, 1, "in the foreground"));
        let _ = directory.apply(durable(OTHER, 1, "from the background"));
        let foreground_generation = foreground.borrow().generation();
        let background_generation = background.borrow().generation();
        let requests: Vec<_> = directory
            .attach_requests()
            .into_iter()
            .map(|request| (request.session, request.cursor))
            .collect();

        directory.focus(OTHER, || panic!("already attached"));
        assert_eq!(directory.focused(), OTHER);
        assert!(Rc::ptr_eq(&directory.chat(), &background));
        assert_eq!(notices(&foreground.borrow()), vec!["in the foreground"]);
        assert_eq!(
            notices(&directory.chat().borrow()),
            vec!["from the background"],
            "the background session's own history is what comes on screen",
        );

        // Returning selects the original cell, with its original content.
        directory.focus(FOCUSED, || panic!("already attached"));
        assert!(Rc::ptr_eq(&directory.chat(), &foreground));
        assert_eq!(foreground.borrow().generation(), foreground_generation);
        assert_eq!(background.borrow().generation(), background_generation);
        assert_eq!(
            directory
                .attach_requests()
                .into_iter()
                .map(|request| (request.session, request.cursor))
                .collect::<Vec<_>>(),
            requests
        );
        assert_eq!(
            notices(&directory.chat().borrow()),
            vec!["in the foreground"],
            "the session left behind kept its transcript",
        );

        // Background output still reaches the handle the view retained.
        let redraw = directory.apply(durable(OTHER, 2, "later"));
        assert!(!redraw.0);
        assert_eq!(
            notices(&directory.chat().borrow()),
            vec!["in the foreground"]
        );
        assert_eq!(
            notices(&background.borrow()),
            vec!["from the background", "later"]
        );
    }

    /// A first focus mints the transcript and attaches, which is how a
    /// session the user has only ever seen as a row becomes one they can
    /// read.
    #[test]
    fn a_first_focus_mints_and_attaches() {
        let mut directory = two_sessions();
        assert!(!directory.is_attached("session-fresh"));
        assert!(directory.chat_for("session-fresh").is_none());

        let model = chat();
        let mut minted = false;
        directory.focus("session-fresh", || {
            minted = true;
            Rc::clone(&model)
        });
        assert!(minted, "a session with no transcript gets one");
        assert!(directory.is_attached("session-fresh"));
        assert_eq!(directory.focused(), "session-fresh");
        assert!(Rc::ptr_eq(&directory.chat(), &model));
        assert!(notices(&directory.chat().borrow()).is_empty());

        // The session left behind remains attached.
        directory.focus(FOCUSED, || panic!("already attached"));
        assert_eq!(directory.focused(), FOCUSED);
    }

    /// Focusing the session already focused changes nothing, and `mint` must
    /// not run.
    #[test]
    fn refocusing_the_focused_session_is_inert() {
        let mut directory = two_sessions();
        let _ = directory.apply(durable(FOCUSED, 1, "in the foreground"));

        directory.focus(FOCUSED, || panic!("already attached"));
        assert_eq!(directory.focused(), FOCUSED);
        assert_eq!(
            notices(&directory.chat().borrow()),
            vec!["in the foreground"]
        );
    }

    /// A frame for a session this client never attached is dropped rather
    /// than folded into whatever transcript happens to be on screen.
    #[test]
    fn a_frame_for_an_unattached_session_is_dropped() {
        let mut directory = two_sessions();

        let before = directory.client().cursor();
        let redraw = directory.apply(durable("session-stranger", 1, "stray"));
        assert!(!redraw.0);
        assert!(
            !directory.is_attached("session-stranger"),
            "a frame is not a reason to attach the session it names",
        );
        // NOTE: the focused fold would also turn this frame away, by its own
        // session id, so what the directory's routing owns here is the pair
        // above: no attach, and no repaint. The cursor is checked to pin that
        // nothing was folded on the way to being dropped.
        assert_eq!(directory.client().cursor(), before);
        assert!(
            notices(&directory.chat().borrow()).is_empty(),
            "and nothing reached the focused transcript: {:?}",
            notices(&directory.chat().borrow()),
        );
    }

    /// The directory owns the rows, and an unchanged list asks for no
    /// repaint: `list` is cumulative, so a resend carries no news.
    #[test]
    fn list_frames_own_the_rows_and_only_changes_repaint() {
        let mut directory = two_sessions();
        assert!(directory.rows().is_empty());

        let sessions = vec![row(FOCUSED, false, 10), row(OTHER, true, 20)];
        let redraw = directory.apply(list(sessions.clone()));
        assert!(redraw.0, "the first rows are news");
        assert_eq!(directory.rows().len(), 2);

        let redraw = directory.apply(list(sessions));
        assert!(!redraw.0, "the same rows again are not");

        // The other host-level kind is nobody's business here.
        assert!(!directory.apply(Frame::Heartbeat).0);
        assert_eq!(directory.rows().len(), 2, "and it leaves the rows alone");
    }

    /// A gateway's `list` frame names the hosts it has enrolled beside the
    /// rows, and a change confined to those hosts is news like any other.
    ///
    /// A host the gateway holds no rows for has no row to carry its state, so
    /// a repaint predicate that read only the rows would draw such a host once
    /// and never again: it could go out, come back, or learn its id, and the
    /// strip would keep the first label and mark it was given.
    #[test]
    fn a_change_confined_to_the_hosts_is_still_news() {
        let mut directory = two_sessions();
        assert!(directory.hosts().is_empty(), "a plain host names none");

        // One host answering, one configured host that never has, and a row on
        // neither of them: the rows stay untouched throughout.
        let sessions = vec![row(FOCUSED, false, 10)];
        let enrolled = vec![learned("builder-1", false), configured("10.0.0.7:7777")];
        let redraw = directory.apply(list_of(sessions.clone(), enrolled.clone()));
        assert!(redraw.0, "the first hosts are news");
        assert_eq!(directory.hosts(), enrolled.as_slice());

        let redraw = directory.apply(list_of(sessions.clone(), enrolled.clone()));
        assert!(!redraw.0, "the same directory again is not");

        // The host goes out. Nothing about the rows says so.
        let gone = vec![learned("builder-1", true), configured("10.0.0.7:7777")];
        let redraw = directory.apply(list_of(sessions.clone(), gone.clone()));
        assert!(
            redraw.0,
            "a host going out is news the rows cannot carry: {:?}",
            directory.hosts(),
        );
        assert_eq!(directory.hosts(), gone.as_slice());

        // And the configured host answers for the first time, which is where
        // its id comes from and what the strip relabels its group by.
        let met = vec![learned("builder-1", true), learned("builder-2", false)];
        let redraw = directory.apply(list_of(sessions.clone(), met.clone()));
        assert!(redraw.0, "a host learning its id is news too");
        assert_eq!(directory.hosts(), met.as_slice());
        assert_eq!(
            directory.rows(),
            sessions.as_slice(),
            "and none of it disturbed the rows",
        );
    }

    /// Output produced while a session was the focused one is output the user
    /// watched, so switching away must not leave it marked unseen.
    ///
    /// The row in hand when the user leaves predates that output: `list` frames
    /// are coalesced on a tick, so the frame reporting the turn
    /// lands after the switch. What the client records is therefore its own
    /// fold position, which is exactly what was on screen.
    #[test]
    fn what_the_user_watched_while_focused_is_not_unseen_afterwards() {
        let mut directory = two_sessions();

        // Away and back, so `FOCUSED` has a recorded position and the
        // never-viewed rule cannot answer for it.
        let _ = directory.apply(list(vec![row(FOCUSED, false, 10), row(OTHER, false, 10)]));
        directory.focus(OTHER, || panic!("already attached"));
        directory.focus(FOCUSED, || panic!("already attached"));

        // A turn runs in `FOCUSED`, on screen the whole time. No `list` frame
        // reports it yet: the coalescing tick has not fired.
        let _ = directory.apply(durable(FOCUSED, 50, "watched"));

        directory.focus(OTHER, || panic!("already attached"));
        let _ = directory.apply(list(vec![row(FOCUSED, false, 50), row(OTHER, false, 10)]));
        assert!(
            !unseen(&directory, FOCUSED),
            "the user watched that turn happen, so leaving cannot mark it unseen",
        );

        // What does count is what happens after they left.
        let _ = directory.apply(list(vec![row(FOCUSED, false, 90), row(OTHER, false, 10)]));
        assert!(
            unseen(&directory, FOCUSED),
            "output after the switch is unseen",
        );
    }

    /// A session the user left before its first row still records what they
    /// saw. The client's own fold position is known whether or not a row has
    /// arrived, so the never-viewed rule cannot go on answering for a session
    /// the user did view.
    #[test]
    fn a_session_left_before_its_first_row_still_reports_later_output() {
        let mut directory = SessionDirectory::new(FOCUSED.to_string(), chat());

        // Left inside the window before any `list` frame, which is where every
        // freshly created session and every connect starts.
        directory.focus(OTHER, chat);

        let _ = directory.apply(list(vec![row(FOCUSED, false, 5), row(OTHER, false, 0)]));
        assert!(
            unseen(&directory, FOCUSED),
            "the user did view it, so a row past what they saw is unseen",
        );
    }

    /// The unseen mark latches: derived while the evidence was live, it holds
    /// after the session goes cold and its row loses `last_seq`. The
    /// row was only ever evidence, the attention is this client's own state.
    #[test]
    fn the_unseen_mark_outlives_the_row_that_proved_it() {
        let mut directory = two_sessions();
        // Leave FOCUSED, which records what the user had seen of it.
        directory.focus(OTHER, || panic!("already attached"));

        let _ = directory.apply(list(vec![row(FOCUSED, false, 5), row(OTHER, false, 0)]));
        assert!(unseen(&directory, FOCUSED), "the live row proves it moved");

        // The session is released and its row goes cold, taking the evidence
        // with it. The mark must not go with it.
        let _ = directory.apply(list(vec![cold_row(FOCUSED), row(OTHER, false, 0)]));
        assert!(
            unseen(&directory, FOCUSED),
            "a cold row does not un-see what the user never looked at",
        );

        // Looking at it is what discharges the mark.
        directory.focus(FOCUSED, || panic!("already attached"));
        directory.focus(OTHER, || panic!("already attached"));
        assert!(
            !unseen(&directory, FOCUSED),
            "viewing it clears the mark, cold row or not",
        );
    }

    /// A frame folded into a background session is evidence in its own right,
    /// so the mark does not wait on a `list` frame to follow it.
    #[test]
    fn a_background_fold_is_evidence_enough() {
        let mut directory = two_sessions();
        directory.focus(OTHER, || panic!("already attached"));
        // A row exists, but a stale one: it says FOCUSED has moved nowhere.
        let _ = directory.apply(list(vec![cold_row(FOCUSED), row(OTHER, false, 0)]));
        assert!(!unseen(&directory, FOCUSED), "nothing has moved yet");

        // A durable frame folds into it while the user is elsewhere.
        let _ = directory.apply(durable(FOCUSED, 9, "while away"));
        assert!(
            unseen(&directory, FOCUSED),
            "the fold is first-hand evidence, no row needed",
        );
    }

    /// The rows outlive a focus change. They are the peer's directory, not the
    /// focused session's, and a sidebar has to keep listing every session while
    /// the user moves between them.
    #[test]
    fn the_rows_survive_a_focus_change() {
        let mut directory = two_sessions();
        let sessions = vec![row(FOCUSED, false, 10), row(OTHER, true, 20)];
        let _ = directory.apply(list(sessions.clone()));

        directory.focus(OTHER, || panic!("already attached"));
        assert_eq!(directory.rows(), sessions.as_slice());
        directory.focus("session-fresh", chat);
        assert_eq!(
            directory.rows(),
            sessions.as_slice(),
            "attaching a session the rows do not mention leaves them alone",
        );
    }

    /// Unseen output is derived by comparing two of the host's own durable
    /// positions, the row's current one against the one the client had folded
    /// when the user last looked. Neither side is a clock, so no skew and no
    /// stale stamp can invent or hide the glyph.
    #[test]
    fn unseen_output_compares_durable_positions() {
        let mut directory = two_sessions();

        // `OTHER` folds up to the position its row reports, which is what the
        // user watching it would have had on screen.
        let _ = directory.apply(durable(OTHER, 10, "watched"));
        let _ = directory.apply(list(vec![row(FOCUSED, false, 10), row(OTHER, false, 10)]));
        directory.mark_viewed(OTHER);
        assert!(
            !unseen(&directory, OTHER),
            "nothing has happened since the user looked",
        );

        let _ = directory.apply(list(vec![row(FOCUSED, false, 10), row(OTHER, false, 20)]));
        assert!(
            unseen(&directory, OTHER),
            "the session moved on after the user looked away",
        );

        // Folding that output and looking again clears it.
        let _ = directory.apply(durable(OTHER, 20, "caught up on"));
        directory.mark_viewed(OTHER);
        assert!(!unseen(&directory, OTHER));
    }

    /// A working session's glyph is that it is working, and the focused
    /// session is by definition being looked at, so neither carries the
    /// unseen mark. A session never viewed does not either, or connecting
    /// would light up every row in the store.
    #[test]
    fn working_focused_and_never_viewed_sessions_are_not_unseen() {
        let mut directory = two_sessions();

        // Away and back, which records a position for both. Without one, the
        // never-viewed arm would answer for them and the two rules below would
        // never be reached.
        directory.focus(OTHER, || panic!("already attached"));
        directory.focus(FOCUSED, || panic!("already attached"));
        let _ = directory.apply(list(vec![
            row(FOCUSED, false, 99),
            row(OTHER, true, 99),
            // Idle, moved on, and never viewed: it reaches the
            // never-viewed arm rather than being turned away for working
            // or for being the focused one.
            row("session-never-opened", false, 99),
        ]));
        assert!(
            !unseen(&directory, OTHER),
            "a working session reports working, not unseen",
        );
        assert!(
            !unseen(&directory, FOCUSED),
            "the focused session is being looked at right now",
        );
        assert!(
            !unseen(&directory, "session-never-opened"),
            "a row the user never opened is not unseen output",
        );
    }

    /// Visiting past the bound detaches exactly the least recently focused
    /// session, and never the focused one. Browsing must not
    /// leave a live driver and a held lock behind per session visited.
    #[test]
    fn visiting_past_the_bound_drops_the_least_recently_focused() {
        let mut directory = SessionDirectory::new("session-0".to_string(), chat());
        let rows = (0..=WORKING_SET)
            .map(|n| row(&format!("session-{n}"), false, 0))
            .collect();
        let _ = directory.apply(list(rows));

        // Fill the set exactly. Nothing is displaced on the way.
        for n in 1..WORKING_SET {
            directory.focus(&format!("session-{n}"), chat);
        }
        for n in 0..WORKING_SET {
            assert!(directory.is_attached(&format!("session-{n}")));
        }

        // One more, so the oldest focus goes. `session-0` was focused first and
        // never again, so it is the one.
        directory.focus("session-8", chat);
        assert!(!directory.is_attached("session-0"));
        assert!(directory.is_attached("session-8"));
        assert!(
            directory.rows().iter().any(|row| row.id == "session-0"),
            "eviction removed the row that keeps the session visible",
        );
        let requests = directory.attach_requests();
        assert_eq!(requests.len(), WORKING_SET);
        assert_eq!(requests[0].session, "session-8");
        assert!(
            requests
                .iter()
                .all(|request| request.session != "session-0"),
            "the replacement stream would keep serving the evicted session",
        );

        // Re-focusing a session in the set renews it, so the next admission
        // takes the one that has now gone longest without focus.
        directory.focus("session-1", || panic!("still in the set"));
        directory.focus("session-8", || panic!("still in the set"));
        directory.focus("session-9", chat);
        assert!(
            !directory.is_attached("session-2"),
            "renewing session-1 moved the eviction candidate onto session-2",
        );
        assert!(directory.is_attached("session-1"));
    }

    /// A retained view cannot keep detached history or pending work alive, nor
    /// keep the session in the stream's working set. Its cell can be reused
    /// when the user opens that session again.
    #[test]
    fn detachment_clears_retained_models_and_remint_reuses_the_cell() {
        for detach in ["lru", "archive-focus", "archive-list", "archive-mark"] {
            let retained = chat();
            let mut directory = SessionDirectory::new(FOCUSED.into(), Rc::clone(&retained));
            assert!(Rc::ptr_eq(&directory.chat(), &retained));
            let _ = directory.apply(opening(FOCUSED));
            let _ = directory.apply(crate::test_support::fresh_block(FOCUSED, EPOCH));
            let _ = directory.apply(caught_up(FOCUSED, 0));
            let _ = directory.apply(durable(FOCUSED, 1, "retained history"));
            for event in [
                AgentEvent::TaskStart {
                    agent_id: AgentId::Main,
                    task_id: 1,
                    call_id: "call-1".into(),
                    kind: TaskKind::Bash {
                        command: "echo task".into(),
                    },
                    label: "retained task".into(),
                },
                AgentEvent::QueueUpdate {
                    agent_id: AgentId::Main,
                    steering: vec![AgentMessage::wire(Message::User(UserMessage::text(
                        "queued",
                    )))],
                    follow_up: vec![],
                },
            ] {
                let _ = directory.apply(Frame::Event {
                    thread: None,
                    session: FOCUSED.into(),
                    epoch: EPOCH.into(),
                    event: event.into(),
                });
            }
            let generation = retained.borrow().generation();
            let archived = SessionSummary {
                archived: true,
                ..row(FOCUSED, false, 1)
            };
            if detach == "archive-focus" {
                let _ = directory.apply(list(vec![archived.clone()]));
            } else {
                directory.focus(OTHER, chat);
            }

            // Neither background focus nor the focused archive exemption clears data.
            assert_eq!(notices(&retained.borrow()), vec!["retained history"]);
            assert_eq!(retained.borrow().tasks().len(), 1);
            assert_eq!(retained.borrow().queue().queues[0].steering.len(), 1);
            assert_eq!(retained.borrow().generation(), generation);

            match detach {
                "lru" => {
                    for n in 2..=WORKING_SET {
                        directory.focus(&format!("session-{n}"), chat);
                    }
                }
                "archive-focus" => directory.focus(OTHER, chat),
                "archive-list" => {
                    let _ = directory.apply(list(vec![archived]));
                }
                "archive-mark" => {
                    let _ = directory.apply(list(vec![row(FOCUSED, false, 1)]));
                    directory.mark_archived(FOCUSED, true);
                }
                _ => unreachable!(),
            }

            assert!(!directory.is_attached(FOCUSED), "{detach}");
            assert!(directory.chat_for(FOCUSED).is_none(), "{detach}");
            assert!(directory.client_for(FOCUSED).is_none(), "{detach}");
            let requests = directory.attach_requests();
            assert_eq!(
                requests.len(),
                if detach == "lru" { WORKING_SET } else { 1 }
            );
            assert!(requests.iter().all(|request| request.session != FOCUSED));
            assert!(
                retained
                    .borrow()
                    .transcript(AgentId::Main)
                    .unwrap()
                    .entries()
                    .is_empty(),
                "{detach}"
            );
            assert!(retained.borrow().tasks().is_empty(), "{detach}");
            assert!(retained.borrow().queue().queues.is_empty(), "{detach}");
            assert_ne!(retained.borrow().generation(), generation);
            assert!(!directory.apply(durable(FOCUSED, 2, "detached tail")).0);
            assert!(notices(&retained.borrow()).is_empty());

            directory.focus(FOCUSED, || Rc::clone(&retained));
            assert!(Rc::ptr_eq(&directory.chat(), &retained));
            let requests = directory.attach_requests();
            assert_eq!(
                requests.len(),
                if detach == "lru" { WORKING_SET } else { 2 }
            );
            assert_eq!(requests[0].session, FOCUSED);
            assert!(
                requests[0].cursor.is_none(),
                "detached data needs a full backfill"
            );
            let _ = directory.apply(opening(FOCUSED));
            let _ = directory.apply(crate::test_support::fresh_block(FOCUSED, EPOCH));
            let _ = directory.apply(durable(FOCUSED, 1, "reconstructed history"));
            let _ = directory.apply(caught_up(FOCUSED, 1));
            assert_eq!(notices(&retained.borrow()), vec!["reconstructed history"]);
        }
    }

    /// An archived row for a session the user has just left takes it out of
    /// the working set: leaving is when archiving takes effect, and a session
    /// still in the set is one the host cannot release.
    ///
    /// The set the reopen names has to agree with the set this keeps, so both
    /// are asserted here.
    #[test]
    fn leaving_an_archived_session_drops_it_from_the_working_set() {
        let mut directory = SessionDirectory::new("session-0".to_string(), chat());
        directory.focus("session-1", chat);
        let _ = directory.apply(list(vec![
            SessionSummary {
                archived: true,
                ..row("session-1", false, 1)
            },
            row("session-0", false, 1),
        ]));
        assert!(
            directory.is_attached("session-1"),
            "archiving the session on screen detached it, so the user lost what they were reading",
        );

        directory.focus("session-0", || panic!("still in the set"));
        assert!(
            !directory.is_attached("session-1"),
            "the archived session is still in the working set, holding a lock the host could release",
        );
        let requests = directory.attach_requests();
        let named: Vec<&str> = requests
            .iter()
            .map(|request| request.session.as_str())
            .collect();
        assert_eq!(
            named,
            vec!["session-0"],
            "a later re-attach picked the archived session back up",
        );
    }

    /// Focusing an archived session attaches it like any other. Archiving hides
    /// a row, it does not close a door: the reveal is there so a session can be
    /// opened again, and one that attached nothing would paint a transcript no
    /// stream feeds.
    #[test]
    fn focusing_an_archived_session_attaches_it() {
        let mut directory = SessionDirectory::new("session-0".to_string(), chat());
        let _ = directory.apply(list(vec![
            SessionSummary {
                archived: true,
                ..row("session-1", false, 1)
            },
            row("session-0", false, 1),
        ]));

        directory.focus("session-1", chat);
        let requests = directory.attach_requests();
        let named: Vec<&str> = requests
            .iter()
            .map(|request| request.session.as_str())
            .collect();
        assert_eq!(
            named[0], "session-1",
            "the session being focused was passed over for being archived: {named:?}",
        );
        assert!(
            directory.is_attached("session-1"),
            "the focus itself dropped it",
        );
    }

    /// The rows are the only source for the bit, so a session the peer has not
    /// published stays in the set and stays named on the stream. A client that
    /// dropped what it could not account for would detach the whole set on its
    /// first frame.
    ///
    /// Both readers of the rule are asked, because they are what a wrong answer
    /// would reach: the set the peer is told to serve, and the set this keeps.
    #[test]
    fn a_session_with_no_row_is_not_treated_as_archived() {
        let mut directory = SessionDirectory::new("session-0".to_string(), chat());
        directory.focus("session-1", chat);
        // One session has a row, the other has never been published. Neither is
        // archived, so the two must be treated alike.
        let _ = directory.apply(list(vec![row("session-1", false, 1)]));

        directory.focus("session-0", || panic!("still in the set"));
        let requests = directory.attach_requests();
        let named: Vec<&str> = requests
            .iter()
            .map(|request| request.session.as_str())
            .collect();
        assert_eq!(
            named,
            vec!["session-0", "session-1"],
            "a session the peer has published no row for was left off the stream",
        );
        assert!(
            !directory.would_retire("session-0"),
            "leaving would drop a session nothing says is archived",
        );
        assert!(
            directory.is_attached("session-1"),
            "a session the peer has published no row for was dropped as archived",
        );
    }

    /// A session archived while it sits in the background leaves the working
    /// set as the row arrives, without waiting for the user to switch: the bit
    /// can be set from another client or over the control port, and a session
    /// left in the set is one the host cannot release.
    #[test]
    fn a_background_session_archived_elsewhere_leaves_the_set() {
        let mut directory = SessionDirectory::new("session-0".to_string(), chat());
        directory.focus("session-1", chat);
        assert!(
            directory.is_attached("session-0"),
            "the background session is not in the set, so this measures nothing",
        );

        let redraw = directory.apply(list(vec![
            SessionSummary {
                archived: true,
                ..row("session-0", false, 1)
            },
            row("session-1", false, 1),
        ]));
        assert!(
            !directory.is_attached("session-0"),
            "the archived background session is still in the working set",
        );
        assert!(redraw.0, "the strip is not redrawn, so the row stays on it");
        assert!(
            directory.is_attached("session-1"),
            "the session on screen went with it",
        );
    }

    /// A re-attach of the set as it stands keeps the session the user is on,
    /// archived or not. It is the exemption the focused session has everywhere
    /// else, and losing it here would detach the very session on screen.
    #[test]
    fn a_reattach_keeps_the_archived_session_the_user_is_on() {
        let mut directory = SessionDirectory::new("session-0".to_string(), chat());
        let _ = directory.apply(list(vec![SessionSummary {
            archived: true,
            ..row("session-0", false, 1)
        }]));

        let requests = directory.attach_requests();
        let named: Vec<&str> = requests
            .iter()
            .map(|request| request.session.as_str())
            .collect();
        assert_eq!(
            named,
            vec!["session-0"],
            "the re-attach dropped the session on screen for being archived",
        );
    }

    /// The rejoin rule is set-wide: every withheld session whose row returns is
    /// re-owed, not only the one on screen. A host going down refuses the whole
    /// working set, so its return has to bring the whole set back, and a rule
    /// that asked only for the focused session would strand the background ones
    /// silently: the discharge path folds no notice, so a stranded session
    /// reads exactly like a quiet one.
    #[test]
    fn a_returning_row_re_owes_every_withheld_session() {
        let mut directory = SessionDirectory::new("session-0".to_string(), chat());
        directory.focus("session-1", chat);
        let both = || vec![row("session-0", false, 0), row("session-1", false, 0)];
        let _ = directory.apply(list(both()));
        for session in ["session-0", "session-1"] {
            let _ = directory.apply(refusal(session, "unknown_session"));
        }
        // The premise: both sessions are withheld and neither owes a re-attach,
        // without which the return below re-owes nothing this test can see.
        for session in ["session-0", "session-1"] {
            let client = directory.client_for(session).expect("an attached client");
            assert!(client.withheld().is_some(), "{session} is not withheld");
            assert!(!client.needs_reattach(), "{session} still owes a re-attach");
        }

        let _ = directory.apply(list(Vec::new()));
        let _ = directory.apply(list(both()));

        // The background session first, so a rule that only re-owes the focused
        // one fails on the session it strands.
        for session in ["session-0", "session-1"] {
            assert!(
                directory
                    .client_for(session)
                    .expect("an attached client")
                    .needs_reattach(),
                "{session}'s row returned and nothing asks for it again",
            );
        }
    }

    /// Refusal guidance distinguishes explicit lock retry from automatic
    /// directory-return recovery for other codes.
    #[test]
    fn a_refusal_notice_names_how_to_resume() {
        for (code, expected, wrong) in [
            ("locked", WITHHELD_LOCKED_NOTICE, WITHHELD_NOTICE),
            ("unknown_session", WITHHELD_NOTICE, WITHHELD_LOCKED_NOTICE),
            (
                "host_unreachable",
                WITHHELD_UNREACHABLE_NOTICE,
                WITHHELD_NOTICE,
            ),
        ] {
            let mut directory = SessionDirectory::new(FOCUSED.to_string(), chat());
            let _ = directory.apply(refusal(FOCUSED, code));
            let folded = notices(&directory.chat().borrow());
            assert!(
                folded.iter().any(|text| text == expected),
                "the {code} refusal told the user to watch for the wrong \
                 thing: {folded:?}",
            );
            assert!(
                !folded.iter().any(|text| text == wrong),
                "the {code} refusal folded the other edge's sentence too, so \
                 the two say the same thing and one of them is a lie: \
                 {folded:?}",
            );
        }
    }

    /// Directory updates and connection resets cannot retry a settled lock
    /// refusal, whether it is focused or in the background.
    #[test]
    fn locked_refusals_stay_out_of_automatic_attachments() {
        let mut directory = SessionDirectory::new(FOCUSED.to_string(), chat());
        directory.focus(OTHER, chat);
        for session in [FOCUSED, OTHER] {
            let _ = directory.apply(refusal(session, "locked"));
        }
        for rows in [
            vec![cold_row(FOCUSED), cold_row(OTHER)],
            vec![row(FOCUSED, false, 0), row(OTHER, false, 0)],
            vec![],
            vec![row(FOCUSED, false, 0), row(OTHER, false, 0)],
        ] {
            let _ = directory.apply(list(rows));
            for session in [FOCUSED, OTHER] {
                let _ = directory.apply(Frame::Reset {
                    thread: None,
                    session: session.into(),
                });
            }
            assert!(!directory.needs_reattach());
            assert!(directory.attach_requests().is_empty());
        }
        // Retrying the selected session does not retry the background one.
        directory.client_mut().owe_reattach();
        let requests = directory.attach_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].session, OTHER);
    }

    /// Opening a stream discharges what that stream asked for and nothing
    /// else: a locked session it left off stays withheld, so the next stream
    /// leaves it off too.
    #[test]
    fn a_stream_open_discharges_only_the_sessions_it_asked_for() {
        let mut directory = SessionDirectory::new(FOCUSED.to_string(), chat());
        directory.focus(OTHER, chat);
        let _ = directory.apply(refusal(FOCUSED, "locked"));
        let _ = directory.apply(Frame::Reset {
            thread: None,
            session: OTHER.into(),
        });
        assert!(
            directory.needs_reattach(),
            "the premise: a re-attach is owed"
        );

        directory.attach_requested();

        assert!(!directory.needs_reattach());
        assert_eq!(
            directory
                .client_for(FOCUSED)
                .and_then(ThreadClient::withheld),
            Some(Refusal::Locked),
        );
        let requests = directory.attach_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].session, OTHER);
    }
}
