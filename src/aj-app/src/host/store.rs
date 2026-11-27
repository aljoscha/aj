//! The stored part of the host's session directory: the sessions the host
//! is not holding live, as it last read them from the store.
//!
//! A `list` frame is produced on a coalescing tick whose frequent trigger is
//! session events, so producing one may touch neither the database nor the
//! filesystem. It does not: a refresh reads [`ColdSessions::rows`], which
//! is memory. The rows are brought up to date at enumeration points, which
//! are rare and externally paced (host startup, an explicit session listing,
//! a stream attach that takes `list` frames), and by the host recording the
//! sessions it releases.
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
//! One writer is not ordered against an enumeration: a release. It records
//! its session's row from memory while an enumeration may hold a read taken
//! before the session's last writes. Each release is numbered for that, and
//! an enumeration leaves alone the rows released after its read (see
//! [`Row::released`]).
//!
//! The locks are a second read, of `locks/`, for the one fact that belongs
//! to another writer.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};

use aj_session::{
    LockMetadata, ProjectSessions, SessionError, SessionListing, SessionLock, SessionMetadata,
};

use crate::host::live::ReleasedRow;
use chrono::{DateTime, Utc};

/// One session the store holds that the host is not holding live.
///
/// No durable position: a cold row carries an activity stamp instead, since
/// a position seen in a list is never a cursor.
#[derive(Clone)]
pub(crate) struct ColdSession {
    pub(crate) id: String,
    pub(crate) last_activity: DateTime<Utc>,
    /// The session's label, `None` when it has none.
    pub(crate) tag: Option<String>,
    /// Whether the user has put the session away.
    pub(crate) archived: bool,
    /// Whether a writer that is not this host holds the session's lock.
    pub(crate) locked: bool,
}

/// The store's sessions as the host last saw them.
pub(crate) struct ColdSessions {
    store: ProjectSessions,
    cache: StdMutex<Cache>,
    /// Held by an enumeration from its read to its publication. Two
    /// enumerations that overlapped could publish the older read last.
    enumerating: StdMutex<()>,
    listings: AtomicU64,
    membership_lookups: AtomicU64,
    lock_directory_reads: AtomicU64,
    lock_probes: AtomicU64,
}

/// A stored session's identity for caching: one whose modification time and
/// last position (see [`SessionMetadata::last_seq`]) have not moved has had
/// no entry appended. A session file that was never imported has no
/// position, and gets one when it is opened.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    modified: DateTime<Utc>,
    last_seq: Option<u64>,
}

/// What the host holds of one cold session.
struct Row {
    /// The stored state `last_activity` describes.
    ///
    /// A release records what its driver last saw the session do, which is
    /// not when its last commit landed (see [`ReleasedRow`]). An enumeration
    /// that finds the session where the release left it keeps that stamp.
    /// Once the session moved under a writer this host is not, the store's
    /// time is all there is.
    at: Fingerprint,
    last_activity: DateTime<Utc>,
    tag: Option<String>,
    archived: bool,
    /// The number of the release that recorded this row, zero when an
    /// enumeration did.
    ///
    /// A release reads its row under the session's lock, after everything
    /// its host wrote. An enumeration whose read was taken before that
    /// release holds an older state of the session, or none, and neither
    /// replaces nor drops the row: it compares this number with the count
    /// it took before reading (see [`Cache::releases`]). A value comparison
    /// could not tell a session that changed and changed back.
    released: u64,
}

