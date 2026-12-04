//! Read-only Git context with external helpers and inherited Git overrides disabled.

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitContext {
    pub available: bool,
    pub is_git: bool,
    pub root: PathBuf,
    pub branch: Option<String>,
}

async fn git(cwd: &Path, args: &[&str], executable: &OsStr) -> Result<(bool, String, String)> {
    let executable = crate::native_process::resolve_for_workspace(executable, &[], &[], cwd)
        .context("resolve Git executable")?;
    let mut command = Command::new(executable);
    command
        .args(["--no-pager", "-c", "core.fsmonitor=false", "-c"])
        .arg(if cfg!(windows) {
            "core.hooksPath=NUL"
        } else {
            "core.hooksPath=/dev/null"
        })
        .args([
            "-c",
            "core.quotePath=false",
            "-c",
            "submodule.recurse=false",
        ])
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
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
        .env("LC_ALL", "C");
    #[cfg(unix)]
    command.env(
        "PATH",
        crate::native_process::unix_path_for_workspace(&[], &[], cwd)?,
    );
    let mut child = command.spawn().context("Git is unavailable")?;
    let mut stdout = child.stdout.take().context("Git stdout unavailable")?;
    let mut stderr = child.stderr.take().context("Git stderr unavailable")?;
    let operation = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut bounded_stdout = (&mut stdout).take(64 * 1024 + 1);
        let mut bounded_stderr = (&mut stderr).take(64 * 1024 + 1);
        let (out_result, err_result, status) = tokio::join!(
            bounded_stdout.read_to_end(&mut out),
            bounded_stderr.read_to_end(&mut err),
            child.wait(),
        );
        out_result?;
        err_result?;
        ensure!(
            out.len() <= 64 * 1024 && err.len() <= 64 * 1024,
            "Git output exceeded limit"
        );
        let status = status?;
        Ok::<_, anyhow::Error>((
            status.success(),
            String::from_utf8(out)?,
            String::from_utf8(err)?,
        ))
    };
    tokio::time::timeout(Duration::from_secs(8), operation)
        .await
        .context("Git context timed out")?
}

pub async fn context(cwd: &Path) -> Result<GitContext> {
    context_with_program(cwd, OsStr::new("git")).await
}

async fn context_with_program(cwd: &Path, executable: &OsStr) -> Result<GitContext> {
    ensure!(
        cwd.is_absolute() && cwd.is_dir(),
        "working directory is unavailable"
    );
    let (ok, root, error) = match git(cwd, &["rev-parse", "--show-toplevel"], executable).await {
        Ok(result) => result,
        Err(error)
            if error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(GitContext {
                available: false,
                is_git: false,
                root: cwd.to_path_buf(),
                branch: None,
            });
        }
        Err(error) => return Err(error),
    };
    if !ok {
        if error.contains("not a git repository") {
            return Ok(GitContext {
                available: true,
                is_git: false,
                root: cwd.to_path_buf(),
                branch: None,
            });
        }
        bail!("Git repository context could not be verified");
    }
    let root = root.trim();
    ensure!(
        !root.is_empty() && Path::new(root).is_absolute(),
        "invalid Git root"
    );
    let (on_branch, branch, _) = git(cwd, &["symbolic-ref", "--short", "HEAD"], executable).await?;
    let branch = if on_branch {
        branch.trim().to_owned()
    } else {
        let (ok, commit, _) = git(cwd, &["rev-parse", "--short", "HEAD"], executable).await?;
        ensure!(
            ok && !commit.trim().is_empty(),
            "detached Git HEAD could not be verified"
        );
        format!("detached:{}", commit.trim())
    };
    ensure!(!branch.is_empty(), "Git branch could not be verified");
    Ok(GitContext {
        available: true,
        is_git: true,
        root: PathBuf::from(root),
        branch: Some(branch),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn run(cwd: &Path, args: &[&str]) -> Result<()> {
        let mut command = std::process::Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(key);
            }
        }
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let hook = format!("core.hooksPath={null}");
        let output = command
            .args(["-c", &hook, "-c", "core.fsmonitor=false"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null)
            .current_dir(cwd)
            .output()?;
        ensure!(output.status.success(), "test Git command failed");
        Ok(())
    }

    #[tokio::test]
    async fn distinguishes_non_git_branch_and_detached_head() -> Result<()> {
        let temp = tempdir()?;
        let cwd = std::fs::canonicalize(temp.path())?;
        assert!(!context(&cwd).await?.is_git);
        run(&cwd, &["init", "-b", "first"])?;
        std::fs::write(cwd.join("file"), b"test")?;
        run(&cwd, &["add", "file"])?;
        run(
            &cwd,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "-m",
                "initial",
            ],
        )?;
        let first = context(&cwd).await?;
        assert_eq!(first.branch.as_deref(), Some("first"));
        run(&cwd, &["switch", "-c", "second"])?;
        assert_eq!(context(&cwd).await?.branch.as_deref(), Some("second"));
        run(&cwd, &["checkout", "--detach"])?;
        assert!(
            context(&cwd)
                .await?
                .branch
                .unwrap()
                .starts_with("detached:")
        );
        Ok(())
    }

    #[tokio::test]
    async fn missing_git_is_reported_as_unavailable_not_as_a_verified_non_repo() -> Result<()> {
        let temp = tempdir()?;
        let cwd = std::fs::canonicalize(temp.path())?;
        let result =
            context_with_program(&cwd, OsStr::new("/definitely-not-a-git-executable")).await?;
        assert!(!result.available);
        assert!(!result.is_git);
        Ok(())
    }
}
