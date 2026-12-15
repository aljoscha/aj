//! Provider-boundary cache identity across draft creation and cold opens.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aj_agent::events::AgentId;
use aj_app::host::{AttachRequest, Attachment, Command, HostSetup, SessionHost};
use aj_app::session_setup::RunConfigDefaults;
use aj_app::settings::ConfigLayers;
use aj_app::test_support::{
    HeldProvider, Inference, calling, finalized_text_message, harness_config, snapshot,
};
use aj_conf::{Config, ConfigLayer};
use aj_models::auth::AuthStorage;
use aj_models::types::UserContent;
use aj_session::ProjectSessions;
use aj_wire::{ForkPoint, ForkRequest, ForkStart, Frame, ThreadAddress};
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;

fn host(dir: &TempDir, override_key: Option<&str>) -> (SessionHost, UnboundedReceiver<Inference>) {
    let (provider, requests) = HeldProvider::new();
    let mut run = snapshot(Arc::new(provider));
    run.main.stream_options.prompt_cache_key = override_key.map(str::to_owned);
    run.oracle.stream_options.prompt_cache_key = override_key.map(str::to_owned);
    let host = SessionHost::new(HostSetup {
        config: Arc::new(Mutex::new(harness_config(dir))),
        layers: Arc::new(Mutex::new(ConfigLayers {
            user: Config::default(),
            project: ConfigLayer::default(),
            project_path: None,
            writes: Default::default(),
        })),
        catalog: Arc::new(Vec::new()),
        defaults: RunConfigDefaults::fixed(run),
        restore: None,
        persistence: ProjectSessions::new(dir.path().join("sessions")),
        auth: AuthStorage::for_test(dir.path().join("auth.json")),
        working_directory: dir.path().to_owned(),
        name: None,
        idle_grace: None,
        live_capacity: None,
        list_coalesce: None,
    })
    .unwrap();
    (host, requests)
}

async fn next(requests: &mut UnboundedReceiver<Inference>) -> Inference {
    tokio::time::timeout(Duration::from_secs(20), requests.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn until(stream: &mut Attachment, done: impl Fn(&Frame) -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(frame) = stream.recv().await {
            if done(&frame) {
                return;
            }
        }
        panic!("attachment closed");
    })
    .await
    .unwrap();
}

async fn attach(host: &SessionHost, session: &str, thread: Option<i64>) -> Attachment {
    let mut stream = host
        .attach(&[AttachRequest {
            session: session.into(),
            thread,
            cursor: None,
        }])
        .await
        .unwrap();
    until(&mut stream, |f| matches!(f, Frame::CaughtUp { .. })).await;
    stream
}

fn check(request: &Inference, stage: &str, session_key: &str, prompt_key: &str) {
    eprintln!(
        "{stage}: session_id={:?}, effective_prompt_cache_key={:?}",
        request.cache_key, request.prompt_cache_key
    );
    assert_eq!(request.cache_key.as_deref(), Some(session_key), "{stage}");
    assert_eq!(
        request.prompt_cache_key.as_deref(),
        Some(prompt_key),
        "{stage}"
    );
}

fn prompt() -> Command {
    Command::Prompt {
        agent: AgentId::Main,
        content: vec![UserContent::text("cache identity probe")],
    }
}

