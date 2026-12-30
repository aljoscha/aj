use super::interruptions::{held, next};
use super::*;
use aj_wire::{ForkPoint, ForkRequest, ForkStart, ThreadAddress};

fn complete(created: aj_wire::ThreadCreated) -> ThreadAddress {
    assert!(created.incomplete.is_none(), "{:?}", created.incomplete);
    created.address
}

async fn address(h: &Harness, session: &str) -> ThreadAddress {
    let handles = h.host.local_handles(session).await.unwrap();
    ThreadAddress {
        session: session.to_owned(),
        thread: handles.journal.id().unwrap(),
    }
}

async fn transcript(h: &Harness, address: &ThreadAddress) -> String {
    let handles = h.host.thread_local_handles(address.thread).await.unwrap();
    let snapshot = handles
        .journal
        .lock()
        .await
        .read_history(AgentId::Main)
        .read()
        .unwrap();
    serde_json::to_string(
        &snapshot
            .agent_history(AgentId::Main)
            .unwrap()
            .agent_messages(),
    )
    .unwrap()
}

#[tokio::test]
async fn fork_prompt_from_unanswered_history_is_not_a_continue_gesture() {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.prompt(&session, "source question still awaiting an answer")
        .await;
    let source_request = next(&mut requests).await;
    let original = address(&h, &session).await;
    let handles = h.host.thread_local_handles(original.thread).await.unwrap();
    let at = {
        let log = handles.journal.lock().await;
        let snapshot = log.read_history(AgentId::Main).read().unwrap();
        assert!(aj_session::turn_unanswered(
            &snapshot.agent_history(AgentId::Main).unwrap()
        ));
        log.head().unwrap().clone()
    };
    let fork = complete(
        h.host
            .fork(
                original.thread,
                ForkRequest {
                    at: ForkPoint::Entry(at),
                    changes: Default::default(),
                    start: ForkStart::Prompt {
                        input: aj_wire::PromptInput::Text {
                            text: "answer this different question instead".into(),
                        },
                    },
                },
            )
            .await
            .unwrap(),
    );
    let fork_request = next(&mut requests).await;
    let said = super::sub_agents::said(&fork_request);
    assert!(
        said.iter()
            .any(|text| text.contains("source question still awaiting an answer"))
    );
    assert!(
        said.iter()
            .any(|text| text.contains("answer this different question instead"))
    );
    assert!(
        !said
            .iter()
            .any(|text| text.contains("The previous turn was interrupted before it finished")),
        "{said:?}"
    );
    assert_ne!(original.thread, fork.thread);
    assert!(!source_request.cancel.is_cancelled());
    fork_request.answer(finalized_text_message("fork answer"));
    source_request.answer(finalized_text_message("source answer"));
    h.host.shutdown().await;
}

