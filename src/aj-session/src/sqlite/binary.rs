//! Schema 014. Read old tables and fill their replacements in the migration
//! transaction. Never deserialize provider content as an AJ model.
use super::{Connection, SqliteError, canonical_uuid, migration_uuid, params};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

pub(super) fn upgrade(db: &Connection, sql: &str) -> Result<(), SqliteError> {
    let (begin, end) = sql
        .split_once("-- Copy identities and rewrite references here.")
        .expect("schema 014 copy boundary");
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(SqliteError::Invalid(
            "cannot migrate broken foreign keys".into(),
        ));
    }
    db.execute_batch(begin)?;
    let mut sessions =
        db.prepare("SELECT id,name,project,archived,created_at FROM sessions ORDER BY id")?;
    let mut rows = sessions.query([])?;
    while let Some(row) = rows.next()? {
        let old: i64 = row.get(0)?;
        let name: String = row.get(1)?;
        let project: String = row.get(2)?;
        let created: String = row.get(4)?;
        let id = match canonical_uuid(&name) {
            Some(id)
                if !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM new_sessions WHERE id=?1)",
                    [id],
                    |r| r.get::<_, bool>(0),
                )? =>
            {
                id
            }
            _ => {
                db.execute(
                    "INSERT OR IGNORE INTO legacy_imports VALUES (?1,?2)",
                    params![project, name],
                )?;
                migration_uuid(crate::session_created_at(&name).or_else(|| created.parse().ok()))
            }
        };
        db.execute(
            "INSERT INTO new_sessions VALUES (?1,?2,?3,?4)",
            params![id, project, row.get::<_, bool>(3)?, created],
        )?;
        db.execute("INSERT INTO new_threads
            SELECT id,ordinal,?1,kind,agent,parent,forked_at,last_seq,turn,label,archived,history_only,last_task,clock,updated_at
            FROM threads WHERE session=?2 ORDER BY ordinal",params![id,old])?;
        copy_history(db, old)?;
    }
    drop(rows);
    drop(sessions);
    copy_pending(db)?;
    db.execute_batch(end)?;
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(SqliteError::Invalid(
            "migration produced broken foreign keys".into(),
        ));
    }
    Ok(())
}

// Legacy entry IDs were unique only within a session. A fork's compaction
// can refer to an ancestor. Resolve all IDs before touching any references.
fn copy_history(db: &Connection, session: i64) -> Result<(), SqliteError> {
    let mut ids = HashMap::new();
    let mut read = db.prepare_cached(
        "SELECT e.entry_id, CASE WHEN json_valid(entry) THEN json_extract(entry,'$.timestamp') END
        FROM threads t JOIN entries e ON e.thread=t.id WHERE t.session=?1",
    )?;
    let mut used =
        db.prepare_cached("SELECT EXISTS(SELECT 1 FROM new_entries WHERE entry_id=?1)")?;
    let mut rows = read.query([session])?;
    while let Some(row) = rows.next()? {
        let old: String = row.get(0)?;
        let id = match canonical_uuid(&old) {
            Some(id) if !used.query_row([id], |r| r.get::<_, bool>(0))? => id,
            _ => migration_uuid(row.get_ref(1)?.as_str().ok().and_then(|s| s.parse().ok())),
        };
        if ids.insert(old, id).is_some() {
            return Err(SqliteError::Invalid("duplicate historical entry ID".into()));
        }
    }
    let mut read = db.prepare_cached(
        "SELECT e.row_id,e.thread,e.seq,e.entry_id,e.type,e.entry
        FROM threads t JOIN entries e ON e.thread=t.id WHERE t.session=?1",
    )?;
    let mut insert = db.prepare_cached("INSERT INTO new_entries VALUES(?1,?2,?3,?4,?5,?6)")?;
    let mut rows = read.query([session])?;
    while let Some(row) = rows.next()? {
        let old: String = row.get(3)?;
        let kind: String = row.get(4)?;
        let text: String = row.get(5)?;
        let id = ids[&old];
        let text = rewrite(&text, &old, &ids)?;
        insert.execute(params![
            row.get::<_, i64>(0)?,
            row.get::<_, Uuid>(1)?,
            row.get::<_, i64>(2)?,
            id,
            kind,
            text
        ])?;
    }
    Ok(())
}

