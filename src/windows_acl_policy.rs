//! Conservative policy for a future Windows private data directory.
//! This checks a normalized descriptor only; it cannot establish filesystem
//! identity or replace native Windows access checks.

const DACL_PRESENT: u16 = 0x0004;
const DACL_PROTECTED: u16 = 0x1000;
const SELF_RELATIVE: u16 = 0x8000;
const ALLOW: u8 = 0;
const INHERIT_TO_FILES_AND_DIRECTORIES: u8 = 0x03;
const FILE_ALL_ACCESS: u32 = 0x001f_01ff;
// Listing, traversal, read attributes / EA, READ_CONTROL, SYNCHRONIZE and
// generic read / execute. Unknown rights and other write-related rights fail.
const ANCESTOR_READ_ONLY: u32 = 0xa012_00a9;
const ADD_SUBDIRECTORY: u32 = 0x0000_0004;
const INHERIT_ONLY: u8 = 0x08;
const KNOWN_INHERITANCE_FLAGS: u8 = 0x1f;
const SYSTEM_SID: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
const ADMINISTRATORS_SID: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];
const BUILTIN_USERS_SID: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 33, 2, 0, 0];
const LOCAL_SERVICE_SID: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 19, 0, 0, 0];
const NETWORK_SERVICE_SID: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 20, 0, 0, 0];
const WORLD_SID: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];

pub(crate) struct Entry<'a> {
    pub kind: u8,
    pub flags: u8,
    pub mask: u32,
    pub sid: &'a [u8],
}

pub(crate) fn sid_length(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 8 || bytes[0] != 1 || bytes[1] == 0 || bytes[1] > 15 {
        return None;
    }
    let length = 8 + usize::from(bytes[1]) * 4;
    (bytes.len() >= length).then_some(length)
}

pub(crate) fn range_at_address(bytes: &[u8], address: usize, length: usize) -> Option<&[u8]> {
    let offset = address.checked_sub(bytes.as_ptr() as usize)?;
    let end = offset.checked_add(length)?;
    bytes.get(offset..end)
}

pub(crate) fn sid_at_address(bytes: &[u8], address: usize) -> Option<&[u8]> {
    let offset = address.checked_sub(bytes.as_ptr() as usize)?;
    let remaining = bytes.get(offset..)?;
    Some(&remaining[..sid_length(remaining)?])
}

pub(crate) fn account_sid_string(sid: &[u8]) -> Option<String> {
    use std::fmt::Write;
    if sid_length(sid) != Some(sid.len())
        || [
            SYSTEM_SID,
            ADMINISTRATORS_SID,
            LOCAL_SERVICE_SID,
            NETWORK_SERVICE_SID,
            WORLD_SID,
        ]
        .contains(&sid)
    {
        return None;
    }
    let authority = sid[2..8]
        .iter()
        .fold(0u64, |value, byte| value * 256 + u64::from(*byte));
    let mut output = if authority < (1u64 << 32) {
        format!("S-1-{authority}")
    } else {
        format!("S-1-0x{authority:012X}")
    };
    for item in sid[8..].as_chunks::<4>().0 {
        write!(output, "-{}", u32::from_le_bytes(*item)).ok()?;
    }
    Some(output)
}

pub(crate) fn validate(
    expected_user: &[u8],
    owner: &[u8],
    control: u16,
    entries: Option<&[Entry<'_>]>,
) -> Result<(), &'static str> {
    if account_sid_string(expected_user).is_none() || owner != expected_user {
        return Err("unexpected data directory owner");
    }
    let required = DACL_PRESENT | DACL_PROTECTED | SELF_RELATIVE;
    if control & required != required {
        return Err("data directory DACL is absent or not protected");
    }
    let entries = entries.ok_or("data directory DACL is null")?;
    if entries.is_empty() || entries.len() > 16 {
        return Err("unexpected data directory ACL size");
    }
    let mut user_full_access = false;
    for entry in entries {
        if entry.kind != ALLOW
            || entry.flags != INHERIT_TO_FILES_AND_DIRECTORIES
            || sid_length(entry.sid) != Some(entry.sid.len())
        {
            return Err("unsupported data directory access entry");
        }
        if entry.sid == expected_user {
            user_full_access |= entry.mask & FILE_ALL_ACCESS == FILE_ALL_ACCESS;
        } else if entry.sid != SYSTEM_SID && entry.sid != ADMINISTRATORS_SID {
            return Err("data directory grants another principal access");
        }
    }
    if !user_full_access {
        return Err("data directory does not grant full user access");
    }
    Ok(())
}