#[tokio::test]
async fn fork_and_original_run_concurrently_without_moving_either_owner() {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.prompt(&session, "shared starting point").await;
    let base = next(&mut requests).await;
    let mut initial = Client::attach(&h.host, &session).await;
    base.answer(finalized_text_message("shared answer"));
    initial.pump_until_idle().await;
    let original = address(&h, &session).await;
    let handles = h.host.thread_local_handles(original.thread).await.unwrap();
    let fork_at = handles.journal.lock().await.head().unwrap().clone();
    let original_epoch = epoch_of(&initial.applied);

    h.host
        .thread_command(
            original.thread,
            Command::Prompt {
                agent: AgentId::Main,
                content: vec![UserContent::text("original-only question")],
            },
        )
        .await
        .unwrap();
    let original_request = next(&mut requests).await;
    let fork = h
        .host
        .fork(
            original.thread,
            ForkRequest {
                at: ForkPoint::Entry(fork_at),
                changes: Default::default(),
                start: ForkStart::Prompt {
                    input: aj_wire::PromptInput::Text {
                        text: "fork-only question".into(),
                    },
                },
            },
        )
        .await
        .map(complete)
        .unwrap();
    let fork_request = next(&mut requests).await;
    assert_ne!(original.thread, fork.thread);
    assert!(
        !original_request.cancel.is_cancelled(),
        "forking must leave source inference alive"
    );
    assert_ne!(original_request.cache_key, fork_request.cache_key);
    assert!(
        !super::sub_agents::said(&original_request)
            .iter()
            .any(|text| text.contains("fork-only"))
    );
    assert!(
        !super::sub_agents::said(&fork_request)
            .iter()
            .any(|text| text.contains("original-only"))
    );

    let mut stream = h
        .host
        .attach(&[
            AttachRequest {
                session: session.clone(),
                thread: Some(original.thread),
                cursor: None,
            },
            AttachRequest {
                session: session.clone(),
                thread: Some(fork.thread),
                cursor: None,
            },
        ])
        .await
        .unwrap();
    let attached = frames_until(
        &mut stream,
        "both thread blocks",
        |frame| matches!(frame, Frame::CaughtUp { thread: Some(id), .. } if *id == fork.thread),
    )
    .await;
    for thread in [original.thread, fork.thread] {
        assert!(attached.iter().any(|frame| matches!(frame, Frame::State { thread: Some(id), working: true, .. } if *id == thread)));
    }
    assert!(attached.iter().any(|frame| matches!(frame, Frame::State { thread: Some(id), epoch, .. } if *id == original.thread && epoch == &original_epoch)));
    fork_request.answer(finalized_text_message("fork-only answer"));
    frames_until(&mut stream, "fork finishes", |frame| matches!(frame, Frame::State { thread: Some(id), working: false, .. } if *id == fork.thread)).await;
    assert!(!original_request.cancel.is_cancelled());
    assert!(
        h.host
            .sessions()
            .await
            .unwrap()
            .sessions
            .into_iter()
            .find(|row| row.id == session)
            .unwrap()
            .threads
            .iter()
            .any(|row| row.id == original.thread && row.working)
    );
    original_request.answer(finalized_text_message("original-only answer"));
    frames_until(&mut stream, "original finishes", |frame| matches!(frame, Frame::State { thread: Some(id), working: false, .. } if *id == original.thread)).await;

    let original_text = transcript(&h, &original).await;
    let fork_text = transcript(&h, &fork).await;
    assert!(original_text.contains("original-only answer"));
    assert!(!original_text.contains("fork-only"));
    assert!(fork_text.contains("fork-only answer"));
    assert!(!fork_text.contains("original-only"));
    assert!(
        h.host.command(&session, Command::Continue).await.is_err(),
        "an unqualified command must not guess a thread"
    );
    h.host.shutdown().await;
}