#[derive(Default)]
struct Cache {
    /// The answer a refresh serves, by session id: what the last
    /// enumeration found, plus the sessions released since.
    rows: HashMap<String, Row>,
    /// How many releases this host has recorded.
    releases: u64,
    /// The sessions a rival writer holds, as the host last established. Its
    /// members are the rows that read `locked`.
    ///
    /// A set rather than a map of bits, because membership is the bit and the
    /// unheld answer is the overwhelmingly common one: a store whose sessions
    /// nobody else holds keeps this empty rather than an entry per lock file
    /// it has ever minted.
    ///
    /// Never contains a session this host holds live. A probe of one would
    /// read held, since `flock` belongs to the open file description, so the
    /// sweep skips them and a won acquire clears the entry a refusal left.
    locked: HashSet<String>,
    /// Identity of the current lock publication. A sweep may publish only if
    /// no acquire or probe updated the cache while it read the filesystem.
    /// One identity for the whole sweep is sufficient for this advisory axis.
    lock_publication: Arc<()>,
}

/// One read of the store, with what orders it against the releases.
struct Listed {
    sessions: Vec<SessionListing>,
    /// [`Cache::releases`] as it stood before the read.
    releases: u64,
}

impl ColdSessions {
    pub(crate) fn new(store: ProjectSessions) -> Self {
        Self {
            store,
            cache: StdMutex::new(Cache::default()),
            enumerating: StdMutex::new(()),
            listings: AtomicU64::new(0),
            membership_lookups: AtomicU64::new(0),
            lock_directory_reads: AtomicU64::new(0),
            lock_probes: AtomicU64::new(0),
        }
    }

    /// The cold rows as they stand, in no particular order.
    ///
    /// Touches no filesystem, which is the whole point: this is what a
    /// refresh serves.
    pub(crate) fn rows(&self) -> Vec<ColdSession> {
        let cache = self.cache();
        cache
            .rows
            .iter()
            .map(|(id, row)| ColdSession {
                id: id.clone(),
                last_activity: row.last_activity,
                tag: row.tag.clone(),
                archived: row.archived,
                locked: cache.locked.contains(id),
            })
            .collect()
    }

    /// The activity stamp this host holds for `id`, if it holds a row for it.
    ///
    /// Touches no filesystem.
    pub(crate) fn stamp(&self, id: &str) -> Option<DateTime<Utc>> {
        self.cache().rows.get(id).map(|row| row.last_activity)
    }

    /// The label this host holds for `id`, if it holds one.
    ///
    /// Touches no filesystem. What a materialization falls back to when it
    /// cannot read the stored label: a read that failed says nothing about
    /// the label, and what the last enumeration or release recorded is the
    /// best answer left.
    pub(crate) fn label(&self, id: &str) -> Option<String> {
        self.cache().rows.get(id).and_then(|row| row.tag.clone())
    }

    /// Whether this host last knew `id` to be archived.
    ///
    /// Touches no filesystem. What a materialization falls back to when it
    /// cannot read the stored bit, on the reasoning [`Self::label`] gives.
    pub(crate) fn archived(&self, id: &str) -> bool {
        self.cache().rows.get(id).is_some_and(|row| row.archived)
    }

    /// Re-read the store and bring the rows up to date. The enumeration
    /// point, and the only path here that lists the store. It blocks on the
    /// database and the filesystem, so an async caller runs it where
    /// blocking is allowed.
    ///
    /// `live` names the sessions the host holds. Nothing is derived from
    /// the store for them: the host answers a live session off its own
    /// status, and its release records its row.
    ///
    /// A store that cannot be read leaves the rows as they stood.
    pub(crate) fn enumerate(&self, live: impl Fn(&str) -> bool) -> Result<(), SessionError> {
        let _one_at_a_time = self.enumerating.lock().expect("enumeration lock poisoned");
        let listed = self.read()?;
        self.publish(listed, &live);
        // The second read, over `locks/`. A stat per lock file, and a probe
        // only of the ones a stat shows a holder record on.
        //
        // A directory this host cannot read costs the axis its refresh and
        // nothing else: the bit is a hint, and one that cannot be
        // re-established must not take a row down with it.
        let locks_before = Arc::clone(&self.cache().lock_publication);
        match self.enumerate_locks() {
            Ok(locks) => self.record_locked(&self.probe(&locks, &live), &locks_before),
            Err(err) => tracing::warn!("could not read the store's session locks: {err}"),
        }
        Ok(())
    }

