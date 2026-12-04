//! Conservative DACL inspection for Windows preview storage. Native behavior
//! and compatibility with ordinary Windows installations remain unverified.

use crate::windows_acl_policy::{self, Entry};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    os::windows::{
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_TOKEN, ERROR_SUCCESS, LocalFree},
    Security::{
        ACL,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetSecurityDescriptorLength, GetSecurityDescriptorOwner, GetTokenInformation, IsValidAcl,
        IsValidSecurityDescriptor, OWNER_SECURITY_INFORMATION, SE_SELF_RELATIVE,
        SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
};

struct Descriptor(*mut std::ffi::c_void);

impl Drop for Descriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: GetSecurityInfo returned this allocation and no borrow
            // survives the descriptor guard.
            unsafe { LocalFree(self.0) };
        }
    }
}

/// A descriptor for creating a new user-private directory. This creates no
/// files and does not validate the target path or its parent by itself.
pub struct PrivateDirectorySecurity {
    descriptor: Descriptor,
}

impl PrivateDirectorySecurity {
    /// Construct and check a protected inheritable DACL for the effective
    /// user, SYSTEM, and built-in administrators. Shared service accounts are
    /// rejected. All native behavior still requires Windows validation.
    pub fn for_effective_user() -> Result<Self> {
        let user = effective_user_sid()?;
        let sid = windows_acl_policy::account_sid_string(&user)
            .context("unsupported effective user SID")?;
        let sddl = format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        let wide = sddl.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let mut descriptor = ptr::null_mut();
        // SAFETY: wide is NUL-terminated and descriptor is a live output slot.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error())
                .context("create private directory descriptor");
        }
        let descriptor = Descriptor(descriptor);
        ensure!(
            !descriptor.0.is_null(),
            "missing private directory descriptor"
        );
        let mut owner = ptr::null_mut();
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut present = 0;
        let mut defaulted = 0;
        // SAFETY: the descriptor came from the successful conversion and the
        // remaining arguments are live output slots.
        ensure!(
            unsafe { GetSecurityDescriptorOwner(descriptor.0, &mut owner, &mut defaulted) } != 0,
            "private directory owner unavailable"
        );
        // SAFETY: same valid descriptor and live output slots.
        ensure!(
            unsafe {
                GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)
            } != 0
                && present != 0,
            "private directory DACL unavailable"
        );
        verify_descriptor(&descriptor, owner, dacl, &user, Scope::Private)?;
        Ok(Self { descriptor })
    }

    /// Provide the Windows security attributes only for the callback's
    /// duration. Calling OS creation APIs still requires a separately secured
    /// parent and path; these attributes alone are not a filesystem boundary.
    pub fn with_attributes<T>(&self, operation: impl FnOnce(&SECURITY_ATTRIBUTES) -> T) -> T {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: 0,
        };
        operation(&attributes)
    }
}

pub(crate) fn effective_user_sid() -> Result<Vec<u8>> {
    let mut token = ptr::null_mut();
    // SAFETY: the pseudo-handles are valid for the current thread/process and
    // token is a live output slot. Check for thread impersonation first.
    let thread_ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
    if thread_ok == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NO_TOKEN as i32) {
            return Err(error).context("inspect thread token");
        }
        // SAFETY: current process pseudo-handle and output slot are valid.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(std::io::Error::last_os_error()).context("inspect process token");
        }
    }
    ensure!(!token.is_null(), "token handle is unavailable");
    // SAFETY: a successful Open*Token call returned a newly owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token.cast()) };
    let mut required = 0u32;
    // SAFETY: a null buffer and zero length are the documented size query.
    let initial = unsafe {
        GetTokenInformation(
            token.as_raw_handle().cast(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut required,
        )
    };
    ensure!(
        initial == 0
            && std::io::Error::last_os_error().raw_os_error()
                == Some(ERROR_INSUFFICIENT_BUFFER as i32),
        "token user size is unavailable"
    );
    let length = required as usize;
    ensure!(
        (std::mem::size_of::<TOKEN_USER>()..=65536).contains(&length),
        "invalid token user size"
    );
    let words = length.div_ceil(std::mem::size_of::<usize>());
    let mut storage = vec![0usize; words];
    let mut written = 0u32;
    // SAFETY: storage is aligned, writable, and at least required bytes long;
    // token is a valid handle and written is an output slot.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle().cast(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            required,
            &mut written,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error()).context("read token user");
    }
    let written = written as usize;
    ensure!(
        (std::mem::size_of::<TOKEN_USER>()..=length).contains(&written),
        "invalid token user response"
    );
    // SAFETY: TOKEN_USER was initialized by the successful call in aligned
    // storage and the response was checked to contain its fixed structure.
    let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
    // SAFETY: the initialized storage covers at least written bytes.
    let bytes = unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), written) };
    Ok(
        windows_acl_policy::sid_at_address(bytes, user.User.Sid as usize)
            .context("invalid token user SID")?
            .to_vec(),
    )
}

