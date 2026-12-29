//! What a client shows of a long session: the tail it is given at an
//! attach, the pages of earlier history it puts in front, and what
//! follows a position. However the entries arrive, it shows what a client
//! that holds the whole branch shows.

#[path = "../../aj-session/tests/sqlite_backend/sessions.rs"]
mod sessions;

use std::collections::BTreeSet;

use aj_agent::events::{AgentId, AgentSettings};
use aj_agent::message::AgentMessage;
use aj_app::chat::{ChatState, ClientView, SubAgentStatus};
use aj_app::session::AgentLifecycle;
use aj_app::test_support::{
    CanonicalEntry, CanonicalState, FIXTURE_EPOCH, HostState, View, assert_no_dangling,
    finalized_text_message_with_usage,
};
use aj_models::types::{Message, UserMessage};
use aj_session::{Committed, Entries, LogEntryKind, Page, SessionLog, ViewStart};
use sessions::{
    a_generated_session, a_long_compacted_session, add, append, call, message, project, result,
    tool_turn,
};

fn chat() -> ChatState {
    ChatState::new(AgentSettings {
        context_window: 0,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    })
}

/// A client's view that starts at `start` and holds `entries`, with
/// nothing shown yet.
fn client_view(log: &SessionLog, start: &ViewStart, entries: &Entries) -> ClientView {
    let mut view = ClientView::new(log.session_id().to_owned(), start);
    view.hold(entries.clone()).unwrap();
    view
}

/// What a host reads from the store for a client that attaches to `log`
/// without a cursor: where its view starts, and the recent tail of the
/// selected branch.
fn tail_block(log: &SessionLog) -> (ViewStart, Entries) {
    let block = log.client_read().block(None).unwrap();
    (
        block.start.expect("a block that starts afresh"),
        block.entries,
    )
}

/// The view of a client that holds `log`'s selected branch from its first
/// entry and shows it from position `shown_from`. It is given every
/// entry after position zero, which a host reads without a window.
fn whole_view(log: &SessionLog, shown_from: u64) -> ClientView {
    let block = log.client_read().block(Some(0)).unwrap();
    assert!(block.start.is_none(), "the block continues from a position");
    let start = ViewStart {
        from: 1,
        usage: Default::default(),
        sub_usage: Default::default(),
        shown_from,
    };
    client_view(log, &start, &block.entries)
}

/// Every transcript of `chat`, row by row.
fn rows(chat: &ChatState) -> Vec<(AgentId, Vec<CanonicalEntry>)> {
    assert_no_dangling(chat);
    let state = CanonicalState::of_reduced(chat, &AgentLifecycle::default());
    let agents = state.agents.into_iter();
    agents
        .map(|agent| (agent.agent, agent.entries))
        .filter(|(_, entries)| !entries.is_empty())
        .collect()
}

/// Show what `view` holds and has not shown, in a model of its own.
fn show(view: &mut ClientView, live: &BTreeSet<usize>) -> ChatState {
    let mut chat = chat();
    let _ = view.show(&mut chat, &mut AgentLifecycle::default(), live);
    chat
}

/// Show a page of earlier history in a model of its own.
fn show_page(view: &mut ClientView, page: Page, live: &BTreeSet<usize>) -> ChatState {
    let mut older = chat();
    view.show_page(&mut older, page, live).unwrap();
    older
}

#[track_caller]
fn same(what: &str, held: &ChatState, whole: &ChatState) {
    let (held, whole) = (rows(held), rows(whole));
    let agents: Vec<_> = held
        .iter()
        .map(|(agent, rows)| (*agent, rows.len()))
        .collect();
    for ((agent, held), (_, whole)) in held.iter().zip(&whole) {
        let differs = held.iter().zip(whole).position(|(a, b)| a != b);
        let at = differs.map(|at| (&held[at], &whole[at]));
        let lengths = (held.len(), whole.len());
        assert!(
            held == whole,
            "{what} {agent:?}: {lengths:?}, first difference {at:#?}"
        );
    }
    let others: Vec<_> = whole
        .iter()
        .map(|(agent, rows)| (*agent, rows.len()))
        .collect();
    assert_eq!(agents, others, "{what}: the transcripts shown");
}

