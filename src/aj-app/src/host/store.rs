//! The stored part of the host's session directory: the sessions the host
//! is not holding live, as it last read them from the store.
//!
//! A `list` frame is produced on a coalescing tick whose frequent trigger is
//! session events, so producing one may touch neither the database nor the
//! filesystem. It does not: a refresh reads [`ColdSessions::rows`], which
//! is memory. The rows are brought up to date at enumeration points, which
//! are rare and externally paced: host startup, an explicit session listing,
//! a stream attach that takes `list` frames, and the release of a session.
//!
//! The host is the single writer of its working directory's store, so this
//! is not a staleness the design has to chase. A
//! concurrent writer's sessions cannot be served by this host anyway, and its
//! activity becomes visible at the next enumeration point. That cuts both ways:
//! a row whose session another process deleted is offered until then, and an
//! attach to it is refused, since membership is answered off the store rather
//! than off these rows.
//!
//! An enumeration is one read of the store ([`ProjectSessions::listing`]):
//! every session with its stamp, last position, label and archived bit, the
//! stored ones from one query. It replaces the rows, and never reads a
//! session's entries. A session file that was never imported is a row like
//! any other, with the file's modification time as its stamp and no label
//! until it is opened. Enumerations run one at a time, so each reads the
//! store after the one before it published.
//!
//! The rows cover live sessions too. The host answers a live session off
//! its own state, and the row is what it falls back on once the session is
//! released.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, MutexGuard};

use aj_session::{ProjectSessions, SessionError};

use chrono::{DateTime, Utc};

/// One session the store holds that the host is not holding live.
///
/// No durable position: a cold row carries an activity stamp instead, since
/// a position seen in a list is never a cursor.
#[derive(Clone)]
pub(crate) struct ColdSession {
    pub(crate) threads: Vec<aj_wire::ThreadSummary>,
    pub(crate) id: String,
    pub(crate) last_activity: DateTime<Utc>,
    /// The session's label, `None` when it has none.
    pub(crate) tag: Option<String>,
    /// Whether the user has put the session away.
    pub(crate) archived: bool,
}

/// The store's sessions as the host last saw them.
pub(crate) struct ColdSessions {
    store: ProjectSessions,
    rows: StdMutex<HashMap<String, Row>>,
    /// Held by an enumeration from its read to its publication. Two
    /// enumerations that overlapped could publish the older read last.
    enumerating: StdMutex<()>,
    listings: AtomicU64,
    membership_lookups: AtomicU64,
}

/// What the host holds of one session.
struct Row {
    threads: Vec<aj_wire::ThreadSummary>,
    last_activity: DateTime<Utc>,
    tag: Option<String>,
    archived: bool,
}

impl ColdSessions {
    pub(crate) fn new(store: ProjectSessions) -> Self {
        Self {
            store,
            rows: StdMutex::new(HashMap::new()),
            enumerating: StdMutex::new(()),
            listings: AtomicU64::new(0),
            membership_lookups: AtomicU64::new(0),
        }
    }

    /// The cold rows as they stand, in no particular order.
    ///
    /// Touches no filesystem, which is the whole point: this is what a
    /// refresh serves.
    pub(crate) fn rows(&self) -> Vec<ColdSession> {
        let rows = self.cache();
        rows.iter()
            .map(|(id, row)| ColdSession {
                threads: row.threads.clone(),
                id: id.clone(),
                last_activity: row.last_activity,
                tag: row.tag.clone(),
                archived: row.archived,
            })
            .collect()
    }

    /// The label this host holds for `id`, if it holds one.
    ///
    /// Touches no filesystem. What a materialization falls back to when it
    /// cannot read the stored label: a read that failed says nothing about
    /// the label, and what the last enumeration or release recorded is the
    /// best answer left.
    pub(crate) fn label(&self, id: &str) -> Option<String> {
        self.cache().get(id).and_then(|row| row.tag.clone())
    }

    /// Whether this host last knew `id` to be archived.
    ///
    /// Touches no filesystem. What a materialization falls back to when it
    /// cannot read the stored bit, on the reasoning [`Self::label`] gives.
    pub(crate) fn archived(&self, id: &str) -> bool {
        self.cache().get(id).is_some_and(|row| row.archived)
    }

