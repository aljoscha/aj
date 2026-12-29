//! Advisory single-writer locks for user threads.
//!
//! A draft claims a session ID by creating its lock file. The original
//! user thread keeps that lock after its first commit, without a gap.
//! Forks use their own IDs. Operations on an entire session take the locks
//! of all its surviving user threads, not a separate session lock.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};

use crate::log::SessionError;
use crate::persistence::ProjectSessions;

/// The extension of a session's lock file.
const LOCK_FILE: &str = "lock";

/// Exclusive ownership of a thread or every current thread in a session.
/// Each file is released on drop or process death. Never unlink the files:
/// a fresh file would allow a second lock on the same thread.
pub struct SessionLock {
    _held: Vec<WriterLock>,
}

struct WriterLock {
    flock: Flock<File>,
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        // Clear the holder record before the lock goes, while we still hold it.
        // A record that outlived its holder would name a process that has since
        // exited, or worse a live one that inherited its pid, so what a refusal
        // reports would be a guess dressed up as a fact. Surviving a clean
        // release is the one thing the record must not do: a crash leaves one
        // behind, and a crash also releases the lock, so nobody is refused and
        // nobody reads it.
        let _ = self.flock.set_len(0);
    }
}

/// Who holds a session's lock, as its lock file records it.
///
/// Display data, for telling a user which process to go quit or detach. It is
/// written best-effort and read back best-effort, so a missing, empty or
/// unparsable record is not an error, it just means the holder cannot be
/// named. Never branch on it: the lock itself is the only authority on
/// whether a session is held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockHolder {
    pub pid: u32,
    /// The store-level id of the host that took the lock, which is what
    /// distinguishes two hosts over one store.
    pub host_id: String,
}

impl fmt::Display for LockHolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pid {} of host {}", self.pid, self.host_id)
    }
}

fn keys(store: &ProjectSessions, id: &str) -> Result<Vec<String>, SessionError> {
    if !crate::id::is_valid_session_id(id) {
        return Err(SessionError::InvalidSessionId(id.into()));
    }
    if let Some(uuid) = crate::sqlite::canonical_uuid(id)
        && let Some(reader) = store.sqlite_reader()?
    {
        let ids = reader.writer_lock_ids(uuid)?;
        if !ids.is_empty() {
            return Ok(ids);
        }
    }
    // Before the first durable action there is no thread row. Explicit
    // legacy migrations likewise have only a file name to lock.
    Ok(vec![id.to_owned()])
}

impl SessionLock {
    /// A user thread ID selects just that writer. A session ID selects its
    /// entire current set of writers. Refusal releases every partial claim.
    /// New forks need no permission from existing writers, so an operation
    /// deleting a session must also check membership at commit.
    pub fn try_acquire(
        persistence: &ProjectSessions,
        id: &str,
        host_id: &str,
    ) -> Result<Option<Self>, SessionError> {
        let ids = keys(persistence, id)?;
        let mut held = Vec::with_capacity(ids.len());
        for key in &ids {
            let Some(lock) = WriterLock::acquire(persistence, key, host_id)? else {
                return Ok(None);
            };
            held.push(lock);
        }
        // A fork or reimport can change the set as we take the locks.
        if keys(persistence, id)? != ids {
            return Ok(None);
        }
        Ok(Some(Self { _held: held }))
    }

    /// Best-effort identification after a refusal. A whole-session claim
    /// may have been blocked by any sibling. Ignore old crash records from
    /// free files when searching for the current holder.
    pub fn holder(persistence: &ProjectSessions, id: &str) -> Option<LockHolder> {
        keys(persistence, id).ok()?.into_iter().find_map(|key| {
            if WriterLock::is_held(persistence, &key).ok()? {
                WriterLock::holder(persistence, &key)
            } else {
                None
            }
        })
    }

