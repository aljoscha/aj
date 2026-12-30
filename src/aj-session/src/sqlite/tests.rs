use super::*;
use crate::log::LogEntryKind;
use aj_agent::message::AgentMessage;

/// A commit survives a process crash without a sync per commit.
#[test]
fn a_writer_syncs_at_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_project(&dir.path().join("s.sqlite3"), "p").unwrap();
    let pragma = |name| -> String {
        let sql = format!("PRAGMA {name}");
        let value: rusqlite::types::Value = store
            .connection
            .query_row(&sql, [], |row| row.get(0))
            .unwrap();
        format!("{value:?}")
    };
    assert_eq!(pragma("journal_mode"), "Text(\"wal\")");
    assert_eq!(pragma("synchronous"), "Integer(1)");
}

fn time() -> DateTime<Utc> {
    "2026-11-09T12:34:56Z".parse().unwrap()
}

const SESSION: &str = "019dab10-d0f0-7111-8111-000000000002";
const OTHER: &str = "019dab10-d0f0-7111-8111-000000000001";

/// Named fixtures can refer to an earlier entry without carrying a lookup table.
fn eid(label: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    label.hash(&mut hash);
    let mut bytes = [0; 10];
    bytes[2..].copy_from_slice(&hash.finish().to_be_bytes());
    uuid::Builder::from_unix_timestamp_millis(1_793_666_096_000, &bytes)
        .into_uuid()
        .to_string()
}

fn plain(id: &str, parent: Option<&str>) -> LogEntry {
    LogEntry {
        id: eid(id),
        parent_id: parent.map(eid),
        timestamp: Some(time()),
        thread: ThreadKind::Main,
        agent_id: None,
        entry: LogEntryKind::Message {
            message: AgentMessage::internal_context(format!("record {id}")),
        },
    }
}

/// Create `SESSION` with `first` as its only entry. Returns the
/// thread it started.
fn create(store: &mut SqliteStore, first: &LogEntry) -> ThreadId {
    let none = SessionAnnotations::default();
    store
        .import_session(SESSION, &[first], time(), &none, None)
        .unwrap();
    filed_under(store, SESSION)[0]
}

/// Append `entries` to `thread` of `SESSION`, in one write.
fn append(
    store: &SqliteStore,
    thread: ThreadId,
    entries: &[&LogEntry],
) -> Result<Vec<Landed>, SqliteError> {
    let mut write = store.begin(SESSION, time())?;
    let landed = write.append(thread, entries)?;
    write.commit()?;
    Ok(landed)
}

fn ids(store: &SqliteStore, session: &str) -> Vec<String> {
    let entries = store.full_entries(session).unwrap();
    entries.into_iter().map(|e| e.id).collect()
}

fn open(dir: &Path, project: &str) -> SqliteStore {
    SqliteStore::open_project(&dir.join("sessions.sqlite3"), project).unwrap()
}

#[test]
fn user_threads_number_work_independently_even_when_interleaved() {
    let mut store = SqliteStore::in_memory("p").unwrap();
    let main = create(&mut store, &plain("root", None));
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER no_session_write BEFORE UPDATE ON sessions
        BEGIN SELECT RAISE(ABORT, 'writing work touched session metadata'); END;",
        )
        .unwrap();
    let mut write = store.begin(SESSION, time()).unwrap();
    let sub = write.start_run(1, main, 1).unwrap();
    write
        .append(
            sub,
            &[&owned("start", Some("root"), ThreadKind::Sub, Some(1))],
        )
        .unwrap();
    write.commit().unwrap();
    let mut write = store.begin(SESSION, time()).unwrap();
    let fork = write.fork(main, 1).unwrap();
    write.append(fork, &[&plain("fork", Some("root"))]).unwrap();
    write.commit().unwrap();
    store.select_history(SESSION, main).unwrap();
    let mut write = store.begin(SESSION, time()).unwrap();
    write
        .append(
            sub,
            &[&owned("result", Some("start"), ThreadKind::Sub, Some(1))],
        )
        .unwrap();
    write
        .append(main, &[&plain("answer", Some("root"))])
        .unwrap();
    write.commit().unwrap();
    let mut query = store
        .connection
        .prepare("SELECT thread, seq FROM entries ORDER BY row_id")
        .unwrap();
    let addresses = query
        .query_map([], |r| Ok((r.get::<_, ThreadId>(0)?, r.get::<_, i64>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        addresses,
        [(main, 1), (sub, 2), (fork, 1), (sub, 3), (main, 4)]
    );
    // The running writer sees only its own stream. A session read
    // concatenates each owner once, regardless of commit order.
    assert_eq!(
        store
            .ordered_entries(key(SESSION).unwrap())
            .unwrap()
            .into_iter()
            .map(|(_, _, entry)| entry.id)
            .collect::<Vec<_>>(),
        ["root", "start", "result", "answer"].map(eid)
    );
    assert_eq!(
        ids(&store, SESSION),
        ["root", "start", "result", "answer", "fork"].map(eid)
    );
}

#[test]
fn independent_writers_keep_local_clocks_and_read_complete_session_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let mut parent = open(dir.path(), "p");
    let root = create(&mut parent, &plain("root", None));
    let fork = open(dir.path(), "p");
    let left = parent.begin(SESSION, time()).unwrap();
    let a = left.fork(root, 1).unwrap();
    left.commit().unwrap();
    let right = fork.begin(SESSION, time()).unwrap();
    let b = right.fork(root, 1).unwrap();
    right.commit().unwrap();

    parent.select_history(SESSION, a).unwrap();
    fork.select_history(SESSION, b).unwrap();
    let write = |store: &SqliteStore, main, name, child| {
        let mut tx = store.begin(SESSION, time()).unwrap();
        let first = tx.append(main, &[&plain(name, Some("root"))]).unwrap()[0].seq;
        let sub = tx.start_run(1, main, first).unwrap();
        tx.append(sub, &[&owned(child, Some(name), ThreadKind::Sub, Some(1))])
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(store.allocate_task(SESSION, main).unwrap(), 1);
        sub
    };
    let sub_a = write(&parent, a, "a", "child-a");
    let sub_b = write(&fork, b, "b", "child-b");
    for store in [&parent, &fork] {
        let export = store.export_interchange(SESSION).unwrap();
        assert_eq!(export.header.threads.len(), 5);
        let expected = ["root", "a", "child-a", "b", "child-b"].map(eid);
        assert_eq!(
            export
                .entries
                .iter()
                .map(|r| r.entry.id.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(ids(store, SESSION), expected);
    }

    // Reading the aggregate must not change either writer's live cursors.
    for (store, main, child, next, prev) in
        [(&parent, a, sub_a, "a2", "a"), (&fork, b, sub_b, "b2", "b")]
    {
        let landed = append(store, main, &[&plain(next, Some(prev))]).unwrap();
        assert_eq!(landed[0].seq, 4);
        assert_eq!(store.timeline.local(main, 4), 3);
        assert_eq!(store.timeline.local(child, 3), 2);
    }
    let cleanup = open(dir.path(), "p");
    let plan = cleanup.delete(SESSION, Some(a), None).unwrap();
    cleanup.delete(SESSION, Some(a), Some(&plan)).unwrap();
    append(&fork, b, &[&plain("b3", Some("b2"))]).unwrap();
    assert_eq!(
        ids(&fork, SESSION),
        ["root", "b", "child-b", "b2", "b3"].map(eid)
    );
}

#[test]
fn reopening_a_reader_projects_fresh_streams_and_metadata_after_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let records = [
        plain("root", None),
        plain("a", Some("root")),
        plain("fork", Some("root")),
        owned("meta", Some("fork"), ThreadKind::Meta, None),
    ];
    let refs = records.iter().collect::<Vec<_>>();
    store
        .import_session(SESSION, &refs, time(), &SessionAnnotations::default(), None)
        .unwrap();
    let data = store.export_interchange(SESSION).unwrap();
    let names = data
        .entries
        .iter()
        .map(|r| r.entry.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["root", "a", "fork", "meta"].map(eid));
    let reader =
        SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
    assert_eq!(reader.full_entries(SESSION).unwrap().len(), 4);
    let fork = store.threads(SESSION).unwrap()[1].id;
    append(&store, fork, &[&plain("more", Some("fork"))]).unwrap();
    assert_eq!(reader.full_entries(SESSION).unwrap().len(), 5);
}

#[test]
fn legacy_migration_remembers_old_session_names_and_rolls_back_failed_imports() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sqlite3");
    let db = Connection::open(&path).unwrap();
    let previous = &MIGRATIONS[..10];
    for (_, sql) in previous {
        db.execute_batch(sql).unwrap();
    }
    db.pragma_update(None, "user_version", 10).unwrap();
    db.pragma_update(None, "application_id", fingerprint(previous))
        .unwrap();
    db.execute_batch("INSERT INTO sessions(id,project,name,created_at) VALUES (1,'p','s','2026-01-01T00:00:00Z')").unwrap();
    assert!(SqliteStore::migration_seen(&path, "p", "s").unwrap());
    assert_eq!(
        pending_migrations(&db).unwrap().len(),
        MIGRATIONS.len() - 10
    );
    drop(db);
    let mut store = SqliteStore::open_project(&path, "p").unwrap();
    store
        .connection
        .execute("DELETE FROM sessions WHERE project='p'", [])
        .unwrap();
    assert!(SqliteStore::migration_seen(&path, "p", "s").unwrap());
    assert!(!SqliteStore::migration_seen(&path, "another", "s").unwrap());

    let bad = plain("bad", Some("missing"));
    let none = SessionAnnotations::default();
    assert!(
        store
            .import_session(OTHER, &[&bad], time(), &none, Some("file"))
            .is_err()
    );
    assert!(!SqliteStore::migration_seen(&path, "p", "file").unwrap());
    store
        .import_session(OTHER, &[&plain("root", None)], time(), &none, Some("file"))
        .unwrap();
    assert!(SqliteStore::migration_seen(&path, "p", "file").unwrap());
    assert!(store.contains_session(OTHER).unwrap());
    assert!(
        store
            .list_sessions()
            .unwrap()
            .iter()
            .all(|(m, _)| m.id != "file")
    );
}

