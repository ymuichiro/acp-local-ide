//! Agent detection for the Windows launcher.

use std::ffi::OsStr;

/// A read-only startup hint. Workspace-specific checks still happen when the
/// agent is actually started.
#[cfg(windows)]
pub fn copilot_on_path() -> bool {
    crate::native_process::resolve(OsStr::new("copilot"), &[], &[]).is_ok()
}