#[tokio::test]
async fn concurrent_children_reuse_numbers_and_notify_only_their_owners() {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.prompt(&session, "shared base").await;
    let base = next(&mut requests).await;
    let mut initial = Client::attach(&h.host, &session).await;
    base.answer(finalized_text_message("base complete"));
    initial.pump_until_idle().await;
    let a = address(&h, &session).await;
    let handles = h.host.thread_local_handles(a.thread).await.unwrap();
    let at = handles.journal.lock().await.head().unwrap().clone();
    let b = h
        .host
        .fork(
            a.thread,
            ForkRequest {
                at: ForkPoint::Entry(at),
                changes: Default::default(),
                start: aj_wire::ForkStart::Prompt {
                    input: aj_wire::PromptInput::Text {
                        text: "create alternative".into(),
                    },
                },
            },
        )
        .await
        .map(complete)
        .unwrap();
    let mut fork_client = Client::attach_branch(&h.host, &b).await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("fork ready"));
    fork_client.pump_until_idle().await;
    let mut stream = h
        .host
        .attach(&[
            AttachRequest {
                session: session.clone(),
                thread: Some(a.thread),
                cursor: None,
            },
            AttachRequest {
                session: session.clone(),
                thread: Some(b.thread),
                cursor: None,
            },
        ])
        .await
        .unwrap();
    frames_until(
        &mut stream,
        "both threads attached",
        |frame| matches!(frame, Frame::CaughtUp { thread: Some(id), .. } if *id == b.thread),
    )
    .await;

    let mut children = Vec::new();
    let mut parents = Vec::new();
    for (owner, name) in [(&a, "A"), (&b, "B")] {
        h.host
            .thread_command(
                owner.thread,
                Command::Prompt {
                    agent: AgentId::Main,
                    content: vec![UserContent::text(format!("delegate {name}"))],
                },
            )
            .await
            .unwrap();
        let main = next(&mut requests).await;
        main.answer(calling(
            "delegate",
            name,
            "agent",
            serde_json::json!({
                "task": format!("child {name}"), "run_in_background": true
            }),
        ));
        for _ in 0..2 {
            let request = next(&mut requests).await;
            if request
                .cache_key
                .as_deref()
                .is_some_and(|key| key.contains(":sub:"))
            {
                children.push(request);
            } else {
                parents.push(request);
            }
        }
    }
    assert_eq!(children.len(), 2);
    assert_eq!(parents.len(), 2);
    let a_handles = h.host.thread_local_handles(a.thread).await.unwrap();
    let b_handles = h.host.thread_local_handles(b.thread).await.unwrap();
    let a_ids = a_handles.registry.ids();
    let b_ids = b_handles.registry.ids();
    assert_eq!((a_ids.len(), b_ids.len()), (1, 1));
    assert_eq!(
        a_ids, b_ids,
        "each user thread allocates its own child numbers"
    );
    assert_ne!(children[0].cache_key, children[1].cache_key);
    let a_key = parents[0].cache_key.clone();
    let b_key = parents[1].cache_key.clone();
    for (request, name) in parents
        .into_iter()
        .zip(["A parent ready", "B parent ready"])
    {
        request.answer(finalized_text_message(name));
    }
    frames_until(&mut stream, "parents answered", |frame| {
        frame.thread() == Some(b.thread)
            && assistant_text(std::slice::from_ref(frame)).contains("B parent ready")
    })
    .await;

    let mut children = children.into_iter();
    children
        .next()
        .unwrap()
        .answer(finalized_text_message("A unique evidence"));
    let a_callback = next(&mut requests).await;
    assert_eq!(a_callback.cache_key, a_key);
    assert!(
        super::sub_agents::said(&a_callback)
            .iter()
            .any(|text| text.contains("A unique evidence"))
    );
    assert!(b_handles.journal.waiting(AgentId::Main).is_empty());
    let b_child = children.next().unwrap();
    assert!(!b_child.cancel.is_cancelled());
    a_callback.answer(finalized_text_message("A notification handled"));
    b_child.answer(finalized_text_message("B unique evidence"));
    let b_callback = next(&mut requests).await;
    assert_eq!(b_callback.cache_key, b_key);
    let received = super::sub_agents::said(&b_callback);
    assert!(
        received
            .iter()
            .any(|text| text.contains("B unique evidence"))
    );
    assert!(
        !received
            .iter()
            .any(|text| text.contains("A unique evidence"))
    );
    b_callback.answer(finalized_text_message("B notification handled"));
    frames_until(&mut stream, "B handled its notification", |frame| {
        frame.thread() == Some(b.thread)
            && assistant_text(std::slice::from_ref(frame)).contains("B notification handled")
    })
    .await;
    assert!(!transcript(&h, &a).await.contains("B unique evidence"));
    assert!(!transcript(&h, &b).await.contains("A unique evidence"));
    h.host.shutdown().await;
}

