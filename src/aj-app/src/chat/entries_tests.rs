use tempfile::TempDir;

use std::collections::{BTreeMap, BTreeSet};

use aj_agent::events::{AgentId, AgentSettings, SubAgentConclusion};
use aj_agent::message::AgentMessage;
use aj_agent::tool::ToolDetails;
use aj_agent::types::TokenUsage;
use aj_models::types::{Message, StopReason, Usage, UserContent};
use aj_session::{
    EntryRef, LogEntryKind, LogSnapshot, ProjectSessions, RecordedSettings, ThreadKind, ThreadLog,
};
use serde_json::Value;

use super::{ClientView, Fold, Out};
use crate::chat::{
    ChatState, Entry, EntryKind, NoticeLevel, SubAgentEntry, SubAgentStatus, ToolEntry, ToolStatus,
};
use crate::session::AgentLifecycle;

/// The handle fixtures append an agent's messages through.
struct AgentLog<'a> {
    log: &'a mut ThreadLog,
    agent: AgentId,
    /// The entry this handle's first append starts a sub-agent's run at.
    start_at: Option<aj_session::EntryId>,
}

impl<'a> AgentLog<'a> {
    fn main(log: &'a mut ThreadLog) -> Self {
        Self {
            log,
            agent: AgentId::Main,
            start_at: None,
        }
    }

    /// Sub-agent `agent_id`'s handle. Its next entry continues the run on
    /// the selected thread when `after` is the run's last entry, and
    /// starts a run at `after` otherwise.
    fn sub(log: &'a mut ThreadLog, after: aj_session::EntryId, agent_id: usize) -> Self {
        let agent = AgentId::Sub(agent_id);
        let continues = log.latest_leaf(agent).as_ref() == Some(&after);
        Self {
            log,
            agent,
            start_at: (!continues).then_some(after),
        }
    }

    fn head(&self) -> Option<aj_session::EntryId> {
        match self.agent {
            AgentId::Sub(_) => self.log.latest_leaf(self.agent),
            AgentId::Main => self.log.head().cloned(),
        }
    }

    fn add_message(&mut self, message: AgentMessage) -> Result<EntryRef, aj_session::SessionError> {
        let entry = LogEntryKind::Message { message };
        match (self.agent, self.start_at.take()) {
            (AgentId::Sub(n), Some(at)) => self.log.start_run(n, at, entry),
            _ => self.log.append(self.agent, entry),
        }
    }
}

/// The settings of a run without a spawn entry.
fn fallback_settings() -> AgentSettings {
    AgentSettings {
        context_window: 0,
        provider: String::new(),
        model_id: String::new(),
        thinking: "off".to_string(),
        thinking_display: String::new(),
        speed: "standard".to_string(),
        verbosity: "default".to_string(),
    }
}
use aj_agent::tool::DiffDetails;
use aj_models::types::{
    AssistantContent, AssistantMessage, TextContent, ThinkingContent, ToolCall, ToolResultMessage,
    UserMessage,
};
use serde_json::json;

/// What a view shows of a log: the chat model its entries were put into.
struct Walked {
    chat: ChatState,
    lifecycle: AgentLifecycle,
    /// Every sub-agent run the view shows a box of, and the ones whose
    /// box reads as running.
    subs: BTreeSet<usize>,
    open_subs: BTreeSet<usize>,
}

impl Walked {
    fn of(chat: ChatState, lifecycle: AgentLifecycle) -> Self {
        let boxes = chat.agents().into_iter();
        let boxes: Vec<(usize, SubAgentStatus)> = boxes
            .filter_map(|agent| match (agent.id, agent.status) {
                (AgentId::Sub(n), Some(status)) => Some((n, status)),
                _ => None,
            })
            .collect();
        let running = boxes
            .iter()
            .filter(|(_, status)| *status == SubAgentStatus::Running);
        Self {
            subs: boxes.iter().map(|(n, _)| *n).collect(),
            open_subs: running.map(|(n, _)| *n).collect(),
            chat,
            lifecycle,
        }
    }

    fn rows(&self, agent: AgentId) -> &[Entry] {
        let transcript = self.chat.transcript(agent);
        transcript.map(|t| t.entries()).unwrap_or_default()
    }

    /// The text of the result each of `agent`'s tool cells holds, as
    /// `(call id, text)` in the order of the cells.
    fn results(&self, agent: AgentId) -> Vec<(String, String)> {
        let rows = self.rows(agent).iter();
        rows.filter_map(|row| match &row.kind {
            EntryKind::Tool(cell) => {
                let text = cell.content.iter().map(|block| match block {
                    UserContent::Text(text) => text.text.as_str(),
                    UserContent::Image(_) => "<image>",
                });
                Some((cell.call_id.clone(), text.collect()))
            }
            _ => None,
        })
        .collect()
    }

    /// `agent`'s transcript, one line per row.
    fn lines(&self, agent: AgentId) -> Vec<String> {
        let rows = self.rows(agent).iter();
        rows.map(|row| match &row.kind {
            EntryKind::User(user) => format!("user: {}", user.joined_text()),
            EntryKind::Assistant(response) => {
                let blocks = response.message.content.iter();
                let text: String = blocks
                    .map(|block| match block {
                        AssistantContent::Text(text) => text.text.clone(),
                        AssistantContent::Thinking(thinking) => {
                            format!("<{}>", thinking.thinking)
                        }
                        AssistantContent::ToolCall(_) => String::new(),
                    })
                    .collect();
                format!("assistant: {text}")
            }
            EntryKind::Tool(cell) => {
                let status = match cell.status {
                    ToolStatus::Running => "running",
                    ToolStatus::Done { is_error: false } => "done",
                    ToolStatus::Done { is_error: true } => "error",
                };
                format!("tool {} {}: {status}", cell.tool, cell.call_id)
            }
            EntryKind::SubAgent(sub) => {
                let report = sub.report.as_deref().unwrap_or("-");
                format!("sub {} {:?}: {report}", sub.child, sub.status)
            }
            EntryKind::Compaction(row) => format!("compaction: {}", row.summary),
            EntryKind::Notice(notice) => {
                let level = match notice.level {
                    NoticeLevel::Info => "notice",
                    NoticeLevel::Warning => "warning",
                    NoticeLevel::Error => "error",
                };
                format!("{level}: {}", notice.text)
            }
            EntryKind::RoundUsage(row) => {
                let usage = &row.usage;
                format!("usage {}+{}", usage.accumulated_input, usage.turn_input)
            }
            EntryKind::TaskNotification(task) => format!("task {}: {}", task.label, task.body),
        })
        .collect()
    }

    /// The usage rows of `agent`'s transcript, in order.
    fn usage(&self, agent: AgentId) -> Vec<&TokenUsage> {
        let rows = self.rows(agent).iter();
        rows.filter_map(|row| match &row.kind {
            EntryKind::RoundUsage(row) => Some(&row.usage),
            _ => None,
        })
        .collect()
    }

    /// The text of every notice of `agent`'s transcript, in order.
    fn notices(&self, agent: AgentId) -> Vec<String> {
        let lines = self.lines(agent).into_iter();
        lines
            .filter_map(|line| line.strip_prefix("notice: ").map(str::to_string))
            .collect()
    }

    /// The notice the entry `id` shows, in any transcript.
    fn notice_of(&self, id: &str) -> Option<String> {
        let transcripts = self.chat.transcripts.values();
        let mut rows = transcripts.flat_map(|transcript| transcript.entries());
        rows.find_map(|row| match &row.kind {
            EntryKind::Notice(notice) if notice.entry.as_deref() == Some(id) => {
                Some(notice.text.clone())
            }
            _ => None,
        })
    }

    /// The settings sub-agent `n`'s footer shows.
    fn sub_settings(&self, n: usize) -> AgentSettings {
        let settings = self.chat.footers().settings(AgentId::Sub(n));
        settings.cloned().expect("the run has a footer")
    }

    /// The cell of `agent`'s tool call `call_id`.
    fn tool(&self, agent: AgentId, call_id: &str) -> &ToolEntry {
        let mut cells = self.rows(agent).iter().filter_map(|row| match &row.kind {
            EntryKind::Tool(cell) if cell.call_id == call_id => Some(cell),
            _ => None,
        });
        let cell = cells.next().expect("the call has a cell");
        assert!(cells.next().is_none(), "the call has one cell");
        cell
    }

    /// The boxes in the main agent's transcript, in order.
    fn boxes(&self) -> Vec<&SubAgentEntry> {
        let rows = self.rows(AgentId::Main).iter();
        rows.filter_map(|row| match &row.kind {
            EntryKind::SubAgent(sub) => Some(sub),
            _ => None,
        })
        .collect()
    }

    /// Sub-agent `n`'s box.
    fn sub_box(&self, n: usize) -> &SubAgentEntry {
        let boxes = self.boxes();
        let mut boxes = boxes.into_iter().filter(|sub| sub.child == n);
        let sub = boxes.next().expect("the run has a box");
        assert!(boxes.next().is_none(), "the run has one box");
        sub
    }

    /// How each run with a box concluded.
    fn statuses(&self) -> BTreeMap<usize, SubAgentStatus> {
        let boxes = self.boxes().into_iter();
        boxes.map(|sub| (sub.child, sub.status)).collect()
    }

    /// The main agent's prompts that keep the settings recorded before
    /// them, by the id of their entry.
    fn prompts(&self) -> Vec<(String, aj_wire::RecordedSettings)> {
        let rows = self.rows(AgentId::Main).iter();
        rows.filter_map(|row| match &row.kind {
            EntryKind::User(user) => {
                Some((user.message_id.clone()?, user.recorded_settings.clone()?))
            }
            _ => None,
        })
        .collect()
    }

    /// The id of the entry each row of `agent`'s transcript is of, for
    /// the rows that are of one.
    fn entry_ids(&self, agent: AgentId) -> Vec<String> {
        let rows = self.rows(agent).iter();
        rows.filter_map(|row| match &row.kind {
            EntryKind::User(user) => user.message_id.clone(),
            EntryKind::Assistant(response) => response.message_id.clone(),
            EntryKind::TaskNotification(task) => task.message_id.clone(),
            EntryKind::Notice(notice) => notice.entry.clone(),
            EntryKind::Compaction(row) => row.entry.clone(),
            EntryKind::Tool(_) | EntryKind::SubAgent(_) | EntryKind::RoundUsage(_) => None,
        })
        .collect()
    }
}

fn empty_chat() -> ChatState {
    ChatState::new(fallback_settings())
}

/// Project the stored display window, optionally showing only entries after
/// a valid position. This selects a display boundary, not an attachment cursor:
/// cursor acceptance is exercised through the session host.
fn collect_suffix(log: &ThreadLog, after: Option<u64>, live_subs: &BTreeSet<usize>) -> Walked {
    collect_read(log.session_id(), log.client_read(), after, live_subs)
}

fn collect_read(
    session: &str,
    read: aj_session::ThreadRead,
    after: Option<u64>,
    live_subs: &BTreeSet<usize>,
) -> Walked {
    let block = read.block(None).expect("read the block");
    let mut start = block.start.expect("a block that starts afresh");
    if let Some(after) = after {
        assert!(
            after <= block.last_seq,
            "display position must be in the log"
        );
        start.shown_from = start.shown_from.max(after + 1);
    }
    let mut view = ClientView::new(session.to_string(), &start);
    view.hold(block.entries).expect("entries of known threads");
    let (mut chat, mut lifecycle) = (empty_chat(), AgentLifecycle::default());
    let _ = view.show(&mut chat, &mut lifecycle, live_subs);
    Walked::of(chat, lifecycle)
}

/// What a view shows that holds all of `log` and no run of which goes
/// on: every run without an end record is closed.
fn whole(log: &LogSnapshot) -> Walked {
    let mut fold = Fold::default();
    let (mut chat, mut lifecycle) = (empty_chat(), AgentLifecycle::default());
    let mut out = Out {
        chat: &mut chat,
        lifecycle: &mut lifecycle,
        only: None,
        redraw: false,
    };
    fold.walk(log, 1..u64::MAX, 0, &mut out);
    fold.settle(out.chat, &BTreeSet::new());
    Walked::of(chat, lifecycle)
}

/// A scratch directory for one test's persistence state, removed when the
/// returned guard drops. Callers must hold the guard for as long as they
/// use the directory.
fn fresh_sessions_dir() -> TempDir {
    TempDir::new().expect("create temp dir")
}

fn user_msg(text: &str) -> AgentMessage {
    AgentMessage::wire(Message::User(UserMessage::text(text)))
}

