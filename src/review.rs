//! Read-only Git review. Worktree text is compared to the index without
//! running conversion filters; this is explicitly labeled as raw comparison.

use crate::files::{FileState, WorkspaceFiles};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Component, Path};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const MAX_STDOUT: usize = 4 * 1024 * 1024;
const MAX_STDERR: usize = 64 * 1024;
const MAX_FILES: usize = 1000;
const MAX_WORKTREE_FILES: usize = 2000;
const MAX_WORKTREE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Working,
    Staged,
    Branch,
    Untracked,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub available: bool,
    pub is_git: bool,
    pub scope: Scope,
    pub reason: Option<&'static str>,
    pub notice: Option<&'static str>,
    pub base_commit: Option<String>,
    pub head_commit: Option<String>,
    pub files: Vec<ChangedFile>,
    pub text: Option<String>,
    pub incomplete: bool,
}

async fn bounded(reader: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut output)
        .await?;
    ensure!(
        output.len() <= limit,
        "Git output exceeded the review limit"
    );
    Ok(output)
}

async fn git(workspace: &WorkspaceFiles, args: &[String]) -> Result<(bool, Vec<u8>, Vec<u8>)> {
    let cwd = workspace.verified_root_path()?;
    let git =
        crate::native_process::resolve_for_workspace(std::ffi::OsStr::new("git"), &[], &[], cwd)?;
    let mut command = Command::new(git);
    command
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
            "-c",
            if cfg!(windows) {
                "core.attributesFile=NUL"
            } else {
                "core.attributesFile=/dev/null"
            },
            "-c",
            "submodule.recurse=false",
            "-c",
            "protocol.allow=never",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    let directory_fd = workspace.raw_directory_fd();
    // SAFETY: the descriptor remains owned by `workspace` through spawn.
    // `fchdir` is async-signal-safe and runs in the child before exec; the
    // close-on-exec descriptor is not inherited by Git itself.
    #[cfg(unix)]
    unsafe {
        command.pre_exec(move || {
            if libc::fchdir(directory_fd) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    command.current_dir(cwd);
    for (key, _) in std::env::vars_os() {
        if crate::native_process::env_name_matches(&key, "GIT_", true).unwrap_or(true)
            || crate::provider::is_node_loader_environment(&key)
        {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_PAGER", "cat")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("LC_ALL", "C");
    #[cfg(unix)]
    command.env(
        "PATH",
        crate::native_process::unix_path_for_workspace(&[], &[], cwd)?,
    );
    let mut child = command.spawn().context("Git is unavailable")?;
    let stdout = child.stdout.take().context("Git stdout unavailable")?;
    let stderr = child.stderr.take().context("Git stderr unavailable")?;
    let operation = async {
        let (out, err, status) = tokio::try_join!(
            bounded(stdout, MAX_STDOUT),
            bounded(stderr, MAX_STDERR),
            async { Ok::<_, anyhow::Error>(child.wait().await?) }
        )?;
        Ok::<_, anyhow::Error>((status.success(), out, err))
    };
    tokio::time::timeout(Duration::from_secs(8), operation)
        .await
        .context("Git review timed out")?
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

async fn commit(workspace: &WorkspaceFiles, reference: &str) -> Result<String> {
    ensure!(
        !reference.is_empty()
            && reference.len() <= 256
            && !reference.bytes().any(|b| b <= b' ' || b == 127),
        "invalid Git ref"
    );
    let args = vec![
        "rev-parse".into(),
        "--verify".into(),
        "--end-of-options".into(),
        format!("{reference}^{{commit}}"),
    ];
    let (ok, stdout, _) = git(workspace, &args).await?;
    ensure!(ok, "Git commit is unavailable");
    let sha = std::str::from_utf8(&stdout)?.trim();
    ensure!(
        (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid Git commit"
    );
    Ok(sha.to_owned())
}

fn parse_changes(bytes: &[u8]) -> (Vec<ChangedFile>, bool) {
    let mut fields = bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let mut files = Vec::new();
    let mut incomplete = false;
    while let Some(status) = fields.next() {
        let Some(first) = fields.next() else {
            incomplete = true;
            break;
        };
        let old = matches!(status.first(), Some(b'R' | b'C'));
        let new = if old {
            match fields.next() {
                Some(new) => new,
                None => {
                    incomplete = true;
                    break;
                }
            }
        } else {
            first
        };
        let (Ok(path), Ok(old_path)) = (std::str::from_utf8(new), std::str::from_utf8(first))
        else {
            incomplete = true;
            continue;
        };
        if !valid_path(path) || (old && !valid_path(old_path)) {
            incomplete = true;
            continue;
        }
        if files.len() == MAX_FILES {
            incomplete = true;
            break;
        }
        let kind = match status.first() {
            Some(b'A') => "added",
            Some(b'M') => "modified",
            Some(b'D') => "deleted",
            Some(b'R') => "renamed",
            Some(b'C') => "copied",
            Some(b'U') => "conflict",
            Some(b'T') => "type_changed",
            _ => "unknown",
        };
        files.push(ChangedFile {
            path: path.into(),
            old_path: old.then(|| old_path.into()),
            kind,
        });
    }
    (files, incomplete)
}

struct IndexEntry {
    path: String,
    object: String,
    mode: String,
    stage: u8,
}

fn parse_index(bytes: &[u8], object_length: usize) -> (Vec<IndexEntry>, bool) {
    let mut entries = Vec::new();
    let mut incomplete = false;
    for field in bytes.split(|b| *b == 0).filter(|field| !field.is_empty()) {
        let Ok(field) = std::str::from_utf8(field) else {
            incomplete = true;
            continue;
        };
        let Some((metadata, path)) = field.split_once('\t') else {
            incomplete = true;
            continue;
        };
        let mut parts = metadata.split_whitespace();
        let (Some(mode), Some(object), Some(stage)) = (parts.next(), parts.next(), parts.next())
        else {
            incomplete = true;
            continue;
        };
        let Ok(stage) = stage.parse::<u8>() else {
            incomplete = true;
            continue;
        };
        if !valid_path(path)
            || object.len() != object_length
            || !object.bytes().all(|b| b.is_ascii_hexdigit())
            || parts.next().is_some()
            || stage > 3
        {
            incomplete = true;
            continue;
        }
        if entries.len() == MAX_WORKTREE_FILES {
            incomplete = true;
            break;
        }
        entries.push(IndexEntry {
            path: path.into(),
            object: object.into(),
            mode: mode.into(),
            stage,
        });
    }
    (entries, incomplete)
}

fn blob_id(content: &[u8], object_length: usize) -> String {
    let header = format!("blob {}\0", content.len());
    if object_length == 40 {
        let mut digest = Sha1::new();
        digest.update(header.as_bytes());
        digest.update(content);
        format!("{:x}", digest.finalize())
    } else {
        let mut digest = Sha256::new();
        digest.update(header.as_bytes());
        digest.update(content);
        format!("{:x}", digest.finalize())
    }
}

async fn working_review(
    workspace: &WorkspaceFiles,
    result: &mut Review,
    requested_path: Option<&str>,
) -> Result<()> {
    result.notice = Some(
        "作業ファイルを Git のインデックスと未加工の内容で比較します。改行変換やフィルターは実行しないため、Git の差分と異なる場合があります。バイナリ、リンク、大きいファイルなどは省略します。",
    );
    let args = vec!["rev-parse".into(), "--show-object-format".into()];
    let (ok, format, _) = git(workspace, &args).await?;
    ensure!(ok, "Git object format unavailable");
    let object_length = match std::str::from_utf8(&format)?.trim() {
        "sha1" => 40,
        "sha256" => 64,
        _ => bail!("unsupported Git object format"),
    };
    let args = vec![
        "ls-files".into(),
        "--stage".into(),
        "-z".into(),
        "--".into(),
        requested_path.unwrap_or(".").into(),
    ];
    let (ok, raw, _) = git(workspace, &args).await?;
    ensure!(ok, "Git index could not be read");
    let (entries, incomplete) = parse_index(&raw, object_length);
    result.incomplete = incomplete;
    let mut seen_conflicts = HashSet::new();
    let mut total_bytes = 0usize;
    let started = std::time::Instant::now();
    for entry in entries {
        if started.elapsed() > Duration::from_secs(5)
            || total_bytes >= MAX_WORKTREE_BYTES
            || result.files.len() >= MAX_FILES
        {
            result.incomplete = true;
            break;
        }
        if entry.stage != 0 {
            if seen_conflicts.insert(entry.path.clone()) {
                result.files.push(ChangedFile {
                    path: entry.path,
                    old_path: None,
                    kind: "conflict",
                });
            }
            continue;
        }
        if !matches!(entry.mode.as_str(), "100644" | "100755")
            || entry.object.bytes().all(|b| b == b'0')
        {
            result.incomplete = true;
            continue;
        }
        let state = match workspace.file_state(Path::new(&entry.path)) {
            Ok(state) => state,
            Err(_) => {
                result.incomplete = true;
                continue;
            }
        };
        let current = match state {
            FileState::Missing => None,
            FileState::Unsupported => {
                result.incomplete = true;
                continue;
            }
            FileState::Regular => match workspace.read_text(Path::new(&entry.path)) {
                Ok(file) => {
                    total_bytes += file.bytes;
                    Some(file)
                }
                Err(_) => {
                    result.incomplete = true;
                    continue;
                }
            },
        };
        let changed = current.as_ref().is_none_or(|file| {
            blob_id(file.text.as_bytes(), object_length) != entry.object
                || file.executable != (entry.mode == "100755")
        });
        if !changed && requested_path.is_none() {
            continue;
        }
        if let Some(requested_path) = requested_path {
            ensure!(entry.path == requested_path, "Git path mismatch");
            let args = vec!["cat-file".into(), "blob".into(), entry.object];
            let (ok, original, _) = git(workspace, &args).await?;
            ensure!(
                ok && original.len() <= 1024 * 1024 && !original.contains(&0),
                "indexed file is not supported text"
            );
            let original = String::from_utf8(original).context("indexed file is not UTF-8")?;
            let current_text = current.map(|file| file.text).unwrap_or_default();
            let name = entry.path;
            let diff = tokio::task::spawn_blocking(move || {
                let mut config = similar::TextDiff::configure();
                config.timeout(Duration::from_millis(250));
                let diff = config.diff_lines(&original, &current_text);
                let patch = diff
                    .unified_diff()
                    .context_radius(3)
                    .header(&format!("index/{name}"), &format!("working/{name}"))
                    .to_string();
                if patch.is_empty() {
                    "内容は同じです。権限のみが変わった可能性があります。".to_owned()
                } else {
                    patch
                }
            })
            .await?;
            result.text = Some(diff);
            return Ok(());
        }
        result.files.push(ChangedFile {
            path: entry.path,
            old_path: None,
            kind: if current.is_none() {
                "deleted"
            } else {
                "modified"
            },
        });
    }
    if requested_path.is_some() && result.text.is_none() {
        result.reason = Some(
            "このファイルの未ステージ内容は表示できません。競合、サイズ、種類、アクセス権を確認してください。",
        );
    }
    Ok(())
}

pub async fn review(
    workspace: &WorkspaceFiles,
    scope: Scope,
    base: Option<&str>,
    path: Option<&str>,
    old_path: Option<&str>,
    expected_head: Option<&str>,
) -> Result<Review> {
    if let Some(path) = path {
        ensure!(valid_path(path), "invalid Git path");
    }
    if let Some(old_path) = old_path {
        ensure!(
            path.is_some() && valid_path(old_path),
            "invalid old Git path"
        );
    }
    let mut result = Review {
        available: true,
        is_git: false,
        scope,
        reason: None,
        notice: None,
        base_commit: None,
        head_commit: None,
        files: vec![],
        text: None,
        incomplete: false,
    };
    let args = vec!["rev-parse".into(), "--is-inside-work-tree".into()];
    let (ok, _, err) = match git(workspace, &args).await {
        Ok(value) => value,
        Err(error)
            if error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            result.available = false;
            result.reason = Some("Git が見つかりません。");
            return Ok(result);
        }
        Err(error) => return Err(error),
    };
    if !ok {
        if String::from_utf8_lossy(&err).contains("not a git repository") {
            result.reason = Some("Git リポジトリではありません。");
            return Ok(result);
        }
        bail!("Git repository could not be verified");
    }
    result.is_git = true;
    if matches!(scope, Scope::Working) {
        working_review(workspace, &mut result, path).await?;
        return Ok(result);
    }
    if matches!(scope, Scope::Untracked) {
        let args = vec![
            "ls-files".into(),
            "--others".into(),
            "--exclude-standard".into(),
            "-z".into(),
            "--".into(),
            ".".into(),
        ];
        let (ok, stdout, _) = git(workspace, &args).await?;
        ensure!(ok, "untracked files could not be listed");
        for field in stdout
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty())
        {
            let Ok(name) = std::str::from_utf8(field) else {
                result.incomplete = true;
                continue;
            };
            if !valid_path(name) {
                result.incomplete = true;
                continue;
            }
            if result.files.len() == MAX_FILES {
                result.incomplete = true;
                break;
            }
            result.files.push(ChangedFile {
                path: name.into(),
                old_path: None,
                kind: "untracked",
            });
        }
        if let Some(path) = path {
            ensure!(
                result.files.iter().any(|file| file.path == path),
                "file is not an untracked Git file"
            );
            result.text = Some(workspace.read_text(Path::new(path))?.text);
        }
        return Ok(result);
    }
    let mut args = vec![
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--no-color".into(),
        "--ignore-submodules=all".into(),
        "--relative".into(),
        "--find-renames".into(),
    ];
    if matches!(scope, Scope::Staged) {
        args.push("--cached".into());
    }
    if matches!(scope, Scope::Branch) {
        let base_commit = commit(workspace, base.context("base ref is required")?).await?;
        let head_commit = commit(workspace, "HEAD").await?;
        if let Some(expected) = expected_head {
            ensure!(
                expected == head_commit,
                "HEAD changed since the list was loaded"
            );
        }
        args.push(format!("{base_commit}...{head_commit}"));
        result.base_commit = Some(base_commit);
        result.head_commit = Some(head_commit);
    }
    if path.is_none() {
        args.push("--name-status".into());
        args.push("-z".into());
    }
    args.push("--".into());
    if let Some(old_path) = old_path {
        args.push(old_path.into());
    }
    args.push(path.unwrap_or(".").into());
    let (ok, stdout, _) = git(workspace, &args).await?;
    ensure!(ok, "Git diff failed");
    if path.is_some() {
        result.text = Some(String::from_utf8(stdout).context("diff is not UTF-8")?);
    } else {
        (result.files, result.incomplete) = parse_changes(&stdout);
    }
    Ok(result)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn run(cwd: &Path, args: &[&str]) -> Result<()> {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(cwd)
            .output()?;
        ensure!(
            output.status.success(),
            "Git setup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[tokio::test]
    async fn all_review_scopes_stay_in_workspace_and_do_not_run_filters() -> Result<()> {
        let temp = tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        run(&root, &["init", "-b", "main"])?;
        std::fs::create_dir(root.join("inside"))?;
        std::fs::write(root.join("inside/file.txt"), "original\n")?;
        std::fs::write(root.join("outside.txt"), "outside original\n")?;
        run(&root, &["add", "."])?;
        run(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "-m",
                "base",
            ],
        )?;
        run(&root, &["switch", "-c", "feature"])?;
        std::fs::write(root.join("inside/file.txt"), "branch edit\n")?;
        run(&root, &["add", "."])?;
        run(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "-m",
                "branch",
            ],
        )?;
        std::fs::write(root.join("inside/file.txt"), "staged edit\n")?;
        std::fs::write(root.join("outside.txt"), "outside staged\n")?;
        run(&root, &["add", "."])?;
        std::fs::write(root.join("inside/new.txt"), "new untracked\n")?;
        let marker = root.join("filter-ran");
        let script = root.join("filter.sh");
        std::fs::write(&script, format!("touch '{}'\ncat\n", marker.display()))?;
        std::fs::write(root.join(".gitattributes"), "*.txt filter=evil\n")?;
        run(
            &root,
            &[
                "config",
                "filter.evil.clean",
                &format!("sh {}", script.display()),
            ],
        )?;
        let ws = WorkspaceFiles::open(&root.join("inside"))?;
        let staged = review(&ws, Scope::Staged, None, None, None, None).await?;
        assert!(staged.is_git);
        assert_eq!(staged.files.len(), 1);
        assert_eq!(staged.files[0].path, "file.txt");
        assert_eq!(staged.files[0].kind, "modified");
        let patch = review(&ws, Scope::Staged, None, Some("file.txt"), None, None).await?;
        assert!(patch.text.unwrap().contains("staged edit"));
        let branch = review(&ws, Scope::Branch, Some("main"), None, None, None).await?;
        assert_eq!(branch.files.len(), 1);
        let patch = review(
            &ws,
            Scope::Branch,
            branch.base_commit.as_deref(),
            Some("file.txt"),
            None,
            branch.head_commit.as_deref(),
        )
        .await?;
        assert!(patch.text.unwrap().contains("branch edit"));
        assert!(
            review(
                &ws,
                Scope::Branch,
                Some("main"),
                Some("file.txt"),
                None,
                Some("wrong")
            )
            .await
            .is_err()
        );
        let untracked = review(&ws, Scope::Untracked, None, None, None, None).await?;
        assert_eq!(untracked.files.len(), 1);
        assert_eq!(untracked.files[0].path, "new.txt");
        let content = review(&ws, Scope::Untracked, None, Some("new.txt"), None, None).await?;
        assert_eq!(content.text.as_deref(), Some("new untracked\n"));
        std::fs::write(root.join("inside/file.txt"), "working edit\n")?;
        let working = review(&ws, Scope::Working, None, None, None, None).await?;
        assert_eq!(working.files.len(), 1);
        assert_eq!(working.files[0].path, "file.txt");
        assert_eq!(working.files[0].kind, "modified");
        assert!(working.notice.is_some());
        let patch = review(&ws, Scope::Working, None, Some("file.txt"), None, None).await?;
        let patch = patch.text.unwrap();
        assert!(patch.contains("-staged edit"));
        assert!(patch.contains("+working edit"));
        assert!(
            review(&ws, Scope::Staged, None, Some("../outside.txt"), None, None)
                .await
                .is_err()
        );
        assert!(
            !marker.exists(),
            "Git unexpectedly ran the configured clean filter"
        );
        Ok(())
    }

    #[tokio::test]
    async fn non_repository_and_raw_working_comparison_are_explicit() -> Result<()> {
        let temp = tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let ws = WorkspaceFiles::open(&root)?;
        let no_git = review(&ws, Scope::Staged, None, None, None, None).await?;
        assert!(!no_git.is_git);
        assert!(no_git.reason.is_some());
        run(&root, &["init"])?;
        let working = review(&ws, Scope::Working, None, None, None, None).await?;
        assert!(working.is_git);
        assert!(working.notice.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn directory_replacement_does_not_redirect_git_into_new_workspace() -> Result<()> {
        let temp = tempdir()?;
        let root = temp.path().join("original");
        let moved = temp.path().join("moved");
        std::fs::create_dir(&root)?;
        let root = std::fs::canonicalize(&root)?;
        run(&root, &["init"])?;
        std::fs::write(root.join("first.txt"), "original")?;
        let ws = WorkspaceFiles::open(&root)?;
        std::fs::rename(&root, &moved)?;
        std::fs::create_dir(&root)?;
        run(&root, &["init"])?;
        std::fs::write(root.join("different.txt"), "replacement")?;
        let error = review(&ws, Scope::Untracked, None, None, None, None)
            .await
            .expect_err("a replaced workspace path must be rejected");
        assert!(
            error
                .downcast_ref::<crate::files::WorkspacePathChanged>()
                .is_some()
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("first.txt"))?,
            "original"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("different.txt"))?,
            "replacement"
        );
        Ok(())
    }
}
