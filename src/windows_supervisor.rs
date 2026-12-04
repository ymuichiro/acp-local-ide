//! Development-preview Windows agent supervisor. The helper starts the agent
//! inside an owned Job Object and reports success only after the job drains.
//! Its stderr pipe also detects a vanished parent; no protocol bytes use it.

use crate::windows_job::{AgentJob, JobAttributes};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
    time::Duration,
};
use tokio::process::Command;
use windows_sys::Win32::{
    Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Threading::{
            CREATE_NO_WINDOW, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, PROCESS_INFORMATION, TerminateProcess, WaitForSingleObject,
        },
    },
};

const HELPER: &str = "--internal-windows-acp-supervisor";
pub(crate) const CLEAN_AGENT_FAILURE: i32 = 3;

pub fn is_helper_invocation() -> bool {
    std::env::args_os().nth(1).as_deref() == Some(OsStr::new(HELPER))
}

pub(crate) fn prepare(
    supervisor: &Path,
    program: &OsStr,
    arguments: &[OsString],
    probe: bool,
    receipt: Option<&crate::launch_receipts::Receipt>,
) -> Result<Command> {
    ensure!(supervisor.is_absolute(), "supervisor path must be absolute");
    let receipt = receipt.context("Windows process receipt is required")?;
    let mut command = Command::new(supervisor);
    command
        .arg(HELPER)
        .arg(if probe { "probe" } else { "agent" })
        .arg(receipt.windows_path())
        .arg(program)
        .args(arguments);
    Ok(command)
}

fn duplicate_std(which: u32) -> Result<OwnedHandle> {
    // SAFETY: GetStdHandle uses one of the three documented standard IDs.
    let source = unsafe { GetStdHandle(which) };
    ensure!(
        !source.is_null() && source != INVALID_HANDLE_VALUE,
        "standard pipe unavailable"
    );
    let mut duplicate: HANDLE = ptr::null_mut();
    // SAFETY: source is a live process standard handle; the output is owned
    // by this helper, and false makes the duplicate non-inheritable.
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            source,
            GetCurrentProcess(),
            &mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("duplicate standard pipe");
    }
    // SAFETY: DuplicateHandle returned a new owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate.cast()) })
}

struct ProcessGuard {
    handle: OwnedHandle,
    exited: bool,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if !self.exited {
            // SAFETY: this is the exact process handle just created by us.
            unsafe {
                TerminateProcess(self.handle.as_raw_handle().cast(), 1);
            }
        }
    }
}

fn run() -> Result<i32> {
    let mut args = std::env::args_os().skip(1);
    ensure!(
        args.next().as_deref() == Some(OsStr::new(HELPER)),
        "invalid supervisor invocation"
    );
    let probe = match args.next().as_deref() {
        Some(mode) if mode == OsStr::new("agent") => false,
        Some(mode) if mode == OsStr::new("probe") => true,
        _ => bail!("invalid supervisor mode"),
    };
    let receipt = args.next().context("process receipt is missing")?;
    let pending = crate::windows_receipts::open_pending(Path::new(&receipt))?;
    let program = args.next().context("supervised program is missing")?;
    ensure!(
        Path::new(&program).is_absolute(),
        "supervised program must be absolute"
    );
    let arguments = args.collect::<Vec<_>>();
    let executable = program.encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let program_wide = program.encode_wide().collect::<Vec<_>>();
    let arguments_wide = arguments
        .iter()
        .map(|value| value.encode_wide().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let argument_slices = arguments_wide.iter().map(Vec::as_slice).collect::<Vec<_>>();
    let mut command_line = crate::windows_commandline::build(&program_wide, &argument_slices)?;
    let stdin = duplicate_std(STD_INPUT_HANDLE)?;
    let stdout = duplicate_std(STD_OUTPUT_HANDLE)?;
    let stderr = duplicate_std(STD_ERROR_HANDLE)?;
    // Check the parent still receives stderr before starting any agent.
    let mut heartbeat = io::stderr().lock();
    heartbeat.write_all(b"\n")?;
    heartbeat.flush()?;
    let job = AgentJob::new()?;
    let mut attributes = JobAttributes::with_pipe_stdio(
        &job,
        [stdin.as_handle(), stdout.as_handle(), stderr.as_handle()],
    )?;
    let mut process = PROCESS_INFORMATION::default();
    let created = attributes.with_startup_info(|startup, inherit| {
        // SAFETY: executable and command_line are live UTF-16 buffers, the
        // attribute list and explicitly listed pipe handles remain alive, and
        // the child inherits the helper's already-sanitized environment/cwd.
        unsafe {
            CreateProcessW(
                executable.as_ptr(),
                command_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                i32::from(inherit),
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                ptr::null(),
                ptr::null(),
                &startup.StartupInfo,
                &mut process,
            )
        }
    });
    if created == 0 {
        return Err(io::Error::last_os_error()).context("start supervised executable");
    }
    // SAFETY: successful CreateProcessW returned two owned handles.
    let mut child = ProcessGuard {
        handle: unsafe { OwnedHandle::from_raw_handle(process.hProcess.cast()) },
        exited: false,
    };
    let _thread = unsafe { OwnedHandle::from_raw_handle(process.hThread.cast()) };
    ensure!(
        job.contains_process(child.handle.as_handle())?,
        "child is not in the expected job"
    );
    drop(attributes);
    drop((stdin, stdout, stderr));
    let mut child_success = false;
    loop {
        // SAFETY: the process handle remains owned by child.
        match unsafe { WaitForSingleObject(child.handle.as_raw_handle().cast(), 250) } {
            WAIT_OBJECT_0 => {
                let mut status = 0;
                // SAFETY: child has exited and status is writable.
                if unsafe { GetExitCodeProcess(child.handle.as_raw_handle().cast(), &mut status) }
                    == 0
                {
                    return Err(io::Error::last_os_error()).context("read child exit status");
                }
                child.exited = true;
                child_success = status == 0;
                break;
            }
            WAIT_TIMEOUT => {
                // The parent drops this pipe to request shutdown; parent death
                // also closes its read end, even if agent stdin is blocked.
                if heartbeat
                    .write_all(b"\n")
                    .and_then(|_| heartbeat.flush())
                    .is_err()
                {
                    break;
                }
            }
            _ => return Err(io::Error::last_os_error()).context("wait for supervised child"),
        }
    }
    job.terminate_and_wait(Duration::from_secs(4))?;
    child.exited = true;
    pending.finish()?;
    Ok(if probe && !child_success {
        CLEAN_AGENT_FAILURE
    } else {
        0
    })
}

/// Return 4 on any uncertain outcome; callers must then retain their lock.
pub fn run_helper() -> i32 {
    run().unwrap_or(4)
}