#[test]
fn oracle_settings_roundtrip_selected_ancestry_and_show() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).unwrap();
    log.set_system_prompt("p".into()).unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::ModelChange {
            provider: "main".into(),
            model_id: "seed".into(),
            context_window: 0,
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::ThinkingChange {
            level: "medium".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::SpeedChange {
            speed: "standard".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::VerbosityChange {
            verbosity: "high".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::AccountChange {
            provider: "main".into(),
            account: Some("work".into()),
        },
    )
    .unwrap();
    let legacy = AgentLog::main(&mut log)
        .add_message(user_msg("legacy"))
        .unwrap();
    let change = log
        .append(
            AgentId::Main,
            LogEntryKind::OracleModelChange {
                provider: "openai".into(),
                model_id: "oracle".into(),
            },
        )
        .unwrap();
    assert_eq!(log.all().parent_of(&change.id), Some(&legacy.id));
    log.append(
        AgentId::Main,
        LogEntryKind::OracleThinkingChange {
            level: "off".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleSpeedChange {
            speed: "fast".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleVerbosityChange {
            verbosity: "low".into(),
        },
    )
    .unwrap();
    let fork = AgentLog::main(&mut log)
        .add_message(user_msg("fork"))
        .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleModelChange {
            provider: "anthropic".into(),
            model_id: "alternate".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleThinkingChange {
            level: "max".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleSpeedChange {
            speed: "standard".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleVerbosityChange {
            verbosity: "default".into(),
        },
    )
    .unwrap();
    let alternate = AgentLog::main(&mut log)
        .add_message(user_msg("alternate"))
        .unwrap();
    let fork_id = log
        .fork(
            &fork.id,
            vec![LogEntryKind::ModelChange {
                provider: "main".into(),
                model_id: "changed".into(),
                context_window: 0,
            }],
            None,
        )
        .unwrap();
    let mut branch = ThreadLog::open_thread(&persistence, log.session_id(), fork_id).unwrap();
    branch
        .append(
            AgentId::Main,
            LogEntryKind::OracleThinkingChange {
                level: "high".into(),
            },
        )
        .unwrap();
    let selected = branch
        .append(
            AgentId::Main,
            LogEntryKind::Message {
                message: user_msg("selected"),
            },
        )
        .unwrap();
    let session = log.session_id().to_string();
    drop(log);
    let log = ThreadLog::resume(&persistence, &session).unwrap();
    assert_eq!(log.head(), Some(&alternate.id));
    for (head, model, thinking, speed, verbosity) in [
        (&legacy.id, None, None, None, None),
        (
            &fork.id,
            Some(("openai", "oracle")),
            Some("off"),
            Some("fast"),
            Some("low"),
        ),
        (
            &alternate.id,
            Some(("anthropic", "alternate")),
            Some("max"),
            Some("standard"),
            Some("default"),
        ),
        (
            &selected.id,
            Some(("openai", "oracle")),
            Some("high"),
            Some("fast"),
            Some("low"),
        ),
    ] {
        let log = if head == &selected.id { &branch } else { &log };
        let settings = log.all().linearize(head, AgentId::Main).settings();
        let historical = log.history_at(head).unwrap().unwrap().read().unwrap();
        assert_eq!(
            settings,
            historical.linearize(head, AgentId::Main).settings()
        );
        assert_eq!(
            settings.oracle_speed.as_deref(),
            speed,
            "historical records stay readable"
        );
        assert_eq!(
            settings.oracle(),
            RecordedSettings {
                model: model.map(|(api, name)| (api.into(), name.into())),
                thinking: thinking.map(str::to_string),
                speed: Some("standard".into()),
                verbosity: verbosity.map(str::to_string),
                ..Default::default()
            }
        );
        assert_eq!(
            settings.model,
            Some((
                "main".into(),
                if head == &selected.id {
                    "changed"
                } else {
                    "seed"
                }
                .into()
            ))
        );
        // The last prompt's row keeps what was recorded before it.
        let shown = collect_read(
            log.session_id(),
            log.history_at(head).unwrap().unwrap().for_client(),
            None,
            &BTreeSet::new(),
        );
        let (_, recorded) = shown.prompts().pop().unwrap();
        assert_eq!(recorded, super::recorded_settings(settings.clone()));
        let lines = whole(&historical).lines(AgentId::Main);
        let notices = lines
            .iter()
            .filter_map(|line| line.strip_prefix("notice: "));
        let notices: Vec<_> = notices.filter(|text| text.starts_with("Oracle ")).collect();
        let mut expected = Vec::new();
        if head != &legacy.id {
            expected.extend([
                "Oracle model set to openai/oracle.",
                "Oracle thinking effort set to off.",
                "Oracle speed set to fast.",
                "Oracle output verbosity set to low.",
            ]);
        }
        if head == &alternate.id {
            expected.extend([
                "Oracle model set to anthropic/alternate.",
                "Oracle thinking effort set to max.",
                "Oracle speed set to standard.",
                "Oracle output verbosity set to default.",
            ]);
        } else if head == &selected.id {
            expected.push("Oracle thinking effort set to high.");
        }
        assert_eq!(notices, expected);
    }
    for entry in log.all().entries_in_order() {
        if matches!(
            entry.entry,
            LogEntryKind::OracleModelChange { .. }
                | LogEntryKind::OracleThinkingChange { .. }
                | LogEntryKind::OracleSpeedChange { .. }
                | LogEntryKind::OracleVerbosityChange { .. }
        ) {
            assert_eq!(entry.thread, ThreadKind::Main);
            assert!(!entry.entry.is_work());
        }
    }
}

#[test]
fn branch_settings_follow_selected_ancestry_and_the_suffix_prefix() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).unwrap();
    let root = log.set_system_prompt("p".into()).unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::ModelChange {
            provider: "provider".into(),
            model_id: "seed".into(),
            context_window: 0,
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::ThinkingChange {
            level: "high".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleModelChange {
            provider: "openai".into(),
            model_id: "oracle".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleThinkingChange {
            level: "low".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleSpeedChange {
            speed: "fast".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleVerbosityChange {
            verbosity: "high".into(),
        },
    )
    .unwrap();
    let first = AgentLog::main(&mut log)
        .add_message(user_msg("first"))
        .unwrap();
    let expected = RecordedSettings {
        model: Some(("provider".into(), "seed".into())),
        thinking: Some("high".into()),
        oracle_model: Some(("openai".into(), "oracle".into())),
        oracle_thinking: Some("low".into()),
        oracle_speed: Some("fast".into()),
        oracle_verbosity: Some("high".into()),
        ..RecordedSettings::default()
    };
    log.append(
        AgentId::Main,
        LogEntryKind::ModelChange {
            provider: "abandoned".into(),
            model_id: "model".into(),
            context_window: 0,
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::ThinkingChange {
            level: "off".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleModelChange {
            provider: "anthropic".into(),
            model_id: "abandoned".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleThinkingChange {
            level: "off".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleSpeedChange {
            speed: "standard".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleVerbosityChange {
            verbosity: "low".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::AccountChange {
            provider: "abandoned".into(),
            account: Some("account".into()),
        },
    )
    .unwrap();
    let abandoned = AgentLog::main(&mut log)
        .add_message(user_msg("abandoned"))
        .unwrap();

    let recorded = super::recorded_settings(expected.clone());
    let selected = collect_read(
        log.session_id(),
        log.history_at(&first.id).unwrap().unwrap().for_client(),
        None,
        &BTreeSet::new(),
    );
    assert_eq!(
        selected.prompts(),
        vec![(first.id.clone(), recorded.clone())],
        "selecting an ancestor excludes later settings"
    );

    let fork_id = log
        .fork(
            &first.id,
            vec![LogEntryKind::Compaction {
                summary: "summary".into(),
                first_kept_entry_id: first.id.clone(),
                retained_user_entry_ids: Vec::new(),
                tokens_before: 100,
                tokens_after: None,
                details: None,
                usage: Default::default(),
            }],
            None,
        )
        .unwrap();
    let mut branch = ThreadLog::open_thread(&persistence, log.session_id(), fork_id).unwrap();
    let checkpoint = branch.last_seq();
    let sibling = branch
        .append(
            AgentId::Main,
            LogEntryKind::Message {
                message: user_msg("sibling"),
            },
        )
        .unwrap();
    for cursor in [None, Some(first.seq), Some(checkpoint)] {
        let projected = collect_read(
            branch.session_id(),
            branch.client_read(),
            cursor,
            &BTreeSet::new(),
        );
        let expected_baselines = if cursor.is_none() {
            vec![
                (first.id.clone(), recorded.clone()),
                (sibling.id.clone(), recorded.clone()),
            ]
        } else {
            vec![(sibling.id.clone(), recorded.clone())]
        };
        assert_eq!(projected.prompts(), expected_baselines, "cursor {cursor:?}");
        assert!(!projected.entry_ids(AgentId::Main).contains(&abandoned.id));
    }
    assert_eq!(
        branch.all().linearize(&first.id, AgentId::Main).settings(),
        expected
    );
    assert_eq!(
        branch
            .all()
            .linearize(&sibling.id, AgentId::Main)
            .settings(),
        expected
    );
    assert_eq!(
        branch.head(),
        Some(&sibling.id),
        "historical reads do not select a head"
    );

    let fork_id = log
        .fork(
            &root.id,
            vec![LogEntryKind::Message {
                message: user_msg("from root"),
            }],
            None,
        )
        .unwrap();
    let branch = ThreadLog::open_thread(&persistence, log.session_id(), fork_id).unwrap();
    let fresh = branch.head().cloned().unwrap();
    let projected = collect_read(
        branch.session_id(),
        branch.client_read(),
        Some(root.seq),
        &BTreeSet::new(),
    );
    assert_eq!(
        projected.prompts(),
        vec![(fresh.clone(), aj_wire::RecordedSettings::default())],
        "sibling seeds are not inherited"
    );
}

fn assistant_msg(content: Vec<AssistantContent>) -> AgentMessage {
    AgentMessage::wire(Message::Assistant(AssistantMessage {
        content,
        ..AssistantMessage::empty()
    }))
}

fn assistant_msg_with_account(content: Vec<AssistantContent>, account: &str) -> AgentMessage {
    AgentMessage::wire(Message::Assistant(AssistantMessage {
        content,
        account: Some(account.to_string()),
        ..AssistantMessage::empty()
    }))
}

fn tool_result_msg(
    id: &str,
    name: &str,
    body: &str,
    details: Option<&ToolDetails>,
) -> AgentMessage {
    let mut tr = ToolResultMessage::text(id, name, body, false);
    tr.details = details.and_then(|d| serde_json::to_value(d).ok());
    AgentMessage::wire(Message::ToolResult(tr))
}

#[test]
fn fork_settlement_finishes_the_inherited_cell_before_reuse_of_its_call_id() {
    let dir = fresh_sessions_dir();
    let store = ProjectSessions::new(dir.path().to_path_buf());
    let mut source = ThreadLog::create(&store).unwrap();
    source.set_system_prompt("test".into()).unwrap();
    let call = |command| {
        AgentMessage::wire(Message::Assistant(crate::test_support::calling(
            "",
            "id",
            "bash",
            json!({"command": command}),
        )))
    };
    let mut main = AgentLog::main(&mut source);
    main.add_message(user_msg("go")).unwrap();
    let tip = main.add_message(call("original")).unwrap();
    let fork = source
        .fork(
            &tip.id,
            vec![LogEntryKind::Message {
                message: user_msg("instead"),
            }],
            None,
        )
        .unwrap();
    let mut branch = ThreadLog::open_thread(&store, source.session_id(), fork).unwrap();
    crate::recovery::settle_interrupted_calls(&mut branch, AgentId::Main).unwrap();
    let mut main = AgentLog::main(&mut branch);
    main.add_message(call("local")).unwrap();
    main.add_message(tool_result_msg("id", "bash", "done", None))
        .unwrap();

    let block = branch.client_read().block(None).unwrap();
    let mut view = ClientView::new(branch.session_id().to_owned(), &block.start.unwrap());
    view.hold(block.entries).unwrap();
    let mut chat = empty_chat();
    chat.bound_thread = Some(fork);
    let mut lifecycle = AgentLifecycle::default();
    let _ = view
        .show(&mut chat, &mut lifecycle, &BTreeSet::new())
        .unwrap();
    let shown = Walked::of(chat, lifecycle);
    let cells: Vec<_> = shown
        .rows(AgentId::Main)
        .iter()
        .filter_map(|row| match &row.kind {
            EntryKind::Tool(cell) => Some(cell),
            _ => None,
        })
        .collect();
    assert_eq!(cells.len(), 2);
    assert_eq!(cells[0].inherited_from, source.thread_id());
    assert_eq!(cells[0].args["command"], "original");
    assert_eq!(cells[0].status, ToolStatus::Done { is_error: true });
    assert_eq!(cells[1].inherited_from, None);
    assert_eq!(cells[1].args["command"], "local");
    assert_eq!(cells[1].status, ToolStatus::Done { is_error: false });
}

/// What shows of an `edit_file` call whose result stored `details`.
fn shown_with_raw_tool_details(details: Value) -> Walked {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("system prompt");

    let mut result = ToolResultMessage::text("tu-edit", "edit_file", "edited", false);
    result.timestamp = 42;
    result.details = Some(details);
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("edit it")).expect("user message");
        view.add_message(assistant_msg(vec![AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "tu-edit".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "/tmp/x"}),
        })]))
        .expect("assistant message");
        view.add_message(AgentMessage::wire(Message::ToolResult(result)))
            .expect("tool result");
    }

    whole(&log.all())
}

/// The details that call's cell shows.
fn shown_tool_details(details: Value) -> ToolDetails {
    let shown = shown_with_raw_tool_details(details);
    let cell = shown.tool(AgentId::Main, "tu-edit");
    assert_eq!(cell.status, ToolStatus::Done { is_error: false });
    cell.details.clone().expect("a finished cell has details")
}

/// The context a session was created with opens its replay: once, on the
/// main agent, ahead of the first message, tagged with its own entry so a
/// re-attach dedups it, and rendered by the entry's one renderer. It
/// survives a reopen and stays on every thread, being a fact about the
/// session rather than about any head.
#[test]
fn the_recorded_context_opens_every_view_of_the_session() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let context = aj_session::SessionContext {
        system_prompt: None,
        files: vec![aj_session::ContextFileRecord {
            path: "~/proj/AGENTS.md".into(),
            kind: "project instructions".into(),
        }],
        skills: vec![aj_session::ContextSkillRecord {
            path: "~/.agents/skills/x/SKILL.md".into(),
            name: "x".into(),
            enabled: false,
            model_invocation: true,
        }],
    };
    let (session_id, first, context_id) = {
        let mut log = ThreadLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("sp");
        let context_id = log
            .append(
                AgentId::Main,
                LogEntryKind::Context {
                    context: context.clone(),
                },
            )
            .expect("context record")
            .id;
        let first = {
            let mut view = AgentLog::main(&mut log);
            view.add_message(user_msg("first thread"))
                .expect("user message");
            view.add_message(assistant_msg(vec![AssistantContent::Text(
                TextContent::new("ok"),
            )]))
            .expect("assistant message")
            .id
        };
        (log.session_id().to_string(), first, context_id)
    };

    let mut resumed = ThreadLog::resume(&persistence, &session_id).expect("resume");
    let opening = |shown: &Walked| -> (Option<String>, String) {
        let rows = shown.rows(AgentId::Main);
        match &rows.first().expect("a transcript with rows").kind {
            EntryKind::Notice(notice) => (notice.entry.clone(), notice.text.clone()),
            other => panic!("the transcript does not open with the context notice: {other:?}"),
        }
    };
    let shown = collect_suffix(&resumed, None, &BTreeSet::new());
    assert_eq!(
        opening(&shown),
        (Some(context_id.clone()), context.notice())
    );
    let lines = shown.lines(AgentId::Main);
    let contexts = lines
        .iter()
        .filter(|line| line.starts_with("notice: Context:"));
    assert_eq!(contexts.count(), 1, "the context shows once: {lines:#?}");
    assert!(
        context
            .notice()
            .contains("\x1b[9m~/.agents/skills/x/SKILL.md (skill: x, disabled)\x1b[29m"),
        "a disabled skill's row is struck: {}",
        context.notice(),
    );

    // A thread off the root leaves the first thread's messages behind, and
    // the context with neither: it is the session's, not a head's.
    let root = resumed.system_prompt_id().cloned().unwrap();
    let branch = resumed
        .fork(
            &root,
            vec![LogEntryKind::Message {
                message: user_msg("second thread"),
            }],
            None,
        )
        .unwrap();
    let branch = ThreadLog::open_thread(&persistence, &session_id, branch).unwrap();
    let branched = collect_read(
        branch.session_id(),
        branch.client_read(),
        None,
        &BTreeSet::new(),
    );
    assert_eq!(opening(&branched).0, Some(context_id));
    assert!(
        !branched.entry_ids(AgentId::Main).contains(&first),
        "the abandoned thread leaked into the transcript",
    );
}

#[test]
fn a_task_notification_shows_as_its_own_kind_of_row() {
    use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};

    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("system prompt");
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("user message");
        view.add_message(AgentMessage::task_notification(TaskNotification::new(
            "cargo build".into(),
            TaskNotificationKind::Bash,
            TaskOutcome::Succeeded,
            "exit code 0".into(),
        )))
        .expect("task notification");
    }

    // The notification is no prompt: the one user row is the real one.
    let shown = whole(&log.all());
    assert_eq!(
        shown.lines(AgentId::Main),
        ["user: hi", "task cargo build: exit code 0"]
    );
}

/// Build a seeded log exercising assistant text, thinking, tool
/// use, and tool result with structured details.
fn seeded_log() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("sys".into()).expect("system prompt");
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("user msg");
        view.add_message(assistant_msg_with_account(
            vec![
                AssistantContent::Thinking(ThinkingContent {
                    thinking: "let me think".into(),
                    thinking_signature: None,
                    redacted: false,
                }),
                AssistantContent::Text(TextContent {
                    text: "hello".into(),
                    text_signature: None,
                }),
                AssistantContent::ToolCall(ToolCall {
                    is_raw: false,
                    id: "call-1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "/tmp/x"}),
                }),
            ],
            "work",
        ))
        .expect("assistant msg");
        view.add_message(tool_result_msg("call-1", "read_file", "result body", None))
            .expect("tool result msg");
    }
    (dir, log)
}

#[test]
fn a_response_shows_its_text_its_usage_and_a_cell_per_call() {
    let (_dir, log) = seeded_log();
    let shown = whole(&log.all());
    assert_eq!(
        shown.lines(AgentId::Main),
        [
            "user: hi",
            "assistant: <let me think>hello",
            "usage 0+0",
            "tool read_file call-1: done",
        ]
    );
    // The response's row is the stored message.
    let EntryKind::Assistant(response) = &shown.rows(AgentId::Main)[1].kind else {
        panic!("a response's row");
    };
    assert!(response.finalized);
    assert_eq!(response.message.content.len(), 3);
    assert_eq!(response.message.account.as_deref(), Some("work"));
    // The call's cell has the call's arguments and the result's text.
    let cell = shown.tool(AgentId::Main, "call-1");
    assert_eq!(cell.args, json!({"path": "/tmp/x"}));
    match &cell.details {
        Some(ToolDetails::Text { summary, body }) => {
            assert_eq!(summary, "read_file");
            assert_eq!(body, "result body");
        }
        other => panic!("expected Text fallback, got {other:?}"),
    }
}

#[test]
fn a_system_prompt_shows_nothing() {
    // A log with only the system-prompt root produces zero
    // events: meta entries are structural framing.
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into())
        .expect("set system prompt");

    let shown = whole(&log.all());
    assert!(shown.lines(AgentId::Main).is_empty());
}

#[test]
fn a_result_shows_its_structured_details() {
    // When the producer persisted structured `ToolDetails`
    // onto the tool result message, replay deserializes the
    // payload back and surfaces it on the `ToolExecutionEnd`
    // event so resumed sessions render diffs / bash output /
    // sub-agent reports the same way live
    // runs do.
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let diff_details = ToolDetails::Diff(DiffDetails::new("/tmp/x", "a", "b"));

    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("edit it")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "tu-edit".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "/tmp/x"}),
        })]))
        .expect("a");
        view.add_message(tool_result_msg(
            "tu-edit",
            "edit_file",
            "edited",
            Some(&diff_details),
        ))
        .expect("tr");
    }

    let shown = whole(&log.all());
    match &shown.tool(AgentId::Main, "tu-edit").details {
        Some(ToolDetails::Diff(diff)) => {
            assert_eq!(diff.path(), "/tmp/x");
            assert!(diff.lines().iter().any(|line| line.text() == "- a"));
            assert!(diff.lines().iter().any(|line| line.text() == "+ b"));
        }
        other => panic!("expected Diff details, got {other:?}"),
    }
}

