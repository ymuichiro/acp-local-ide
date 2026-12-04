//! Bounded workspace search using the same directory-descriptor boundary as the editor.

use crate::files::WorkspaceFiles;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_ENTRIES: usize = 15_000;
const MAX_FILES: usize = 5_000;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_DEPTH: usize = 32;
const MAX_TIME: Duration = Duration::from_secs(5);
const MAX_CURSOR_BYTES: usize = 32 * 1024;
const MAX_CURSOR_LINE: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Name,
    Content,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub path: String,
    pub line: Option<usize>,
    pub snippet: Option<String>,
    pub file_version: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPage {
    pub results: Vec<SearchResult>,
    pub next_after: Option<String>,
    pub examined_files: usize,
    pub skipped_files: usize,
    pub incomplete: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContentCursor {
    version: u8,
    path: String,
    // None means that this file has been completely inspected.
    line: Option<usize>,
    file_version: Option<String>,
    query_hash: String,
}

#[derive(Debug)]
pub(crate) struct SearchCursorChanged;

impl std::fmt::Display for SearchCursorChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a file changed since the previous search page")
    }
}
impl std::error::Error for SearchCursorChanged {}

fn valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.contains(['\\', '\0'])
        && !path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn content_cursor(value: &str, query_hash: &str) -> Result<ContentCursor> {
    ensure!(
        value.len() <= MAX_CURSOR_BYTES,
        "invalid content search cursor"
    );
    let cursor: ContentCursor = serde_json::from_str(value)?;
    let valid_version = cursor.file_version.as_deref().is_some_and(|value| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    });
    ensure!(
        cursor.version == 1
            && cursor.query_hash == query_hash
            && valid_relative_path(&cursor.path)
            && match cursor.line {
                Some(line) => (1..=MAX_CURSOR_LINE).contains(&line) && valid_version,
                None => cursor.file_version.is_none(),
            },
        "invalid content search cursor"
    );
    Ok(cursor)
}

fn content_next(
    checkpoint: Option<ContentCursor>,
    previous: Option<&ContentCursor>,
) -> Result<Option<String>> {
    if checkpoint.as_ref() == previous {
        return Ok(None);
    }
    checkpoint
        .map(|cursor| serde_json::to_string(&cursor).map_err(Into::into))
        .transpose()
}

fn content_progress(
    previous: Option<ContentCursor>,
    path: &str,
    start_line: usize,
    last_line: usize,
    file_version: &str,
    query_hash: &str,
) -> Option<ContentCursor> {
    if last_line == start_line {
        return previous;
    }
    Some(ContentCursor {
        version: 1,
        path: path.into(),
        line: Some(last_line),
        file_version: Some(file_version.into()),
        query_hash: query_hash.into(),
    })
}

