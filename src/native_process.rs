//! Direct process selection for the agent and read-only Git operations.
//!
//! Rust may run Windows batch files through a command interpreter. Resolve
//! local native executables there; reject relative and direct network PATH
//! entries, known remote drives, device names and directory reparse points
//! during selection. A final file symlink can resolve to a verified local
//! executable. These checks do not establish an isolation boundary.

use std::ffi::{OsStr, OsString};
use std::io;

/// Select a program using the environment that will be given to the child.
pub(crate) fn resolve(
    program: &OsStr,
    remove_env: &[OsString],
    overrides: &[(OsString, OsString)],
) -> io::Result<OsString> {
    #[cfg(windows)]
    {
        let inherited = std::env::var_os("PATH");
        let path = effective_windows_path(inherited.as_deref(), remove_env, overrides)?;
        resolve_windows(program, path.as_deref())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Component, Path};
        let program_path = Path::new(program);
        if program_path.is_absolute() {
            return Ok(program.to_os_string());
        }
        if !matches!(
            (
                program_path.components().next(),
                program_path.components().nth(1)
            ),
            (Some(Component::Normal(_)), None)
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use an absolute executable path or a program name",
            ));
        }
        let path = absolute_unix_path(remove_env, overrides)?;
        let mut denied = false;
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(program);
            match std::fs::metadata(&candidate) {
                Ok(metadata)
                    if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 =>
                {
                    return Ok(candidate.into_os_string());
                }
                Ok(_) => denied = true,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => denied = true,
                Err(_) => {}
            }
        }
        Err(io::Error::new(
            if denied {
                io::ErrorKind::PermissionDenied
            } else {
                io::ErrorKind::NotFound
            },
            "executable unavailable in absolute PATH entries",
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (program, remove_env, overrides);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "executable selection is unavailable",
        ))
    }
}

/// Resolve implicit executable names without searching the selected workspace
/// or any enclosing Git worktree. An explicitly configured absolute program
/// remains an intentional local choice by the operator.
pub(crate) fn resolve_for_workspace(
    program: &OsStr,
    remove_env: &[OsString],
    overrides: &[(OsString, OsString)],
    cwd: &std::path::Path,
) -> io::Result<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Component, Path};
        let program_path = Path::new(program);
        if program_path.is_absolute() {
            return resolve(program, remove_env, overrides);
        }
        if !matches!(
            (
                program_path.components().next(),
                program_path.components().nth(1)
            ),
            (Some(Component::Normal(_)), None)
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use an absolute executable path or a program name",
            ));
        }
        let excluded = workspace_exclusion_root(cwd)?;
        let path = unix_path_for_workspace(remove_env, overrides, cwd)?;
        let mut denied = false;
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(program);
            match std::fs::metadata(&candidate) {
                Ok(metadata)
                    if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 =>
                {
                    let resolved = std::fs::canonicalize(&candidate)?;
                    if !resolved.starts_with(&excluded) {
                        return Ok(resolved.into_os_string());
                    }
                    denied = true;
                }
                Ok(_) => denied = true,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => denied = true,
                Err(_) => {}
            }
        }
        Err(io::Error::new(
            if denied {
                io::ErrorKind::PermissionDenied
            } else {
                io::ErrorKind::NotFound
            },
            "executable unavailable outside the workspace search path",
        ))
    }
    #[cfg(windows)]
    {
        let inherited = std::env::var_os("PATH");
        let path = effective_windows_path(inherited.as_deref(), remove_env, overrides)?;
        if std::path::Path::new(program).is_absolute() {
            return resolve_windows(program, path.as_deref());
        }
        let excluded = windows_workspace_exclusion_root(cwd)?;
        resolve_windows_search(program, path.as_deref(), Some(&excluded))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = cwd;
        resolve(program, remove_env, overrides)
    }
}