#[test]
fn legacy_diff_details_show_as_a_diff() {
    let details = shown_tool_details(json!({
        "kind": "diff",
        "path": "/tmp/x",
        "before": "same\nold\n",
        "after": "same\nnew\n",
    }));

    let ToolDetails::Diff(diff) = details else {
        panic!("expected legacy details to normalize to Diff");
    };
    assert_eq!(diff.path(), "/tmp/x");
    assert!(diff.lines().iter().any(|line| line.text() == "- old"));
    assert!(diff.lines().iter().any(|line| line.text() == "+ new"));
}

#[test]
fn legacy_diff_details_show_in_the_display_format() {
    let details = shown_tool_details(json!({
        "kind": "diff",
        "path": "/tmp/x",
        "before": "same\nold\n",
        "after": "same\nnew\n",
    }));
    let details = serde_json::to_value(details).expect("details serialize");
    assert_eq!(details["format"], "display-v1");
    assert!(details.get("before").is_none());
    assert!(details.get("after").is_none());
    assert!(
        details["lines"]
            .as_array()
            .is_some_and(|lines| lines.iter().all(Value::is_string))
    );
}

#[test]
fn a_text_reference_shows_as_the_text_it_refers_to() {
    let details = shown_tool_details(json!({
        "kind": "text",
        "summary": "read_file exact summary",
        "body_ref": {"source": "content_text", "append_newline": true},
    }));
    assert_eq!(
        serde_json::to_value(details).expect("details serialize"),
        json!({
            "kind": "text",
            "summary": "read_file exact summary",
            "body": "edited\n",
        }),
    );
}

#[test]
fn legacy_text_details_show_their_body() {
    let details = shown_tool_details(json!({
        "kind": "text",
        "summary": "legacy summary",
        "body": "legacy display body",
    }));

    match details {
        ToolDetails::Text { summary, body } => {
            assert_eq!(summary, "legacy summary");
            assert_eq!(body, "legacy display body");
        }
        other => panic!("expected legacy text details, got {other:?}"),
    }
}

#[test]
fn a_malformed_text_reference_shows_the_results_text() {
    let details = shown_tool_details(json!({
        "kind": "text",
        "summary": "must not survive",
        "body_ref": {"source": "content_text", "append_newline": "yes"},
    }));
    assert_eq!(
        serde_json::to_value(details).expect("details serialize"),
        json!({"kind": "text", "summary": "edit_file", "body": "edited"})
    );
}

#[test]
fn a_malformed_compact_diff_shows_the_results_text() {
    let details = shown_tool_details(json!({
        "kind": "diff",
        "format": "display-v1",
        "path": "/tmp/x",
        "lines": ["not a canonical line"],
    }));

    match details {
        ToolDetails::Text { summary, body } => {
            assert_eq!(summary, "edit_file");
            assert_eq!(body, "edited");
        }
        other => panic!("expected text fallback, got {other:?}"),
    }
}

#[test]
fn a_sub_agents_entries_show_in_its_own_transcript() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head present")
    };

    {
        let mut view = AgentLog::sub(&mut log, user_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "reply".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    let shown = whole(&log.all());
    assert!(!shown.rows(AgentId::Sub(1)).is_empty());
    assert!(!shown.rows(AgentId::Main).is_empty());
}

#[test]
fn a_run_has_a_box_that_opens_with_its_task_and_closes_with_its_report() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head present")
    };

    {
        let mut view = AgentLog::sub(&mut log, user_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "reply".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    let shown = whole(&log.all());
    let sub = shown.sub_box(1);
    assert_eq!(sub.task, "subtask");
    assert_eq!(sub.status, SubAgentStatus::Done);
    assert!(sub.finished_at.is_some());
    assert_eq!(sub.report.as_deref(), Some("reply"));
    // What the run did is in its own transcript.
    assert_eq!(
        shown.lines(AgentId::Sub(1)),
        ["user: subtask", "assistant: reply", "usage 0+0"]
    );
}

/// Build a log with one blocking sub-agent run whose final assistant
/// message carries `stop_reason`, read whole.
fn subagent_log_with_stop_reason(stop_reason: StopReason) -> LogSnapshot {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head present")
    };

    {
        let mut view = AgentLog::sub(&mut log, user_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: "reply".into(),
                text_signature: None,
            })],
            stop_reason,
            ..AssistantMessage::empty()
        })))
        .expect("a");
    }

    log.all()
}

/// How the one run of `log` concluded, when nothing says it goes on.
fn shown_conclusion(log: &LogSnapshot) -> SubAgentStatus {
    whole(log).sub_box(1).status
}

/// Replay reads the run's outcome off its final message stop reason, so
/// a token-cap `Length` terminal reads as `Truncated`.
#[test]
fn a_run_that_ends_on_the_token_cap_shows_truncated() {
    let log = subagent_log_with_stop_reason(StopReason::Length);
    assert_eq!(shown_conclusion(&log), SubAgentStatus::Truncated);
}

/// A failed run's terminal message is persisted with `stop_reason ==
/// Error`, so replay reconstructs `Failed` without any dedicated
/// on-disk marker.
#[test]
fn a_run_that_ends_on_an_error_shows_failed() {
    let log = subagent_log_with_stop_reason(StopReason::Error);
    assert_eq!(shown_conclusion(&log), SubAgentStatus::Failed);
}

/// A run interrupted mid tool-loop leaves a `ToolUse` assistant message
/// as its last persisted terminal (it never reached a final answer).
/// Replay reconstructs `Failed`, matching the live path, which maps such
/// an interruption (an aborted turn) to `Failed`.
#[test]
fn a_run_interrupted_mid_tool_loop_shows_failed() {
    let log = subagent_log_with_stop_reason(StopReason::ToolUse);
    assert_eq!(shown_conclusion(&log), SubAgentStatus::Failed);
}

/// Two concurrent sub-agents, each cut after its tool result came back
/// and before the answer it would have written next. That is the
/// aborted-session shape: the run has no terminal assistant message.
///
/// `grouped` picks how the two runs interleave in append order. False
/// alternates them (`a` call, `b` call, `a` result, `b` result), true
/// keeps each run's pair contiguous (`a` call, `a` result, `b` call,
/// `b` result). Nothing else differs, so a difference in what replays
/// out of the two logs is one the interleaving alone caused.
fn log_with_two_aborted_subs(grouped: bool) -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let parent_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("run two checks")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head")
    };

    let mut heads = [
        log.append_subagent_spawn(
            1,
            parent_head.clone(),
            "first task",
            "agent",
            None,
            false,
            &sub_settings(),
            false,
        )
        .expect("spawn 1")
        .id,
        log.append_subagent_spawn(
            2,
            parent_head,
            "second task",
            "agent",
            None,
            false,
            &other_sub_settings(),
            false,
        )
        .expect("spawn 2")
        .id,
    ];

    let task = |n: usize| user_msg(&format!("task {n}"));
    let call = |n: usize| {
        AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![
                AssistantContent::Text(TextContent {
                    text: format!("on it {n}"),
                    text_signature: None,
                }),
                AssistantContent::ToolCall(ToolCall {
                    is_raw: false,
                    id: format!("call-{n}"),
                    name: "bash".into(),
                    arguments: json!({"command": "echo hi"}),
                }),
            ],
            stop_reason: StopReason::ToolUse,
            ..AssistantMessage::empty()
        }))
    };
    let result = |n: usize| tool_result_msg(&format!("call-{n}"), "bash", "hi", None);

    let steps: Vec<(usize, AgentMessage)> = if grouped {
        vec![
            (1, task(1)),
            (2, task(2)),
            (1, call(1)),
            (1, result(1)),
            (2, call(2)),
            (2, result(2)),
        ]
    } else {
        vec![
            (1, task(1)),
            (2, task(2)),
            (1, call(1)),
            (2, call(2)),
            (1, result(1)),
            (2, result(2)),
        ]
    };
    for (n, message) in steps {
        let head = heads[n - 1].clone();
        let mut view = AgentLog::sub(&mut log, head, n);
        view.add_message(message).expect("sub message");
        heads[n - 1] = view.head().expect("sub head");
    }

    (dir, log)
}

/// The conclusion each run's box ends on: the last `SubAgentEnd` per
/// sub, which is the one the reducer keeps. An interleaved run's
/// bracket opens and closes several times, so the earlier ones are
/// overwritten.
/// A run's outcome is a property of its own messages, so where another
/// agent's entries fall between them must not change it. Both runs here
/// were cut between inferences, with their tool calls answered, which
/// is the aborted-session shape that resumes `Completed` (the box stays
/// `Done`).
///
/// Bracket-scoped conclusion state fails this: the grouped log's second
/// run closes on a bracket holding its `ToolUse` assistant message and
/// reads as an interrupted tool loop, while the alternating log's
/// closes on one holding only its tool result.
#[test]
fn an_aborted_run_concludes_the_same_under_either_interleaving() {
    let expected = BTreeMap::from([(1, SubAgentStatus::Done), (2, SubAgentStatus::Done)]);
    for grouped in [false, true] {
        let (_dir, log) = log_with_two_aborted_subs(grouped);
        assert_eq!(
            whole(&log.all()).statuses(),
            expected,
            "full replay of the grouped={grouped} interleaving",
        );
    }
}

/// A normal multi-round sub-agent run has intermediate `ToolUse`
/// assistant messages but ends on `Stop`. The conclusion tracks the
/// last assistant message, so the trailing `Stop` wins and the run
/// reconstructs `Completed`, not `Failed`. This pins the overwrite
/// semantics the `ToolUse -> Failed` mapping relies on.
#[test]
fn a_tool_using_run_that_ends_in_stop_shows_done() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head present")
    };

    {
        let mut view = AgentLog::sub(&mut log, user_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
        // Intermediate tool-use inference (would map to Failed if it
        // were the terminal).
        view.add_message(AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: "let me check".into(),
                text_signature: None,
            })],
            stop_reason: StopReason::ToolUse,
            ..AssistantMessage::empty()
        })))
        .expect("tool-use turn");
        // Final answer.
        view.add_message(AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: "done".into(),
                text_signature: None,
            })],
            stop_reason: StopReason::Stop,
            ..AssistantMessage::empty()
        })))
        .expect("final turn");
    }

    assert_eq!(shown_conclusion(&log.all()), SubAgentStatus::Done);
}

#[test]
fn a_run_without_an_end_record_closes_when_main_resumes() {
    // A main turn that follows a sub-agent run must close the sub
    // (emit SubAgentEnd) before any of its own events appear. We
    // build the resuming main activity by appending to the user
    // thread head captured before the sub run.
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head present")
    };

    {
        let mut view = AgentLog::sub(&mut log, user_head.clone(), 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "reply".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    // Resume main activity after the sub run.
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "back on main".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    let shown = whole(&log.all());
    assert!(shown.open_subs.is_empty());
    // The box stands where the run started, before what main said after it.
    assert_eq!(
        shown.lines(AgentId::Main),
        [
            "user: hi",
            "assistant: delegating",
            "usage 0+0",
            "sub 1 Done: reply",
            "assistant: back on main",
            "usage 0+0",
        ]
    );
}

#[test]
fn a_result_whose_call_is_not_held_gets_a_generic_cell() {
    // A truncated/legacy log can carry a tool_result whose
    // tool_call_id was never seen on a preceding assistant
    // message. Replay still emits a sensible event with the
    // fallback "tool" name and an empty args object.
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    {
        let mut view = AgentLog::main(&mut log);
        // Insert the tool_result with no preceding tool_call.
        view.add_message(tool_result_msg("orphan", "", "body", None))
            .expect("orphan tr");
    }

    let shown = whole(&log.all());
    assert_eq!(shown.lines(AgentId::Main), ["tool tool orphan: done"]);
    let cell = shown.tool(AgentId::Main, "orphan");
    assert_eq!(cell.args, Value::Object(Default::default()));
}

/// [`usage_total`] is what a projection of the log has accumulated for
/// each agent at its end.
fn assert_usage_totals_agree(log: &ThreadLog) {
    let all = log.all();
    let mut fold = Fold::default();
    let mut out = Out {
        chat: &mut ChatState::new(fallback_settings()),
        lifecycle: &mut AgentLifecycle::default(),
        only: None,
        redraw: false,
    };
    fold.walk(&all, 1..u64::MAX, 0, &mut out);
    let projected = fold.usage;
    assert!(!projected.is_empty(), "the log reports usage");
    for (agent, usage) in projected {
        let total = all.usage_reported(agent);
        assert_eq!(
            (
                total.input,
                total.output,
                total.cache_write,
                total.cache_read
            ),
            (
                usage.input,
                usage.output,
                usage.cache_write,
                usage.cache_read
            ),
            "{agent:?}"
        );
    }
}

/// Build an assistant message whose persisted `usage` carries
/// the supplied per-turn token counts. The other identity
/// fields are left at their defaults — the replay path only
/// reads `content` and `usage`.
fn assistant_msg_with_usage(
    content: Vec<AssistantContent>,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> AgentMessage {
    AgentMessage::wire(Message::Assistant(AssistantMessage {
        content,
        usage: aj_models::types::Usage {
            input,
            output,
            cache_read,
            cache_write,
            ..aj_models::types::Usage::default()
        },
        ..AssistantMessage::empty()
    }))
}

/// Two persisted main-agent assistant messages produce two
/// synthesized `UsageUpdate` events. The first carries its
/// deltas against a zero accumulator; the second
/// carries its deltas against an accumulator equal to the
/// first message's contribution (live-agent ordering: emit
/// before adding into the accumulator).
#[test]
fn each_response_has_a_usage_row_with_the_total_before_it() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "first".into(),
                text_signature: None,
            })],
            100,
            50,
            20,
            5,
        ))
        .expect("turn 1");
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "second".into(),
                text_signature: None,
            })],
            200,
            70,
            30,
            10,
        ))
        .expect("turn 2");
    }

    let shown = whole(&log.all());
    let turn_usages = shown.usage(AgentId::Main);
    assert_eq!(turn_usages.len(), 2, "one usage row per response");

    let first = turn_usages[0];
    assert_eq!(first.turn_input, 100);
    assert_eq!(first.turn_output, 50);
    assert_eq!(first.turn_cache_read, 20);
    assert_eq!(first.turn_cache_write, 5);
    assert_eq!(first.accumulated_input, 0, "pre-add accumulator");
    assert_eq!(first.accumulated_output, 0);
    assert_eq!(first.accumulated_cache_read, 0);
    assert_eq!(first.accumulated_cache_write, 0);

    let second = turn_usages[1];
    assert_eq!(second.turn_input, 200);
    assert_eq!(second.turn_output, 70);
    assert_eq!(second.turn_cache_read, 30);
    assert_eq!(second.turn_cache_write, 10);
    // After the first turn was emitted the accumulator
    // absorbed the first turn's deltas; the second UsageUpdate
    // sees those as its `accumulated_*`.
    assert_eq!(second.accumulated_input, 100);
    assert_eq!(second.accumulated_output, 50);
    assert_eq!(second.accumulated_cache_read, 20);
    assert_eq!(second.accumulated_cache_write, 5);
}

