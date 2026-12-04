//! Explicit, offline recovery of one referenced image in an isolated preview.

use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;

#[cfg(unix)]
fn read_replacement(path: &std::path::Path) -> Result<Vec<u8>> {
    use std::{
        fs::OpenOptions,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    const MAX: u64 = 12 * 1024 * 1024;
    ensure!(path.is_absolute(), "replacement path must be absolute");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("open replacement image")?;
    let before = file.metadata()?;
    ensure!(
        before.is_file() && before.len() > 0 && before.len() <= MAX,
        "replacement must be a regular file of at most 12 MiB"
    );
    let mut bytes = Vec::new();
    (&file).take(MAX + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    ensure!(
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.len() == after.len()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
            && bytes.len() as u64 == before.len(),
        "replacement changed while reading"
    );
    Ok(bytes)
}

fn main() -> Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let mut experimental = false;
    let mut data = None;
    let mut list = false;
    let mut image = None;
    let mut source = None;
    let mut confirm = false;
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--experimental") if !experimental => experimental = true,
            Some("--data-dir") if data.is_none() => {
                data = Some(PathBuf::from(
                    arguments.next().context("--data-dir needs a path")?,
                ))
            }
            Some("--list") if !list => list = true,
            Some("--restore-image") if image.is_none() => {
                image = Some(
                    arguments
                        .next()
                        .context("--restore-image needs an ID")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("invalid image ID"))?,
                )
            }
            Some("--source") if source.is_none() => {
                source = Some(PathBuf::from(
                    arguments.next().context("--source needs a path")?,
                ))
            }
            Some("--confirm-restore-missing") if !confirm => confirm = true,
            Some("--help" | "-h") => {
                println!(
                    "Isolated stopped preview: --experimental --data-dir /absolute/marked-preview --list\nOr restore one exact referenced image: --experimental --data-dir /absolute/marked-preview --restore-image ID --source /absolute/image --confirm-restore-missing"
                );
                return Ok(());
            }
            _ => bail!("unknown or repeated recovery option"),
        }
    }
    ensure!(
        experimental,
        "pass --experimental to use the incomplete recovery preview"
    );
    let data = data.context("--data-dir is required")?;
    ensure!(data.is_absolute(), "preview data path must be absolute");
    ensure!(
        (list && image.is_none() && source.is_none() && !confirm)
            || (!list && image.is_some() && source.is_some() && confirm),
        "choose --list or explicitly confirm a single image restore"
    );
    #[cfg(unix)]
    {
        for path in [&data, &data.join("media")] {
            let metadata =
                std::fs::symlink_metadata(path).context("existing preview directory required")?;
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "existing real preview directory required"
            );
        }
        acp_local_ide::preview::prepare_data_directory(&data)?;
        let store = acp_local_ide::store::Store::open_existing(&data)?;
        if list {
            let result = store.missing_referenced_media()?;
            println!("{}", serde_json::to_string(&result)?);
            eprintln!(
                "Indexed and known legacy references are inspected within limits; existing entries and unknown legacy formats are not restored."
            );
        } else {
            let bytes = read_replacement(source.as_deref().context("replacement path required")?)?;
            if store
                .restore_missing_referenced_media(
                    image.as_deref().context("image ID required")?,
                    bytes,
                )
                .is_err()
            {
                bail!(
                    "Image restoration was not confirmed. Do not retry automatically; inspect the file and data before retrying."
                );
            }
            println!("Matching missing referenced image restored. Source was retained.");
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (data, image, source);
        bail!("image recovery preview is unavailable on this platform")
    }
}
