//! Seed the persisted shape of a previously migrated SQLite store for tests.

use rusqlite::{Connection, Result, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn seed(db: &Connection, index: &Value, records: &[(&str, &str)]) -> Result<()> {
    db.execute(
        "INSERT INTO legacy_index(id, raw) VALUES (1, ?1)",
        [index.to_string().into_bytes()],
    )?;
    db.execute(
        "INSERT INTO agent_profiles(id, kind, executable) VALUES ('legacy-copilot', 'copilot', NULL)",
        [],
    )?;
    for (section, values) in index.as_object().expect("test index object") {
        if let Some(values) = values.as_array() {
            for (position, value) in values.iter().enumerate() {
                db.execute(
                    "INSERT INTO legacy_entries(section, position, payload) VALUES (?1, ?2, ?3)",
                    params![section, position as i64, value.to_string()],
                )?;
            }
        }
    }
    for path in index["workspaces"].as_array().expect("test workspaces") {
        db.execute(
            "INSERT INTO workspaces(canonical_path, display_path, approved) VALUES (?1, ?1, 1)",
            [path.as_str().expect("test workspace path")],
        )?;
    }
    for session in index["sessions"].as_array().expect("test sessions") {
        db.execute(
            "INSERT INTO sessions(agent_profile_id, agent_session_id, workspace_id, metadata)
             VALUES ('legacy-copilot', ?1, (SELECT id FROM workspaces WHERE canonical_path = ?2), ?3)",
            params![session["sessionId"].as_str(), session["cwd"].as_str(), session.to_string()],
        )?;
    }
    for (session, raw) in records {
        let file_name = format!("{:x}.jsonl", Sha256::digest(session.as_bytes()));
        for (line, text) in raw.split_inclusive('\n').enumerate() {
            let parsed = serde_json::from_str::<Value>(text)
                .ok()
                .map(|value| value.to_string());
            db.execute(
                "INSERT INTO legacy_records(file_name, line_number, session_id, raw, parsed_json)
                 VALUES (?1, ?2, (SELECT id FROM sessions WHERE agent_session_id = ?3), ?4, ?5)",
                params![file_name, line as i64 + 1, session, text.as_bytes(), parsed],
            )?;
        }
    }
    Ok(())
}
