//! Sessions the tests of the store and of a client's view both read.
#![allow(dead_code)]

use std::path::Path;

use aj_agent::events::AgentId;
use aj_agent::message::AgentMessage;
use aj_models::types::{
    AssistantContent, AssistantMessage, Message, ToolCall, ToolResultMessage, UserMessage,
};
use aj_session::{LogEntryKind, ProjectSessions, SessionLog};

pub fn message(text: &str) -> LogEntryKind {
    LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    }
}

pub fn append(log: &mut SessionLog, text: &str) -> String {
    log.append(AgentId::Main, message(text)).unwrap().id
}

pub fn add(log: &mut SessionLog, message: Message) -> String {
    let message = AgentMessage::wire(message);
    let entry = LogEntryKind::Message { message };
    log.append(AgentId::Main, entry).unwrap().id
}

/// Append the user message the pending input `id` becomes.
pub fn call(id: &str) -> Message {
    let call = ToolCall {
        is_raw: false,
        id: id.into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
    };
    Message::Assistant(AssistantMessage {
        content: vec![AssistantContent::ToolCall(call)],
        ..AssistantMessage::empty()
    })
}

pub fn result(id: &str, output: &str) -> Message {
    Message::ToolResult(ToolResultMessage::text(id, "read", output, false))
}

/// Append turn `n`: a prompt, a tool call and its result. Returns the
/// prompt's id.
pub fn tool_turn(log: &mut SessionLog, n: usize) -> String {
    let prompt = append(log, &format!("prompt {n}"));
    add(log, call(&format!("call-{n}")));
    add(log, result(&format!("call-{n}"), &format!("output {n}")));
    prompt
}

/// The model context turn `n` contributes, one line per message.
pub fn project(root: &Path, name: &str) -> ProjectSessions {
    ProjectSessions::for_project(
        root.join("sessions.sqlite3"),
        root.join("sessions").join(name),
        name.to_owned(),
    )
}

/// A JSONL session with one prompt. Returns its ID and source path.
/// A long session with a compaction whose kept range reaches further back
/// than the display tail. Returns its id.
pub fn a_long_compacted_session(store: &ProjectSessions) -> String {
    let mut log = SessionLog::create(store).unwrap();
    let mut turn_starts = Vec::new();
    for turn in 0..300 {
        turn_starts.push(tool_turn(&mut log, turn));
        if turn == 250 {
            log.append_compaction(
                AgentId::Main,
                "summary".into(),
                turn_starts[100].clone(),
                vec![turn_starts[3].clone()],
                1000,
                Some(400),
                None,
                Default::default(),
            )
            .unwrap();
        }
    }
    log.session_id().to_owned()
}

/// A session of 5,000 entries that was never compacted: turns of a
/// prompt, a call, a result of a kilobyte and an answer. With `helper`, a
/// background sub-agent that started early works beside every fifth turn
/// to the end, so its run reaches into any tail. Returns its id.
pub fn a_long_uncompacted_session(store: &ProjectSessions, helper: bool) -> String {
    use aj_models::types::{StopReason, TextContent, Usage};
    let said = |text: String, tokens: u64| {
        let usage = Usage {
            input: tokens,
            output: 1,
            ..Usage::default()
        };
        let text = TextContent {
            text,
            text_signature: None,
        };
        Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(text)],
            usage,
            stop_reason: StopReason::Stop,
            ..AssistantMessage::empty()
        })
    };
    let sub = |log: &mut SessionLog, message: Message| {
        let message = AgentMessage::wire(message);
        let entry = LogEntryKind::Message { message };
        log.append(AgentId::Sub(1), entry).unwrap();
    };
    let mut log = SessionLog::create(store).unwrap();
    log.set_system_prompt("system".into()).unwrap();
    let output = "x".repeat(1024);
    let mut turn = 0;
    while log.last_seq() < 5_000 {
        append(&mut log, &format!("prompt {turn}"));
        add(&mut log, call(&format!("call-{turn}")));
        add(&mut log, result(&format!("call-{turn}"), &output));
        add(&mut log, said(format!("answer {turn}"), 100));
        if helper && turn == 20 {
            let head = log.head().cloned().unwrap();
            let settings = aj_agent::events::AgentSettings {
                context_window: 1000,
                provider: "p".into(),
                model_id: "m".into(),
                thinking: "off".into(),
                thinking_display: String::new(),
                speed: "default".into(),
                verbosity: "default".into(),
            };
            log.append_subagent_spawn(1, head, "help", "agent", None, true, &settings, false)
                .unwrap();
            sub(&mut log, Message::User(UserMessage::text("help")));
        }
        if helper && turn > 20 && turn % 5 == 0 {
            let id = format!("sub-{turn}");
            let mut asked = call(&id);
            if let Message::Assistant(asked) = &mut asked {
                asked.stop_reason = StopReason::ToolUse;
                asked.usage.input = 7;
            }
            sub(&mut log, asked);
            sub(&mut log, result(&id, &output));
        }
        turn += 1;
    }
    log.session_id().to_owned()
}