/// Inspect an already-open directory DACL against the current effective user.
/// The file must have READ_CONTROL access and have been opened without following a
/// reparse point. This does not validate ancestors, creation, future ACL
/// changes, hard links, or access by administrators and SYSTEM; it does not
/// enable preview storage on its own.
pub fn verify_private_directory(file: &File) -> Result<()> {
    let expected_user = effective_user_sid()?;
    verify_directory_for_user(file, &expected_user, Scope::Private)
}

/// Read-only DACL check for an already-open ancestor. Read/traverse grants to
/// other users may be accepted; write, delete, owner, and DACL grants are not.
/// An unknown owner or unsupported ACL is rejected. This is not a complete
/// path or mount race defense, and is not yet connected to preview storage.
pub fn verify_directory_ancestor(file: &File) -> Result<()> {
    let expected_user = effective_user_sid()?;
    verify_directory_for_user(file, &expected_user, Scope::Ancestor)
}

/// Special root policy used only for the held local drive root.
pub(crate) fn verify_drive_root(file: &File) -> Result<()> {
    let expected_user = effective_user_sid()?;
    verify_directory_for_user(file, &expected_user, Scope::DriveRoot)
}

/// Check a file's current DACL, including an inherited DACL. Callers must
/// separately verify and retain its parent chain throughout all file use.
pub fn verify_private_file(file: &File) -> Result<()> {
    let expected_user = effective_user_sid()?;
    verify_for_user(file, &expected_user, Scope::PrivateFile)
}

#[derive(Clone, Copy)]
enum Scope {
    Private,
    Ancestor,
    DriveRoot,
    PrivateFile,
}

fn verify_directory_for_user(file: &File, expected_user: &[u8], scope: Scope) -> Result<()> {
    verify_for_user(file, expected_user, scope)
}