#[test]
fn upgrading_session_ids_preserves_time_ownership_and_migration_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sqlite3");
    let db = Connection::open(&path).unwrap();
    let before = &MIGRATIONS[..12];
    for (index, (_, sql)) in before.iter().enumerate() {
        if index + 1 == 12 {
            map_thread_ids(&db).unwrap();
        }
        db.execute_batch(sql).unwrap();
    }
    let original = "2026-03-05-15-33-27-012_2";
    let stable = uuid::Uuid::now_v7().to_string();
    for (project, name) in [("p", original), ("p", stable.as_str()), ("q", original)] {
        db.execute(
            "INSERT INTO sessions(id,project,name,archived,created_at) VALUES ((SELECT id FROM next_session),?1,?2,1,?3)",
            params![project,name,timestamp(time())],
        ).unwrap();
    }
    let root = ThreadId::now_v7();
    db.execute("INSERT INTO threads(id, ordinal, session, kind, last_seq, clock) VALUES (?1,1,1,'main',1,1)",[root]).unwrap();
    let entry = plain("entry", None);
    db.execute("INSERT INTO entries(thread,seq,entry_id,type,entry) VALUES (?1,1,?2,'internal_context',?3)",
        params![root,entry.id,serde_json::to_string(&entry).unwrap()]).unwrap();
    db.pragma_update(None, "user_version", 12).unwrap();
    db.pragma_update(None, "application_id", fingerprint(before))
        .unwrap();
    // A failure after the migration receipts are written must not leave
    // either the new names or the receipts committed on their own.
    db.execute_batch(
        "CREATE TRIGGER fail_rename BEFORE UPDATE OF name ON sessions
        BEGIN SELECT RAISE(ABORT, 'rename failed'); END;",
    )
    .unwrap();
    drop(db);
    assert!(
        SqliteStore::open_project(&path, "p")
            .err()
            .expect("migration must fail")
            .to_string()
            .contains("rename failed")
    );
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        pending_migrations(&db).unwrap().len(),
        MIGRATIONS.len() - 12
    );
    assert_eq!(
        db.query_row("SELECT name FROM sessions WHERE id=1", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        original
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM legacy_imports", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER fail_rename").unwrap();
    drop(db);

    let store = open(dir.path(), "p");
    assert!(
        store
            .list_sessions()
            .unwrap()
            .iter()
            .all(|(m, _)| m.id != original)
    );
    assert!(store.contains_session(&stable).unwrap());
    let id = store
        .list_sessions()
        .unwrap()
        .into_iter()
        .map(|(m, _)| m.id)
        .find(|id| id != &stable)
        .unwrap();
    assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 7);
    assert_eq!(
        crate::session_created_at(&id),
        crate::session_created_at(original)
    );
    assert_eq!(store.user_threads(&id).unwrap().unwrap(), [root]);
    assert!(store.annotations(&id).unwrap().archived);
    assert_eq!(store.full_entries(&id).unwrap()[0].id, entry.id);
    assert!(SqliteStore::migration_seen(&path, "p", original).unwrap());
    let other = SqliteStore::open_project(&path, "q").unwrap();
    assert_ne!(other.list_sessions().unwrap()[0].0.id, id);
    drop(store);
    assert!(open(dir.path(), "p").contains_session(&id).unwrap());
}

