//! Back up stopped, isolated development data. Not a production backup workflow.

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
                    "Isolated development backup: --experimental --source /absolute/marked-preview-directory [--destination /absolute/new-directory]"
                );
                return Ok(());
            }
            _ => bail!("unknown backup preview option"),
        }
    }
    ensure!(
        experimental,
        "pass --experimental to use the incomplete backup preview"
    );
    let source = source.context("--source is required")?;
    #[cfg(unix)]
    {
        let backup = match destination {
            Some(destination) => {
                acp_local_ide::migration::backup_sqlite_for_preview_to(&source, &destination)?
            }
            None => acp_local_ide::migration::backup_sqlite_for_preview(&source)?,
        };
        let directory = backup.parent().context("backup directory is unavailable")?;
        println!(
            "Preview backup directory: {}\nThe source was retained. This is not a production backup.",
            directory.display()
        );
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (source, destination);
        bail!("backup preview is unavailable on this platform")
    }
}
