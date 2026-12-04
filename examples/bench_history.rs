//! Reproducible backend-only benchmark with disposable, synthetic data.
//! Run with `cargo run --release --example bench_history`. No agent is started.

use acp_local_ide::{engine::SessionEngine, store::Store};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde_json::json;
use std::{ffi::OsString, time::Instant};

const SESSIONS: i64 = 1_000;
const EVENTS_PER_SESSION: i64 = 10;
const SAMPLES: usize = 20;

fn p95(samples: &[f64]) -> f64 {
    let mut values = samples.to_vec();
    values.sort_by(f64::total_cmp);
    values[(values.len() * 95).div_ceil(100) - 1]
}

#[tokio::main]
async fn main() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("project");
    let data = temp.path().join("data");
    std::fs::create_dir(&project)?;
    let store = Store::open(&data)?;
    let workspace = store.add_workspace(&project)?;
    store.upsert_agent("fixture", "test", "not-started")?;
    drop(store);
    let mut db = Connection::open(data.join("acp-local-ide.sqlite3"))?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
    let transaction = db.transaction()?;
    {
        let mut insert_session = transaction.prepare("INSERT INTO sessions(id,agent_profile_id,agent_session_id,workspace_id,metadata) VALUES(?1,'fixture',?2,?3,?4)")?;
        let mut insert_event = transaction
            .prepare("INSERT INTO events(session_id,kind,payload) VALUES(?1,'update',?2)")?;
        for id in 1..=SESSIONS {
            insert_session.execute(params![
                id,
                format!("synthetic-{id}"),
                workspace,
                json!({"title":format!("Synthetic session {id}")}).to_string()
            ])?;
            for sequence in 0..EVENTS_PER_SESSION {
                let text = if id == 1 && sequence == 0 {
                    "検索例"
                } else if id == 1 && sequence == 1 {
                    "外語"
                } else {
                    "これは性能測定のために生成した会話の断片です。"
                };
                let event = json!({"type":"update","bootId":"fixture","seq":sequence,"turn":"turn-1",
                    "data":{"sessionUpdate":"agent_message_chunk","messageId":"message-1",
                        "content":{"type":"text","text":text}}});
                insert_event.execute(params![id, event.to_string()])?;
            }
        }
    }
    transaction.commit()?;
    let sqlite = rusqlite::version().to_owned();
    let journal: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    drop(db);
    let engine = SessionEngine::new(Store::open(&data)?, OsString::from("not-started"), vec![]);
    // One unreported warm-up; all samples below use the same open store.
    engine.history_page(SESSIONS, None, None, 50)?;
    engine
        .search_history("検索例外語", true, true, None, 25)
        .await?;
    let mut page_ms = Vec::new();
    let mut search_ms = Vec::new();
    let mut complete = 0;
    let mut scanned = Vec::new();
    for _ in 0..SAMPLES {
        let start = Instant::now();
        let page = engine.history_page(SESSIONS, None, None, 50)?;
        page_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        ensure!(
            page.records.len() == EVENTS_PER_SESSION as usize,
            "history page lost records"
        );
        let start = Instant::now();
        let found = engine
            .search_history("検索例外語", true, true, None, 25)
            .await?;
        search_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        if !found.partial && found.hits.len() == 1 && found.hits[0].session.id == 1 {
            complete += 1;
        }
        scanned.push(found.scanned_records);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "measurement":"backend history page and worst-position body search; warm cache; no browser, HTTP or agent",
            "generatedAt":chrono::Utc::now().to_rfc3339(), "os":std::env::consts::OS,
            "arch":std::env::consts::ARCH,"sqliteVersion":sqlite,"journalMode":journal,"synchronous":"FULL",
            "sessions":SESSIONS,"eventsPerSession":EVENTS_PER_SESSION,"samples":SAMPLES,"warmups":1,
            "historyPageP95Ms":p95(&page_ms),"bodySearchP95Ms":p95(&search_ms),
            "historyPageSamplesMs":page_ms,"bodySearchSamplesMs":search_ms,
            "completeCorrectSearches":complete,"scannedRecords":scanned,
            "limitations":"Synthetic backend timing only; no Chrome rendering, release packaging, CPU or memory measurement."
        }))?
    );
    engine.shutdown().await?;
    Ok(())
}
