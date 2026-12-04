//! Main-thread AppKit operations and the asynchronous Chrome launch bridge.

use anyhow::{Context, Result, ensure};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;

#[repr(C)]
#[derive(Clone, Copy)]
struct MacString {
    data: *const u8,
    length: usize,
}

impl From<&str> for MacString {
    fn from(value: &str) -> Self {
        Self {
            data: value.as_ptr(),
            length: value.len(),
        }
    }
}

#[repr(C)]
struct MacAppearance {
    accent_present: u8,
    accent: [u8; 3],
    dark_present: u8,
    dark: u8,
    reduce_transparency: u8,
    increase_contrast: u8,
}

#[repr(C)]
struct MacLauncherConfig {
    agent_title: MacString,
    runtime_title: MacString,
    allow_browser: u8,
    is_candidate: u8,
}

#[repr(C)]
struct MacLauncherCallbacks {
    did_finish_launching: unsafe extern "C" fn(*mut c_void),
    open_browser: unsafe extern "C" fn(*mut c_void),
    choose_copilot: unsafe extern "C" fn(*mut c_void, u8),
    should_defer_termination: unsafe extern "C" fn(*mut c_void) -> u8,
    poll: unsafe extern "C" fn(*mut c_void, u8),
}

type StringOutput = unsafe extern "C" fn(*mut c_void, MacString);
type ChromeCompletion = unsafe extern "C" fn(*mut c_void, u8);
type ContextRelease = unsafe extern "C" fn(*mut c_void);

unsafe extern "C" {
    fn acp_mac_run_launcher(
        config: MacLauncherConfig,
        callbacks: MacLauncherCallbacks,
        context: *mut c_void,
    );
    fn acp_mac_set_agent_title(title: MacString);
    fn acp_mac_set_runtime_title(title: MacString);
    fn acp_mac_hide_reuse_warning(hidden: u8);
    fn acp_mac_show_alert(
        title: MacString,
        message: MacString,
        buttons: *const MacString,
        count: usize,
    ) -> isize;
    fn acp_mac_abort_modal();
    fn acp_mac_terminate();
    fn acp_mac_reply_to_termination();
    fn acp_mac_is_main_thread() -> u8;
    fn acp_mac_home_directory(context: *mut c_void, output: StringOutput);
    fn acp_mac_read_appearance() -> MacAppearance;
    fn acp_mac_pick_path(
        message: MacString,
        directory: u8,
        context: *mut c_void,
        output: StringOutput,
    ) -> i32;
    fn acp_mac_open_chrome(
        address: MacString,
        context: *mut c_void,
        completion: ChromeCompletion,
        release_context: ContextRelease,
    ) -> u8;
}

/// Proof that its holder is on the AppKit main thread. This token is !Send and !Sync.
#[derive(Clone, Copy)]
pub struct MainThread(PhantomData<Rc<()>>);

pub struct LauncherConfig<'a> {
    pub agent_title: &'a str,
    pub runtime_title: Option<&'a str>,
    pub allow_browser: bool,
    pub is_candidate: bool,
}

/// Rust manages launcher state. AppKit can re-enter these shared callbacks in a modal loop.
pub trait Launcher {
    fn did_finish_launching(&self);
    fn open_browser(&self);
    fn choose_copilot(&self, reset: bool);
    fn should_defer_termination(&self) -> bool;
    fn poll(&self, modal: bool);
}

impl MainThread {
    pub fn new() -> Option<Self> {
        // SAFETY: Foundation's isMainThread query is callable from any thread.
        (unsafe { acp_mac_is_main_thread() } != 0).then_some(Self(PhantomData))
    }

