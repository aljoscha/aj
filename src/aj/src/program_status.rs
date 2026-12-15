//! OSC 7501 reports live threads to the terminal. No text from the
//! model is interpreted as a request for user action.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};

use aj_agent::tool::TaskStatus;
use aj_app::chat::ChatState;
use aj_app::client::SessionClient;
use aj_wire::{FinishedTurn, SessionSummary, ThreadAddress, TurnOutcome};
use base64::Engine as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Idle,
    Working,
    Done,
    Error,
    Auth,
    Clear,
}

impl Status {
    pub(crate) fn focused(client: &SessionClient, chat: &ChatState) -> Self {
        if client.working()
            || (chat
                .goal
                .as_ref()
                .is_some_and(|goal| goal.status == aj_agent::goal::GoalStatus::Active)
                && client.turn_outcome() != Some(TurnOutcome::Waiting))
            || !client.lifecycle().running_agents().is_empty()
            || !client.lifecycle().compacting_agents().is_empty()
            || chat
                .tasks()
                .values()
                .any(|task| task.status == TaskStatus::Running)
        {
            return Self::Working;
        }
        Self::result(client.turn_outcome())
    }

    fn result(outcome: Option<TurnOutcome>) -> Self {
        match outcome {
            Some(TurnOutcome::Completed) => Self::Done,
            Some(TurnOutcome::Failed) => Self::Error,
            None | Some(TurnOutcome::Cancelled | TurnOutcome::Waiting) => Self::Idle,
        }
    }