#[tokio::test]
async fn named_branches_and_interrupted_owners_survive_session_shutdown() {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.host
        .command(
            &session,
            Command::Tag {
                tag: Some("session group".into()),
            },
        )
        .await
        .unwrap();
    assert!(
        h.host
            .local_handles(&session)
            .await
            .unwrap()
            .journal
            .id()
            .is_none()
    );
    h.prompt(&session, "shared base").await;
    let base = next(&mut requests).await;
    let mut initial = Client::attach(&h.host, &session).await;
    base.answer(finalized_text_message("base complete"));
    initial.pump_until_idle().await;
    let a = address(&h, &session).await;
    h.host
        .thread_command(
            a.thread,
            Command::Tag {
                tag: Some("original".into()),
            },
        )
        .await
        .unwrap();
    let a_handles = h.host.thread_local_handles(a.thread).await.unwrap();
    let at = a_handles.journal.lock().await.head().unwrap().clone();
    let b = h
        .host
        .fork(
            a.thread,
            ForkRequest {
                at: ForkPoint::Entry(at),
                changes: Default::default(),
                start: aj_wire::ForkStart::Prompt {
                    input: aj_wire::PromptInput::Text {
                        text: "create alternative".into(),
                    },
                },
            },
        )
        .await
        .map(complete)
        .unwrap();
    let mut fork_client = Client::attach_branch(&h.host, &b).await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("fork ready"));
    fork_client.pump_until_idle().await;
    h.host
        .thread_command(
            b.thread,
            Command::Tag {
                tag: Some("alternative".into()),
            },
        )
        .await
        .unwrap();
    h.host
        .thread_command(b.thread, Command::Archive { archived: true })
        .await
        .unwrap();
    assert!(
        requests.try_recv().is_err(),
        "naming and archiving start no inference"
    );
    let rows = h.host.sessions().await.unwrap();
    let row = rows.sessions.iter().find(|row| row.id == session).unwrap();
    assert_eq!(row.tag.as_deref(), Some("original"));
    assert!(!row.archived);
    assert!(
        row.threads.iter().any(|row| row.id == a.thread
            && row.tag.as_deref() == Some("original")
            && !row.archived)
    );
    assert!(row.threads.iter().any(|row| row.id == b.thread
        && row.tag.as_deref() == Some("alternative")
        && row.archived));

    let mut running = Vec::new();
    for (thread, text) in [
        (&a, "A interrupted question"),
        (&b, "B interrupted question"),
    ] {
        h.host
            .thread_command(
                thread.thread,
                Command::Prompt {
                    agent: AgentId::Main,
                    content: vec![UserContent::text(text)],
                },
            )
            .await
            .unwrap();
        running.push(next(&mut requests).await);
    }
    let b_handles = h.host.thread_local_handles(b.thread).await.unwrap();
    h.host.shutdown().await;
    assert!(a_handles.journal.is_closed());
    assert!(b_handles.journal.is_closed());
    assert!(running.iter().all(|request| request.cancel.is_cancelled()));

    let (reopened, mut requests) = super::interruptions::held_over(&h);
    let rows = reopened
        .host
        .sessions()
        .await
        .unwrap()
        .sessions
        .into_iter()
        .find(|row| row.id == session)
        .unwrap()
        .threads;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| !row.live));
    let _ = reopened
        .host
        .thread_history(b.thread, AgentId::Main, u64::MAX, 100)
        .await
        .unwrap();
    assert!(
        reopened
            .host
            .sessions()
            .await
            .unwrap()
            .sessions
            .into_iter()
            .find(|row| row.id == session)
            .unwrap()
            .threads
            .iter()
            .all(|row| !row.live),
        "reading history must not materialize a thread"
    );
    let b_handles = reopened.host.thread_local_handles(b.thread).await.unwrap();
    let a_handles = reopened.host.thread_local_handles(a.thread).await.unwrap();
    assert_eq!(
        b_handles.journal.turn(AgentId::Main),
        aj_session::TurnState::Interrupted
    );
    assert_eq!(
        a_handles.journal.turn(AgentId::Main),
        aj_session::TurnState::Interrupted
    );
    assert!(
        requests.try_recv().is_err(),
        "opening threads restarts no inference"
    );
    for (thread, own, other) in [
        (&b, "B interrupted question", "A interrupted question"),
        (&a, "A interrupted question", "B interrupted question"),
    ] {
        reopened
            .host
            .thread_command(thread.thread, Command::Continue)
            .await
            .unwrap();
        let request = next(&mut requests).await;
        let text = super::sub_agents::said(&request);
        assert!(text.iter().any(|text| text.contains(own)));
        assert!(!text.iter().any(|text| text.contains(other)));
        let mut stream = reopened
            .host
            .attach(&[AttachRequest {
                session: session.clone(),
                thread: Some(thread.thread),
                cursor: None,
            }])
            .await
            .unwrap();
        frames_until(&mut stream, "reopened thread attached", |frame| {
            matches!(frame, Frame::CaughtUp { .. })
        })
        .await;
        request.answer(finalized_text_message("resumed answer"));
        frames_until(&mut stream, "resumed answer committed", |frame| {
            assistant_text(std::slice::from_ref(frame)).contains("resumed answer")
        })
        .await;
    }
    reopened.host.shutdown().await;
}