#[test]
fn migration_translates_a_fork_in_a_fork_and_an_empty_tip() {
    let mut db = Connection::open_in_memory().unwrap();
    let previous = &MIGRATIONS[..9];
    for (_, sql) in previous {
        db.execute_batch(sql).unwrap();
    }
    db.pragma_update(None, "user_version", 9).unwrap();
    db.pragma_update(None, "application_id", fingerprint(previous))
        .unwrap();
    db.execute_batch(r#"INSERT INTO sessions(id,project,name,created_at) VALUES (1,'p','s','2026-01-01T00:00:00Z');
      INSERT INTO threads(id,session,kind,parent,forked_at,last_seq,clock,published) VALUES
      (1,1,'main',NULL,NULL,3,2,3),(2,1,'main',1,1,4,2,4),(3,1,'main',2,4,4,0,0);
      INSERT INTO entries(thread,seq,position,entry_id,type,entry) VALUES
      (1,1,1,'root','user','{"id":"root","type":"message","message":{"response_id":"root"}}'),
      (2,1,2,'fork','user','{"id":"fork","type":"message","parent_id":"root"}'),
      (1,2,3,'more','user','{"id":"more","type":"message","parent_id":"root"}'),
      (2,2,4,'tip','compaction','{"id":"tip","type":"compaction","parent_id":"fork","first_kept_entry_id":"fork","retained_user_entry_ids":["root"],"summary":"fork"}');"#).unwrap();
    migrate(&mut db).unwrap();

    // A compaction in the fork can still name an inherited message.
    // Only the links change, not payloads that happen to match an old ID.
    let mut stmt = db
        .prepare("SELECT entry_id,entry FROM entries ORDER BY row_id")
        .unwrap();
    let entries = stmt
        .query_map([], |r| {
            Ok((r.get::<_, uuid::Uuid>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap()
        .map(|row| {
            let (id, text) = row.unwrap();
            let entry: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(id.get_version_num(), 7);
            assert_eq!(entry["id"], id.to_string());
            entry
        })
        .collect::<Vec<_>>();
    let [root, fork, more, tip] = entries.as_slice() else {
        panic!("lost history")
    };
    assert_eq!(root["message"]["response_id"], "root");
    assert_eq!(fork["parent_id"], root["id"]);
    assert_eq!(more["parent_id"], root["id"]);
    assert_eq!(tip["parent_id"], fork["id"]);
    assert_eq!(tip["first_kept_entry_id"], fork["id"]);
    assert_eq!(tip["retained_user_entry_ids"][0], root["id"]);
    assert_eq!(tip["summary"], "fork");

    let anchor: (i64, i64) = db
        .query_row(
            "SELECT forked_at,last_seq FROM threads WHERE ordinal=3",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(anchor, (2, 0));
    assert_eq!(
        db.query_row("SELECT last_seq FROM threads WHERE ordinal=1", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        2
    );
    assert!(db.prepare("SELECT position FROM entries").is_err());
    assert!(db.prepare("SELECT published FROM threads").is_err());
}

#[test]
fn projects_sharing_a_database_have_disjoint_identities_and_histories() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = open(dir.path(), "a");
    let mut b = open(dir.path(), "b");
    create(&mut a, &plain("root", None));
    let none = SessionAnnotations::default();
    let distinct = plain("second", None);
    assert!(
        b.import_session(SESSION, &[&distinct], time(), &none, None)
            .is_err()
    );
    assert!(
        b.import_session(OTHER, &[&plain("root", None)], time(), &none, None)
            .is_err()
    );
    assert!(b.list_sessions().unwrap().is_empty());
    b.import_session(OTHER, &[&distinct], time(), &none, None)
        .unwrap();
    let thread = filed_under(&b, OTHER)[0];
    let mut write = b.begin(OTHER, time()).unwrap();
    write
        .append(thread, &[&plain("tail", Some("second"))])
        .unwrap();
    write.commit().unwrap();
    b.set_tag(OTHER, Some("label")).unwrap();
    assert_eq!(ids(&a, SESSION), ["root"].map(eid));
    assert_eq!(ids(&b, OTHER), ["second", "tail"].map(eid));
    assert_eq!(a.list_sessions().unwrap().len(), 1);
    assert!(!a.contains_session(OTHER).unwrap());
    assert!(!b.contains_session(SESSION).unwrap());
    assert_eq!(
        a.annotations(SESSION).unwrap(),
        SessionAnnotations::default()
    );
    assert_eq!(a.project_ids().unwrap(), ["a", "b"]);
}

#[test]
fn a_refused_or_failed_write_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let main = create(&mut store, &plain("root", None));
    let before = store.session_metadata(SESSION).unwrap();
    let later = time() + chrono::Duration::seconds(1);
    let good = plain("good", Some("root"));
    let again = plain("root", Some("good"));
    let none = SessionAnnotations::default();
    store
        .import_session(OTHER, &[&plain("theirs", None)], time(), &none, None)
        .unwrap();
    let theirs = filed_under(&store, OTHER)[0];
    let agent_on_main = owned("mixed", Some("root"), ThreadKind::Main, Some(1));
    let sub_without_agent = owned("mixed", Some("root"), ThreadKind::Sub, None);
    let sub = owned("sub", Some("root"), ThreadKind::Sub, Some(1));
    let meta = owned("meta", Some("root"), ThreadKind::Meta, None);

    type Refused = fn(&SqliteError) -> bool;
    let exists: Refused = |e| matches!(e, SqliteError::EntryExists { .. });
    let invalid: Refused = |e| matches!(e, SqliteError::Invalid(_));
    // A reused identity, another session's thread, an entry whose
    // agent contradicts its thread or is not the thread's, a fork
    // point the thread does not hold, and a meta entry beside a
    // thread that is not the first. What a write did before it was
    // refused is rolled back with it.
    type Attempt<'a> = Box<dyn Fn(&mut Write<'_>) -> Result<(), SqliteError> + 'a>;
    let appends = |thread: ThreadId, batch: Vec<&'static str>| -> Attempt<'_> {
        let all = [&good, &again, &agent_on_main, &sub_without_agent, &sub];
        let named = move |id: &str| {
            let found = all.iter().position(|entry| entry.id == eid(id));
            all[found.expect("a named entry")]
        };
        Box::new(move |write| {
            let batch: Vec<&LogEntry> = batch.iter().map(|id| named(id)).collect();
            write.append(thread, &batch).map(|_| ())
        })
    };
    let attempts: Vec<(Attempt<'_>, Refused)> = vec![
        (appends(main, vec!["good", "root"]), exists),
        (appends(theirs, vec!["good"]), invalid),
        (appends(main, vec!["good", "sub"]), invalid),
        (
            Box::new(|write| write.append(main, &[&agent_on_main]).map(|_| ())),
            invalid,
        ),
        (
            Box::new(|write| write.append(main, &[&sub_without_agent]).map(|_| ())),
            invalid,
        ),
        (Box::new(|write| write.fork(main, 2).map(|_| ())), invalid),
        (Box::new(|write| write.fork(theirs, 1).map(|_| ())), invalid),
        (
            Box::new(|write| write.start_run(1, main, 0).map(|_| ())),
            invalid,
        ),
        (
            Box::new(|write| {
                let fork = write.fork(main, 1)?;
                write.append(fork, &[&meta]).map(|_| ())
            }),
            invalid,
        ),
    ];
    for (attempt, expected) in attempts {
        let mut write = store.begin(SESSION, later).unwrap();
        let refused = attempt(&mut write).unwrap_err();
        drop(write);
        assert!(expected(&refused), "{refused}");
        assert_eq!(store.session_metadata(SESSION).unwrap(), before);
        assert_eq!(store.threads(SESSION).unwrap().len(), 1);
        assert_eq!(ids(&store, SESSION), ["root"].map(eid));
    }
    // A session that is not stored takes no write, and one that is
    // stored is not created again.
    assert!(matches!(
        store.begin(&uuid::Uuid::now_v7().to_string(), later),
        Err(SqliteError::SessionNotFound(_))
    ));
    assert!(matches!(
        store.begin_session(SESSION, &none, later),
        Err(SqliteError::SessionExists(_))
    ));

    // A storage failure on the last statement rolls the inserted
    // entries and the thread the write started back.
    store
        .connection
        .execute_batch(&format!(
            "CREATE TRIGGER fail AFTER INSERT ON entries WHEN new.entry_id = x'{}'
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            uuid::Uuid::parse_str(&sub.id).unwrap().simple()
        ))
        .unwrap();
    let mut write = store.begin(SESSION, later).unwrap();
    write.append(main, &[&good]).unwrap();
    let run = write.start_run(1, main, 1).unwrap();
    assert!(write.append(run, &[&sub]).is_err());
    drop(write);
    assert_eq!(store.session_metadata(SESSION).unwrap(), before);
    assert_eq!(store.threads(SESSION).unwrap().len(), 1);
    assert_eq!(ids(&store, SESSION), ["root"].map(eid));
}

/// A write that finds the database locked for longer than the busy
/// timeout is busy, and has changed nothing.
#[test]
fn a_write_another_connection_locks_out_is_busy_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let main = create(&mut store, &plain("root", None));
    store.set_busy_timeout(Duration::from_millis(5)).unwrap();
    let other = Connection::open(dir.path().join("sessions.sqlite3")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();

    let next = plain("next", Some("root"));
    let pending = PendingRow {
        id: eid("q"),
        kind: "follow_up".into(),
        body: "later".into(),
    };
    let owner = (AgentId::Main, main);
    let none = SessionAnnotations::default();
    let refusals = [
        append(&store, main, &[&next]).err(),
        store.save_pending(SESSION, owner, &pending).err(),
        store.delete_pending(SESSION, owner.1, &eid("q")).err(),
        store.allocate_task(SESSION, main).err(),
        store
            .set_turn(SESSION, main, crate::TurnState::Working)
            .err(),
        store.begin_session(OTHER, &none, time()).err(),
    ];
    for refused in refusals {
        let refused = refused.expect("a locked database takes no write");
        assert!(refused.is_busy(), "{refused}");
    }
    other.execute_batch("COMMIT").unwrap();

    assert_eq!(ids(&store, SESSION), ["root"].map(eid));
    assert_eq!(store.turn(SESSION, main).unwrap(), crate::TurnState::Idle);
    assert_eq!(store.last_task(SESSION, main).unwrap(), 0);
    assert!(!store.contains_session(OTHER).unwrap());
    // The same writes land once the lock is gone.
    append(&store, main, &[&next]).unwrap();
    assert_eq!(ids(&store, SESSION), ["root", "next"].map(eid));
}

#[test]
fn reopening_reads_committed_entries_metadata_and_pages() {
    let dir = tempfile::tempdir().unwrap();
    let written = {
        let mut store = open(dir.path(), "p");
        let thread = create(&mut store, &plain("a", None));
        let (b, c) = (plain("b", Some("a")), plain("c", Some("b")));
        let mut write = store
            .begin(SESSION, time() + chrono::Duration::nanoseconds(123_456_789))
            .unwrap();
        write.append(thread, &[&b, &c]).unwrap();
        write.commit().unwrap()
    };
    let store =
        SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
    assert_eq!(
        store.session_metadata(SESSION).unwrap(),
        Some(written.clone())
    );
    assert_eq!(written.last_seq, 3);
    assert_eq!(ids(&store, SESSION), ["a", "b", "c"].map(eid));
    let page = store.entries_at(SESSION, &[2]).unwrap();
    assert_eq!((page.len(), page[0].id.as_str()), (1, eid("b").as_str()));
    // The size is the entries' own, whatever the database allocates.
    let bytes: usize = store
        .full_entries(SESSION)
        .unwrap()
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap().len())
        .sum();
    assert_eq!(
        store.entry_bytes(SESSION).unwrap(),
        u64::try_from(bytes).unwrap()
    );
}

#[test]
fn annotations_belong_to_a_stored_session_and_read_only_handles_refuse_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    // A session that is not stored has no row to carry a label.
    assert!(matches!(
        store.set_tag(SESSION, Some("label")),
        Err(SqliteError::SessionNotFound(_))
    ));
    assert!(matches!(
        store.set_archived(SESSION, true),
        Err(SqliteError::SessionNotFound(_))
    ));
    assert!(!store.contains_session(SESSION).unwrap());
    assert_eq!(
        store.annotations(SESSION).unwrap(),
        SessionAnnotations::default()
    );

    // The session is created with the ones its writer held for it.
    let expected = SessionAnnotations {
        tag: Some("label".into()),
        archived: true,
    };
    let root = plain("root", None);
    let unnormalized = SessionAnnotations {
        tag: Some(" not normalized ".into()),
        archived: false,
    };
    let batch = [&root];
    assert!(
        store
            .import_session(SESSION, &batch, time(), &unnormalized, None)
            .is_err()
    );
    assert!(store.begin_session(SESSION, &unnormalized, time()).is_err());
    assert!(!store.contains_session(SESSION).unwrap());
    let mut write = store.begin_session(SESSION, &expected, time()).unwrap();
    let thread = write.root().unwrap();
    write.append(thread, &batch).unwrap();
    write.commit().unwrap();
    assert_eq!(store.annotations(SESSION).unwrap(), expected);
    assert!(store.set_tag(SESSION, Some(" not normalized ")).is_err());

    let reader =
        SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
    assert!(matches!(
        reader.set_archived(SESSION, false),
        Err(SqliteError::ReadOnly)
    ));
    assert_eq!(reader.annotations(SESSION).unwrap(), expected);
}

#[test]
fn branch_annotations_are_isolated_and_empty_branches_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let main = create(&mut store, &plain("root", None));
    store.set_tag(SESSION, Some("session group")).unwrap();
    let write = store.begin(SESSION, time()).unwrap();
    let branch = write.fork(main, 1).unwrap();
    write.set_thread_tag(branch, Some("alternative")).unwrap();
    write.set_thread_archived(branch, true).unwrap();
    let child = write.start_run(1, main, 1).unwrap();
    write.commit().unwrap();
    let original_metadata = store.session_metadata(SESSION).unwrap();
    let branches = store.thread_summaries(SESSION).unwrap();
    assert_eq!(branches.len(), 2, "children are not sidebar branches");
    assert_eq!(branches[0].id, main);
    assert_eq!(branches[0].tag.as_deref(), Some("session group"));
    assert!(!branches[0].archived);
    assert_eq!(branches[1].id, branch);
    assert_eq!(branches[1].parent, Some((main, 1)));
    assert_eq!(branches[1].head, Some(eid("root")));
    assert_eq!(branches[1].tag.as_deref(), Some("alternative"));
    assert!(branches[1].archived);
    assert_eq!(
        branches[1].last_activity,
        crate::session_created_at(&branch.to_string()).unwrap()
    );
    assert_eq!(branches[1].last_seq, 0);
    assert_eq!(
        ids(&store, SESSION),
        ["root"].map(eid),
        "naming adds no entry"
    );

    store
        .set_thread_tag(SESSION, main, Some("original"))
        .unwrap();
    store.set_thread_tag(SESSION, branch, None).unwrap();
    store.set_thread_archived(SESSION, branch, false).unwrap();
    assert_eq!(store.session_metadata(SESSION).unwrap(), original_metadata);
    assert_eq!(
        store.annotations(SESSION).unwrap().tag.as_deref(),
        Some("original")
    );
    let after = store.thread_summaries(SESSION).unwrap();
    assert_eq!(after[0].tag.as_deref(), Some("original"));
    assert_eq!(after[1].tag, None);
    assert!(!after[1].archived);

    store
        .import_session(
            OTHER,
            &[&plain("other-root", None)],
            time(),
            &Default::default(),
            None,
        )
        .unwrap();
    for invalid in [child, ThreadId::nil()] {
        assert!(store.thread_annotations(SESSION, invalid).is_err());
        assert!(
            store
                .set_thread_tag(SESSION, invalid, Some("wrong"))
                .is_err()
        );
        assert!(store.set_thread_archived(SESSION, invalid, true).is_err());
    }
    assert!(
        store
            .set_thread_tag(OTHER, main, Some("wrong session"))
            .is_err()
    );
    assert!(store.thread_annotations(OTHER, main).is_err());
    assert!(store.set_thread_archived(OTHER, main, true).is_err());
    assert!(
        store
            .set_thread_tag(SESSION, main, Some(" not normalized "))
            .is_err()
    );
    assert_eq!(store.thread_summaries(SESSION).unwrap(), after);

    let reader =
        SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
    assert_eq!(reader.thread_summaries(SESSION).unwrap(), after);
    assert!(matches!(
        reader.set_thread_tag(SESSION, main, None),
        Err(SqliteError::ReadOnly)
    ));
    assert!(matches!(
        reader.set_thread_archived(SESSION, main, true),
        Err(SqliteError::ReadOnly)
    ));
}

#[test]
fn branch_activity_includes_owned_children_without_moving_the_main_head() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let main = create(&mut store, &plain("root", None));
    let write = store.begin(SESSION, time()).unwrap();
    let sibling = write.fork(main, 1).unwrap();
    let child = write.start_run(1, main, 1).unwrap();
    write.commit().unwrap();
    let mut report = plain("child-output", Some("root"));
    report.thread = ThreadKind::Sub;
    report.agent_id = Some(1);
    report.timestamp = Some(time() + chrono::Duration::seconds(1));
    append(&store, child, &[&report]).unwrap();
    let rows = store.thread_summaries(SESSION).unwrap();
    let owner = rows.iter().find(|row| row.id == main).unwrap();
    let sibling = rows.iter().find(|row| row.id == sibling).unwrap();
    assert_eq!(owner.head, Some(eid("root")));
    assert_eq!(owner.last_seq, 2);
    assert_eq!(owner.last_activity, report.timestamp.unwrap());
    assert_eq!(sibling.last_seq, 0);
    assert_eq!(
        sibling.last_activity,
        crate::session_created_at(&sibling.id.to_string()).unwrap()
    );
    assert_eq!(
        store
            .writer_info(SESSION, sibling.id)
            .unwrap()
            .last_activity,
        sibling.last_activity
    );
}