/// A `Compaction` entry replays its reduced occupancy and its summarizer
/// usage, advancing the pre-add accumulator once.
#[test]
fn a_compaction_shows_reduced_occupancy_and_its_recorded_usage() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");

    let first_kept = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("old request")).expect("u0");
        // The retained assistant reports a large (pre-compaction)
        // prompt; after compaction this usage is stale.
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "old reply".into(),
                text_signature: None,
            })],
            100_000,
            10,
            0,
            0,
        ))
        .expect("a0");
        let kept = view.add_message(user_msg("recent request")).expect("u1");
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "recent reply".into(),
                text_signature: None,
            })],
            100_000,
            10,
            0,
            0,
        ))
        .expect("a1");
        kept.id
    };
    log.append_compaction(
        AgentId::Main,
        "PRICED SUMMARY".into(),
        first_kept,
        Vec::new(),
        50_000,
        Some(8_000),
        None,
        Usage {
            input: 7,
            output: 11,
            cache_write: 13,
            cache_read: 17,
            total_tokens: 48,
            ..Usage::default()
        },
    )
    .expect("append priced compaction");

    let shown = whole(&log.all());

    // A compaction shows as a checkpoint, not a textual notice.
    assert!(
        !shown
            .notices(AgentId::Main)
            .iter()
            .any(|text| text.contains("compact")),
        "a compaction shows as a checkpoint"
    );
    let rows = shown.rows(AgentId::Main).iter();
    let checkpoints: Vec<_> = rows
        .filter_map(|row| match &row.kind {
            EntryKind::Compaction(row) => Some(row),
            _ => None,
        })
        .collect();
    let [checkpoint] = &checkpoints[..] else {
        panic!("one checkpoint row: {checkpoints:?}");
    };
    // The stored summary shows, so a resumed session paints the same
    // collapsible row.
    assert_eq!(checkpoint.summary, "PRICED SUMMARY");
    assert_eq!(checkpoint.tokens_before, 50_000);
    // What the context holds after it is the number the host stored, and
    // the footer shows it in place of the last response's stale usage.
    assert_eq!(checkpoint.tokens_after, Some(8_000));
    assert_eq!(
        shown.chat.footers().context_usage(AgentId::Main).tokens,
        Some(8_000)
    );
    let updates = shown.usage(AgentId::Main);
    assert_eq!(updates.len(), 3, "two assistants plus the checkpoint");
    let checkpoint = updates.last().expect("checkpoint usage");
    assert_eq!(checkpoint.accumulated_input, 200_000);
    assert_eq!(checkpoint.accumulated_output, 20);
    assert_eq!(checkpoint.turn_input, 7);
    assert_eq!(checkpoint.turn_output, 11);
    assert_eq!(checkpoint.turn_cache_write, 13);
    assert_eq!(checkpoint.turn_cache_read, 17);
    assert_usage_totals_agree(&log);
}

/// A checkpoint stored without what it left, as one from before that was
/// stored or from an imported file is, shows no such number. Nothing is
/// estimated in its place, and the footer stays as the last response left
/// it until the next one reports.
#[test]
fn a_compaction_stored_without_tokens_after_shows_none_and_leaves_the_footer() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    let kept = {
        let mut view = AgentLog::main(&mut log);
        let kept = view.add_message(user_msg("request")).expect("u0");
        let text = AssistantContent::Text(TextContent {
            text: "reply".into(),
            text_signature: None,
        });
        view.add_message(assistant_msg_with_usage(vec![text], 70_000, 10, 0, 0))
            .expect("a0");
        kept.id
    };
    let usage = Usage::default();
    log.append_compaction(
        AgentId::Main,
        "S".into(),
        kept,
        vec![],
        70_000,
        None,
        None,
        usage,
    )
    .expect("append compaction");

    let shown = whole(&log.all());
    let mut rows = shown.rows(AgentId::Main).iter();
    let checkpoint = rows.find_map(|row| match &row.kind {
        EntryKind::Compaction(row) => Some(row),
        _ => None,
    });
    let checkpoint = checkpoint.expect("a checkpoint row");
    assert_eq!(checkpoint.tokens_before, 70_000);
    assert_eq!(checkpoint.tokens_after, None);
    assert_eq!(
        shown.chat.footers().context_usage(AgentId::Main).tokens,
        Some(70_000)
    );
}

/// Main and sub-agent assistants keep independent
/// accumulators. A main-agent turn that follows a sub-agent
/// turn must not inherit the sub-agent's totals (and vice
/// versa).
#[test]
fn main_and_sub_agent_usage_totals_are_separate() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "main".into(),
                text_signature: None,
            })],
            10,
            5,
            0,
            0,
        ))
        .expect("main turn");
        view.head().expect("head present")
    };

    {
        let mut view = AgentLog::sub(&mut log, user_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "sub".into(),
                text_signature: None,
            })],
            40,
            20,
            0,
            0,
        ))
        .expect("sub turn");
    }

    let shown = whole(&log.all());
    let main_turn = shown.usage(AgentId::Main)[0];
    let sub_turn = shown.usage(AgentId::Sub(1))[0];

    // Each agent's first turn has a zero accumulator — they
    // don't share state.
    assert_eq!(main_turn.accumulated_input, 0);
    assert_eq!(main_turn.turn_input, 10);
    assert_eq!(sub_turn.accumulated_input, 0);
    assert_eq!(sub_turn.turn_input, 40);
    assert_usage_totals_agree(&log);
}

/// Seed settings entries (preceding any message on their
/// thread) emit no Notice.
#[test]
fn seed_settings_entries_show_nothing() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");
    log.append(
        AgentId::Main,
        LogEntryKind::ModelChange {
            provider: "anthropic".into(),
            model_id: "claude-x".into(),
            context_window: 0,
        },
    )
    .expect("mc");
    log.append(
        AgentId::Main,
        LogEntryKind::ThinkingChange {
            level: "high".into(),
        },
    )
    .expect("tc");
    log.append(
        AgentId::Main,
        LogEntryKind::SpeedChange {
            speed: "fast".into(),
        },
    )
    .expect("sc");
    log.append(
        AgentId::Main,
        LogEntryKind::OracleModelChange {
            provider: "openai".into(),
            model_id: "oracle".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleThinkingChange {
            level: "off".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleSpeedChange {
            speed: "standard".into(),
        },
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::OracleVerbosityChange {
            verbosity: "default".into(),
        },
    )
    .unwrap();
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
    }

    let shown = whole(&log.all());
    let notices = shown.notices(AgentId::Main);
    assert!(
        notices.is_empty(),
        "seed settings entries are silent: {notices:#?}"
    );
}

#[test]
fn account_notices_follow_settings_gating_and_branch_selection() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create");
    log.set_system_prompt("p".into()).expect("root");
    let seed = log
        .append(
            AgentId::Main,
            LogEntryKind::AccountChange {
                provider: "openai".into(),
                account: Some("seed".into()),
            },
        )
        .expect("seed");
    let fork = AgentLog::main(&mut log)
        .add_message(user_msg("hi"))
        .expect("message");
    let abandoned = log
        .append(
            AgentId::Main,
            LogEntryKind::AccountChange {
                provider: "openai".into(),
                account: Some("abandoned".into()),
            },
        )
        .expect("sibling");
    let branch_id = log
        .fork(
            &fork.id,
            vec![LogEntryKind::AccountChange {
                provider: "openai".into(),
                account: Some("work <&界>".into()),
            }],
            None,
        )
        .unwrap();
    let mut branch = ThreadLog::open_thread(&persistence, log.session_id(), branch_id).unwrap();
    let first = EntryRef {
        id: branch.head().cloned().unwrap(),
        seq: branch.last_seq(),
    };
    let mut expected = vec![(first, "openai account: work <&界>.".to_string())];
    for (provider, account, label) in [
        ("anthropic", Some(""), "Unnamed account"),
        ("openai", None, "Provider default"),
    ] {
        let at = branch
            .append(
                AgentId::Main,
                LogEntryKind::AccountChange {
                    provider: provider.to_string(),
                    account: account.map(str::to_string),
                },
            )
            .expect("change");
        expected.push((at, format!("{provider} account: {label}.")));
    }
    branch
        .append(
            AgentId::Main,
            LogEntryKind::Message {
                message: user_msg("publish"),
            },
        )
        .expect("message");
    // The writer's positions are the ones published to the fork's clients.
    let stored = branch.client_read().block(None).unwrap();
    for (at, _) in &expected {
        let placed = stored
            .entries
            .entries
            .iter()
            .find(|row| row.entry.id == at.id)
            .unwrap();
        assert_eq!(at.seq, placed.seq);
    }
    let branch = ThreadLog::open_thread(&persistence, log.session_id(), branch_id).expect("resume");
    let all = whole(&branch.all());
    assert!(all.notice_of(&seed.id).is_none());
    assert!(all.notice_of(&abandoned.id).is_none());
    let texts: Vec<_> = expected.iter().map(|(_, text)| text.clone()).collect();
    assert_eq!(all.notices(AgentId::Main), texts);
    // A view that starts after the fork shows them too, each as the
    // notice of its own entry.
    let suffix = collect_read(
        branch.session_id(),
        branch.client_read(),
        Some(fork.seq),
        &BTreeSet::new(),
    );
    assert_eq!(suffix.notices(AgentId::Main), texts);
    for (at, expected_text) in expected {
        assert_eq!(suffix.notice_of(&at.id), Some(expected_text));
    }
}

#[test]
fn a_resumed_env_seed_shows_nothing() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let session_id = {
        let mut log = ThreadLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("sp");
        log.append(
            AgentId::Main,
            LogEntryKind::EnvChange {
                env: BTreeMap::from([
                    ("BEADS_ACTOR".to_string(), "azurite".to_string()),
                    ("SECRET_TOKEN".to_string(), "hunter2".to_string()),
                ]),
            },
        )
        .expect("env seed");
        {
            let mut view = AgentLog::main(&mut log);
            view.add_message(user_msg("hi")).expect("flush seed");
        }
        log.session_id().to_string()
    };
    let resumed = ThreadLog::resume(&persistence, &session_id).expect("resume");

    let shown = whole(&resumed.all());
    let lines = shown.lines(AgentId::Main);
    assert_eq!(
        lines.len(),
        1,
        "the env seed shows a row of its own: {lines:#?}"
    );
    assert!(lines[0].starts_with("user: "), "{lines:#?}");
    for value in ["azurite", "hunter2"] {
        assert!(
            !lines[0].contains(value),
            "env value {value:?} leaked into the transcript: {lines:#?}"
        );
    }
}

#[test]
fn env_edits_show_only_ascii_escaped_keys() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create");
    log.set_system_prompt("p".into()).expect("root");
    let legacy = log
        .append_legacy_meta(LogEntryKind::EnvChange {
            env: BTreeMap::from([("LEGACY".into(), "legacy-secret".into())]),
        })
        .expect("legacy baseline");
    let seed = log
        .append(
            AgentId::Main,
            LogEntryKind::EnvChange {
                env: BTreeMap::new(),
            },
        )
        .expect("seed");
    AgentLog::main(&mut log)
        .add_message(user_msg("hi"))
        .expect("publish");
    let edit = log
        .append(
            AgentId::Main,
            LogEntryKind::EnvChange {
                env: BTreeMap::from([("KEY\n\x1b\"é".into(), "edit-secret".into())]),
            },
        )
        .expect("edit");
    let clear = log
        .append(
            AgentId::Main,
            LogEntryKind::EnvChange {
                env: BTreeMap::new(),
            },
        )
        .expect("clear");
    let resumed = ThreadLog::resume(&persistence, log.session_id()).expect("resume");
    let shown = whole(&resumed.all());
    assert!(shown.notice_of(&legacy.id).is_none());
    assert!(shown.notice_of(&seed.id).is_none());
    let notices = shown.notices(AgentId::Main);
    assert_eq!(
        notices,
        [
            r#"Environment set to ["KEY\n\u{1b}\"\u{e9}"]."#,
            "Environment set to []."
        ]
    );
    assert!(
        notices
            .iter()
            .all(|text| text.is_ascii() && !text.contains('\n') && !text.contains('\x1b'))
    );
    for (entry, expected) in [(edit, &notices[0]), (clear, &notices[1])] {
        assert_eq!(shown.notice_of(&entry.id).as_ref(), Some(expected));
    }
    let transcript = shown.lines(AgentId::Main).join("\n");
    assert!(!transcript.contains("legacy-secret"));
    assert!(!transcript.contains("edit-secret"));
}

/// A settings entry recorded after a message on the same thread
/// emits exactly one Notice with the rendered text.
#[test]
fn mid_session_settings_entries_show_a_notice() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
    }
    log.append(
        AgentId::Main,
        LogEntryKind::ModelChange {
            provider: "openai".into(),
            model_id: "gpt-x".into(),
            context_window: 0,
        },
    )
    .expect("mc");
    log.append(
        AgentId::Main,
        LogEntryKind::ThinkingChange {
            level: "medium".into(),
        },
    )
    .expect("tc");
    log.append(
        AgentId::Main,
        LogEntryKind::SpeedChange {
            speed: "fast".into(),
        },
    )
    .expect("sc");

    let shown = whole(&log.all());
    assert_eq!(
        shown.notices(AgentId::Main),
        [
            "Model set to openai/gpt-x.",
            "Thinking effort set to medium.",
            "Speed set to fast.",
        ]
    );
}

/// A sub-agent run led by its `SubAgentSpawn` entry emits a
/// SubAgentStart carrying the recorded task and settings before
/// the first sub message, and stays silent (no notice) for the
/// spawn entry itself.
#[test]
fn a_spawn_entry_opens_the_box_with_its_task_mode_and_settings() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::ToolCall(ToolCall {
            id: "delegate".into(),
            is_raw: false,
            name: "agent".into(),
            arguments: json!({"task": "subtask", "description": "Review the changes"}),
        })]))
        .expect("a");
        view.head().expect("head present")
    };

    let settings = AgentSettings {
        context_window: 0,
        provider: "anthropic".into(),
        model_id: "claude-x".into(),
        thinking: "high".into(),
        thinking_display: String::new(),
        speed: "fast".into(),
        verbosity: "high".into(),
    };
    log.append_subagent_spawn(
        1,
        user_head,
        "subtask",
        "agent",
        Some("delegate"),
        true,
        &settings,
        false,
    )
    .expect("spawn entry");
    {
        let sub_head = log.latest_leaf(AgentId::Sub(1)).expect("sub leaf");
        let mut view = AgentLog::sub(&mut log, sub_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "reply".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    let shown = whole(&log.all());
    for agent in [AgentId::Main, AgentId::Sub(1)] {
        let notices = shown.notices(agent);
        assert!(
            notices.is_empty(),
            "a spawn entry shows no notice: {notices:#?}"
        );
    }
    let sub = shown.sub_box(1);
    assert_eq!(sub.task, "subtask");
    assert_eq!(sub.description.as_deref(), Some("Review the changes"));
    assert!(sub.background, "the spawn entry's background mode shows");
    assert_eq!(shown.sub_settings(1), settings);
    assert_eq!(sub.report.as_deref(), Some("reply"));
}

/// A foreground (blocking) spawn entry replays as foreground. Paired
/// with the background case above, this pins that replay reads the
/// entry's stored mode rather than hardcoding a value.
#[test]
fn a_foreground_spawn_entry_shows_as_foreground() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.head().expect("head present")
    };
    let settings = AgentSettings {
        context_window: 0,
        provider: "anthropic".into(),
        model_id: "claude-x".into(),
        thinking: "high".into(),
        thinking_display: String::new(),
        speed: "fast".into(),
        verbosity: "high".into(),
    };
    log.append_subagent_spawn(
        1, user_head, "subtask", "agent", None, false, &settings, false,
    )
    .expect("spawn entry");
    {
        let sub_head = log.latest_leaf(AgentId::Sub(1)).expect("sub leaf");
        let mut view = AgentLog::sub(&mut log, sub_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
    }

    let shown = whole(&log.all());
    assert!(!shown.sub_box(1).background);
}