#[tokio::test]
async fn a_fork_accepted_before_startup_failure_returns_its_durable_address() {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.prompt(&session, "base").await;
    let base = next(&mut requests).await;
    let mut client = Client::attach(&h.host, &session).await;
    base.answer(finalized_text_message("base answer"));
    client.pump_until_idle().await;
    let source = address(&h, &session).await;
    let handles = h.host.thread_local_handles(source.thread).await.unwrap();
    // A stored call without its result is a legal fork point. Recovery of
    // the new thread must answer it before driving the accepted prompt.
    let at = handles
        .journal
        .record(|log| {
            log.append(
                AgentId::Main,
                aj_session::LogEntryKind::Message {
                    message: aj_agent::message::AgentMessage::wire(
                        aj_models::types::Message::Assistant(calling(
                            "pending tool",
                            "pending",
                            "bash",
                            serde_json::json!({"command": "true"}),
                        )),
                    ),
                },
            )
        })
        .await
        .unwrap()
        .id;
    // Enqueuing the first input writes no entry. The first entry
    // write is the new writer's recovery of the unanswered tool call.
    h.persistence.refuse_sqlite_entry_writes(true);
    let created = h
        .host
        .fork(
            source.thread,
            ForkRequest {
                at: ForkPoint::Entry(at),
                changes: Default::default(),
                start: ForkStart::Prompt {
                    input: aj_wire::PromptInput::Text {
                        text: "accepted fork input".into(),
                    },
                },
            },
        )
        .await
        .expect("creation committed even though recovery could not append");
    h.persistence.refuse_sqlite_entry_writes(false);
    assert!(created.incomplete.is_some());
    assert_ne!(created.address.thread, source.thread);
    assert_eq!(h.persistence.thread_summaries(&session).unwrap().len(), 2);
    h.host.shutdown().await;
    let stored = aj_session::ThreadLog::resume(&h.persistence, &session).unwrap();
    assert_eq!(stored.thread_id(), Some(source.thread));
    let stored =
        aj_session::ThreadLog::open_thread(&h.persistence, &session, created.address.thread)
            .unwrap();
    assert_eq!(
        stored.waiting(AgentId::Main).input().unwrap().1.text(),
        "accepted fork input"
    );
}

