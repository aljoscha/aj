//! Committed entries as a reader is given them.
//!
//! The types are generic over how an entry is held. A store's read and a
//! client's view hold entries they have read, `Arc<LogEntry>`, which is
//! the default. A frame and a page of history hold a [`SentEntry`].
//! [`Entries::sent`] and [`Entries::read`] go from one to the other and
//! copy no entry.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use aj_agent::events::AgentId;
use aj_models::types::Usage;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

use crate::{LogEntry, ThreadId};

/// One thread of a session, as a reader files entries by it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadInfo {
    /// The id the host's store keeps the thread under.
    pub id: ThreadId,
    /// The sub-agent whose run it is, absent for a thread of the main
    /// agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_agent: Option<usize>,
    /// The entry it continues from, by thread and position. Absent for
    /// the session's first thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<(ThreadId, u64)>,
}

/// One committed entry with its position and thread.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacedEntry<E = Arc<LogEntry>> {
    pub seq: u64,
    pub thread: ThreadId,
    pub entry: E,
}

/// Committed entries by position, with the threads they are filed in:
/// what a reader is given at an attach, in a page of history and for
/// each commit. `threads` names every thread of `entries` and the ones
/// those continue from, each after the one it continues from.
///
/// It is written flattened into a frame and a page. Neither it nor
/// [`Page`] is read with serde: a [`SentEntry`] keeps the text it came
/// as, which serde cannot hand over through a flattened field. The wire
/// crate reads the fields by name.
#[derive(Clone, Debug, Serialize)]
pub struct Entries<E = Arc<LogEntry>> {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<ThreadInfo>,
    pub entries: Vec<PlacedEntry<E>>,
}

impl<E> Default for Entries<E> {
    fn default() -> Self {
        Self {
            threads: Vec::new(),
            entries: Vec::new(),
        }
    }
}

impl<E> Entries<E> {
    /// Position of the last entry, `None` when there is none.
    pub fn last_seq(&self) -> Option<u64> {
        self.entries.iter().map(|placed| placed.seq).max()
    }
}

impl Entries {
    /// These entries as a host sends them.
    pub fn sent(self) -> Entries<SentEntry> {
        let placed = self.entries.into_iter().map(|placed| PlacedEntry {
            seq: placed.seq,
            thread: placed.thread,
            entry: placed.entry.into(),
        });
        Entries {
            threads: self.threads,
            entries: placed.collect(),
        }
    }
}

impl Entries<SentEntry> {
    /// The entries a reader was sent. An entry this build cannot read is
    /// an error for all of them: a reader that skipped it would show a
    /// session with a hole.
    pub fn read(self) -> Result<Entries, serde_json::Error> {
        let placed = self.entries.into_iter().map(|placed| {
            Ok(PlacedEntry {
                seq: placed.seq,
                thread: placed.thread,
                entry: placed.entry.read()?,
            })
        });
        Ok(Entries {
            entries: placed.collect::<Result<_, serde_json::Error>>()?,
            threads: self.threads,
        })
    }
}

/// What a reader of a window of a branch needs and cannot derive from
/// the window's entries.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewStart {
    /// Position the window starts at. Of the branch before it the
    /// reader is given the state entries and the main agent's last
    /// response, and of a sub-agent's run that reaches into the window
    /// what stands in for its entries before it.
    pub from: u64,
    /// What the main agent's completed responses before `from` reported.
    pub usage: Usage,
    /// What the completed responses before `from` reported of each
    /// sub-agent whose run reaches into the window, by its number.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sub_usage: BTreeMap<usize, Usage>,
    /// Position the reader shows the branch from, at or after `from`. A
    /// host's block starts where it shows from, so there the two are
    /// equal.
    pub shown_from: u64,
}

/// One page of one agent's earlier history on a branch.
#[derive(Clone, Debug, Serialize)]
pub struct Page<E = Arc<LogEntry>> {
    pub agent: AgentId,
    /// Position of the first entry the page covers. `1` means there is
    /// nothing earlier.
    pub start: u64,
    /// Position the page ends before.
    pub end: u64,
    /// What the main agent's completed responses before `start`
    /// reported. Present on a page of the main agent, whose reader's
    /// window then starts at `start`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// What the completed responses before `start` reported of each
    /// sub-agent whose run reaches into a page of the main agent.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sub_usage: BTreeMap<usize, Usage>,
    #[serde(flatten)]
    pub entries: Entries<E>,
}

impl Page {
    /// This page as a host sends it.
    pub fn sent(self) -> Page<SentEntry> {
        Page {
            agent: self.agent,
            start: self.start,
            end: self.end,
            usage: self.usage,
            sub_usage: self.sub_usage,
            entries: self.entries.sent(),
        }
    }
}

impl Page<SentEntry> {
    /// The page a reader was sent (see [`Entries::read`]).
    pub fn read(self) -> Result<Page, serde_json::Error> {
        Ok(Page {
            agent: self.agent,
            start: self.start,
            end: self.end,
            usage: self.usage,
            sub_usage: self.sub_usage,
            entries: self.entries.read()?,
        })
    }
}