/// A session of a few thousand entries from `seed`: tool turns, model
/// changes, background sub-agents whose entries fall between the main
/// agent's, compactions and branches. Returns the heads of the branches
/// it left behind.
pub fn a_generated_session(session: &mut SessionLog, seed: u64) -> Vec<String> {
    use aj_agent::events::AgentSettings;
    use aj_models::types::{StopReason, Usage};

    // Odd and distinct for every seed, as the generator needs a nonzero state.
    let mut state = seed * 2 + 1;
    let mut roll = |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    let said = |text: &str, tokens: u64| {
        let usage = Usage {
            input: tokens,
            output: 1,
            ..Usage::default()
        };
        Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(aj_models::types::TextContent {
                text: text.into(),
                text_signature: None,
            })],
            usage,
            stop_reason: StopReason::Stop,
            ..AssistantMessage::empty()
        })
    };
    let settings = AgentSettings {
        context_window: 1000,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    let append = |log: &mut aj_session::ThreadLog<'_>, text: &str| {
        log.append(AgentId::Main, message(text)).unwrap().id
    };
    let add = |log: &mut aj_session::ThreadLog<'_>, message: Message| {
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(message),
            },
        )
        .unwrap()
        .id
    };
    let tool_turn = |log: &mut aj_session::ThreadLog<'_>, n: usize| {
        let prompt = append(log, &format!("prompt {n}"));
        add(log, call(&format!("call-{n}")));
        add(log, result(&format!("call-{n}"), &format!("output {n}")));
        prompt
    };
    let sub = |log: &mut aj_session::ThreadLog<'_>, n: usize, message: Message| {
        let message = AgentMessage::wire(message);
        let entry = LogEntryKind::Message { message };
        log.append(AgentId::Sub(n), entry).unwrap();
    };

    let first = self::tool_turn(session, 0);
    let mut branch_id = session.current_branch_id().unwrap();
    let (mut prompts, mut left) = (vec![first], Vec::new());
    // The running sub-agents, each with the call it has not answered yet.
    let mut running: Vec<(usize, Option<String>)> = Vec::new();
    // The sub-agents whose run has ended with an entry of it.
    let mut finished: Vec<usize> = Vec::new();
    let (mut spawned, mut compacted_at) = (0, 0);
    // The main agent's call that is still running, during which only the
    // sub-agents write.
    let mut calling: Option<String> = None;
    for step in 1..900 {
        let mut branch = session.bind_branch(branch_id).unwrap();
        let log = &mut branch;
        let action = match (roll(20), &calling) {
            (action @ (9..=15 | 18 | 19), _) | (action, None) => action,
            _ => continue,
        };
        match action {
            0..=7 => {
                prompts.push(tool_turn(log, step));
                add(log, said(&format!("answer {step}"), 10 + roll(90)));
            }
            // A step of a long turn: no prompt stands between the
            // sub-agents' entries around it.
            18 | 19 if !prompts.is_empty() => match calling.take() {
                Some(id) => drop(add(log, result(&id, "more"))),
                None => {
                    let id = format!("call-{step}");
                    add(log, call(&id));
                    calling = Some(id);
                }
            },
            8 => {
                let model = format!("m{step}");
                log.append(
                    AgentId::Main,
                    LogEntryKind::ModelChange {
                        provider: "p".into(),
                        model_id: model.to_string(),
                        context_window: 1000,
                    },
                )
                .unwrap();
            }
            9 | 10 if running.len() < 3 && !prompts.is_empty() => {
                spawned += 1;
                let head = log.head().cloned().unwrap();
                let task = format!("task {spawned}");
                log.append_subagent_spawn(
                    spawned, head, &task, "agent", None, true, &settings, false,
                )
                .unwrap();
                sub(log, spawned, Message::User(UserMessage::text(task)));
                running.push((spawned, None));
            }
            // The user talks to a sub-agent whose run is over.
            9..=15 if !finished.is_empty() && step % 3 == 0 => {
                let n = finished[usize::try_from(roll(97)).unwrap() % finished.len()];
                sub(
                    log,
                    n,
                    Message::User(UserMessage::text(format!("more {step}"))),
                );
                sub(log, n, said(&format!("continued {step}"), 4 + roll(5)));
            }
            9..=15 if !running.is_empty() => {
                let index = usize::try_from(roll(3)).unwrap() % running.len();
                let (n, waiting) = running[index].clone();
                match waiting {
                    Some(id) => {
                        sub(log, n, result(&id, &format!("sub output {step}")));
                        running[index].1 = None;
                    }
                    None if roll(4) == 0 => {
                        sub(log, n, said(&format!("report {step}"), 5 + roll(20)));
                        running.remove(index);
                        // Some runs end without an entry, as one cut off
                        // by a crash does.
                        if roll(4) != 0 {
                            let done = aj_agent::events::SubAgentConclusion::Completed;
                            log.append_subagent_end(n, done, &format!("report {step}"), None)
                                .unwrap();
                            finished.push(n);
                        }
                    }
                    None => {
                        let id = format!("sub-{n}-{step}");
                        let mut asked = call(&id);
                        if let Message::Assistant(asked) = &mut asked {
                            asked.stop_reason = StopReason::ToolUse;
                            asked.usage.input = 3 + roll(9);
                            // Text beside the call is the run's report
                            // until its bracket closes.
                            let text = aj_models::types::TextContent {
                                text: format!("working {step}"),
                                text_signature: None,
                            };
                            asked.content.insert(0, AssistantContent::Text(text));
                        }
                        sub(log, n, asked);
                        running[index].1 = Some(id);
                    }
                }
            }
            16 if prompts.len() > compacted_at + 40 => {
                let (kept, retained) = (prompts.len() - 12, prompts.len() - 30);
                let (kept, retained) = (prompts[kept].clone(), vec![prompts[retained].clone()]);
                let usage = Usage {
                    input: 7,
                    ..Usage::default()
                };
                log.append_compaction(
                    AgentId::Main,
                    "SUMMARY".into(),
                    kept,
                    retained,
                    9,
                    Some(4),
                    None,
                    usage,
                )
                .unwrap();
                compacted_at = prompts.len();
            }
            17 if step % 7 == 0 && prompts.len() > 60 => {
                left.push(log.head().cloned().unwrap());
                // Mostly a recent turn, sometimes one far back.
                let back = if roll(3) == 0 { 50 } else { 3 };
                prompts.truncate(prompts.len() - back);
                compacted_at = compacted_at.min(prompts.len());
                branch_id = session
                    .fork_branch(
                        prompts.last().unwrap(),
                        vec![message(&format!("branch {step}"))],
                        None,
                    )
                    .unwrap();
                running.clear();
                finished.clear();
            }
            _ => {}
        }
    }
    let mut branch = session.bind_branch(branch_id).unwrap();
    if let Some(id) = calling {
        add(&mut branch, result(&id, "more"));
    }
    prompts.push(tool_turn(&mut branch, 900));
    left.push(branch.head().cloned().unwrap());
    left
}
