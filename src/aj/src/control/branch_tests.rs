use super::*;
use crate::remote::tests::{HostHandles, addr, bounded, host_setup, scripted, snapshot};
use crate::remote::{IdentityGate, RemoteServer};
use aj_app::test_support::finalized_text_message;
use aj_wire::{ForkPoint, ForkRequest, ThreadAddress};
use std::time::Duration;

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
async fn named_branch_operations_match_local_and_remote_without_switching_source() {
    let root = aj_agent::test_scratch::process_lifetime_root();
    let dir = Box::leak(Box::new(tempfile::TempDir::new_in(root).unwrap()));
    let provider = scripted(vec![finalized_text_message("reply"); 8], 0, Duration::ZERO);
    let host = SessionHost::new(host_setup(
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
        let epoch = settled(&control, &original).await;
        let anchor = host
            .thread_local_handles(&original)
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
            .session_info_at(&session, Some(fork.thread))
            .await
            .unwrap();
        let source_info = control
            .session_info_at(&session, Some(original.thread))
            .await
            .unwrap();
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
        assert_eq!(row.tag.as_deref(), Some("group"));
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