    /// Re-read the store and replace the rows with what it holds. The
    /// enumeration point, and the only path here that lists the store. It
    /// blocks on the database and the filesystem, so an async caller runs it
    /// where blocking is allowed.
    ///
    /// A store that cannot be read leaves the rows as they stood.
    pub(crate) fn enumerate(&self) -> Result<(), SessionError> {
        let _one_at_a_time = self.enumerating.lock().expect("enumeration lock poisoned");
        self.listings.fetch_add(1, Ordering::Relaxed);
        let mut directory: std::collections::HashMap<String, Vec<aj_wire::ThreadSummary>> =
            std::collections::HashMap::new();
        for (session, thread) in self.store.branch_directory()? {
            directory
                .entry(session)
                .or_default()
                .push(aj_wire::ThreadSummary {
                    id: thread.id,
                    parent: thread.parent,
                    tag: thread.tag,
                    archived: thread.archived,
                    live: false,
                    working: false,
                    last_turn: None,
                    interrupted: thread.has_open_turn,
                    last_seq: None,
                    last_activity: thread.last_activity,
                });
        }
        let rows = self.store.listing()?.into_iter().map(|session| {
            let threads = directory
                .remove(&session.metadata.session_id)
                .unwrap_or_default();
            let row = Row {
                threads,
                last_activity: session.metadata.modified_at,
                tag: session.tag,
                archived: session.archived,
            };
            Ok::<_, SessionError>((session.metadata.session_id, row))
        });
        *self.cache() = rows.collect::<Result<_, _>>()?;
        Ok(())
    }