fn rewrite(text: &str, old: &str, ids: &HashMap<String, Uuid>) -> Result<String, SqliteError> {
    let mut fields: BTreeMap<&str, &RawValue> = serde_json::from_str(text)?;
    let lookup = |key: &str| {
        ids.get(key).map(Uuid::to_string).ok_or_else(|| {
            SqliteError::Invalid(format!("entry {old} refers to missing entry {key}"))
        })
    };
    let entry_id = serde_json::value::to_raw_value(&lookup(old)?)?;
    if let Some(recorded) = fields.insert("id", &entry_id)
        && serde_json::from_str::<String>(recorded.get())? != old
    {
        return Err(SqliteError::Invalid(format!(
            "inconsistent entry identity {old}"
        )));
    }
    let parent;
    if let Some(value) = fields.get("parent_id")
        && let Some(key) = serde_json::from_str::<Option<String>>(value.get())?
    {
        // An older deletion could remove a fork that metadata pointed at.
        // That link does not define the history of any thread.
        if !ids.contains_key(&key) && fields.get("thread").is_some_and(|v| v.get() == r#""meta""#) {
            fields.remove("parent_id");
        } else {
            parent = serde_json::value::to_raw_value(&lookup(&key)?)?;
            fields.insert("parent_id", &parent);
        }
    }
    let first;
    let retained;
    if fields
        .get("type")
        .is_some_and(|v| v.get() == r#""compaction""#)
    {
        if let Some(value) = fields.get("first_kept_entry_id") {
            // Match historical projection: a missing cut falls back to
            // the checkpoint itself, and missing retained messages are ignored.
            let cut = serde_json::from_str::<String>(value.get())?;
            first = serde_json::value::to_raw_value(
                &ids.get(&cut).unwrap_or_else(|| &ids[old]).to_string(),
            )?;
            fields.insert("first_kept_entry_id", &first);
        }
        if let Some(value) = fields.get("retained_user_entry_ids") {
            let keys: Vec<String> = serde_json::from_str(value.get())?;
            retained = serde_json::value::to_raw_value(
                &keys
                    .iter()
                    .filter_map(|key| ids.get(key).map(Uuid::to_string))
                    .collect::<Vec<_>>(),
            )?;
            fields.insert("retained_user_entry_ids", &retained);
        }
    }
    Ok(serde_json::to_string(&fields)?)
}

fn copy_pending(db: &Connection) -> Result<(), SqliteError> {
    let mut read = db.prepare("SELECT rowid,thread,id,kind,body FROM pending ORDER BY rowid")?;
    let mut used=db.prepare("SELECT EXISTS(SELECT 1 FROM new_entries WHERE entry_id=?1 UNION ALL SELECT 1 FROM new_pending WHERE id=?1)")?;
    let mut insert =
        db.prepare("INSERT INTO new_pending(rowid,thread,id,kind,body) VALUES(?1,?2,?3,?4,?5)")?;
    let mut rows = read.query([])?;
    while let Some(row) = rows.next()? {
        let id = match canonical_uuid(&row.get::<_, String>(2)?) {
            Some(id) if !used.query_row([id], |r| r.get::<_, bool>(0))? => id,
            _ => Uuid::now_v7(),
        };
        insert.execute(params![
            row.get::<_, i64>(0)?,
            row.get::<_, Uuid>(1)?,
            id,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?
        ])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deleted_metadata_parent_and_stale_compaction_references_do_not_block_upgrade() {
        let ids = HashMap::from([
            ("root".into(), Uuid::now_v7()),
            ("checkpoint".into(), Uuid::now_v7()),
        ]);
        let meta = rewrite(
            r#"{"id":"root","thread":"meta","parent_id":"gone","future":{"key":"root"}}"#,
            "root",
            &ids,
        )
        .unwrap();
        let meta: serde_json::Value = serde_json::from_str(&meta).unwrap();
        assert!(meta.get("parent_id").is_none());
        assert_eq!(meta["future"]["key"], "root");
        let checkpoint=rewrite(r#"{"id":"checkpoint","type":"compaction","first_kept_entry_id":"gone","retained_user_entry_ids":["root","gone"]}"#,"checkpoint",&ids).unwrap();
        let checkpoint: serde_json::Value = serde_json::from_str(&checkpoint).unwrap();
        assert_eq!(checkpoint["first_kept_entry_id"], checkpoint["id"]);
        assert_eq!(
            checkpoint["retained_user_entry_ids"],
            serde_json::json!([ids["root"]])
        );
        assert!(
            rewrite(
                r#"{"id":"checkpoint","thread":"user","parent_id":"gone"}"#,
                "checkpoint",
                &ids
            )
            .is_err()
        );
    }
}