#[cfg(unix)]
fn workspace_exclusion_root(cwd: &std::path::Path) -> io::Result<std::path::PathBuf> {
    let cwd = std::fs::canonicalize(cwd)?;
    let mut excluded = cwd.clone();
    for ancestor in cwd.ancestors() {
        match std::fs::symlink_metadata(ancestor.join(".git")) {
            // Treat even an unusual marker conservatively: do not let a
            // malformed, nested, or replaced .git entry narrow the excluded tree.
            Ok(_) => excluded = ancestor.to_path_buf(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(excluded)
}

/// Give children only existing absolute search directories outside the worktree.
/// Canonicalization also detects a PATH entry that aliases into the workspace.
#[cfg(unix)]
pub(crate) fn unix_path_for_workspace(
    remove_env: &[OsString],
    overrides: &[(OsString, OsString)],
    cwd: &std::path::Path,
) -> io::Result<OsString> {
    let excluded = workspace_exclusion_root(cwd)?;
    let path = absolute_unix_path(remove_env, overrides)?;
    let entries = std::env::split_paths(&path)
        .filter_map(|entry| std::fs::canonicalize(entry).ok())
        .filter(|entry| entry.is_dir() && !entry.starts_with(&excluded))
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no executable search directories outside the workspace",
        ));
    }
    std::env::join_paths(entries).map_err(io::Error::other)
}

/// Keep the child's search path independent of its working directory. Empty
/// entries are excluded too: POSIX treats them as the current directory.
#[cfg(unix)]
pub(crate) fn absolute_unix_path(
    remove_env: &[OsString],
    overrides: &[(OsString, OsString)],
) -> io::Result<OsString> {
    let effective = overrides
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.clone())
        .or_else(|| {
            if remove_env.iter().any(|key| key == "PATH") {
                None
            } else {
                std::env::var_os("PATH")
            }
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "an absolute executable search PATH is required",
            )
        })?;
    let entries = std::env::split_paths(&effective)
        .filter(|entry| entry.is_absolute())
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "an absolute executable search PATH is required",
        ));
    }
    std::env::join_paths(entries).map_err(io::Error::other)
}

/// Match Windows environment names with the OS ordinal case table rather than
/// ASCII-only folding. Errors are handled fail-closed by the caller.
pub(crate) fn env_name_matches(key: &OsStr, expected: &str, prefix: bool) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
        let key = key.encode_wide().collect::<Vec<_>>();
        let expected = expected.encode_utf16().collect::<Vec<_>>();
        if prefix && key.len() < expected.len() {
            return Ok(false);
        }
        let key = if prefix {
            &key[..expected.len()]
        } else {
            &key[..]
        };
        let key_len = i32::try_from(key.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "environment name too long")
        })?;
        let expected_len = i32::try_from(expected.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "environment name too long")
        })?;
        // SAFETY: both pointers refer to live UTF-16 slices with explicit
        // lengths; Windows reads them only for the duration of this call.
        let result = unsafe {
            CompareStringOrdinal(key.as_ptr(), key_len, expected.as_ptr(), expected_len, 1)
        };
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result == CSTR_EQUAL)
        }
    }
    #[cfg(not(windows))]
    {
        // The names we compare with are ASCII. Lossy conversion keeps any
        // ASCII prefix intact while the original key is retained for removal.
        let key = key.to_string_lossy();
        let key = key.as_bytes();
        let expected = expected.as_bytes();
        Ok(if prefix {
            key.get(..expected.len())
                .is_some_and(|part| part.eq_ignore_ascii_case(expected))
        } else {
            key.eq_ignore_ascii_case(expected)
        })
    }
}

#[cfg(any(windows, test))]
fn effective_windows_path(
    inherited: Option<&OsStr>,
    remove_env: &[OsString],
    overrides: &[(OsString, OsString)],
) -> io::Result<Option<OsString>> {
    for (key, value) in overrides.iter().rev() {
        if env_name_matches(key, "PATH", false)? {
            return Ok(Some(value.clone()));
        }
    }
    for key in remove_env {
        if env_name_matches(key, "PATH", false)? {
            return Ok(None);
        }
    }
    Ok(inherited.map(OsStr::to_os_string))
}

