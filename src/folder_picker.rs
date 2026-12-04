//! A native folder picker isolated from the HTTP runtime.
//!
//! macOS requires non-windowed native dialogs to run on the main thread. The
//! launcher therefore invokes its own internal helper mode as a child. Its
//! output is only a proposed path; it never approves a workspace.

use serde::Deserialize;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Semaphore, watch},
};

const HELPER_ARGUMENT: &str = "--internal-pick-workspace";
const MAX_RESPONSE: usize = 32 * 1024;
const PICKER_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub struct FolderPicker {
    executable: PathBuf,
    arguments: Vec<OsString>,
    active: Arc<Semaphore>,
    stopping: watch::Sender<bool>,
    timeout: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PickerError {
    Busy,
    Unavailable,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PickerResponse {
    #[serde(deserialize_with = "required_path")]
    path: Option<String>,
}

fn required_path<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

impl FolderPicker {
    /// Only the launcher chooses the helper executable; HTTP requests cannot.
    pub fn for_current_launcher() -> Option<Self> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            Some(Self::new(
                std::env::current_exe().ok()?,
                vec![HELPER_ARGUMENT.into()],
                PICKER_TIMEOUT,
            ))
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            None
        }
    }

    fn new(executable: PathBuf, arguments: Vec<OsString>, timeout: Duration) -> Self {
        let (stopping, _) = watch::channel(false);
        Self {
            executable,
            arguments,
            active: Arc::new(Semaphore::new(1)),
            stopping,
            timeout,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn for_test(
        executable: PathBuf,
        arguments: Vec<OsString>,
        timeout: Duration,
    ) -> Self {
        Self::new(executable, arguments, timeout)
    }

    pub fn shutdown(&self) {
        self.stopping.send_replace(true);
    }

    pub async fn pick(&self) -> Result<Option<String>, PickerError> {
        let _permit = self
            .active
            .clone()
            .try_acquire_owned()
            .map_err(|_| PickerError::Busy)?;
        let mut stopping = self.stopping.subscribe();
        if *stopping.borrow() {
            return Err(PickerError::Unavailable);
        }
        let mut child = Command::new(&self.executable)
            .args(&self.arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| PickerError::Unavailable)?;
        let stdout = child.stdout.take().ok_or(PickerError::Unavailable)?;
        let operation = async move {
            let mut output = Vec::new();
            stdout
                .take((MAX_RESPONSE + 1) as u64)
                .read_to_end(&mut output)
                .await
                .map_err(|_| PickerError::Unavailable)?;
            if output.len() > MAX_RESPONSE {
                return Err(PickerError::Unavailable);
            }
            if !child
                .wait()
                .await
                .map_err(|_| PickerError::Unavailable)?
                .success()
            {
                return Err(PickerError::Unavailable);
            }
            let response: PickerResponse =
                serde_json::from_slice(&output).map_err(|_| PickerError::Unavailable)?;
            if let Some(path) = &response.path
                && (path.is_empty() || path.contains('\0') || !Path::new(path).is_absolute())
            {
                return Err(PickerError::Unavailable);
            }
            Ok(response.path)
        };
        tokio::select! {
            biased;
            _ = stopping.changed() => Err(PickerError::Unavailable),
            result = tokio::time::timeout(self.timeout, operation) => result.unwrap_or(Err(PickerError::Unavailable)),
        }
    }
}

/// Process only the exact internal helper invocation, before starting Tokio.
pub fn is_helper_invocation() -> bool {
    let mut args = std::env::args_os().skip(1);
    args.next().as_deref() == Some(std::ffi::OsStr::new(HELPER_ARGUMENT)) && args.next().is_none()
}

pub fn run_native_helper() -> anyhow::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let path = crate::macos_appkit::MainThread::new()
            .ok_or_else(|| anyhow::anyhow!("folder picker requires the main thread"))?
            .pick_path("作業場所を選択", true)?;
        #[cfg(target_os = "windows")]
        let path = rfd::FileDialog::new()
            .set_title("作業場所を選択")
            .pick_folder();
        let path = match path {
            Some(path) => Some(
                path.to_str()
                    .ok_or_else(|| anyhow::anyhow!("folder path cannot be represented"))?
                    .to_owned(),
            ),
            None => None,
        };
        serde_json::to_writer(std::io::stdout().lock(), &serde_json::json!({"path": path}))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    anyhow::bail!("native folder picker is not supported on this platform")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn output(value: &str) -> FolderPicker {
        FolderPicker::new(
            "/usr/bin/printf".into(),
            vec!["%s".into(), value.into()],
            Duration::from_secs(2),
        )
    }

    #[tokio::test]
    async fn only_absolute_bounded_well_formed_results_are_accepted() {
        assert_eq!(
            output(r#"{"path":"/tmp/日本語"}"#).pick().await,
            Ok(Some("/tmp/日本語".into()))
        );
        assert_eq!(output(r#"{"path":null}"#).pick().await, Ok(None));
        for value in [
            r#"{"path":"relative"}"#,
            r#"{"path":""}"#,
            r#"{}"#,
            r#"{"path":"/tmp/\u0000bad"}"#,
            r#"{"path":"/tmp","extra":1}"#,
            "bad",
        ] {
            assert_eq!(output(value).pick().await, Err(PickerError::Unavailable));
        }
        let too_large = format!("{{\"path\":\"/{}\"}}", "a".repeat(MAX_RESPONSE));
        assert_eq!(
            output(&too_large).pick().await,
            Err(PickerError::Unavailable)
        );
    }

    #[tokio::test]
    async fn unsuccessful_helper_is_unavailable_even_if_it_wrote_a_cancellation() {
        let picker = FolderPicker::new(
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "printf '%s' \"$1\"; exit 1".into(),
                "picker-fixture".into(),
                r#"{"path":null}"#.into(),
            ],
            Duration::from_secs(2),
        );
        assert_eq!(picker.pick().await, Err(PickerError::Unavailable));
        assert_eq!(picker.active.available_permits(), 1);
    }

    #[tokio::test]
    async fn concurrent_requests_are_rejected_and_shutdown_cancels_the_helper() {
        let picker = FolderPicker::new(
            "/bin/sleep".into(),
            vec!["30".into()],
            Duration::from_secs(60),
        );
        let running = {
            let picker = picker.clone();
            tokio::spawn(async move { picker.pick().await })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while picker.active.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(picker.pick().await, Err(PickerError::Busy));
        picker.shutdown();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), running)
                .await
                .unwrap()
                .unwrap(),
            Err(PickerError::Unavailable)
        );
        assert_eq!(picker.pick().await, Err(PickerError::Unavailable));
    }

    #[tokio::test]
    async fn timeout_and_cancelled_request_release_the_single_picker_slot() {
        let picker = FolderPicker::new(
            "/bin/sleep".into(),
            vec!["30".into()],
            Duration::from_millis(30),
        );
        assert_eq!(picker.pick().await, Err(PickerError::Unavailable));
        assert_eq!(picker.active.available_permits(), 1);
        let running = {
            let picker = picker.clone();
            tokio::spawn(async move { picker.pick().await })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while picker.active.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
        assert_eq!(picker.active.available_permits(), 1);
    }
}