fn verify_for_user(file: &File, expected_user: &[u8], scope: Scope) -> Result<()> {
    let metadata = file.metadata()?;
    ensure!(
        (match scope {
            Scope::PrivateFile => metadata.is_file(),
            _ => metadata.is_dir(),
        }) && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "data item must be opened without a reparse point and have the expected type"
    );
    let mut owner = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: all output pointers refer to initialized local pointer slots;
    // file owns the valid handle. The returned allocation is freed below.
    let error = unsafe {
        GetSecurityInfo(
            file.as_raw_handle().cast(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if error != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(error as i32)).context("read directory DACL");
    }
    let guard = Descriptor(descriptor);
    verify_descriptor(&guard, owner, dacl, expected_user, scope)
}

fn verify_descriptor(
    guard: &Descriptor,
    owner: *mut std::ffi::c_void,
    dacl: *mut ACL,
    expected_user: &[u8],
    scope: Scope,
) -> Result<()> {
    ensure!(!guard.0.is_null(), "missing security descriptor");
    // SAFETY: the descriptor was returned by a successful Windows API call.
    ensure!(
        unsafe { IsValidSecurityDescriptor(guard.0) } != 0,
        "invalid security descriptor"
    );
    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: the descriptor and output slots are live for this call.
    ensure!(
        unsafe { GetSecurityDescriptorControl(guard.0, &mut control, &mut revision) } != 0,
        "security descriptor control unavailable"
    );
    ensure!(
        control & SE_SELF_RELATIVE != 0,
        "absolute security descriptor unsupported"
    );
    // SAFETY: the validated, self-relative descriptor is still owned by guard.
    let length = unsafe { GetSecurityDescriptorLength(guard.0) } as usize;
    ensure!(
        (20..=1024 * 1024).contains(&length),
        "security descriptor size is invalid"
    );
    // SAFETY: Windows returned a self-relative allocation of the
    // validated descriptor length; guard keeps it alive throughout the reads.
    let bytes = unsafe { std::slice::from_raw_parts(guard.0.cast::<u8>(), length) };
    let owner =
        windows_acl_policy::sid_at_address(bytes, owner as usize).context("invalid owner SID")?;
    if dacl.is_null() {
        bail!("data directory DACL is null");
    }
    ensure!(
        (dacl as usize).is_multiple_of(std::mem::align_of::<ACL>()),
        "unaligned DACL"
    );
    let header =
        windows_acl_policy::range_at_address(bytes, dacl as usize, std::mem::size_of::<ACL>())
            .context("DACL header outside descriptor")?;
    let acl_size = usize::from(u16::from_le_bytes([header[2], header[3]]));
    let count = usize::from(u16::from_le_bytes([header[4], header[5]]));
    ensure!(
        (std::mem::size_of::<ACL>()..=65535).contains(&acl_size) && count <= 64,
        "invalid DACL size"
    );
    let acl_bytes = windows_acl_policy::range_at_address(bytes, dacl as usize, acl_size)
        .context("DACL outside descriptor")?;
    // SAFETY: the ACL header and its stated size were bounded inside the
    // descriptor; Windows validates its internal ACE layout before enumeration.
    ensure!(unsafe { IsValidAcl(dacl) } != 0, "invalid DACL");
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let mut ace = ptr::null_mut();
        // SAFETY: dacl has been bounded and validated, and ace is an output slot.
        ensure!(
            unsafe { GetAce(dacl, index as u32, &mut ace) } != 0,
            "DACL entry unavailable"
        );
        let ace_header = windows_acl_policy::range_at_address(acl_bytes, ace as usize, 4)
            .context("DACL entry header outside ACL")?;
        let ace_size = usize::from(u16::from_le_bytes([ace_header[2], ace_header[3]]));
        ensure!(ace_size >= 16, "DACL entry is too small");
        let ace_bytes = windows_acl_policy::range_at_address(acl_bytes, ace as usize, ace_size)
            .context("DACL entry outside ACL")?;
        // Only ACCESS_ALLOWED_ACE has the simple mask/SID layout below.
        ensure!(ace_bytes[0] == 0, "unsupported DACL entry type");
        let mask = u32::from_le_bytes(ace_bytes[4..8].try_into()?);
        let sid = &ace_bytes[8..];
        ensure!(
            windows_acl_policy::sid_length(sid) == Some(sid.len()),
            "invalid DACL entry SID"
        );
        entries.push(Entry {
            kind: ace_bytes[0],
            flags: ace_bytes[1],
            mask,
            sid,
        });
    }
    match scope {
        Scope::Private => {
            windows_acl_policy::validate(expected_user, owner, control, Some(&entries))
        }
        Scope::Ancestor => {
            windows_acl_policy::validate_ancestor(expected_user, owner, control, Some(&entries))
        }
        Scope::DriveRoot => {
            windows_acl_policy::validate_drive_root(expected_user, owner, control, Some(&entries))
        }
        Scope::PrivateFile => {
            windows_acl_policy::validate_private_file(expected_user, owner, control, Some(&entries))
        }
    }
    .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
        path::Path,
    };
    use windows_sys::Win32::{
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateDirectoryW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, SECURITY_IDENTIFICATION,
        },
    };

    fn sid_string(sid: &[u8]) -> Result<String> {
        ensure!(
            windows_acl_policy::sid_length(sid) == Some(sid.len()),
            "invalid test SID"
        );
        let authority = sid[2..8]
            .iter()
            .fold(0u64, |value, byte| value * 256 + u64::from(*byte));
        let authority = if authority < (1u64 << 32) {
            authority.to_string()
        } else {
            format!("0x{authority:012X}")
        };
        let mut text = format!("S-{}-{authority}", sid[0]);
        for number in sid[8..].as_chunks::<4>().0 {
            text.push_str(&format!("-{}", u32::from_le_bytes(*number)));
        }
        Ok(text)
    }

    fn create_with_dacl(path: &Path, sddl: &str) -> Result<()> {
        let wide_sddl = sddl.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let mut descriptor = ptr::null_mut();
        // SAFETY: the NUL-terminated input and output slot are valid.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("create test descriptor");
        }
        let descriptor = Descriptor(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        let wide_path = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        // SAFETY: path and security attributes are live for the duration of
        // this call, and the path is under a new test-only temporary directory.
        if unsafe { CreateDirectoryW(wide_path.as_ptr(), &attributes) } == 0 {
            return Err(std::io::Error::last_os_error()).context("create test directory");
        }
        Ok(())
    }

    fn open_directory(path: &Path) -> Result<File> {
        Ok(std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)?)
    }

    #[test]
    fn private_directory_acl_accepts_only_explicit_trusted_grants() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let user = effective_user_sid()?;
        let sid = sid_string(&user)?;
        let allowed = format!("(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        let generated = temp.path().join("generated");
        let security = PrivateDirectorySecurity::for_effective_user()?;
        let generated_path = generated
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        // SAFETY: the test path is a new child of a test-only temporary
        // directory, and the callback keeps its security descriptor alive.
        let created = security.with_attributes(|attributes| unsafe {
            CreateDirectoryW(generated_path.as_ptr(), attributes)
        });
        if created == 0 {
            return Err(std::io::Error::last_os_error()).context("create generated test directory");
        }
        verify_private_directory(&open_directory(&generated)?)?;
        let generated_file = generated.join("private-file");
        std::fs::write(&generated_file, b"synthetic private file")?;
        verify_private_file(&open_directory(&generated_file)?)?;
        let private = temp.path().join("private");
        create_with_dacl(&private, &format!("O:{sid}D:P{allowed}"))?;
        let private = open_directory(&private)?;
        verify_private_directory(&private)?;
        let other = [1, 1, 0, 0, 0, 0, 0, 5, 19, 0, 0, 0];
        assert!(verify_directory_for_user(&private, &other, Scope::Private).is_err());
        drop(private);

        let shared = temp.path().join("shared");
        create_with_dacl(&shared, &format!("O:{sid}D:P{allowed}(A;OICI;FR;;;WD)"))?;
        assert!(verify_private_directory(&open_directory(&shared)?).is_err());
        verify_directory_ancestor(&open_directory(&shared)?)?;
        let writable = temp.path().join("writable");
        create_with_dacl(&writable, &format!("O:{sid}D:P{allowed}(A;OICI;0x2;;;WD)"))?;
        assert!(verify_directory_ancestor(&open_directory(&writable)?).is_err());
        let root_like = temp.path().join("root-like");
        create_with_dacl(&root_like, &format!("O:{sid}D:P{allowed}(A;CI;0x4;;;BU)"))?;
        verify_drive_root(&open_directory(&root_like)?)?;
        assert!(verify_directory_ancestor(&open_directory(&root_like)?).is_err());
        assert!(verify_private_directory(&open_directory(&root_like)?).is_err());
        let inherited = temp.path().join("unprotected");
        create_with_dacl(&inherited, &format!("O:{sid}D:{allowed}"))?;
        assert!(verify_private_directory(&open_directory(&inherited)?).is_err());
        let regular = temp.path().join("file");
        std::fs::write(&regular, b"synthetic")?;
        assert!(verify_private_directory(&open_directory(&regular)?).is_err());
        Ok(())
    }
}
