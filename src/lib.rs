//! Rust application, local ACP server, and browser interface.

mod access_files;
pub mod acp;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod agent_supervisor;
pub mod appearance;
pub mod application;
pub mod browser;
pub mod desktop;
pub mod diagnostics;
mod early_queue;
pub mod elicitation_form;
pub mod engine;
#[cfg(any(unix, windows))]
mod file_limits;
#[cfg(unix)]
pub mod files;
#[cfg(windows)]
#[path = "windows_files.rs"]
pub mod files;
pub mod folder_picker;
mod follow_up;
pub mod git;
pub mod history_search;
#[cfg(unix)]
mod instance_ipc;
mod launch_identity;
mod launch_receipts;
#[cfg(target_os = "macos")]
mod macos_acl;
#[cfg(target_os = "macos")]
pub mod macos_appkit;
#[cfg(unix)]
pub mod maintenance;
pub mod management;
pub mod media;
pub mod migration;
mod native_process;
pub mod preview;
pub mod provider;
mod replay_archive;
mod replay_text;
#[cfg(any(unix, windows))]
pub mod review;
#[cfg(any(unix, windows))]
pub mod search;
pub mod security;
#[cfg(target_os = "macos")]
mod setup_trust;
pub mod store;
#[cfg(target_os = "macos")]
mod supervised_acp_stdio;
mod support_log;
mod tls;
pub mod web;
#[cfg(windows)]
pub mod windows_acl;
#[cfg(any(windows, test))]
mod windows_acl_policy;
#[cfg(windows)]
pub mod windows_backup;
#[cfg(windows)]
mod windows_browser;
#[cfg(any(windows, test))]
pub mod windows_commandline;
#[cfg(windows)]
pub mod windows_first_run;
#[cfg(windows)]
pub mod windows_job;
#[cfg(windows)]
pub mod windows_lock;
#[cfg(windows)]
pub mod windows_paths;
#[cfg(windows)]
pub mod windows_preview;
#[cfg(windows)]
mod windows_receipts;
#[cfg(windows)]
pub mod windows_sqlite_preflight;
#[cfg(windows)]
mod windows_store;
#[cfg(windows)]
pub mod windows_supervisor;

#[cfg(test)]
#[path = "../tests/support/migrated_store.rs"]
mod migrated_store_fixture;

#[cfg(test)]
extern crate self as acp_local_ide;
#[cfg(test)]
#[path = "../tests/support/https.rs"]
mod https_test;
