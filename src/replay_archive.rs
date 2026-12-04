//! Ephemeral, bounded copy of one agent's session/load notifications.

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{Arc, Mutex},
};

// The early queue limits JSON payloads to 64 MiB and 8192 notifications.
// The extra MiB accommodates the per-line envelope and manifest.
const MAX_ARCHIVE_BYTES: usize = 65 * 1024 * 1024;
const MAX_ARCHIVE_RECORDS: usize = 8192;
const PAGE_RECORDS: usize = 32;
const PAGE_BYTES: usize = 512 * 1024;
const PAGE_RECORD_BYTES: usize = 256 * 1024;

pub(crate) struct ReplayArchiveWriter {
    writer: BufWriter<File>,
    bytes: usize,
    offsets: Vec<usize>,
}

impl Write for ReplayArchiveWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_ARCHIVE_BYTES.saturating_sub(self.bytes) {
            return Err(std::io::Error::other("agent replay archive limit"));
        }
        let count = self.writer.write(bytes)?;
        self.bytes += count;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

impl ReplayArchiveWriter {
    pub(crate) fn new(directory: &Path, manifest: &Value) -> Result<Self> {
        let file = tempfile::tempfile_in(directory).context("create private replay archive")?;
        let mut result = Self {
            writer: BufWriter::new(file),
            bytes: 0,
            offsets: Vec::new(),
        };
        result.line(manifest)?;
        Ok(result)
    }

    fn line(&mut self, value: &impl Serialize) -> Result<()> {
        serde_json::to_writer(&mut *self, value).context("write agent replay archive")?;
        self.write_all(b"\n").context("finish agent replay line")?;
        Ok(())
    }

    pub(crate) fn push(&mut self, params: &Value) -> Result<()> {
        #[derive(Serialize)]
        struct Line<'a> {
            source: &'static str,
            params: &'a Value,
        }
        ensure!(
            self.offsets.len() < MAX_ARCHIVE_RECORDS,
            "agent replay record limit"
        );
        let start = self.bytes;
        self.line(&Line {
            source: "session/update",
            params,
        })?;
        self.offsets.push(start);
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<Arc<ReplayArchive>> {
        self.flush().context("flush agent replay archive")?;
        let file = self
            .writer
            .into_inner()
            .context("finish agent replay archive")?;
        ensure!(
            file.metadata()?.len() == self.bytes as u64,
            "replay archive size changed"
        );
        self.offsets.push(self.bytes);
        Ok(Arc::new(ReplayArchive {
            file: Mutex::new(file),
            bytes: self.bytes,
            offsets: self.offsets,
        }))
    }
}

pub(crate) struct ReplayArchive {
    file: Mutex<File>,
    bytes: usize,
    // Start offset for each record, followed by one end offset. The manifest
    // precedes the first record and is not rendered as conversation history.
    offsets: Vec<usize>,
}

