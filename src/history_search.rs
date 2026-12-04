//! Bounded fallback search while a persistent SQLite search index is not yet
//! available. Chunks with the same message identity are joined for matching.

use crate::store::SessionRecord;
use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug)]
pub struct SearchNoProgress;

impl std::fmt::Display for SearchNoProgress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("history search timed out before examining a session")
    }
}

impl std::error::Error for SearchNoProgress {}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchHit {
    pub session: SessionRecord,
    pub matched: &'static str,
    pub snippet: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySearchPage {
    pub hits: Vec<HistorySearchHit>,
    pub next_before: Option<i64>,
    pub partial: bool,
    /// A limit was reached within a session; its remaining body was not
    /// searched. `next_before` continues with older sessions, not that body.
    pub truncated_session: bool,
    pub scanned_records: usize,
}

fn strings(value: &Value, output: &mut String, depth: usize) {
    if depth > 16 || output.len() >= 256 * 1024 {
        return;
    }
    match value {
        Value::String(value) => {
            let remaining = 256 * 1024 - output.len();
            let end = value
                .char_indices()
                .map(|(index, _)| index)
                .take_while(|index| *index <= remaining)
                .last()
                .unwrap_or(0);
            if value.len() <= remaining {
                output.push_str(value);
            } else {
                output.push_str(&value[..end]);
            }
            output.push('\n');
        }
        Value::Array(items) => {
            for item in items {
                strings(item, output, depth + 1);
            }
        }
        Value::Object(items) => {
            for item in items.values() {
                strings(item, output, depth + 1);
            }
        }
        _ => {}
    }
}

pub struct Matcher {
    needle: String,
    following: HashMap<String, String>,
    last_unnamed: Option<String>,
    pub partial: bool,
}

impl Matcher {
    pub fn new(query: &str) -> Result<Self> {
        ensure!(
            !query.trim().is_empty() && query.len() <= 256,
            "invalid history search query"
        );
        Ok(Self {
            needle: query.to_lowercase(),
            following: HashMap::new(),
            last_unnamed: None,
            partial: false,
        })
    }

    pub fn metadata(&self, session: &SessionRecord) -> bool {
        let mut text = String::new();
        strings(&session.metadata, &mut text, 0);
        text.push_str(&session.agent_session_id);
        if let Some(path) = &session.workspace {
            text.push_str(path);
        }
        text.to_lowercase().contains(&self.needle)
    }

    /// Call in reverse event order so adjacent streamed text can span records.
    pub fn record(&mut self, event: &Value) -> Option<String> {
        let data = event.get("data").unwrap_or(event);
        let kind = data.get("sessionUpdate").and_then(Value::as_str);
        let text_chunk = matches!(
            kind,
            Some("agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk")
        ) && data.pointer("/content/type").and_then(Value::as_str) == Some("text");
        if text_chunk {
            if let (Some(turn), Some(text)) = (
                event.get("turn").and_then(Value::as_str),
                data.pointer("/content/text").and_then(Value::as_str),
            ) {
                let message = data.get("messageId").and_then(Value::as_str);
                let key = format!("{turn}:{}:{}", kind.unwrap_or(""), message.unwrap_or(""));
                if key.len() > 1024 {
                    self.partial = true;
                    return None;
                }
                if message.is_none() && self.last_unnamed.as_deref() != Some(&key) {
                    self.following.remove(&key);
                }
                if message.is_none() {
                    self.last_unnamed = Some(key.clone());
                } else {
                    self.last_unnamed = None;
                }
                if self.following.len() >= 256 && !self.following.contains_key(&key) {
                    self.following.clear();
                    self.partial = true;
                }
                let mut combined = text.to_owned();
                if let Some(following) = self.following.get(&key) {
                    combined.push_str(following);
                }
                let matched = combined.to_lowercase().contains(&self.needle);
                let prefix = combined
                    .chars()
                    .take(self.needle.chars().count().saturating_sub(1))
                    .collect();
                self.following.insert(key, prefix);
                return matched.then(|| combined.chars().take(200).collect());
            }
            self.partial = true;
        }
        self.last_unnamed = None;
        let mut content = String::new();
        strings(data, &mut content, 0);
        if content.len() >= 256 * 1024 {
            self.partial = true;
        }
        content
            .to_lowercase()
            .contains(&self.needle)
            .then(|| content.chars().take(200).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn joins_reversed_chunks_with_matching_turn_and_message_only() -> Result<()> {
        let mut matcher = Matcher::new("こんにちは")?;
        let event = |turn, id, text| json!({"turn":turn,"data":{"sessionUpdate":"agent_message_chunk","messageId":id,"content":{"type":"text","text":text}}});
        assert!(matcher.record(&event("turn", "m", "にちは")).is_none());
        assert!(matcher.record(&event("turn", "m", "こん")).is_some());
        let mut matcher = Matcher::new("こんにちは")?;
        assert!(matcher.record(&event("turn", "other", "にちは")).is_none());
        assert!(matcher.record(&event("turn", "m", "こん")).is_none());
        assert!(Matcher::new("").is_err());
        Ok(())
    }
}
