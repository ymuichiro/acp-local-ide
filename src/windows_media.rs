//! Windows preview image storage under a verified private directory.

use super::{
    MAX_MEDIA_BYTES, MediaInfo, MediaInspection, ValidatedMedia, decode_id, matches_signature,
    media_type, transform_update_media,
};
use crate::windows_paths::{VerifiedDirectoryChain, VerifiedPrivateChild, VerifiedPrivateFile};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
};
use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

pub struct MediaStore {
    directory: VerifiedPrivateChild,
}

impl MediaStore {
    /// Open an already-created private media directory, including while an
    /// offline copy is still marked incomplete and cannot be started.
    pub(crate) fn open_existing_child(root: &VerifiedPrivateChild) -> Result<Self> {
        root.revalidate()?;
        let parent = VerifiedDirectoryChain::open(root.canonical_path())?;
        let directory = parent.open_private_child(OsStr::new("media"))?;
        root.revalidate()?;
        Ok(Self { directory })
    }

    pub(crate) fn open(preview: &crate::windows_preview::WindowsPreviewDirectory) -> Result<Self> {
        preview.check_marker()?;
        let parent = VerifiedDirectoryChain::open(preview.path())?;
        let name = OsStr::new("media");
        let directory = match std::fs::symlink_metadata(parent.canonical_path().join(name)) {
            Ok(_) => parent.open_private_child(name)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent.create_private_child(name)?
            }
            Err(error) => return Err(error.into()),
        };
        preview.check_marker()?;
        Ok(Self { directory })
    }

    fn read_guarded(
        &self,
        id: &str,
        file: &VerifiedPrivateFile,
    ) -> Result<(&'static str, Vec<u8>)> {
        let (digest, mime) = decode_id(id)?;
        file.revalidate(MAX_MEDIA_BYTES)?;
        let before = file.handle().metadata()?;
        ensure!(
            before.len() > 0 && before.len() <= MAX_MEDIA_BYTES,
            "image is empty or too large"
        );
        let mut input = file.handle();
        input.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        input.take(MAX_MEDIA_BYTES + 1).read_to_end(&mut bytes)?;
        let after = file.handle().metadata()?;
        file.revalidate(MAX_MEDIA_BYTES)?;
        ensure!(
            before.len() == after.len()
                && before.last_write_time() == after.last_write_time()
                && bytes.len() as u64 == before.len()
                && format!("{:x}", Sha256::digest(&bytes)) == digest
                && matches_signature(mime, &bytes),
            "image integrity check failed"
        );
        Ok((mime, bytes))
    }

    pub fn read(&self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        decode_id(id)?;
        let file = self
            .directory
            .open_private_file(OsStr::new(id), MAX_MEDIA_BYTES)?;
        self.read_guarded(id, &file)
    }

    pub fn put(&self, image: &ValidatedMedia) -> Result<MediaInfo> {
        self.put_inner(image, false)
    }

    fn put_inner(&self, image: &ValidatedMedia, refuse_existing: bool) -> Result<MediaInfo> {
        let info = image.info();
        let partial_name = format!(".partial-{}", uuid::Uuid::new_v4());
        let partial = self
            .directory
            .create_deletable_private_file(OsStr::new(&partial_name))?;
        let mut output = partial.handle();
        output.write_all(&image.bytes)?;
        output.sync_all()?;
        partial.revalidate(MAX_MEDIA_BYTES)?;
        drop(partial);
        self.directory.revalidate()?;
        let source = self.directory.canonical_path().join(&partial_name);
        let target = self.directory.canonical_path().join(&info.asset_id);
        let source_wide = source
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let target_wide = target
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        // SAFETY: both UTF-16 names are under the held private directory and
        // no overwrite flag is passed. Failure leaves the partial file.
        let moved = unsafe { MoveFileExW(source_wide.as_ptr(), target_wide.as_ptr(), 0) };
        if moved == 0 {
            let error = std::io::Error::last_os_error();
            if refuse_existing || !matches!(error.raw_os_error(), Some(80 | 183)) {
                return Err(error.into());
            }
            let (mime, existing) = self.read(&info.asset_id)?;
            ensure!(
                mime == image.mime_type && existing == image.bytes,
                "existing image differs"
            );
            let partial = self
                .directory
                .open_deletable_private_file(OsStr::new(&partial_name), MAX_MEDIA_BYTES)?;
            let mut input = partial.handle();
            input.seek(SeekFrom::Start(0))?;
            let mut data = Vec::new();
            input.take(MAX_MEDIA_BYTES + 1).read_to_end(&mut data)?;
            ensure!(data == image.bytes, "partial image changed");
            partial.revalidate(MAX_MEDIA_BYTES)?;
            partial.delete_after_close()?;
        }
        let (mime, existing) = self.read(&info.asset_id)?;
        ensure!(
            mime == image.mime_type && existing == image.bytes,
            "published image differs"
        );
        Ok(info)
    }

    pub(crate) fn is_missing(&self, id: &str) -> Result<bool> {
        decode_id(id)?;
        self.directory.revalidate()?;
        match std::fs::symlink_metadata(self.directory.canonical_path().join(id)) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn restore_missing(
        &self,
        id: &str,
        mime: &str,
        size: usize,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let (_, id_mime) = decode_id(id)?;
        let (mime, _) = media_type(mime).context("unsupported media type")?;
        ensure!(
            mime == id_mime
                && size == bytes.len()
                && !bytes.is_empty()
                && bytes.len() <= MAX_MEDIA_BYTES as usize
                && matches_signature(mime, &bytes),
            "replacement image does not match recorded metadata"
        );
        let image = ValidatedMedia {
            mime_type: mime,
            bytes,
        };
        ensure!(
            image.info().asset_id == id && self.is_missing(id)?,
            "replacement image differs or already exists"
        );
        self.put_inner(&image, true)?;
        Ok(())
    }

    pub(crate) fn inspect(&self, id: &str, remaining_bytes: u64) -> (MediaInspection, u64) {
        if decode_id(id).is_err() {
            return (MediaInspection::InvalidOrUnavailable, 0);
        }
        let metadata = match std::fs::symlink_metadata(self.directory.canonical_path().join(id)) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (MediaInspection::Missing, 0);
            }
            Err(_) => return (MediaInspection::InvalidOrUnavailable, 0),
        };
        let size = metadata.len();
        if !metadata.is_file()
            || metadata.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                != 0
            || size == 0
            || size > MAX_MEDIA_BYTES
        {
            return (MediaInspection::InvalidOrUnavailable, 0);
        }
        if size > remaining_bytes {
            return (MediaInspection::BudgetExceeded, 0);
        }
        let result = match self.read(id) {
            Ok((mime, bytes)) => MediaInspection::Valid {
                mime,
                size: bytes.len(),
            },
            Err(_) => MediaInspection::InvalidOrUnavailable,
        };
        (result, size)
    }

    pub(crate) fn inspect_names(&self, limit: usize) -> Result<(Vec<Option<String>>, bool)> {
        self.directory.revalidate()?;
        let mut names = Vec::new();
        for entry in std::fs::read_dir(self.directory.canonical_path())? {
            if names.len() == limit {
                return Ok((names, true));
            }
            let name = entry?.file_name();
            names.push(
                name.to_str()
                    .filter(|name| decode_id(name).is_ok())
                    .map(str::to_owned),
            );
        }
        self.directory.revalidate()?;
        Ok((names, false))
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        decode_id(id)?;
        let file = match self
            .directory
            .open_deletable_private_file(OsStr::new(id), MAX_MEDIA_BYTES)
        {
            Ok(file) => file,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        self.read_guarded(id, &file)?;
        file.revalidate(MAX_MEDIA_BYTES)?;
        file.delete_after_close()
    }

    pub fn externalize_update(
        &self,
        update: &serde_json::Value,
    ) -> Result<(serde_json::Value, Vec<MediaInfo>)> {
        transform_update_media(update, |media| self.put(media))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_images_are_reused_verified_and_removed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let preview = crate::windows_preview::WindowsPreviewDirectory::create_path(
            &temp.path().join("preview"),
        )?;
        let media = MediaStore::open(&preview)?;
        let image = ValidatedMedia {
            mime_type: "image/png",
            bytes: b"\x89PNG\r\n\x1a\nsynthetic".to_vec(),
        };
        let id = media.put(&image)?.asset_id;
        assert_eq!(media.put(&image)?.asset_id, id);
        assert_eq!(media.read(&id)?.1, image.bytes);
        media.remove(&id)?;
        assert!(media.read(&id).is_err());
        Ok(())
    }
}