#[test]
fn branch_creation_and_annotations_commit_or_roll_back_together() {
    let store = SqliteStore::in_memory("p").unwrap();
    let write = store
        .begin_session(SESSION, &Default::default(), time())
        .unwrap();
    let root = write.root().unwrap();
    write
        .set_thread_tag(root, Some("named without a prompt"))
        .unwrap();
    write.commit().unwrap();
    let branches = store.thread_summaries(SESSION).unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0].id, root);
    assert_eq!(branches[0].tag.as_deref(), Some("named without a prompt"));
    assert_eq!(branches[0].head, None);
    assert_eq!(branches[0].last_seq, 0);
    assert_eq!(branches[0].last_activity, time());
    assert!(store.full_entries(SESSION).unwrap().is_empty());

    let mut write = store.begin(SESSION, time()).unwrap();
    write.append(root, &[&plain("root", None)]).unwrap();
    write.commit().unwrap();
    let before = store.thread_summaries(SESSION).unwrap();
    let write = store.begin(SESSION, time()).unwrap();
    let fork = write.fork(root, 1).unwrap();
    assert!(write.set_thread_tag(fork, Some("\ninvalid\n")).is_err());
    drop(write);
    assert_eq!(store.thread_summaries(SESSION).unwrap(), before);
    assert_eq!(store.threads(SESSION).unwrap().len(), 1);
}

#[test]
fn branch_listing_does_not_follow_sibling_activity_or_write() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = crate::ProjectSessions::for_project(
        dir.path().join("sessions.sqlite3"),
        dir.path().join("legacy"),
        "p".into(),
    );
    assert!(persistence.thread_summaries(SESSION).unwrap().is_empty());
    assert!(!persistence.sqlite_path().exists());
    let mut store = open(dir.path(), "p");
    let mut root = plain("root", None);
    root.timestamp = None;
    let main = create(&mut store, &root);
    let write = store.begin(SESSION, time()).unwrap();
    let fork = write.fork(main, 1).unwrap();
    write.set_thread_tag(fork, Some("fork")).unwrap();
    write.commit().unwrap();
    let original = persistence.thread_summaries(SESSION).unwrap()[0].clone();
    assert_eq!(original.last_activity, DateTime::<Utc>::UNIX_EPOCH);
    let mut later = plain("later", Some("root"));
    later.timestamp = Some(time() + chrono::Duration::hours(1));
    append(&store, fork, &[&later]).unwrap();
    let before = std::fs::read(persistence.sqlite_path()).unwrap();
    let metadata = store.session_metadata(SESSION).unwrap();
    let branches = persistence.thread_summaries(SESSION).unwrap();
    assert_eq!(
        persistence
            .read_thread_tag(SESSION, fork)
            .unwrap()
            .as_deref(),
        Some("fork")
    );
    assert!(!persistence.read_thread_archived(SESSION, fork).unwrap());
    assert_eq!(branches[0], original);
    assert_eq!(branches[1].last_activity, later.timestamp.unwrap());
    assert_eq!(branches[1].head, Some(eid("later")));
    assert_eq!(branches[1].last_seq, 1);
    assert_eq!(store.session_metadata(SESSION).unwrap(), metadata);
    assert_eq!(std::fs::read(persistence.sqlite_path()).unwrap(), before);
    assert!(!persistence.sessions_dir().exists());
    assert!(persistence.thread_summaries("../bad").is_err());
}

#[test]
fn user_threads_distinguishes_absence_from_a_missing_user_thread() {
    let dir = tempfile::tempdir().unwrap();
    let project = crate::ProjectSessions::for_project(
        dir.path().join("sessions.sqlite3"),
        dir.path().join("legacy"),
        "p".into(),
    );
    assert_eq!(project.user_threads(SESSION).unwrap(), None);
    assert!(project.user_threads("../bad").is_err());
    assert!(!project.sqlite_path().exists());

    let foreign = uuid::Uuid::now_v7().to_string();
    open(dir.path(), "other")
        .import_session(
            &foreign,
            &[&plain("foreign", None)],
            time(),
            &SessionAnnotations::default(),
            None,
        )
        .unwrap();
    assert_eq!(project.user_threads(&foreign).unwrap(), None);
    let mut store = open(dir.path(), "p");
    assert_eq!(project.user_threads(SESSION).unwrap(), None);
    store
        .import_session(OTHER, &[], time(), &SessionAnnotations::default(), None)
        .unwrap();
    assert_eq!(project.user_threads(OTHER).unwrap(), Some(vec![]));

    let first = create(&mut store, &plain("root", None));
    let write = store.begin(SESSION, time()).unwrap();
    write.start_run(1, first, 1).unwrap();
    let fork = write.fork(first, 1).unwrap();
    write.set_thread_archived(first, true).unwrap();
    assert_eq!(project.user_threads(SESSION).unwrap(), Some(vec![first]));
    write.commit().unwrap();
    assert_eq!(
        project.user_threads(SESSION).unwrap(),
        Some(vec![first, fork])
    );
}

#[test]
fn task_migration_preserves_running_commands_and_allocated_numbers() {
    let mut db = Connection::open_in_memory().unwrap();
    let prior = &MIGRATIONS[..7];
    for (_, sql) in prior {
        db.execute_batch(sql).unwrap();
    }
    db.pragma_update(None, "user_version", 7).unwrap();
    db.pragma_update(None, "application_id", fingerprint(prior))
        .unwrap();
    db.execute_batch(
        "INSERT INTO sessions(id, project, name, last_task, updated_at)
         VALUES (1, 'p', 's', 12, '2026-01-01T00:00:00Z');
         INSERT INTO threads(id, session, kind, last_seq) VALUES (1, 1, 'main', 0), (2, 1, 'main', 0);
         INSERT INTO tasks(session, id, thread, call_id, command, pid, process_start, output_path, exit_path, started_at)
         VALUES (1, 5, 2, 'call', 'make', 1234, 99, 'out', 'exit', '2026-01-01T00:00:00Z');"
    ).unwrap();
    migrate(&mut db).unwrap();
    let store = SqliteStore {
        connection: db,
        project_id: "p".into(),
        timeline: Timeline::default(),
        read_only: false,
        destination: None,
    };
    let name = store.list_sessions().unwrap().remove(0).0.id;
    let threads = store.user_threads(&name).unwrap().unwrap();
    let (one, two) = (threads[0], threads[1]);
    assert!(store.tasks(&name, one).unwrap().is_empty());
    let tasks = store.tasks(&name, two).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        (tasks[0].id, tasks[0].pid, tasks[0].call_id.as_str()),
        (5, 1234, "call")
    );
    assert_eq!(store.allocate_task(&name, one).unwrap(), 13);
    assert_eq!(store.allocate_task(&name, two).unwrap(), 13);
}

#[test]
fn pending_migration_keeps_queue_order_and_thread_ownership() {
    let mut db = Connection::open_in_memory().unwrap();
    let previous = &MIGRATIONS[..6];
    for (_, sql) in previous {
        db.execute_batch(sql).unwrap();
    }
    db.pragma_update(None, "user_version", 6).unwrap();
    db.pragma_update(None, "application_id", fingerprint(previous))
        .unwrap();
    db.execute_batch(
        "INSERT INTO sessions(id, project, name, updated_at) VALUES (1, 'p', 's', '2026-01-01T00:00:00Z');
         INSERT INTO threads(id, session, kind, last_seq) VALUES (1, 1, 'main', 0), (2, 1, 'main', 0);
         INSERT INTO pending(session, id, thread, kind, body) VALUES
            (1, 'z', 1, 'follow_up', 'first'),
            (1, 'a', 1, 'steering', 'second'),
            (1, 'b', 2, 'follow_up', 'other');"
    ).unwrap();
    migrate(&mut db).unwrap();
    let store = SqliteStore {
        connection: db,
        project_id: "p".into(),
        timeline: Timeline::default(),
        read_only: false,
        destination: None,
    };
    let name = store.list_sessions().unwrap().remove(0).0.id;
    let threads = store.user_threads(&name).unwrap().unwrap();
    let (one, two) = (threads[0], threads[1]);
    let first = store.pending(&name).unwrap()[0].1.id.clone();
    assert_eq!(uuid::Uuid::parse_str(&first).unwrap().get_version_num(), 7);
    store.delete_pending(&name, two, &first).unwrap();
    let rows = store.pending(&name).unwrap();
    let queue: Vec<_> = rows
        .iter()
        .map(|(thread, row)| (*thread, row.body.as_str()))
        .collect();
    assert_eq!(queue, [(one, "first"), (one, "second"), (two, "other")]);
}

#[test]
fn branch_annotation_migration_preserves_existing_threads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    let previous = &MIGRATIONS[..3];
    for (_, sql) in previous {
        connection.execute_batch(sql).unwrap();
    }
    connection
        .pragma_update(None, "user_version", i64::try_from(previous.len()).unwrap())
        .unwrap();
    connection
        .pragma_update(None, "application_id", fingerprint(previous))
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (project, name, updated_at) VALUES ('p', 's', ?1)",
            [timestamp(time())],
        )
        .unwrap();
    let session = connection.last_insert_rowid();
    connection
        .execute(
            "INSERT INTO threads (session, kind, last_seq) VALUES (?1, 'main', 0)",
            [session],
        )
        .unwrap();
    drop(connection);
    let store = SqliteStore::open_project(&path, "p").unwrap();
    let name = store.list_sessions().unwrap().remove(0).0.id;
    let branches = store.thread_summaries(&name).unwrap();
    assert_eq!(branches.len(), 1);
    let main = branches[0].id;
    assert_eq!(main.get_version_num(), 7);
    assert_eq!(branches[0].tag, None);
    assert!(!branches[0].archived);
    assert_eq!(branches[0].head, None);
    store.set_thread_tag(&name, main, Some("migrated")).unwrap();
    assert_eq!(
        store.thread_summaries(&name).unwrap()[0].tag.as_deref(),
        Some("migrated")
    );
}

