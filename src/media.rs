//! Private, content-addressed conversation attachments. A file is not an authorization:
//! callers must separately verify a persisted reference before serving it.

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
#[cfg(unix)]
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
};
#[cfg(unix)]
use uuid::Uuid;

pub const MAX_IMAGE_COUNT: usize = 4;
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_IMAGES_TOTAL: usize = 6 * 1024 * 1024;
pub(crate) const MAX_MEDIA_BYTES: u64 = 12 * 1024 * 1024;
const BINARY: &str = "application/octet-stream";
const TYPES: &[(&str, &str)] = &[
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
    ("audio/wav", "wav"),
    ("audio/mpeg", "mp3"),
    ("audio/ogg", "ogg"),
    ("audio/flac", "flac"),
    ("audio/webm", "webm"),
    ("audio/mp4", "m4a"),
    (BINARY, "bin"),
];

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageInput {
    pub mime_type: String,
    pub data: String,
}

pub struct ValidatedMedia {
    mime_type: &'static str,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub asset_id: String,
    pub mime_type: &'static str,
    pub size: usize,
}

fn media_type(mime: &str) -> Option<(&'static str, &'static str)> {
    TYPES.iter().copied().find(|(kind, _)| *kind == mime)
}

fn image_type(mime: &str) -> Result<(&'static str, &'static str)> {
    media_type(mime)
        .filter(|(kind, _)| kind.starts_with("image/"))
        .context("unsupported image type")
}

fn matches_signature(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "audio/wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "audio/mpeg" => {
            bytes.starts_with(b"ID3")
                || matches!(bytes, [0xff, second, ..] if second & 0xe0 == 0xe0)
        }
        "audio/ogg" => bytes.starts_with(b"OggS"),
        "audio/flac" => bytes.starts_with(b"fLaC"),
        "audio/webm" => bytes.starts_with(b"\x1a\x45\xdf\xa3"),
        "audio/mp4" => bytes.get(4..8) == Some(b"ftyp"),
        BINARY => true,
        _ => false,
    }
}

/// Validate canonical base64, the declared type, signatures and limits before
/// persisting an attachment or sending it to the agent.
pub fn validate_images(inputs: &[ImageInput]) -> Result<Vec<ValidatedMedia>> {
    ensure!(inputs.len() <= MAX_IMAGE_COUNT, "too many images");
    let mut total = 0;
    let mut images = Vec::with_capacity(inputs.len());
    for input in inputs {
        let (mime_type, _) = image_type(&input.mime_type)?;
        ensure!(
            input.data.len() <= MAX_IMAGE_BYTES.div_ceil(3) * 4,
            "image exceeds the size limit"
        );
        let bytes = BASE64.decode(&input.data).context("invalid image base64")?;
        total += bytes.len();
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_IMAGE_BYTES && total <= MAX_IMAGES_TOTAL,
            "image attachments exceed the size limit"
        );
        ensure!(
            BASE64.encode(&bytes) == input.data,
            "noncanonical image base64"
        );
        ensure!(
            matches_signature(mime_type, &bytes),
            "image type does not match its contents"
        );
        images.push(ValidatedMedia { mime_type, bytes });
    }
    Ok(images)
}