/// A committed entry on its way from a host to a reader.
///
/// A host makes one from an entry it holds. Its copies share that entry,
/// so a reader in the host's process gets the entry itself, and they
/// share its JSON, which is made once, when the first of them is written
/// to a peer.
///
/// One that came from a peer holds the JSON it came as and is not read
/// until [`Self::read`]. A gateway writes it on as it came, also when
/// its build cannot read the entry.
#[derive(Clone, Debug)]
pub struct SentEntry(Arc<Sent>);

#[derive(Debug)]
enum Sent {
    Held {
        entry: Arc<LogEntry>,
        json: OnceLock<Box<RawValue>>,
    },
    Json(Box<RawValue>),
}

impl From<Arc<LogEntry>> for SentEntry {
    fn from(entry: Arc<LogEntry>) -> Self {
        let json = OnceLock::new();
        Self(Arc::new(Sent::Held { entry, json }))
    }
}

impl SentEntry {
    /// The entry. An error when it came from a peer and this build
    /// cannot read it.
    pub fn read(&self) -> Result<Arc<LogEntry>, serde_json::Error> {
        match &*self.0 {
            Sent::Held { entry, .. } => Ok(Arc::clone(entry)),
            Sent::Json(json) => LogEntry::from_json(json.get()).map(Arc::new),
        }
    }
}

/// The JSON of an entry is the JSON the store holds for it.
impl Serialize for SentEntry {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use serde::ser::Error as _;
        match &*self.0 {
            Sent::Held { entry, json } => {
                if let Some(json) = json.get() {
                    return json.serialize(serializer);
                }
                let made = serde_json::value::to_raw_value(entry.as_ref());
                let made = made.map_err(S::Error::custom)?;
                json.get_or_init(|| made).serialize(serializer)
            }
            Sent::Json(json) => json.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SentEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let json = Box::<RawValue>::deserialize(deserializer)?;
        Ok(Self(Arc::new(Sent::Json(json))))
    }
}

#[cfg(test)]
mod tests {
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};

    use super::*;
    use crate::{LogEntryKind, ThreadKind};

    fn entries(kind: LogEntryKind) -> Entries {
        let entry = LogEntry {
            id: "entry-7".into(),
            parent_id: Some("entry-6".into()),
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: kind,
        };
        Entries {
            threads: vec![ThreadInfo {
                id: ThreadId::from_u128(3),
                sub_agent: None,
                parent: Some((ThreadId::from_u128(1), 6)),
            }],
            entries: vec![PlacedEntry {
                seq: 7,
                thread: ThreadId::from_u128(3),
                entry: Arc::new(entry),
            }],
        }
    }

    fn message() -> LogEntryKind {
        let message = AgentMessage::wire(Message::User(UserMessage::text("hello")));
        LogEntryKind::Message { message }
    }

    /// Over a wire and back: the placed entries as a peer gets them.
    fn over_a_wire(sent: &Entries<SentEntry>) -> Entries<SentEntry> {
        let mut value = serde_json::to_value(sent).unwrap();
        Entries {
            threads: serde_json::from_value(value["threads"].take()).unwrap(),
            entries: serde_json::from_value(value["entries"].take()).unwrap(),
        }
    }

    /// A message is stored without its id, which is its entry's. A client
    /// that reads the entry gets it back, so it keys the message as the
    /// host does.
    #[test]
    fn a_client_reads_what_a_host_sent_and_a_message_has_its_entry_id() {
        let sent = entries(message()).sent();
        let json = serde_json::to_value(&sent).unwrap();
        assert!(json["entries"][0]["entry"]["message"].get("id").is_none());

        let read = over_a_wire(&sent).read().unwrap();
        assert_eq!(read.threads[0].parent, Some((ThreadId::from_u128(1), 6)));
        let placed = &read.entries[0];
        assert_eq!((placed.seq, placed.thread), (7, ThreadId::from_u128(3)));
        assert_eq!(placed.entry.id, "entry-7");
        let LogEntryKind::Message { message } = &placed.entry.entry else {
            panic!("a message entry");
        };
        assert_eq!(message.id(), "entry-7");
    }

    /// A reader in the host's process gets the entry the host holds, and
    /// the entry is written as the store writes it.
    #[test]
    fn a_host_shares_the_entry_it_holds_and_writes_it_as_it_is_stored() {
        let held = entries(message());
        let entry = Arc::clone(&held.entries[0].entry);
        let sent = held.sent();
        let copy = sent.clone();
        assert!(Arc::ptr_eq(&copy.read().unwrap().entries[0].entry, &entry));
        assert_eq!(
            serde_json::to_string(&sent.entries[0].entry).unwrap(),
            serde_json::to_string(entry.as_ref()).unwrap(),
        );
    }

    /// An entry this build cannot read fails the read of all it came
    /// with, and is still written on as it came.
    #[test]
    fn an_entry_of_an_unknown_kind_is_an_error_and_is_written_as_it_came() {
        let mut json = serde_json::to_value(entries(message()).sent()).unwrap();
        json["entries"][0]["entry"]["type"] = "kind_from_the_future".into();
        let sent = Entries::<SentEntry> {
            threads: Vec::new(),
            entries: serde_json::from_str(&json["entries"].to_string()).unwrap(),
        };
        assert_eq!(
            serde_json::to_value(&sent).unwrap()["entries"],
            json["entries"]
        );
        assert!(sent.read().is_err());
    }
}