fn owned(id: &str, parent: Option<&str>, thread: ThreadKind, agent_id: Option<usize>) -> LogEntry {
    LogEntry {
        thread,
        agent_id,
        ..plain(id, parent)
    }
}

fn threads(store: &SqliteStore, session: &str) -> Vec<Row> {
    let rows = store.threads(session).unwrap();
    rows.into_iter()
        .map(|row| {
            (
                row.id,
                row.owner,
                row.parent,
                row.last_seq,
                row.last_entry_id,
            )
        })
        .collect()
}

type Row = (ThreadId, AgentId, Option<(ThreadId, u64)>, u64, String);

/// The thread each entry of the session is filed under, in
/// append order.
fn filed_under(store: &SqliteStore, session: &str) -> Vec<ThreadId> {
    let (_, records) = store.whole(session).unwrap();
    let filed = records.into_iter();
    filed.map(|(_, thread, _)| thread).collect()
}

/// A writer names the thread of each entry and creates the threads
/// it needs. The store assigns the positions and answers them, and
/// numbers the threads in the order they start. An import of the
/// same entries, which has only their parent links to go by, files
/// them the same.
#[test]
fn the_store_appends_where_its_writer_says_and_an_import_files_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path(), "p");
    let entries = [
        owned("root", None, ThreadKind::Meta, None),
        owned("u1", Some("root"), ThreadKind::Main, None),
        owned("s1", Some("u1"), ThreadKind::Sub, Some(1)),
        owned("u2", Some("u1"), ThreadKind::Main, None),
        owned("b1", Some("u1"), ThreadKind::Main, None),
        owned("context", Some("root"), ThreadKind::Meta, None),
        owned("r1", Some("root"), ThreadKind::Main, None),
    ];
    let none = SessionAnnotations::default();
    let seqs = |landed: Vec<Landed>| -> Vec<u64> {
        let seqs = landed.into_iter();
        seqs.map(|landed| landed.seq).collect()
    };
    // A session is created with its first thread.
    let mut write = store.begin_session(SESSION, &none, time()).unwrap();
    let main = write.root().unwrap();
    let landed = write.append(main, &[&entries[0], &entries[1]]).unwrap();
    assert_eq!(seqs(landed), [1, 2]);
    write.commit().unwrap();
    // A sub-agent run and a thread both continue from `u1`. An entry
    // filed beside a thread does not move its end. A thread may
    // continue from the first entry.
    let mut write = store.begin(SESSION, time()).unwrap();
    let sub = write.start_run(1, main, 2).unwrap();
    let mut landed = write.append(sub, &[&entries[2]]).unwrap();
    landed.extend(write.append(main, &[&entries[3]]).unwrap());
    landed.extend(write.append(main, &[&entries[5]]).unwrap());
    let working = Some(crate::TurnState::Working);
    assert_eq!(
        landed.iter().map(|r| r.turn).collect::<Vec<_>>(),
        [working, working, None]
    );
    assert_eq!(seqs(landed), [3, 4, 5]);
    assert_eq!(write.commit().unwrap().last_seq, 5);
    let mut write = store.begin(SESSION, time()).unwrap();
    let branch = write.fork(main, 2).unwrap();
    assert_eq!(
        write.append(branch, &[&entries[4]]).unwrap()[0].turn,
        working
    );
    write.commit().unwrap();
    let mut write = store.begin(SESSION, time()).unwrap();
    let restart = write.fork(main, 1).unwrap();
    assert_eq!(
        write.append(restart, &[&entries[6]]).unwrap()[0].turn,
        working
    );
    write.commit().unwrap();
    // Fork creation did not append to the runtime's sequence.
    assert_eq!(
        store.session_metadata(SESSION).unwrap().unwrap().last_seq,
        5
    );
    let store = open(dir.path(), "p");
    assert_eq!(
        store.session_metadata(SESSION).unwrap().unwrap().last_seq,
        7
    );
    for thread in [main, sub, branch, restart] {
        assert_eq!(
            store.turn(SESSION, thread).unwrap(),
            crate::TurnState::Working
        );
    }

    let expected = vec![
        (main, AgentId::Main, None, 4, eid("u2")),
        (sub, AgentId::Sub(1), Some((main, 2)), 3, eid("s1")),
        (branch, AgentId::Main, Some((main, 2)), 6, eid("b1")),
        (restart, AgentId::Main, Some((main, 1)), 7, eid("r1")),
    ];
    assert_eq!(threads(&store, SESSION), expected);
    assert_eq!(
        filed_under(&store, SESSION),
        [main, main, sub, main, main, branch, restart]
    );
    assert_eq!(
        ids(&store, SESSION),
        ["root", "u1", "s1", "u2", "context", "b1", "r1"].map(eid)
    );

    // Import into a different database. A second copy in this store
    // would reuse entry identities.
    let mut copy = SqliteStore::in_memory("p").unwrap();
    let refs: Vec<&LogEntry> = entries.iter().collect();
    copy.import_session(SESSION, &refs, time(), &none, None)
        .unwrap();
    let imported = filed_in_store(&copy, SESSION);
    for row in copy.threads(SESSION).unwrap() {
        assert_eq!(copy.turn(SESSION, row.id).unwrap(), crate::TurnState::Idle);
    }

    drop(store);
    let reopened =
        SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
    assert_eq!(filed_in_store(&reopened, SESSION), imported);
    assert_eq!(threads(&reopened, SESSION), expected);
    assert_eq!(
        check_database(&dir.path().join("sessions.sqlite3")).unwrap(),
        [""; 0]
    );
}

/// A thread is created with the first input accepted for it and may
/// hold no entry yet. Its first entry is appended like any other.
#[test]
fn a_thread_is_created_empty_with_its_input_and_appended_to_by_name() {
    let mut store = SqliteStore::in_memory("p").unwrap();
    let main = create(&mut store, &plain("root", None));
    let pending = PendingRow {
        id: eid("first"),
        kind: "follow_up".into(),
        body: "hello".into(),
    };
    let write = store.begin(SESSION, time()).unwrap();
    let fork = write.fork(main, 1).unwrap();
    write.save_pending((AgentId::Main, fork), &pending).unwrap();
    write.commit().unwrap();
    let empty = (fork, AgentId::Main, Some((main, 1)), 1, eid("root"));
    assert_eq!(threads(&store, SESSION)[1], empty);
    assert_eq!(store.pending(SESSION).unwrap(), [(fork, pending)]);

    // A sibling that starts at the same entry is another thread, and
    // the entry the input becomes goes to the one its writer names.
    let write = store.begin(SESSION, time()).unwrap();
    let sibling = write.fork(main, 1).unwrap();
    write.commit().unwrap();
    let first = plain("first", Some("root"));
    assert_eq!(append(&store, fork, &[&first]).unwrap()[0].seq, 2);
    assert_eq!(filed_under(&store, SESSION), [main, fork]);
    assert_eq!(store.pending(SESSION).unwrap(), []);
    let ends: Vec<u64> = threads(&store, SESSION).iter().map(|row| row.3).collect();
    assert_eq!(ends, [1, 2, 1]);
    assert_ne!(sibling, fork);
    assert_eq!(
        store.user_threads(SESSION).unwrap().unwrap(),
        [main, fork, sibling]
    );
}

/// A small deterministic generator, so a failing case can be run again.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(sides).unwrap()).unwrap()
    }
}

/// A session's entries in append order, each naming an earlier one as
/// its parent: main entries that continue the last one or an earlier
/// one, sub-agent runs that start on any entry and are continued,
/// forked or taken over by another sub-agent, and meta entries.
fn random_session(dice: &mut Dice, len: usize) -> Vec<LogEntry> {
    let mut entries = vec![owned("1", None, ThreadKind::Meta, None)];
    // The positions of the main entries and of each sub-agent's.
    let mut main: Vec<usize> = vec![1];
    let mut subs: Vec<Vec<usize>> = Vec::new();
    while entries.len() < len {
        let seq = entries.len() + 1;
        let any = |dice: &mut Dice, of: &[usize]| of[dice.roll(of.len())];
        let (thread, agent, parent) = match dice.roll(10) {
            // The main agent goes on from its last entry.
            0..=3 => (ThreadKind::Main, None, *main.last().unwrap()),
            // It starts over at an earlier one.
            4 => (ThreadKind::Main, None, any(dice, &main)),
            // A sub-agent is spawned, under a new number or a used one.
            5 => {
                let n = dice.roll(subs.len() + 1);
                (ThreadKind::Sub, Some(n), any(dice, &main))
            }
            // A sub-agent goes on from its last entry, or from an
            // earlier one, or from another sub-agent's.
            6..=8 if !subs.is_empty() => {
                let n = dice.roll(subs.len());
                let from = match dice.roll(6) {
                    0 => any(dice, &subs[n]),
                    1 => {
                        let other = dice.roll(subs.len());
                        any(dice, &subs[other])
                    }
                    _ => *subs[n].last().unwrap(),
                };
                (ThreadKind::Sub, Some(n), from)
            }
            // A meta entry, which may name any entry as its parent.
            _ => (ThreadKind::Meta, None, dice.roll(seq - 1) + 1),
        };
        match (thread, agent) {
            (ThreadKind::Main, _) => main.push(seq),
            (ThreadKind::Sub, Some(n)) if n == subs.len() => subs.push(vec![seq]),
            (ThreadKind::Sub, Some(n)) => subs[n].push(seq),
            _ => {}
        }
        let parent = parent.to_string();
        entries.push(owned(&seq.to_string(), Some(&parent), thread, agent));
    }
    entries
}

/// What the store holds of `session`: each thread in the order it
/// started, as its owner, the position it continues from with that
/// position's thread, and its last position. Then the thread of each
/// entry. A thread is named by its place in that order.
type Filing = (Vec<(AgentId, Option<(usize, u64)>, u64)>, Vec<usize>);

fn filed_in_store(store: &SqliteStore, session: &str) -> Filing {
    let rows = threads(store, session);
    let place = |id: ThreadId| rows.iter().position(|row| row.0 == id).unwrap();
    let threads = rows.iter().map(|(_, owner, parent, last, _)| {
        let parent = parent.map(|(id, at)| (place(id), at));
        (*owner, parent, *last)
    });
    let of = filed_under(store, session).into_iter().map(place);
    (threads.collect(), of.collect())
}

