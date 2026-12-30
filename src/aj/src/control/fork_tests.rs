use super::*;
use crate::remote::tests::{HostHandles, addr, bounded, host_setup, scripted, snapshot};
use crate::remote::{IdentityGate, RemoteServer};
use aj_app::test_support::finalized_text_message;
use aj_wire::{ForkPoint, ForkRequest, ThreadAddress};
use std::time::Duration;

#[test]
fn cli_thread_targets_refuse_ambiguous_suffixes_and_host_copies() {
    let a = ThreadId::from_u128(0x1_dead_beef);
    let b = ThreadId::from_u128(0x2_dead_beef);
    let row = |host: &str, id: ThreadId| -> aj_wire::SessionSummary {
        serde_json::from_value(serde_json::json!({
            "id":format!("{host}:session"), "host":host, "live":false,"working":false,
            "last_activity":"2026-01-02T03:04:05Z",
            "threads":[{"id":id,"last_activity":"2026-01-02T03:04:05Z"}]
        }))
        .unwrap()
    };
    let mut rows = [row("east", a), row("west", b)];
    rows[1].other_project = true;
    assert_eq!(
        resolve_target(&rows, "east:session").unwrap(),
        ("east:session".into(), None)
    );
    assert!(
        resolve_target(&rows, "deadbeeF")
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
    );
    assert_eq!(
        resolve_target(&rows, "2DEADBEEF").unwrap(),
        ("west:session".into(), Some(b))
    );
    assert!(resolve_target(&rows, "east:eadbeef").is_err());
    let copies = [row("east", a), row("west", a)];
    assert!(resolve_target(&copies, &a.to_string()).is_err());
    assert_eq!(
        resolve_target(&copies, "east:deadbeef").unwrap(),
        ("east:session".into(), Some(a))
    );
    assert_eq!(
        resolve_target(&copies, &format!("west:{a}")).unwrap(),
        ("west:session".into(), Some(a))
    );
}

async fn settled(control: &Control, address: &ThreadAddress) -> String {
    let mut stream = control
        .attach_all(&[AttachRequest {
            session: address.session.clone(),
            thread: Some(address.thread),
            cursor: None,
        }])
        .await
        .unwrap();
    bounded("thread attach and completion", async {
        let mut caught = false;
        let mut working = true;
        let mut epoch = None;
        loop {
            match stream.recv().await {
                ControlFrame::Frame(Frame::State {
                    thread: Some(thread),
                    epoch: current,
                    working: busy,
                    ..
                }) if thread == address.thread => {
                    working = busy;
                    epoch = Some(current);
                }
                ControlFrame::Frame(Frame::CaughtUp {
                    thread: Some(thread),
                    ..
                }) if thread == address.thread => caught = true,
                ControlFrame::Frame(Frame::Error { message, .. }) => panic!("{message}"),
                ControlFrame::Frame(_) => {}
                ControlFrame::Lost(error) => panic!("thread stream lost: {error}"),
                ControlFrame::Closed => panic!("thread stream ended"),
            }
            if caught && !working {
                return epoch.unwrap();
            }
        }
    })
    .await
}