pub(crate) fn validate_ancestor(
    expected_user: &[u8],
    owner: &[u8],
    control: u16,
    entries: Option<&[Entry<'_>]>,
) -> Result<(), &'static str> {
    validate_ancestor_inner(expected_user, owner, control, entries, false)
}

/// The drive root is held without delete sharing while each child is opened.
/// Permit the standard Builtin Users create-subdirectory grant there only;
/// this does not grant delete-child, ACL changes or access to private data.
pub(crate) fn validate_drive_root(
    expected_user: &[u8],
    owner: &[u8],
    control: u16,
    entries: Option<&[Entry<'_>]>,
) -> Result<(), &'static str> {
    validate_ancestor_inner(expected_user, owner, control, entries, true)
}

fn validate_ancestor_inner(
    expected_user: &[u8],
    owner: &[u8],
    control: u16,
    entries: Option<&[Entry<'_>]>,
    is_drive_root: bool,
) -> Result<(), &'static str> {
    if account_sid_string(expected_user).is_none()
        || ![expected_user, SYSTEM_SID, ADMINISTRATORS_SID].contains(&owner)
    {
        return Err("unexpected ancestor owner");
    }
    if control & (DACL_PRESENT | SELF_RELATIVE) != DACL_PRESENT | SELF_RELATIVE {
        return Err("ancestor DACL is absent");
    }
    let entries = entries.ok_or("ancestor DACL is null")?;
    if entries.len() > 64 {
        return Err("unexpected ancestor ACL size");
    }
    for entry in entries {
        if entry.kind != ALLOW
            || entry.flags & !KNOWN_INHERITANCE_FLAGS != 0
            || sid_length(entry.sid) != Some(entry.sid.len())
        {
            return Err("unsupported ancestor access entry");
        }
        let trusted = [expected_user, SYSTEM_SID, ADMINISTRATORS_SID].contains(&entry.sid);
        let allowed = if is_drive_root && entry.sid == BUILTIN_USERS_SID {
            ANCESTOR_READ_ONLY | ADD_SUBDIRECTORY
        } else {
            ANCESTOR_READ_ONLY
        };
        if !trusted && entry.flags & INHERIT_ONLY == 0 && entry.mask & !allowed != 0 {
            return Err("ancestor grants another principal write access");
        }
    }
    Ok(())
}