#[allow(clippy::too_many_arguments)]
fn search_content(
    workspace: &WorkspaceFiles,
    candidates: Vec<String>,
    needle: &str,
    query_hash: &str,
    after: Option<&ContentCursor>,
    limit: usize,
    cancelled: &AtomicBool,
    started: Instant,
    mut incomplete: bool,
    mut skipped: usize,
) -> Result<SearchPage> {
    if let Some(cursor) = after.filter(|cursor| cursor.line.is_some())
        && candidates.binary_search(&cursor.path).is_err()
    {
        if incomplete {
            return Ok(SearchPage {
                results: Vec::new(),
                next_after: None,
                examined_files: 0,
                skipped_files: skipped,
                incomplete: true,
            });
        }
        return Err(SearchCursorChanged.into());
    }
    let mut results = Vec::new();
    let mut examined_files = 0;
    let mut bytes = 0;
    let mut checkpoint = after.cloned();
    for path in candidates.into_iter().filter(|path| {
        after.is_none_or(|cursor| {
            path.as_str() > cursor.path.as_str() || (path == &cursor.path && cursor.line.is_some())
        })
    }) {
        if bytes >= MAX_BYTES || stopped(cancelled, started) {
            incomplete = true;
            return Ok(SearchPage {
                results,
                next_after: content_next(checkpoint, after)?,
                examined_files,
                skipped_files: skipped,
                incomplete,
            });
        }
        examined_files += 1;
        let resumed = after.filter(|cursor| cursor.path == path && cursor.line.is_some());
        let file = match workspace.read_text(Path::new(&path)) {
            Ok(file) => file,
            Err(_) if resumed.is_some() => return Err(SearchCursorChanged.into()),
            Err(_) => {
                skipped += 1;
                checkpoint = Some(ContentCursor {
                    version: 1,
                    path,
                    line: None,
                    file_version: None,
                    query_hash: query_hash.into(),
                });
                continue;
            }
        };
        let offset = if let Some(cursor) = resumed {
            if cursor.file_version.as_deref() != Some(&file.version) {
                return Err(SearchCursorChanged.into());
            }
            let line = cursor.line.expect("resumed cursor has a line");
            ensure!(
                line <= file.text.lines().count(),
                "invalid content search cursor"
            );
            line
        } else {
            0
        };
        bytes += file.bytes;
        let mut last_line = offset;
        for (index, line) in file.text.lines().enumerate().skip(offset) {
            if index % 128 == 0 && stopped(cancelled, started) {
                incomplete = true;
                return Ok(SearchPage {
                    results,
                    next_after: content_next(
                        content_progress(
                            checkpoint,
                            &path,
                            offset,
                            last_line,
                            &file.version,
                            query_hash,
                        ),
                        after,
                    )?,
                    examined_files,
                    skipped_files: skipped,
                    incomplete,
                });
            }
            let matches = line.to_lowercase().contains(needle);
            if matches && results.len() == limit {
                return Ok(SearchPage {
                    results,
                    next_after: content_next(
                        content_progress(
                            checkpoint,
                            &path,
                            offset,
                            last_line,
                            &file.version,
                            query_hash,
                        ),
                        after,
                    )?,
                    examined_files,
                    skipped_files: skipped,
                    incomplete,
                });
            }
            last_line = index + 1;
            if matches {
                results.push(SearchResult {
                    path: path.clone(),
                    line: Some(index + 1),
                    snippet: Some(line.chars().take(300).collect()),
                    file_version: Some(file.version.clone()),
                });
            }
        }
        checkpoint = Some(ContentCursor {
            version: 1,
            path,
            line: None,
            file_version: None,
            query_hash: query_hash.into(),
        });
    }
    Ok(SearchPage {
        results,
        next_after: None,
        examined_files,
        skipped_files: skipped,
        incomplete,
    })
}

