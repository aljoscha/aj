//! Backend-neutral chat model and its two inputs.
//!
//! [`ChatState`] is the data model behind an interactive chat view:
//! per-agent transcripts of typed entries, streaming bookkeeping, the
//! background-task table, and footer accounting. It answers "what is there
//! to render". Turning entries into widgets, display toggles, layout,
//! styling, and scroll position stay with the consuming view.
//!
//! The model is built from two inputs with separate vocabularies:
//!
//! - **Committed entries.** A client is given a session's entries by
//!   position. [`ClientView`] holds them and puts what they show into the
//!   model: [`ClientView::show`] for an attach block and for a commit,
//!   [`ClientView::show_page`] for a page of earlier history.
//! - **What is in flight.** [`reduce`] folds one [`AgentEvent`] an agent
//!   announces (stream deltas, tool progress, notices), and which
//!   agents compact in [`AgentLifecycle`]. Which agents run is not folded:
//!   a client reads it from the latest `state` frame.
//!
//! An entry finishes what events painted of it: a response's entry
//! finalizes the row its stream opened, and a result's entry finishes the
//! cell its call opened. Nothing is rebuilt from an event, so a client
//! that attaches late shows what one that watched shows.
//!
//! [`AgentEvent`]: aj_agent::events::AgentEvent
//! [`AgentLifecycle`]: crate::session::AgentLifecycle

mod activity;
mod entries;
mod model;
mod reducer;

pub use activity::RunningActivity;
pub use entries::{ClientView, UnknownRun};
pub use model::{
    AgentEntry, AssistantEntry, ChatState, CompactionEntry, Entry, EntryId, EntryKind, NoticeEntry,
    NoticeLevel, NoticeRow, RoundUsageEntry, SubAgentEntry, SubAgentStatus, TaskInfo,
    TaskNotificationEntry, ToolEntry, ToolStatus, Transcript, UserEntry,
};
pub use reducer::{Redraw, reduce};
