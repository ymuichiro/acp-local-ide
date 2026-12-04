//! Offline data maintenance available from the preview application's own
//! executable. The operations work on explicitly selected copies and never
//! replace an existing destination.

use anyhow::{Context, Result, ensure};
use std::{ffi::OsString, path::PathBuf};

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Backup(PathBuf, Option<PathBuf>),
    Restore(PathBuf, PathBuf),
    Upgrade(PathBuf, u8),
}

fn parse(args: &[OsString], allow_store_backup_restore: bool) -> Option<Result<Command>> {
    let first = args.first()?.to_str()?;
    let result = match first {
        "--backup-preview" => (|| {
            ensure!(
                allow_store_backup_restore,
                "whole-store backup is not part of the candidate; export conversation history as JSONL"
            );
            ensure!(
                (2..=3).contains(&args.len()),
                "--backup-preview requires a source and an optional new destination directory"
            );
            Ok(Command::Backup(
                PathBuf::from(&args[1]),
                args.get(2).map(PathBuf::from),
            ))
        })(),
        "--restore-preview" => (|| {
            ensure!(
                allow_store_backup_restore,
                "whole-store restore is not part of the candidate; conversation history export is JSONL"
            );
            ensure!(
                args.len() == 3,
                "{first} requires source and new destination directories"
            );
            let source = PathBuf::from(&args[1]);
            let destination = PathBuf::from(&args[2]);
            Ok(Command::Restore(source, destination))
        })(),
        "--upgrade-preview-schema" => (|| {
            ensure!(
                args.len() == 3,
                "--upgrade-preview-schema requires a data directory and old schema version"
            );
            let version = args[2]
                .to_str()
                .context("invalid schema version")?
                .parse::<u8>()?;
            ensure!(
                (1..crate::migration::CURRENT_PREVIEW_SCHEMA_VERSION).contains(&i64::from(version)),
                "unsupported source schema version"
            );
            Ok(Command::Upgrade(PathBuf::from(&args[1]), version))
        })(),
        _ => return None,
    };
    Some(result)
}

/// Return `None` for normal GUI launches. Maintenance never opens a browser or
/// starts an agent; it is explicitly limited to the marked development data.
pub fn run_if_requested(args: &[OsString], allow_store_backup_restore: bool) -> Option<Result<()>> {
    let command = parse(args, allow_store_backup_restore)?;
    Some((|| match command {
        Err(error) => Err(error),
        Ok(Command::Backup(source, destination)) => {
            let backup = match destination {
                Some(destination) => {
                    crate::migration::backup_sqlite_for_preview_to(&source, &destination)?
                }
                None => crate::migration::backup_sqlite_for_preview(&source)?,
            };
            println!(
                "Preview backup: {}",
                backup.parent().context("backup parent missing")?.display()
            );
            println!("The source was retained. This is a development preview.");
            Ok(())
        }
        Ok(Command::Restore(source, destination)) => {
            let version = crate::migration::restore_sqlite_copy_for_preview(&source, &destination)?;
            println!(
                "Restored preview: {}\nSQLite schema: {version}",
                destination.display()
            );
            if version < crate::migration::CURRENT_PREVIEW_SCHEMA_VERSION {
                println!(
                    "Upgrade this copy explicitly with --upgrade-preview-schema <directory> {version} before starting it."
                );
            }
            println!("The backup was retained. This is a development preview.");
            Ok(())
        }
        Ok(Command::Upgrade(directory, version)) => {
            let backup = crate::migration::upgrade_marked_preview(&directory, i64::from(version))?;
            println!(
                "Preview schema upgraded. Backup retained at {}.",
                backup.display()
            );
            Ok(())
        }
    })())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn maintenance_arguments_are_explicit_and_unambiguous() -> Result<()> {
        assert!(parse(&[], true).is_none());
        assert!(parse(&args(&["--data-dir", "/preview"]), true).is_none());
        assert_eq!(
            parse(&args(&["--backup-preview", "/one"]), true).unwrap()?,
            Command::Backup("/one".into(), None)
        );
        assert_eq!(
            parse(&args(&["--backup-preview", "/one", "/two"]), true).unwrap()?,
            Command::Backup("/one".into(), Some("/two".into()))
        );
        assert_eq!(
            parse(&args(&["--restore-preview", "/one", "/two"]), true).unwrap()?,
            Command::Restore("/one".into(), "/two".into())
        );
        assert_eq!(
            parse(&args(&["--upgrade-preview-schema", "/one", "8"]), true).unwrap()?,
            Command::Upgrade("/one".into(), 8)
        );
        let current = crate::migration::CURRENT_PREVIEW_SCHEMA_VERSION.to_string();
        for invalid in [
            args(&["--backup-preview"]),
            args(&["--restore-preview", "/one"]),
            args(&["--upgrade-preview-schema", "/one", &current]),
            args(&["--backup-preview", "/one", "/two", "/three"]),
        ] {
            assert!(parse(&invalid, true).unwrap().is_err());
        }
        for disabled in [
            args(&["--backup-preview", "/one"]),
            args(&["--restore-preview", "/one", "/two"]),
        ] {
            assert!(parse(&disabled, false).unwrap().is_err());
        }
        Ok(())
    }
}
