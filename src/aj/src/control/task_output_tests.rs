use super::*;
use crate::remote::tests::{HostHandles, addr, bounded, scripted, scripted_host};
use crate::remote::{IdentityGate, RemoteServer};
use aj_agent::tool::{TaskKind, TaskOutputSource, TaskRead, TaskStatus};
use aj_wire::TASK_OUTPUT_CHUNK_BYTES;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct Spill(Option<PathBuf>);

struct CellReport;

impl TaskOutputSource for CellReport {
    fn snapshot(&self) -> TaskRead {
        TaskRead {
            report: Some("latest observed cell output".into()),
            ..Default::default()
        }
    }
}

impl TaskOutputSource for Spill {
    fn snapshot(&self) -> TaskRead {
        TaskRead {
            output_tail: "only the rolling tail".into(),
            spill_path: self.0.clone(),
            ..Default::default()
        }
    }
}

// A task can only belong to a durable session, as after a real tool launch.
async fn task_registry(host: &aj_app::host::SessionHost, session: &str) -> aj_agent::TaskRegistry {
    let handles = host.local_handles(session).await.unwrap();
    handles
        .journal
        .record(|log| {
            for message in [
                aj_models::types::Message::User(aj_models::types::UserMessage::text("start work")),
                aj_models::types::Message::Assistant(aj_app::test_support::finalized_text_message(
                    "started",
                )),
            ] {
                log.append(
                    AgentId::Main,
                    aj_session::LogEntryKind::Message {
                        message: aj_agent::message::AgentMessage::wire(message),
                    },
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    handles.task_registry
}

#[tokio::test]
async fn code_mode_cells_stop_through_local_and_remote_control() {
    bounded("code mode task control", async {
        let dir = tempfile::tempdir().unwrap();
        let host = scripted_host(
            &dir,
            scripted(vec![], 0, Duration::ZERO),
            HostHandles::new(&dir),
            None,
        );
        let session = host.create().await.unwrap();
        let registry = task_registry(&host, &session).await;
        let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
            .await
            .unwrap();
        let local = Control::local(host.clone());
        let remote = Control::remote(RemoteClient::new(&server.url()).unwrap());
        for control in [&local, &remote] {
            let (task, cancel, driver) = registry
                .register_driver(
                    AgentId::Main,
                    "cell-call".into(),
                    TaskKind::CodeMode {
                        cell_id: "cell-1".into(),
                    },
                    "Code Mode cell cell-1 (open until collected)".into(),
                    Arc::new(CellReport),
                )
                .expect("task allocation");
            let driver_cancel = cancel.clone();
            driver.spawn(async move {
                driver_cancel.cancelled().await;
            });
            let (status, output) = registry.read(task).unwrap();
            assert_eq!(status, TaskStatus::Running);
            assert!(
                output.report.is_some(),
                "an observed result does not close a cell"
            );
            assert!(!cancel.is_cancelled());
            let observed = control.task_output(&session, None, task, 0).await.unwrap();
            assert_eq!(observed.bytes, b"latest observed cell output");
            assert_eq!(observed.status, TaskStatus::Running);
            assert!(
                control
                    .task_output(&session, None, task, observed.total_bytes)
                    .await
                    .unwrap()
                    .bytes
                    .is_empty()
            );
            assert!(
                control
                    .task_output(&session, None, task, observed.total_bytes + 1)
                    .await
                    .is_err()
            );
            control
                .command(&session, Command::KillTask { task })
                .await
                .unwrap();
            assert!(cancel.is_cancelled());
            assert_eq!(registry.wait_terminal(task).await, Some(TaskStatus::Killed));
        }
        host.shutdown().await;
        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn sibling_task_numbers_never_redirect_reads_or_kills() {
    bounded("thread task addressing", async {
        let dir = tempfile::tempdir().unwrap();
        let host = scripted_host(
            &dir,
            scripted(vec![], 0, Duration::ZERO),
            HostHandles::new(&dir),
            None,
        );
        let session = host.create().await.unwrap();
        let original = task_registry(&host, &session).await;
        let handles = host.local_handles(&session).await.unwrap();
        let main = handles.journal.id().unwrap();
        let point = handles.journal.lock().await.head().cloned().unwrap();
        let fork = handles
            .log
            .lock()
            .await
            .fork_branch(
                &point,
                vec![aj_session::LogEntryKind::EnvChange {
                    env: Default::default(),
                }],
                None,
            )
            .unwrap();
        let other = host
            .thread_local_handles(&aj_wire::ThreadAddress {
                session: session.clone(),
                thread: fork,
            })
            .await
            .unwrap()
            .task_registry;
        let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
            .await
            .unwrap();
        let local = Control::local(host.clone());
        let remote = Control::remote(RemoteClient::new(&server.url()).unwrap());
        for (task, control) in [(1, &local), (2, &remote)] {
            let start = |registry: &aj_agent::TaskRegistry, label: &str| {
                let path = dir.path().join(format!("{label}-{task}"));
                std::fs::write(&path, label).unwrap();
                let (cancel, driver) = registry
                    .resume_driver(
                        task,
                        AgentId::Main,
                        label.into(),
                        TaskKind::Bash {
                            command: label.into(),
                        },
                        label.into(),
                        Duration::ZERO,
                        Arc::new(Spill(Some(path))),
                    )
                    .unwrap();
                let stop = cancel.clone();
                driver.spawn(async move { stop.cancelled().await });
                cancel
            };
            let first = start(&original, "original");
            let missing = control
                .task_output(&session, Some(fork), task, 0)
                .await
                .unwrap_err();
            assert!(missing.to_string().contains("unknown background task"));
            let second = start(&other, "fork");
            let ambiguous = control
                .task_output(&session, None, task, 0)
                .await
                .unwrap_err();
            assert!(ambiguous.to_string().contains("multiple threads"));
            assert!(
                control
                    .command(&session, Command::KillTask { task })
                    .await
                    .is_err()
            );
            assert!(!first.is_cancelled() && !second.is_cancelled());
            for (thread, expected) in [(main, "original"), (fork, "fork")] {
                let output = control
                    .task_output(&session, Some(thread), task, 0)
                    .await
                    .unwrap();
                assert_eq!(output.bytes, expected.as_bytes());
            }
            control
                .command_at(&session, Some(fork), Command::KillTask { task })
                .await
                .unwrap();
            assert!(second.is_cancelled());
            assert!(!first.is_cancelled());
            first.cancel();
        }
        host.shutdown().await;
        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn task_output_adapters_read_bytes_append_completion_and_errors() {
    bounded("task output adapters", async {
        let dir = tempfile::tempdir().unwrap();
        let cold_session = super::history_tests::write_prompts(
            &aj_session::ProjectSessions::new(dir.path().join("sessions")),
            "cold",
            &[("stored session", 1)],
        );
        let host = scripted_host(
            &dir,
            scripted(vec![], 0, Duration::ZERO),
            HostHandles::new(&dir),
            None,
        );
        let session = host.create().await.unwrap();
        let registry = task_registry(&host, &session).await;
        let path = dir.path().join("output");
        let mut expected: Vec<u8> = (0..TASK_OUTPUT_CHUNK_BYTES * 2 + 17)
            .map(|i| u8::try_from(i % 256).unwrap())
            .collect();
        expected[TASK_OUTPUT_CHUNK_BYTES - 1..TASK_OUTPUT_CHUNK_BYTES + 2]
            .copy_from_slice("€".as_bytes());
        std::fs::write(&path, &expected).unwrap();
        let register = |path| {
            registry
                .register_unowned_for_test(
                    AgentId::Main,
                    "call-output".into(),
                    TaskKind::Bash {
                        command: "fixture".into(),
                    },
                    "fixture".into(),
                    Arc::new(Spill(path)),
                )
                .0
        };
        let task = register(Some(path.clone()));
        let no_spill = register(None);
        let unreadable = register(Some(dir.path().join("missing")));
        registry.set_status(no_spill, TaskStatus::Exited(Some(0)));
        registry.set_status(unreadable, TaskStatus::Exited(Some(0)));
        let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
            .await
            .unwrap();
        let client = RemoteClient::new(&server.url()).unwrap();
        let local = Control::local(host.clone());
        let remote = Control::remote(client);
        for control in [&local, &remote] {
            assert_ne!(
                registry.read(task).unwrap().1.output_tail.as_bytes(),
                expected
            );
            let mut collected = Vec::new();
            while collected.len() < expected.len() {
                let offset = u64::try_from(collected.len()).unwrap();
                let chunk = control
                    .task_output(&session, None, task, offset)
                    .await
                    .unwrap();
                assert_eq!(chunk.id, task);
                assert_eq!(chunk.status, TaskStatus::Running);
                assert_eq!(chunk.offset, offset);
                assert_eq!(chunk.total_bytes, u64::try_from(expected.len()).unwrap());
                assert!(!chunk.bytes.is_empty(), "a read before EOF makes progress");
                assert!(chunk.bytes.len() <= TASK_OUTPUT_CHUNK_BYTES);
                collected.extend(chunk.bytes);
            }
            assert_eq!(collected, expected);
            assert!(
                control
                    .task_output(&session, None, task, u64::try_from(expected.len()).unwrap())
                    .await
                    .unwrap()
                    .bytes
                    .is_empty()
            );
            for (id, offset, code, message) in [
                (task, u64::MAX, "invalid_request", "exceeds current length"),
                (no_spill, 0, "unsupported", "no spill file"),
                (unreadable, 0, "unsupported", "full output unavailable"),
                (usize::MAX, 0, "unknown_task", "unknown background task"),
            ] {
                let err = control
                    .task_output(&session, None, id, offset)
                    .await
                    .unwrap_err();
                let actual = match &err {
                    ControlError::Host(err) => Some(err.code()),
                    ControlError::Remote(err) => err.code(),
                    _ => None,
                };
                assert_eq!(actual, Some(code), "{err}");
                assert!(err.to_string().contains(message), "{err}");
            }
            let cold = control
                .task_output(&cold_session, None, task, 0)
                .await
                .unwrap_err();
            assert!(cold.to_string().contains("unknown background task"));
            assert!(
                !host
                    .sessions()
                    .await
                    .unwrap()
                    .sessions
                    .iter()
                    .find(|row| row.id == cold_session)
                    .unwrap()
                    .live
            );
        }
        let offset = u64::try_from(expected.len()).unwrap();
        let appended = b"\xfffinal output\n";
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(appended)
            .unwrap();
        for control in [&local, &remote] {
            let chunk = control
                .task_output(&session, None, task, offset)
                .await
                .unwrap();
            assert_eq!(chunk.status, TaskStatus::Running);
            assert_eq!(
                chunk.total_bytes,
                offset + u64::try_from(appended.len()).unwrap()
            );
            assert_eq!(chunk.bytes, appended);
        }
        registry.set_status(task, TaskStatus::Exited(Some(0)));
        for control in [&local, &remote] {
            let chunk = control
                .task_output(&session, None, task, offset)
                .await
                .unwrap();
            assert_eq!(chunk.status, TaskStatus::Exited(Some(0)));
            assert_eq!(chunk.bytes, appended);
        }
        let http = reqwest::Client::new();
        for query in [
            "",
            "?offset=-1",
            "?offset=18446744073709551616",
            "?offset=0&path=/etc/passwd",
        ] {
            let response = http
                .get(format!(
                    "{}/v1/sessions/{session}/tasks/{task}/output{query}",
                    server.url()
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
            assert_eq!(
                response
                    .json::<aj_wire::ErrorResponse>()
                    .await
                    .unwrap()
                    .code,
                "invalid_request"
            );
        }
        host.shutdown().await;
        server.shutdown().await;
    })
    .await;
}