    pub fn run_launcher<T: Launcher>(&self, config: LauncherConfig<'_>, launcher: &T) {
        let config = MacLauncherConfig {
            agent_title: config.agent_title.into(),
            runtime_title: config.runtime_title.unwrap_or("").into(),
            allow_browser: u8::from(config.allow_browser),
            is_candidate: u8::from(config.is_candidate),
        };
        let callbacks = MacLauncherCallbacks {
            did_finish_launching: did_finish_launching::<T>,
            open_browser: open_browser::<T>,
            choose_copilot: choose_copilot::<T>,
            should_defer_termination: should_defer_termination::<T>,
            poll: poll::<T>,
        };
        // SAFETY: the context is a shared borrow scoped to the synchronous AppKit
        // run. The delegate copies the labels and detaches all callbacks before returning.
        unsafe {
            acp_mac_run_launcher(
                config,
                callbacks,
                std::ptr::from_ref(launcher).cast_mut().cast(),
            )
        };
    }

    pub fn set_agent_title(&self, title: &str) {
        // SAFETY: AppKit copies the scoped string on the main thread.
        unsafe { acp_mac_set_agent_title(title.into()) };
    }

    pub fn set_runtime_title(&self, title: &str) {
        // SAFETY: AppKit copies the scoped string on the main thread.
        unsafe { acp_mac_set_runtime_title(title.into()) };
    }

    pub fn hide_reuse_warning(&self, hidden: bool) {
        // SAFETY: the token guards main-thread AppKit access.
        unsafe { acp_mac_hide_reuse_warning(u8::from(hidden)) };
    }

    pub fn show_alert(&self, title: &str, message: &str, buttons: &[&str]) -> isize {
        let labels: Vec<MacString> = buttons.iter().copied().map(MacString::from).collect();
        // SAFETY: AppKit copies the text before entering its main-thread modal loop.
        unsafe { acp_mac_show_alert(title.into(), message.into(), labels.as_ptr(), labels.len()) }
    }

    pub fn abort_modal(&self) {
        // SAFETY: the token guards main-thread AppKit access.
        unsafe { acp_mac_abort_modal() };
    }

    pub fn terminate(&self) {
        // SAFETY: the token guards main-thread AppKit access.
        unsafe { acp_mac_terminate() };
    }

    pub fn reply_to_termination(&self) {
        // SAFETY: the token guards main-thread AppKit access.
        unsafe { acp_mac_reply_to_termination() };
    }

    pub fn home_directory(&self) -> Result<PathBuf> {
        let mut path = None;
        // SAFETY: The callback is synchronous and copies the scoped NSString bytes.
        unsafe { acp_mac_home_directory(context_of(&mut path), read_string) };
        path.map(PathBuf::from)
            .context("home directory unavailable")
    }

    pub(crate) fn read_appearance(&self) -> crate::appearance::Appearance {
        // SAFETY: The token guarantees all AppKit UI reads run on the main thread.
        let value = unsafe { acp_mac_read_appearance() };
        crate::appearance::Appearance {
            accent: (value.accent_present != 0).then_some(value.accent),
            dark: (value.dark_present != 0).then_some(value.dark != 0),
            reduce_transparency: value.reduce_transparency != 0,
            increase_contrast: value.increase_contrast != 0,
        }
    }

    pub fn pick_path(&self, message: &str, directory: bool) -> Result<Option<PathBuf>> {
        let mut path = None;
        // SAFETY: This call runs its modal loop on the main thread. Only the completion
        // inside the call uses `path`, and it copies the NSString bytes before returning.
        let result = unsafe {
            acp_mac_pick_path(
                message.into(),
                u8::from(directory),
                context_of(&mut path),
                read_string,
            )
        };
        match result {
            0 => Ok(None),
            1 => path
                .map(PathBuf::from)
                .map(Some)
                .context("path unavailable"),
            _ => anyhow::bail!("path unavailable"),
        }
    }
}

unsafe extern "C" fn did_finish_launching<T: Launcher>(context: *mut c_void) {
    // SAFETY: the active native delegate borrows this Rust launcher for the scoped run.
    unsafe { &*context.cast::<T>() }.did_finish_launching();
}