/// A client is given the recent tail of a long session and then pages of
/// earlier history. What it shows of them adds up to exactly what a
/// client that is given the whole session shows, without a gap or a
/// duplicate.
#[test]
fn a_client_pages_back_from_its_block_to_the_whole_history() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let id = a_long_compacted_session(&store);
    let log = SessionLog::resume(&store, &id).unwrap();
    let live = BTreeSet::new();

    let read = log.client_read();
    let (start, tail) = tail_block(&log);
    // The block starts where the client shows from, and holds no
    // history before it.
    assert_eq!(start.from, start.shown_from);
    assert!(1 < start.shown_from && start.shown_from < log.last_seq());
    let mut view = client_view(&log, &start, &tail);
    let mut paged = show(&mut view, &live);
    paged.set_history_start(start.shown_from);
    let before = rows(&paged);
    let again = show(&mut view, &live);
    assert!(rows(&again).is_empty(), "shown once");
    assert_eq!(rows(&paged), before);
    let mut before = start.shown_from;
    let mut pages = 0;
    while before > 1 {
        let page = read.page(AgentId::Main, before, 150).unwrap();
        assert_eq!(page.end, before);
        (before, pages) = (page.start, pages + 1);
        let older = show_page(&mut view, page, &live);
        paged.prepend_history(older, AgentId::Main, before);
    }
    assert!(pages > 2, "the history took {pages} pages");

    let full = show(&mut whole_view(&log, 1), &live);
    same("the pages and the tail", &paged, &full);
}

/// A client that offers its position is given the entries after it. What
/// it shows of them continues what it showed before: the same as a client
/// that is given everything at once.
#[test]
fn a_client_with_a_position_shows_what_one_given_everything_shows() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    tool_turn(&mut log, 0);
    let parent = log.head().cloned().unwrap();
    // A sub-agent's run that is going on when the first client attaches.
    log.start_run(1, parent, message("child task")).unwrap();
    let id = log.session_id().to_owned();
    let running = BTreeSet::from([1]);
    let idle = BTreeSet::new();

    let first = log.client_read().block(None).unwrap();
    let position = first.last_seq;
    let mut watching = ClientView::new(id.clone(), &first.start.unwrap());
    watching.hold(first.entries).unwrap();
    let (mut seen, mut lifecycle) = (chat(), AgentLifecycle::default());
    let _ = watching.show(&mut seen, &mut lifecycle, &running);
    let status = |chat: &ChatState| {
        let agents = chat.agents();
        let child = agents.iter().find(|agent| agent.id == AgentId::Sub(1));
        child.and_then(|agent| agent.status)
    };
    assert_eq!(status(&seen), Some(aj_app::chat::SubAgentStatus::Running));

    let child = LogEntryKind::Message {
        message: AgentMessage::wire(call("child-call")),
    };
    log.append(AgentId::Sub(1), child).unwrap();
    let conclusion = aj_agent::events::SubAgentConclusion::Completed;
    log.append_subagent_end(1, conclusion, "done", None)
        .unwrap();
    tool_turn(&mut log, 1);

    let read = log.client_read();
    let rest = read.block(Some(position)).unwrap();
    watching.hold(rest.entries).unwrap();
    let _ = watching.show(&mut seen, &mut lifecycle, &idle);

    let late = read.block(None).unwrap();
    let mut attached = ClientView::new(id, &late.start.unwrap());
    attached.hold(late.entries).unwrap();
    let whole = show(&mut attached, &idle);
    same("watched and attached", &seen, &whole);
    assert_eq!(status(&seen), Some(aj_app::chat::SubAgentStatus::Done));
}