#[tokio::test]
async fn a_writer_failure_leaves_the_sibling_attached_and_writable() {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.prompt(&session, "base").await;
    let base = next(&mut requests).await;
    let mut initial = Client::attach(&h.host, &session).await;
    base.answer(finalized_text_message("base answer"));
    initial.pump_until_idle().await;
    let a = address(&h, &session).await;
    let handles = h.host.thread_local_handles(a.thread).await.unwrap();
    let at = handles.journal.lock().await.head().unwrap().clone();
    let b = complete(
        h.host
            .fork(
                a.thread,
                ForkRequest {
                    at: ForkPoint::Entry(at),
                    changes: Default::default(),
                    start: aj_wire::ForkStart::Prompt {
                        input: aj_wire::PromptInput::Text {
                            text: "create alternative".into(),
                        },
                    },
                },
            )
            .await
            .unwrap(),
    );
    let mut fork_client = Client::attach_branch(&h.host, &b).await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("fork ready"));
    fork_client.pump_until_idle().await;
    let mut streams = Vec::new();
    for address in [&a, &b] {
        let mut stream = h
            .host
            .attach(&[AttachRequest {
                session: session.clone(),
                thread: Some(address.thread),
                cursor: None,
            }])
            .await
            .unwrap();
        frames_until(&mut stream, "thread block", |frame| {
            matches!(frame, Frame::CaughtUp { .. })
        })
        .await;
        streams.push(stream);
    }
    h.host
        .thread_command(
            a.thread,
            Command::Prompt {
                agent: AgentId::Main,
                content: vec![UserContent::text("write a response")],
            },
        )
        .await
        .unwrap();
    let response = next(&mut requests).await;
    aj_session::fail_sqlite_commits(&mut *handles.log.lock().await);
    response.answer(finalized_text_message("this write fails"));
    let frames = frames_until(
        &mut streams[0],
        "thread storage failure",
        |frame| matches!(frame, Frame::Error{code,..} if code=="persistence_failed"),
    )
    .await;
    assert!(matches!(frames.last().unwrap(),Frame::Error{thread:Some(id),..} if *id==a.thread));
    branch_prompt(&h.host, &b, "sibling still works").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("still attached"));
    fork_client.pump_until_idle().await;
    assert!(transcript(&h, &b).await.contains("still attached"));
    let frames = frames_until(
        &mut streams[1],
        "sibling activity",
        |frame| matches!(frame,Frame::Entries{thread:Some(id),..} if *id==b.thread),
    )
    .await;
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, Frame::Error { .. } | Frame::Reset { .. }))
    );
    h.host.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn forks_copy_committed_code_values_but_leave_live_cells_with_the_source() {
    fn exec(id: &str, source: &str) -> AssistantMessage {
        let mut response = calling(
            "code",
            id,
            "exec",
            serde_json::json!(format!("// @exec: {{\"yield_time_ms\":600000}}\n{source}")),
        );
        for content in &mut response.content {
            if let AssistantContent::ToolCall(call) = content {
                call.is_raw = true;
            }
        }
        response
    }
    let (h, mut requests, _) = super::interruptions::held_in_code_mode();
    let session = h.create().await;
    h.prompt(&session, "keep code state").await;
    next(&mut requests)
        .await
        .answer(exec("save", "store('baseline', {value: 17});"));
    next(&mut requests).await.answer(exec(
        "open",
        "store('pending', 99); yield_control(); await new Promise(() => {});",
    ));
    let original_request = next(&mut requests).await;
    let source = address(&h, &session).await;
    let original = h.host.thread_local_handles(source.thread).await.unwrap();
    let at = original.journal.lock().await.head().unwrap().clone();
    let tasks = original.task_registry.snapshot();
    assert_eq!(tasks.len(), 1);
    assert!(matches!(
        tasks[0].kind,
        aj_agent::tool::TaskKind::CodeMode { .. }
    ));
    assert_eq!(tasks[0].status, aj_agent::tool::TaskStatus::Running);
    let cell = tasks[0].id;
    let fork = complete(
        h.host
            .fork(
                source.thread,
                ForkRequest {
                    at: ForkPoint::Entry(at),
                    changes: Default::default(),
                    start: ForkStart::Prompt {
                        input: aj_wire::PromptInput::Text {
                            text: "use the saved value independently".into(),
                        },
                    },
                },
            )
            .await
            .unwrap(),
    );
    let fork_request = next(&mut requests).await;
    let alternative = h.host.thread_local_handles(fork.thread).await.unwrap();
    assert!(alternative.task_registry.snapshot().is_empty());
    assert_eq!(
        original.task_registry.summary(cell).unwrap().status,
        aj_agent::tool::TaskStatus::Running
    );
    assert!(!original_request.cancel.is_cancelled());
    assert!(matches!(
        h.host
            .thread_command(fork.thread, Command::KillTask { task: cell })
            .await,
        Err(HostError::UnknownTask(_))
    ));
    fork_request.answer(exec("copy", "store('fork_only', load('baseline'));"));
    let fork_next = next(&mut requests).await;
    let values = |snapshot: aj_session::LogSnapshot| {
        snapshot
            .agent_history(AgentId::Main)
            .unwrap()
            .code_mode_store()
    };
    let fork_values = values(alternative.journal.lock().await.state().unwrap());
    assert_eq!(
        fork_values.get("fork_only"),
        Some(&serde_json::json!({"value":17}))
    );
    assert!(!fork_values.contains_key("pending"));
    let source_values = values(original.journal.lock().await.state().unwrap());
    assert!(!source_values.contains_key("fork_only"));
    fork_next.answer(finalized_text_message("fork used its values"));
    original_request.answer(finalized_text_message("source still owns its cell"));
    h.host.shutdown().await;
}