/// A sub-agent run led by loose settings entries (no
/// `SubAgentSpawn`) still brackets sanely via the legacy path:
/// the seed entries stay silent, the start opens at the run's
/// first message with default settings, and the end carries the
/// report.
#[test]
fn a_run_led_by_settings_entries_opens_at_its_first_message() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head present")
    };

    // Seed the sub thread with a settings triple via raw
    // appends, then the task message and a reply.
    log.start_run(
        1,
        user_head,
        LogEntryKind::ModelChange {
            provider: "anthropic".into(),
            model_id: "claude-x".into(),
            context_window: 0,
        },
    )
    .expect("mc");
    let sub = AgentId::Sub(1);
    log.append(
        sub,
        LogEntryKind::ThinkingChange {
            level: "high".into(),
        },
    )
    .expect("tc");
    log.append(
        sub,
        LogEntryKind::SpeedChange {
            speed: "fast".into(),
        },
    )
    .expect("sc");
    {
        let sub_head = log.latest_leaf(sub).expect("sub leaf");
        let mut view = AgentLog::sub(&mut log, sub_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "reply".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    let shown = whole(&log.all());
    let notices = shown.notices(AgentId::Sub(1));
    assert!(
        notices.is_empty(),
        "sub-thread seed entries are silent: {notices:#?}"
    );
    let sub = shown.sub_box(1);
    assert_eq!(sub.task, "subtask");
    assert!(
        !sub.background,
        "a legacy log carries no mode, so foreground"
    );
    assert_eq!(shown.sub_settings(1), fallback_settings());
    assert_eq!(sub.report.as_deref(), Some("reply"));
}

/// Legacy logs whose sub threads lead with the task user
/// message still bracket sub runs; the synthesized
/// SubAgentStart falls back to empty / "off" / "standard".
#[test]
fn a_run_without_a_spawn_entry_shows_fallback_settings() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.head().expect("head present")
    };
    {
        let mut view = AgentLog::sub(&mut log, user_head, 1);
        view.add_message(user_msg("subtask")).expect("u");
    }

    let shown = whole(&log.all());
    let sub = shown.sub_box(1);
    assert_eq!(sub.task, "subtask");
    assert!(
        !sub.background,
        "a legacy log carries no mode, so foreground"
    );
    assert_eq!(shown.sub_settings(1), fallback_settings());
}

/// Build a log with a user thread and one foreground sub-agent run
/// that produces assistant text, a tool call, a tool result, and a
/// concluding report, then main resumes.
fn log_with_foreground_sub() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head")
    };

    let settings = AgentSettings {
        context_window: 0,
        provider: "anthropic".into(),
        model_id: "claude-x".into(),
        thinking: "high".into(),
        thinking_display: String::new(),
        speed: "fast".into(),
        verbosity: "default".into(),
    };
    log.append_subagent_spawn(
        1, user_head, "subtask", "agent", None, false, &settings, false,
    )
    .expect("spawn");
    {
        let sub_leaf = log.latest_leaf(AgentId::Sub(1)).expect("sub leaf");
        let mut view = AgentLog::sub(&mut log, sub_leaf, 1);
        view.add_message(user_msg("subtask")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "sub-call-1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "/tmp/s"}),
        })]))
        .expect("a tool call");
        view.add_message(tool_result_msg("sub-call-1", "read_file", "sub body", None))
            .expect("tr");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "final sub report".into(),
            text_signature: None,
        })]))
        .expect("a report");
    }

    // Main resumes after the sub run.
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "back on main".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    (dir, log)
}

/// Build a log whose sub-agent run interleaves with the parent's in
/// append order: a background sub takes a turn, main takes a turn
/// while it is still open, then the sub concludes and main
/// concludes. In append order the sub's entries straddle a main
/// entry, so full replay opens and closes the sub bracket twice.
fn log_with_background_sub() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let user_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head")
    };

    let settings = fallback_settings();
    let mut sub_head = log
        .append_subagent_spawn(
            1,
            user_head.clone(),
            "bg subtask",
            "agent",
            None,
            true,
            &settings,
            false,
        )
        .expect("spawn")
        .id;

    // First sub turn.
    sub_head = {
        let mut view = AgentLog::sub(&mut log, sub_head, 1);
        view.add_message(user_msg("bg subtask")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub step one".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("sub head")
    };

    // Main takes a turn while the background sub is still open, so
    // the sub's remaining entry lands after this one in append order.
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "main while bg runs".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    // Sub resumes and concludes.
    {
        let mut view = AgentLog::sub(&mut log, sub_head, 1);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "bg final report".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    // Main concludes.
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "main done".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    (dir, log)
}

fn sub_reports(shown: &Walked) -> Vec<String> {
    let boxes = shown.boxes().into_iter();
    boxes.filter_map(|sub| sub.report.clone()).collect()
}

/// A foreground sub run reports its final assistant text.
#[test]
fn a_foreground_run_reports_its_final_text() {
    let (_dir, log) = log_with_foreground_sub();
    let full = whole(&log.all());
    assert_eq!(sub_reports(&full), vec!["final sub report".to_string()]);
}

/// A background sub whose entries interleave with the parent's keeps
/// one bracket and reports once, with its final text.
#[test]
fn an_interleaved_background_run_reports_once() {
    let (_dir, log) = log_with_background_sub();
    let full = whole(&log.all());
    assert_eq!(sub_reports(&full), vec!["bg final report".to_string()]);
}

/// The text of every prompt and response in `agent`'s transcript, in
/// order.
fn agent_texts(shown: &Walked, agent: AgentId) -> Vec<String> {
    let lines = shown.lines(agent).into_iter();
    lines
        .filter_map(|line| {
            let text = line.strip_prefix("user: ");
            let text = text.or_else(|| line.strip_prefix("assistant: "));
            text.map(str::to_string)
        })
        .collect()
}

/// The text of every prompt, of every agent the view shows.
fn user_texts(shown: &Walked) -> Vec<String> {
    let mut agents: Vec<AgentId> = shown.chat.transcripts.keys().copied().collect();
    agents.sort_by_key(|agent| match agent {
        AgentId::Main => 0,
        AgentId::Sub(n) => n + 1,
    });
    let lines = agents.into_iter().flat_map(|agent| shown.lines(agent));
    lines
        .filter_map(|line| line.strip_prefix("user: ").map(str::to_string))
        .collect()
}

#[test]
fn a_sibling_branch_does_not_show() {
    // Two user thread threads off a common parent. Replay must
    // project only the thread the head is on, not the sibling. This
    // pins the concurrent-writer interleaving fix.
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let common = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("common")).expect("common").id
    };

    // Branch A off the common parent.
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("alpha")).expect("alpha");
    }
    let alpha = log.head().cloned().expect("alpha head");

    // Rewind and grow thread B off the same parent (a sibling on disk).
    let beta = log
        .fork(
            &common,
            vec![LogEntryKind::Message {
                message: user_msg("beta"),
            }],
            None,
        )
        .unwrap();
    let events = whole(&log.all());
    assert_eq!(log.head(), Some(&alpha));
    assert_eq!(
        user_texts(&events),
        vec!["common".to_string(), "alpha".to_string()]
    );
    let events = whole(
        &ThreadLog::open_thread(&persistence, log.session_id(), beta)
            .unwrap()
            .all(),
    );
    assert_eq!(
        user_texts(&events),
        vec!["common".to_string(), "beta".to_string()]
    );
}

#[test]
fn a_run_on_the_branch_shows_and_one_on_an_abandoned_branch_does_not() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let common = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("common")).expect("common").id
    };

    // Branch A: an assistant message that spawns sub-agent 1.
    let a_a = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "thread A".into(),
            text_signature: None,
        })]))
        .expect("a")
        .id
    };
    let spawn_a = log
        .append_subagent_spawn(
            1,
            a_a.clone(),
            "sub A task",
            "agent",
            None,
            false,
            &fallback_settings(),
            false,
        )
        .expect("spawn 1")
        .id;
    {
        let mut view = AgentLog::sub(&mut log, spawn_a, 1);
        view.add_message(user_msg("sub A prompt")).expect("sub a u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub A report".into(),
            text_signature: None,
        })]))
        .expect("sub a a");
    }

    // Branch B off the common parent: another assistant message spawns sub 2.
    let branch_id = log
        .fork(
            &common,
            vec![LogEntryKind::Message {
                message: assistant_msg(vec![AssistantContent::Text(TextContent {
                    text: "thread B".into(),
                    text_signature: None,
                })]),
            }],
            None,
        )
        .unwrap();
    let mut branch = ThreadLog::open_thread(&persistence, log.session_id(), branch_id).unwrap();
    let a_b = branch.head().cloned().unwrap();
    let _spawn_b = branch
        .append_subagent_spawn(
            2,
            a_b,
            "sub B task",
            "agent",
            None,
            false,
            &fallback_settings(),
            false,
        )
        .expect("spawn 2")
        .id;
    {
        let agent = AgentId::Sub(2);
        branch
            .append(
                agent,
                LogEntryKind::Message {
                    message: user_msg("sub B prompt"),
                },
            )
            .expect("sub b u");
        branch
            .append(
                agent,
                LogEntryKind::Message {
                    message: assistant_msg(vec![AssistantContent::Text(TextContent {
                        text: "sub B report".into(),
                        text_signature: None,
                    })]),
                },
            )
            .expect("sub b a");
    }

    // Active path is thread A: sub 1 replays, sub 2 does not.
    assert_eq!(log.head(), Some(&a_a));
    let events = whole(&log.all());

    let started = |n: usize| events.boxes().iter().any(|sub| sub.child == n);
    assert!(started(1), "sub anchored on the active path is included");
    assert!(
        !started(2),
        "sub anchored on an abandoned thread is excluded"
    );
    assert!(
        events.rows(AgentId::Sub(2)).is_empty(),
        "nothing of Sub(2) leaks in"
    );
}

#[test]
fn two_runs_of_one_number_on_two_branches_are_told_apart() {
    // Two concurrent writers that both resume before spawning can
    // mint the SAME `Sub(1)` id on different threads (the counter is
    // seeded from `max_agent_id` at resume). Inclusion must key on
    // the sub's parent chain, not its id: only the run anchored on
    // the active thread may replay, even though the abandoned run
    // carries the same id.
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let common = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("common")).expect("common").id
    };

    // Branch A: an assistant message spawns sub-agent 1.
    let a_a = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "thread A".into(),
            text_signature: None,
        })]))
        .expect("a")
        .id
    };
    let spawn_a = log
        .append_subagent_spawn(
            1,
            a_a.clone(),
            "sub A task",
            "agent",
            None,
            false,
            &fallback_settings(),
            false,
        )
        .expect("spawn A")
        .id;
    {
        let mut view = AgentLog::sub(&mut log, spawn_a, 1);
        view.add_message(user_msg("sub A prompt")).expect("sub a u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub A report".into(),
            text_signature: None,
        })]))
        .expect("sub a a");
    }

    // Branch B off the common parent: another assistant message spawns a
    // sub-agent reusing the SAME id 1, the collision this test pins.
    let branch_id = log
        .fork(
            &common,
            vec![LogEntryKind::Message {
                message: assistant_msg(vec![AssistantContent::Text(TextContent {
                    text: "thread B".into(),
                    text_signature: None,
                })]),
            }],
            None,
        )
        .unwrap();
    let mut branch = ThreadLog::open_thread(&persistence, log.session_id(), branch_id).unwrap();
    let a_b = branch.head().cloned().unwrap();
    let _spawn_b = branch
        .append_subagent_spawn(
            1,
            a_b,
            "sub B task",
            "agent",
            None,
            false,
            &fallback_settings(),
            false,
        )
        .expect("spawn B")
        .id;
    {
        let agent = AgentId::Sub(1);
        branch
            .append(
                agent,
                LogEntryKind::Message {
                    message: user_msg("sub B prompt"),
                },
            )
            .expect("sub b u");
        branch
            .append(
                agent,
                LogEntryKind::Message {
                    message: assistant_msg(vec![AssistantContent::Text(TextContent {
                        text: "sub B report".into(),
                        text_signature: None,
                    })]),
                },
            )
            .expect("sub b a");
    }

    // Head on thread A: only thread A's sub run replays, even though
    // the abandoned thread B run shares the id `Sub(1)`.
    assert_eq!(log.head(), Some(&a_a));
    let events = whole(&log.all());

    // Exactly one box, with thread A's task.
    let boxes = events.boxes();
    let starts: Vec<&str> = boxes.iter().map(|sub| sub.task.as_str()).collect();
    assert_eq!(starts, vec!["sub A task"], "only thread A's sub starts");

    // Every Sub(1) message comes from thread A, none from thread B.
    let sub_text = agent_texts(&events, AgentId::Sub(1));
    assert!(
        sub_text.iter().any(|t| t == "sub A prompt"),
        "thread A sub prompt replays: {sub_text:?}"
    );
    assert!(
        sub_text.iter().any(|t| t == "sub A report"),
        "thread A sub report replays: {sub_text:?}"
    );
    assert!(
        !sub_text.iter().any(|t| t.contains("sub B")),
        "colliding-id sub on the abandoned thread must not leak: {sub_text:?}"
    );
}

#[test]
fn a_run_without_a_spawn_entry_on_the_branch_shows() {
    // A legacy sub thread leads with the task user message (no
    // SubAgentSpawn root). Anchored on the active path, it must
    // still be included.
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("common")).expect("common");
    }
    let a1 = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a")
        .id
    };
    // Legacy sub thread: first entry is the task user message,
    // anchored at the active-path assistant message.
    {
        let mut view = AgentLog::sub(&mut log, a1, 1);
        view.add_message(user_msg("legacy sub task"))
            .expect("sub u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "legacy sub report".into(),
            text_signature: None,
        })]))
        .expect("sub a");
    }

    let events = whole(&log.all());
    assert_eq!(
        events.statuses().keys().copied().collect::<Vec<_>>(),
        [1],
        "legacy sub anchored on the path is included"
    );
    assert!(
        events
            .lines(AgentId::Sub(1))
            .iter()
            .any(|line| line.starts_with("user: ")),
        "the legacy sub's task message shows"
    );
}