    /// Probe a thread, or ask whether any thread in a session has a writer.
    pub fn is_held(persistence: &ProjectSessions, id: &str) -> Result<bool, SessionError> {
        for key in keys(persistence, id)? {
            if WriterLock::is_held(persistence, &key)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl WriterLock {
    fn acquire(
        persistence: &ProjectSessions,
        session_id: &str,
        host_id: &str,
    ) -> Result<Option<Self>, SessionError> {
        let path = lock_path(persistence.sessions_dir(), session_id)
            .ok_or_else(|| SessionError::InvalidSessionId(session_id.to_string()))?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        // `create` rather than `create_new`: the file is already there
        // whenever `create` minted this id (see `claim_session_id`).
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(mut flock) => {
                // Only now, with the lock won: writing before would clobber
                // the record of whoever actually holds it.
                if let Err(err) = record_holder(&mut flock, host_id) {
                    tracing::debug!("could not record the holder of {}: {err}", path.display());
                }
                Ok(Some(Self { flock }))
            }
            // The documented non-blocking refusal, i.e. somebody else
            // holds it. Anything else is a real failure to report.
            Err((_, Errno::EWOULDBLOCK)) => Ok(None),
            Err((_, errno)) => Err(SessionError::Io(errno.into())),
        }
    }

    fn holder(persistence: &ProjectSessions, session_id: &str) -> Option<LockHolder> {
        let path = lock_path(persistence.sessions_dir(), session_id)?;
        let recorded = fs::read_to_string(&path).ok()?;
        let (pid, host_id) = recorded.trim().split_once(char::is_whitespace)?;
        Some(LockHolder {
            pid: pid.parse().ok()?,
            host_id: host_id.trim().to_string(),
        })
    }

    /// Whether some writer holds `session_id`'s lock right now.
    ///
    /// A shared non-blocking probe, released before this returns. It is never
    /// the acquire path: it creates no file and writes nothing, so it stamps no
    /// holder record and cannot claim an unminted id. A session with no lock
    /// file reads free, which is the only thing the absence can mean.
    ///
    /// Two costs the caller accepts by asking at all. A shared lock conflicts
    /// with an exclusive one, so for the instant this holds a free lock it can
    /// refuse one racing acquire. And `flock` locks belong to the open file
    /// description rather than the process, so this reads a lock the calling
    /// process itself holds as held, exactly as a rival's: a caller that wants
    /// "held by somebody else" must exclude its own holdings before asking.
    fn is_held(persistence: &ProjectSessions, session_id: &str) -> Result<bool, SessionError> {
        let path = lock_path(persistence.sessions_dir(), session_id)
            .ok_or_else(|| SessionError::InvalidSessionId(session_id.to_string()))?;
        let file = match OpenOptions::new().read(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        match Flock::lock(file, FlockArg::LockSharedNonblock) {
            // Won it, so nobody held it exclusively. Dropping the flock here
            // is what keeps the window this opens down to the probe itself.
            Ok(_) => Ok(false),
            Err((_, Errno::EWOULDBLOCK)) => Ok(true),
            Err((_, errno)) => Err(SessionError::Io(errno.into())),
        }
    }
}

/// Stamp `pid host_id` onto a lock file we just won, replacing whatever the
/// previous holder left there.
fn record_holder(flock: &mut Flock<File>, host_id: &str) -> std::io::Result<()> {
    // Truncate rather than overwrite in place: the previous holder's record
    // can be longer than ours, and a partial overwrite would leave a hybrid
    // of two records behind.
    flock.set_len(0)?;
    // One write, because the reader takes no lock: a formatted write would land
    // in a syscall per fragment, and a read between two of them would see a pid
    // with no host id after it.
    flock.write_all(format!("{} {host_id}\n", std::process::id()).as_bytes())?;
    flock.flush()
}

/// Claim `session_id` by creating its lock file, failing with
/// [`std::io::ErrorKind::AlreadyExists`] when the id is taken.
///
/// This is the atomic reservation `SessionLog::create` mints ids
/// with. The claim is deliberately not held open: it reserves the id, and
/// [`SessionLock::try_acquire`] later locks the same file for as long as
/// the session is live.
pub(crate) fn claim_session_id(sessions_dir: &Path, session_id: &str) -> std::io::Result<()> {
    let path = lock_path(sessions_dir, session_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{session_id:?} is not a session id"),
        )
    })?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map(|_| ())
}

/// The lock file backing `session_id`, in a `locks/` subdirectory of the
/// sessions store, or `None` for an id the store's grammar rejects.
///
/// The grammar check sits here rather than at the callers because this is
/// where an id becomes a path, and taking a lock creates directories: an id
/// carrying `..` would make them outside the store (see [`crate::id`]).
pub(crate) fn lock_path(sessions_dir: &Path, session_id: &str) -> Option<PathBuf> {
    crate::id::is_valid_session_id(session_id)
        .then(|| locks_dir(sessions_dir).join(format!("{session_id}.{LOCK_FILE}")))
}

/// The directory holding the store's session locks.
fn locks_dir(sessions_dir: &Path) -> PathBuf {
    sessions_dir.join("locks")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Acquire for a fixed host id, since these tests do not care which.
    fn acquire(
        persistence: &ProjectSessions,
        session_id: &str,
    ) -> Result<Option<SessionLock>, SessionError> {
        SessionLock::try_acquire(persistence, session_id, "host-under-test")
    }

    #[test]
    fn an_id_the_grammar_rejects_creates_nothing() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        for id in ["../../escaped", "..", "", "with space"] {
            let err = acquire(&persistence, id)
                .err()
                .unwrap_or_else(|| panic!("{id:?} took a lock"));
            assert!(
                matches!(&err, SessionError::InvalidSessionId(named) if named == id),
                "{id:?}: {err}",
            );
            assert!(SessionLock::holder(&persistence, id).is_none());
        }
        // Taking a lock creates the `locks/` directory it lives in, so a
        // refused acquire is only safe if it creates nothing at all.
        assert!(
            !dir.path().join("sessions").exists(),
            "a refused acquire made a directory",
        );
        assert!(
            !dir.path().join("locks").exists() && !dir.path().join("../locks").exists(),
            "a refused acquire escaped the store",
        );
    }

