//! The durable half of the host directory. An explicit read, stream attach
//! or runtime retirement refreshes it. Between reads, publishing a list
//! merges live runtimes with these rows without touching SQLite. Another
//! writer's changes become visible at the next read. Prompt text belongs
//! only to the caller that requested it, never to the cache.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, MutexGuard};

use aj_session::{ProjectSessions, SessionError};
use aj_wire::SessionSummary;

pub(super) type Rows = BTreeMap<String, SessionSummary>;

/// The store's sessions as the host last saw them.
pub(crate) struct ColdSessions {
    store: ProjectSessions,
    rows: StdMutex<Rows>,
    /// Held by an enumeration from its read to its publication. Two
    /// enumerations that overlapped could publish the older read last.
    enumerating: StdMutex<()>,
    listings: AtomicU64,
    membership_lookups: AtomicU64,
}

impl ColdSessions {
    pub(crate) fn new(store: ProjectSessions) -> Self {
        Self {
            store,
            rows: StdMutex::new(Rows::new()),
            enumerating: StdMutex::new(()),
            listings: AtomicU64::new(0),
            membership_lookups: AtomicU64::new(0),
        }
    }

    /// The cold rows as they stand, in no particular order.
    ///
    /// Touches no filesystem, which is the whole point: this is what a
    /// refresh serves.
    pub(super) fn rows(&self) -> Rows {
        self.cache().clone()
    }

    pub(crate) fn enumerate(&self) -> Result<(), SessionError> {
        let _one_at_a_time = self.enumerating.lock().expect("enumeration lock poisoned");
        self.listings.fetch_add(1, Ordering::Relaxed);
        *self.cache() = self.directory(self.store.host_listing()?);
        Ok(())
    }

    /// Keep the rows from this read paired with their previews even if
    /// another enumeration replaces the cache before the caller resumes.
    pub(super) fn thread_listing(
        &self,
        attached: &[String],
        cancel: &dyn Fn() -> bool,
    ) -> Result<(Rows, Vec<aj_session::ThreadPreview>), SessionError> {
        let _one_at_a_time = self.enumerating.lock().expect("enumeration lock poisoned");
        self.listings.fetch_add(1, Ordering::Relaxed);
        let (listing, previews) = self.store.thread_listing(attached, cancel)?;
        let rows = self.directory(listing);
        if !cancel() {
            *self.cache() = rows.clone();
        }
        Ok((rows, previews))
    }

    fn directory(&self, listing: Vec<aj_session::HostListingRow>) -> Rows {
        listing
            .into_iter()
            .map(|(project, session, threads)| {
                let threads = threads
                    .into_iter()
                    .map(|thread| aj_wire::ThreadSummary {
                        working_directory: None,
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
                    })
                    .collect();
                let row = SessionSummary {
                    id: session.metadata.session_id.clone(),
                    live: false,
                    working: false,
                    last_seq: None,
                    host: None,
                    unreachable: false,
                    other_project: project != self.store.project_id(),
                    threads,
                    last_activity: session.metadata.modified_at,
                    tag: session.tag,
                    archived: session.archived,
                };
                (session.metadata.session_id, row)
            })
            .collect()
    }

    /// How many times this has read the store's listing.
    ///
    /// The refresh contract is about the store reads a refresh does *not*
    /// do, which its answers cannot show, so this is the seam the tests assert
    /// on. Each enumeration lists the store once. A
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
    /// A failed lookup is not absence. An unreadable store must not make
    /// every session appear to have vanished.
    pub(crate) fn contains(&self, id: &str) -> Result<bool, SessionError> {
        self.membership_lookups.fetch_add(1, Ordering::Relaxed);
        Ok(self.store.owning_project(id)?.is_some())
    }

    fn cache(&self) -> MutexGuard<'_, Rows> {
        self.rows.lock().expect("cold session cache poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use aj_agent::events::AgentId;
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};
    use aj_session::{LogEntryKind, ThreadLog};
    use chrono::{DateTime, Utc};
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
    fn append(log: &mut ThreadLog) {
        let message = AgentMessage::wire(Message::User(UserMessage::text("hello")));
        log.append(AgentId::Main, LogEntryKind::Message { message })
            .expect("append");
    }

    /// A stored session nobody holds. Returns its id.
    fn stored(store: &ProjectSessions) -> String {
        let mut log = ThreadLog::create(store).expect("create");
        append(&mut log);
        log.session_id().to_owned()
    }

    /// A session file that was never imported. Returns its id.
    fn unimported(store: &ProjectSessions) -> String {
        aj_session::jsonl_session(store, append).0
    }

    fn row(cold: &ColdSessions, id: &str) -> Option<SessionSummary> {
        cold.rows().remove(id)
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

        store.write_tag(&id, Some("renamed")).expect("relabel");
        store.write_archived(&id, false).expect("unarchive");
        cold.enumerate().expect("enumerate");
        assert_eq!(shown(&cold, &id), (Some("renamed".into()), false));

        store.write_tag(&id, None).expect("clear the label");
        cold.enumerate().expect("enumerate");
        assert_eq!(shown(&cold, &id), (None, false));
    }

    #[test]
    fn legacy_files_do_not_enter_the_directory_until_explicit_migration() {
        let (_dir, store, cold) = fixture();
        let id = unimported(&store);
        let hidden = unimported(&store);
        let meta = store.sessions_dir().join("meta");
        std::fs::create_dir_all(&meta).expect("meta");
        std::fs::write(meta.join(format!("{id}.tag")), "fix-auth\n").expect("label");
        std::fs::write(meta.join(format!("{hidden}.archived")), "").expect("marker");

        cold.enumerate().expect("enumerate");
        assert!(cold.rows().is_empty());
        assert!(!cold.contains(&id).unwrap());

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