#[tokio::test]
async fn navigation_and_metadata_do_not_open_cold_threads_and_default_is_original_main() {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.prompt(&session, "original history").await;
    let base = next(&mut requests).await;
    let mut client = Client::attach(&h.host, &session).await;
    base.answer(finalized_text_message("original answer"));
    client.pump_until_idle().await;
    let original = address(&h, &session).await;
    let handles = h.host.thread_local_handles(original.thread).await.unwrap();
    let at = handles.journal.lock().await.head().unwrap().clone();
    let fork = complete(
        h.host
            .fork(
                original.thread,
                ForkRequest {
                    at: ForkPoint::Entry(at),
                    changes: Default::default(),
                    start: ForkStart::Prompt {
                        input: aj_wire::PromptInput::Text {
                            text: "fork-only history".into(),
                        },
                    },
                },
            )
            .await
            .unwrap(),
    );
    let mut fork_client = Client::attach_branch(&h.host, &fork).await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("fork answer"));
    fork_client.pump_until_idle().await;
    h.host
        .thread_command(
            original.thread,
            Command::Prompt {
                agent: AgentId::Main,
                content: vec![UserContent::text("unfinished original turn")],
            },
        )
        .await
        .unwrap();
    let _unfinished = next(&mut requests).await;
    h.host.shutdown().await;
    let cold = h.revive(Vec::new());
    assert_eq!(
        cold.host.open_target(&session, None).await.unwrap(),
        Some(original.thread)
    );
    assert_eq!(
        cold.host
            .open_target(&session, Some(fork.thread))
            .await
            .unwrap(),
        Some(fork.thread)
    );
    for thread in [aj_session::ThreadId::nil(), aj_session::ThreadId::max()] {
        let invalid = ThreadAddress {
            session: session.clone(),
            thread,
        };
        let expected = "unknown_thread";
        assert_eq!(
            cold.host
                .open_target(&session, Some(thread))
                .await
                .unwrap_err()
                .code(),
            expected
        );
        assert_eq!(
            cold.host
                .thread_environment(invalid.thread)
                .await
                .unwrap_err()
                .code(),
            expected
        );
        assert_eq!(
            cold.host
                .thread_command(invalid.thread, Command::Continue)
                .await
                .unwrap_err()
                .code(),
            expected
        );
    }
    assert!(
        cold.host
            .command(&session, Command::Continue)
            .await
            .is_err()
    );
    cold.host
        .thread_command(
            original.thread,
            Command::Tag {
                tag: Some("main name".into()),
            },
        )
        .await
        .unwrap();
    cold.host
        .thread_command(
            fork.thread,
            Command::Tag {
                tag: Some("fork name".into()),
            },
        )
        .await
        .unwrap();
    cold.host
        .thread_command(fork.thread, Command::Archive { archived: true })
        .await
        .unwrap();
    cold.host
        .command(&session, Command::Archive { archived: true })
        .await
        .unwrap();
    let row = summary(&cold.host, &session).await.unwrap();
    assert!(!row.live);
    assert!(
        row.threads
            .iter()
            .all(|thread| !thread.live && !thread.working)
    );
    assert_eq!(row.tag.as_deref(), Some("main name"));
    assert!(row.archived);
    assert!(
        row.threads
            .iter()
            .find(|thread| thread.id == fork.thread)
            .unwrap()
            .archived
    );

    let _fork_first = Client::attach_branch(&cold.host, &fork).await;
    assert!(
        cold.persistence
            .thread_summaries(&session)
            .unwrap()
            .iter()
            .find(|row| row.id == original.thread)
            .unwrap()
            .has_open_turn
    );
    cold.host
        .thread_command(
            original.thread,
            Command::Tag {
                tag: Some("main name".into()),
            },
        )
        .await
        .unwrap();
    assert!(
        cold.persistence
            .thread_summaries(&session)
            .unwrap()
            .iter()
            .find(|row| row.id == original.thread)
            .unwrap()
            .has_open_turn,
        "metadata must not settle an unmaterialized sibling's turn"
    );

    assert_eq!(
        cold.host.open_target(&session, None).await.unwrap(),
        Some(original.thread)
    );
    let history = cold
        .host
        .history(&session, AgentId::Main, u64::MAX, 100)
        .await
        .unwrap();
    assert!(
        !serde_json::to_string(&history)
            .unwrap()
            .contains("fork-only history")
    );
    let root = cold.host.local_handles(&session).await.unwrap();
    assert_eq!(root.journal.id(), Some(original.thread));
    assert_eq!(
        summary(&cold.host, &session).await.unwrap().tag.as_deref(),
        Some("main name")
    );
    cold.host.shutdown().await;
}

