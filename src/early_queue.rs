//! Bounded staging for ACP notifications received before a session opens.
//!
//! Most sessions remain in memory. Larger replays spill into an anonymous
//! temporary file in the private data directory; they are read back in order
//! and are never interpreted as another request to the agent.

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufReader, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy)]
struct Limits {
    memory_count: usize,
    memory_bytes: usize,
    total_count: usize,
    total_bytes: usize,
}

const LIMITS: Limits = Limits {
    memory_count: 512,
    memory_bytes: 16 * 1024 * 1024,
    total_count: 8192,
    total_bytes: 64 * 1024 * 1024,
};

pub(crate) struct EarlyQueue {
    directory: PathBuf,
    memory: Vec<Value>,
    spool: Option<BufWriter<File>>,
    count: usize,
    bytes: usize,
    limits: Limits,
}

impl EarlyQueue {
    pub(crate) fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
            memory: Vec::new(),
            spool: None,
            count: 0,
            bytes: 0,
            limits: LIMITS,
        }
    }

    pub(crate) fn push(&mut self, value: Value) -> Result<()> {
        struct Counter {
            count: usize,
            remaining: usize,
        }
        impl Write for Counter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.len() > self.remaining {
                    return Err(std::io::Error::other("early notification limit"));
                }
                self.count += bytes.len();
                self.remaining -= bytes.len();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        ensure!(
            self.count < self.limits.total_count,
            "too many early ACP notifications"
        );
        let mut counter = Counter {
            count: 0,
            remaining: self.limits.total_bytes.saturating_sub(self.bytes),
        };
        serde_json::to_writer(&mut counter, &value)
            .context("early ACP notification bytes exceed limit")?;
        let bytes = self.bytes + counter.count;
        if self.spool.is_none()
            && (self.count >= self.limits.memory_count || bytes > self.limits.memory_bytes)
        {
            // tempfile_in creates an OS-cleaned file rather than leaving a
            // named replay file after normal exit or a process crash.
            let file = tempfile::tempfile_in(&self.directory)
                .context("create private early-notification spool")?;
            let mut spool = BufWriter::new(file);
            for item in self.memory.drain(..) {
                Self::write_value(&mut spool, &item)?;
            }
            self.spool = Some(spool);
        }
        if let Some(spool) = &mut self.spool {
            Self::write_value(spool, &value)?;
        } else {
            self.memory.push(value);
        }
        self.count += 1;
        self.bytes = bytes;
        Ok(())
    }

    fn write_value(writer: &mut BufWriter<File>, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut *writer, value).context("write early ACP notification")?;
        writer
            .write_all(b"\n")
            .context("finish early ACP notification")?;
        Ok(())
    }

    pub(crate) fn for_each(mut self, mut apply: impl FnMut(Value) -> Result<()>) -> Result<()> {
        if let Some(mut spool) = self.spool.take() {
            spool.flush().context("flush early ACP notifications")?;
            let mut file = spool
                .into_inner()
                .context("finish early ACP notification spool")?;
            file.seek(SeekFrom::Start(0))
                .context("rewind early ACP notifications")?;
            let mut values =
                serde_json::Deserializer::from_reader(BufReader::new(file)).into_iter::<Value>();
            for _ in 0..self.count {
                let value = values
                    .next()
                    .context("incomplete early ACP notifications")?
                    .context("read early ACP notification")?;
                apply(value)?;
            }
            ensure!(
                values.next().is_none(),
                "unexpected extra early ACP notifications"
            );
        } else {
            ensure!(
                self.memory.len() == self.count,
                "incomplete early ACP notifications"
            );
            for value in self.memory {
                apply(value)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spills_in_order_and_keeps_explicit_count_and_byte_limits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut queue = EarlyQueue::new(temp.path());
        queue.limits = Limits {
            memory_count: 2,
            memory_bytes: 1024,
            total_count: 4,
            total_bytes: 1024,
        };
        queue.push(json!({"n": 1}))?;
        queue.push(json!({"n": 2}))?;
        assert!(queue.spool.is_none());
        queue.push(json!({"n": 3}))?;
        assert!(queue.spool.is_some());
        queue.push(json!({"n": 4}))?;
        assert!(queue.push(json!({"n": 5})).is_err());
        let mut seen = Vec::new();
        queue.for_each(|value| {
            seen.push(value["n"].as_i64().unwrap());
            Ok(())
        })?;
        assert_eq!(seen, [1, 2, 3, 4]);
        assert!(std::fs::read_dir(temp.path())?.next().is_none());

        let mut queue = EarlyQueue::new(temp.path());
        queue.limits = Limits {
            memory_count: 2,
            memory_bytes: 1,
            total_count: 10,
            total_bytes: 16,
        };
        queue.push(json!("first"))?;
        assert!(queue.spool.is_some());
        assert!(queue.push(json!("1234567890")).is_err());
        let mut seen = Vec::new();
        queue.for_each(|value| {
            seen.push(value);
            Ok(())
        })?;
        assert_eq!(seen, [json!("first")]);
        assert!(std::fs::read_dir(temp.path())?.next().is_none());
        let mut cancelled = EarlyQueue::new(temp.path());
        cancelled.limits.memory_count = 0;
        cancelled.push(json!("interrupted"))?;
        drop(cancelled);
        assert!(std::fs::read_dir(temp.path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn spool_creation_failure_does_not_apply_a_partial_replay() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut queue = EarlyQueue::new(&temp.path().join("missing"));
        queue.limits.memory_count = 1;
        queue.push(json!(1))?;
        assert!(queue.push(json!(2)).is_err());
        assert_eq!(queue.count, 1);
        let mut seen = Vec::new();
        queue.for_each(|value| {
            seen.push(value);
            Ok(())
        })?;
        assert_eq!(seen, [json!(1)]);
        Ok(())
    }
}