/// Rows reach a session only through foreign keys, which SQLite
/// enforces per connection.
#[test]
fn deleting_a_session_row_deletes_everything_filed_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let main = create(&mut store, &plain("root", None));
    let pending = PendingRow {
        id: eid("q"),
        kind: "follow_up".into(),
        body: "later".into(),
    };
    store
        .save_pending(SESSION, (AgentId::Main, main), &pending)
        .unwrap();
    let task = TaskRow {
        id: 1,
        call_id: "call".into(),
        command: "sleep 1".into(),
        pid: 4242,
        process_start: 1,
        output_path: "out".into(),
        exit_path: "exit".into(),
        started_at: time(),
    };
    store
        .insert_task(SESSION, (AgentId::Main, main), &task)
        .unwrap();
    // A sub-agent's run is a second thread.
    let run = owned("run", Some("root"), ThreadKind::Sub, Some(1));
    let mut write = store.begin(SESSION, time()).unwrap();
    let thread = write.start_run(1, main, 1).unwrap();
    write.append(thread, &[&run]).unwrap();
    write.commit().unwrap();
    let rows = |store: &SqliteStore| -> Vec<i64> {
        ["threads", "entries", "pending", "tasks"]
            .iter()
            .map(|table| {
                let sql = format!("SELECT COUNT(*) FROM {table}");
                store.connection.query_row(&sql, [], |r| r.get(0)).unwrap()
            })
            .collect()
    };
    assert_eq!(rows(&store), [2, 2, 1, 1]);

    store
        .connection
        .execute("DELETE FROM sessions", [])
        .unwrap();
    assert_eq!(rows(&store), [0, 0, 0, 0]);
}

#[test]
fn a_turn_is_set_on_a_thread_of_its_session_or_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let main = create(&mut store, &plain("root", None));
    let none = SessionAnnotations::default();
    let root = plain("foreign", None);
    store
        .import_session(OTHER, &[&root], time(), &none, None)
        .unwrap();
    let other = filed_under(&store, OTHER)[0];

    for missing in [other, ThreadId::now_v7()] {
        let refused = store.set_turn(SESSION, missing, crate::TurnState::Working);
        assert!(matches!(refused, Err(SqliteError::Invalid(_))));
    }
    assert_eq!(store.turn(SESSION, main).unwrap(), crate::TurnState::Idle);
    assert_eq!(store.turn(OTHER, other).unwrap(), crate::TurnState::Idle);

    store
        .set_turn(SESSION, main, crate::TurnState::Working)
        .unwrap();
    assert_eq!(
        store.turn(SESSION, main).unwrap(),
        crate::TurnState::Working
    );
}

/// One entry of `kind`.
fn entry(
    id: &str,
    parent: Option<&str>,
    thread: ThreadKind,
    agent_id: Option<usize>,
    kind: LogEntryKind,
) -> LogEntry {
    LogEntry {
        entry: kind,
        ..owned(id, parent, thread, agent_id)
    }
}

fn said(input: u64, stop: aj_models::types::StopReason) -> LogEntryKind {
    use aj_models::types::{AssistantMessage, Message, Usage};
    let usage = Usage {
        input,
        total_tokens: input,
        ..Usage::default()
    };
    let message = Message::Assistant(AssistantMessage {
        usage,
        stop_reason: stop,
        ..AssistantMessage::empty()
    });
    LogEntryKind::Message {
        message: AgentMessage::wire(message),
    }
}

fn asked(text: &str) -> LogEntryKind {
    use aj_models::types::{Message, UserMessage};
    LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    }
}

/// Store `SESSION` with what a real one holds: a system prompt, two
/// turns with a settings change, a response that was cut off, a
/// sub-agent's run, a thread with a compaction, a label, pending work and
/// a task for the main agent and for the sub-agent.
fn a_session_with_everything(store: &mut SqliteStore) {
    use aj_models::types::StopReason;
    use {ThreadKind::Main, ThreadKind::Meta, ThreadKind::Sub};
    let settings = aj_agent::events::AgentSettings {
        context_window: 0,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    let prompt = LogEntryKind::SystemPrompt {
        text: "be brief".into(),
    };
    let model = LogEntryKind::ModelChange {
        provider: "p".into(),
        model_id: "m2".into(),
        context_window: 0,
    };
    let spawn = LogEntryKind::SubAgentSpawn {
        inherit_context: false,
        task: "look".into(),
        tool_name: "agent".into(),
        call_id: None,
        background: false,
        settings,
    };
    let end = LogEntryKind::SubAgentEnd {
        conclusion: Default::default(),
        report: "found".into(),
    };
    let compaction = LogEntryKind::Compaction {
        summary: "so far".into(),
        first_kept_entry_id: eid("b1"),
        retained_user_entry_ids: vec![eid("u1")],
        tokens_before: 9,
        tokens_after: Some(4),
        details: None,
        usage: Default::default(),
    };
    let entries = [
        entry("root", None, Meta, None, prompt),
        entry("u1", Some("root"), Main, None, asked("one")),
        entry("a1", Some("u1"), Main, None, said(10, StopReason::ToolUse)),
        entry("model", Some("a1"), Main, None, model),
        entry("u2", Some("model"), Main, None, asked("two")),
        entry("a2", Some("u2"), Main, None, said(99, StopReason::Aborted)),
        entry("spawn", Some("a2"), Sub, Some(1), spawn),
        entry("s1", Some("spawn"), Sub, Some(1), asked("look")),
        entry("s2", Some("s1"), Sub, Some(1), said(5, StopReason::Stop)),
        entry("end", Some("s2"), Sub, Some(1), end),
        // A thread: `a1` is no longer its thread's last entry.
        entry("b1", Some("a1"), Main, None, asked("instead")),
        entry("b2", Some("b1"), Main, None, said(20, StopReason::Stop)),
        entry("kept", Some("b2"), Main, None, compaction),
    ];
    let refs: Vec<&LogEntry> = entries.iter().collect();
    let annotations = SessionAnnotations {
        tag: Some("label".into()),
        archived: true,
    };
    let imported = store.import_session(SESSION, &refs, time(), &annotations, None);
    imported.unwrap();
    let filed = filed_under(store, SESSION);
    let (sub, fork) = (filed[6], filed[10]);
    assert_eq!(store.threads(SESSION).unwrap().len(), 3);
    for (owner, id) in [((AgentId::Main, fork), 3), ((AgentId::Sub(1), sub), 5)] {
        let pending = PendingRow {
            id: eid(&format!("pending-{id}")),
            kind: "follow_up".into(),
            body: "later".into(),
        };
        store.save_pending(SESSION, owner, &pending).unwrap();
        let task = TaskRow {
            id,
            call_id: format!("call-{id}"),
            command: "sleep 100".into(),
            pid: 4242,
            process_start: 1,
            output_path: "out".into(),
            exit_path: "exit".into(),
            started_at: time(),
        };
        store.insert_task(SESSION, owner, &task).unwrap();
    }
}

/// What `sql` reads through, as SQLite plans it.
fn plan(store: &SqliteStore, sql: &str) -> String {
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut statement = store.connection.prepare(&explain).unwrap();
    let unbound = vec![rusqlite::types::Null; statement.parameter_count()];
    let steps = statement.query_map(rusqlite::params_from_iter(unbound), |row| {
        row.get::<_, String>(3)
    });
    let steps: Vec<String> = steps.unwrap().collect::<Result<_, _>>().unwrap();
    steps.join("; ")
}

/// Each read of a thread goes through the index made for it and none
/// sorts: a sort would read every row before the first is returned.
#[test]
fn the_reads_of_a_branch_use_their_indexes_and_sort_nothing() {
    let store = SqliteStore::in_memory("p").unwrap();
    for (sql, index) in [
        (walk_sql(true), "COVERING INDEX entries_path"),
        (walk_sql(false), "COVERING INDEX entries_path"),
        (entries_sql(false), "INDEX entries_path"),
        (entries_sql(true), "INDEX entries_state"),
        (USAGE_SQL.to_owned(), "INDEX entries_usage"),
        (
            SUB_THREADS_WITH_WORK_SQL.to_owned(),
            "INDEX threads_session",
        ),
    ] {
        let plan = plan(&store, &sql);
        assert!(plan.contains(index), "{sql}: {plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{sql}: {plan}");
    }
}

/// The state entries before a window are chosen by the list of types
/// in the query. The index only makes that fast: without it, as for a
/// build whose list has grown, the same entries are read.
#[test]
fn state_entries_are_read_the_same_without_their_index() {
    let mut store = SqliteStore::in_memory("p").unwrap();
    a_session_with_everything(&mut store);
    let read = |store: &SqliteStore| -> Vec<(ThreadId, Vec<String>)> {
        let threads = store.threads(SESSION).unwrap();
        let state = threads.iter().map(|row| {
            let span = Span {
                thread: row.id,
                after: 0,
                upto: u64::MAX,
            };
            let records = store.entries(span, true).unwrap();
            let ids = records.into_iter().map(|(_, entry)| entry.id);
            (row.id, ids.collect())
        });
        state.collect()
    };
    let indexed = read(&store);
    let ids: Vec<&[String]> = indexed.iter().map(|(_, ids)| ids.as_slice()).collect();
    assert_eq!(ids[0], ["root", "model"].map(eid));
    assert_eq!(ids[1], ["spawn", "end"].map(eid));
    assert_eq!(ids[2], ["kept"].map(eid));
    store
        .connection
        .execute_batch("DROP INDEX entries_state")
        .unwrap();
    let fallback = plan(&store, &entries_sql(true));
    assert!(
        fallback.contains("thread=? AND seq>? AND seq<?"),
        "{fallback}"
    );
    assert_eq!(read(&store), indexed);
}

/// The usage read off the index is what each entry says a completed
/// response reported, and nothing for any other entry.
#[test]
fn the_usage_index_reports_what_the_entries_say() {
    let mut store = SqliteStore::in_memory("p").unwrap();
    a_session_with_everything(&mut store);
    let (threads, records) = store.whole(SESSION).unwrap();
    let mut indexed = Vec::new();
    for row in &threads {
        let span = Span {
            thread: row.id,
            after: 0,
            upto: u64::MAX,
        };
        let reported = |seq, usage: aj_models::types::Usage| indexed.push((seq, usage.input));
        store.usage(span, false, reported).unwrap();
    }
    indexed.sort();
    // The usage a completed model response reported. An attempt that
    // failed or was cancelled persists the partial captured at that
    // moment and reports nothing.
    let said = records.iter().filter_map(|&(seq, _, ref entry)| {
        let message = match &entry.entry {
            LogEntryKind::Message { message } => message.as_stored_wire()?,
            _ => return None,
        };
        match message {
            aj_models::types::Message::Assistant(assistant)
                if assistant.stop_reason.completed() =>
            {
                Some((seq, assistant.usage.input))
            }
            _ => None,
        }
    });
    let said: Vec<(u64, u64)> = said.collect();
    // The response that was cut off reported 99 and is not counted.
    assert_eq!(said, [(3, 10), (9, 5), (12, 20)]);
    assert_eq!(indexed, said);
}

/// A walk visits the rows of its spans in append order or against it,
/// whatever threads they are of and however their positions
/// interleave, keeps one type when asked to, and stops when told.
#[test]
fn a_walk_merges_its_spans_in_order() {
    let none = SessionAnnotations::default();
    let mut dice = Dice(7);
    for round in 0..6 {
        let mut store = SqliteStore::in_memory("p").unwrap();
        let entries = random_session(&mut dice, 40 + round * 150);
        let refs: Vec<&LogEntry> = entries.iter().collect();
        store
            .import_session(SESSION, &refs, time(), &none, None)
            .unwrap();
        let filed = filed_under(&store, SESSION);
        let threads = store.threads(SESSION).unwrap();
        let last = u64::try_from(filed.len()).unwrap();
        // Some threads whole, some in part, some left out.
        let mut spans = Vec::new();
        for row in &threads {
            let (after, upto) = match dice.roll(4) {
                0 => continue,
                1 => (0, u64::MAX),
                _ => {
                    let after = u64::try_from(dice.roll(filed.len())).unwrap();
                    (
                        after,
                        after + u64::try_from(dice.roll(filed.len())).unwrap(),
                    )
                }
            };
            spans.push(Span {
                thread: row.id,
                after,
                upto,
            });
        }
        let mut expected: Vec<(u64, ThreadId)> = (1..=last)
            .zip(filed.iter().copied())
            .filter(|(seq, thread)| {
                let mut spans = spans.iter();
                spans.any(|span| span.thread == *thread && span.after < *seq && *seq <= span.upto)
            })
            .collect();
        for descending in [false, true] {
            if descending {
                expected.reverse();
            }
            let walked = |kind: Option<&str>, stop: usize| {
                let mut seen = Vec::new();
                let visit = |row: Shape<'_>| {
                    assert_eq!(row.kind, "internal_context");
                    seen.push((row.seq, row.thread));
                    seen.len() < stop
                };
                store.walk(&spans, descending, kind, visit).unwrap();
                seen
            };
            assert_eq!(walked(None, usize::MAX), expected, "round {round}");
            let some = Some("internal_context");
            assert_eq!(walked(some, usize::MAX), expected, "round {round}");
            assert_eq!(walked(Some("user"), usize::MAX), [], "round {round}");
            let few = expected.len().min(20);
            assert_eq!(walked(None, few.max(1)), expected[..few], "round {round}");
        }
    }
}

