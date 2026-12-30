//! Requests that only read a session: the tree, the info, a page of
//! history, the environment, the accounts and the export. They are
//! answered from the store and open nothing.
//!
//! The claims are about what a read leaves alone, so they are asserted on
//! the stored rows, on the session's lock and on what a later open finds.

use super::recovery::{mid_turn, stored_state};
use super::sub_agents::crashed;
use super::tasks::{eventually, fork_from, gated, root_and_tip, started};
use super::*;

/// What `host` answers the reads of `session` with, as a client is sent
/// it. A page's epoch is left out: it names a session a host runs, not
/// what the session holds.
async fn answers(host: &Host, session: &str) -> Result<serde_json::Value, HostError> {
    let page = async |agent| {
        let page = host.history(session, agent, u64::MAX, 50).await?;
        let mut page = serde_json::to_value(page).expect("a page serializes");
        page.as_object_mut().expect("an object").remove("epoch");
        Ok::<_, HostError>(page)
    };
    let info = aj_app::session_info::to_wire(&host.session_info(session).await?);
    Ok(serde_json::json!({
        "info": info,
        "main": page(AgentId::Main).await?,
        "sub": page(AgentId::Sub(1)).await?,
        "environment": host.environment(session).await?,
        "accounts": host.accounts(session, None).await?,
        "export": host.export_html(session).await?.html,
    }))
}

async fn branch_answers(
    host: &Host,
    address: &ThreadAddress,
) -> Result<serde_json::Value, HostError> {
    let page = async |agent| {
        let mut value = serde_json::to_value(
            host.thread_history(address.thread, agent, u64::MAX, 50)
                .await?,
        )
        .unwrap();
        value.as_object_mut().unwrap().remove("epoch");
        Ok::<_, HostError>(value)
    };
    Ok(serde_json::json!({
        "info": aj_app::session_info::to_wire(&host.thread_session_info(address.thread).await?),
        "main": page(AgentId::Main).await?, "sub": page(AgentId::Sub(1)).await?,
        "environment": host.thread_environment(address.thread).await?,
        "accounts": host.thread_accounts(address.thread, None).await?,
        "export": host.export_html(&address.session).await?.html,
    }))
}

/// Whether `host` runs `session`, as its directory says.
async fn live(host: &Host, session: &str) -> bool {
    let list = host.sessions().await.expect("sessions");
    let mut rows = list.sessions.into_iter();
    rows.find(|row| row.id == session).expect("listed").live
}

/// Whether a host could take `session` now: nobody holds its lock.
fn free(harness: &Harness, session: &str) -> bool {
    let lock = WriterLock::try_acquire(&harness.persistence, session, "another-host");
    lock.expect("try_acquire").is_some()
}

/// A read of a stored session opens nothing. The host does not run the
/// session afterwards and holds no lock on it, the store holds what it
/// held, and a recorded command that ends afterwards is seen by nobody:
/// its end is saved by the next open, not by the host that was asked to
/// look.
#[tokio::test]
async fn a_read_of_a_stored_session_does_not_open_it() {
    let scratch = TempDir::new().unwrap();
    let gate = scratch.path().join("gate");
    let (harness, session, recorded) = started(&[gated(&gate)]).await;
    let pid = recorded[0].1;
    harness.host.shutdown().await;
    assert!(process_running(pid), "the command outlives its host");
    let before = stored_state(&harness, &session);

    // An empty script: a turn this host started would have no answer.
    let revived = harness.revive(Vec::new());
    let answered = answers(&revived.host, &session).await.expect("the reads");
    assert!(answered["export"].as_str().unwrap().contains("start it"));
    assert_eq!(answered["info"]["user_messages"], 1);
    assert!(!live(&revived.host, &session).await, "nothing was opened");
    assert!(free(&revived, &session), "and no lock is held");
    assert_eq!(stored_state(&revived, &session), before);

    // Nobody watches the command, so nobody sees it end.
    std::fs::write(&gate, "").unwrap();
    eventually("the command to finish", || !process_running(pid)).await;
    assert_eq!(revived.persistence.recorded_tasks(&session), recorded);
    assert_eq!(stored_state(&revived, &session), before);
    assert!(!live(&revived.host, &session).await);

    // The open finds the end and saves it.
    assert_eq!(notices_waiting(&revived, &session, AgentId::Main).await, 1);
    assert!(revived.persistence.recorded_tasks(&session).is_empty());
    revived.host.shutdown().await;
}

/// A read shows an interrupted turn as it is stored and repairs nothing:
/// the tool call the dead host left is there without a result. The open
/// that follows answers it, as it always did.
#[tokio::test]
async fn a_read_of_an_interrupted_turn_stores_nothing() {
    let scratch = TempDir::new().unwrap();
    let (harness, _requests, session, _pid) = mid_turn(&scratch.path().join("gate")).await;
    let (revived, _requests, _store) = crashed(harness, &session).await;
    let before = stored_state(&revived, &session);

    let answered = answers(&revived.host, &session).await.expect("the reads");
    assert!(answered["main"].to_string().contains("call-fg"));
    assert!(!answered["sub"]["entries"].as_array().unwrap().is_empty());
    let (calls, results) = (
        &answered["info"]["tool_calls"],
        &answered["info"]["tool_results"],
    );
    assert!(
        calls.as_u64() > results.as_u64(),
        "{calls} calls, {results} results"
    );
    assert_eq!(
        stored_state(&revived, &session),
        before,
        "nothing is settled"
    );
    assert!(!live(&revived.host, &session).await);
    assert!(free(&revived, &session));

    // An attach opens the session, which settles it.
    let _client = Client::attach(&revived.host, &session).await;
    assert!(live(&revived.host, &session).await);
    let settled = answers(&revived.host, &session).await.expect("the reads");
    assert!(settled["info"]["tool_results"].as_u64() > results.as_u64());
    assert_ne!(stored_state(&revived, &session), before);
    revived.host.shutdown().await;
}