#[cfg(any(windows, test))]
pub(crate) fn windows_safe_component(name: &OsStr) -> io::Result<&str> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "an unambiguous Windows file name is required",
        )
    };
    let name = name.to_str().ok_or_else(invalid)?;
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return Err(invalid());
    }
    // Win32 reserves these names even with a suffix such as NUL.exe. Trim
    // spaces before the first extension conservatively as well.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    let numbered_device = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            (suffix.len() == 1 && (b'1'..=b'9').contains(&suffix.as_bytes()[0]))
                || matches!(suffix, "¹" | "²" | "³")
        });
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || numbered_device
    {
        return Err(invalid());
    }
    Ok(name)
}

#[cfg(any(windows, test))]
fn windows_executable_name(name: &OsStr) -> io::Result<OsString> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a native Windows executable is required; batch files and shells are unsupported",
        )
    };
    let name = windows_safe_component(name)?;
    let file = if let Some((stem, extension)) = name.rsplit_once('.') {
        if stem.is_empty() || !extension.eq_ignore_ascii_case("exe") {
            return Err(invalid());
        }
        name.to_owned()
    } else {
        format!("{name}.exe")
    };
    if [
        "cmd.exe",
        "powershell.exe",
        "pwsh.exe",
        "bash.exe",
        "sh.exe",
        "wsl.exe",
    ]
    .iter()
    .any(|shell| file.eq_ignore_ascii_case(shell))
    {
        return Err(invalid());
    }
    Ok(file.into())
}

#[cfg(windows)]
fn local_absolute(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
}

#[cfg(windows)]
fn verified_windows_candidate(path: &std::path::Path) -> io::Result<OsString> {
    verified_windows_candidate_inner(path, true)
}

/// Allow a single file symlink, as used by WinGet portable packages, but open
/// and check both the link's parents and the target without following any
/// other reparse point. A relative or network target is not accepted.
#[cfg(windows)]
fn verified_windows_candidate_inner(
    path: &std::path::Path,
    allow_file_link: bool,
) -> io::Result<OsString> {
    use std::os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    };
    use std::path::{Component, Path, PathBuf, Prefix};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, SECURITY_IDENTIFICATION,
    };
    use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};
    if !local_absolute(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local absolute executable path required",
        ));
    }
    let mut components = path.components();
    let drive = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => unreachable!("local_absolute only accepts a disk prefix"),
        },
        _ => unreachable!("local_absolute requires a disk prefix"),
    };
    let root = match components.next() {
        Some(Component::RootDir) => PathBuf::from(format!("{}:\\", char::from(drive))),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "absolute drive root required",
            ));
        }
    };
    let wide_root = root
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SAFETY: wide_root is a live, nul-terminated local drive root.
    if !matches!(
        unsafe { GetDriveTypeW(wide_root.as_ptr()) },
        DRIVE_FIXED | DRIVE_REMOVABLE
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "remote or unknown drives are unsupported",
        ));
    }
    let remaining = components.collect::<Vec<_>>();
    if remaining.is_empty() || remaining.len() > 128 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid executable path depth",
        ));
    }
    let mut current = PathBuf::from(path.components().next().unwrap().as_os_str());
    current.push(std::path::MAIN_SEPARATOR_STR);
    let mut guards = Vec::with_capacity(remaining.len() + 1);
    let mut file_link = false;
    for (index, part) in std::iter::once(None)
        .chain(remaining.iter().copied().map(Some))
        .enumerate()
    {
        if let Some(Component::Normal(name)) = part {
            windows_safe_component(name)?;
            current.push(name);
        } else if part.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "non-canonical executable path",
            ));
        }
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&current)?;
        let metadata = file.metadata()?;
        let is_link =
            index == remaining.len() && allow_file_link && metadata.file_type().is_symlink();
        if !is_link
            && (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || (index < remaining.len() && !metadata.is_dir())
                || (index == remaining.len() && !metadata.is_file()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory reparse points and non-file candidates are unsupported",
            ));
        }
        file_link = is_link;
        guards.push(file);
    }
    if file_link {
        let target = std::fs::read_link(path)?;
        if !local_absolute(&target) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file link must target a local absolute executable",
            ));
        }
        // Keep the source path's no-delete-share handles alive until the
        // target has also been inspected. Do not recursively follow links.
        return verified_windows_candidate_inner(&target, false);
    }
    let canonical = std::fs::canonicalize(path)?;
    if !local_absolute(&canonical) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "network executable paths are unsupported",
        ));
    }
    let filename = canonical.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "native executable name required",
        )
    })?;
    let checked = windows_executable_name(filename)?;
    if Path::new(&checked).extension().is_none()
        || filename != checked
        || !std::fs::metadata(&canonical)?.is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "native executable file required",
        ));
    }
    Ok(canonical.into_os_string())
}

