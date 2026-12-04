use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::json;
use std::path::Path;

pub fn populate(db_path: &Path, workspace_id: Option<i64>) -> Result<()> {
    let mut db = Connection::open(db_path)?;
    let tx = db.transaction()?;
    tx.execute(
        "INSERT INTO agent_profiles(id,kind,executable) VALUES('bench','test',NULL)",
        [],
    )?;
    {
        let mut session = tx.prepare(
            "INSERT INTO sessions(id,agent_profile_id,agent_session_id,workspace_id,metadata) VALUES(?1,'bench',?2,?3,?4)",
        )?;
        let mut event =
            tx.prepare("INSERT INTO events(session_id,kind,payload) VALUES(?1,'user',?2)")?;
        for id in 1..=1000_i64 {
            let metadata = json!({"title":format!("fixture conversation {id}")}).to_string();
            session.execute(params![id, format!("session-{id}"), workspace_id, metadata])?;
            let count = if id == 1000 { 1009 } else { 9 };
            for number in 0..count {
                let payload = json!({"type":"user","data":{"id":format!("fixture-{id}-{number}"),"text":format!("body-fixture {id} event {number} 合成テキスト")}}).to_string();
                event.execute(params![id, payload])?;
            }
        }
    }
    tx.commit()?;
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get::<_, i64>(0))?,
        1000
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?,
        10000
    );
    Ok(())
}