unsafe extern "C" fn open_browser<T: Launcher>(context: *mut c_void) {
    // SAFETY: the active native delegate borrows this Rust launcher for the scoped run.
    unsafe { &*context.cast::<T>() }.open_browser();
}

unsafe extern "C" fn choose_copilot<T: Launcher>(context: *mut c_void, reset: u8) {
    // SAFETY: the active native delegate borrows this Rust launcher for the scoped run.
    unsafe { &*context.cast::<T>() }.choose_copilot(reset != 0);
}

unsafe extern "C" fn should_defer_termination<T: Launcher>(context: *mut c_void) -> u8 {
    // SAFETY: the active native delegate borrows this Rust launcher for the scoped run.
    u8::from(unsafe { &*context.cast::<T>() }.should_defer_termination())
}

unsafe extern "C" fn poll<T: Launcher>(context: *mut c_void, modal: u8) {
    // SAFETY: the active native delegate borrows this Rust launcher for the scoped run.
    unsafe { &*context.cast::<T>() }.poll(modal != 0);
}

fn context_of(output: &mut Option<String>) -> *mut c_void {
    std::ptr::from_mut(output).cast()
}

unsafe extern "C" fn read_string(context: *mut c_void, value: MacString) {
    // SAFETY: the bridge passes a live destination and borrows the bytes only for this call.
    let destination = unsafe { &mut *context.cast::<Option<String>>() };
    let bytes = if value.length == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(value.data, value.length) }
    };
    *destination = std::str::from_utf8(bytes).ok().map(str::to_owned);
}

type ChromeSender = Mutex<Option<oneshot::Sender<bool>>>;

unsafe extern "C" fn chrome_completed(context: *mut c_void, success: u8) {
    // SAFETY: the native ARC holder stays alive throughout completion. Dropping the
    // waiter or timing out closes only the receiver, never this allocation.
    let sender = unsafe { &*context.cast::<ChromeSender>() };
    if let Ok(mut sender) = sender.lock()
        && let Some(sender) = sender.take()
    {
        let _ = sender.send(success != 0);
    }
}

unsafe extern "C" fn release_chrome_context(context: *mut c_void) {
    // SAFETY: the native ARC holder releases the Box exactly once, even if it was
    // discarded without calling the completion. No native accesses follow release.
    drop(unsafe { Box::from_raw(context.cast::<ChromeSender>()) });
}

pub(crate) async fn open_chrome(url: &str) -> Result<()> {
    let (sender, receiver) = oneshot::channel();
    let context = Box::into_raw(Box::new(ChromeSender::new(Some(sender))));
    // SAFETY: the URL bytes are used only during this call and the context ownership
    // transfers to the native code on every return path.
    let result = unsafe {
        acp_mac_open_chrome(
            url.into(),
            context.cast(),
            chrome_completed,
            release_chrome_context,
        )
    };
    match result {
        0 => {}
        1 => anyhow::bail!("Google Chrome was not found"),
        _ => anyhow::bail!("invalid local browser URL"),
    }
    ensure!(
        tokio::time::timeout(Duration::from_secs(15), receiver)
            .await
            .context("Chrome launch timed out")?
            .context("Chrome launch callback failed")?,
        "Google Chrome could not be opened"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_completion_after_waiter_cancellation_is_safe() {
        let (sender, receiver) = oneshot::channel();
        let context = Box::into_raw(Box::new(ChromeSender::new(Some(sender)))).cast();
        drop(receiver);
        // SAFETY: these calls simulate the native holder delivering completion and
        // then relinquishing ownership after the receiver was closed.
        unsafe {
            chrome_completed(context, 1);
            release_chrome_context(context);
        }
    }

    #[test]
    fn releasing_a_never_completed_launch_closes_the_waiter() {
        let (sender, mut receiver) = oneshot::channel();
        let context = Box::into_raw(Box::new(ChromeSender::new(Some(sender)))).cast();
        // SAFETY: this simulates the native holder being deallocated without completion.
        unsafe { release_chrome_context(context) };
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }
}
