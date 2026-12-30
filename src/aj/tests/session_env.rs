#![cfg(unix)]

use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use aj_session::{LogEntryKind, ProjectSessions};
use tempfile::TempDir;

fn run_aj(home: &TempDir, cwd: &TempDir, args: &[&str]) -> Output {
    let log_path = home.path().join("must-not-exist-before-preflight.log");
    let child = Command::new(env!("CARGO_BIN_EXE_aj"))
        .args(args)
        .current_dir(cwd.path())
        .env("HOME", home.path())
        .env_remove("AJ_HOME")
        .env_remove("AJ_THINKING")
        .env_remove("AJ_SPEED")
        .env_remove("AJ_LISTEN")
        .env_remove("AJ_NAME")
        .env_remove("MODEL_API")
        .env_remove("MODEL_URL")
        .env_remove("MODEL_NAME")
        .env("AJ_LOG_FILE", log_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run fresh aj binary");
    output_before_deadline(child, Duration::from_secs(5))
}

fn output_before_deadline(mut child: Child, timeout: Duration) -> Output {
    let mut stdout = child.stdout.take().expect("fresh process stdout was piped");
    let mut stderr = child.stderr.take().expect("fresh process stderr was piped");
    let stdout_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .read_to_end(&mut bytes)
            .expect("read fresh process stdout");
        bytes
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr
            .read_to_end(&mut bytes)
            .expect("read fresh process stderr");
        bytes
    });

    let deadline = Instant::now() + timeout;
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait().expect("poll fresh process") {
            break (status, false);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break (child.wait().expect("reap timed-out fresh process"), true);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let output = Output {
        status,
        stdout: stdout_reader.join().expect("stdout reader panicked"),
        stderr: stderr_reader.join().expect("stderr reader panicked"),
    };
    if timed_out {
        panic!(
            "fresh process did not exit within {} seconds: stdout={:?} stderr={:?}",
            timeout.as_secs(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    output
}

#[test]
fn startup_loads_only_the_user_dotenv() {
    let home = TempDir::new().unwrap();
    let project = TempDir::new_in(home.path()).unwrap();
    let nested = TempDir::new_in(project.path()).unwrap();
    // An invalid typed setting makes loading the file observable before dispatch.
    let setting = "AJ_THINKING=invalid-dotenv-level\n";
    std::fs::write(project.path().join(".env"), setting).unwrap();
    for cwd in [&project, &nested] {
        let output = run_aj(&home, cwd, &["list-threads"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    std::fs::create_dir_all(home.path().join(".aj")).unwrap();
    std::fs::write(home.path().join(".aj/.env"), setting).unwrap();
    let output = run_aj(&home, &nested, &["list-threads"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid-dotenv-level"));
}

#[test]
fn deadline_helper_drains_output_while_the_child_runs() {
    let child = Command::new("/bin/sh")
        .args(["-c", "printf '%131072s' ''"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run large-output fixture");

    let output = output_before_deadline(child, Duration::from_secs(5));
    assert!(output.status.success());
    assert_eq!(output.stdout.len(), 131_072);
    assert!(output.stderr.is_empty());
}

#[test]
fn cli_migrates_jsonl_sessions_into_the_global_database() {
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};

    let home = TempDir::new().unwrap();
    let cwd = TempDir::new_in(home.path()).unwrap();
    std::fs::create_dir(cwd.path().join(".git")).unwrap();
    let database = home.path().join(".aj/sessions.sqlite3");
    let legacy = |project: &str| {
        let store = ProjectSessions::for_project(
            database.clone(),
            home.path().join(".aj/sessions").join(project),
            project.to_owned(),
        );
        let message = AgentMessage::wire(Message::User(UserMessage::text(project)));
        let (id, _) = aj_session::jsonl_session(&store, |log| {
            log.append(
                aj_agent::events::AgentId::Main,
                LogEntryKind::Message { message },
            )
            .unwrap();
        });
        (store, id)
    };
    let (here, generated) = legacy(cwd.path().file_name().unwrap().to_str().unwrap());
    let id = "2024-01-02-03-04-05-006".to_owned();
    std::fs::rename(
        here.sessions_dir().join(format!("{generated}.jsonl")),
        here.sessions_dir().join(format!("{id}.jsonl")),
    )
    .unwrap();
    let (other, other_id) = legacy("other");
    std::fs::write(other.sessions_dir().join("broken.jsonl"), "not json\n").unwrap();
    let run = |args: &[&str]| {
        let output = run_aj(&home, &cwd, args);
        let stdout = String::from_utf8(output.stdout).unwrap();
        (output.status.success(), stdout)
    };

    let (ok, before) = run(&["list-threads"]);
    assert!(ok && before.contains("No sessions found"), "{before}");
    let (ok, dry) = run(&["migrate-session", &id, "--dry-run"]);
    assert!(ok && dry.contains("would import into SQLite"), "{dry}");
    assert!(!database.exists());

    // One damaged source fails the command without blocking the others.
    let (ok, all) = run(&["migrate-session", "--all"]);
    assert!(!ok, "{all}");
    assert!(
        all.contains("2 imported") && all.contains("1 failed"),
        "{all}"
    );
    let (ok, again) = run(&["migrate-session", &id]);
    assert!(
        ok && again.contains("already imported into SQLite"),
        "{again}"
    );

    assert!(
        !here.in_database(&id).unwrap(),
        "the filename is not an alias"
    );
    let stored = here.get_latest_session_id().unwrap().unwrap();
    assert_eq!(
        aj_session::session_created_at(&stored),
        aj_session::session_created_at(&id)
    );
    assert!(
        all.contains(&format!("{id}: imported into SQLite as {stored}")),
        "{all}"
    );
    assert!(other.in_database(&other_id).unwrap());
    let (ok, listed) = run(&["list-threads", "--full"]);
    assert!(
        ok && listed.lines().count() == 2
            && listed.contains(&stored)
            && !listed.contains(&other_id),
        "{listed}"
    );

    // Listing is local, but an explicit session ID addresses the whole store.
    let output = run_aj(&home, &cwd, &["export-session", &other_id, "exported"]);
    assert!(output.status.success(), "{output:?}");
    let path = cwd.path().join(format!("exported/{other_id}.jsonl"));
    let jsonl = std::fs::read_to_string(path).unwrap();
    let header: serde_json::Value = serde_json::from_str(jsonl.lines().next().unwrap()).unwrap();
    assert_eq!(header["session"], other_id);

    // Exactly one of an ID or --all selects what to migrate.
    for args in [&["migrate-session"][..], &["migrate-session", &id, "--all"]] {
        assert_eq!(run_aj(&home, &cwd, args).status.code(), Some(2));
    }
}

#[test]
fn cli_deletion_requires_the_previewed_revision() {
    use aj_agent::events::AgentId;
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};
    use aj_session::ThreadLog;

    let home = TempDir::new().unwrap();
    let cwd = TempDir::new_in(home.path()).unwrap();
    std::fs::create_dir(cwd.path().join(".git")).unwrap();
    let project = cwd.path().file_name().unwrap().to_str().unwrap();
    let store = ProjectSessions::for_project(
        home.path().join(".aj/sessions.sqlite3"),
        home.path().join(".aj/sessions").join(project),
        project.to_owned(),
    );
    let mut log = ThreadLog::create(&store).unwrap();
    let message = |text: &str| LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    };
    let root = log.append(AgentId::Main, message("shared")).unwrap();
    let main = log.thread_id().unwrap();
    let fork = log.fork(&root.id, vec![message("private")], None).unwrap();
    let id = log.session_id().to_owned();
    drop(log);

    let run = |args: &[&str]| {
        let output = run_aj(&home, &cwd, args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    store.write_thread_tag(&id, main, Some("original")).unwrap();
    store
        .write_thread_tag(&id, fork, Some("alternative"))
        .unwrap();
    store.write_thread_archived(&id, fork, true).unwrap();
    let created = aj_session::session_created_at(&id)
        .unwrap()
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    assert_eq!(
        run(&["list-threads"]),
        format!(
            "{created}  original\n  {}  original\n  {}  alternative [archived]\n",
            &main.simple().to_string()[24..],
            &fork.simple().to_string()[24..]
        )
    );
    assert_eq!(
        run(&["list-threads", "--full"]),
        format!(
            "{created}  {id}  original\n  {main}  original\n  {fork}  alternative [archived]\n"
        )
    );
    let preview = |args: &[&str]| {
        let text = run(args);
        text.split_once("--confirm ")
            .expect("preview")
            .1
            .trim()
            .to_owned()
    };
    let session_revision = preview(&["delete-session", &id]);
    let fork = fork.to_string();
    let thread_revision = preview(&["delete-thread", &fork[28..]]);
    assert_eq!(store.user_threads(&id).unwrap().unwrap().len(), 2);

    run(&["delete-thread", &fork, "--confirm", &thread_revision]);
    let stale = run_aj(
        &home,
        &cwd,
        &["delete-session", &id, "--confirm", &session_revision],
    );
    assert!(!stale.status.success());
    assert_eq!(store.user_threads(&id).unwrap().unwrap(), [main]);

    let revision = preview(&["delete-session", &id]);
    run(&["delete-session", &id, "--confirm", &revision]);
    assert!(!store.in_database(&id).unwrap());
}

#[test]
fn session_env_is_refused_before_utility_dispatch_side_effects() {
    let home = TempDir::new().expect("isolated home");
    let cwd = TempDir::new().expect("non-repository working directory");
    let output = run_aj(
        &home,
        &cwd,
        &["--env", "MISSING", "list-threads", "--env", "OK=value"],
    );

    assert!(!output.status.success(), "malformed --env was accepted");
    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(
        stderr.contains("unexpected argument '--env'"),
        "unexpected refusal: {stderr:?}"
    );
    assert!(
        !home.path().join(".aj").exists(),
        "utility dispatch created config or session state before validating --env"
    );
    assert!(
        !home
            .path()
            .join("must-not-exist-before-preflight.log")
            .exists(),
        "utility dispatch opened AJ_LOG_FILE before validating --env"
    );
}

#[test]
fn parser_refuses_serve_and_gateway_env_before_any_state() {
    for mode in ["serve", "gateway"] {
        let home = TempDir::new().expect("isolated home");
        let cwd = TempDir::new().expect("non-repository working directory");
        let output = run_aj(
            &home,
            &cwd,
            &[
                mode,
                "--listen=127.0.0.1:0",
                "--env",
                "BEADS_ACTOR=session-actor",
            ],
        );

        assert!(!output.status.success(), "{mode} accepted create-only env");
        let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
        assert!(
            stderr.contains("unexpected argument '--env'"),
            "unexpected {mode} refusal: {stderr:?}"
        );
        assert!(
            !home.path().join(".aj").exists(),
            "{mode} created config state before refusing launch env"
        );
        assert!(
            !home
                .path()
                .join("must-not-exist-before-preflight.log")
                .exists(),
            "{mode} opened AJ_LOG_FILE before refusing launch env"
        );
    }
}
