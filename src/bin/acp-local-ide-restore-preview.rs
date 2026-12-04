//! Restore a development SQLite backup into a new isolated directory.
//! This is not a production restore or rollback workflow.

use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;

fn main() -> Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let mut experimental = false;
    let mut source = None;
    let mut destination = None;
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--experimental") => experimental = true,
            Some("--source") => {
                ensure!(source.is_none(), "--source may only be specified once");
                source = Some(PathBuf::from(
                    arguments.next().context("--source needs a path")?,
                ));
            }
            Some("--destination") => {
                ensure!(
                    destination.is_none(),
                    "--destination may only be specified once"
                );
                destination = Some(PathBuf::from(
                    arguments.next().context("--destination needs a path")?,
                ));
            }
            Some("--help" | "-h") => {
                println!(
                    "Isolated development restore: --experimental --source /absolute/marked-backup-directory --destination /absolute/new-directory"
                );
                return Ok(());
            }
            _ => bail!("unknown restore preview option"),
        }
    }
    ensure!(
        experimental,
        "pass --experimental to use the incomplete restore preview"
    );
    let source = source.context("--source is required")?;
    let destination = destination.context("--destination is required")?;
    #[cfg(unix)]
    {
        let version =
            acp_local_ide::migration::restore_sqlite_copy_for_preview(&source, &destination)?;
        println!(
            "Preview copy: {}\nSQLite schema: {}",
            destination.display(),
            version
        );
        if version < acp_local_ide::migration::CURRENT_PREVIEW_SCHEMA_VERSION {
            println!(
                "To use this copy, run the development schema upgrade with --upgrade-schema-from {version}."
            );
        }
        println!("The backup was retained. This is not a production restore or rollback.");
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (source, destination);
        bail!("restore preview is unavailable on this platform")
    }
}