/// What the full-text index holds, as its readers query it: the
/// session and position of each entry matching `query`.
fn matches(store: &SqliteStore, query: &str) -> Vec<(String, i64)> {
    let sql = "SELECT s.id, t.seq FROM entry_text t JOIN threads th ON th.id = t.thread JOIN sessions s ON s.id = th.session
               WHERE entry_text MATCH ?1 ORDER BY s.id, t.seq";
    let mut statement = store.connection.prepare(sql).unwrap();
    let rows = statement.query_map([query], |row| {
        Ok((row.get::<_, uuid::Uuid>(0)?.to_string(), row.get(1)?))
    });
    rows.unwrap().collect::<Result<_, _>>().unwrap()
}

/// The prose of user and assistant messages is searchable from the
/// commit that stores it, whether appended or imported, and nothing
/// else is. A database that held entries before the index existed is
/// indexed the same by the migration.
#[test]
fn user_and_assistant_text_is_indexed_as_it_is_stored() {
    use aj_models::types::{
        AssistantContent, AssistantMessage, Message, ThinkingContent, ToolResultMessage,
        UserContent, UserMessage,
    };
    use {ThreadKind::Main, ThreadKind::Sub};
    let wire = |message| LogEntryKind::Message {
        message: AgentMessage::wire(message),
    };
    let thinking = AssistantContent::Thinking(ThinkingContent {
        thinking: "pondering walrus".into(),
        thinking_signature: None,
        redacted: false,
    });
    let answer = wire(Message::Assistant(AssistantMessage {
        content: vec![
            AssistantContent::text("the walrus migrates"),
            thinking.clone(),
            AssistantContent::text("in winter"),
        ],
        ..AssistantMessage::empty()
    }));
    let silent = wire(Message::Assistant(AssistantMessage {
        content: vec![thinking],
        ..AssistantMessage::empty()
    }));
    let picture = wire(Message::User(UserMessage::new(vec![
        UserContent::image("walrus", "image/png"),
        UserContent::text("what is this?"),
    ])));
    let result = wire(Message::ToolResult(ToolResultMessage::text(
        "call", "bash", "walrus", false,
    )));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sqlite3");
    let mut store = SqliteStore::open_project(&path, "p").unwrap();
    let main = create(&mut store, &plain("root", None));
    let entries = [
        entry(
            "u1",
            Some("root"),
            Main,
            None,
            asked("where does the walrus go"),
        ),
        entry("a1", Some("u1"), Main, None, answer),
        entry("r1", Some("a1"), Main, None, result),
        entry("a2", Some("r1"), Main, None, silent),
        entry("u2", Some("a2"), Main, None, picture),
    ];
    let refs: Vec<&LogEntry> = entries.iter().collect();
    append(&store, main, &refs).unwrap();
    let child = [
        plain("second", None),
        entry(
            "s1",
            Some("second"),
            Sub,
            Some(1),
            asked("count the walrus"),
        ),
    ];
    let refs: Vec<&LogEntry> = child.iter().collect();
    let none = SessionAnnotations::default();
    store
        .import_session(OTHER, &refs, time(), &none, None)
        .unwrap();

    let s = |seq| (SESSION.to_owned(), seq);
    // Not the thinking, the tool result or the image, and no row for
    // the entry without text.
    let walrus = vec![(OTHER.to_owned(), 2), s(2), s(3)];
    assert_eq!(matches(&store, "walrus"), walrus);
    assert_eq!(matches(&store, "pondering"), []);
    // An entry's text blocks are one row, in their order. Words are
    // stemmed.
    assert_eq!(matches(&store, "migrating"), [s(3)]);
    assert_eq!(matches(&store, "\"migrates in winter\""), [s(3)]);
    assert_eq!(matches(&store, "this"), [s(6)]);
    let indexed = |store: &SqliteStore| -> i64 {
        let sql = "SELECT COUNT(*) FROM entry_text";
        store
            .connection
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(indexed(&store), 4);

    // A genuine pre-index database with the same entries. Do not
    // simulate a downgrade by undoing every subsequent migration.
    let old_path = dir.path().join("pre-index.sqlite3");
    let before = &MIGRATIONS[..2];
    let connection = Connection::open(&old_path).unwrap();
    for (_, sql) in before {
        connection.execute_batch(sql).unwrap();
    }
    connection
        .execute("ATTACH ?1 AS current", [path.to_str().unwrap()])
        .unwrap();
    for (number, name) in [(1, SESSION), (2, OTHER)] {
        let session = uuid::Uuid::parse_str(name).unwrap();
        connection.execute("INSERT INTO sessions(id, project, name, archived, last_seq, updated_at)
            SELECT ?1, project, ?2, archived, last_seq, updated_at FROM current.session_activity WHERE id=?3",
            params![number,name,session]).unwrap();
        connection.execute("INSERT INTO threads(id,session,kind,agent,parent,forked_at,last_seq,turn)
            SELECT t.rowid,?1,t.kind,t.agent,p.rowid,t.forked_at,t.last_seq,t.turn FROM current.threads t LEFT JOIN current.threads p ON p.id=t.parent WHERE t.session=?2",
            params![number,session]).unwrap();
        connection.execute("INSERT INTO entries SELECT ?1,e.seq,t.rowid,json_extract(e.entry,'$.id'),e.type,e.entry FROM current.entries e JOIN current.threads t ON t.id=e.thread WHERE t.session=?2",
            params![number,session]).unwrap();
    }
    connection.execute_batch("DETACH current;").unwrap();
    connection.pragma_update(None, "user_version", 2).unwrap();
    connection
        .pragma_update(None, "application_id", fingerprint(before))
        .unwrap();
    drop(connection);
    let store = SqliteStore::open_project(&old_path, "p").unwrap();
    assert_eq!(matches(&store, "walrus"), walrus);
    assert_eq!(matches(&store, "\"migrates in winter\""), [s(3)]);
    assert_eq!(indexed(&store), 4);
    store
        .connection
        .execute(
            "DELETE FROM sessions WHERE id=?1",
            [uuid::Uuid::parse_str(SESSION).unwrap()],
        )
        .unwrap();
    assert_eq!(matches(&store, "walrus"), [(OTHER.to_owned(), 2)]);
    assert_eq!(indexed(&store), 1);
}

#[test]
fn thread_tag_migration_preserves_visible_names() {
    for (old, root, expected) in [
        (Some("session"), None, Some("session")),
        (Some("visible"), Some("hidden"), Some("visible")),
        (None, Some("thread"), Some("thread")),
        (Some("same"), Some("same"), Some("same")),
        (None, None, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        for (_, sql) in &MIGRATIONS[..4] {
            connection.execute_batch(sql).unwrap();
        }
        connection.pragma_update(None, "user_version", 4).unwrap();
        connection
            .pragma_update(None, "application_id", fingerprint(&MIGRATIONS[..4]))
            .unwrap();
        connection.execute(
            "INSERT INTO sessions (project, name, label, archived, updated_at) VALUES ('p', 's', ?1, 1, '2026-01-01T00:00:00Z')",
            [old],
        ).unwrap();
        connection
            .execute(
                "INSERT INTO threads (session, kind, last_seq, label) VALUES (1, 'main', 0, ?1)",
                [root],
            )
            .unwrap();
        migrate(&mut connection).unwrap();
        drop(connection);
        let store = SqliteStore::open_project(&path, "p").unwrap();
        let name = store.list_sessions().unwrap().remove(0).0.id;
        assert_eq!(store.annotations(&name).unwrap().tag.as_deref(), expected);
        assert!(store.annotations(&name).unwrap().archived);
        assert_eq!(
            store.thread_summaries(&name).unwrap()[0].tag.as_deref(),
            expected
        );
        let columns: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'label'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(columns, 0, "no duplicate tag fact");
    }
}

#[test]
fn deleting_continuations_reclaims_shared_history_only_after_the_last_reference() {
    use aj_models::types::{Message, UserMessage};
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let message = |id: &str, parent| LogEntry {
        entry: LogEntryKind::Message {
            message: AgentMessage::wire(Message::User(UserMessage::text(id))),
        },
        ..plain(id, parent)
    };
    let main = create(&mut store, &message("root", None));
    let mut write = store.begin(SESSION, time()).unwrap();
    let alt = write.fork(main, 1).unwrap();
    write
        .append(
            alt,
            &[
                &message("shared", Some("root")),
                &message("exclusive", Some("shared")),
            ],
        )
        .unwrap();
    let experiment = write.fork(alt, 2).unwrap();
    write
        .append(experiment, &[&message("leaf", Some("shared"))])
        .unwrap();
    let child = write.start_run(1, alt, 2).unwrap();
    write
        .append(
            child,
            &[&owned("child", Some("shared"), ThreadKind::Sub, Some(1))],
        )
        .unwrap();
    write.commit().unwrap();
    for (thread, owner) in [
        (alt, AgentId::Main),
        (child, AgentId::Sub(1)),
        (main, AgentId::Main),
    ] {
        store
            .save_pending(
                SESSION,
                (owner, thread),
                &PendingRow {
                    id: thread.to_string(),
                    kind: "follow_up".into(),
                    body: "later".into(),
                },
            )
            .unwrap();
    }
    let preview = store.delete(SESSION, Some(alt), None).unwrap();
    // The child's first entry is after the cutoff, even though its spawn
    // anchor is the same entry as the fork point.
    assert_eq!((preview.entries, preview.agents), (2, 1));
    assert_eq!(matches(&store, "exclusive").len(), 1);
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE OF history_only ON threads
        BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    assert!(store.delete(SESSION, Some(alt), Some(&preview)).is_err());
    assert_eq!(
        ids(&store, SESSION),
        ["root", "shared", "exclusive", "child", "leaf"].map(eid)
    );
    store
        .connection
        .execute_batch("DROP TRIGGER refuse")
        .unwrap();
    store.delete(SESSION, Some(alt), Some(&preview)).unwrap();
    assert_eq!(ids(&store, SESSION), ["root", "shared", "leaf"].map(eid));
    assert!(append(&store, alt, &[&message("stale", Some("shared"))]).is_err());
    assert!(matches(&store, "exclusive").is_empty());
    assert_eq!(matches(&store, "shared").len(), 1);
    let pending = store.pending(SESSION).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0, main);

    let preview = store.delete(SESSION, Some(experiment), None).unwrap();
    assert_eq!((preview.entries, preview.agents), (2, 0));
    store
        .delete(SESSION, Some(experiment), Some(&preview))
        .unwrap();
    assert_eq!(ids(&store, SESSION), ["root"].map(eid));
    assert!(matches(&store, "shared").is_empty());
    assert_eq!(store.threads(SESSION).unwrap().len(), 1);
    let write = store.begin(SESSION, time()).unwrap();
    let next = write.fork(main, 1).unwrap();
    assert_eq!(
        write.metadata.last_seq, 1,
        "only the surviving Main clock counts"
    );
    assert_ne!(next, child);
    write.commit().unwrap();
    for id in [next, main] {
        let plan = store.delete(SESSION, Some(id), None).unwrap();
        assert_eq!(plan.session_deleted, id == main);
        store.delete(SESSION, Some(id), Some(&plan)).unwrap();
    }
    assert!(!store.contains_session(SESSION).unwrap());
    assert!(matches(&store, "root").is_empty());
    let mut sibling = open(dir.path(), "other");
    let unrelated = create(&mut sibling, &plain("unrelated", None));
    assert_ne!(unrelated, main);
    assert!(store.threads(SESSION).unwrap().is_empty());
}

/// The fingerprint a database carries after each released migration.
/// A released migration that is edited, in a byte, fails here and not
/// when a user opens a database. A new migration adds a line. No line
/// is ever changed.
#[test]
fn released_migrations_keep_their_fingerprints() {
    const RELEASED: &[(&str, i64)] = &[
        ("001-initial", 300_317_207),
        ("002-run-end-index", 1983080975),
        ("003-entry-text", 1061672697),
        ("004-branch-annotations", 1321727795),
        ("005-thread-tags", 739180031),
        ("006-deletion", 1824222615),
        ("007-thread-pending", 1644994739),
        ("008-thread-tasks", 670282733),
        ("009-thread-entries", 771396793),
        ("010-local-sequences", 958889023),
        ("011-legacy-imports", 165168719),
        ("012-thread-uuid", 1941798511),
        ("013-session-uuid", 648966443),
        ("014-binary-identities", 115470263),
        ("015-thread-directory", 2008694803),
        ("016-sub-agent-edges", 1776263465),
        ("017-user-prompts", 604340509),
    ];
    let pinned: Vec<(&str, i64)> = (1..=MIGRATIONS.len())
        .map(|applied| {
            (
                MIGRATIONS[applied - 1].0,
                fingerprint(&MIGRATIONS[..applied]),
            )
        })
        .collect();
    assert_eq!(pinned, RELEASED);
}

#[test]
fn a_database_this_build_cannot_read_is_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.sqlite3");
    drop(open(dir.path(), "p"));
    assert_eq!(check_database(&path).unwrap(), Vec::<String>::new());
    // A newer build has applied migrations this one does not know.
    let connection = Connection::open(&path).unwrap();
    connection.pragma_update(None, "user_version", 999).unwrap();
    drop(connection);
    assert!(matches!(
        SqliteStore::open_project(&path, "p"),
        Err(SqliteError::Version(999))
    ));
    assert!(matches!(
        SqliteStore::open_project_read_only(&path, "p"),
        Err(SqliteError::Version(999))
    ));
    let problems = check_database(&path).unwrap();
    assert!(
        problems.len() == 1 && problems[0].contains("999"),
        "{problems:?}"
    );

    // The right count of migrations whose text was not this build's:
    // another lineage's build applied them.
    let edited = dir.path().join("edited.sqlite3");
    drop(SqliteStore::open_project(&edited, "p").unwrap());
    let connection = Connection::open(&edited).unwrap();
    connection.pragma_update(None, "application_id", 7).unwrap();
    drop(connection);
    assert!(matches!(
        SqliteStore::open_project(&edited, "p"),
        Err(SqliteError::Format)
    ));
    assert!(matches!(
        SqliteStore::open_project_read_only(&edited, "p"),
        Err(SqliteError::Format)
    ));
    assert_eq!(check_database(&edited).unwrap().len(), 1);

    // Tables without a migration count are not this build's either.
    let foreign = dir.path().join("foreign.sqlite3");
    let connection = Connection::open(&foreign).unwrap();
    connection
        .execute_batch("CREATE TABLE sessions (id TEXT)")
        .unwrap();
    drop(connection);
    assert!(matches!(
        SqliteStore::open_project(&foreign, "p"),
        Err(SqliteError::Version(0))
    ));
    let tables: i64 = Connection::open(&foreign)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tables, 1, "nothing was added to it");
}