    /// Read the store's listing, once.
    fn read(&self) -> Result<Listed, SessionError> {
        // Taken before the read, so a release counted after it is one the
        // read may have missed.
        let releases = self.cache().releases;
        self.listings.fetch_add(1, Ordering::Relaxed);
        Ok(Listed {
            sessions: self.store.listing()?,
            releases,
        })
    }

    /// Replace the rows with what `listed` found. A session that is not in
    /// it loses its row, so the cache stays a projection of the store.
    ///
    /// Two kinds of row are kept as they stand: one a release recorded after
    /// the read was taken, listed or not, and a live session's.
    fn publish(&self, listed: Listed, live: &impl Fn(&str) -> bool) {
        let mut cache = self.cache();
        let mut held = std::mem::take(&mut cache.rows);
        for session in listed.sessions {
            let SessionListing {
                metadata,
                tag,
                archived,
            } = session;
            let at = fingerprint(&metadata);
            let row = match held.remove(&metadata.session_id) {
                Some(row) if row.released > listed.releases || live(&metadata.session_id) => row,
                None if live(&metadata.session_id) => continue,
                row => Row {
                    last_activity: row
                        .filter(|row| row.at == at)
                        .map_or(metadata.modified_at, |row| row.last_activity),
                    at,
                    tag,
                    archived,
                    released: 0,
                },
            };
            cache.rows.insert(metadata.session_id, row);
        }
        cache.rows.extend(
            held.into_iter()
                .filter(|(_, row)| row.released > listed.releases),
        );
    }

    /// Ask which of `locks` a rival holds, probing as few of them as possible.
    fn probe(&self, locks: &[LockMetadata], live: &impl Fn(&str) -> bool) -> Vec<(String, bool)> {
        let mut verdicts = Vec::new();
        for lock in locks {
            // A session this host holds is never locked on its own rows, and
            // asking would say held anyway: `flock` belongs to the open file
            // description, so this host's own lock refuses this host's probe.
            if live(&lock.session_id) {
                continue;
            }
            if !lock.has_holder_record {
                // Nobody has taken this lock since the last release of it, so
                // it reads free unprobed and a settled store is swept without
                // a single probe. The one misread this permits is a holder that
                // failed to write its record, which reads free until an attempt
                // is refused and sets the bit, the answer that was always the
                // authority.
                verdicts.push((lock.session_id.clone(), false));
                continue;
            }
            match self.probe_lock(&lock.session_id) {
                Ok(held) => verdicts.push((lock.session_id.clone(), held)),
                // No verdict rather than a guess: the entry keeps whatever it
                // held, and the next attempt or sweep asks again.
                Err(err) => {
                    tracing::warn!("could not probe the lock of {}: {err}", lock.session_id)
                }
            }
        }
        verdicts
    }

    /// Record what a sweep established about the locks it probed.
    ///
    /// A concurrent publication outranks this sweep, even if the bit returned
    /// to its starting value. Skipping the sweep leaves an advisory snapshot
    /// until the next enumeration or probe, not permission to take a lock.
    fn record_locked(&self, verdicts: &[(String, bool)], locks_before: &Arc<()>) {
        let mut cache = self.cache();
        if !Arc::ptr_eq(&cache.lock_publication, locks_before) {
            return;
        }
        for (session_id, held) in verdicts {
            if *held {
                cache.locked.insert(session_id.clone());
            } else {
                cache.locked.remove(session_id);
            }
        }
        cache.lock_publication = Arc::new(());
    }

    /// Publish an acquire's authoritative answer, including repeated bits.
    pub(crate) fn note_locked(&self, session_id: &str, locked: bool) {
        let mut cache = self.cache();
        if locked {
            cache.locked.insert(session_id.to_string());
        } else {
            cache.locked.remove(session_id);
        }
        cache.lock_publication = Arc::new(());
    }

