//! Conservative ACL checks for the macOS development store.
//!
//! Mode bits alone do not describe macOS extended ACLs. Inspect the ACL on
//! an already opened object and fail closed if it cannot be evaluated. This
//! does not establish an OS sandbox or protect against the same user/root.

use anyhow::{Context, Result, bail, ensure};
use std::ffi::{c_int, c_void};
use std::os::fd::{AsFd, AsRawFd};
use std::ptr::NonNull;

const ACL_TYPE_EXTENDED: c_int = 0x100;
const ACL_EXTENDED_ALLOW: c_int = 1;
const ACL_EXTENDED_DENY: c_int = 2;
const ACL_MAX_ENTRIES: c_int = 128;
// sys/acl.h: list/read, search, read attributes, read xattrs, read security,
// and synchronize. Unknown bits are not assumed harmless.
const ANCESTOR_READ_ONLY: u64 = (1 << 1) | (1 << 3) | (1 << 7) | (1 << 9) | (1 << 11) | (1 << 20);

unsafe extern "C" {
    fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
    fn acl_valid(acl: *mut c_void) -> c_int;
    fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
    fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
    fn acl_get_permset_mask_np(entry: *mut c_void, mask: *mut u64) -> c_int;
    fn acl_free(acl: *mut c_void) -> c_int;
}

struct OwnedAcl(NonNull<c_void>);

impl Drop for OwnedAcl {
    fn drop(&mut self) {
        // SAFETY: `acl_get_fd_np` returned this allocation and it is freed once.
        unsafe { acl_free(self.0.as_ptr()) };
    }
}

/// `private` rejects all explicit allows, including read access; ancestors
/// may have read-only allows but no unknown or mutating permissions.
pub(crate) fn verify(fd: impl AsFd, private: bool) -> Result<()> {
    // SAFETY: the descriptor stays open for the call; ACL_TYPE_EXTENDED is
    // the macOS constant from sys/acl.h.
    let raw = unsafe { acl_get_fd_np(fd.as_fd().as_raw_fd(), ACL_TYPE_EXTENDED) };
    let Some(acl) = NonNull::new(raw) else {
        let error = std::io::Error::last_os_error();
        // On macOS an existing descriptor with no extended ACL returns ENOENT.
        if error.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(error).context("cannot inspect data path ACL");
    };
    let acl = OwnedAcl(acl);
    // SAFETY: the allocation is a live ACL returned by the OS.
    ensure!(
        unsafe { acl_valid(acl.0.as_ptr()) } == 0,
        "invalid data path ACL"
    );
    for index in 0..=ACL_MAX_ENTRIES {
        let mut entry = std::ptr::null_mut();
        // SAFETY: the ACL is live and the output pointer is valid.
        let result = unsafe { acl_get_entry(acl.0.as_ptr(), index, &mut entry) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            // Darwin returns EINVAL after the last entry, including an empty
            // ACL. `acl_valid` above has already rejected an invalid ACL.
            if error.raw_os_error() == Some(libc::EINVAL) {
                return Ok(());
            }
            return Err(error).context("cannot enumerate data path ACL");
        }
        ensure!(
            index < ACL_MAX_ENTRIES && !entry.is_null(),
            "invalid data path ACL entry"
        );
        let mut tag = 0;
        // SAFETY: the entry was returned by `acl_get_entry` and remains valid
        // while the owning ACL is alive.
        ensure!(
            unsafe { acl_get_tag_type(entry, &mut tag) } == 0,
            "cannot inspect ACL entry"
        );
        match tag {
            ACL_EXTENDED_DENY => {}
            ACL_EXTENDED_ALLOW => {
                let mut mask = 0_u64;
                // SAFETY: the entry is valid and mask points to writable memory.
                ensure!(
                    unsafe { acl_get_permset_mask_np(entry, &mut mask) } == 0,
                    "cannot inspect ACL permissions"
                );
                ensure!(
                    !private && mask & !ANCESTOR_READ_ONLY == 0,
                    "data path ACL grants access that cannot be treated as private"
                );
            }
            _ => bail!("unknown data path ACL entry"),
        }
    }
    bail!("data path ACL has too many entries")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::process::Command;
    use tempfile::tempdir;

    #[test]
    fn permits_read_only_ancestor_acl_but_rejects_private_or_mutating_allow() -> Result<()> {
        let temp = tempdir()?;
        let fd = File::open(temp.path())?;
        verify(&fd, true)?;
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(temp.path())
                .status()?
                .success(),
            "could not create synthetic read ACL"
        );
        verify(&fd, false)?;
        assert!(verify(&fd, true).is_err());
        ensure!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow delete_child"])
                .arg(temp.path())
                .status()?
                .success(),
            "could not create synthetic write ACL"
        );
        assert!(verify(&fd, false).is_err());
        Ok(())
    }
}
