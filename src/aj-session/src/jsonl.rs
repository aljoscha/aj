//! JSONL as the format a session is exported to and imported from.
//!
//! Current exports are self-contained, versioned history files. Legacy files
//! contain plain entries and optional annotation sidecars ([`Directory`]).
//!
//! This module reads and writes the format and knows nothing of where
//! sessions are kept. `aj export-session` and `aj import-session` end here.
//! Session files that were never imported and still sit in a project's
//! sessions directory are [`crate::legacy`]'s.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::log::{validate_recorded_session_env, validate_recorded_system_prompt};
use crate::sqlite::{SessionAnnotations, SqliteStore};
use crate::{EntryId, LogEntry, LogEntryKind, ProjectSessions, SessionError, ThreadKind};

/// Thread IDs are file-local names. Array order is creation order.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportThread {
    pub id: i64,
    pub kind: String,
    pub agent: Option<usize>,
    pub parent: Option<(i64, u64)>,
    pub tag: Option<String>,
    pub archived: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_only: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Header {
    pub format: String,
    pub version: u32,
    pub entry_count: usize,
    pub annotations: SessionAnnotations,
    pub threads: Vec<ExportThread>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnedEntry {
    pub thread: i64,
    pub entry: LogEntry,
}

pub(crate) struct Interchange {
    pub header: Header,
    pub entries: Vec<OwnedEntry>,
}

impl Interchange {
    /// Keep ordinary exports readable by version 1 readers. They must refuse
    /// an export with retained ancestry rather than restore deleted branches.
    pub(crate) fn version(threads: &[ExportThread]) -> u32 {
        if threads.iter().any(|thread| thread.history_only) {
            2
        } else {
            1
        }
    }

    /// Older exports carried a separate session tag. Its visible name takes
    /// precedence over a hidden original-thread tag, as in the database upgrade.
    fn normalize_tags(&mut self) {
        if let Some(session_tag) = self.header.annotations.tag.take() {
            let original = self
                .header
                .threads
                .iter()
                .position(|thread| thread.kind == "main" && !thread.history_only)
                .expect("validated Main thread");
            self.header.threads[original].tag = Some(session_tag);
        }
    }

    pub(crate) fn validate(&self) -> Result<(), SessionError> {
        let bad = |message: &str| SessionError::Corrupt(message.into());
        if self.header.format != "aj-session"
            || self.header.version != Self::version(&self.header.threads)
        {
            return Err(bad("unsupported session interchange format/version"));
        }
        if self.entries.len() != self.header.entry_count {
            return Err(bad("incomplete session interchange history"));
        }
        crate::sqlite::validate_tag(self.header.annotations.tag.as_deref())?;
        let mut threads = HashMap::new();
        for (index, thread) in self.header.threads.iter().enumerate() {
            crate::sqlite::validate_tag(thread.tag.as_deref())?;
            if thread.id <= 0
                || threads.contains_key(&thread.id)
                || (thread.history_only && thread.kind != "main")
                || !matches!(
                    (thread.kind.as_str(), thread.agent),
                    ("main", None) | ("sub", Some(_))
                )
                || (index == 0 && thread.parent.is_some())
                || (index > 0 && thread.parent.is_none())
            {
                return Err(bad("invalid thread identity or kind"));
            }
            if let Some((parent, at)) = thread.parent {
                if !threads.contains_key(&parent)
                    || at == 0
                    || self
                        .entries
                        .get(
                            usize::try_from(at - 1)
                                .map_err(|_| bad("ancestry position out of range"))?,
                        )
                        .is_none_or(|e| e.thread != parent)
                {
                    return Err(bad("invalid thread ancestry"));
                }
            }
            threads.insert(thread.id, thread);
        }
        if threads.is_empty() {
            return Err(bad("session has no root thread"));
        }
        if !self
            .header
            .threads
            .iter()
            .any(|thread| thread.kind == "main" && !thread.history_only)
        {
            return Err(bad("session history has no Main thread"));
        }
        // Parents always precede children. Every retained Main must still be
        // needed by a selectable branch, possibly through another ancestor.
        let mut ancestors = HashSet::new();
        for thread in self.header.threads.iter().rev() {
            let inherited = ancestors.contains(&thread.id);
            if thread.history_only && !inherited {
                return Err(bad("history-only thread has no surviving branch"));
            }
            if (thread.kind == "main" || inherited)
                && let Some((parent, _)) = thread.parent
            {
                ancestors.insert(parent);
            }
        }
        let mut order = Vec::new();
        let mut entries = HashMap::new();
        let mut tips = HashMap::new();
        for (index, owned) in self.entries.iter().enumerate() {
            let entry = &owned.entry;
            let thread = threads
                .get(&owned.thread)
                .ok_or_else(|| bad("unknown entry owner"))?;
            let kind = match entry.thread {
                ThreadKind::Sub => "sub",
                _ => "main",
            };
            // Legacy import permits a sub-agent root. Meta entries still live
            // beside that root, independently of its agent identity.
            let wrong_owner = if entry.thread == ThreadKind::Meta {
                thread.parent.is_some() || entry.agent_id.is_some()
            } else {
                kind != thread.kind || entry.agent_id != thread.agent
            };
            if wrong_owner || entry.id.is_empty() || entries.contains_key(&entry.id) {
                return Err(bad("invalid entry identity or owner/kind agreement"));
            }
            let inherited = thread.parent.map(|(_, at)| at);
            let previous = tips.get(&owned.thread).copied().or(inherited);
            if let Some(at) = previous {
                if at > u64::try_from(index).expect("entry count fits u64") {
                    return Err(bad("entry precedes its ancestry"));
                }
            }
            if entry.thread != ThreadKind::Meta {
                let expected = previous.map(|at| {
                    &self.entries[usize::try_from(at - 1).expect("validated position")]
                        .entry
                        .id
                });
                if entry.parent_id.as_ref() != expected {
                    return Err(bad("entry does not continue its owner thread"));
                }
            } else if let Some(parent) = &entry.parent_id {
                if !entries.contains_key(parent) {
                    return Err(bad("invalid meta entry parent"));
                }
            }
            if crate::threads::ends_thread(
                entry.thread,
                u64::try_from(index).expect("entry count fits u64") + 1,
            ) {
                tips.insert(
                    owned.thread,
                    u64::try_from(index).expect("entry count fits u64") + 1,
                );
            }
            order.push(entry.id.clone());
            entries.insert(entry.id.clone(), entry.clone());
        }
        validate_recorded_system_prompt(&order, &entries)?;
        validate_recorded_session_env(&order, &entries)?;
        Ok(())
    }
}

/// Recognize a header before parsing entries. A damaged or unsupported header
/// must never be treated as legacy history and reconstructed heuristically.
fn read_interchange(path: &Path) -> Result<Option<Interchange>, SessionError> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut first = Vec::new();
    loop {
        if reader.read_until(b'\n', &mut first)? == 0 {
            return Ok(None);
        }
        if !first.iter().all(u8::is_ascii_whitespace) {
            break;
        }
        first.clear();
    }
    let value: serde_json::Value = match serde_json::from_slice(&first) {
        Ok(value) => value,
        Err(error) => {
            // Identify a declared header even when its value is truncated.
            // Deserialize only its first key, without requiring a complete map.
            let key = first
                .trim_ascii_start()
                .strip_prefix(b"{")
                .and_then(|rest| {
                    <String as serde::Deserialize>::deserialize(
                        &mut serde_json::Deserializer::from_slice(rest),
                    )
                    .ok()
                });
            if key.as_deref().is_some_and(|key| {
                matches!(
                    key,
                    "format" | "version" | "entry_count" | "annotations" | "threads"
                )
            }) {
                return Err(error.into());
            }
            return Ok(None);
        }
    };
    if value.get("format").is_none() && value.get("version").is_none() {
        return Ok(None);
    }
    let header = serde_json::from_value(value)?;
    let mut entries = Vec::new();
    let mut line = String::from_utf8(first).expect("parsed JSON is UTF-8");
    loop {
        if !line.ends_with('\n') {
            return Err(SessionError::Corrupt(
                "unterminated interchange record".into(),
            ));
        }
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let mut owned: OwnedEntry = serde_json::from_str(&line)?;
        if let LogEntryKind::Message { message } = &mut owned.entry.entry {
            message.set_id(owned.entry.id.clone());
        }
        entries.push(owned);
    }
    let mut result = Interchange { header, entries };
    result.validate()?;
    result.normalize_tags();
    Ok(Some(result))
}