#[cfg(windows)]
fn resolve_windows(program: &OsStr, path: Option<&OsStr>) -> io::Result<OsString> {
    resolve_windows_search(program, path, None)
}

#[cfg(windows)]
fn windows_workspace_exclusion_root(cwd: &std::path::Path) -> io::Result<std::path::PathBuf> {
    let cwd = std::fs::canonicalize(cwd)?;
    if !cwd.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace is not a directory",
        ));
    }
    let mut excluded = cwd.clone();
    for ancestor in cwd.ancestors() {
        match std::fs::symlink_metadata(ancestor.join(".git")) {
            Ok(_) => excluded = ancestor.to_path_buf(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(excluded)
}

/// Canonical paths may differ in case; compare whole components using the
/// Windows ordinal case table instead of matching a string prefix.
#[cfg(windows)]
fn windows_path_within(path: &std::path::Path, root: &std::path::Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    let mut parts = path.components();
    for root_part in root.components() {
        let Some(part) = parts.next() else {
            return Ok(false);
        };
        let left = root_part.as_os_str().encode_wide().collect::<Vec<_>>();
        let right = part.as_os_str().encode_wide().collect::<Vec<_>>();
        let left_len = i32::try_from(left.len()).map_err(io::Error::other)?;
        let right_len = i32::try_from(right.len()).map_err(io::Error::other)?;
        // SAFETY: pointers reference live UTF-16 slices with explicit lengths.
        let result =
            unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        if result != CSTR_EQUAL {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(windows)]
fn resolve_windows_search(
    program: &OsStr,
    path: Option<&OsStr>,
    excluded: Option<&std::path::Path>,
) -> io::Result<OsString> {
    use std::path::{Component, Path};
    let program_path = Path::new(program);
    if program_path.is_absolute() {
        if !local_absolute(program_path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "local executable path required",
            ));
        }
        let filename = program_path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "native executable name required",
            )
        })?;
        let filename = windows_executable_name(filename)?;
        return verified_windows_candidate(&program_path.with_file_name(filename));
    }
    if !matches!(
        (
            program_path.components().next(),
            program_path.components().nth(1)
        ),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "relative executable paths are unsupported",
        ));
    }
    let filename = windows_executable_name(program)?;
    let mut denied = false;
    if let Some(path) = path {
        for directory in std::env::split_paths(path).take(128) {
            if !local_absolute(&directory) {
                continue;
            }
            match verified_windows_candidate(&directory.join(&filename)) {
                Ok(executable) => {
                    if let Some(excluded) = excluded {
                        let source = match std::fs::canonicalize(&directory) {
                            Ok(source) => source,
                            Err(_) => continue,
                        };
                        if windows_path_within(&source, excluded)?
                            || windows_path_within(std::path::Path::new(&executable), excluded)?
                        {
                            denied = true;
                            continue;
                        }
                    }
                    return Ok(executable);
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => denied = true,
                Err(_) => {}
            }
        }
    }
    Err(io::Error::new(
        if denied {
            io::ErrorKind::PermissionDenied
        } else {
            io::ErrorKind::NotFound
        },
        "native executable unavailable in local absolute PATH entries",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn unix_selection_ignores_relative_search_entries() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin)?;
        let executable = bin.join("synthetic-agent");
        std::fs::write(&executable, b"synthetic executable")?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
        let path = std::env::join_paths([
            std::path::PathBuf::from("."),
            bin.clone(),
            std::path::PathBuf::from("relative"),
        ])
        .map_err(io::Error::other)?;
        let overrides = [(OsString::from("PATH"), path)];
        assert_eq!(
            resolve(OsStr::new("synthetic-agent"), &[], &overrides)?,
            executable.into_os_string()
        );
        assert_eq!(absolute_unix_path(&[], &overrides)?, bin.into_os_string());
        assert_eq!(
            resolve(OsStr::new("./synthetic-agent"), &[], &overrides)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(absolute_unix_path(&[], &[("PATH".into(), ".:".into())]).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn implicit_selection_excludes_worktree_and_symlinked_candidates() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let project = root.join("project");
        let workspace = project.join("subdirectory");
        let hostile = project.join("bin");
        let alias_bin = root.join("alias-bin");
        let trusted = root.join("trusted");
        for directory in [
            &workspace,
            &hostile,
            &alias_bin,
            &trusted,
            &project.join(".git"),
        ] {
            std::fs::create_dir_all(directory)?;
        }
        let attacker = hostile.join("synthetic-agent");
        let expected = trusted.join("synthetic-agent");
        for executable in [&attacker, &expected] {
            std::fs::write(executable, b"synthetic executable")?;
            std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700))?;
        }
        let alias = root.join("worktree-alias");
        symlink(&hostile, &alias)?;
        symlink(&attacker, alias_bin.join("synthetic-agent"))?;
        let path = std::env::join_paths([&hostile, &alias, &alias_bin, &trusted])
            .map_err(io::Error::other)?;
        let overrides = [(OsString::from("PATH"), path)];
        assert_eq!(
            resolve_for_workspace(OsStr::new("synthetic-agent"), &[], &overrides, &workspace)?,
            expected.into_os_string()
        );
        let filtered = unix_path_for_workspace(&[], &overrides, &workspace)?;
        let entries = std::env::split_paths(&filtered).collect::<Vec<_>>();
        assert!(!entries.contains(&hostile));
        assert_eq!(
            resolve_for_workspace(attacker.as_os_str(), &[], &overrides, &workspace)?,
            attacker.into_os_string()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn implicit_selection_excludes_outer_git_tree_of_nested_workspace() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let outer = root.join("outer");
        let workspace = outer.join("nested");
        let hostile = outer.join("bin");
        let aliases = root.join("aliases");
        let trusted = root.join("trusted");
        for directory in [
            &workspace,
            &hostile,
            &aliases,
            &trusted,
            &outer.join(".git"),
        ] {
            std::fs::create_dir_all(directory)?;
        }
        // A submodule or linked worktree can use a file instead of a directory.
        std::fs::write(workspace.join(".git"), b"gitdir: unused")?;
        let attacker = hostile.join("synthetic-agent");
        let expected = trusted.join("synthetic-agent");
        for executable in [&attacker, &expected] {
            std::fs::write(executable, b"synthetic executable")?;
            std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700))?;
        }
        let directory_alias = root.join("outer-bin-alias");
        symlink(&hostile, &directory_alias)?;
        symlink(&attacker, aliases.join("synthetic-agent"))?;
        let path = std::env::join_paths([&hostile, &directory_alias, &aliases, &trusted])
            .map_err(io::Error::other)?;
        let overrides = [(OsString::from("PATH"), path)];
        assert_eq!(
            resolve_for_workspace(OsStr::new("synthetic-agent"), &[], &overrides, &workspace)?,
            expected.into_os_string()
        );
        let filtered = unix_path_for_workspace(&[], &overrides, &workspace)?;
        assert!(!std::env::split_paths(&filtered).any(|entry| entry == hostile));
        assert_eq!(
            resolve_for_workspace(attacker.as_os_str(), &[], &overrides, &workspace)?,
            attacker.into_os_string()
        );
        Ok(())
    }

    #[test]
    fn windows_names_reject_batch_scripts_shells_and_ambiguous_paths() {
        for name in [
            "copilot.cmd",
            "copilot.bat",
            "copilot.ps1",
            "cmd",
            "CMD.EXE",
            "powershell.exe",
            "pwsh",
            "bash",
            "sh",
            "wsl",
            "copilot.exe.",
            "copilot.exe ",
            "../copilot.exe",
            "dir\\copilot.exe",
            "C:copilot.exe",
            "copilot.exe:stream",
            "copilot.exe\0",
            "CON",
            "con.exe",
            "NUL.exe",
            "NUL .exe",
            "PRN.exe",
            "AUX.exe",
            "COM1.exe",
            "com9.exe",
            "COM¹.exe",
            "COM².exe",
            "COM³.exe",
            "LPT1.exe",
            "lpt9.exe",
            "LPT¹.exe",
            "LPT².exe",
            "LPT³.exe",
            "CONIN$.exe",
            "CONOUT$.exe",
            "CLOCK$.exe",
        ] {
            assert!(
                windows_executable_name(OsStr::new(name)).is_err(),
                "{name:?}"
            );
        }
        for (name, expected) in [
            ("copilot", "copilot.exe"),
            ("Copilot.EXE", "Copilot.EXE"),
            ("agent 1.0.exe", "agent 1.0.exe"),
            ("日本語", "日本語.exe"),
            ("COM0", "COM0.exe"),
            ("COM10.exe", "COM10.exe"),
            ("console.exe", "console.exe"),
        ] {
            assert_eq!(windows_executable_name(OsStr::new(name)).unwrap(), expected);
        }
    }

    #[test]
    fn child_path_override_and_removal_match_windows_case_insensitivity() {
        let overrides = vec![
            (OsString::from("Path"), OsString::from("one")),
            (OsString::from("pAtH"), OsString::from("two")),
        ];
        assert_eq!(
            effective_windows_path(Some(OsStr::new("inherited")), &["PATH".into()], &overrides)
                .unwrap(),
            Some(OsString::from("two"))
        );
        assert_eq!(
            effective_windows_path(Some(OsStr::new("inherited")), &["path".into()], &[]).unwrap(),
            None
        );
        assert_eq!(
            effective_windows_path(Some(OsStr::new("inherited")), &[], &[]).unwrap(),
            Some(OsString::from("inherited"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_search_selects_native_file_without_running_batch_files() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first");
        let second = temp.path().join("second & 日本語");
        std::fs::create_dir(&first)?;
        std::fs::create_dir(&second)?;
        std::fs::write(first.join("copilot.cmd"), b"@echo malicious")?;
        let executable = second.join("copilot.exe");
        std::fs::write(&executable, b"synthetic file, never executed")?;
        let path = std::env::join_paths([
            std::path::PathBuf::from(r"\\server.invalid\share"),
            std::path::PathBuf::from("."),
            first,
            second,
        ])
        .unwrap();
        assert_eq!(
            std::path::PathBuf::from(resolve_windows(OsStr::new("copilot"), Some(&path))?),
            std::fs::canonicalize(executable)?
        );
        assert!(resolve_windows(OsStr::new("copilot.cmd"), Some(&path)).is_err());
        assert!(resolve_windows(OsStr::new(".\\copilot.exe"), Some(&path)).is_err());
        assert!(
            verified_windows_candidate(
                &temp
                    .path()
                    .join("second & 日本語")
                    .join("..")
                    .join("second & 日本語")
                    .join("copilot.exe")
            )
            .is_err()
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_named_search_excludes_workspace_and_enclosing_git_tree() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let temp_root = std::fs::canonicalize(temp.path())?;
        let root = temp_root.join("repository");
        let workspace = root.join("nested");
        let attacker = root.join("bin");
        let trusted = temp_root.join("trusted");
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::create_dir_all(&workspace)?;
        std::fs::write(workspace.join(".git"), b"gitdir: unused")?;
        std::fs::create_dir_all(&attacker)?;
        std::fs::create_dir_all(&trusted)?;
        std::fs::write(attacker.join("copilot.exe"), b"workspace candidate")?;
        let expected = trusted.join("copilot.exe");
        std::fs::write(&expected, b"trusted candidate")?;
        let path = std::env::join_paths([&attacker, &trusted]).map_err(io::Error::other)?;
        let overrides = vec![("PATH".into(), path)];
        assert_eq!(
            std::path::PathBuf::from(resolve_for_workspace(
                OsStr::new("copilot"),
                &[],
                &overrides,
                &workspace,
            )?),
            std::fs::canonicalize(&expected)?
        );
        // An explicit absolute executable remains an intentional choice.
        assert_eq!(
            std::path::PathBuf::from(resolve_for_workspace(
                attacker.join("copilot.exe").as_os_str(),
                &[],
                &overrides,
                &workspace,
            )?),
            std::fs::canonicalize(attacker.join("copilot.exe"))?
        );
        let excluded = windows_workspace_exclusion_root(&workspace)?;
        assert!(windows_path_within(
            &std::fs::canonicalize(&attacker)?,
            &excluded
        )?);
        let different_case = std::path::PathBuf::from(
            std::fs::canonicalize(&attacker)?
                .to_string_lossy()
                .to_ascii_uppercase(),
        );
        assert!(windows_path_within(&different_case, &excluded)?);
        assert!(!windows_path_within(
            &std::fs::canonicalize(&trusted)?,
            &excluded
        )?);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows symlink creation permission or Developer Mode"]
    fn windows_candidate_resolves_single_local_file_link_but_rejects_other_reparse_points()
    -> io::Result<()> {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let temp = tempfile::tempdir()?;
        let temp_root = std::fs::canonicalize(temp.path())?;
        let real = temp_root.join("real");
        std::fs::create_dir(&real)?;
        let executable = real.join("agent.exe");
        std::fs::write(&executable, b"synthetic file, never executed")?;
        assert!(verified_windows_candidate(&executable).is_ok());
        let file_link = temp_root.join("agent.exe");
        symlink_file(&executable, &file_link)?;
        assert_eq!(
            std::path::PathBuf::from(verified_windows_candidate(&file_link)?),
            std::fs::canonicalize(&executable)?
        );
        let chained = temp_root.join("chained.exe");
        symlink_file(&file_link, &chained)?;
        assert!(verified_windows_candidate(&chained).is_err());
        let relative = temp_root.join("relative.exe");
        symlink_file(std::path::Path::new("real").join("agent.exe"), &relative)?;
        assert!(verified_windows_candidate(&relative).is_err());
        let directory_link = temp_root.join("alias");
        symlink_dir(&real, &directory_link)?;
        assert!(verified_windows_candidate(&directory_link.join("agent.exe")).is_err());
        let excluded = std::fs::canonicalize(&real)?;
        let search = std::env::join_paths([&temp_root]).map_err(io::Error::other)?;
        assert!(
            resolve_windows_search(OsStr::new("agent"), Some(&search), Some(&excluded)).is_err()
        );
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_transport_and_probe_reject_a_batch_file_before_execution() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let marker = temp.path().join("executed");
        let batch = temp.path().join("agent.cmd");
        std::fs::write(&batch, b"@echo off\r\necho unexpected > \"%MARKER%\"\r\n")?;
        let overrides = vec![(OsString::from("MARKER"), marker.clone().into_os_string())];
        let args: Vec<OsString> = Vec::new();
        assert!(
            crate::acp::AcpConnection::spawn_with_env(
                batch.as_os_str(),
                &args,
                temp.path(),
                &[],
                &overrides
            )
            .is_err()
        );
        assert!(
            crate::provider::detect_cli_features(
                batch.as_os_str(),
                &args,
                temp.path(),
                &[],
                &overrides
            )
            .await
            .is_err()
        );
        assert!(!marker.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_environment_filter_preserves_non_unicode_keys() {
        use std::os::windows::ffi::OsStringExt;
        let mut wide = "copilot_allow_all_".encode_utf16().collect::<Vec<_>>();
        wide.push(0xd800);
        let key = OsString::from_wide(&wide);
        assert_eq!(
            crate::provider::permission_bypass_environment(vec![key.clone()]),
            vec![key]
        );
    }
}