    pub(crate) fn state(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Error => "error",
            Self::Auth => "blocked:kind=auth",
            Self::Clear => "clear",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Record {
    status: Status,
    title: Option<String>,
}

struct Activity {
    last: Option<FinishedTurn>,
    unseen: bool,
    working: bool,
    title: Option<String>,
}

pub(crate) struct Reporter {
    enabled: bool,
    tmux: bool,
    initialized: bool,
    threads: BTreeMap<ThreadAddress, Activity>,
    sent: BTreeMap<String, Record>,
}

impl Reporter {
    pub(crate) fn new() -> Self {
        Self {
            // Older VTE parsers can leak unknown OSCs onto the screen.
            enabled: supported_vte(std::env::var("VTE_VERSION").ok().as_deref()),
            tmux: std::env::var_os("TMUX").is_some(),
            initialized: false,
            threads: BTreeMap::new(),
            sent: BTreeMap::new(),
        }
    }

    /// Lists can skip an entire turn. Compare results, not working edges.
    /// The first snapshot after a disconnect is a baseline, not news.
    pub(crate) fn observe(&mut self, rows: &[SessionSummary]) {
        let mut next = BTreeMap::new();
        for row in rows {
            for thread in row.threads.iter().filter(|t| t.live) {
                let key = ThreadAddress {
                    session: row.id.clone(),
                    thread: thread.id,
                };
                let last = thread.last_turn;
                let visible = !row.archived && !row.unreachable && !thread.archived;
                let unseen = visible
                    && last.is_some()
                    && match self.threads.get(&key) {
                        Some(old) if old.last == last => old.unseen,
                        _ => self.initialized,
                    };
                next.insert(
                    key,
                    Activity {
                        last,
                        unseen,
                        working: visible && thread.working,
                        title: thread.tag.clone(),
                    },
                );
            }
        }
        self.initialized = true;
        self.threads = next;
    }

    pub(crate) fn acknowledge(&mut self, focus: Option<ThreadAddress>) {
        if let Some(key) = focus
            && let Some(activity) = self.threads.get_mut(&key)
        {
            activity.unseen = false;
        }
    }

    pub(crate) fn sync(
        &mut self,
        writer: &mut dyn Write,
        focus: Option<ThreadAddress>,
        selected: Status,
        auth: bool,
    ) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if selected == Status::Clear {
            self.initialized = false;
            if !auth {
                return self.clear(writer);
            }
        }
        let mut next = BTreeMap::new();
        let root = if auth {
            Status::Auth
        } else if focus.is_none() {
            selected
        } else {
            Status::Idle
        };
        next.insert(
            String::new(),
            Record {
                status: root,
                title: None,
            },
        );
        if selected != Status::Clear {
            for (key, activity) in &self.threads {
                let status = if activity.working {
                    Status::Working
                } else if activity.unseen {
                    Status::result(activity.last.map(|t| t.outcome))
                } else {
                    Status::Idle
                };
                if status != Status::Idle && focus.as_ref() != Some(key) {
                    next.insert(
                        id(key),
                        Record {
                            status,
                            title: activity.title.clone(),
                        },
                    );
                }
            }
            // The focused stream observes live starts and acknowledgements
            // immediately, even before the draft's first directory row.
            if let Some(key) = focus {
                let mut activity = self.threads.get_mut(&key);
                // A coalesced list can arrive after the focused stream's
                // result was already acknowledged. Don't resurrect it on exit.
                if selected == Status::Idle
                    && let Some(activity) = activity.as_mut()
                {
                    activity.unseen = false;
                }
                let status = if activity.as_ref().is_some_and(|a| a.working) {
                    Status::Working
                } else {
                    selected
                };
                if status != Status::Idle {
                    next.insert(
                        id(&key),
                        Record {
                            status,
                            title: activity.and_then(|a| a.title.clone()),
                        },
                    );
                }
            }
        }
        // Keep the root and prefer results over running work at the protocol limit.
        if next.len() > 256 {
            let mut excess = next.len() - 256;
            next.retain(|key, record| {
                if excess > 0 && !key.is_empty() && record.status == Status::Working {
                    excess -= 1;
                    return false;
                }
                true
            });
            while next.len() > 256 {
                next.pop_last();
            }
        }
        self.send(writer, next)
    }

    pub(crate) fn clear(&mut self, writer: &mut dyn Write) -> io::Result<()> {
        self.send(writer, BTreeMap::new())
    }

    fn send(&mut self, writer: &mut dyn Write, next: BTreeMap<String, Record>) -> io::Result<()> {
        if next == self.sent {
            return Ok(());
        }
        let mut bytes = Vec::new();
        for key in self.sent.keys().filter(|k| !next.contains_key(*k)) {
            report(&mut bytes, self.tmux, key, Status::Clear, None);
            if key.is_empty() {
                break;
            } // Root clear removes descendants.
        }
        for (key, record) in &next {
            if self.sent.get(key) != Some(record) {
                report(
                    &mut bytes,
                    self.tmux,
                    key,
                    record.status,
                    record.title.as_deref(),
                );
            }
        }
        writer.write_all(&bytes)?;
        writer.flush()?;
        self.sent = next;
        Ok(())
    }
}

// Session addresses are opaque and can contain gateway prefixes. Never
// interpolate them into the terminal's restricted id grammar.
fn id(key: &ThreadAddress) -> String {
    let mut hash = DefaultHasher::new();
    key.session.hash(&mut hash);
    format!("aj/{:x}/{}", hash.finish(), key.thread)
}

fn report(bytes: &mut Vec<u8>, tmux: bool, key: &str, status: Status, title: Option<&str>) {
    if tmux {
        bytes.extend_from_slice(b"\x1bPtmux;\x1b");
    }
    write!(bytes, "\x1b]7501;state={}", status.state()).unwrap();
    if status != Status::Clear {
        bytes.extend_from_slice(b":app=aj");
    }
    if !key.is_empty() {
        write!(bytes, ":id={key}").unwrap();
    }
    if let Some(title) = title {
        let mut clean: String = title.chars().filter(|c| !c.is_control()).collect();
        clean.truncate(clean.floor_char_boundary(192));
        write!(
            bytes,
            ":title={}",
            base64::engine::general_purpose::STANDARD.encode(clean)
        )
        .unwrap();
    }
    bytes.extend_from_slice(if tmux { b"\x1b\x1b\\\x1b\\" } else { b"\x1b\\" });
}

fn supported_vte(version: Option<&str>) -> bool {
    version
        .and_then(|v| v.parse::<u32>().ok())
        .is_none_or(|v| v >= 5400)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_changes_and_retries_failed_writes() {
        let mut reporter = Reporter {
            enabled: true,
            tmux: false,
            ..Reporter::new()
        };
        assert!(
            reporter
                .sync(&mut io::sink(), None, Status::Working, false)
                .is_ok()
        );
        let mut bytes = Vec::new();
        reporter
            .sync(&mut bytes, None, Status::Working, false)
            .unwrap();
        assert!(bytes.is_empty());
        let mut full = &mut [][..];
        assert!(reporter.sync(&mut full, None, Status::Idle, true).is_err());
        reporter.sync(&mut bytes, None, Status::Idle, true).unwrap();
        reporter.clear(&mut bytes).unwrap();
        assert_eq!(
            bytes,
            b"\x1b]7501;state=blocked:kind=auth:app=aj\x1b\\\x1b]7501;state=clear\x1b\\"
        );
    }

    #[test]
    fn tmux_wraps_each_report_and_title_cannot_inject_controls() {
        let mut bytes = vec![];
        report(&mut bytes, true, "aj/1", Status::Working, Some("A\x1b\nB"));
        assert_eq!(
            bytes,
            b"\x1bPtmux;\x1b\x1b]7501;state=working:app=aj:id=aj/1:title=QUI=\x1b\x1b\\\x1b\\"
        );
    }

    #[test]
    fn only_known_unsafe_vte_versions_disable_reporting() {
        for version in [None, Some(""), Some("unknown"), Some("5400"), Some("8000")] {
            assert!(supported_vte(version));
        }
        assert!(!supported_vte(Some("5300")));
    }
}
