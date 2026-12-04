//! System appearance preferences shared by the native launcher and its browser UI.

use serde::Serialize;
use std::sync::LazyLock;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Appearance {
    pub(crate) accent: Option<[u8; 3]>,
    pub(crate) dark: Option<bool>,
    pub(crate) reduce_transparency: bool,
    pub(crate) increase_contrast: bool,
}

static APPEARANCE: LazyLock<watch::Sender<Option<Appearance>>> =
    LazyLock::new(|| watch::channel(None).0);

pub(crate) fn subscribe() -> watch::Receiver<Option<Appearance>> {
    APPEARANCE.subscribe()
}

#[cfg(target_os = "macos")]
pub fn refresh_macos_appearance(main_thread: &crate::macos_appkit::MainThread) {
    let appearance = Some(main_thread.read_appearance());
    APPEARANCE.send_if_modified(|current| {
        if *current == appearance {
            return false;
        }
        *current = appearance;
        true
    });
}
