//! In-memory, keyed comparison of child launch conditions for ACP reuse.
//!
//! The digest is never persisted or sent to the browser. If the executable
//! cannot be identified unambiguously, the caller must start a new process.

use std::ffi::{OsStr, OsString};

#[cfg(unix)]
pub(crate) fn fingerprint(
    key: &[u8; 32],
    program: &OsStr,
    args: &[OsString],
    environment: &[(OsString, OsString)],
    remove_env: &[String],
    overrides: &[(OsString, OsString)],
) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Component, Path};

    fn field(hash: &mut Sha256, value: &OsStr) {
        let bytes = value.as_encoded_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    fn metadata_fields(hash: &mut Sha256, metadata: &std::fs::Metadata) {
        for value in [
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            u64::from(metadata.mode()),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ] {
            hash.update(value.to_le_bytes());
        }
    }
    fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
        a.dev() == b.dev()
            && a.ino() == b.ino()
            && a.len() == b.len()
            && a.mode() == b.mode()
            && a.mtime() == b.mtime()
            && a.mtime_nsec() == b.mtime_nsec()
            && a.ctime() == b.ctime()
            && a.ctime_nsec() == b.ctime_nsec()
    }
    fn in_path(name: &OsStr, path: &OsStr) -> Option<std::path::PathBuf> {
        for directory in std::env::split_paths(path) {
            if !directory.is_absolute() {
                return None;
            }
            let candidate = directory.join(name);
            match std::fs::metadata(&candidate) {
                Ok(metadata)
                    if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 =>
                {
                    return std::fs::canonicalize(candidate).ok();
                }
                Ok(_) => return None,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        None
    }

    let effective = |key: &str| {
        overrides
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_os_str())
            .or_else(|| {
                if remove_env.iter().any(|name| name == key) {
                    None
                } else {
                    environment
                        .iter()
                        .find(|(name, _)| name == key)
                        .map(|(_, value)| value.as_os_str())
                }
            })
    };
    // The agent process retains its original OS cwd. Known configuration
    // paths must not resolve differently when a different session is opened.
    for name in [
        "HOME",
        "TMPDIR",
        "COPILOT_HOME",
        "COPILOT_CACHE_HOME",
        "COPILOT_PROVIDERS_CONFIG",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
    ] {
        if effective(name).is_some_and(|value| !Path::new(value).is_absolute()) {
            return None;
        }
    }
    for name in [
        "COPILOT_CUSTOM_INSTRUCTIONS_DIRS",
        "NODE_PATH",
        "GIT_CEILING_DIRECTORIES",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        if effective(name)
            .is_some_and(|value| std::env::split_paths(value).any(|entry| !entry.is_absolute()))
        {
            return None;
        }
    }
    if effective("NODE_OPTIONS").is_some_and(|value| !value.is_empty())
        || effective("GIT_CONFIG_COUNT").is_some_and(|value| !value.is_empty())
        || environment.iter().chain(overrides).any(|(name, _)| {
            name.to_str().is_some_and(|name| {
                (name.starts_with("GIT_CONFIG_KEY_") || name.starts_with("GIT_CONFIG_VALUE_"))
                    && effective(name).is_some()
            })
        })
    {
        return None;
    }
    let path_value = effective("PATH")?;
    // Scripts and their children may use PATH even when the selected agent
    // itself has an absolute path. Relative entries are cwd-dependent.
    if std::env::split_paths(path_value).any(|directory| !directory.is_absolute()) {
        return None;
    }
    let path = Path::new(program);
    let executable = if path.is_absolute() {
        path.to_path_buf()
    } else if matches!(
        (path.components().next(), path.components().nth(1)),
        (Some(Component::Normal(_)), None)
    ) {
        in_path(program, path_value)?
    } else {
        return None;
    };
    let executable = std::fs::canonicalize(executable).ok()?;
    let metadata = std::fs::metadata(&executable).ok()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return None;
    }
    let mut opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&executable)
        .ok()?;
    if !same_file(&metadata, &opened.metadata().ok()?) {
        return None;
    }
    let mut prefix = [0_u8; 256];
    let count = opened.read(&mut prefix).ok()?;
    if !same_file(&metadata, &opened.metadata().ok()?) {
        return None;
    }
    let interpreter = if prefix[..count].starts_with(b"#!") {
        let end = prefix[..count].iter().position(|byte| *byte == b'\n')?;
        let line = prefix[..end].strip_suffix(b"\r").unwrap_or(&prefix[..end]);
        if line != b"#!/usr/bin/env node" && line != b"#!/usr/bin/env -S node" {
            return None;
        }
        let node = in_path(OsStr::new("node"), path_value)?;
        let node_metadata = std::fs::metadata(&node).ok()?;
        if !node_metadata.is_file() || node_metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
        Some((node, node_metadata))
    } else {
        None
    };
    let mut hash = Sha256::new();
    hash.update(b"acp-local-ide-launch-identity-v1\0");
    hash.update(key);
    field(&mut hash, executable.as_os_str());
    metadata_fields(&mut hash, &metadata);
    if let Some((interpreter, metadata)) = interpreter {
        hash.update([1]);
        field(&mut hash, interpreter.as_os_str());
        metadata_fields(&mut hash, &metadata);
    } else {
        hash.update([0]);
    }
    hash.update((args.len() as u64).to_le_bytes());
    for arg in args {
        field(&mut hash, arg);
        // Adapter prefixes can contain absolute script paths (for example,
        // `node /path/to/adapter.js`). Detect replacement without treating a
        // missing absolute-looking argument as an executable.
        let candidate = Path::new(arg);
        if candidate.is_absolute() {
            match std::fs::metadata(candidate) {
                Ok(metadata) => {
                    hash.update([1]);
                    let canonical = std::fs::canonicalize(candidate).ok()?;
                    if !same_file(&metadata, &std::fs::metadata(&canonical).ok()?) {
                        return None;
                    }
                    field(&mut hash, canonical.as_os_str());
                    metadata_fields(&mut hash, &metadata);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => hash.update([0]),
                Err(_) => return None,
            }
        }
    }
    // Parent variables are included conservatively, even if a child override
    // later removes one. Sort so enumeration order cannot change the result.
    let mut environment = environment.iter().collect::<Vec<_>>();
    environment.sort();
    if environment.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    hash.update((environment.len() as u64).to_le_bytes());
    for (name, value) in environment {
        field(&mut hash, name);
        field(&mut hash, value);
    }
    hash.update((remove_env.len() as u64).to_le_bytes());
    for name in remove_env {
        field(&mut hash, OsStr::new(name));
    }
    hash.update((overrides.len() as u64).to_le_bytes());
    for (name, value) in overrides {
        field(&mut hash, name);
        field(&mut hash, value);
    }
    Some(hash.finalize().into())
}