/// A log that exercises every projection shape the durable tagging
/// rules care about, with a sub-agent run left open at end of log.
///
/// Positions, which the suffix tests use as cursors:
/// 1 system prompt, 2 seed model change, 3 user, 4 assistant with a
/// tool call, 5 tool result, 6 mid-session thinking change,
/// 7 assistant, 8 compaction, 9 sub-agent spawn root, 10 sub user,
/// 11 sub assistant.
fn open_sub_log() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("system prompt");
    log.append(
        AgentId::Main,
        LogEntryKind::ModelChange {
            provider: "anthropic".into(),
            model_id: "claude-x".into(),
            context_window: 0,
        },
    )
    .expect("seed model change");
    let first_kept = {
        let mut view = AgentLog::main(&mut log);
        let user = view.add_message(user_msg("hi")).expect("user msg");
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::ToolCall(ToolCall {
                is_raw: false,
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "/tmp/x"}),
            })],
            10,
            5,
            0,
            0,
        ))
        .expect("assistant with tool call");
        view.add_message(tool_result_msg("call-1", "read_file", "body", None))
            .expect("tool result");
        user.id
    };
    log.append(
        AgentId::Main,
        LogEntryKind::ThinkingChange {
            level: "high".into(),
        },
    )
    .expect("mid-session thinking change");
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "done".into(),
                text_signature: None,
            })],
            20,
            7,
            0,
            0,
        ))
        .expect("second assistant");
    }
    log.append_compaction(
        AgentId::Main,
        "summary".into(),
        first_kept,
        Vec::new(),
        500,
        None,
        None,
        aj_models::types::Usage::default(),
    )
    .expect("compaction");
    let parent_head = log.head().cloned().expect("head present");
    let spawn = log
        .append_subagent_spawn(
            1,
            parent_head,
            "do thing",
            "oracle",
            None,
            true,
            &sub_settings(),
            false,
        )
        .expect("spawn root");
    {
        let mut view = AgentLog::sub(&mut log, spawn.id, 1);
        view.add_message(user_msg("subtask")).expect("sub user");
        view.add_message(assistant_msg_with_usage(
            vec![AssistantContent::Text(TextContent {
                text: "sub reply".into(),
                text_signature: None,
            })],
            3,
            2,
            0,
            0,
        ))
        .expect("sub assistant");
    }
    (dir, log)
}

/// The settings snapshot the spawn root of `open_sub_log` carries.
/// Deliberately distinct from `fallback_settings` so a
/// re-synthesized start can be told apart from a synthesized one.
fn sub_settings() -> AgentSettings {
    AgentSettings {
        context_window: 0,
        provider: "anthropic".to_string(),
        model_id: "claude-sub".to_string(),
        thinking: "medium".to_string(),
        thinking_display: String::new(),
        speed: "fast".to_string(),
        verbosity: "low".to_string(),
    }
}

/// A second settings snapshot, so a log with two concurrent runs can
/// tell each run's remembered start from the other's.
fn other_sub_settings() -> AgentSettings {
    AgentSettings {
        context_window: 0,
        provider: "openai".to_string(),
        model_id: "gpt-sub".to_string(),
        thinking: "high".to_string(),
        thinking_display: String::new(),
        speed: "standard".to_string(),
        verbosity: "high".to_string(),
    }
}

/// Two background sub-agents spawned in one parent turn, interleaving
/// with each other and with the parent in append order.
///
/// Positions: 1 system prompt, 2 user, 3 parent assistant,
/// 4 spawn root of sub 1, 5 spawn root of sub 2, 6 sub-1 user, 7
/// sub-2 user, 8 sub-1 assistant, 9 parent assistant, 10 sub-2
/// assistant, 11 sub-1 report, 12 sub-2 report.
fn log_with_two_background_subs() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let parent_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating twice".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head")
    };

    let mut first = log
        .append_subagent_spawn(
            1,
            parent_head.clone(),
            "first bg task",
            "agent",
            None,
            true,
            &sub_settings(),
            false,
        )
        .expect("spawn 1")
        .id;
    let mut second = log
        .append_subagent_spawn(
            2,
            parent_head,
            "second bg task",
            "agent",
            None,
            true,
            &other_sub_settings(),
            false,
        )
        .expect("spawn 2")
        .id;

    first = {
        let mut view = AgentLog::sub(&mut log, first, 1);
        view.add_message(user_msg("first bg task"))
            .expect("sub 1 u");
        view.head().expect("sub 1 head")
    };
    second = {
        let mut view = AgentLog::sub(&mut log, second, 2);
        view.add_message(user_msg("second bg task"))
            .expect("sub 2 u");
        view.head().expect("sub 2 head")
    };
    first = {
        let mut view = AgentLog::sub(&mut log, first, 1);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub one step".into(),
            text_signature: None,
        })]))
        .expect("sub 1 step");
        view.head().expect("sub 1 head")
    };

    // The parent takes a turn while both subs are open, so each sub's
    // remaining entries land after it in append order.
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "main while both run".into(),
            text_signature: None,
        })]))
        .expect("a");
    }

    second = {
        let mut view = AgentLog::sub(&mut log, second, 2);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub two step".into(),
            text_signature: None,
        })]))
        .expect("sub 2 step");
        view.head().expect("sub 2 head")
    };
    {
        let mut view = AgentLog::sub(&mut log, first, 1);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub one report".into(),
            text_signature: None,
        })]))
        .expect("sub 1 report");
    }
    {
        let mut view = AgentLog::sub(&mut log, second, 2);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub two report".into(),
            text_signature: None,
        })]))
        .expect("sub 2 report");
    }

    (dir, log)
}

/// A legacy sub-agent run: no `SubAgentSpawn` root, the sub thread
/// leads with its task user message.
///
/// Positions: 1 system prompt, 2 user, 3 parent assistant,
/// 4 sub user, 5 sub assistant.
fn log_with_legacy_sub() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let parent_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head")
    };
    {
        let mut view = AgentLog::sub(&mut log, parent_head, 1);
        view.add_message(user_msg("legacy subtask")).expect("sub u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "legacy report".into(),
            text_signature: None,
        })]))
        .expect("sub a");
    }

    (dir, log)
}

/// A user thread thread point with an abandoned sibling, head left on
/// the active thread.
///
/// Positions: 1 system prompt, 2 user "common", 3 active
/// assistant, 4 abandoned user, 5 abandoned assistant, 6 active user,
/// 7 active assistant. Entries 4 and 5 are off the head's path, so
/// the projection skips them and its tagged positions have a gap in
/// the middle rather than only at the front.
fn log_with_abandoned_sibling_branch() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let common = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("common")).expect("common").id
    };
    let active = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "active reply".into(),
            text_signature: None,
        })]))
        .expect("active reply")
        .id
    };

    log.fork(
        &common,
        vec![
            LogEntryKind::Message {
                message: user_msg("abandoned"),
            },
            LogEntryKind::Message {
                message: assistant_msg(vec![AssistantContent::Text(TextContent {
                    text: "abandoned reply".into(),
                    text_signature: None,
                })]),
            },
        ],
        None,
    )
    .unwrap();
    assert_eq!(log.head(), Some(&active));
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("more")).expect("more");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "final reply".into(),
            text_signature: None,
        })]))
        .expect("final reply");
    }

    (dir, log)
}

fn reused_call_log() -> (TempDir, ThreadLog) {
    let (dir, mut log) = tool_batch_log();
    let mut view = AgentLog::main(&mut log);
    view.add_message(AgentMessage::wire(Message::Assistant(
        crate::test_support::calling("", "call-1", "bash", json!({"command": "ls"})),
    )))
    .unwrap();
    view.add_message(tool_result_msg("call-1", "bash", "listing", None))
        .unwrap();
    (dir, log)
}

#[test]
fn reusing_a_call_id_preserves_both_results() {
    let (_dir, log) = reused_call_log();
    let shown = collect_suffix(&log, None, &BTreeSet::new());
    let results = shown.results(AgentId::Main);
    assert_eq!(results.len(), 4);
    assert_eq!(results[0], ("call-1".into(), "body 1".into()));
    assert_eq!(results[3], ("call-1".into(), "listing".into()));
}

/// One assistant message carrying three tool calls, followed by the
/// three tool results in the order the calls finished, which is not the
/// order of the calls.
///
/// Positions: 1 system prompt, 2 user, 3 assistant with the
/// batch, 4/5/6 the results of calls 2, 3 and 1.
fn tool_batch_log() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("read three files")).expect("u");
        view.add_message(assistant_msg(
            (1..=3)
                .map(|n| {
                    AssistantContent::ToolCall(ToolCall {
                        is_raw: false,
                        id: format!("call-{n}"),
                        name: "read_file".into(),
                        arguments: json!({"path": format!("/tmp/{n}")}),
                    })
                })
                .collect(),
        ))
        .expect("a");
        for n in [2, 3, 1] {
            view.add_message(tool_result_msg(
                &format!("call-{n}"),
                "read_file",
                &format!("body {n}"),
                None,
            ))
            .expect("tool result");
        }
    }
    (dir, log)
}

/// A settings change on a sub-agent's own thread, mid-run.
///
/// Positions: 1 system prompt, 2 user, 3 parent assistant,
/// 4 spawn root, 5 sub user, 6 sub assistant, 7 sub thinking change,
/// 8 sub assistant.
/// A run with no end record, the main agent going on after it, and then
/// a settings change of the sub-agent as the run's last entry. The run
/// ended where its messages stop: the settings entry does not carry it on.
fn log_with_settings_after_an_unrecorded_run() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");
    let text = |text: &str| {
        assistant_msg(vec![AssistantContent::Text(TextContent {
            text: text.into(),
            text_signature: None,
        })])
    };

    let parent_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(text("delegating")).expect("a");
        view.head().expect("head")
    };
    let sub_head = log
        .append_subagent_spawn(
            1,
            parent_head,
            "subtask",
            "agent",
            None,
            false,
            &sub_settings(),
            false,
        )
        .expect("spawn root")
        .id;
    {
        let mut view = AgentLog::sub(&mut log, sub_head, 1);
        view.add_message(user_msg("subtask")).expect("sub u");
        view.add_message(text("working")).expect("sub a");
    }
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("and then")).expect("u");
        view.add_message(text("moving on")).expect("a");
    }
    log.append(
        AgentId::Sub(1),
        LogEntryKind::ThinkingChange {
            level: "high".into(),
        },
    )
    .expect("sub thinking change");
    {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("last")).expect("u");
        view.add_message(text("done")).expect("a");
    }
    (dir, log)
}

fn log_with_sub_settings_change() -> (TempDir, ThreadLog) {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");

    let parent_head = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("hi")).expect("u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "delegating".into(),
            text_signature: None,
        })]))
        .expect("a");
        view.head().expect("head")
    };
    let sub_head = log
        .append_subagent_spawn(
            1,
            parent_head,
            "subtask",
            "agent",
            None,
            false,
            &sub_settings(),
            false,
        )
        .expect("spawn root")
        .id;
    {
        let mut view = AgentLog::sub(&mut log, sub_head, 1);
        view.add_message(user_msg("subtask")).expect("sub u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "working".into(),
            text_signature: None,
        })]))
        .expect("sub a");
    }
    log.append(
        AgentId::Sub(1),
        LogEntryKind::ThinkingChange {
            level: "high".into(),
        },
    )
    .expect("sub thinking change");
    {
        let leaf = log.latest_leaf(AgentId::Sub(1)).expect("sub leaf");
        let mut view = AgentLog::sub(&mut log, leaf, 1);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "sub report".into(),
            text_signature: None,
        })]))
        .expect("sub report");
    }

    (dir, log)
}

/// The sub-agents a view is told still run.
fn live(ids: impl IntoIterator<Item = usize>) -> BTreeSet<usize> {
    ids.into_iter().collect()
}