/// A file may inherit its DACL from a separately verified private directory.
/// The caller must hold and revalidate that parent; this policy alone is not
/// sufficient to protect a file from subsequent inherited ACL changes.
pub(crate) fn validate_private_file(
    expected_user: &[u8],
    owner: &[u8],
    control: u16,
    entries: Option<&[Entry<'_>]>,
) -> Result<(), &'static str> {
    if account_sid_string(expected_user).is_none() || owner != expected_user {
        return Err("unexpected data file owner");
    }
    if control & (DACL_PRESENT | SELF_RELATIVE) != DACL_PRESENT | SELF_RELATIVE {
        return Err("data file DACL is absent");
    }
    let entries = entries.ok_or("data file DACL is null")?;
    if entries.is_empty() || entries.len() > 16 {
        return Err("unexpected data file ACL size");
    }
    let mut user_full_access = false;
    for entry in entries {
        if entry.kind != ALLOW
            || entry.flags & !0x13 != 0
            || sid_length(entry.sid) != Some(entry.sid.len())
        {
            return Err("unsupported data file access entry");
        }
        if entry.sid == expected_user {
            user_full_access |= entry.mask & FILE_ALL_ACCESS == FILE_ALL_ACCESS;
        } else if entry.sid != SYSTEM_SID && entry.sid != ADMINISTRATORS_SID {
            return Err("data file grants another principal access");
        }
    }
    if !user_full_access {
        return Err("data file does not grant full user access");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 42, 0, 0, 0];
    const OTHER: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 43, 0, 0, 0];
    const CONTROL: u16 = DACL_PRESENT | DACL_PROTECTED | SELF_RELATIVE;

    fn full(sid: &[u8]) -> Entry<'_> {
        Entry {
            kind: ALLOW,
            flags: INHERIT_TO_FILES_AND_DIRECTORIES,
            mask: FILE_ALL_ACCESS,
            sid,
        }
    }

    #[test]
    fn private_directory_requires_owner_protected_non_null_dacl_and_full_user_access() {
        let trusted = [full(USER), full(SYSTEM_SID), full(ADMINISTRATORS_SID)];
        assert!(validate(USER, USER, CONTROL, Some(&trusted)).is_ok());
        assert!(validate(USER, OTHER, CONTROL, Some(&trusted)).is_err());
        assert!(validate(USER, USER, CONTROL & !DACL_PRESENT, Some(&trusted)).is_err());
        assert!(validate(USER, USER, CONTROL & !DACL_PROTECTED, Some(&trusted)).is_err());
        assert!(validate(USER, USER, CONTROL & !SELF_RELATIVE, Some(&trusted)).is_err());
        assert!(validate(USER, USER, CONTROL, None).is_err());
        assert!(validate(USER, USER, CONTROL, Some(&[])).is_err());
        assert!(validate(USER, USER, CONTROL, Some(&[full(SYSTEM_SID)])).is_err());
        let limited = [Entry {
            mask: 0x0002_0000,
            ..full(USER)
        }];
        assert!(validate(USER, USER, CONTROL, Some(&limited)).is_err());
        assert!(validate(SYSTEM_SID, SYSTEM_SID, CONTROL, Some(&[full(SYSTEM_SID)])).is_err());
    }

    #[test]
    fn rejects_other_trustees_and_complex_or_non_inheritable_entries() {
        assert!(validate(USER, USER, CONTROL, Some(&[full(USER), full(OTHER)])).is_err());
        assert!(
            validate(
                USER,
                USER,
                CONTROL,
                Some(&[Entry {
                    kind: 1,
                    ..full(USER)
                }])
            )
            .is_err()
        );
        for flags in [0, 1, 2, 4, 0x0b, 0x13] {
            assert!(
                validate(
                    USER,
                    USER,
                    CONTROL,
                    Some(&[Entry {
                        flags,
                        ..full(USER)
                    }])
                )
                .is_err()
            );
        }
        let malformed = [1, 15, 0, 0, 0, 0, 0, 5];
        assert!(validate(USER, USER, CONTROL, Some(&[full(USER), full(&malformed)])).is_err());
        assert!(validate(USER, USER, CONTROL, Some(&[full(USER), full(&[1, 0, 0])])).is_err());
        assert!(sid_length(&[1, 0, 0, 0, 0, 0, 0, 5]).is_none());
    }

    #[test]
    fn descriptor_offsets_and_sid_lengths_cannot_escape_the_buffer() {
        let bytes = [1u8, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0, 7];
        let base = bytes.as_ptr() as usize;
        assert_eq!(range_at_address(&bytes, base + 1, 3), Some(&bytes[1..4]));
        assert_eq!(sid_at_address(&bytes, base), Some(&bytes[..12]));
        assert!(range_at_address(&bytes, base - 1, 1).is_none());
        assert!(range_at_address(&bytes, base + bytes.len(), 1).is_none());
        assert!(range_at_address(&bytes, base + 2, usize::MAX).is_none());
        assert!(sid_at_address(&bytes, base + 2).is_none());
        assert!(sid_at_address(&bytes[..11], base).is_none());
    }

    #[test]
    fn account_sid_strings_are_canonical_and_exclude_shared_principals() {
        assert_eq!(account_sid_string(USER).as_deref(), Some("S-1-5-21-42"));
        let large_authority = [1, 1, 1, 2, 3, 4, 5, 6, 255, 255, 255, 255];
        assert_eq!(
            account_sid_string(&large_authority).as_deref(),
            Some("S-1-0x010203040506-4294967295")
        );
        for shared in [
            SYSTEM_SID,
            ADMINISTRATORS_SID,
            LOCAL_SERVICE_SID,
            NETWORK_SERVICE_SID,
            WORLD_SID,
        ] {
            assert!(account_sid_string(shared).is_none());
        }
        assert!(account_sid_string(&USER[..USER.len() - 1]).is_none());
        let mut extra = USER.to_vec();
        extra.push(0);
        assert!(account_sid_string(&extra).is_none());
    }

    #[test]
    fn ancestor_policy_rejects_untrusted_write_grants() {
        let read_only = Entry {
            mask: 0x0012_00a9,
            flags: 0x13,
            ..full(WORLD_SID)
        };
        let creator_inherit_only = Entry {
            mask: FILE_ALL_ACCESS,
            flags: 0x0b,
            ..full(OTHER)
        };
        let trusted = [full(USER), read_only, creator_inherit_only];
        assert!(
            validate_ancestor(
                USER,
                SYSTEM_SID,
                DACL_PRESENT | SELF_RELATIVE,
                Some(&trusted)
            )
            .is_ok()
        );
        assert!(validate_ancestor(USER, OTHER, CONTROL, Some(&trusted)).is_err());
        assert!(validate_ancestor(USER, SYSTEM_SID, SELF_RELATIVE, Some(&trusted)).is_err());
        assert!(validate_ancestor(USER, SYSTEM_SID, CONTROL, None).is_err());
        for write in [
            0x2, 0x4, 0x10, 0x40, 0x100, 0x10000, 0x40000, 0x80000, 0x40000000, 0x10000000,
        ] {
            let entry = Entry {
                mask: 0x0012_00a9 | write,
                flags: 0,
                ..full(WORLD_SID)
            };
            assert!(
                validate_ancestor(USER, SYSTEM_SID, CONTROL, Some(&[entry])).is_err(),
                "{write:x}"
            );
        }
        assert!(
            validate_ancestor(
                USER,
                SYSTEM_SID,
                CONTROL,
                Some(&[Entry {
                    kind: 1,
                    flags: 0,
                    ..full(WORLD_SID)
                }])
            )
            .is_err()
        );
        assert!(
            validate_ancestor(
                USER,
                SYSTEM_SID,
                CONTROL,
                Some(&[Entry {
                    flags: 0x80,
                    ..full(WORLD_SID)
                }])
            )
            .is_err()
        );
    }

    #[test]
    fn drive_root_accepts_only_the_builtin_users_create_subdirectory_exception() {
        let create_directory = Entry {
            mask: ADD_SUBDIRECTORY,
            flags: 0x02,
            ..full(BUILTIN_USERS_SID)
        };
        assert!(validate_drive_root(USER, SYSTEM_SID, CONTROL, Some(&[create_directory])).is_ok());
        let create_directory = Entry {
            mask: ADD_SUBDIRECTORY,
            flags: 0x02,
            ..full(BUILTIN_USERS_SID)
        };
        assert!(validate_ancestor(USER, SYSTEM_SID, CONTROL, Some(&[create_directory])).is_err());
        for write in [
            0x2, 0x10, 0x40, 0x100, 0x10000, 0x40000, 0x80000, 0x40000000,
        ] {
            let entry = Entry {
                mask: ADD_SUBDIRECTORY | write,
                flags: 0,
                ..full(BUILTIN_USERS_SID)
            };
            assert!(
                validate_drive_root(USER, SYSTEM_SID, CONTROL, Some(&[entry])).is_err(),
                "{write:x}"
            );
        }
        let other = Entry {
            mask: ADD_SUBDIRECTORY,
            flags: 0x02,
            ..full(WORLD_SID)
        };
        assert!(validate_drive_root(USER, SYSTEM_SID, CONTROL, Some(&[other])).is_err());
    }

    #[test]
    fn private_file_accepts_limited_inheritance_and_rejects_other_grants() {
        let user = Entry {
            flags: 0x10,
            ..full(USER)
        };
        let system = Entry {
            flags: 0x10,
            ..full(SYSTEM_SID)
        };
        assert!(
            validate_private_file(
                USER,
                USER,
                DACL_PRESENT | SELF_RELATIVE,
                Some(&[user, system])
            )
            .is_ok()
        );
        assert!(validate_private_file(USER, OTHER, CONTROL, Some(&[full(USER)])).is_err());
        assert!(validate_private_file(USER, USER, CONTROL, None).is_err());
        assert!(validate_private_file(USER, USER, SELF_RELATIVE, Some(&[full(USER)])).is_err());
        assert!(
            validate_private_file(USER, USER, CONTROL, Some(&[full(USER), full(OTHER)])).is_err()
        );
        assert!(
            validate_private_file(
                USER,
                USER,
                CONTROL,
                Some(&[Entry {
                    flags: 0x08,
                    ..full(USER)
                }])
            )
            .is_err()
        );
        assert!(
            validate_private_file(
                USER,
                USER,
                CONTROL,
                Some(&[Entry {
                    mask: 1,
                    ..full(USER)
                }])
            )
            .is_err()
        );
    }
}
