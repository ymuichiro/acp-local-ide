//! Bounded, in-memory support records. Inputs are internal codes and HTTP status numbers.

use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use std::{collections::VecDeque, sync::Mutex};
use uuid::Uuid;

pub(crate) const CAPACITY: usize = 256;
pub(crate) const CORRELATION_HEADER: &str = "x-acp-diagnostic-id";

#[derive(Default)]
pub(crate) struct SupportLog(Mutex<VecDeque<SupportEvent>>);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SupportEvent {
    at: String,
    correlation_id: Uuid,
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SupportHeader {
    format: &'static str,
    schema_version: u8,
    app_version: &'static str,
    os: &'static str,
    arch: &'static str,
    exported_at: String,
}

impl SupportLog {
    pub(crate) fn record(&self, code: &'static str, http_status: Option<u16>) -> Option<Uuid> {
        let mut events = self.0.lock().ok()?;
        let correlation_id = Uuid::new_v4();
        if events.len() == CAPACITY {
            events.pop_front();
        }
        events.push_back(SupportEvent {
            at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            correlation_id,
            code,
            http_status,
        });
        Some(correlation_id)
    }

    pub(crate) fn jsonl(&self) -> anyhow::Result<Vec<u8>> {
        let events = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("support log unavailable"))?
            .clone();
        let mut data = serde_json::to_vec(&SupportHeader {
            format: "acp-local-ide-diagnostics",
            schema_version: 1,
            app_version: env!("CARGO_PKG_VERSION"),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            exported_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        })?;
        data.push(b'\n');
        for event in events {
            serde_json::to_writer(&mut data, &event)?;
            data.push(b'\n');
        }
        Ok(data)
    }
}
