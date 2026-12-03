//! Client-local prompt recall, independent of the host's session store.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

pub struct InputHistory {
    path: PathBuf,
    pending: Option<JoinHandle<()>>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    session_id: String,
    ts: i64,
    text: String,
}

impl InputHistory {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            pending: None,
        }
    }

    pub fn load(&self, limit: usize) -> tokio::sync::mpsc::UnboundedReceiver<Vec<String>> {
        let path = self.path.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::task::spawn_blocking(move || match read(&path, limit) {
            Ok(entries) => {
                let _ = tx.send(entries);
            }
            Err(error) => tracing::warn!(%error, "could not read client prompt history"),
        });
        rx
    }

    /// Queue a best-effort append in submission order, without holding up input.
    /// Replayed messages and unsent drafts never pass through this method.
    pub fn record(&mut self, session: &str, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let entry = Entry {
            session_id: session.to_owned(),
            ts: chrono::Utc::now().timestamp(),
            text: text.to_owned(),
        };
        let path = self.path.clone();
        let previous = self.pending.take();
        self.pending = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            match tokio::task::spawn_blocking(move || append(&path, &entry)).await {
                Ok(Ok(())) => {}
                result => tracing::warn!(?result, "could not save client prompt history"),
            }
        }));
    }

    /// Finish already-queued writes within the caller's shutdown budget.
    pub async fn settle(&mut self) {
        if let Some(pending) = self.pending.take() {
            let _ = pending.await;
        }
    }
}

fn append(path: &Path, entry: &Entry) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.lock()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    // A killed writer can leave an incomplete last record. Separate the next
    // append from it so one interrupted write cannot swallow later prompts.
    if file.seek(SeekFrom::End(0))? > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    file.write_all(&line)
}

/// Read only the tail, in oldest-first order. Malformed or unfinished records
/// are skipped. The file is shared across projects and hosts, with no filter
/// on the session id (which records provenance only).
fn read(path: &Path, limit: usize) -> io::Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    file.lock_shared()?;
    let mut position = file.seek(SeekFrom::End(0))?;
    let mut chunks = Vec::new();
    let mut lines = 0;
    while position > 0 && lines <= limit {
        let size = position.min(8192);
        position -= size;
        file.seek(SeekFrom::Start(position))?;
        let mut chunk = vec![0; usize::try_from(size).expect("8 KiB fits usize")];
        file.read_exact(&mut chunk)?;
        lines += chunk.iter().filter(|&&byte| byte == b'\n').count();
        chunks.push(chunk);
    }
    let bytes: Vec<u8> = chunks.into_iter().rev().flatten().collect();
    let start = if position == 0 {
        0
    } else {
        bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |i| i + 1)
    };
    let mut entries: Vec<String> = bytes[start..]
        .split_inclusive(|&b| b == b'\n')
        .rev()
        .filter(|line| line.last() == Some(&b'\n'))
        .filter_map(|line| serde_json::from_slice::<Entry>(line).ok())
        .map(|entry| entry.text)
        .filter(|text| !text.trim().is_empty())
        .take(limit)
        .collect();
    entries.reverse();
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn submissions_survive_restart_in_order_across_sessions() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut history = InputHistory::new(path.clone());
        assert!(read(&path, 10).unwrap().is_empty());
        history.record("local", "first\nwith a paste");
        history.record("remote", "second");
        history.record("remote", "  ");
        history.settle().await;
        let mut loaded = InputHistory::new(path.clone()).load(10);
        assert_eq!(
            loaded.recv().await.unwrap(),
            ["first\nwith a paste", "second"]
        );
        let lines = std::fs::read_to_string(&path).unwrap();
        let entries: Vec<Entry> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries[0].session_id, "local");
        assert_eq!(entries[1].session_id, "remote");
        assert!(entries[0].ts > 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_bounded_tail_skips_corruption_and_appends_after_an_interrupted_write() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("history.jsonl");
        for i in 0..20 {
            append(
                &path,
                &Entry {
                    session_id: "s".into(),
                    ts: i,
                    text: format!("{i}:{}", "x".repeat(9000)),
                },
            )
            .unwrap();
        }
        let tail = read(&path, 2).unwrap();
        assert_eq!(tail.len(), 2);
        assert!(tail[0].starts_with("18:"));
        assert!(tail[1].starts_with("19:"));
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"broken\n{\"text\":")
            .unwrap();
        append(
            &path,
            &Entry {
                session_id: "s".into(),
                ts: 21,
                text: "after interruption".into(),
            },
        )
        .unwrap();
        assert_eq!(read(&path, 1).unwrap(), ["after interruption"]);
    }

    #[tokio::test]
    async fn concurrent_clients_append_complete_records_in_their_own_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut a = InputHistory::new(path.clone());
        let mut b = InputHistory::new(path.clone());
        for i in 0..10 {
            a.record("a", &format!("{i}:{}", "a".repeat(9000)));
            b.record("b", &format!("{i}:{}", "b".repeat(9000)));
        }
        tokio::join!(a.settle(), b.settle());
        let contents = std::fs::read_to_string(path).unwrap();
        let entries: Vec<Entry> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries.len(), 20);
        for session in ["a", "b"] {
            let texts: Vec<_> = entries
                .iter()
                .filter(|entry| entry.session_id == session)
                .map(|entry| entry.text.clone())
                .collect();
            assert_eq!(
                texts,
                (0..10)
                    .map(|i| format!("{i}:{}", session.repeat(9000)))
                    .collect::<Vec<_>>()
            );
        }
    }
}