    /// How many times this has read the store's listing.
    ///
    /// The refresh contract is about the store reads a refresh does *not*
    /// do, which its answers cannot show, so this is the seam the tests assert
    /// on. Only [`Self::enumerate`] lists the store, once each time: a
    /// membership question is answered for its one id (see
    /// [`Self::contains`]).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn listings(&self) -> u64 {
        self.listings.load(Ordering::Relaxed)
    }

    /// How many membership questions reached the store.
    ///
    /// The other half of the same kind of contract: an id the grammar rejects
    /// is turned away *before* any store lookup, and a refusal
    /// leaves no other trace to assert on, since the answer is the same
    /// either way.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn membership_lookups(&self) -> u64 {
        self.membership_lookups.load(Ordering::Relaxed)
    }

    /// Whether the store holds a session under `id`.
    ///
    /// The membership test materialization gates on. It costs one query, and
    /// one `stat` when the database does not hold the session, so it says
    /// nothing about how many sessions the store holds: that is what the id
    /// grammar buys ([`crate::host::validate_session_id`]).
    ///
    /// A session this store cannot read is a failure rather than an absence, so
    /// a store nothing can read refuses a request loudly instead of reporting
    /// every session in it as gone.
    ///
    /// NOTE(aljoscha): a `stat` answers under the filesystem's own name
    /// matching, where an enumeration answered under exact string equality.
    /// On a case-insensitive filesystem `ABC` therefore now finds `abc.jsonl`,
    /// and materializing under the id as spelled would put the same log in the
    /// directory twice, once live and once cold, until the next enumeration
    /// drops the alias. Unreachable through a client that only ever echoes ids
    /// the directory gave it.
    pub(crate) fn contains(&self, id: &str) -> Result<bool, SessionError> {
        self.membership_lookups.fetch_add(1, Ordering::Relaxed);
        Ok(self.store.session_metadata(id)?.is_some())
    }

    fn cache(&self) -> MutexGuard<'_, HashMap<String, Row>> {
        self.rows.lock().expect("cold session cache poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use aj_agent::events::AgentId;
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};
    use aj_session::{LogEntryKind, SessionLog};
    use tempfile::TempDir;

    /// A real store in a temp dir, and the directory over it.
    fn fixture() -> (TempDir, ProjectSessions, ColdSessions) {
        let dir = TempDir::new().expect("temp dir");
        let store = ProjectSessions::new(dir.path().join("sessions"));
        std::fs::create_dir_all(store.sessions_dir()).expect("sessions dir");
        let cold = ColdSessions::new(store.clone());
        (dir, store, cold)
    }

    /// Append one message to `log`, which stores the session if it was new.
    fn append(log: &mut SessionLog) {
        let message = AgentMessage::wire(Message::User(UserMessage::text("hello")));
        log.append(AgentId::Main, LogEntryKind::Message { message })
            .expect("append");
    }

    /// A stored session nobody holds. Returns its id.
    fn stored(store: &ProjectSessions) -> String {
        let mut log = SessionLog::create(store).expect("create");
        append(&mut log);
        log.session_id().to_owned()
    }

    /// A session file that was never imported. Returns its id.
    fn unimported(store: &ProjectSessions) -> String {
        aj_session::jsonl_session(store, append).0
    }

    fn row(cold: &ColdSessions, id: &str) -> Option<ColdSession> {
        cold.rows().into_iter().find(|row| row.id == id)
    }

    fn modified(store: &ProjectSessions, id: &str) -> DateTime<Utc> {
        let metadata = store.session_metadata(id).expect("read the row");
        metadata.expect("the session exists").modified_at
    }

    /// A session appears at the next enumeration and not before: the rows
    /// are memory, and an enumeration is one read of the store.
    #[test]
    fn a_new_session_is_listed_at_the_next_enumeration() {
        let (_dir, store, cold) = fixture();
        let first = stored(&store);
        cold.enumerate().expect("enumerate");
        assert_eq!(cold.listings(), 1);

        let second = stored(&store);
        assert!(row(&cold, &first).is_some());
        assert!(row(&cold, &second).is_none(), "no refresh reads the store");
        assert_eq!(cold.listings(), 1);

        cold.enumerate().expect("enumerate");
        assert_eq!(cold.listings(), 2, "one read per enumeration");
        let listed = row(&cold, &second).expect("the new session's row");
        assert_eq!(listed.last_activity, modified(&store, &second));
        assert_eq!((listed.tag, listed.archived), (None, false));
    }

    /// A row follows the stored label and archived bit, set and cleared.
    #[test]
    fn a_label_change_and_an_archive_reach_the_row() {
        let (_dir, store, cold) = fixture();
        let id = stored(&store);
        let other = stored(&store);
        let shown = |cold: &ColdSessions, id: &str| {
            let row = row(cold, id).expect("a row");
            (row.tag, row.archived)
        };

        store.write_tag(&id, Some("fix-auth")).expect("label");
        store.write_archived(&id, true).expect("archive");
        cold.enumerate().expect("enumerate");
        assert_eq!(shown(&cold, &id), (Some("fix-auth".into()), true));
        assert_eq!(shown(&cold, &other), (None, false));
        assert_eq!(cold.label(&id).as_deref(), Some("fix-auth"));
        assert!(cold.archived(&id));

        store.write_tag(&id, Some("renamed")).expect("relabel");
        store.write_archived(&id, false).expect("unarchive");
        cold.enumerate().expect("enumerate");
        assert_eq!(shown(&cold, &id), (Some("renamed".into()), false));

        store.write_tag(&id, None).expect("clear the label");
        cold.enumerate().expect("enumerate");
        assert_eq!(shown(&cold, &id), (None, false));
        assert_eq!(cold.label(&id), None);
    }

    /// A session file that was never imported is a row with the file's
    /// modification time, no label, and the archived bit of its marker.
    /// Imported, it is one row with what the database holds. Removed, it
    /// leaves no row.
    #[test]
    fn an_unimported_session_file_is_a_thin_row() {
        let (_dir, store, cold) = fixture();
        let id = unimported(&store);
        let hidden = unimported(&store);
        let meta = store.sessions_dir().join("meta");
        std::fs::create_dir_all(&meta).expect("meta");
        std::fs::write(meta.join(format!("{id}.tag")), "fix-auth\n").expect("label");
        std::fs::write(meta.join(format!("{hidden}.archived")), "").expect("marker");

        cold.enumerate().expect("enumerate");
        let listed = row(&cold, &id).expect("the file's row");
        assert_eq!(listed.last_activity, modified(&store, &id));
        assert_eq!((listed.tag, listed.archived), (None, false));
        assert!(row(&cold, &hidden).expect("the marked file's row").archived);
        assert!(cold.contains(&id).expect("membership"));

        store.migrate_jsonl(&id).expect("import");
        std::fs::remove_file(store.sessions_dir().join(format!("{hidden}.jsonl")))
            .expect("remove the other file");
        cold.enumerate().expect("enumerate");
        assert_eq!(
            cold.rows().len(),
            1,
            "the imported file is not a second row"
        );
        let listed = row(&cold, &id).expect("the stored session's row");
        assert_eq!(listed.tag.as_deref(), Some("fix-auth"));
        assert!(!cold.contains(&hidden).expect("membership"));
        assert_eq!(cold.membership_lookups(), 2);
        assert_eq!(cold.listings(), 2, "membership lists nothing");
    }

    /// A store that cannot be read fails the enumeration and leaves the
    /// rows as they stood.
    #[test]
    fn a_failed_read_leaves_the_rows_standing() {
        let (_dir, store, cold) = fixture();
        let id = stored(&store);
        cold.enumerate().expect("enumerate");

        let database = store.sqlite_path();
        let aside = database.with_extension("aside");
        std::fs::rename(&database, &aside).expect("move the database aside");
        std::fs::create_dir(&database).expect("a directory in its place");
        assert!(cold.enumerate().is_err());
        assert!(row(&cold, &id).is_some());
    }
}