/// Replace inline legacy image bytes only in the response representation.
/// The source JSONL and its raw SQLite copy are never modified.
pub fn sanitize_legacy_images(value: &mut serde_json::Value, position: i64) -> Result<()> {
    fn visit(
        value: &mut serde_json::Value,
        position: i64,
        pointer: &str,
        count: &mut usize,
    ) -> Result<()> {
        match value {
            serde_json::Value::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    visit(item, position, &format!("{pointer}/{index}"), count)?;
                }
            }
            serde_json::Value::Object(object) => {
                let is_image = object
                    .get("mimeType")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|mime| image_type(mime).is_ok())
                    && object
                        .get("data")
                        .and_then(serde_json::Value::as_str)
                        .is_some();
                if is_image {
                    *count += 1;
                    ensure!(
                        *count <= 256
                            && !pointer.is_empty()
                            && pointer.len() <= 2048
                            && !pointer.chars().any(char::is_control),
                        "legacy image references exceed limits"
                    );
                    let data = object
                        .get("data")
                        .and_then(serde_json::Value::as_str)
                        .unwrap();
                    let hash = format!("{:x}", Sha256::digest(data.as_bytes()));
                    object.remove("data");
                    object.remove("assetId");
                    object.insert(
                        "legacyImage".into(),
                        serde_json::json!({"position":position,"pointer":pointer,"contentHash":hash}),
                    );
                } else {
                    for (key, item) in object.iter_mut() {
                        let part = key.replace('~', "~0").replace('/', "~1");
                        visit(item, position, &format!("{pointer}/{part}"), count)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    ensure!(position > 0, "invalid legacy image position");
    let mut count = 0;
    visit(value, position, "", &mut count)
}

pub fn legacy_image_bytes(
    event: &serde_json::Value,
    pointer: &str,
    content_hash: &str,
) -> Result<(&'static str, Vec<u8>)> {
    ensure!(
        pointer.starts_with('/')
            && pointer.len() <= 2048
            && !pointer.chars().any(char::is_control)
            && content_hash.len() == 64
            && content_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid legacy image pointer"
    );
    let image = event
        .pointer(pointer)
        .and_then(serde_json::Value::as_object)
        .context("legacy image not found")?;
    let mime = image_type(
        image
            .get("mimeType")
            .and_then(serde_json::Value::as_str)
            .context("legacy image has no MIME type")?,
    )?
    .0;
    let data = image
        .get("data")
        .and_then(serde_json::Value::as_str)
        .context("legacy image has no data")?;
    ensure!(
        format!("{:x}", Sha256::digest(data.as_bytes())) == content_hash,
        "legacy image reference changed"
    );
    ensure!(
        data.len() <= (MAX_MEDIA_BYTES as usize).div_ceil(3) * 4,
        "legacy image exceeds limit"
    );
    let bytes = BASE64.decode(data).context("invalid legacy image base64")?;
    ensure!(
        !bytes.is_empty()
            && bytes.len() <= MAX_MEDIA_BYTES as usize
            && BASE64.encode(&bytes) == data
            && matches_signature(mime, &bytes),
        "legacy image failed validation"
    );
    Ok((mime, bytes))
}

impl ValidatedMedia {
    pub fn info(&self) -> MediaInfo {
        let (_, extension) = media_type(self.mime_type).expect("validated media type");
        MediaInfo {
            asset_id: format!("{:x}.{extension}", Sha256::digest(&self.bytes)),
            mime_type: self.mime_type,
            size: self.bytes.len(),
        }
    }

    pub fn prompt_block(&self) -> serde_json::Value {
        serde_json::json!({"type":"image","mimeType":self.mime_type,"data":BASE64.encode(&self.bytes)})
    }
}

/// Apply the same attachment normalization for storage and replay comparison.
/// Unknown audio and image MIME types may be saved only as opaque downloads.
#[cfg(any(unix, windows))]
fn transform_update_media(
    update: &serde_json::Value,
    mut accept: impl FnMut(&ValidatedMedia) -> Result<MediaInfo>,
) -> Result<(serde_json::Value, Vec<MediaInfo>)> {
    use serde_json::{Map, Value};

    fn externalize(
        object: &mut Map<String, Value>,
        key: &str,
        mime: &'static str,
        media: &mut Vec<MediaInfo>,
        total: &mut usize,
        accept: &mut impl FnMut(&ValidatedMedia) -> Result<MediaInfo>,
    ) -> Result<()> {
        let data = object.get(key).and_then(Value::as_str);
        let valid = data.and_then(|data| {
            let remaining = MAX_MEDIA_BYTES as usize - *total;
            if media.len() >= MAX_IMAGE_COUNT || data.len() > remaining.div_ceil(3) * 4 {
                return None;
            }
            let bytes = BASE64.decode(data).ok()?;
            (!bytes.is_empty()
                && bytes.len() <= remaining
                && BASE64.encode(&bytes) == data
                && matches_signature(mime, &bytes))
            .then_some(bytes)
        });
        object.remove(key);
        // Never retain an asset ID supplied by an agent as a verified reference.
        object.remove("assetId");
        object.remove("assetMimeType");
        object.remove("mediaUnavailable");
        let Some(bytes) = valid else {
            object.insert("mediaUnavailable".into(), Value::Bool(true));
            return Ok(());
        };
        *total += bytes.len();
        let info = accept(&ValidatedMedia {
            mime_type: mime,
            bytes,
        })?;
        object.insert("assetId".into(), Value::String(info.asset_id.clone()));
        if object.get("mimeType").and_then(Value::as_str) != Some(info.mime_type) {
            object.insert("assetMimeType".into(), Value::String(info.mime_type.into()));
        }
        media.push(info);
        Ok(())
    }

    fn visit(
        value: &mut Value,
        media: &mut Vec<MediaInfo>,
        total: &mut usize,
        accept: &mut impl FnMut(&ValidatedMedia) -> Result<MediaInfo>,
    ) -> Result<()> {
        match value {
            Value::Array(items) => {
                for item in items {
                    visit(item, media, total, accept)?;
                }
            }
            Value::Object(object) => {
                match object.get("type").and_then(Value::as_str) {
                    Some(kind @ ("image" | "audio")) => {
                        let mime = object
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .and_then(media_type)
                            .filter(|(mime, _)| {
                                mime.split_once('/')
                                    .is_some_and(|(prefix, _)| prefix == kind)
                            })
                            .map_or(BINARY, |(mime, _)| mime);
                        externalize(object, "data", mime, media, total, accept)?;
                        return Ok(());
                    }
                    Some("resource") => {
                        if let Some(resource) =
                            object.get_mut("resource").and_then(Value::as_object_mut)
                            && (resource.contains_key("blob") || resource.contains_key("assetId"))
                        {
                            externalize(resource, "blob", BINARY, media, total, accept)?;
                            return Ok(());
                        }
                    }
                    _ => {}
                }
                for item in object.values_mut() {
                    visit(item, media, total, accept)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut result = update.clone();
    let mut media = Vec::new();
    visit(&mut result, &mut media, &mut 0, &mut accept)?;
    Ok((result, media))
}

#[cfg(any(unix, windows))]
pub(crate) fn canonicalize_update_media(update: &serde_json::Value) -> Result<serde_json::Value> {
    Ok(transform_update_media(update, |media| Ok(media.info()))?.0)
}

#[cfg(any(unix, windows))]
pub(crate) fn decode_id(id: &str) -> Result<(&str, &'static str)> {
    let (digest, extension) = id.split_once('.').context("invalid image ID")?;
    ensure!(
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid image ID"
    );
    let mime = TYPES
        .iter()
        .find_map(|(mime, suffix)| (*suffix == extension).then_some(*mime))
        .context("invalid media ID")?;
    Ok((digest, mime))
}

#[cfg(windows)]
#[path = "windows_media.rs"]
mod windows_media;
#[cfg(windows)]
pub use windows_media::MediaStore;

#[cfg(unix)]
pub struct MediaStore {
    directory: OwnedFd,
}

#[cfg(any(unix, windows))]
pub(crate) enum MediaInspection {
    Valid { mime: &'static str, size: usize },
    Missing,
    InvalidOrUnavailable,
    BudgetExceeded,
}

#[cfg(unix)]
struct TemporaryFile<'a> {
    directory: &'a OwnedFd,
    name: String,
}

#[cfg(unix)]
impl Drop for TemporaryFile<'_> {
    fn drop(&mut self) {
        let _ = fs::unlinkat(self.directory, self.name.as_str(), AtFlags::empty());
    }
}

#[cfg(unix)]
impl MediaStore {
    /// Open or create media beneath the already open, private app directory.
    /// Every subsequent operation is relative to the open directory handle.
    pub fn open(root: &File) -> Result<Self> {
        Self::open_inner(root, || Ok(()))
    }

    fn open_inner(root: &File, after_open: impl FnOnce() -> Result<()>) -> Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        crate::store::verify_open_data_directory(root, true)?;
        match fs::mkdirat(root, "media", Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let directory = fs::openat(root, "media", flags, Mode::empty())
            .context("open private media directory")?;
        Self::verify_directory_before_protecting(&directory)?;
        after_open()?;
        crate::store::verify_open_data_directory(root, true)?;
        Self::verify_directory_entry(root, &directory)?;
        Self::verify_directory_before_protecting(&directory)?;
        // Tighten an owner-controlled legacy directory through its handle.
        // Never change a writable or ACL-accessible directory first.
        fs::fchmod(&directory, Mode::from_raw_mode(0o700))?;
        crate::store::verify_open_data_directory(&directory, true)?;
        Self::verify_directory_entry(root, &directory)?;
        Ok(Self { directory })
    }

    fn verify_directory_before_protecting(directory: &OwnedFd) -> Result<()> {
        let metadata = fs::fstat(directory)?;
        // SAFETY: geteuid has no preconditions.
        let user = unsafe { libc::geteuid() };
        ensure!(
            FileType::from_raw_mode(metadata.st_mode) == FileType::Directory
                && metadata.st_uid == user
                && metadata.st_mode & 0o022 == 0,
            "media directory must be owner controlled and not writable by others"
        );
        #[cfg(target_os = "macos")]
        crate::macos_acl::verify(directory, true)?;
        Ok(())
    }

    fn verify_directory_entry(root: &File, directory: &OwnedFd) -> Result<()> {
        let opened = fs::fstat(directory)?;
        let current = fs::statat(root, "media", AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            FileType::from_raw_mode(current.st_mode) == FileType::Directory
                && current.st_dev == opened.st_dev
                && current.st_ino == opened.st_ino,
            "media directory changed during initialization"
        );
        Ok(())
    }

    fn verify_private_file(file: &File) -> Result<std::fs::Metadata> {
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no preconditions.
        let user = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_file()
                && metadata.uid() == user
                && metadata.nlink() == 1
                && metadata.mode() & 0o077 == 0,
            "image file is not private or owner controlled"
        );
        #[cfg(target_os = "macos")]
        crate::macos_acl::verify(file, true)?;
        Ok(metadata)
    }

    /// Files are written privately and linked into place without replacement.
    /// A crash can leave an unreferenced file; it is not deleted automatically.
    pub fn put(&self, image: &ValidatedMedia) -> Result<MediaInfo> {
        self.put_inner(image, false)
    }

    fn put_inner(&self, image: &ValidatedMedia, refuse_existing: bool) -> Result<MediaInfo> {
        let info = image.info();
        let id = &info.asset_id;
        let name = format!(".partial-{}", Uuid::new_v4());
        let temporary = TemporaryFile {
            directory: &self.directory,
            name,
        };
        let file = fs::openat(
            &self.directory,
            temporary.name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        let mut file = File::from(file);
        Self::verify_private_file(&file)?;
        file.write_all(&image.bytes)?;
        file.sync_all()?;
        Self::verify_private_file(&file)?;
        match fs::linkat(
            &self.directory,
            temporary.name.as_str(),
            &self.directory,
            id.as_str(),
            AtFlags::empty(),
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) if !refuse_existing => {}
            Err(error) => return Err(error.into()),
        }
        drop(file);
        drop(temporary);
        fs::fsync(&self.directory)?;
        // Verification also handles an existing, corrupted or unsafe target.
        let (mime, existing) = self.read(id)?;
        ensure!(
            mime == image.mime_type && existing == image.bytes,
            "existing image does not match"
        );
        Ok(info)
    }

    /// A missing name means no directory entry, including a symlink. An
    /// inaccessible or unrecognized entry is never reported as missing.
    pub(crate) fn is_missing(&self, id: &str) -> Result<bool> {
        decode_id(id)?;
        match fs::statat(&self.directory, id, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(false),
            Err(rustix::io::Errno::NOENT) => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    /// Restore only exact content after the caller confirms a reference.
    /// `linkat` does not replace
    /// a name that appeared after the missing-file check.
    pub(crate) fn restore_missing(
        &self,
        id: &str,
        mime: &str,
        size: usize,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.restore_missing_inner(id, mime, size, bytes, || Ok(()))
    }

    fn restore_missing_inner(
        &self,
        id: &str,
        mime: &str,
        size: usize,
        bytes: Vec<u8>,
        after_check: impl FnOnce() -> Result<()>,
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
            image.info().asset_id == id,
            "replacement image hash does not match"
        );
        ensure!(self.is_missing(id)?, "image path already exists");
        after_check()?;
        self.put_inner(&image, true)?;
        Ok(())
    }

    /// Move attachments out of an ACP update before it is stored or broadcast.
    pub fn externalize_update(
        &self,
        update: &serde_json::Value,
    ) -> Result<(serde_json::Value, Vec<MediaInfo>)> {
        transform_update_media(update, |media| self.put(media))
    }

    /// Verify ownership, file type, link count, size and hash each time. The
    /// caller must check that this ID belongs to the requested session first.
    pub fn read(&self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        self.read_limited(id, MAX_MEDIA_BYTES)
    }

    fn read_limited(&self, id: &str, limit: u64) -> Result<(&'static str, Vec<u8>)> {
        let (digest, mime) = decode_id(id)?;
        let fd = fs::openat(
            &self.directory,
            id,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        let before = Self::verify_private_file(&file)?;
        ensure!(
            before.len() > 0 && before.len() <= MAX_MEDIA_BYTES && before.len() <= limit,
            "image file is unsafe or too large"
        );
        let mut bytes = Vec::new();
        (&file).take(limit).read_to_end(&mut bytes)?;
        let after = Self::verify_private_file(&file)?;
        ensure!(
            before.dev() == after.dev()
                && before.ino() == after.ino()
                && before.len() == after.len()
                && before.mtime() == after.mtime()
                && before.mtime_nsec() == after.mtime_nsec()
                && before.ctime() == after.ctime()
                && before.ctime_nsec() == after.ctime_nsec(),
            "image changed while reading"
        );
        ensure!(
            bytes.len() as u64 == before.len()
                && format!("{:x}", Sha256::digest(&bytes)) == digest
                && matches_signature(mime, &bytes),
            "image integrity check failed"
        );
        Ok((mime, bytes))
    }

    pub(crate) fn inspect(&self, id: &str, remaining_bytes: u64) -> (MediaInspection, u64) {
        if decode_id(id).is_err() {
            return (MediaInspection::InvalidOrUnavailable, 0);
        }
        let stat = match fs::statat(&self.directory, id, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) => return (MediaInspection::Missing, 0),
            Err(_) => return (MediaInspection::InvalidOrUnavailable, 0),
        };
        let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || size == 0
            || size > MAX_MEDIA_BYTES
        {
            return (MediaInspection::InvalidOrUnavailable, 0);
        }
        if size > remaining_bytes {
            return (MediaInspection::BudgetExceeded, 0);
        }
        let result = match self.read_limited(id, size) {
            Ok((mime, bytes)) => MediaInspection::Valid {
                mime,
                size: bytes.len(),
            },
            Err(_) => MediaInspection::InvalidOrUnavailable,
        };
        (result, size)
    }

    pub(crate) fn inspect_names(&self, limit: usize) -> Result<(Vec<Option<String>>, bool)> {
        let mut directory = Dir::read_from(&self.directory)?;
        let mut names = Vec::new();
        while let Some(entry) = directory.read() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if names.len() == limit {
                return Ok((names, true));
            }
            let name = std::str::from_utf8(name)
                .ok()
                .filter(|name| decode_id(name).is_ok())
                .map(str::to_owned);
            names.push(name);
        }
        Ok((names, false))
    }

    /// Remove a specifically queued image only after integrity verification.
    /// Missing files are already removed; unsafe replacements are left alone.
    pub fn remove(&self, id: &str) -> Result<()> {
        decode_id(id)?;
        let before = match fs::statat(&self.directory, id, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        self.read(id)?;
        let after = fs::statat(&self.directory, id, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            before.st_dev == after.st_dev
                && before.st_ino == after.st_ino
                && before.st_size == after.st_size
                && FileType::from_raw_mode(after.st_mode) == FileType::RegularFile,
            "image changed before deletion"
        );
        fs::unlinkat(&self.directory, id, AtFlags::empty())?;
        fs::fsync(&self.directory)?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::tempdir;

    fn png() -> ImageInput {
        ImageInput {
            mime_type: "image/png".into(),
            data: BASE64.encode(b"\x89PNG\r\n\x1a\nsynthetic"),
        }
    }

    fn open_media(temp: &tempfile::TempDir) -> Result<MediaStore> {
        MediaStore::open(&File::open(temp.path())?)
    }

    fn private_tempdir() -> Result<tempfile::TempDir> {
        let temp = tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(temp)
    }

    #[test]
    fn stores_audio_and_opaque_resource_bytes_and_drops_unusable_payloads() -> Result<()> {
        use serde_json::json;
        let temp = private_tempdir()?;
        let media = open_media(&temp)?;
        let payload = b"<svg>synthetic opaque resource</svg>";
        let wav = b"RIFF\x00\x00\x00\x00WAVEsynthetic";
        let update = json!({"content":[
            {"type":"audio","mimeType":"audio/wav","data":BASE64.encode(wav)},
            {"type":"resource","resource":{"mimeType":"text/html","blob":BASE64.encode(payload)}},
            {"type":"image","mimeType":"image/png","data":"invalid","assetId":"unverified"},
        ]});
        let (stored, refs) = media.externalize_update(&update)?;
        assert_eq!(refs.len(), 2);
        assert_eq!(media.read(&refs[0].asset_id)?, ("audio/wav", wav.to_vec()));
        assert_eq!(media.read(&refs[1].asset_id)?, (BINARY, payload.to_vec()));
        assert!(stored.pointer("/content/0/data").is_none());
        assert!(stored.pointer("/content/1/resource/blob").is_none());
        assert_eq!(stored["content"][1]["resource"]["assetMimeType"], BINARY);
        assert_eq!(stored["content"][2]["mediaUnavailable"], true);
        assert!(stored.pointer("/content/2/assetId").is_none());
        assert_eq!(canonicalize_update_media(&update)?, stored);
        Ok(())
    }

    #[test]
    fn restore_never_replaces_a_file_created_after_the_missing_check() -> Result<()> {
        let temp = private_tempdir()?;
        let media = open_media(&temp)?;
        let image = validate_images(&[png()])?.remove(0);
        let info = image.info();
        let path = temp.path().join("media").join(&info.asset_id);
        let bytes = image.bytes.clone();
        assert!(
            media
                .restore_missing_inner(&info.asset_id, info.mime_type, info.size, bytes, || {
                    std::fs::write(&path, b"other file")?;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(std::fs::read(path)?, b"other file");
        Ok(())
    }

    #[test]
    fn rejects_invalid_types_signatures_base64_and_limits() {
        assert!(validate_images(&[png()]).is_ok());
        assert!(
            validate_images(&[ImageInput {
                mime_type: "image/svg+xml".into(),
                data: png().data
            }])
            .is_err()
        );
        assert!(
            validate_images(&[ImageInput {
                mime_type: "image/jpeg".into(),
                data: png().data
            }])
            .is_err()
        );
        assert!(
            validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: "abcd@@".into()
            }])
            .is_err()
        );
        assert!(validate_images(&[png(), png(), png(), png(), png()]).is_err());
        assert!(
            validate_images(&[ImageInput {
                mime_type: "image/png".into(),
                data: BASE64.encode(vec![0_u8; MAX_IMAGE_BYTES + 1])
            }])
            .is_err()
        );
    }

    #[test]
    fn private_content_addressed_files_refuse_tampering_and_links() -> Result<()> {
        let temp = private_tempdir()?;
        let media = open_media(&temp)?;
        let image = validate_images(&[png()])?.pop().unwrap();
        let first = media.put(&image)?;
        assert_eq!(media.put(&image)?, first);
        assert_eq!(media.read(&first.asset_id)?.1, image.bytes);
        assert!(media.read("../outside.png").is_err());
        let path = temp.path().join("media").join(&first.asset_id);
        std::fs::write(&path, b"tampered")?;
        assert!(media.read(&first.asset_id).is_err());
        assert!(media.put(&image).is_err());
        std::fs::remove_file(&path)?;
        let outside = temp.path().join("outside");
        std::fs::write(&outside, &image.bytes)?;
        symlink(&outside, &path)?;
        assert!(media.read(&first.asset_id).is_err());
        assert!(media.put(&image).is_err());
        assert_eq!(std::fs::read(&outside)?, image.bytes);
        Ok(())
    }

    #[test]
    fn refuses_shared_writable_media_directory_without_changing_it() -> Result<()> {
        let temp = private_tempdir()?;
        let directory = temp.path().join("media");
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777))?;
        std::fs::write(directory.join("keep"), b"untouched")?;

        assert!(open_media(&temp).is_err());
        assert_eq!(std::fs::metadata(&directory)?.mode() & 0o777, 0o777);
        assert_eq!(std::fs::read(directory.join("keep"))?, b"untouched");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn refuses_media_directory_acl_before_changing_permissions() -> Result<()> {
        let temp = private_tempdir()?;
        let directory = temp.path().join("media");
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755))?;
        ensure!(
            std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(&directory)
                .status()?
                .success(),
            "could not create a synthetic ACL"
        );

        assert!(open_media(&temp).is_err());
        assert_eq!(std::fs::metadata(&directory)?.mode() & 0o777, 0o755);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn refuses_image_acl_for_reads_reuse_and_removal() -> Result<()> {
        let temp = private_tempdir()?;
        let media = open_media(&temp)?;
        let image = validate_images(&[png()])?.pop().unwrap();
        let saved = media.put(&image)?;
        let path = temp.path().join("media").join(&saved.asset_id);
        ensure!(
            std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(&path)
                .status()?
                .success(),
            "could not create a synthetic ACL"
        );

        assert!(media.read(&saved.asset_id).is_err());
        assert!(media.put(&image).is_err());
        assert!(media.remove(&saved.asset_id).is_err());
        assert_eq!(std::fs::read(&path)?, image.bytes);
        Ok(())
    }

    #[test]
    fn refuses_replaced_media_directory_before_changing_permissions() -> Result<()> {
        let temp = private_tempdir()?;
        let directory = temp.path().join("media");
        let moved = temp.path().join("original-media");
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755))?;
        let root = File::open(temp.path())?;

        let result = MediaStore::open_inner(&root, || {
            std::fs::rename(&directory, &moved)?;
            std::fs::create_dir(&directory)?;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755))?;
            std::fs::write(directory.join("keep"), b"replacement")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::metadata(&moved)?.mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(&directory)?.mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(directory.join("keep"))?, b"replacement");
        Ok(())
    }

    #[test]
    fn refuses_media_directory_made_writable_during_initialization() -> Result<()> {
        let temp = private_tempdir()?;
        let directory = temp.path().join("media");
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755))?;
        let root = File::open(temp.path())?;

        let result = MediaStore::open_inner(&root, || {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777))?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::metadata(&directory)?.mode() & 0o777, 0o777);
        Ok(())
    }

    #[test]
    fn tightens_owner_controlled_media_directory() -> Result<()> {
        let temp = private_tempdir()?;
        let directory = temp.path().join("media");
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755))?;
        let media = open_media(&temp)?;
        assert_eq!(std::fs::metadata(&directory)?.mode() & 0o777, 0o700);
        let image = validate_images(&[png()])?.pop().unwrap();
        assert_eq!(media.read(&media.put(&image)?.asset_id)?.1, image.bytes);
        Ok(())
    }
}
