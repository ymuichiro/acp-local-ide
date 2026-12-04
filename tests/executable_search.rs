#![cfg(unix)]

use anyhow::{Result, ensure};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn git_context_and_review_do_not_execute_workspace_git_from_relative_path() -> Result<()> {
    if let Some(workspace) = std::env::var_os("ACP_TEST_RELATIVE_PATH_WORKSPACE") {
        let workspace = PathBuf::from(workspace);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let context = acp_local_ide::git::context(&workspace).await?;
            ensure!(
                context.is_git,
                "trusted Git did not identify the synthetic repository"
            );
            let files = acp_local_ide::files::WorkspaceFiles::open(&workspace)?;
            let review = acp_local_ide::review::review(
                &files,
                acp_local_ide::review::Scope::Untracked,
                None,
                None,
                None,
                None,
            )
            .await?;
            ensure!(
                review.is_git,
                "trusted Git did not review the synthetic repository"
            );
            Ok::<_, anyhow::Error>(())
        })?;
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().canonicalize()?.join("workspace");
    std::fs::create_dir(&workspace)?;
    ensure!(
        Command::new("/usr/bin/git")
            .args(["init", "-q"])
            .current_dir(&workspace)
            .status()?
            .success(),
        "could not create the synthetic Git repository"
    );
    let fake = workspace.join("git");
    std::fs::write(
        &fake,
        b"#!/bin/sh\nprintf unexpected > git-executed\nexit 1\n",
    )?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700))?;
    let trusted = temp.path().canonicalize()?.join("trusted-bin");
    std::fs::create_dir(&trusted)?;
    let trusted_git = trusted.join("git");
    std::fs::write(&trusted_git, b"#!/bin/sh\nif [ -n \"${NODE_OPTIONS:-}\" ] || [ -n \"${NODE_PATH:-}\" ]; then printf unexpected > \"$ACP_TEST_GIT_ENV_MARKER\"; fi\nexec /usr/bin/git \"$@\"\n")?;
    std::fs::set_permissions(&trusted_git, std::fs::Permissions::from_mode(0o700))?;
    let environment_marker = workspace.join("git-loader-inherited");
    let alias = temp.path().canonicalize()?.join("workspace-alias");
    std::os::unix::fs::symlink(&workspace, &alias)?;
    let absolute = std::env::join_paths([
        workspace.as_path(),
        alias.as_path(),
        trusted.as_path(),
        std::path::Path::new("/usr/bin"),
        std::path::Path::new("/bin"),
    ])?;
    let relative = std::env::join_paths([
        std::path::Path::new("."),
        trusted.as_path(),
        std::path::Path::new("/usr/bin"),
        std::path::Path::new("/bin"),
    ])?;
    for path in [relative, absolute] {
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "git_context_and_review_do_not_execute_workspace_git_from_relative_path",
            ])
            .env("ACP_TEST_RELATIVE_PATH_WORKSPACE", &workspace)
            .env("ACP_TEST_GIT_ENV_MARKER", &environment_marker)
            .env("NODE_OPTIONS", "--require ./preload.cjs")
            .env("NODE_PATH", "./workspace-modules")
            .env("PATH", path)
            .current_dir(&workspace)
            .status()?;
        ensure!(status.success(), "isolated executable-search test failed");
    }
    ensure!(
        !workspace.join("git-executed").exists(),
        "workspace executable was run"
    );
    ensure!(
        !environment_marker.exists(),
        "Git inherited Node loader settings"
    );
    Ok(())
}