#[test]
fn selected_cursors_ignore_siblings_and_future_ancestor_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "p");
    let root = create(&mut store, &plain("root", None));
    let mut tx = store.begin(SESSION, time()).unwrap();
    let child = tx.start_run(1, root, 1).unwrap();
    tx.append(
        child,
        &[&owned("child", Some("root"), ThreadKind::Sub, Some(1))],
    )
    .unwrap();
    tx.append(root, &[&plain("anchor", Some("root"))]).unwrap();
    let sibling = tx.fork(root, 1).unwrap();
    tx.append(sibling, &[&plain("sibling", Some("root"))])
        .unwrap();
    let fork = tx.fork(root, 3).unwrap();
    tx.append(fork, &[&plain("fork", Some("anchor"))]).unwrap();
    tx.commit().unwrap();
    let selected = open(dir.path(), "p");
    let check = |reader: &SqliteStore| {
        let _snapshot = reader.snapshot().unwrap();
        reader.select_history(SESSION, fork).unwrap();
        assert_eq!(
            reader.session_metadata(SESSION).unwrap().unwrap().last_seq,
            4
        );
        let rows = reader.threads(SESSION).unwrap();
        assert_eq!(
            rows.iter()
                .map(|t| (t.id, t.last_seq, t.last_entry_id.clone()))
                .collect::<Vec<_>>(),
            [
                (root, 3, eid("anchor")),
                (child, 2, eid("child")),
                (fork, 4, eid("fork"))
            ]
        );
        assert_eq!(
            reader.locate(SESSION, &eid("fork")).unwrap().unwrap().seq,
            4
        );
        for name in ["sibling", "late", "tail"] {
            assert!(reader.locate(SESSION, &eid(name)).unwrap().is_none());
        }
    };
    check(&selected);
    append(
        &store,
        child,
        &[&owned("late", Some("child"), ThreadKind::Sub, Some(1))],
    )
    .unwrap();
    append(&store, root, &[&plain("tail", Some("anchor"))]).unwrap();
    check(&open(dir.path(), "p"));
    assert_eq!(
        selected.export_interchange(SESSION).unwrap().entries.len(),
        7
    );
    assert_eq!(
        append(&selected, fork, &[&plain("next", Some("fork"))]).unwrap()[0].seq,
        5
    );
}

#[test]
fn scoped_reads_follow_sub_agent_edges_without_scanning_sibling_forks() {
    let store = SqliteStore::in_memory("p").unwrap();
    for sql in [&*HISTORY_TIPS, &*HISTORY_ENTRIES, &point_query("entry")] {
        let steps = plan(&store, sql);
        assert!(steps.contains("threads_runs (parent=?)"), "{steps}");
        assert!(!steps.contains("threads_session"), "{steps}");
    }
}