fn excluded(name: &str) -> bool {
    let name = name.to_lowercase();
    name.starts_with('.')
        || matches!(
            name.as_str(),
            "node_modules"
                | "target"
                | "dist"
                | "build"
                | "vendor"
                | "coverage"
                | "__pycache__"
                | "venv"
                | "id_rsa"
                | "id_ed25519"
                | "credentials"
                | "credentials.json"
                | "secrets"
                | "secrets.json"
        )
        || [".pem", ".key", ".p12", ".pfx", ".kdbx"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn stopped(cancelled: &AtomicBool, started: Instant) -> bool {
    cancelled.load(Ordering::Relaxed) || started.elapsed() >= MAX_TIME
}

/// Results are paginated by a relative-path cursor. Limits are explicit: a
/// page's `incomplete` flag means that the full tree could not be inspected.
pub fn search(
    workspace: &WorkspaceFiles,
    query: &str,
    mode: SearchMode,
    after: Option<&str>,
    limit: usize,
    cancelled: &AtomicBool,
) -> Result<SearchPage> {
    ensure!(
        !query.trim().is_empty() && query.len() <= 256,
        "invalid search query"
    );
    ensure!((1..=100).contains(&limit), "invalid search page size");
    let query_hash = format!("{:x}", Sha256::digest(query.as_bytes()));
    let content_after = match mode {
        SearchMode::Content => after
            .map(|value| content_cursor(value, &query_hash))
            .transpose()?,
        SearchMode::Name => {
            ensure!(
                after.is_none_or(valid_relative_path),
                "invalid search cursor"
            );
            None
        }
    };
    let started = Instant::now();
    let mut candidates = Vec::new();
    let mut pending = vec![(String::new(), 0usize)];
    let mut incomplete = false;
    let mut skipped = 0;
    let mut entries = 0;
    'walk: while let Some((directory, depth)) = pending.pop() {
        let mut cursor: Option<String> = None;
        loop {
            if stopped(cancelled, started) {
                incomplete = true;
                break 'walk;
            }
            let page = match workspace.list(Path::new(&directory), cursor.as_deref(), 200) {
                Ok(page) => page,
                Err(_) => {
                    incomplete = true;
                    skipped += 1;
                    break;
                }
            };
            if cursor.is_none() && page.unsupported_names > 0 {
                incomplete = true;
                skipped += page.unsupported_names;
            }
            for entry in page.entries {
                entries += 1;
                if entries > MAX_ENTRIES {
                    incomplete = true;
                    break 'walk;
                }
                if excluded(&entry.name) {
                    continue;
                }
                let path = if directory.is_empty() {
                    entry.name
                } else {
                    format!("{directory}/{}", entry.name)
                };
                if !valid_relative_path(&path) {
                    incomplete = true;
                    skipped += 1;
                    continue;
                }
                match entry.kind {
                    "directory" if depth < MAX_DEPTH => pending.push((path, depth + 1)),
                    "directory" => {
                        incomplete = true;
                        skipped += 1;
                    }
                    "file" => {
                        if candidates.len() == MAX_FILES {
                            incomplete = true;
                            break 'walk;
                        }
                        candidates.push(path);
                    }
                    _ => {
                        skipped += 1;
                    }
                }
            }
            cursor = page.next_after;
            if cursor.is_none() {
                break;
            }
        }
    }
    candidates.sort_unstable();
    let needle = query.to_lowercase();
    if mode == SearchMode::Content {
        return search_content(
            workspace,
            candidates,
            &needle,
            &query_hash,
            content_after.as_ref(),
            limit,
            cancelled,
            started,
            incomplete,
            skipped,
        );
    }
    let mut results = Vec::new();
    let mut examined_files = 0;
    let mut last = None;
    let mut remaining = false;
    for path in candidates
        .into_iter()
        .filter(|path| after.is_none_or(|after| path.as_str() > after))
    {
        if results.len() == limit || stopped(cancelled, started) {
            remaining = true;
            if stopped(cancelled, started) {
                incomplete = true;
            }
            break;
        }
        examined_files += 1;
        last = Some(path.clone());
        match mode {
            SearchMode::Name if path.to_lowercase().contains(&needle) => {
                results.push(SearchResult {
                    path,
                    line: None,
                    snippet: None,
                    file_version: None,
                })
            }
            SearchMode::Name => {}
            SearchMode::Content => unreachable!("content search returned above"),
        }
    }
    Ok(SearchPage {
        results,
        next_after: if remaining { last } else { None },
        examined_files,
        skipped_files: skipped,
        incomplete,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn searches_with_paging_and_skips_hidden_generated_and_links() -> Result<()> {
        let temp = tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        for name in ["node_modules", ".hidden", "src"] {
            std::fs::create_dir(root.join(name))?;
        }
        std::fs::write(root.join("node_modules/secret.txt"), "needle")?;
        std::fs::write(root.join(".hidden/secret.txt"), "needle")?;
        std::fs::write(root.join("credentials.json"), "needle")?;
        std::fs::write(root.join("src/a.txt"), "line one\nNeedle here\n")?;
        std::fs::write(root.join("src/b.txt"), "needle again\n")?;
        std::fs::write(root.join("src/binary.txt"), b"needle\0binary")?;
        symlink(root.join("src/a.txt"), root.join("src/link.txt"))?;
        let ws = WorkspaceFiles::open(&root)?;
        let cancelled = AtomicBool::new(false);
        let first = search(&ws, "needle", SearchMode::Content, None, 1, &cancelled)?;
        assert_eq!(first.results.len(), 1);
        assert_eq!(first.results[0].path, "src/a.txt");
        assert_eq!(first.results[0].line, Some(2));
        let second = search(
            &ws,
            "needle",
            SearchMode::Content,
            first.next_after.as_deref(),
            1,
            &cancelled,
        )?;
        assert_eq!(second.results.len(), 1);
        assert_eq!(second.results[0].path, "src/b.txt");
        let names = search(&ws, "secret", SearchMode::Name, None, 100, &cancelled)?;
        assert!(names.results.is_empty());
        Ok(())
    }

    #[test]
    fn content_search_pages_all_matching_lines_in_the_same_file() -> Result<()> {
        let temp = tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        std::fs::write(
            root.join("a.txt"),
            "needle one\nother\nNeedle two\nneedle three\n",
        )?;
        std::fs::write(root.join("b.txt"), "needle four\nother\nneedle five\n")?;
        let ws = WorkspaceFiles::open(&root)?;
        let cancelled = AtomicBool::new(false);
        let mut after = None;
        let mut hits = Vec::new();
        for _ in 0..4 {
            let page = search(
                &ws,
                "needle",
                SearchMode::Content,
                after.as_deref(),
                2,
                &cancelled,
            )?;
            assert!(page.results.iter().all(|result| {
                result
                    .file_version
                    .as_deref()
                    .is_some_and(|version| version.len() == 64)
            }));
            hits.extend(
                page.results
                    .into_iter()
                    .map(|result| (result.path, result.line)),
            );
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(
            hits,
            vec![
                ("a.txt".into(), Some(1)),
                ("a.txt".into(), Some(3)),
                ("a.txt".into(), Some(4)),
                ("b.txt".into(), Some(1)),
                ("b.txt".into(), Some(3)),
            ]
        );
        assert!(after.is_none());
        Ok(())
    }

    #[test]
    fn content_search_cursor_rejects_changed_file_or_query() -> Result<()> {
        let temp = tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        std::fs::write(root.join("a.txt"), "needle one\nneedle two\n")?;
        let ws = WorkspaceFiles::open(&root)?;
        let cancelled = AtomicBool::new(false);
        let page = search(&ws, "needle", SearchMode::Content, None, 1, &cancelled)?;
        let cursor = page.next_after.expect("matching lines need a second page");
        assert!(
            search(
                &ws,
                "other",
                SearchMode::Content,
                Some(&cursor),
                1,
                &cancelled
            )
            .is_err()
        );
        std::fs::write(root.join("a.txt"), "new first line\nneedle two\n")?;
        let changed = search(
            &ws,
            "needle",
            SearchMode::Content,
            Some(&cursor),
            1,
            &cancelled,
        )
        .unwrap_err();
        assert!(changed.downcast_ref::<SearchCursorChanged>().is_some());
        std::fs::remove_file(root.join("a.txt"))?;
        let missing = search(
            &ws,
            "needle",
            SearchMode::Content,
            Some(&cursor),
            1,
            &cancelled,
        )
        .unwrap_err();
        assert!(missing.downcast_ref::<SearchCursorChanged>().is_some());
        Ok(())
    }

    #[test]
    fn content_search_rejects_malformed_or_escaping_cursors() -> Result<()> {
        let temp = tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        std::fs::write(root.join("a.txt"), "needle one\nneedle two\n")?;
        let ws = WorkspaceFiles::open(&root)?;
        let cancelled = AtomicBool::new(false);
        let first = search(&ws, "needle", SearchMode::Content, None, 1, &cancelled)?;
        let original: serde_json::Value =
            serde_json::from_str(first.next_after.as_deref().unwrap())?;
        for (key, value) in [
            ("path", serde_json::json!("../outside")),
            ("line", serde_json::json!(0)),
            ("fileVersion", serde_json::json!("not-a-digest")),
            ("version", serde_json::json!(2)),
            ("queryHash", serde_json::json!("other")),
        ] {
            let mut modified = original.clone();
            modified[key] = value;
            assert!(
                search(
                    &ws,
                    "needle",
                    SearchMode::Content,
                    Some(&modified.to_string()),
                    1,
                    &cancelled
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_input_and_reports_cancelled_scans() -> Result<()> {
        let temp = tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let ws = WorkspaceFiles::open(&root)?;
        let cancelled = AtomicBool::new(false);
        assert!(search(&ws, "", SearchMode::Name, None, 1, &cancelled).is_err());
        assert!(
            search(
                &ws,
                "x",
                SearchMode::Name,
                Some("../outside"),
                1,
                &cancelled
            )
            .is_err()
        );
        cancelled.store(true, Ordering::Relaxed);
        assert!(search(&ws, "x", SearchMode::Name, None, 1, &cancelled)?.incomplete);
        Ok(())
    }
}