async fn probe(override_key: Option<&str>) {
    let dir = TempDir::new().unwrap();
    let (h, mut requests) = host(&dir, override_key);
    let session = h.create().await.unwrap();
    let mut stream = attach(&h, &session, None).await;
    assert!(
        h.local_handles(&session)
            .await
            .unwrap()
            .journal
            .id()
            .is_none()
    );
    h.command(&session, prompt()).await.unwrap();
    let request = next(&mut requests).await;
    let handles = h.local_handles(&session).await.unwrap();
    let main = ThreadAddress {
        session: session.clone(),
        thread: handles.journal.id().unwrap(),
    };
    let main_key = format!("{session}:thread:{}", main.thread);
    check(
        &request,
        "draft Main first request",
        &main_key,
        override_key.unwrap_or(&main_key),
    );
    request.answer(finalized_text_message("first answer"));
    until(&mut stream, |f| {
        matches!(f, Frame::State { working: false, .. })
    })
    .await;
    h.shutdown().await;

    let (h, mut requests) = host(&dir, override_key);
    let mut stream = attach(&h, &session, Some(main.thread)).await;
    h.thread_command(&main, prompt()).await.unwrap();
    let request = next(&mut requests).await;
    check(
        &request,
        "explicit Main cold reopen",
        &main_key,
        override_key.unwrap_or(&main_key),
    );
    request.answer(calling(
        "delegate",
        "cache-child",
        "agent",
        serde_json::json!({"task":"cache child probe"}),
    ));
    let child = next(&mut requests).await;
    check(
        &child,
        "inherited subagent",
        &format!("{main_key}:sub:1"),
        override_key.unwrap_or(&main_key),
    );
    child.answer(finalized_text_message("child answer"));
    next(&mut requests)
        .await
        .answer(finalized_text_message("main answer"));
    until(&mut stream, |f| {
        matches!(f, Frame::State { working: false, .. })
    })
    .await;
    let handles = h.thread_local_handles(&main).await.unwrap();
    let at = handles.journal.lock().await.head().unwrap().clone();
    let fork = h
        .fork(
            &main,
            ForkRequest {
                at: ForkPoint::Entry(at),
                changes: Default::default(),
                start: ForkStart::Prompt {
                    input: aj_wire::PromptInput::Text {
                        text: "fork probe".into(),
                    },
                },
            },
        )
        .await
        .unwrap();
    assert!(fork.incomplete.is_none());
    let fork = fork.address;
    let fork_key = format!("{session}:thread:{}", fork.thread);
    let request = next(&mut requests).await;
    check(
        &request,
        "new fork",
        &fork_key,
        override_key.unwrap_or(&fork_key),
    );
    let mut stream = attach(&h, &session, Some(fork.thread)).await;
    request.answer(finalized_text_message("fork answer"));
    until(&mut stream, |f| {
        matches!(f, Frame::State { working: false, .. })
    })
    .await;
    h.shutdown().await;

    let (h, mut requests) = host(&dir, override_key);
    let mut stream = attach(&h, &session, Some(fork.thread)).await;
    h.thread_command(&fork, prompt()).await.unwrap();
    let request = next(&mut requests).await;
    check(
        &request,
        "explicit fork cold reopen",
        &fork_key,
        override_key.unwrap_or(&fork_key),
    );
    request.answer(finalized_text_message("reopened fork answer"));
    until(&mut stream, |f| {
        matches!(f, Frame::State { working: false, .. })
    })
    .await;
    h.shutdown().await;

    let (h, mut requests) = host(&dir, override_key);
    let mut stream = attach(&h, &session, None).await;
    let selected = h
        .local_handles(&session)
        .await
        .unwrap()
        .journal
        .id()
        .unwrap();
    eprintln!(
        "default cold open: main={}, fork={}, selected={selected}",
        main.thread, fork.thread
    );
    assert_eq!(
        selected, main.thread,
        "a session address always opens original Main"
    );
    // Commands must name a thread once a fork exists. This must use the
    // runtime already materialized by the session-only attach above.
    h.thread_command(
        &ThreadAddress {
            session: session.clone(),
            thread: selected,
        },
        prompt(),
    )
    .await
    .unwrap();
    let request = next(&mut requests).await;
    let expected = &main_key;
    check(
        &request,
        "default cold reopen",
        expected,
        override_key.unwrap_or(expected),
    );
    request.answer(finalized_text_message("default answer"));
    until(&mut stream, |f| {
        matches!(f, Frame::State { working: false, .. })
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn main_and_fork_cache_identity_at_provider_boundary() {
    probe(None).await;
}

#[tokio::test]
async fn explicit_override_cache_identity_at_provider_boundary() {
    probe(Some("explicit-cache-override")).await;
}

#[tokio::test]
async fn first_turn_oracle_gets_the_committed_thread_identity_without_inheriting_affinity() {
    let dir = TempDir::new().unwrap();
    let (h, mut requests) = host(&dir, Some("parent-override"));
    let session = h.create().await.unwrap();
    let mut stream = attach(&h, &session, None).await;
    h.command(&session, prompt()).await.unwrap();
    let parent = next(&mut requests).await;
    let thread = h
        .local_handles(&session)
        .await
        .unwrap()
        .journal
        .id()
        .unwrap();
    let key = format!("{session}:thread:{thread}");
    check(&parent, "first parent", &key, "parent-override");
    parent.answer(calling(
        "consult",
        "oracle-call",
        "oracle",
        serde_json::json!({"task":"check evidence"}),
    ));
    let child = next(&mut requests).await;
    let child_key = format!("{key}:sub:1");
    check(&child, "first Oracle", &child_key, &child_key);
    child.answer(finalized_text_message("evidence"));
    let parent = next(&mut requests).await;
    check(&parent, "after Oracle", &key, "parent-override");
    parent.answer(finalized_text_message("done"));
    until(&mut stream, |f| {
        matches!(f, Frame::State { working: false, .. })
    })
    .await;
    h.shutdown().await;
}