    /// Record a probe's falling edge.
    pub(crate) fn note_unlocked(&self, session_id: &str) -> bool {
        let mut cache = self.cache();
        let changed = cache.locked.remove(session_id);
        if changed {
            cache.lock_publication = Arc::new(());
        }
        changed
    }

    /// The sessions this host currently publishes as locked.
    ///
    /// Touches no filesystem. What the probe tick asks about, and empty in the
    /// normal state, which is what makes a tick over a settled host free.
    pub(crate) fn locked(&self) -> Vec<String> {
        self.cache().locked.iter().cloned().collect()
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

    /// How many times this has read the store's lock directory.
    ///
    /// One read per enumeration point, never one per session: the number
    /// the `locked` axis's cost budget is about.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn lock_directory_reads(&self) -> u64 {
        self.lock_directory_reads.load(Ordering::Relaxed)
    }

    /// How many locks this has probed.
    ///
    /// The cost that the holder record filters, and the one a byte budget
    /// cannot see: a probe transfers nothing. A settled store's sweep leaves
    /// this where it was.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn lock_probes(&self) -> u64 {
        self.lock_probes.load(Ordering::Relaxed)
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

    /// Record what the host knows about a session it just released, so a
    /// refresh serves it without an enumeration.
    ///
    /// Touches no filesystem. The row carries its own consistency (see
    /// [`ReleasedRow`]): the fingerprint is the stored state the release left
    /// behind. It is also the state the next enumeration finds, unless a rival
    /// writer took the freed lock and appended in between.
    pub(crate) fn note_released(&self, released: &ReleasedRow) {
        let ReleasedRow {
            file,
            last_activity,
            tag,
            archived,
        } = released;
        let mut cache = self.cache();
        cache.releases += 1;
        let row = Row {
            at: fingerprint(file),
            last_activity: *last_activity,
            tag: tag.clone(),
            archived: *archived,
            released: cache.releases,
        };
        cache.rows.insert(file.session_id.clone(), row);
    }

    fn enumerate_locks(&self) -> Result<Vec<LockMetadata>, SessionError> {
        self.lock_directory_reads.fetch_add(1, Ordering::Relaxed);
        SessionLock::enumerate_locks(&self.store)
    }

    /// Ask the filesystem whether a rival holds one session's lock.
    ///
    /// Counted, because a probe transfers no bytes and no budget can see it.
    pub(crate) fn probe_lock(&self, session_id: &str) -> Result<bool, SessionError> {
        self.lock_probes.fetch_add(1, Ordering::Relaxed);
        SessionLock::is_held(&self.store, session_id)
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().expect("cold session cache poisoned")
    }
}