/// A client is given part of a branch. What it shows of it is what a
/// client that holds the whole session shows: the recent tail, each page
/// of earlier history of each agent, and the same again after a switch
/// to another branch.
#[test]
fn a_partly_held_session_shows_like_the_whole_one() {
    fn compare(seed: u64, log: &SessionLog, head: &String) {
        let read = || log.branch_read_at(head).unwrap().unwrap().for_client();
        let block = read().block(None).unwrap();
        let (start, tail) = (block.start.unwrap(), block.entries);
        let whole_view = |log: &SessionLog, shown_from| {
            let block = read().block(Some(0)).unwrap();
            client_view(
                log,
                &ViewStart {
                    from: 1,
                    shown_from,
                    usage: Default::default(),
                    sub_usage: Default::default(),
                },
                &block.entries,
            )
        };
        let subs = log.sub_agent_ids();
        for live in [BTreeSet::new(), subs.clone()] {
            // The tail a fresh view shows.
            let given = show(&mut client_view(log, &start, &tail), &live);
            let all = show(&mut whole_view(log, start.shown_from), &live);
            same(&format!("{seed} tail"), &given, &all);
            // Every few sub-agents, once: each page read walks the session.
            let paged = subs.iter().step_by(5).map(|n| AgentId::Sub(*n));
            let paged = paged.filter(|_| live.is_empty());
            for agent in [AgentId::Main].into_iter().chain(paged) {
                let mut before = start.shown_from;
                while before > 1 {
                    let page = read().page(agent, before, 150).unwrap();
                    let from = page.start;
                    assert_eq!((page.agent, page.end), (agent, before), "{seed}");
                    assert!(from < before, "{seed} {agent:?}: a page reaches back");
                    // The same page of a client that holds everything.
                    let held_already = Page {
                        usage: None,
                        entries: Default::default(),
                        ..page.clone()
                    };
                    let given = show_page(&mut client_view(log, &start, &tail), page, &live);
                    let all = show_page(&mut whole_view(log, 1), held_already, &live);
                    let what = format!("{seed} {agent:?} page {from}..{before}");
                    same(&what, &given, &all);
                    before = from;
                }
            }
        }
    }

    for seed in 1..=4 {
        let root = tempfile::tempdir().unwrap();
        let store = project(root.path(), "p");
        let mut log = SessionLog::create(&store).unwrap();
        log.set_system_prompt("system".into()).unwrap();
        let left = a_generated_session(&mut log, seed);
        let id = log.session_id().to_owned();
        drop(log);

        let held = SessionLog::resume(&store, &id).unwrap();
        compare(seed, &held, held.head().unwrap());
        if let Some(head) = left.last() {
            let thread = store
                .branches(&id)
                .unwrap()
                .into_iter()
                .find(|row| row.head.as_ref() == Some(head))
                .expect("the generated tip")
                .id;
            let sibling = SessionLog::resume_branch(&store, &id, thread).unwrap();
            compare(seed, &sibling, head);
        }
    }
}

/// A run from before spawn entries existed leads with its task's message.
/// When it started long before the block and reaches into it, the block
/// brings that message, so its box states the task as it does for a
/// client that holds the whole branch.
#[test]
fn a_run_led_by_its_task_keeps_it_when_the_block_starts_inside_the_run() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    tool_turn(&mut log, 0);
    let parent = log.head().cloned().unwrap();
    log.start_run(1, parent, message("child task")).unwrap();
    let sub = |log: &mut SessionLog, message: Message| {
        let message = AgentMessage::wire(message);
        log.append(AgentId::Sub(1), LogEntryKind::Message { message })
            .unwrap();
    };
    sub(&mut log, call("inner"));
    for turn in 1..200 {
        tool_turn(&mut log, turn);
    }
    sub(&mut log, result("inner", "done"));
    let id = log.session_id().to_owned();
    drop(log);

    let log = SessionLog::resume(&store, &id).unwrap();
    let (start, tail) = tail_block(&log);
    assert!(start.from > 10, "the run started long before the block");
    assert!(
        u64::try_from(tail.entries.len()).unwrap() < log.last_seq() - start.from + 5,
        "the block holds the tail and little of the run"
    );
    let live = BTreeSet::from([1]);
    let given = show(&mut client_view(&log, &start, &tail), &live);
    let all = show(&mut whole_view(&log, start.shown_from), &live);
    same("a run led by its task", &given, &all);
    let task = rows(&given).into_iter().find_map(|(agent, rows)| {
        let mut rows = rows.into_iter();
        let task = rows.find_map(|row| match row {
            CanonicalEntry::SubAgent { task, .. } => Some(task),
            _ => None,
        });
        task.filter(|_| agent == AgentId::Main)
    });
    assert_eq!(task.as_deref(), Some("child task"));
}

/// A sub-agent run that ended before the block starts is not held, and a
/// view that starts there shows no box for it: the view of a client given
/// the block, and that of a client that holds the whole branch, alike.
#[test]
fn a_run_finished_before_the_window_shows_no_box() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    log.set_system_prompt("system".into()).unwrap();
    tool_turn(&mut log, 0);
    add(&mut log, call("long"));
    let settings = AgentSettings {
        context_window: 0,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    let head = log.head().cloned().unwrap();
    log.append_subagent_spawn(1, head, "task", "agent", None, false, &settings, false)
        .unwrap();
    let sub = |log: &mut SessionLog, message: Message| {
        let message = AgentMessage::wire(message);
        let entry = LogEntryKind::Message { message };
        log.append(AgentId::Sub(1), entry).unwrap();
    };
    sub(&mut log, Message::User(UserMessage::text("task")));
    sub(&mut log, call("inner"));
    sub(&mut log, result("inner", "done"));
    add(&mut log, result("long", "done"));
    let kept = append(&mut log, "kept");
    let ended = log.last_seq();
    for turn in 1..150 {
        tool_turn(&mut log, turn);
    }
    log.append_compaction(
        AgentId::Main,
        "SUMMARY".into(),
        kept,
        vec![],
        1,
        None,
        None,
        Default::default(),
    )
    .unwrap();
    tool_turn(&mut log, 150);
    let id = log.session_id().to_owned();
    drop(log);

    let log = SessionLog::resume(&store, &id).unwrap();
    let (given, tail) = tail_block(&log);
    assert!(ended < given.from, "the run ended before the block starts");
    let boxes = |mut view: ClientView| -> Vec<(usize, SubAgentStatus)> {
        let chat = show(&mut view, &BTreeSet::new());
        let agents = chat.agents().into_iter();
        agents
            .filter_map(|agent| match agent.id {
                AgentId::Sub(n) => Some((n, agent.status?)),
                AgentId::Main => None,
            })
            .collect()
    };
    assert_eq!(boxes(client_view(&log, &given, &tail)), []);
    assert_eq!(boxes(whole_view(&log, given.shown_from)), []);
}