#[cfg(not(unix))]
pub(crate) fn fingerprint(
    _key: &[u8; 32],
    _program: &OsStr,
    _args: &[OsString],
    _environment: &[(OsString, OsString)],
    _remove_env: &[String],
    _overrides: &[(OsString, OsString)],
) -> Option<[u8; 32]> {
    // Windows executable and directory identity still need native validation.
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn reuse_identity_changes_with_executable_arguments_and_environment() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin)?;
        let agent = bin.join("agent");
        std::fs::write(&agent, b"first")?;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700))?;
        let env = vec![
            (OsString::from("PATH"), bin.clone().into_os_string()),
            (OsString::from("TOKEN"), OsString::from("private-one")),
        ];
        let key = [7; 32];
        let stamp = |args: &[OsString], env: &[(OsString, OsString)]| {
            fingerprint(&key, OsStr::new("agent"), args, env, &[], &[])
        };
        let base = stamp(&["--acp".into()], &env).unwrap();
        assert_eq!(base, stamp(&["--acp".into()], &env).unwrap());
        let mut reordered = env.clone();
        reordered.reverse();
        assert_eq!(base, stamp(&["--acp".into()], &reordered).unwrap());
        reordered.push(reordered[0].clone());
        assert!(stamp(&["--acp".into()], &reordered).is_none());
        assert_ne!(
            base,
            stamp(&["--acp".into(), "--model".into(), "x".into()], &env).unwrap()
        );
        let mut changed = env.clone();
        changed[1].1 = "private-two".into();
        assert_ne!(base, stamp(&["--acp".into()], &changed).unwrap());
        assert!(fingerprint(&key, OsStr::new("agent"), &[], &env, &["PATH".into()], &[]).is_none());
        let relative = std::env::join_paths([std::path::PathBuf::from("."), bin])?;
        changed[0].1 = relative;
        assert!(stamp(&[], &changed).is_none());
        std::fs::write(&agent, b"replacement-with-different-length")?;
        assert_ne!(base, stamp(&["--acp".into()], &env).unwrap());
        Ok(())
    }

    #[test]
    fn recognizes_only_known_node_shebang_and_tracks_interpreter_and_adapter_changes()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin)?;
        let node = bin.join("node");
        let agent = bin.join("agent");
        let adapter = bin.join("adapter.js");
        std::fs::write(&node, b"synthetic node binary")?;
        std::fs::write(&agent, b"#!/usr/bin/env node\n// synthetic agent\n")?;
        std::fs::write(&adapter, b"first adapter")?;
        for path in [&node, &agent] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        let env = vec![(OsString::from("PATH"), bin.into_os_string())];
        let args = vec![adapter.clone().into_os_string()];
        let key = [9; 32];
        let stamp = || fingerprint(&key, agent.as_os_str(), &args, &env, &[], &[]);
        let initial = stamp().unwrap();
        std::fs::write(&node, b"replacement synthetic node with different length")?;
        let updated_node = stamp().unwrap();
        assert_ne!(initial, updated_node);
        std::fs::write(&adapter, b"replacement adapter with different length")?;
        assert_ne!(updated_node, stamp().unwrap());
        std::fs::write(&agent, b"#!/bin/sh\nexit 0\n")?;
        assert!(stamp().is_none());
        Ok(())
    }

    #[test]
    fn cwd_dependent_configuration_disables_reuse_after_overrides_and_removals()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let agent = temp.path().join("agent");
        std::fs::write(&agent, b"synthetic agent")?;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700))?;
        let key = [3; 32];
        let mut env = vec![
            ("PATH".into(), temp.path().as_os_str().to_owned()),
            ("HOME".into(), "relative-home".into()),
        ];
        let stamp = |env: &[(OsString, OsString)],
                     remove: &[String],
                     overrides: &[(OsString, OsString)]| {
            fingerprint(&key, agent.as_os_str(), &[], env, remove, overrides)
        };
        assert!(stamp(&env, &[], &[]).is_none());
        assert!(stamp(&env, &["HOME".into()], &[]).is_some());
        assert!(
            stamp(
                &env,
                &[],
                &[("HOME".into(), temp.path().as_os_str().to_owned())]
            )
            .is_some()
        );
        env[1].1 = temp.path().as_os_str().to_owned();
        env.push(("COPILOT_CUSTOM_INSTRUCTIONS_DIRS".into(), "relative".into()));
        assert!(stamp(&env, &[], &[]).is_none());
        env.pop();
        env.push(("NODE_OPTIONS".into(), "--require ./local.js".into()));
        assert!(stamp(&env, &[], &[]).is_none());
        env.pop();
        env.push(("GIT_CONFIG_VALUE_0".into(), "relative".into()));
        assert!(stamp(&env, &[], &[]).is_none());
        Ok(())
    }
}