/// A read answers the same for a session its host runs and for the same
/// session read from the store by a host that does not run it, whoever
/// holds its lock. The session has a thread and a sub-agent's run.
#[tokio::test]
async fn a_read_answers_alike_live_and_from_the_store() {
    // The sub-agent runs on the second thread, which is the selected one.
    let harness = Harness::new(vec![
        finalized_text_message("a first answer"),
        calling(
            "delegating that",
            "call-sub",
            "agent",
            serde_json::json!({"task": "look into it"}),
        ),
        finalized_text_message("the sub found nothing"),
        finalized_text_message("nothing to report"),
    ]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "one way").await;
    client.pump_until_idle().await;
    let (root, _) = root_and_tip(&harness, &session).await;
    let fork = fork_from(&harness, &session, &root).await;
    let mut client = Client::attach_branch(&harness.host, &fork).await;
    branch_prompt(&harness.host, &fork, "another way").await;
    client.pump_until_idle().await;

    let running = branch_answers(&harness.host, &fork)
        .await
        .expect("the reads");
    assert_eq!(
        harness
            .persistence
            .thread_summaries(&session)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(running["info"]["subagents"], 1);
    assert!(!running["sub"]["entries"].as_array().unwrap().is_empty());
    assert!(running["main"].to_string().contains("another way"));

    // A second host reads it while the first holds its lock.
    assert!(WriterLock::is_held(&harness.persistence, &session).unwrap());
    let other = harness.revive(Vec::new());
    let stored = branch_answers(&other.host, &fork).await.expect("the reads");
    for (key, value) in running.as_object().unwrap() {
        assert_eq!(&stored[key], value, "read {key}");
    }
    assert!(!live(&other.host, &session).await);
    other.host.shutdown().await;
    harness.host.shutdown().await;
}

/// Unimported files do not exist for any read operation.
#[tokio::test]
async fn a_read_does_not_import_a_session_file() {
    let mut harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);
    harness.host.shutdown().await;
    harness.demote_to_jsonl(&session);

    let revived = harness.revive(Vec::new());
    let refusal = answers(&revived.host, &session).await.expect_err("refused");
    assert!(
        matches!(refusal, HostError::UnknownSession(_)),
        "{refusal:?}"
    );
    for refused in [
        revived.host.session_info(&session).await.is_err(),
        revived
            .host
            .history(&session, AgentId::Main, 2, 1)
            .await
            .is_err(),
    ] {
        assert!(refused);
    }
    assert!(!revived.persistence.in_database(&session).unwrap());
    assert!(summary(&revived.host, &session).await.is_none());
    revived.persistence.migrate_jsonl(&session).unwrap();
    let _client = Client::attach(&revived.host, &session).await;
    assert!(revived.persistence.in_database(&session).unwrap());
    let answered = answers(&revived.host, &session).await.expect("the reads");
    assert_eq!(answered["info"]["user_messages"], 1);
    revived.host.shutdown().await;
}

/// The accounts of a stored session are what an open would give them,
/// read without opening it: the pin stored on the thread an open lands
/// on, and the provider of the model stored there, which this host's
/// registry holds and which is not the provider of its default model.
#[tokio::test]
async fn the_accounts_of_a_stored_session_are_those_an_open_gives() {
    let (harness, session, _heads) = fork_restore_store("elsewhere").await;
    let before = stored_state(&harness, &session);

    let stored = harness.host.accounts(&session, None).await.expect("read");
    assert_eq!(stored.provider, "openai");
    assert_eq!(stored.selected.as_deref(), Some("active"));
    let other = harness.host.accounts(&session, Some("elsewhere")).await;
    assert_eq!(other.expect("read").selected, None);
    assert!(!live(&harness.host, &session).await, "nothing was opened");
    assert!(free(&harness, &session), "and no lock is held");
    assert_eq!(stored_state(&harness, &session), before);

    let _client = Client::attach(&harness.host, &session).await;
    assert!(live(&harness.host, &session).await);
    let running = harness.host.accounts(&session, None).await.expect("read");
    assert_eq!(running, stored);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn navigation_and_cold_metadata_leave_an_open_turn_unrecovered() {
    let (h, mut requests) = super::interruptions::held();
    let session = h.create().await;
    h.prompt(&session, "leave this turn open").await;
    let _request = super::interruptions::next(&mut requests).await;
    let original = branch_address(&h.host, &session).await;
    h.host.shutdown().await;
    let cold = h.revive(Vec::new());
    let before = stored_state(&cold, &session);
    assert!(cold.persistence.thread_summaries(&session).unwrap()[0].has_open_turn);
    assert_eq!(
        cold.host.open_target(&session, None).await.unwrap(),
        Some(original.thread)
    );
    assert_eq!(stored_state(&cold, &session), before);
    cold.host
        .thread_command(
            original.thread,
            Command::Tag {
                tag: Some("interrupted".into()),
            },
        )
        .await
        .unwrap();
    cold.host
        .thread_command(original.thread, Command::Archive { archived: true })
        .await
        .unwrap();
    let row = summary(&cold.host, &session).await.unwrap();
    assert!(!row.live);
    assert!(row.threads[0].interrupted);
    assert!(!row.threads[0].working);
    assert!(cold.persistence.thread_summaries(&session).unwrap()[0].has_open_turn);
    cold.host.shutdown().await;
}