/// The kind of each row of `agent`'s transcript: the first word of its
/// line.
fn kinds(shown: &Walked, agent: AgentId) -> Vec<String> {
    let lines = shown.lines(agent).into_iter();
    lines
        .map(|line| {
            line.split([' ', ':'])
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// The boxes a view shows, in the order they stand in the main agent's
/// transcript: the run, its task, whether it is a background run, and the
/// settings its footer shows.
fn starts(shown: &Walked) -> Vec<(usize, String, bool, AgentSettings)> {
    let boxes = shown.boxes().into_iter();
    boxes
        .map(|sub| {
            let settings = shown.sub_settings(sub.child);
            (sub.child, sub.task.clone(), sub.background, settings)
        })
        .collect()
}

/// The canonical form of what a view shows.
fn canonical(shown: &Walked) -> crate::test_support::CanonicalState {
    crate::test_support::CanonicalState::of_reduced(&shown.chat, &shown.lifecycle)
}

/// A client that is given a short session's block and one that holds
/// the whole session show the same, and every run is closed when none
/// goes on.
fn assert_block_shows_like_the_whole(log: &ThreadLog, label: &str) {
    let backfill = collect_suffix(log, None, &BTreeSet::new());
    crate::test_support::assert_canonical_eq(
        &canonical(&backfill),
        &canonical(&whole(&log.all())),
        label,
    );
    assert!(
        backfill.open_subs.is_empty(),
        "with no live runs every box is closed ({label})"
    );
}

#[test]
fn a_block_with_no_live_runs_shows_like_the_whole_session() {
    let fixtures: Vec<(&str, (TempDir, ThreadLog))> = vec![
        ("seeded main-thread", seeded_log()),
        ("foreground sub", log_with_foreground_sub()),
        ("background sub", log_with_background_sub()),
        ("two background subs", log_with_two_background_subs()),
        ("legacy sub", log_with_legacy_sub()),
        (
            "abandoned sibling thread",
            log_with_abandoned_sibling_branch(),
        ),
        ("sub-thread settings change", log_with_sub_settings_change()),
        ("tool batch", tool_batch_log()),
        ("open sub", open_sub_log()),
    ];
    for (label, (_dir, log)) in &fixtures {
        assert_block_shows_like_the_whole(log, label);
    }
}

#[test]
fn a_fork_shows_only_recorded_sub_agent_conclusions() {
    let (_dir, mut log) = open_sub_log();
    // Show the same parent prefix in a different user thread, first with
    // the fork point before the end record and then after it.
    let fork = aj_session::ThreadId::now_v7();
    let inherited = |log: &ThreadLog| {
        let block = log.client_read().block(None).unwrap();
        let mut view = ClientView::new(log.session_id().to_owned(), &block.start.unwrap());
        view.hold(block.entries).unwrap();
        let mut chat = empty_chat();
        chat.bound_thread = Some(fork);
        let mut lifecycle = AgentLifecycle::default();
        let _ = view
            .show(&mut chat, &mut lifecycle, &BTreeSet::new())
            .unwrap();
        assert!(!view.settle(&mut chat, &live([1])).0);
        Walked::of(chat, lifecycle)
    };
    let before = inherited(&log);
    let sub = before.sub_box(1);
    assert_eq!(sub.status, SubAgentStatus::AtFork);
    assert!(sub.finished_at.is_none());
    assert!(sub.report.is_none());
    assert!(sub.running_activity().is_none());
    assert!(
        before
            .chat
            .agents()
            .iter()
            .find(|row| row.id == AgentId::Sub(1))
            .unwrap()
            .runtime
            .is_none()
    );
    assert!(
        before
            .lines(AgentId::Sub(1))
            .join("\n")
            .contains("sub reply")
    );

    log.append_subagent_end(1, SubAgentConclusion::Failed, "failed after reply", None)
        .unwrap();
    let after = inherited(&log);
    let sub = after.sub_box(1);
    assert_eq!(sub.status, SubAgentStatus::Failed);
    assert_eq!(sub.report.as_deref(), Some("failed after reply"));
}

#[test]
fn a_live_runs_box_is_left_open() {
    let (_dir, log) = open_sub_log();
    let closed = whole(&log.all());
    let backfill = collect_suffix(&log, None, &live([1]));

    // A view of a session whose runs are over closes the box where the
    // entries end. One of a live session must not, because the run's end
    // is still coming.
    assert!(closed.sub_box(1).finished_at.is_some());
    let open = backfill.sub_box(1);
    assert_eq!(open.status, SubAgentStatus::Running);
    assert!(open.finished_at.is_none());
    // Everything else shows alike.
    assert_eq!(
        kinds(&backfill, AgentId::Main),
        kinds(&closed, AgentId::Main)
    );
    assert_eq!(
        backfill.lines(AgentId::Sub(1)),
        closed.lines(AgentId::Sub(1))
    );
    assert_eq!(backfill.open_subs, live([1]));
}

/// A background sub-agent's entries straddle its parent's, so closing
/// every open run on an agent transition would fabricate a
/// `SubAgentEnd` for a run that is still going and then re-open its
/// bracket from the legacy fallback.
#[test]
fn a_live_background_runs_box_stays_open_across_parent_entries() {
    let (_dir, log) = log_with_background_sub();
    let backfill = collect_suffix(&log, None, &live([1]));

    // The run has one box, and it is not concluded.
    let sub = backfill.sub_box(1);
    assert_eq!(sub.status, SubAgentStatus::Running);
    assert!(
        sub.finished_at.is_none(),
        "a live run is never concluded by the view"
    );
    // The parent's interleaved turn shows too, around the open box.
    let main = kinds(&backfill, AgentId::Main);
    let at = main.iter().position(|kind| kind == "sub").unwrap();
    assert!(
        main[at + 1..].iter().any(|kind| kind == "assistant"),
        "{main:?}"
    );
    assert_eq!(backfill.open_subs, live([1]));
}

#[test]
fn two_live_background_runs_both_stay_open_with_their_real_starts() {
    let (_dir, log) = log_with_two_background_subs();
    let backfill = collect_suffix(&log, None, &live([1, 2]));

    let running = BTreeMap::from([(1, SubAgentStatus::Running), (2, SubAgentStatus::Running)]);
    assert_eq!(
        backfill.statuses(),
        running,
        "neither live run is concluded"
    );
    assert_eq!(
        starts(&backfill),
        vec![
            (1, "first bg task".to_string(), true, sub_settings()),
            (2, "second bg task".to_string(), true, other_sub_settings()),
        ],
        "each run keeps its spawn entry's task, mode and settings"
    );
    assert_eq!(backfill.open_subs, live([1, 2]));
}

/// A finished background run whose entries interleave with its
/// parent's and another run's has one bracket, opened by its spawn root.
#[test]
fn an_interleaved_finished_background_run_has_one_box() {
    let (_dir, log) = log_with_two_background_subs();
    let backfill = collect_suffix(&log, None, &BTreeSet::new());

    assert_eq!(
        starts(&backfill),
        vec![
            (1, "first bg task".to_string(), true, sub_settings()),
            (2, "second bg task".to_string(), true, other_sub_settings()),
        ],
        "the interleaving opens no second box for either run"
    );
}

/// A run that recorded its end projects that entry as its one
/// `SubAgentEnd`, under the entry's position and with what the parent
/// was handed. A later prompt to the sub-agent continues its thread and
/// brackets nothing, whether or not that turn is still running.
#[test]
fn a_recorded_end_closes_the_box_for_good() {
    let (_dir, mut log) = log_with_foreground_sub();
    log.append_subagent_end(
        1,
        SubAgentConclusion::Failed,
        "sub-agent failed: boom",
        None,
    )
    .expect("append the end")
    .expect("the sub has a thread");
    AgentLog::main(&mut log)
        .add_message(user_msg("thanks"))
        .expect("u");
    let leaf = log.latest_leaf(AgentId::Sub(1)).expect("leaf");
    AgentLog::sub(&mut log, leaf, 1)
        .add_message(user_msg("keep going"))
        .expect("the side thread");

    for live in [BTreeSet::new(), live([1])] {
        let backfill = collect_suffix(&log, None, &live);
        let sub = backfill.sub_box(1);
        assert!(sub.finished_at.is_some());
        assert_eq!(sub.status, SubAgentStatus::Failed);
        assert_eq!(sub.report.as_deref(), Some("sub-agent failed: boom"));
        assert!(backfill.open_subs.is_empty());
    }
}

/// A run without an end record, one recorded before those existed or
/// dropped with its parent's cancelled turn, is concluded from where
/// its messages stop, for every run the caller does not name as live.
#[test]
fn a_finished_run_is_still_concluded() {
    let (_dir, log) = log_with_foreground_sub();
    let backfill = collect_suffix(&log, None, &BTreeSet::new());

    let sub = backfill.sub_box(1);
    assert!(sub.finished_at.is_some());
    assert_eq!(sub.status, SubAgentStatus::Done);
    assert_eq!(sub.report.as_deref(), Some("final sub report"));
    assert!(backfill.open_subs.is_empty());
}

/// A cursor inside a live run whose bracket has already survived an
/// interleaved parent entry re-synthesizes the start from the spawn
/// root the run remembers, not from the legacy fallback.
#[test]
fn a_view_from_inside_an_interleaved_live_run_opens_its_box_from_its_spawn() {
    let (_dir, log) = log_with_two_background_subs();
    // Position 9 is the parent's interleaved turn: both runs opened
    // below it and both continue above it.
    let backfill = collect_suffix(&log, Some(9), &live([1, 2]));

    assert_eq!(
        starts(&backfill),
        vec![
            (2, "second bg task".to_string(), true, other_sub_settings()),
            (1, "first bg task".to_string(), true, sub_settings()),
        ],
        "each run's box opens from its own spawn entry, where the run's \
         first shown entry is"
    );
    let running = BTreeMap::from([(1, SubAgentStatus::Running), (2, SubAgentStatus::Running)]);
    assert_eq!(backfill.statuses(), running);
    assert_eq!(backfill.open_subs, live([1, 2]));
}

#[test]
fn a_view_from_the_last_position_shows_nothing() {
    let (_dir, log) = open_sub_log();
    let snapshot = log.all();
    let backfill = collect_suffix(&log, Some(snapshot.last_seq()), &live([1]));
    assert!(backfill.lines(AgentId::Main).is_empty());
    assert!(backfill.lines(AgentId::Sub(1)).is_empty());
    assert!(backfill.boxes().is_empty());
}

#[test]
fn an_empty_log_shows_nothing() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let log = ThreadLog::create(&persistence).expect("create log");
    let backfill = collect_suffix(&log, None, &BTreeSet::new());
    assert!(backfill.lines(AgentId::Main).is_empty());
    assert!(backfill.open_subs.is_empty());
}

#[test]
fn a_view_from_a_later_position_knows_what_came_before() {
    let (_dir, log) = open_sub_log();
    // Cursor at the assistant message that carries the tool call, so
    // its tool_call map entry and its usage are below the cursor.
    let backfill = collect_suffix(&log, Some(4), &live([1]));

    // The view starts at the first entry after the position: the tool
    // result at 5, a notice, a response, the checkpoint and the run.
    assert_eq!(
        kinds(&backfill, AgentId::Main),
        [
            "tool",
            "notice",
            "assistant",
            "usage",
            "compaction",
            "usage",
            "sub"
        ]
    );
    assert_eq!(
        kinds(&backfill, AgentId::Sub(1)),
        ["user", "assistant", "usage"]
    );
    // The result is of a call the walk met before the position.
    let cell = &backfill.tool(AgentId::Main, "call-1");
    assert_eq!(cell.tool, "read_file", "not the generic cell");
    assert_eq!(cell.args, json!({"path": "/tmp/x"}));
    // The usage total carries the earlier turn's tokens.
    let usage = backfill.usage(AgentId::Main)[0];
    assert_eq!(usage.turn_input, 20);
    assert_eq!(
        usage.accumulated_input, 10,
        "accumulated from the turn before the position"
    );
    assert_eq!(usage.accumulated_output, 5);
}

#[test]
fn a_view_from_inside_an_open_run_opens_its_box_from_its_spawn() {
    let (_dir, log) = open_sub_log();
    // Cursor inside the sub's run: its spawn root (9) and first
    // message (10) are below the cursor, its assistant message is not.
    let backfill = collect_suffix(&log, Some(10), &live([1]));

    let sub = backfill.sub_box(1);
    assert_eq!(sub.task, "do thing", "the spawn entry's real task");
    assert_eq!(
        sub.tool_name, "oracle",
        "the spawn entry's originating tool"
    );
    assert!(sub.background, "the spawn entry's real run mode");
    assert_eq!(backfill.sub_settings(1), sub_settings());
    assert_eq!(sub.status, SubAgentStatus::Running);
    assert_eq!(kinds(&backfill, AgentId::Main), ["sub"]);
    assert_eq!(kinds(&backfill, AgentId::Sub(1)), ["assistant", "usage"]);
    assert_eq!(backfill.open_subs, live([1]));
}

#[test]
fn a_view_from_a_runs_spawn_opens_its_box() {
    let (_dir, log) = open_sub_log();
    // The spawn root sits exactly at the cursor, so it is dropped and
    // the run is open at the boundary just the same.
    let backfill = collect_suffix(&log, Some(9), &live([1]));
    assert_eq!(kinds(&backfill, AgentId::Main), ["sub"]);
    assert_eq!(
        kinds(&backfill, AgentId::Sub(1)),
        ["user", "assistant", "usage"]
    );
}

/// A legacy run has no spawn root to tag, so its re-synthesized start
/// is untagged for the same reason a spawn-rooted one is: the client
/// has already applied everything at or below its cursor.
#[test]
fn a_view_from_inside_a_run_without_a_spawn_entry_opens_its_box() {
    let (_dir, log) = log_with_legacy_sub();
    // Position 4 is the run's first entry (its task message), which
    // is also where the legacy fallback opened the bracket.
    let backfill = collect_suffix(&log, Some(4), &live([1]));

    assert_eq!(kinds(&backfill, AgentId::Main), ["sub"]);
    assert_eq!(kinds(&backfill, AgentId::Sub(1)), ["assistant", "usage"]);
    let sub = backfill.sub_box(1);
    assert_eq!(sub.task, "legacy subtask", "taken from the task message");
    assert!(sub.tool_name.is_empty(), "a legacy log carries no origin");
    assert!(!sub.background, "a legacy log carries no run mode");
    assert_eq!(backfill.sub_settings(1), fallback_settings());
    assert_eq!(backfill.open_subs, live([1]));
}

/// The runs a backfill reports are the ones it walked, so a caller
/// concluding what the projection left open never touches an abandoned
/// thread's sub-agent.
#[test]
fn a_view_reports_only_the_runs_on_its_branch() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("sp");
    let common = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(user_msg("common")).expect("common").id
    };

    // The active thread delegates to sub 1.
    let active = {
        let mut view = AgentLog::main(&mut log);
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "active".into(),
            text_signature: None,
        })]))
        .expect("active")
        .id
    };
    let spawn_active = log
        .append_subagent_spawn(
            1,
            active.clone(),
            "active task",
            "agent",
            None,
            false,
            &fallback_settings(),
            false,
        )
        .expect("spawn 1")
        .id;
    {
        let mut view = AgentLog::sub(&mut log, spawn_active, 1);
        view.add_message(user_msg("active prompt")).expect("sub u");
        view.add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
            text: "active report".into(),
            text_signature: None,
        })]))
        .expect("sub a");
    }

    // An abandoned sibling delegates to sub 2.
    let branch_id = log
        .fork(
            &common,
            vec![LogEntryKind::Message {
                message: assistant_msg(vec![AssistantContent::Text(TextContent {
                    text: "abandoned".into(),
                    text_signature: None,
                })]),
            }],
            None,
        )
        .unwrap();
    let mut branch = ThreadLog::open_thread(&persistence, log.session_id(), branch_id).unwrap();
    let abandoned = branch.head().cloned().unwrap();
    let _spawn_abandoned = branch
        .append_subagent_spawn(
            2,
            abandoned,
            "abandoned task",
            "agent",
            None,
            false,
            &fallback_settings(),
            false,
        )
        .expect("spawn 2")
        .id;
    branch
        .append(
            AgentId::Sub(2),
            LogEntryKind::Message {
                message: user_msg("abandoned prompt"),
            },
        )
        .unwrap();
    assert_eq!(log.head(), Some(&active));

    assert_eq!(branch.sub_agent_ids(), live([2]));
    assert_eq!(log.sub_agent_ids(), live([1]));
    let backfill = collect_suffix(&log, None, &BTreeSet::new());
    assert_eq!(
        backfill.subs,
        live([1]),
        "only the run anchored on the projected path is reported",
    );
    assert!(backfill.open_subs.is_empty(), "no run was said to be live");

    // A live run is reported too, and stays open.
    let backfill = collect_suffix(&log, None, &live([1]));
    assert_eq!(backfill.subs, live([1]));
    assert_eq!(backfill.open_subs, live([1]));
}

#[test]
fn a_view_from_before_a_runs_spawn_opens_its_box_at_the_spawn() {
    let (_dir, log) = open_sub_log();
    // The spawn root is above the cursor, so its `SubAgentStart` is the
    // entry's durable frame and must be emitted with its position: a
    // client whose cursor stops short of the spawn would otherwise
    // never learn the sub exists.
    let backfill = collect_suffix(&log, Some(8), &live([1]));
    assert_eq!(kinds(&backfill, AgentId::Main), ["sub"]);
    assert_eq!(backfill.sub_box(1).task, "do thing");
    assert_eq!(
        kinds(&backfill, AgentId::Sub(1)),
        ["user", "assistant", "usage"]
    );
}

#[test]
fn a_sub_agents_settings_change_shows_in_place_with_its_settings() {
    let (_dir, log) = log_with_sub_settings_change();
    let backfill = collect_suffix(&log, None, &live([1]));

    assert_eq!(
        kinds(&backfill, AgentId::Main),
        ["user", "assistant", "usage", "sub"]
    );
    assert_eq!(
        kinds(&backfill, AgentId::Sub(1)),
        ["user", "assistant", "usage", "notice", "assistant", "usage"],
        "the notice sits between the sub's two turns, on its own thread"
    );
    assert_eq!(
        backfill.notices(AgentId::Sub(1)),
        ["Thinking effort set to high."]
    );
    assert_eq!(
        backfill.sub_settings(1),
        AgentSettings {
            thinking: "high".into(),
            ..sub_settings()
        }
    );
}

#[test]
fn sub_settings_converge_before_messages_and_across_reopened_runs() {
    for before_first_message in [false, true] {
        for interleaved in [false, true] {
            let dir = fresh_sessions_dir();
            let persistence = ProjectSessions::new(dir.path().to_path_buf());
            let mut log = ThreadLog::create(&persistence).unwrap();
            log.set_system_prompt("p".into()).unwrap();
            let parent = AgentLog::main(&mut log)
                .add_message(user_msg("delegate"))
                .unwrap()
                .id;
            let spawn = log
                .append_subagent_spawn(
                    1,
                    parent,
                    "subtask",
                    "agent",
                    None,
                    true,
                    &sub_settings(),
                    false,
                )
                .unwrap();
            if !before_first_message {
                AgentLog::sub(&mut log, spawn.id, 1)
                    .add_message(user_msg("subtask"))
                    .unwrap();
            }
            let sub = AgentId::Sub(1);
            let model = log
                .append(
                    sub,
                    LogEntryKind::ModelChange {
                        provider: "other".into(),
                        model_id: "new-model".into(),
                        context_window: 123_456,
                    },
                )
                .unwrap();
            if interleaved {
                AgentLog::main(&mut log)
                    .add_message(user_msg("meanwhile"))
                    .unwrap();
            }
            let thinking = log
                .append(
                    sub,
                    LogEntryKind::ThinkingChange {
                        level: "high".into(),
                    },
                )
                .unwrap();
            let changed = AgentSettings {
                provider: "other".into(),
                model_id: "new-model".into(),
                context_window: 123_456,
                thinking: "high".into(),
                ..sub_settings()
            };
            let expected = [
                (model, "Model set to other/new-model."),
                (thinking.clone(), "Thinking effort set to high."),
            ];
            let shown = collect_suffix(&log, None, &BTreeSet::new());
            for (entry, text) in &expected {
                assert_eq!(shown.notice_of(&entry.id).as_deref(), Some(*text));
            }
            let leaf = log.latest_leaf(sub).unwrap();
            AgentLog::sub(&mut log, leaf, 1)
                .add_message(assistant_msg(vec![AssistantContent::Text(TextContent {
                    text: "report".into(),
                    text_signature: None,
                })]))
                .unwrap();
            let resumed = ThreadLog::resume(&persistence, log.session_id()).unwrap();
            let full = collect_suffix(&resumed, None, &BTreeSet::new());
            let texts: Vec<_> = expected.iter().map(|(_, text)| *text).collect();
            assert_eq!(
                full.notices(sub),
                texts,
                "a settings entry shows exactly one notice"
            );
            assert_eq!(full.sub_settings(1), changed);
            for live_subs in [BTreeSet::new(), live([1])] {
                let suffix = collect_suffix(&resumed, Some(thinking.seq), &live_subs);
                let settings: Vec<_> = starts(&suffix).into_iter().map(|start| start.3).collect();
                assert_eq!(
                    settings,
                    vec![changed.clone()],
                    "a change before what the view shows must reach the box it opens"
                );
            }
        }
    }
}