/// How a client is given the entries that follow its position.
#[derive(Clone, Copy, Debug)]
enum Given {
    /// As a commit, while it follows the session.
    Commit,
    /// In the block of a re-attach that offers its position.
    Block,
    /// As a commit, after it paged back to where the run's box shows.
    CommitPagedBack,
}

/// Page `agent`'s transcript in `view` back to the first entry of `log`'s
/// branch.
fn page_back(view: &mut View, log: &SessionLog, agent: AgentId) {
    let read = log.client_read();
    loop {
        let before = view.chat.history_start(agent);
        if before <= 1 {
            return;
        }
        let page = read.page(agent, before, 150).unwrap().sent();
        let page = aj_wire::HistoryPage {
            epoch: FIXTURE_EPOCH.to_string(),
            page,
        };
        assert!(view.client.apply_history(&mut view.chat, page), "a page");
    }
}

/// A sub-agent's run that ended before the block a client attached with
/// is not in that block. When the sub-agent is sent a message afterwards,
/// the client is given entries of a run it knows nothing of. It shows
/// none of them: it asks for a block that starts afresh, which carries
/// the run. It then shows what a client that holds the whole branch
/// shows, in the window and paged back, and the run's later entries are
/// placed without asking again. A run that starts while the client
/// follows asks for nothing.
///
/// The fresh block is of the branch the client showed, so a client that
/// viewed the sub-agent views it still, with the message that caused the
/// block. A block of another epoch, as a head switch brings, is another
/// history: the view is the main agent's then.
#[test]
fn a_message_to_a_run_from_before_the_block_starts_the_client_afresh() {
    let settings = AgentSettings {
        context_window: 1000,
        provider: "p".into(),
        model_id: "sub-model".into(),
        thinking: "high".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    let sub = |log: &mut SessionLog, n: usize, message: Message| {
        let message = AgentMessage::wire(message);
        let entry = LogEntryKind::Message { message };
        log.append(AgentId::Sub(n), entry).unwrap();
    };
    let said = |text: &str, tokens: u64| {
        Message::Assistant(finalized_text_message_with_usage(text, tokens))
    };
    let host = HostState::default();
    let live = BTreeSet::new();
    let sub_box = |chat: &ChatState| {
        let (_, main) = rows(chat)
            .into_iter()
            .find(|(agent, _)| *agent == AgentId::Main)?;
        main.into_iter().find_map(|row| match row {
            CanonicalEntry::SubAgent {
                child: 1,
                task,
                status,
                report,
                ..
            } => Some((task, status, report)),
            _ => None,
        })
    };

    for given in [Given::Commit, Given::Block, Given::CommitPagedBack] {
        let root = tempfile::tempdir().unwrap();
        let store = project(root.path(), "p");
        let mut log = SessionLog::create(&store).unwrap();
        log.set_system_prompt("system".into()).unwrap();
        tool_turn(&mut log, 0);
        add(&mut log, call("delegate"));
        let head = log.head().cloned().unwrap();
        log.append_subagent_spawn(
            1,
            head,
            "task",
            "agent",
            Some("delegate"),
            false,
            &settings,
            false,
        )
        .unwrap();
        sub(&mut log, 1, Message::User(UserMessage::text("task")));
        sub(&mut log, 1, said("found it", 1000));
        let completed = aj_agent::events::SubAgentConclusion::Completed;
        log.append_subagent_end(1, completed, "found it", None)
            .unwrap();
        add(&mut log, result("delegate", "found it"));
        let ended = log.last_seq();
        for turn in 1..200 {
            tool_turn(&mut log, turn);
        }

        let (start, tail) = tail_block(&log);
        assert!(ended < start.from, "the run ended before the block starts");
        let of_run = tail.entries.iter();
        let of_run = of_run.filter(|placed| placed.entry.agent_id == Some(1));
        assert_eq!(of_run.count(), 0, "the block holds nothing of the run");
        let mut late = View::attaching(&log);
        assert_eq!(sub_box(&late.chat), None, "{given:?}");
        if matches!(given, Given::CommitPagedBack) {
            page_back(&mut late, &log, AgentId::Main);
            let shown = sub_box(&late.chat).expect("the page shows the box");
            assert_eq!(shown.1, SubAgentStatus::Done, "{given:?}");
            // The user opens the old run, which is how they message it.
            late.chat.set_active_view(AgentId::Sub(1));
        }
        let viewed = late.chat.active_view();
        let position = late.client.cursor().expect("a position").seq;

        // The sub-agent is sent a message and answers.
        sub(
            &mut log,
            1,
            Message::User(UserMessage::text("one more thing")),
        );
        sub(&mut log, 1, said("looked again", 500));
        match given {
            Given::Commit | Given::CommitPagedBack => {
                let rest = log.client_read().block(Some(position)).unwrap();
                late.stream(Committed::Entries(rest.entries, chrono::Utc::now()));
            }
            Given::Block => late.attach(&log.client_read(), FIXTURE_EPOCH, &host),
        }
        assert!(late.client.needs_reattach(), "{given:?}: it asks again");
        assert_eq!(late.client.cursor(), None, "{given:?}: for a fresh block");

        late.client.attach_requested();
        late.attach(&log.client_read(), FIXTURE_EPOCH, &host);
        assert!(!late.client.needs_reattach(), "{given:?}: once");
        let (start, _) = tail_block(&log);
        let whole = show(&mut whole_view(&log, start.shown_from), &live);
        same(&format!("{given:?} window"), &late.chat, &whole);
        assert_eq!(late.chat.active_view(), viewed, "{given:?}: the view");
        if viewed == AgentId::Sub(1) {
            let shown = rows(&late.chat);
            let shown = shown.iter().find(|(agent, _)| *agent == viewed);
            let shown = format!("{:?}", shown.expect("its transcript").1);
            assert!(shown.contains("one more thing"), "{given:?}: {shown}");
        }

        // The run goes on, and a run starts. Both are placed.
        let position = late.client.cursor().expect("a position").seq;
        sub(&mut log, 1, Message::User(UserMessage::text("and another")));
        sub(&mut log, 1, said("looked once more", 250));
        let head = log.head().cloned().unwrap();
        log.append_subagent_spawn(2, head, "other", "agent", None, true, &settings, false)
            .unwrap();
        sub(&mut log, 2, Message::User(UserMessage::text("other")));
        // The host says a sub-agent runs before it stores what it did.
        let says = HostState {
            sub_agents: aj_wire::LiveSubAgents {
                running: vec![2],
                assigned: Vec::new(),
            },
            ..HostState::default()
        };
        late.host_says(FIXTURE_EPOCH, &says);
        let rest = log.client_read().block(Some(position)).unwrap();
        for placed in rest.entries.entries {
            let commit = Entries {
                threads: rest.entries.threads.clone(),
                entries: vec![placed],
            };
            late.stream(Committed::Entries(commit, chrono::Utc::now()));
            assert!(!late.client.needs_reattach(), "{given:?}: placed");
        }
        let running = BTreeSet::from([2]);
        let whole = show(&mut whole_view(&log, start.shown_from), &running);
        same(&format!("{given:?} later"), &late.chat, &whole);

        // Paged back, the box of the run is as its end record left it.
        for agent in [AgentId::Main, AgentId::Sub(1)] {
            page_back(&mut late, &log, agent);
        }
        let full = show(&mut whole_view(&log, 1), &running);
        same(&format!("{given:?} paged back"), &late.chat, &full);
        let shown = sub_box(&late.chat).expect("the run's box");
        let report = Some("found it".to_string());
        assert_eq!(shown, ("task".into(), SubAgentStatus::Done, report));

        // A block of another epoch starts afresh too, and shows the run.
        late.chat.set_active_view(AgentId::Sub(1));
        late.attach(&log.client_read(), "another-epoch", &host);
        assert!(late.chat.transcript(AgentId::Sub(1)).is_some(), "{given:?}");
        assert_eq!(late.chat.active_view(), AgentId::Main, "{given:?}");
    }
}