#[tokio::test]
async fn separate_hosts_can_fork_and_write_siblings_without_taking_over() {
    let a = Harness::new(vec![
        finalized_text_message("base answer"),
        finalized_text_message("original answer"),
    ]);
    let session = a.create().await;
    let mut client = Client::attach(&a.host, &session).await;
    a.prompt(&session, "base").await;
    client.pump_until_idle().await;
    let original = address(&a, &session).await;
    let at = a
        .host
        .thread_local_handles(original.thread)
        .await
        .unwrap()
        .journal
        .lock()
        .await
        .head()
        .unwrap()
        .clone();
    let b = a.revive(vec![
        finalized_text_message("fork answer"),
        finalized_text_message("after deletion"),
    ]);
    assert!(matches!(
        b.host.thread_local_handles(original.thread).await,
        Err(HostError::Locked { .. })
    ));
    let fork = fork_with_prompt(
        &b.host,
        &original,
        ForkPoint::Entry(at),
        Default::default(),
        "fork prompt",
    )
    .await;
    let mut fork_client = Client::attach_branch(&b.host, &fork).await;
    if fork_client.client.working() {
        fork_client.pump_until_idle().await;
    }
    assert!(matches!(
        a.host.thread_local_handles(fork.thread).await,
        Err(HostError::Locked { .. })
    ));
    branch_prompt(&a.host, &original, "original prompt").await;
    client.pump_until_idle().await;
    assert!(transcript(&a, &original).await.contains("original answer"));
    assert!(!transcript(&b, &fork).await.contains("original answer"));
    assert!(matches!(
        a.host.delete(&session, None, None).await,
        Err(HostError::Locked { .. })
    ));
    let plan = a
        .host
        .delete(&session, Some(original.thread), None)
        .await
        .unwrap();
    a.host
        .delete(&session, Some(original.thread), Some(&plan))
        .await
        .unwrap();
    branch_prompt(&b.host, &fork, "after deletion").await;
    fork_client.pump_until_idle().await;
    let history = transcript(&b, &fork).await;
    assert!(
        history.contains("base answer")
            && history.contains("fork answer")
            && history.contains("after deletion")
    );
    a.host.shutdown().await;
    b.host.shutdown().await;
}