/// The extension of the sidecar holding a session's label.
pub(crate) const TAG_SIDECAR: &str = "tag";

/// The extension of the sidecar whose existence archives a session.
pub(crate) const ARCHIVED_SIDECAR: &str = "archived";

/// What importing a JSONL file did about an undelimited final line, which
/// is what an interrupted append left behind. The file itself is not
/// changed. [`crate::SessionLog::resume_reporting`] returns it for the
/// opening surface's recovery notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailRepair {
    /// The final entry was complete and valid but lacked its framing
    /// newline. It was imported.
    CompletedFraming,
    /// The final line was an incomplete entry prefix of `bytes` bytes. It
    /// was left out.
    RemovedIncompleteEntry { bytes: u64 },
}

/// A directory of session files with their sidecars.
#[derive(Clone, Copy)]
pub(crate) struct Directory<'a>(pub(crate) &'a Path);

impl Directory<'_> {
    pub(crate) fn session_path(&self, session_id: &str) -> PathBuf {
        self.0.join(format!("{session_id}.jsonl"))
    }

    /// The directory holding the sidecars, `meta/` beside the session files.
    ///
    /// One directory read finds every sidecar without a `stat` per session.
    pub(crate) fn meta_dir(&self) -> PathBuf {
        self.0.join("meta")
    }

    /// A session's sidecar path under `extension`, or `None` for an id the
    /// grammar rejects.
    ///
    /// An invalid id must not become a path (see [`crate::id`]), and these are
    /// write paths, so the check is not optional.
    fn sidecar_path(&self, session_id: &str, extension: &str) -> Option<PathBuf> {
        crate::id::is_valid_session_id(session_id)
            .then(|| self.meta_dir().join(format!("{session_id}.{extension}")))
    }

    /// The label the session's sidecar holds, `Ok(None)` when it has none.
    pub(crate) fn read_tag(&self, session_id: &str) -> Result<Option<String>, SessionError> {
        let Some(path) = self.sidecar_path(session_id, TAG_SIDECAR) else {
            return Ok(None);
        };
        match fs::read_to_string(&path) {
            Ok(contents) => Ok(crate::tag::tag_from_sidecar(&contents)),
            // No sidecar is the untagged case, not a failure.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Whether the session's archive marker exists.
    pub(crate) fn read_archived(&self, session_id: &str) -> Result<bool, SessionError> {
        let Some(path) = self.sidecar_path(session_id, ARCHIVED_SIDECAR) else {
            return Ok(false);
        };
        match fs::metadata(&path) {
            // A directory under the name is not a sidecar, which is the answer
            // an enumeration gives for it too.
            Ok(metadata) => Ok(metadata.is_file()),
            // No sidecar is the unarchived case, not a failure.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// The label and archive marker the session's sidecars hold.
    pub(crate) fn annotations(&self, session_id: &str) -> Result<SessionAnnotations, SessionError> {
        Ok(SessionAnnotations {
            tag: self.read_tag(session_id)?,
            archived: self.read_archived(session_id)?,
        })
    }

    /// A session's file and sidecars, read without changing them (see
    /// [`read`] for `tolerant`).
    pub(crate) fn source(&self, session_id: &str, tolerant: bool) -> Result<Source, SessionError> {
        if !crate::id::is_valid_session_id(session_id) {
            return Err(SessionError::InvalidSessionId(session_id.to_string()));
        }
        let path = self.session_path(session_id);
        let interchange = read_interchange(&path)?;
        let (entries, tail_repair) = if let Some(data) = &interchange {
            (data.entries.iter().map(|e| e.entry.clone()).collect(), None)
        } else {
            read(&path, tolerant)?
        };
        Ok(Source {
            entries,
            modified: fs::metadata(&path)?.modified()?.into(),
            annotations: match &interchange {
                Some(data) => data.header.annotations.clone(),
                None => self.annotations(session_id)?,
            },
            interchange,
            tail_repair,
        })
    }
}

/// One session as its file and sidecars hold it.
pub(crate) struct Source {
    interchange: Option<Interchange>,
    pub(crate) entries: Vec<LogEntry>,
    modified: DateTime<Utc>,
    pub(crate) annotations: SessionAnnotations,
    pub(crate) tail_repair: Option<TailRepair>,
}

impl Source {
    /// A legacy empty file is a draft. An explicit thread structure is stored
    /// history even when pending omission left it with no entries.
    pub(crate) fn is_empty_draft(&self) -> bool {
        self.entries.is_empty() && self.interchange.is_none()
    }

    pub(crate) fn import_into(
        &self,
        store: &mut SqliteStore,
        id: &str,
    ) -> Result<(), SessionError> {
        if let Some(data) = &self.interchange {
            store.import_interchange(id, data, self.modified)?;
            Ok(())
        } else {
            import_entries(store, id, &self.entries, self.modified, &self.annotations)
        }
    }

    /// Store the session as `id` in `store`'s database, in one transaction.
    pub(crate) fn import(&self, store: &ProjectSessions, id: &str) -> Result<(), SessionError> {
        self.import_into(&mut store.sqlite_writer()?, id)
    }

    pub(crate) fn nonempty(self) -> Result<Self, SessionError> {
        if self.is_empty_draft() {
            return Err(SessionError::MigrationConflict(
                "the source has no entries".into(),
            ));
        }
        Ok(self)
    }
}

/// Store legacy `entries` as session `id` in one transaction. A legacy file names no
/// threads, so the store files each entry by its parent link (see
/// [`SqliteStore::import_session`]). Nothing else is filed that way.
pub(crate) fn import_entries(
    store: &mut SqliteStore,
    id: &str,
    entries: &[LogEntry],
    modified: DateTime<Utc>,
    annotations: &SessionAnnotations,
) -> Result<(), SessionError> {
    let entries: Vec<&LogEntry> = entries.iter().collect();
    store.import_session(id, &entries, modified, annotations)?;
    Ok(())
}

impl ProjectSessions {
    /// Write a self-contained versioned history file, refusing an existing file.
    /// Pending inputs, notifications, execution state and task files are omitted.
    pub fn export_jsonl(
        &self,
        session_id: &str,
        directory: &Path,
    ) -> Result<PathBuf, SessionError> {
        use std::io::Write;
        let data = if self.in_database(session_id)? {
            self.sqlite_reader()?
                .expect("stored session")
                .export_interchange(session_id)?
        } else {
            let source = Directory(self.sessions_dir()).source(session_id, false)?;
            let scratch = tempfile::tempdir()?;
            let mut store =
                SqliteStore::open_project(&scratch.path().join("session.sqlite3"), "export")?;
            source.import_into(&mut store, session_id)?;
            store.export_interchange(session_id)?
        };
        data.validate()?;
        fs::create_dir_all(directory)?;
        let target = Directory(directory);
        let path = target.session_path(session_id);
        let mut file = std::io::BufWriter::new(File::create_new(&path)?);
        let write = (|| -> Result<(), SessionError> {
            serde_json::to_writer(&mut file, &data.header)?;
            file.write_all(b"\n")?;
            for entry in &data.entries {
                serde_json::to_writer(&mut file, entry)?;
                file.write_all(b"\n")?;
            }
            Ok(file.into_inner().map_err(|e| e.into_error())?.sync_all()?)
        })();
        if write.is_err() {
            // A partial file would block a retry and could be imported.
            let _ = fs::remove_file(&path);
        }
        write?;
        Ok(path)
    }

    /// Import a versioned history file or legacy JSONL with `meta/` sidecars into
    /// this project's SQLite store under the file's session ID. The file is
    /// left untouched. An ID this project already uses is refused. Rename the
    /// file to import a copy.
    pub fn import_jsonl(&self, file: &Path) -> Result<String, SessionError> {
        let id = file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|_| file.extension().is_some_and(|e| e == "jsonl"))
            .ok_or_else(|| SessionError::InvalidSessionId(file.display().to_string()))?;
        let directory = file.parent().unwrap_or_else(|| Path::new("."));
        let source = Directory(directory).source(id, false)?.nonempty()?;
        if self.in_database(id)? || crate::legacy::holds(self, id).unwrap_or(false) {
            return Err(SessionError::MigrationConflict(format!(
                "this project already has a session {id}"
            )));
        }
        source.import(self, id)?;
        Ok(id.to_owned())
    }
}

/// Every entry of the JSONL session file at `path` in append order, read
/// strictly: an interrupted final line and a duplicated entry id are
/// refused. For a tool that works on session files. A stored session is
/// read with [`ProjectSessions::read_entries`].
pub fn read_jsonl(path: &Path) -> Result<Vec<LogEntry>, SessionError> {
    if let Some(data) = read_interchange(path)? {
        Ok(data.entries.into_iter().map(|e| e.entry).collect())
    } else {
        Ok(read(path, false)?.0)
    }
}

/// Read a session's JSONL file in append order. Writes nothing.
///
/// Every delimited line must be a valid entry, otherwise the file is
/// [`SessionError::Corrupt`]. The final line may lack its newline,
/// which is what an interrupted append left behind. A `tolerant` read
/// adopts such a line when it is a complete entry, drops it when it is
/// an incomplete JSON prefix, and reports which. It also keeps the first
/// occurrence of a duplicated entry id. A strict read refuses both. An
/// undelimited final line that is neither shape, such as a complete
/// value that is not an entry, is [`SessionError::UnsafeTail`].
pub(crate) fn read(
    path: &Path,
    tolerant: bool,
) -> Result<(Vec<LogEntry>, Option<TailRepair>), SessionError> {
    let file = File::open(&path)?;
    // The captured length defines this resume's boundary. Appends after this
    // snapshot belong to a later resume.
    let snapshot_len = file.metadata()?.len();
    let mut reader = BufReader::new(file.take(snapshot_len));
    let mut physical_line_number = 0_u64;
    let mut corruption = None;

    let mut entries: HashMap<EntryId, LogEntry> = HashMap::new();
    let mut order: Vec<EntryId> = Vec::new();

    // A duplicated line (a hand-edited log, or one line written
    // twice) would otherwise give one entry two positions and
    // project its message twice. `append` rejects a duplicate id
    // loudly. A tolerant read keeps the first ordinary occurrence and
    // carries on, since the rest of the file is still usable. Creation
    // identity is stricter: coalescing a reused root or legacy Meta EnvChange id
    // could erase the physical identity entry before its layout is
    // validated, so any duplicate involving either is corruption.
    let adopt = |order: &mut Vec<EntryId>,
                 entries: &mut HashMap<EntryId, LogEntry>,
                 entry: LogEntry,
                 line_number: u64|
     -> Result<(), SessionError> {
        if let Some(existing) = entries.get(&entry.id) {
            if !tolerant {
                return Err(SessionError::Corrupt(format!(
                    "{}:line {line_number}: duplicate entry id {}",
                    path.display(),
                    entry.id,
                )));
            }
            let protected = |entry: &LogEntry| {
                matches!(entry.entry, LogEntryKind::SystemPrompt { .. })
                    || (entry.thread == ThreadKind::Meta
                        && matches!(entry.entry, LogEntryKind::EnvChange { .. }))
            };
            let is_creation_identity =
                order.first() == Some(&entry.id) || protected(existing) || protected(&entry);
            if is_creation_identity {
                return Err(SessionError::Corrupt(format!(
                    "{}:line {line_number}: duplicate creation identity entry id {}",
                    path.display(),
                    entry.id,
                )));
            }
            tracing::warn!(
                "duplicate entry id {} in {}: keeping the first occurrence",
                entry.id,
                path.display()
            );
            return Ok(());
        }
        order.push(entry.id.clone());
        entries.insert(entry.id.clone(), entry);
        Ok(())
    };

    // Decode one delimited physical line: blank lines are tolerated, a
    // line that is not UTF-8 or not a current entry is corruption.
    let process_delimited = |entries: &mut HashMap<EntryId, LogEntry>,
                             order: &mut Vec<EntryId>,
                             line: &[u8],
                             line_number: u64|
     -> Result<(), SessionError> {
        let Ok(text) = std::str::from_utf8(line) else {
            return Err(SessionError::Corrupt(format!(
                "{}:line {line_number}: line is not valid UTF-8",
                path.display()
            )));
        };
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            return Ok(());
        }
        match serde_json::from_str::<LogEntry>(text) {
            Ok(entry) => adopt(order, entries, entry, line_number),
            Err(err) => Err(SessionError::Corrupt(format!(
                "{}:line {line_number}: {err}",
                path.display()
            ))),
        }
    };

    // One line of lookahead: a line is decoded once a later line proves
    // it is not final, so the final line is judged separately below.
    let mut final_line: Option<(Vec<u8>, u64)> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        physical_line_number += 1;
        if let Some((previous, line_number)) = final_line.take()
            && corruption.is_none()
            && let Err(err) = process_delimited(&mut entries, &mut order, &previous, line_number)
        {
            corruption = Some(err);
        }
        final_line = Some((line.clone(), physical_line_number));
    }

    let unread_snapshot_bytes = reader.get_ref().limit();
    if unread_snapshot_bytes != 0 {
        return Err(SessionError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "session log shrank while reading {}: {unread_snapshot_bytes} snapshot bytes missing",
                path.display()
            ),
        )));
    }

    // Interior corruption always wins over any tail outcome.
    if let Some(err) = corruption {
        return Err(err);
    }

    let mut repair = None;
    match final_line {
        None => {}
        Some((line, line_number)) if line.ends_with(b"\n") => {
            // An interrupted write cannot have produced its framing
            // newline, so a malformed delimited final line is corruption
            // like any interior line.
            process_delimited(&mut entries, &mut order, &line, line_number)?;
        }
        Some((tail, line_number)) => {
            // Only appends write this file and each append is one entry
            // plus its newline, so an undelimited final line is the
            // interrupted append's partial entry. The parser decides
            // between the two shapes a cut can leave: a complete entry
            // (the cut fell between the entry and its newline) or a
            // strict prefix of one (the parser ran out of input). The cut
            // may fall inside a multi-byte character, which is still a
            // prefix. Anything else was not written by an append.
            let text = match std::str::from_utf8(&tail) {
                Ok(text) => text,
                Err(err) if err.error_len().is_none() => {
                    std::str::from_utf8(&tail[..err.valid_up_to()]).expect("validated prefix")
                }
                Err(_) => {
                    return Err(SessionError::UnsafeTail {
                        reason: "the unterminated final line is not valid UTF-8".to_string(),
                    });
                }
            };
            match serde_json::from_str::<LogEntry>(text) {
                Ok(entry) => {
                    adopt(&mut order, &mut entries, entry, line_number)?;
                    repair = Some(TailRepair::CompletedFraming);
                }
                Err(err) if err.is_eof() => {
                    tracing::warn!(
                        "leaving out the interrupted final entry of {}: {} bytes",
                        path.display(),
                        tail.len(),
                    );
                    repair = Some(TailRepair::RemovedIncompleteEntry {
                        bytes: u64::try_from(tail.len()).expect("line length fits u64"),
                    });
                }
                Err(err) => {
                    return Err(SessionError::UnsafeTail {
                        reason: format!("the unterminated final line is not an entry: {err}"),
                    });
                }
            }
        }
    }

    validate_recorded_system_prompt(&order, &entries)?;
    validate_recorded_session_env(&order, &entries)?;

    if !tolerant && repair.is_some() {
        return Err(SessionError::UnsafeTail {
            reason: "the final entry's write was interrupted".into(),
        });
    }

    // Backfill each message entry's in-memory id from its entry id, as
    // a read from the database does. Old 8-hex files simply adopt their
    // entry id as the message id.
    let entries = order
        .into_iter()
        .filter_map(|id| {
            let mut entry = entries.remove(&id)?;
            if let LogEntryKind::Message { message } = &mut entry.entry {
                message.set_id(id);
            }
            Some(entry)
        })
        .collect();
    Ok((entries, repair))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SessionLock, SessionLog};
    use aj_agent::events::AgentId;

    #[test]
    fn interchange_remaps_sparse_forks_without_restoring_deleted_threads() {
        let root = tempfile::tempdir().unwrap();
        let project = |name: &str| {
            ProjectSessions::for_project(
                root.path().join("sessions.sqlite3"),
                root.path().join(name),
                name.to_owned(),
            )
        };
        let source = project("source");
        let target = project("target");
        let mut log = SessionLog::create(&source).unwrap();
        let id = log.session_id().to_owned();
        let change = || LogEntryKind::CodeModeStore {
            writes: Default::default(),
        };
        let shared = log.append(AgentId::Main, change()).unwrap().id;
        let deleted = log.append(AgentId::Main, change()).unwrap().id;
        log.fork_branch(&shared, vec![change()], None).unwrap();
        let branches = source.branches(&id).unwrap();
        let at = branches[1].head.as_ref().unwrap();
        log.fork_branch(at, vec![change()], None).unwrap();
        drop(log);
        let _lock = SessionLock::try_acquire(&source, &id, "test")
            .unwrap()
            .unwrap();
        let main = Some(branches[0].id);
        let plan = source.delete(&id, main, None).unwrap();
        source.delete(&id, main, Some(&plan)).unwrap();

        let file = source.export_jsonl(&id, &root.path().join("out")).unwrap();
        let mut data = read_interchange(&file).unwrap().unwrap();
        assert_eq!(data.header.version, 2);
        assert!(data.header.threads[0].history_only);
        assert_eq!(data.header.threads[2].parent, Some((2, 2)));
        assert_eq!(&data.entries[1].entry.id, at);
        assert!(!data.entries.iter().any(|e| e.entry.id == deleted));
        target.import_jsonl(&file).unwrap();
        assert_eq!(target.branches(&id).unwrap().len(), 2);
        let again = target
            .export_jsonl(&id, &root.path().join("again"))
            .unwrap();
        assert_eq!(fs::read(again).unwrap(), fs::read(file).unwrap());

        data.header.version = 1;
        assert!(data.validate().is_err());
        data.header.version = 2;
        data.header.threads[2].history_only = true;
        assert!(data.validate().is_err(), "orphaned retained thread");
    }
}