#[tokio::test]
async fn named_fork_operations_match_local_and_remote_without_switching_source() {
    let root = aj_agent::test_scratch::process_lifetime_root();
    let dir = Box::leak(Box::new(tempfile::TempDir::new_in(root).unwrap()));
    let provider = scripted(vec![finalized_text_message("reply"); 8], 0, Duration::ZERO);
    let host = Host::new(host_setup(
        dir,
        snapshot(provider),
        HostHandles::new(dir),
        None,
    ))
    .unwrap();
    let server = RemoteServer::bind_with(
        host.clone(),
        addr("127.0.0.1:0"),
        IdentityGate::local(),
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    for control in [
        Control::local(host.clone()),
        Control::remote(RemoteClient::new(&server.url()).unwrap()),
    ] {
        let session = control
            .create(
                None,
                None,
                Some(vec![UserContent::text("shared base")]),
                Some("group".into()),
                None,
            )
            .await
            .unwrap();
        let row = control
            .sessions()
            .await
            .unwrap()
            .sessions
            .into_iter()
            .find(|row| row.id == session)
            .unwrap();
        let original = ThreadAddress {
            session: session.clone(),
            thread: row.threads[0].id,
        };
        assert_eq!(
            control.open_target(&session, None).await.unwrap(),
            Some(original.thread),
            "create with a prompt already has a stored target"
        );
        let epoch = settled(&control, &original).await;
        let anchor = host
            .thread_local_handles(original.thread)
            .await
            .unwrap()
            .journal
            .lock()
            .await
            .head()
            .unwrap()
            .clone();
        let fork = control
            .fork(
                &original,
                ForkRequest {
                    at: ForkPoint::Entry(anchor),
                    changes: Default::default(),
                    start: aj_wire::ForkStart::Prompt {
                        input: aj_wire::PromptInput::Text {
                            text: "create alternative".into(),
                        },
                    },
                },
            )
            .await
            .unwrap();
        assert!(fork.incomplete.is_none());
        let fork = fork.address;
        control
            .thread_command(
                &fork,
                Command::Tag {
                    tag: Some("alternative".into()),
                },
            )
            .await
            .unwrap();
        assert_ne!(fork.thread, original.thread);
        assert_eq!(
            settled(&control, &original).await,
            epoch,
            "forking did not replace the source runtime"
        );
        control
            .thread_command(
                &original,
                Command::Tag {
                    tag: Some("original".into()),
                },
            )
            .await
            .unwrap();
        control
            .thread_command(
                &fork,
                Command::Env {
                    key: "BRANCH_TEST".into(),
                    value: Some("fork".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            control
                .environment_at(&session, Some(fork.thread))
                .await
                .unwrap()
                .get("BRANCH_TEST")
                .map(String::as_str),
            Some("fork")
        );
        assert!(
            !control
                .environment_at(&session, Some(original.thread))
                .await
                .unwrap()
                .contains_key("BRANCH_TEST")
        );
        let fork_info = control
            .thread_info_at(&session, Some(fork.thread))
            .await
            .unwrap();
        let source_info = control
            .thread_info_at(&session, Some(original.thread))
            .await
            .unwrap();
        assert!(source_info.predecessors.is_empty());
        assert_eq!(fork_info.predecessors.len(), 1);
        assert_eq!(fork_info.predecessors[0].id, original.thread);
        assert_eq!(
            fork_info.predecessors[0].tokens,
            source_info.usage.total_tokens
        );
        assert_eq!(fork_info.user_messages, 1);
        assert_eq!(source_info.user_messages, 1);
        let group = control.session_info(&session).await.unwrap();
        assert_eq!(group.user_messages, 2);
        assert_eq!(
            group.usage.total_tokens,
            fork_info.usage.total_tokens + source_info.usage.total_tokens
        );
        assert_eq!(
            fork_info
                .thread_env
                .unwrap()
                .get("BRANCH_TEST")
                .map(String::as_str),
            Some("fork")
        );
        assert!(
            !source_info
                .thread_env
                .unwrap_or_default()
                .contains_key("BRANCH_TEST")
        );
        control
            .thread_command(
                &fork,
                Command::Prompt {
                    agent: AgentId::Main,
                    content: vec![UserContent::text("fork-only input")],
                },
            )
            .await
            .unwrap();
        settled(&control, &fork).await;
        let original_history = control
            .thread_history(&original, AgentId::Main, u64::MAX, 100)
            .await
            .unwrap();
        let fork_history = control
            .thread_history(&fork, AgentId::Main, u64::MAX, 100)
            .await
            .unwrap();
        assert!(
            !serde_json::to_string(&original_history)
                .unwrap()
                .contains("fork-only input")
        );
        assert!(
            serde_json::to_string(&fork_history)
                .unwrap()
                .contains("fork-only input")
        );
        control
            .thread_command(&fork, Command::Archive { archived: true })
            .await
            .unwrap();
        let row = control
            .sessions()
            .await
            .unwrap()
            .sessions
            .into_iter()
            .find(|row| row.id == session)
            .unwrap();
        assert_eq!(row.tag.as_deref(), Some("original"));
        assert!(row.threads.iter().any(|thread| thread.id == original.thread
            && thread.tag.as_deref() == Some("original")
            && !thread.archived));
        assert!(row.threads.iter().any(|thread| thread.id == fork.thread
            && thread.tag.as_deref() == Some("alternative")
            && thread.archived));
    }
    host.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn open_target_matches_local_direct_and_gateway_without_starting_cold_threads() {
    use crate::gateway::{Gateway, GatewayServer, GatewaySetup, Tuning};
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};
    use aj_session::{LogEntryKind, ProjectSessions, ThreadLog};

    let root = aj_agent::test_scratch::process_lifetime_root();
    let dir = Box::leak(Box::new(tempfile::TempDir::new_in(&root).unwrap()));
    let gateway_dir = tempfile::TempDir::new_in(&root).unwrap();
    let store = ProjectSessions::new(dir.path().join("sessions"));
    let entry = |text| LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    };
    let mut log = ThreadLog::create(&store).unwrap();
    let session = log.session_id().to_owned();
    let anchor = log.append(AgentId::Main, entry("original")).unwrap().id;
    let main = log.user_thread_ids()[0];
    let fork = log
        .fork(&anchor, vec![entry("latest branch")], None)
        .unwrap();
    assert_ne!(main, fork);
    drop(log);
    let (legacy, _) = aj_session::jsonl_session(&store, |log| {
        log.append(AgentId::Main, entry("legacy")).unwrap();
    });
    store.migrate_jsonl(&legacy).unwrap();
    let (empty, _) = aj_session::jsonl_session(&store, |_| {});
    let host = Host::new(host_setup(
        dir,
        snapshot(scripted(Vec::new(), 0, Duration::ZERO)),
        HostHandles::new(dir),
        None,
    ))
    .unwrap();
    let draft = host.create().await.unwrap();
    let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
        .await
        .unwrap();
    let gateway = Gateway::new(GatewaySetup {
        state_dir: gateway_dir.path().to_path_buf(),
        static_hosts: vec![server.url().try_into().unwrap()],
        tuning: Tuning::default(),
    })
    .unwrap();
    let proxy = GatewayServer::bind(gateway.clone(), addr("127.0.0.1:0"), IdentityGate::local())
        .await
        .unwrap();
    let proxied = RemoteClient::new(&proxy.url()).unwrap();
    let routed = format!("{}:{session}", host.hello().host_id);
    bounded("gateway discovers cold session", async {
        loop {
            if proxied
                .sessions()
                .await
                .unwrap()
                .sessions
                .iter()
                .any(|row| row.id == routed)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    for (control, prefix) in [
        (Control::local(host.clone()), String::new()),
        (
            Control::remote(RemoteClient::new(&server.url()).unwrap()),
            String::new(),
        ),
        (
            Control::remote(proxied),
            format!("{}:", host.hello().host_id),
        ),
    ] {
        let id = format!("{prefix}{session}");
        let directory = control.sessions().await.unwrap();
        let row = directory.sessions.iter().find(|row| row.id == id).unwrap();
        assert_eq!(
            row.threads
                .iter()
                .map(|thread| thread.id)
                .collect::<Vec<_>>(),
            [main, fork]
        );
        assert_eq!(control.open_target(&id, None).await.unwrap(), Some(main));
        assert_eq!(
            control.open_target(&id, Some(fork)).await.unwrap(),
            Some(fork)
        );
        assert_eq!(
            control
                .open_target(&format!("{prefix}{draft}"), None)
                .await
                .unwrap(),
            None
        );
        assert!(
            control
                .open_target(&format!("{prefix}{legacy}"), None)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            control
                .open_target(&format!("{prefix}{empty}"), None)
                .await
                .is_err()
        );
        // A valid UUID on the wrong session route must not reach its
        // actual owner, even through the gateway.
        let mismatch = ThreadAddress {
            session: format!("{prefix}{legacy}"),
            thread: fork,
        };
        let rejected = [
            control
                .environment_at(&mismatch.session, Some(fork))
                .await
                .unwrap_err(),
            control
                .thread_command(
                    &mismatch,
                    Command::Tag {
                        tag: Some("wrong owner".into()),
                    },
                )
                .await
                .unwrap_err(),
        ];
        for refusal in rejected {
            match refusal {
                ControlError::Host(HostError::UnknownThread(id)) => assert_eq!(id, fork),
                ControlError::Remote(error) => {
                    assert_eq!(error.status(), Some(StatusCode::NOT_FOUND));
                    assert_eq!(error.code(), Some("unknown_thread"));
                }
                other => panic!("wrong refusal: {other}"),
            }
        }
        let missing = ThreadId::now_v7();
        // The editor can inspect a cold fork, but a stale or omitted
        // selector must never read or write the original thread instead.
        control.config(&id, Some(fork)).await.unwrap();
        control.skills(&id, Some(fork)).await.unwrap();
        assert!(control.config(&id, None).await.is_err());
        assert!(control.skills(&id, None).await.is_err());
        for unknown in [
            control.open_target(&id, Some(missing)).await.unwrap_err(),
            control.config(&id, Some(missing)).await.unwrap_err(),
            control.skills(&id, Some(missing)).await.unwrap_err(),
            control
                .edit_config(
                    &id,
                    Some(missing),
                    aj_wire::ConfigEdit {
                        key: "auto_compact".into(),
                        value: Some("false".into()),
                        persist: aj_app::settings::PersistAction::User,
                    },
                )
                .await
                .unwrap_err(),
            control
                .toggle_skill(
                    &id,
                    Some(missing),
                    aj_wire::SkillToggle {
                        name: "missing-skill".into(),
                        disable: true,
                    },
                )
                .await
                .unwrap_err(),
        ] {
            match unknown {
                ControlError::Host(HostError::UnknownThread(id)) => assert_eq!(id, missing),
                ControlError::Remote(error) => {
                    assert_eq!(error.status(), Some(StatusCode::NOT_FOUND));
                    assert_eq!(error.code(), Some("unknown_thread"));
                }
                other => panic!("wrong refusal: {other}"),
            }
        }
        let unknown = control
            .open_target(&format!("{prefix}missing"), None)
            .await
            .unwrap_err();
        match unknown {
            ControlError::Host(HostError::UnknownSession(_)) => {}
            ControlError::Remote(error) => {
                assert_eq!(error.status(), Some(StatusCode::NOT_FOUND));
                assert_eq!(error.code(), Some("unknown_session"));
            }
            other => panic!("wrong refusal: {other}"),
        }
    }
    for row in host.sessions().await.unwrap().sessions {
        if row.id == session || row.id == legacy {
            assert!(!row.live, "resolution must not start a runtime");
        }
    }
    let http = reqwest::Client::new();
    for (base, id) in [(server.url(), session.clone()), (proxy.url(), routed)] {
        let answer: serde_json::Value = http
            .post(format!("{base}/v1/sessions/{id}/open"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(answer, serde_json::json!({"thread": main}));
        for invalid in [serde_json::json!(42), serde_json::json!("not-an-id")] {
            let response = http
                .post(format!("{base}/v1/sessions/{id}/open"))
                .json(&serde_json::json!({"thread": invalid}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap()["code"],
                "invalid_request"
            );
        }
        for thread in ["0", "-1", "42", "not-an-id"] {
            for route in ["history?before=999&limit=1", "accounts", "stats", "env"] {
                let response = http
                    .get(format!("{base}/v1/sessions/{id}/threads/{thread}/{route}"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(
                    response.json::<serde_json::Value>().await.unwrap()["code"],
                    "invalid_request"
                );
            }
            for route in ["fork", "tasks/task-1/kill", "prompt", "delete"] {
                let response = http
                    .post(format!("{base}/v1/sessions/{id}/threads/{thread}/{route}"))
                    .json(&serde_json::json!({}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(
                    response.json::<serde_json::Value>().await.unwrap()["code"],
                    "invalid_request"
                );
            }
        }
        for route in ["prompt", "cancel", "continue", "tag"] {
            let response = http
                .post(format!(
                    "{base}/v1/sessions/{id}/threads/{}/{route}",
                    ThreadId::now_v7()
                ))
                .json(&match route {
                    "prompt" => serde_json::json!({"text": "must not run"}),
                    "tag" => serde_json::json!({"tag": "must not name"}),
                    _ => serde_json::json!({}),
                })
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap()["code"],
                "unknown_thread"
            );
        }
        let stored_draft_name = http
            .post(format!("{base}/v1/sessions/{id}/draft/tag"))
            .json(&serde_json::json!({"tag": "must not name stored Main"}))
            .send()
            .await
            .unwrap();
        assert_eq!(stored_draft_name.status(), StatusCode::CONFLICT);
        let removed = http
            .post(format!("{base}/v1/sessions/{id}/tag"))
            .json(&serde_json::json!({"tag":"no session tag"}))
            .send()
            .await
            .unwrap();
        assert_eq!(removed.status(), StatusCode::NOT_FOUND);
    }
    let row = host
        .sessions()
        .await
        .unwrap()
        .sessions
        .into_iter()
        .find(|row| row.id == session)
        .unwrap();
    assert!(!row.live, "invalid explicit commands started a runtime");
    assert_eq!(row.tag, None, "draft endpoint renamed a stored thread");
    proxy.shutdown().await;
    gateway.shutdown().await;
    host.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn open_target_rejects_missing_or_misdirected_response_identity() {
    let first = ThreadId::from_u128(1);
    for (response, requested) in [
        (serde_json::json!({}), None),
        (serde_json::json!({"thread": 0}), None),
        (serde_json::json!({"thread": -1}), None),
        (serde_json::json!({"thread": 2}), None),
        (serde_json::json!({"thread": ThreadId::nil()}), None),
        (
            serde_json::json!({"thread": ThreadId::from_u128(2)}),
            Some(first),
        ),
        (serde_json::json!({"thread": null}), Some(first)),
    ] {
        let app = axum::Router::new().route(
            "/v1/sessions/{id}/open",
            axum::routing::post(move || {
                let response = response.clone();
                async move { axum::Json(response) }
            }),
        );
        let listener = tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = RemoteClient::new(&url)
            .unwrap()
            .open_target("session", requested)
            .await;
        serving.abort();
        let _ = serving.await;
        assert!(matches!(result, Err(RemoteError::Decode(_))), "{result:?}");
    }
    assert_eq!(
        serde_json::from_value::<aj_wire::OpenTargetResponse>(serde_json::json!({"thread":null}))
            .unwrap()
            .thread,
        None,
    );
}

#[tokio::test]
async fn deletion_confirms_only_the_previewed_target_locally_and_remotely() {
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};
    use aj_session::{LogEntryKind, ProjectSessions, ThreadLog};

    let root = aj_agent::test_scratch::process_lifetime_root();
    let dir = Box::leak(Box::new(tempfile::TempDir::new_in(root).unwrap()));
    let store = ProjectSessions::new(dir.path().join("sessions"));
    let host = Host::new(host_setup(
        dir,
        snapshot(scripted(Vec::new(), 0, Duration::ZERO)),
        HostHandles::new(dir),
        None,
    ))
    .unwrap();
    let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
        .await
        .unwrap();
    let entry = |text| LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    };
    for control in [
        Control::local(host.clone()),
        Control::remote(RemoteClient::new(&server.url()).unwrap()),
    ] {
        let mut log = ThreadLog::create(&store).unwrap();
        let session = log.session_id().to_owned();
        let shared = log.append(AgentId::Main, entry("shared")).unwrap().id;
        log.append(AgentId::Main, entry("original only")).unwrap();
        let main = log.user_thread_ids()[0];
        let fork = log.fork(&shared, vec![entry("fork only")], None).unwrap();
        drop(log);

        let plan = control.delete(&session, Some(main), None).await.unwrap();
        assert!(!plan.session_deleted);
        assert_eq!((plan.threads, plan.entries, plan.agents), (1, 1, 0));
        for other in [Some(fork), None] {
            assert!(
                control
                    .delete(&session, other, Some(&plan))
                    .await
                    .unwrap_err()
                    .conflict()
            );
        }
        let whole = control.delete(&session, None, None).await.unwrap();
        assert_eq!((whole.threads, whole.entries), (2, 3));
        assert_eq!(
            control
                .delete(&session, Some(main), Some(&plan))
                .await
                .unwrap(),
            plan
        );
        assert_eq!(
            control.open_target(&session, None).await.unwrap(),
            Some(fork)
        );
        assert!(control.open_target(&session, Some(main)).await.is_err());
        assert!(
            control
                .delete(&session, None, Some(&whole))
                .await
                .unwrap_err()
                .conflict()
        );
        let remaining = control.delete(&session, None, None).await.unwrap();
        assert!(remaining.session_deleted);
        assert_eq!((remaining.threads, remaining.entries), (1, 2));
        assert_eq!(
            control
                .delete(&session, None, Some(&remaining))
                .await
                .unwrap(),
            remaining
        );
        assert!(
            !control
                .sessions()
                .await
                .unwrap()
                .sessions
                .iter()
                .any(|row| row.id == session)
        );
    }
    host.shutdown().await;
    server.shutdown().await;
}