pub(crate) struct ReplayCaptureIdentity<'a> {
    pub row: i64,
    pub profile: &'a str,
    pub session: &'a str,
    pub epoch: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReplayCaptureStats {
    pub count: usize,
    pub bytes: usize,
    pub digest: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReplayPage {
    pub start: usize,
    pub next: Option<usize>,
    pub total: usize,
    pub entries: Vec<ReplayPageEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReplayPageEntry {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted_bytes: Option<usize>,
}

impl ReplayArchive {
    #[cfg(test)]
    pub(crate) fn lock_for_test(&self) -> std::sync::MutexGuard<'_, File> {
        self.file.lock().unwrap()
    }

    /// Validate and stream an immutable snapshot. Callers may use a first
    /// pass for deduplication and a second within a transaction, comparing
    /// their stats before committing. The callback receives no manifest and
    /// must not log the serialized, potentially sensitive parameters.
    pub(crate) fn visit<F>(
        &self,
        identity: &ReplayCaptureIdentity<'_>,
        mut entry: F,
    ) -> Result<ReplayCaptureStats>
    where
        F: FnMut(usize, &str) -> Result<()>,
    {
        let mut file = self
            .file
            .lock()
            .map_err(|_| anyhow::anyhow!("replay archive unavailable"))?;
        let count = self.offsets.len().saturating_sub(1);
        ensure!(
            count > 0
                && count <= MAX_ARCHIVE_RECORDS
                && self.offsets.last() == Some(&self.bytes)
                && file.metadata()?.len() == self.bytes as u64,
            "invalid replay archive size or record count"
        );
        let manifest_size = *self
            .offsets
            .first()
            .context("replay manifest unavailable")?;
        ensure!(
            manifest_size > 0 && manifest_size <= 8192,
            "invalid replay manifest size"
        );
        file.seek(SeekFrom::Start(0))?;
        let mut manifest_bytes = vec![0_u8; manifest_size];
        file.read_exact(&mut manifest_bytes)?;
        ensure!(
            manifest_bytes.last() == Some(&b'\n'),
            "invalid replay manifest line"
        );
        let manifest: Value = serde_json::from_slice(&manifest_bytes)?;
        ensure!(
            manifest.get("source").and_then(Value::as_str) == Some("manifest")
                && manifest.get("format").and_then(Value::as_str)
                    == Some("acp-local-ide-agent-replay")
                && manifest.get("schemaVersion").and_then(Value::as_u64) == Some(1)
                && manifest.get("rowId").and_then(Value::as_i64) == Some(identity.row)
                && manifest.get("agentProfileId").and_then(Value::as_str) == Some(identity.profile)
                && manifest.get("sessionId").and_then(Value::as_str) == Some(identity.session)
                && manifest.get("epoch").and_then(Value::as_str) == Some(identity.epoch),
            "replay capture identity changed"
        );
        let mut digest = Sha256::new();
        digest.update(b"acp-local-ide-replay-snapshot-v1\0");
        let mut bytes = 0_usize;
        for index in 0..count {
            let begin = self.offsets[index];
            let end = self.offsets[index + 1];
            ensure!(
                begin < end && end <= self.bytes,
                "invalid replay capture index"
            );
            let mut raw = vec![0_u8; end - begin];
            file.read_exact(&mut raw)?;
            ensure!(raw.last() == Some(&b'\n'), "invalid replay capture line");
            let value: Value = serde_json::from_slice(&raw)?;
            ensure!(
                value.get("source").and_then(Value::as_str) == Some("session/update"),
                "invalid replay capture source"
            );
            let params = value
                .get("params")
                .context("replay parameters unavailable")?;
            ensure!(
                params.get("sessionId").and_then(Value::as_str) == Some(identity.session)
                    && params.get("update").is_some_and(Value::is_object),
                "invalid replay capture target"
            );
            let text = serde_json::to_string(params)?;
            bytes = bytes
                .checked_add(text.len())
                .context("replay capture size overflow")?;
            ensure!(bytes <= MAX_ARCHIVE_BYTES, "replay capture size exceeded");
            digest.update((text.len() as u64).to_be_bytes());
            digest.update(text.as_bytes());
            entry(index, &text)?;
        }
        ensure!(
            file.metadata()?.len() == self.bytes as u64,
            "replay archive changed while reading"
        );
        Ok(ReplayCaptureStats {
            count,
            bytes,
            digest: format!("{:x}", digest.finalize()),
        })
    }

    /// Return bounded notifications without merging or mutating either history.
    /// Oversized records remain available through the separate raw export.
    pub(crate) fn page(&self, session: &str, start: usize) -> Result<Option<ReplayPage>> {
        let total = self.offsets.len().saturating_sub(1);
        if start > total {
            return Ok(None);
        }
        let mut file = self
            .file
            .lock()
            .map_err(|_| anyhow::anyhow!("replay archive unavailable"))?;
        ensure!(
            file.metadata()?.len() == self.bytes as u64,
            "agent replay archive changed"
        );
        let mut entries = Vec::new();
        let mut used = 0_usize;
        let mut index = start;
        while index < total && entries.len() < PAGE_RECORDS {
            let begin = self.offsets[index];
            let end = self.offsets[index + 1];
            ensure!(
                begin < end && end <= self.bytes,
                "invalid replay archive index"
            );
            let size = end - begin;
            if size > PAGE_RECORD_BYTES {
                entries.push(ReplayPageEntry {
                    index,
                    params: None,
                    omitted_bytes: Some(size),
                });
                index += 1;
                continue;
            }
            if !entries.is_empty() && used.saturating_add(size) > PAGE_BYTES {
                break;
            }
            let mut raw = vec![0_u8; size];
            file.seek(SeekFrom::Start(begin as u64))?;
            file.read_exact(&mut raw)?;
            ensure!(raw.last() == Some(&b'\n'), "invalid replay archive line");
            let value: Value = serde_json::from_slice(&raw)?;
            ensure!(
                value.get("source").and_then(Value::as_str) == Some("session/update"),
                "invalid replay archive entry"
            );
            let params = value
                .get("params")
                .filter(|params| {
                    params.get("sessionId").and_then(Value::as_str) == Some(session)
                        && params.get("update").is_some_and(Value::is_object)
                })
                .context("invalid replay session update")?
                .clone();
            entries.push(ReplayPageEntry {
                index,
                params: Some(params),
                omitted_bytes: None,
            });
            used += size;
            index += 1;
        }
        Ok(Some(ReplayPage {
            start,
            next: (index < total).then_some(index),
            total,
            entries,
        }))
    }

    /// Compare bounded text and tool projections without returning contents.
    pub(crate) fn feed_text_comparison(
        &self,
        row: i64,
        profile: &str,
        session: &str,
        epoch: &str,
        comparison: &mut crate::replay_text::TextComparator,
    ) -> Result<()> {
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        const MAX_LINES: usize = 8193;
        let mut file = self
            .file
            .lock()
            .map_err(|_| anyhow::anyhow!("replay archive unavailable"))?;
        file.seek(SeekFrom::Start(0))
            .context("rewind agent replay archive")?;
        let mut reader = BufReader::new(&mut *file);
        let mut count = 0_usize;
        let mut total = 0_usize;
        loop {
            let mut line = Vec::new();
            let read = (&mut reader)
                .take((MAX_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            count += 1;
            let Some(next) = total.checked_add(read) else {
                comparison.unavailable();
                return Ok(());
            };
            if count > MAX_LINES || next > MAX_BYTES || line.last() != Some(&b'\n') {
                comparison.unavailable();
                return Ok(());
            }
            total = next;
            let Ok(value) = serde_json::from_slice::<Value>(&line) else {
                comparison.unavailable();
                return Ok(());
            };
            if count == 1 {
                if value.get("source").and_then(Value::as_str) != Some("manifest")
                    || value.get("format").and_then(Value::as_str)
                        != Some("acp-local-ide-agent-replay")
                    || value.get("schemaVersion").and_then(Value::as_u64) != Some(1)
                    || value.get("rowId").and_then(Value::as_i64) != Some(row)
                    || value.get("agentProfileId").and_then(Value::as_str) != Some(profile)
                    || value.get("sessionId").and_then(Value::as_str) != Some(session)
                    || value.get("epoch").and_then(Value::as_str) != Some(epoch)
                {
                    comparison.unavailable();
                    return Ok(());
                }
            } else if value.get("source").and_then(Value::as_str) == Some("session/update") {
                comparison.agent_update(value.get("params").unwrap_or(&Value::Null), session);
            } else {
                comparison.unavailable();
                return Ok(());
            }
        }
        if count == 0 || total != self.bytes {
            comparison.unavailable();
        }
        Ok(())
    }

    /// Intended for spawn_blocking: readers serialize on this anonymous file.
    pub(crate) fn read(&self) -> Result<Vec<u8>> {
        let mut file = self
            .file
            .lock()
            .map_err(|_| anyhow::anyhow!("replay archive unavailable"))?;
        file.seek(SeekFrom::Start(0))
            .context("rewind agent replay archive")?;
        let mut bytes = Vec::with_capacity(self.bytes);
        (&mut *file)
            .take((self.bytes + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() == self.bytes, "agent replay archive changed");
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_archive_is_repeatable_bounded_and_removed_when_dropped() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut writer = ReplayArchiveWriter::new(temp.path(), &json!({"source":"manifest"}))?;
        writer.push(&json!({"sessionId":"one","update":{"value":"日本語"}}))?;
        let archive = writer.finish()?;
        let first = archive.read()?;
        assert_eq!(first, archive.read()?);
        let rows: Vec<Value> = std::str::from_utf8(&first)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(rows[1]["params"]["update"]["value"], "日本語");
        drop(archive);
        assert!(std::fs::read_dir(temp.path())?.next().is_none());
        let mut writer = ReplayArchiveWriter::new(temp.path(), &json!({"source":"manifest"}))?;
        writer.bytes = MAX_ARCHIVE_BYTES - 1;
        assert!(writer.push(&json!({"value":"too long"})).is_err());
        drop(writer);
        assert!(std::fs::read_dir(temp.path())?.next().is_none());
        assert!(
            ReplayArchiveWriter::new(&temp.path().join("missing"), &json!({"source":"manifest"}))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn capture_visits_only_verified_ordered_session_records() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let manifest = json!({"source":"manifest","format":"acp-local-ide-agent-replay","schemaVersion":1,
            "rowId":1,"agentProfileId":"profile","sessionId":"session","epoch":"epoch"});
        let mut writer = ReplayArchiveWriter::new(temp.path(), &manifest)?;
        for text in ["first", "second"] {
            writer.push(&json!({"sessionId":"session","update":{
                "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}))?;
        }
        let archive = writer.finish()?;
        let identity = ReplayCaptureIdentity {
            row: 1,
            profile: "profile",
            session: "session",
            epoch: "epoch",
        };
        let mut entries = Vec::new();
        let original = archive.visit(&identity, |index, params| {
            entries.push((index, serde_json::from_str::<Value>(params)?));
            Ok(())
        })?;
        assert_eq!(original.count, 2);
        assert_eq!(entries[0].0, 0);
        assert_eq!(entries[1].1["update"]["content"]["text"], "second");
        assert_eq!(archive.visit(&identity, |_, _| Ok(()))?, original);
        let wrong = ReplayCaptureIdentity {
            row: 1,
            profile: "profile",
            session: "other",
            epoch: "epoch",
        };
        assert!(archive.visit(&wrong, |_, _| Ok(())).is_err());

        let mut other = ReplayArchiveWriter::new(temp.path(), &manifest)?;
        other.push(&json!({"sessionId":"other","update":{"sessionUpdate":"plan"}}))?;
        assert!(other.finish()?.visit(&identity, |_, _| Ok(())).is_err());
        let file = archive.file.lock().unwrap();
        file.set_len((archive.bytes - 1) as u64)?;
        drop(file);
        assert!(archive.visit(&identity, |_, _| Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn text_comparison_rejects_a_changed_or_truncated_archive() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let manifest = json!({"source":"manifest","format":"acp-local-ide-agent-replay", "schemaVersion":1,
            "rowId":1,"agentProfileId":"p","sessionId":"s","epoch":"e"});
        let mut writer = ReplayArchiveWriter::new(temp.path(), &manifest)?;
        writer.push(
            &json!({"sessionId":"s","update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"text","text":"hello"}}}),
        )?;
        let archive = writer.finish()?;
        let local = json!({"type":"user","data":{"text":"hello"}});
        let mut original = crate::replay_text::TextComparator::default();
        original.local_event(&local);
        archive.feed_text_comparison(1, "p", "s", "e", &mut original)?;
        assert_eq!(original.finish().status, "matches");
        let mut wrong_target = crate::replay_text::TextComparator::default();
        wrong_target.local_event(&local);
        archive.feed_text_comparison(1, "p", "s", "other", &mut wrong_target)?;
        assert_eq!(wrong_target.finish().status, "unavailable");
        let file = archive.file.lock().unwrap();
        file.set_len((archive.bytes - 1) as u64)?;
        drop(file);
        let mut truncated = crate::replay_text::TextComparator::default();
        truncated.local_event(&local);
        archive.feed_text_comparison(1, "p", "s", "e", &mut truncated)?;
        assert_eq!(truncated.finish().status, "unavailable");
        Ok(())
    }

    #[test]
    fn replay_pages_preserve_order_and_omit_oversized_records_without_changing_export() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let mut writer = ReplayArchiveWriter::new(temp.path(), &json!({"source":"manifest"}))?;
        for index in 0..70 {
            let text = if index == 10 {
                "x".repeat(PAGE_RECORD_BYTES)
            } else {
                format!("entry-{index}")
            };
            writer.push(
                &json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":text}}}),
            )?;
        }
        let archive = writer.finish()?;
        let original = archive.read()?;
        let mut cursor = 0;
        let mut seen = Vec::new();
        loop {
            let page = archive.page("s", cursor)?.expect("valid page");
            assert_eq!(page.start, cursor);
            assert_eq!(page.total, 70);
            assert!(page.entries.len() <= PAGE_RECORDS);
            assert!(serde_json::to_vec(&page)?.len() < PAGE_BYTES + 16384);
            for entry in page.entries {
                assert_eq!(entry.index, seen.len());
                if entry.index == 10 {
                    assert!(entry.params.is_none());
                    assert!(entry.omitted_bytes.unwrap() > PAGE_RECORD_BYTES);
                } else {
                    assert_eq!(
                        entry.params.unwrap()["update"]["content"]["text"],
                        format!("entry-{}", entry.index)
                    );
                    assert!(entry.omitted_bytes.is_none());
                }
                seen.push(entry.index);
            }
            match page.next {
                Some(next) => {
                    assert!(next > cursor);
                    cursor = next;
                }
                None => break,
            }
        }
        assert_eq!(seen, (0..70).collect::<Vec<_>>());
        assert!(archive.page("s", 71)?.is_none());
        assert_eq!(archive.page("s", 70)?.unwrap().entries.len(), 0);
        assert_eq!(archive.read()?, original);
        assert!(archive.page("other", 0).is_err());
        archive
            .file
            .lock()
            .unwrap()
            .set_len((archive.bytes - 1) as u64)?;
        assert!(archive.page("s", 0).is_err());
        let mut writer = ReplayArchiveWriter::new(temp.path(), &json!({"source":"manifest"}))?;
        for _ in 0..5 {
            writer.push(
                &json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":"x".repeat(200 * 1024)}}}),
            )?;
        }
        let large = writer.finish()?;
        let first = large.page("s", 0)?.unwrap();
        assert_eq!(first.entries.len(), 2);
        assert_eq!(first.next, Some(2));
        assert!(serde_json::to_vec(&first)?.len() < PAGE_BYTES + 1024);
        assert_eq!(large.page("s", 2)?.unwrap().entries.len(), 2);
        Ok(())
    }
}