fn fingerprint(metadata: &SessionMetadata) -> Fingerprint {
    Fingerprint {
        modified: metadata.modified_at,
        last_seq: metadata.last_seq,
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

    /// What a driver hands over when it releases `id`, read from the store
    /// as a release reads it.
    fn released(store: &ProjectSessions, id: &str, last_activity: DateTime<Utc>) -> ReleasedRow {
        ReleasedRow {
            file: store
                .session_metadata(id)
                .expect("read the session's row")
                .expect("the session is stored"),
            last_activity,
            tag: store.read_tag(id).expect("tag"),
            archived: store.read_archived(id).expect("archived"),
        }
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
        cold.enumerate(|_| false).expect("enumerate");
        assert_eq!(cold.listings(), 1);

        let second = stored(&store);
        assert!(row(&cold, &first).is_some());
        assert!(row(&cold, &second).is_none(), "no refresh reads the store");
        assert_eq!(cold.listings(), 1);

        cold.enumerate(|_| false).expect("enumerate");
        assert_eq!(cold.listings(), 2, "one read per enumeration");
        let listed = row(&cold, &second).expect("the new session's row");
        assert_eq!(listed.last_activity, modified(&store, &second));
        assert_eq!(
            (listed.tag, listed.archived, listed.locked),
            (None, false, false)
        );
        assert_eq!(cold.stamp(&second), Some(modified(&store, &second)));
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
        cold.enumerate(|_| false).expect("enumerate");
        assert_eq!(shown(&cold, &id), (Some("fix-auth".into()), true));
        assert_eq!(shown(&cold, &other), (None, false));
        assert_eq!(cold.label(&id).as_deref(), Some("fix-auth"));
        assert!(cold.archived(&id));

        store.write_tag(&id, Some("renamed")).expect("relabel");
        store.write_archived(&id, false).expect("unarchive");
        cold.enumerate(|_| false).expect("enumerate");
        assert_eq!(shown(&cold, &id), (Some("renamed".into()), false));

        store.write_tag(&id, None).expect("clear the label");
        cold.enumerate(|_| false).expect("enumerate");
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

        cold.enumerate(|_| false).expect("enumerate");
        let listed = row(&cold, &id).expect("the file's row");
        assert_eq!(listed.last_activity, modified(&store, &id));
        assert_eq!((listed.tag, listed.archived), (None, false));
        assert!(row(&cold, &hidden).expect("the marked file's row").archived);
        assert!(cold.contains(&id).expect("membership"));

        store.migrate_jsonl(&id).expect("import");
        std::fs::remove_file(store.sessions_dir().join(format!("{hidden}.jsonl")))
            .expect("remove the other file");
        cold.enumerate(|_| false).expect("enumerate");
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

    /// A release is served from what its driver handed over, without a read
    /// of the store. The next enumeration finds the session where the
    /// release left it and keeps the driver's stamp, which is not the time
    /// of the last commit. Once another writer moved the session, the
    /// store's time is the answer.
    #[test]
    fn a_released_session_is_served_from_its_release() {
        let (_dir, store, cold) = fixture();
        let id = stored(&store);
        store.write_tag(&id, Some("fix-auth")).expect("label");
        let seen = modified(&store, &id) - chrono::Duration::seconds(90);

        cold.note_released(&released(&store, &id, seen));
        let listed = row(&cold, &id).expect("the released session's row");
        assert_eq!(listed.last_activity, seen);
        assert_eq!(listed.tag.as_deref(), Some("fix-auth"));
        assert_eq!(cold.listings(), 0, "a release reads nothing");

        cold.enumerate(|_| false).expect("enumerate");
        assert_eq!(cold.stamp(&id), Some(seen), "the session has not moved");

        append(&mut SessionLog::resume(&store, &id).expect("another writer opens it"));
        cold.enumerate(|_| false).expect("enumerate");
        assert_eq!(cold.stamp(&id), Some(modified(&store, &id)));
    }

    /// A release that lands between an enumeration's read and its
    /// publication outranks the read, whatever the read held: an older state
    /// of the session, the same values after a change and a change back, or
    /// no session at all. The next enumeration reads after the release, and
    /// the store is the answer again.
    #[test]
    fn a_release_during_an_enumeration_outranks_its_read() {
        let (_dir, store, cold) = fixture();
        let changed = stored(&store);
        let reverted = stored(&store);
        store.write_archived(&reverted, true).expect("archive");
        cold.enumerate(|_| false).expect("enumerate");

        let read = cold.read().expect("an enumeration's read");
        // The host holds all three sessions live, writes, and releases them.
        store.write_tag(&changed, Some("fix-auth")).expect("label");
        store.write_archived(&reverted, false).expect("unarchive");
        let created = stored(&store);
        let seen = Utc::now() + chrono::Duration::seconds(90);
        for id in [&changed, &reverted, &created] {
            cold.note_released(&released(&store, id, seen));
        }
        // A rival then archives one again, so the stale read and the store
        // agree and only the release says otherwise.
        store
            .write_archived(&reverted, true)
            .expect("archive again");
        cold.publish(read, &|_| false);

        let shown = |id: &str| {
            let row = row(&cold, id).expect("a row");
            (row.last_activity, row.tag, row.archived)
        };
        assert_eq!(shown(&changed), (seen, Some("fix-auth".into()), false));
        assert_eq!(shown(&reverted), (seen, None, false));
        assert_eq!(
            shown(&created),
            (seen, None, false),
            "not dropped as unlisted"
        );

        cold.enumerate(|_| false).expect("enumerate");
        assert_eq!(shown(&changed), (seen, Some("fix-auth".into()), false));
        assert_eq!(shown(&reverted), (seen, None, true), "the rival's write");
    }

    /// Nothing is derived from the store for a live session: one without a
    /// row gets none, and one with a row keeps it.
    #[test]
    fn an_enumeration_leaves_a_live_sessions_row_alone() {
        let (_dir, store, cold) = fixture();
        let rowed = stored(&store);
        let fresh = stored(&store);
        let seen = modified(&store, &rowed) - chrono::Duration::seconds(90);
        cold.note_released(&released(&store, &rowed, seen));
        store.write_tag(&rowed, Some("fix-auth")).expect("label");

        cold.enumerate(|_| true).expect("enumerate");
        let listed = row(&cold, &rowed).expect("the row it had");
        assert_eq!((listed.last_activity, listed.tag), (seen, None));
        assert!(row(&cold, &fresh).is_none());
    }

    /// A store that cannot be read fails the enumeration and leaves the
    /// rows as they stood.
    #[test]
    fn a_failed_read_leaves_the_rows_standing() {
        let (_dir, store, cold) = fixture();
        let id = stored(&store);
        cold.enumerate(|_| false).expect("enumerate");

        let database = store.sqlite_path();
        let aside = database.with_extension("aside");
        std::fs::rename(&database, &aside).expect("move the database aside");
        std::fs::create_dir(&database).expect("a directory in its place");
        assert!(cold.enumerate(|_| false).is_err());
        assert!(row(&cold, &id).is_some());
    }

    /// The lock sweep finds a rival's hold with one probe, and reads a lock
    /// nobody holds as free without probing it. A session this host holds is
    /// never asked about.
    #[test]
    fn a_sweep_finds_a_rivals_hold_and_probes_nothing_else() {
        let (_dir, store, cold) = fixture();
        let held = stored(&store);
        let free = stored(&store);
        let rival = SessionLock::try_acquire(&store, &held, "rival")
            .expect("take the lock")
            .expect("nobody holds it");

        cold.enumerate(|_| false).expect("enumerate");
        assert!(row(&cold, &held).expect("a row").locked);
        assert!(!row(&cold, &free).expect("a row").locked);
        assert_eq!(cold.locked(), vec![held.clone()]);
        assert_eq!(cold.lock_probes(), 1, "only the lock with a holder record");
        assert_eq!(cold.lock_directory_reads(), 1);

        cold.enumerate(|id| id == held).expect("enumerate");
        assert_eq!(cold.lock_probes(), 1, "its own lock is not probed");

        drop(rival);
        cold.enumerate(|_| false).expect("enumerate");
        assert!(!row(&cold, &held).expect("a row").locked);
        assert_eq!(cold.lock_probes(), 1, "a released lock carries no record");
    }

    /// An acquire's answer that lands while a sweep reads the locks outranks
    /// what the sweep found, also when it repeats the bit the sweep started
    /// from.
    #[test]
    fn a_sweep_does_not_override_a_newer_lock_publication() {
        let (_dir, store, cold) = fixture();
        let id = stored(&store);
        for locked in [true, false] {
            cold.note_locked(&id, locked);
            let before = Arc::clone(&cold.cache().lock_publication);
            cold.note_locked(&id, !locked);
            cold.note_locked(&id, locked);
            cold.record_locked(&[(id.clone(), !locked)], &before);
            assert_eq!(cold.locked().contains(&id), locked);
        }
        let before = Arc::clone(&cold.cache().lock_publication);
        cold.record_locked(&[(id.clone(), true)], &before);
        assert!(
            cold.locked().contains(&id),
            "an undisturbed sweep publishes"
        );
    }
}