#[test]
fn legacy_sub_settings_keep_unknown_model_and_capacity() {
    let (_dir, mut log) = log_with_legacy_sub();
    let sub = AgentId::Sub(1);
    let thinking = log
        .append(
            sub,
            LogEntryKind::ThinkingChange {
                level: "high".into(),
            },
        )
        .unwrap();
    let expected = AgentSettings {
        thinking: "high".into(),
        ..fallback_settings()
    };
    let shown = whole(&log.all());
    assert!(shown.notice_of(&thinking.id).is_some());
    assert_eq!(shown.sub_settings(1), expected);
    let model = log
        .append(
            sub,
            LogEntryKind::ModelChange {
                provider: "unknown-provider".into(),
                model_id: "unknown-model".into(),
                context_window: 0,
            },
        )
        .unwrap();
    let expected = AgentSettings {
        provider: "unknown-provider".into(),
        model_id: "unknown-model".into(),
        ..expected
    };
    let shown = whole(&log.all());
    assert!(shown.notice_of(&model.id).is_some());
    assert_eq!(shown.sub_settings(1), expected);
}

#[test]
fn trailing_sub_settings_do_not_reopen_a_finished_report() {
    let (_dir, mut log) = log_with_sub_settings_change();
    AgentLog::main(&mut log)
        .add_message(user_msg("finished"))
        .unwrap();
    let before = whole(&log.all());
    let edit = log
        .append(
            AgentId::Sub(1),
            LogEntryKind::ModelChange {
                provider: "other".into(),
                model_id: "new-model".into(),
                context_window: 321_000,
            },
        )
        .unwrap();
    // A view that starts at the edit shows its notice and nothing else:
    // no box and no empty report.
    let suffix = collect_suffix(&log, Some(edit.seq - 1), &BTreeSet::new());
    assert!(suffix.boxes().is_empty());
    assert_eq!(suffix.lines(AgentId::Sub(1)).len(), 1);
    assert!(suffix.notice_of(&edit.id).is_some());
    let settings = suffix.sub_settings(1);
    assert_eq!(settings.model_id, "new-model");
    assert_eq!(settings.context_window, 321_000);
    assert_eq!(settings.thinking, "high");
    // The whole session shows what it showed, and the notice.
    let after = whole(&log.all());
    assert_eq!(after.lines(AgentId::Main), before.lines(AgentId::Main));
    let (last, earlier) = after.rows(AgentId::Sub(1)).split_last().unwrap();
    assert!(matches!(last.kind, EntryKind::Notice(_)));
    assert_eq!(earlier.len(), before.rows(AgentId::Sub(1)).len());
}

#[test]
fn a_state_entry_shows_its_notice_from_any_position() {
    let (_dir, log) = open_sub_log();
    let snapshot = log.all();
    let entry_at = |seq: u64| {
        snapshot
            .entries_in_order()
            .get(usize::try_from(seq).expect("fits usize") - 1)
            .copied()
            .expect("position exists")
            .id
            .clone()
    };

    // Position 2 is the seed model change, ahead of any message on
    // its thread, so it shows nothing.
    let all = collect_suffix(&log, None, &live([1]));
    assert!(all.notice_of(&entry_at(2)).is_none());

    // Position 6 is the mid-session thinking change. A view that starts
    // there shows the notice a view of everything shows.
    let notice = all.notice_of(&entry_at(6));
    assert!(
        notice.is_some(),
        "a mid-session settings entry shows a notice"
    );
    let later = collect_suffix(&log, Some(5), &live([1]));
    assert_eq!(later.notice_of(&entry_at(6)), notice);

    // A message entry shows no notice.
    assert!(all.notice_of(&entry_at(3)).is_none());
}

#[test]
fn sub_agent_ids_reports_every_sub_in_the_log() {
    let (_dir, log) = log_with_two_background_subs();
    assert_eq!(log.sub_agent_ids(), live([1, 2]));

    // A finished run counts too: the host sweeps concluded boxes as
    // well as running ones.
    let (_dir, log) = log_with_foreground_sub();
    assert_eq!(log.sub_agent_ids(), live([1]));

    let (_dir, log) = seeded_log();
    assert!(log.sub_agent_ids().is_empty());
}

#[test]
fn each_row_of_an_entry_is_keyed_by_the_entrys_id() {
    let (_dir, log) = open_sub_log();
    let snapshot = log.all();
    let backfill = collect_suffix(&log, None, &live([1]));

    assert_eq!(
        kinds(&backfill, AgentId::Main),
        [
            "user",
            "usage",
            "tool",
            "notice",
            "assistant",
            "usage",
            "compaction",
            "usage",
            "sub",
        ]
    );
    assert_eq!(
        kinds(&backfill, AgentId::Sub(1)),
        ["user", "assistant", "usage"]
    );
    // The prompt, the notice, the response with text and the checkpoint
    // are keyed by their entries, which is what lets an entry that is
    // given again update its row. The first response only calls a tool
    // and has no row.
    assert_eq!(
        backfill.entry_ids(AgentId::Main),
        ids_at(&snapshot, &[3, 6, 7, 8])
    );
    assert_eq!(
        backfill.entry_ids(AgentId::Sub(1)),
        ids_at(&snapshot, &[10, 11])
    );
}

/// The ids of the entries at the 1-based positions `seqs`.
fn ids_at(snapshot: &LogSnapshot, seqs: &[u64]) -> Vec<String> {
    let entries = snapshot.entries_in_order();
    let at = |seq: &u64| usize::try_from(*seq).expect("fits usize") - 1;
    seqs.iter().map(|seq| entries[at(seq)].id.clone()).collect()
}

/// A tool batch has one cell per call, in the order of the calls. Its
/// results are stored in the order the calls finished, and each finishes
/// the cell of the call it names.
#[test]
fn a_tool_batch_has_one_cell_per_call_in_call_order() {
    let (_dir, log) = tool_batch_log();
    let backfill = collect_suffix(&log, None, &BTreeSet::new());

    let lines = backfill.lines(AgentId::Main);
    let cells: Vec<_> = lines
        .iter()
        .filter(|line| line.starts_with("tool "))
        .collect();
    assert_eq!(
        cells,
        [
            "tool read_file call-1: done",
            "tool read_file call-2: done",
            "tool read_file call-3: done",
        ]
    );
    let call = |n: u8| (format!("call-{n}"), format!("body {n}"));
    assert_eq!(backfill.results(AgentId::Main), [call(1), call(2), call(3)]);
}

/// Creating a sibling doesn't advance the original's cursor.
#[test]
fn an_abandoned_branchs_entries_do_not_show() {
    let (_dir, log) = log_with_abandoned_sibling_branch();
    let snapshot = log.history(AgentId::Main).unwrap();
    let backfill = collect_suffix(&log, None, &BTreeSet::new());
    assert_eq!(log.last_seq(), 5);
    assert_eq!(
        backfill.entry_ids(AgentId::Main),
        ids_at(&snapshot, &[2, 3, 4, 5])
    );
    assert_eq!(
        user_texts(&backfill),
        vec!["common".to_string(), "more".to_string()],
        "the abandoned thread's messages do not show"
    );
}

/// Every fixture shows alike however a client is given it: as one block,
/// as one commit per entry, and from any position with the pages before
/// it put in front.
#[test]
fn every_fixture_shows_alike_attached_watched_and_paged() {
    let fixtures = [
        seeded_log(),
        log_with_two_aborted_subs(true),
        log_with_two_aborted_subs(false),
        log_with_foreground_sub(),
        log_with_background_sub(),
        open_sub_log(),
        log_with_two_background_subs(),
        log_with_legacy_sub(),
        log_with_abandoned_sibling_branch(),
        tool_batch_log(),
        reused_call_log(),
        log_with_sub_settings_change(),
        log_with_settings_after_an_unrecorded_run(),
    ];
    for (_dir, log) in fixtures {
        let attached = collect_suffix(&log, None, &BTreeSet::new());
        let block = log.client_read().block(None).expect("read the block");
        let start = block.start.expect("a block that starts afresh");
        let id = log.session_id().to_string();

        // Each entry as its own commit, under what the host says runs:
        // nothing, and every sub-agent. A run without an end record reads
        // by the host's answer alone, so a client that watched every
        // commit shows what one that was given the block shows.
        //
        // A run without a spawn entry was stored by a host from before
        // runs had one, so no client watched it start. Its first message
        // as a commit reads like a message to a run from before the
        // client's block, and is refused. A client is given such a run
        // in a block.
        let spawns = block.entries.entries.iter();
        let spawns = spawns
            .filter(|placed| matches!(placed.entry.entry, LogEntryKind::SubAgentSpawn { .. }));
        let unrecorded = !attached.subs.is_empty() && spawns.count() == 0;
        let everyone: BTreeSet<usize> = (1..=8).collect();
        for live in [BTreeSet::new(), everyone] {
            let mut view = ClientView::new(id.clone(), &start);
            let (mut chat, mut lifecycle) = (empty_chat(), AgentLifecycle::default());
            let mut refused = false;
            for placed in &block.entries.entries {
                let commit = aj_session::Entries {
                    threads: block.entries.threads.clone(),
                    entries: vec![placed.clone()],
                };
                view.hold(commit).expect("known threads");
                refused |= view.show(&mut chat, &mut lifecycle, &live).is_err();
            }
            assert_eq!(refused, unrecorded, "a run that starts unrecorded");
            if refused {
                continue;
            }
            let watched = Walked::of(chat, lifecycle);
            let attached = collect_suffix(&log, None, &live);
            assert_eq!(watched.subs, attached.subs);
            assert_eq!(watched.open_subs, attached.open_subs);
            crate::test_support::assert_canonical_eq(
                &canonical(&watched),
                &canonical(&attached),
                "watched and attached",
            );
        }

        // From every position, with the pages before it.
        for cursor in 1..=log.last_seq() {
            let shown = aj_session::ViewStart {
                shown_from: start.shown_from.max(cursor + 1),
                ..start.clone()
            };
            let mut view = ClientView::new(id.clone(), &shown);
            view.hold(block.entries.clone()).expect("known threads");
            let (mut chat, mut lifecycle) = (empty_chat(), AgentLifecycle::default());
            let live = BTreeSet::new();
            let _ = view.show(&mut chat, &mut lifecycle, &live);
            chat.set_history_start(shown.shown_from);
            let agents = attached.subs.iter().map(|n| AgentId::Sub(*n));
            for agent in [AgentId::Main].into_iter().chain(agents) {
                let mut before = shown.shown_from;
                while before > 1 {
                    let page = log.client_read().page(agent, before, 2).expect("a page");
                    assert_eq!(page.end, before);
                    before = page.start;
                    let mut older = empty_chat();
                    view.show_page(&mut older, page, &live)
                        .expect("known threads");
                    chat.prepend_history(older, agent, before);
                    let _ = view.settle(&mut chat, &live);
                }
            }
            crate::test_support::assert_no_dangling(&chat);
            let paged = Walked::of(chat, lifecycle);
            for agent in attached.chat.transcripts.keys() {
                assert_eq!(
                    paged.lines(*agent),
                    attached.lines(*agent),
                    "{agent:?} from position {cursor}, paged back"
                );
                assert_eq!(
                    paged.results(*agent),
                    attached.results(*agent),
                    "{agent:?} from position {cursor}, paged back"
                );
            }
        }
    }
}

/// A view keeps no message it has shown: the chat model has what the
/// message shows. It keeps the state entries, which a page of earlier
/// history is folded from. This holds after a block, after a commit and
/// after a page, whose messages it holds only until they are shown.
#[test]
fn a_view_lets_go_of_the_messages_it_has_shown() {
    let (_dir, mut log) = seeded_log();
    let id = log.session_id().to_string();
    let live = BTreeSet::new();
    let block = log.client_read().block(None).expect("read the block");
    let placed = block.entries.entries.iter();
    let states = placed.filter(|placed| !placed.entry.entry.is_message());
    let states = states.count();
    assert!(0 < states && states < block.entries.entries.len());
    // The client shows the last entry, so a page of history precedes it.
    let mut start = block.start.expect("a block that starts afresh");
    start.shown_from = block.last_seq;
    let mut view = ClientView::new(id, &start);
    let (mut chat, mut lifecycle) = (empty_chat(), AgentLifecycle::default());

    view.hold(block.entries).expect("known threads");
    assert!(view.log.held() > states, "held until shown");
    let _ = view.show(&mut chat, &mut lifecycle, &live);
    assert_eq!(view.log.held(), states, "after the block");

    AgentLog::main(&mut log)
        .add_message(user_msg("more"))
        .expect("a commit");
    let commit = log.client_read().block(Some(block.last_seq));
    view.hold(commit.expect("read the commit").entries)
        .expect("known threads");
    let _ = view.show(&mut chat, &mut lifecycle, &live);
    assert_eq!(view.log.held(), states, "after a commit");

    let page = log.client_read().page(AgentId::Main, start.shown_from, 2);
    let page = page.expect("a page");
    assert!(page.entries.entries.len() >= 2, "the page brings messages");
    let mut older = empty_chat();
    view.show_page(&mut older, page, &live)
        .expect("known threads");
    assert!(!older.transcripts.is_empty(), "the page shows rows");
    assert_eq!(view.log.held(), states, "after a page");
}

/// New goals show their full objective, not repeated usage or status updates.
#[test]
fn new_goals_show_their_objective() {
    let dir = fresh_sessions_dir();
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let mut log = ThreadLog::create(&persistence).expect("create log");
    log.set_system_prompt("p".into()).expect("root");
    let mut goal = aj_session::GoalRecord {
        id: "goal-1".into(),
        objective: "ship it\nwith tests".into(),
        status: aj_agent::goal::GoalStatus::Active,
        token_budget: None,
    };
    for (id, status) in [
        ("goal-1", aj_agent::goal::GoalStatus::Active),
        ("goal-1", aj_agent::goal::GoalStatus::Active),
        ("goal-1", aj_agent::goal::GoalStatus::Complete),
        ("goal-2", aj_agent::goal::GoalStatus::Active),
    ] {
        goal.id = id.into();
        goal.status = status;
        log.append(
            AgentId::Main,
            LogEntryKind::GoalChange {
                goal: Some(goal.clone()),
            },
        )
        .expect("goal");
    }
    assert_eq!(
        whole(&log.all()).lines(AgentId::Main),
        vec![
            "notice: Goal:\nship it\nwith tests",
            "notice: Goal:\nship it\nwith tests",
        ]
    );
    assert_eq!(
        collect_suffix(&log, Some(2), &BTreeSet::new()).lines(AgentId::Main),
        vec!["notice: Goal:\nship it\nwith tests"],
        "opening history after creation must not repeat the old goal"
    );
}