    #[test]
    fn a_held_lock_refuses_a_second_acquire_until_it_is_dropped() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        let held = acquire(&persistence, "s-1")
            .expect("acquire")
            .expect("nobody holds it yet");
        assert!(
            lock_path(persistence.sessions_dir(), "s-1")
                .expect("a well-formed id")
                .exists(),
            "the lock file lives in the sessions store's locks/ subdirectory"
        );

        // NOTE: `flock` locks belong to the open file description, not to
        // the process, so this second acquire on a fresh descriptor
        // conflicts on Linux exactly as another process would. That is
        // what makes an in-process assertion an honest test of the
        // cross-process behaviour we are after.
        assert!(
            acquire(&persistence, "s-1")
                .expect("try_acquire is not an error while held")
                .is_none(),
            "a second acquire must refuse while the first is held"
        );

        // A different session is a different lock file, so it is free.
        let other = acquire(&persistence, "s-2")
            .expect("acquire")
            .expect("a different session does not conflict");

        drop(held);
        let reacquired = acquire(&persistence, "s-1")
            .expect("acquire")
            .expect("the lock is free again once released");
        drop(reacquired);
        drop(other);
    }

    /// A claim reserves the id and still composes with the lock: the
    /// claim file is what `try_acquire` opens.
    #[test]
    fn a_claimed_id_is_refused_once_and_still_lockable() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        claim_session_id(persistence.sessions_dir(), "s-1").expect("first claim wins");
        let err = claim_session_id(persistence.sessions_dir(), "s-1")
            .expect_err("a second claim of the same id must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        let held = acquire(&persistence, "s-1")
            .expect("acquire over an existing claim")
            .expect("a claim does not hold the lock");
        drop(held);
    }

    /// The refused side learns who to go quit: the holder's record is readable
    /// while the lock is held, and the lock file it lives in outlives the
    /// release (nothing removes one), so a caller only asks after a refusal of
    /// its own.
    #[test]
    fn a_taken_lock_records_a_holder_the_refused_side_can_read() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        assert_eq!(
            SessionLock::holder(&persistence, "s-1"),
            None,
            "a session nobody ever locked names nobody"
        );

        let held = SessionLock::try_acquire(&persistence, "s-1", "host-a")
            .expect("acquire")
            .expect("nobody holds it yet");
        assert!(acquire(&persistence, "s-1").expect("try_acquire").is_none());
        let holder = SessionLock::holder(&persistence, "s-1").expect("a recorded holder");
        assert_eq!(
            holder,
            LockHolder {
                pid: std::process::id(),
                host_id: "host-a".to_string(),
            },
        );
        assert_eq!(
            holder.to_string(),
            format!("pid {} of host host-a", std::process::id())
        );
        drop(held);

        // The next holder replaces the record rather than appending to it.
        let held = SessionLock::try_acquire(&persistence, "s-1", "b")
            .expect("acquire")
            .expect("free again");
        assert_eq!(
            SessionLock::holder(&persistence, "s-1")
                .expect("a recorded holder")
                .host_id,
            "b",
        );
        drop(held);
    }

    /// A lock file an older build left behind carries no record. It still
    /// locks, and the holder read reports nothing rather than failing.
    #[test]
    fn a_legacy_lock_file_names_nobody() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let path = lock_path(persistence.sessions_dir(), "s-1").expect("a well-formed id");
        fs::create_dir_all(path.parent().expect("a locks dir")).expect("mkdir");

        for content in ["", "  \n", "not-a-pid host", "12345", "\0\0"] {
            fs::write(&path, content).expect("write a legacy lock file");
            assert_eq!(
                SessionLock::holder(&persistence, "s-1"),
                None,
                "{content:?} names nobody legible"
            );
            let held = acquire(&persistence, "s-1")
                .expect("acquire over a legacy lock file")
                .expect("an unheld legacy lock file is lockable");
            drop(held);
        }
    }

    /// Releasing clears the record, so a record that is there belongs to a
    /// holder that has the lock now. One that outlived its holder would point
    /// a refused user at a process that has already exited, or at a live one
    /// that inherited its pid.
    #[test]
    fn releasing_a_lock_clears_its_holder_record() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        let held = SessionLock::try_acquire(&persistence, "s-1", "host-a")
            .expect("acquire")
            .expect("nobody holds it yet");
        // Recording the holder is best-effort. If it silently did nothing, the
        // read below would answer `None` for the wrong reason and this test
        // would measure nothing.
        assert_eq!(
            SessionLock::holder(&persistence, "s-1")
                .expect("the fixture must record a holder")
                .host_id,
            "host-a",
        );

        drop(held);

        assert_eq!(
            SessionLock::holder(&persistence, "s-1"),
            None,
            "the release left a record behind, which would name a dead holder",
        );
    }

    /// A crash releases the lock and leaves the dead holder's record behind,
    /// so the next holder has to replace it whole. Its own record is shorter
    /// whenever the dead host's id was longer, and a write that did not
    /// truncate first would leave the tail of the old one attached.
    #[test]
    fn a_record_a_crash_left_behind_is_replaced_whole() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let path = lock_path(persistence.sessions_dir(), "s-1").expect("a well-formed id");
        fs::create_dir_all(path.parent().expect("a locks dir")).expect("mkdir");

        let stale = format!("{} a-host-whose-id-is-long\n", std::process::id());
        let ours = format!("{} b\n", std::process::id());
        assert!(
            stale.len() > ours.len(),
            "the stale record is {} bytes and ours is {}: it has to be the longer \
             one, or an overwrite that never truncated would leave no tail behind \
             and this test measures nothing",
            stale.len(),
            ours.len(),
        );
        fs::write(&path, &stale).expect("a record a crash left behind");

        let held = SessionLock::try_acquire(&persistence, "s-1", "b")
            .expect("acquire")
            .expect("a crash releases the lock, so it is free");

        assert_eq!(
            SessionLock::holder(&persistence, "s-1"),
            Some(LockHolder {
                pid: std::process::id(),
                host_id: "b".to_string(),
            }),
            "the new record is a hybrid of two holders",
        );
        drop(held);
    }

    /// The probe answers the question the holder record cannot: who has the
    /// lock right now. A record is a hint left by a writer, the flock is the
    /// fact, and only the second one moves when a rival lets go.
    #[test]
    fn a_probe_reads_a_hold_and_its_release() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        let held = acquire(&persistence, "s-1")
            .expect("acquire")
            .expect("nobody holds it yet");
        assert!(
            SessionLock::is_held(&persistence, "s-1").expect("probe"),
            "a lock somebody holds reads held",
        );

        drop(held);
        assert!(
            !SessionLock::is_held(&persistence, "s-1").expect("probe"),
            "a released lock reads free, which is the transition the bit exists for",
        );
    }

    /// The probe must not create the file it asks about. A lock file is also
    /// the claim that reserves a session id ([`claim_session_id`]), so a probe
    /// that created one would mint an id nobody asked for and make the real
    /// creation of that id fail forever.
    #[test]
    fn a_probe_creates_no_lock_file() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        // The store any real host has: a `locks/` directory, because some
        // other session has been locked in it. Probing a store without one
        // proves nothing, a creating probe fails on the missing parent.
        drop(
            acquire(&persistence, "s-other")
                .expect("acquire")
                .expect("nobody holds it yet"),
        );
        let locks = locks_dir(persistence.sessions_dir());
        assert!(
            locks.is_dir(),
            "the fixture must have a locks directory, or a creating probe fails \
             on the missing parent and this test measures nothing",
        );

        let path = lock_path(persistence.sessions_dir(), "s-1").expect("a well-formed id");
        assert!(
            !SessionLock::is_held(&persistence, "s-1").expect("probe"),
            "a session with no lock file cannot be held by anybody",
        );
        assert!(!path.exists(), "the probe created the lock file");
        // The harm the file would do, at the boundary where it lands: the id
        // is still there to be claimed.
        claim_session_id(persistence.sessions_dir(), "s-1")
            .expect("the probe left the id claimable");
    }

    /// A store nobody has locked has no lock directory, and a probe against it
    /// answers rather than failing on the absence.
    #[test]
    fn a_probe_of_a_store_with_no_locks_reads_free() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        assert!(!SessionLock::is_held(&persistence, "s-1").expect("probe"));
        assert!(
            !locks_dir(persistence.sessions_dir()).exists(),
            "the probe created the locks directory",
        );
    }

    /// The probe is not the acquire path, so it stamps no holder record. One
    /// that a crash left behind is evidence about that crash, and a probe that
    /// truncated or rewrote it would destroy the only name a later refusal has
    /// to report.
    #[test]
    fn a_probe_leaves_the_holder_record_alone() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let path = lock_path(persistence.sessions_dir(), "s-1").expect("a well-formed id");
        fs::create_dir_all(path.parent().expect("a locks dir")).expect("mkdir");
        let stale = format!("{} a-crashed-host\n", std::process::id());
        fs::write(&path, &stale).expect("a record a crash left behind");

        assert!(
            !SessionLock::is_held(&persistence, "s-1").expect("probe"),
            "a crash frees the lock however loud the record it left",
        );

        assert_eq!(
            fs::read_to_string(&path).expect("read the lock file"),
            stale,
            "the probe rewrote the record",
        );
    }

    /// The probe takes a shared lock to ask, so it has to give it back before
    /// returning. One that leaked would leave the session unacquirable for the
    /// life of the host that asked.
    #[test]
    fn a_probe_releases_what_it_took() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let claimed = acquire(&persistence, "s-1")
            .expect("acquire")
            .expect("nobody holds it yet");
        drop(claimed);

        for _ in 0..3 {
            assert!(!SessionLock::is_held(&persistence, "s-1").expect("probe"));
        }

        acquire(&persistence, "s-1")
            .expect("acquire")
            .expect("the probes released what they took");
    }

    /// The probe takes a *shared* lock, so two hosts sweeping one store do not
    /// read each other's asking as a hold. An exclusive probe would pass every
    /// other test here and report a free lock as held whenever another prober
    /// happened to be inside its own probe.
    #[test]
    fn a_probe_does_not_collide_with_another_probe() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let claimed = acquire(&persistence, "s-1")
            .expect("acquire")
            .expect("nobody holds it yet");
        drop(claimed);

        // Another prober, caught mid-probe: a shared lock on the same file,
        // held across the probe below.
        let path = lock_path(persistence.sessions_dir(), "s-1").expect("a well-formed id");
        let peer = OpenOptions::new().read(true).open(&path).expect("open");
        let peer = Flock::lock(peer, FlockArg::LockSharedNonblock)
            .map_err(|(_, errno)| errno)
            .expect("a free lock takes a shared probe");

        assert!(
            !SessionLock::is_held(&persistence, "s-1").expect("probe"),
            "a lock nobody holds read as held because another prober was asking",
        );

        drop(peer);
    }

    #[test]
    fn a_probe_refuses_an_id_the_grammar_rejects() {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));

        for id in ["../../escaped", "..", "", "with space"] {
            let err = SessionLock::is_held(&persistence, id)
                .err()
                .unwrap_or_else(|| panic!("{id:?} was probed"));
            assert!(
                matches!(&err, SessionError::InvalidSessionId(named) if named == id),
                "{id:?}: {err}",
            );
        }
        assert!(
            !dir.path().join("sessions").exists(),
            "a refused probe made a directory",
        );
    }
}
