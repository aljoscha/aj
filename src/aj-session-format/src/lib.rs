//! The format of a session's entries: how one entry is written, and how a
//! host hands entries to a reader.
//!
//! A session is threads of entries. An entry is one committed item: a
//! message, a settings change, a goal change, a compaction, the start or
//! end of a sub-agent's run. This crate defines what an entry is and how
//! it reads as JSON. That one form is what the store keeps in a row, what
//! a JSONL export holds per line, and what the wire carries to a client.
//!
//! The crate has no store and no I/O. `aj-session` (the store) and
//! `aj-wire` (the remote-control models) both build on it, so neither
//! needs the other to speak about entries.
//!
//! # The entry
//!
//! [`LogEntry`] is the entry: its id, the agent it belongs to, when it was
//! appended and its payload, a [`LogEntryKind`]. The JSON form is a
//! contract. Stored sessions and exported files hold it, so a field is
//! added with a default and never renamed. A field is removed only when
//! nothing reads it any more: older entries still hold it, and are read
//! without it. An entry is never
//! changed once it is committed.
//!
//! # The envelope
//!
//! A reader is never given a bare entry. It is given [`Entries`]: entries
//! with the position the store assigned each one ([`PlacedEntry`]) and
//! the threads they are filed in ([`ThreadInfo`]). The position orders
//! entries within a session, and the thread says which line of the
//! session an entry continues. A reader that starts on a window of a
//! session also gets a [`ViewStart`], which carries what it cannot work
//! out from the window. Earlier history comes as a [`Page`].
//!
//! The same types serve three readers: a host reading its store, a
//! client holding what it shows, and a frame on the wire. They differ in
//! how an entry is held. The first two hold entries they have read
//! (`Arc<LogEntry>`). A frame holds a [`SentEntry`], which keeps the JSON
//! text unread until someone asks for the entry. So a gateway forwards
//! entries of a kind its build does not know, and a host serializes an
//! entry once however many clients it sends it to.

mod entry;
mod envelope;
mod goal;

pub use entry::{
    CompactionDetails, ContextFileRecord, ContextSkillRecord, EntryId, LogEntry, LogEntryKind,
    SessionContext, ThreadKind,
};
pub use envelope::{Entries, Page, PlacedEntry, SentEntry, ThreadInfo, ViewStart};
pub use goal::{GoalRecord, GoalUsage, WorkClock, tokens_spent};

/// A conversation's stable UUID. Creation and history order are independent of it.
pub type ThreadId = uuid::Uuid;
