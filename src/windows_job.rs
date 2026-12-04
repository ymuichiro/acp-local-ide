//! Windows Job Object and stdio attribute preparation for the experimental
//! supervisor. The lifecycle remains unverified on Windows.

use anyhow::{Context, Result, ensure};
use std::{
    os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER, GetHandleInformation,
        HANDLE, HANDLE_FLAG_INHERIT,
    },
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            DeleteProcThreadAttributeList, GetCurrentProcess, InitializeProcThreadAttributeList,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
        },
    },
};

/// An unnamed, non-inheritable job with kill-on-last-handle-close enabled and
/// no breakaway flags. WMI-created children and other documented exceptions
/// are not contained by the job. No process is assigned by this constructor.
pub struct AgentJob {
    handle: OwnedHandle,
}

impl AgentJob {
    pub fn new() -> Result<Self> {
        // SAFETY: null security attributes and name create an unnamed,
        // non-inheritable job handle.
        let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error()).context("create job object");
        }
        // SAFETY: CreateJobObjectW returned a newly owned handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: handle is live, and info has the required layout and size.
        if unsafe {
            SetInformationJobObject(
                handle.as_raw_handle().cast(),
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("set job limits");
        }
        let mut actual = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: actual is a valid, writable structure for this information class.
        if unsafe {
            QueryInformationJobObject(
                handle.as_raw_handle().cast(),
                JobObjectExtendedLimitInformation,
                (&mut actual as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&actual) as u32,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("inspect job limits");
        }
        ensure!(
            actual.BasicLimitInformation.LimitFlags == JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            "unexpected job limits"
        );
        let mut flags = 0u32;
        // SAFETY: handle is live and flags is a valid output slot.
        if unsafe { GetHandleInformation(handle.as_raw_handle().cast(), &mut flags) } == 0 {
            return Err(std::io::Error::last_os_error()).context("inspect job handle");
        }
        ensure!(
            flags & HANDLE_FLAG_INHERIT == 0,
            "job handle must not be inherited"
        );
        Ok(Self { handle })
    }

    pub fn contains_process(&self, process: BorrowedHandle<'_>) -> Result<bool> {
        let mut contained = 0;
        // SAFETY: both borrowed handles and the output slot remain live.
        if unsafe {
            IsProcessInJob(
                process.as_raw_handle().cast(),
                self.handle.as_raw_handle().cast(),
                &mut contained,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("inspect process job membership");
        }
        Ok(contained != 0)
    }

    /// Terminate the job and wait until Windows reports that no assigned
    /// processes remain. An error or timeout is not cleanup confirmation.
    pub(crate) fn terminate_and_wait(&self, timeout: std::time::Duration) -> Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        let mut terminated = false;
        loop {
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: the job and writable accounting structure are live.
            if unsafe {
                QueryInformationJobObject(
                    self.handle.as_raw_handle().cast(),
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of_val(&info) as u32,
                    ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error())
                    .context("inspect active job processes");
            }
            if info.ActiveProcesses == 0 {
                return Ok(());
            }
            if !terminated {
                // SAFETY: this helper owns the job and terminates only its members.
                if unsafe { TerminateJobObject(self.handle.as_raw_handle().cast(), 1) } == 0 {
                    return Err(std::io::Error::last_os_error()).context("terminate agent job");
                }
                terminated = true;
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "agent job did not drain"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

/// Job and optional explicitly listed pipe handles. Attribute values and the
/// duplicated handles stay alive until the list is dropped after process
/// creation. They must not be reused for another concurrent launch.
pub struct JobAttributes<'a> {
    storage: Vec<usize>,
    _job: &'a AgentJob,
    _job_handle: Box<HANDLE>,
    inherited_stdio: Option<[OwnedHandle; 3]>,
    _handle_list: Option<Box<[HANDLE; 3]>>,
}

impl<'a> JobAttributes<'a> {
    pub fn without_inherited_handles(job: &'a AgentJob) -> Result<Self> {
        Self::prepare(job, None)
    }

    /// Duplicate exactly three *non-inheritable* pipe handles in stdin,
    /// stdout, stderr order. Only the duplicates are eligible for inheritance
    /// by the child. The caller must close its child-side originals after a
    /// successful launch. This does not itself create or manage a process.
    ///
    /// The duplicates are temporarily inheritable process-wide: another
    /// concurrently launched child that inherits *all* handles could still
    /// receive them. Every launcher in the final application needs a shared
    /// discipline that excludes such launches during this interval.
    pub fn with_pipe_stdio(job: &'a AgentJob, stdio: [BorrowedHandle<'_>; 3]) -> Result<Self> {
        let raw = stdio.map(|handle| handle.as_raw_handle());
        ensure!(
            raw[0] != raw[1] && raw[0] != raw[2] && raw[1] != raw[2],
            "standard pipe handles must be distinct"
        );
        let inherited = [
            duplicate_private_pipe(stdio[0])?,
            duplicate_private_pipe(stdio[1])?,
            duplicate_private_pipe(stdio[2])?,
        ];
        Self::prepare(job, Some(inherited))
    }

    fn prepare(job: &'a AgentJob, inherited_stdio: Option<[OwnedHandle; 3]>) -> Result<Self> {
        let mut required = 0usize;
        // SAFETY: null list and zero size request the necessary allocation size.
        let attribute_count = if inherited_stdio.is_some() { 2 } else { 1 };
        let first = unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), attribute_count, 0, &mut required)
        };
        ensure!(
            first == 0
                && std::io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_INSUFFICIENT_BUFFER as i32)
                && (1..=65536).contains(&required),
            "attribute list size is unavailable"
        );
        let words = required.div_ceil(std::mem::size_of::<usize>());
        let mut storage = vec![0usize; words];
        let mut capacity = storage.len() * std::mem::size_of::<usize>();
        // SAFETY: storage is aligned and at least the reported size; capacity
        // is an in/out slot valid for this call.
        if unsafe {
            InitializeProcThreadAttributeList(
                storage.as_mut_ptr().cast(),
                attribute_count,
                0,
                &mut capacity,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("initialize attribute list");
        }
        let mut attributes = Self {
            storage,
            _job: job,
            _job_handle: Box::new(job.handle.as_raw_handle().cast()),
            _handle_list: inherited_stdio.as_ref().map(|stdio| {
                Box::new(stdio.each_ref().map(|handle| handle.as_raw_handle().cast()))
            }),
            inherited_stdio,
        };
        // SAFETY: the initialized list, the boxed single job handle and the
        // borrowed job remain alive until this attribute list is dropped.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.storage.as_mut_ptr().cast(),
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                (&*attributes._job_handle as *const HANDLE).cast(),
                std::mem::size_of::<HANDLE>(),
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("set job-list attribute");
        }
        if let Some(handles) = &attributes._handle_list {
            // SAFETY: the boxed array and its owned handles stay alive until
            // after the initialized attribute list is deleted.
            if unsafe {
                UpdateProcThreadAttribute(
                    attributes.storage.as_mut_ptr().cast(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    std::mem::size_of_val(handles.as_ref()),
                    ptr::null_mut(),
                    ptr::null(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error()).context("set handle-list attribute");
            }
        }
        Ok(attributes)
    }

    /// The callback must pass EXTENDED_STARTUPINFO_PRESENT and the provided
    /// inheritance flag to CreateProcessW. It must not retain the raw pointer
    /// or standard-handle values after returning.
    pub fn with_startup_info<T>(
        &mut self,
        operation: impl FnOnce(&STARTUPINFOEXW, bool) -> T,
    ) -> T {
        let mut info = STARTUPINFOEXW::default();
        info.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        info.lpAttributeList = self.storage.as_mut_ptr().cast();
        if let Some(stdio) = &self.inherited_stdio {
            info.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            info.StartupInfo.hStdInput = stdio[0].as_raw_handle().cast();
            info.StartupInfo.hStdOutput = stdio[1].as_raw_handle().cast();
            info.StartupInfo.hStdError = stdio[2].as_raw_handle().cast();
        }
        operation(&info, self.inherited_stdio.is_some())
    }
}

fn duplicate_private_pipe(source: BorrowedHandle<'_>) -> Result<OwnedHandle> {
    let source = source.as_raw_handle().cast();
    // SAFETY: source is borrowed and valid throughout these inspections.
    ensure!(
        unsafe { GetFileType(source) } == FILE_TYPE_PIPE,
        "standard handle must be a pipe"
    );
    let mut flags = 0;
    // SAFETY: source is borrowed and flags is a valid output location.
    if unsafe { GetHandleInformation(source, &mut flags) } == 0 {
        return Err(std::io::Error::last_os_error()).context("inspect standard pipe handle");
    }
    ensure!(
        flags & HANDLE_FLAG_INHERIT == 0,
        "source pipe must not be inheritable"
    );
    let mut duplicate = ptr::null_mut();
    // SAFETY: the current-process pseudo handle is valid for both process
    // arguments; source is live and duplicate is a valid output slot.
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            source,
            GetCurrentProcess(),
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error()).context("duplicate standard pipe handle");
    }
    // SAFETY: DuplicateHandle returned a newly owned real handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate.cast()) })
}

impl Drop for JobAttributes<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was initialized exactly once and storage remains live.
        unsafe { DeleteProcThreadAttributeList(self.storage.as_mut_ptr().cast()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::windows::{ffi::OsStrExt, io::AsHandle},
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Security::SECURITY_ATTRIBUTES,
        System::Pipes::{CreatePipe, PeekNamedPipe},
        System::Threading::{
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessW,
            EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION, SetEvent, TerminateProcess,
            WaitForSingleObject,
        },
    };

    fn pipe() -> Result<(OwnedHandle, OwnedHandle)> {
        let mut read = ptr::null_mut();
        let mut write = ptr::null_mut();
        // SAFETY: the output locations are valid; null attributes create
        // non-inheritable anonymous pipe handles.
        if unsafe { CreatePipe(&mut read, &mut write, ptr::null(), 0) } == 0 {
            return Err(std::io::Error::last_os_error()).context("create test pipe");
        }
        // SAFETY: CreatePipe returned two newly owned handles.
        Ok(unsafe {
            (
                OwnedHandle::from_raw_handle(read.cast()),
                OwnedHandle::from_raw_handle(write.cast()),
            )
        })
    }

    fn read_pipe_until(file: &mut std::fs::File, needle: &[u8]) -> Result<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        while Instant::now() < deadline {
            let mut available = 0u32;
            // SAFETY: file is a live pipe and available is a writable slot.
            if unsafe {
                PeekNamedPipe(
                    file.as_raw_handle().cast(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    &mut available,
                    ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error()).context("inspect test pipe");
            }
            if available > 0 {
                let mut buffer = vec![0; (available as usize).min(4096)];
                let count = file.read(&mut buffer)?;
                output.extend_from_slice(&buffer[..count]);
                ensure!(output.len() <= 65_536, "unexpected test child output");
                if output.windows(needle.len()).any(|window| window == needle) {
                    return Ok(output);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        anyhow::bail!("timed out waiting for synthetic child output")
    }

    // The test may fail before the job is closed. Never leave its synthetic
    // child running in that case, including on an assertion or API error.
    struct SyntheticChild {
        handle: OwnedHandle,
        stopped: bool,
    }

    impl Drop for SyntheticChild {
        fn drop(&mut self) {
            if !self.stopped {
                // SAFETY: this is the owned handle returned for the synthetic
                // child created by this test; it cannot identify another process.
                unsafe {
                    TerminateProcess(self.handle.as_raw_handle().cast(), 1);
                    WaitForSingleObject(self.handle.as_raw_handle().cast(), 1000);
                }
            }
        }
    }

    #[test]
    fn job_attribute_list_can_be_prepared_without_starting_a_process() -> Result<()> {
        let job = AgentJob::new()?;
        let mut attributes = JobAttributes::without_inherited_handles(&job)?;
        attributes.with_startup_info(|info, inherit| {
            assert!(!inherit);
            assert_eq!(
                info.StartupInfo.cb as usize,
                std::mem::size_of::<STARTUPINFOEXW>()
            );
            assert!(!info.lpAttributeList.is_null());
        });
        Ok(())
    }

    #[test]
    fn pipe_stdio_rejects_duplicate_non_pipe_and_inheritable_sources() -> Result<()> {
        let job = AgentJob::new()?;
        let (input, _parent_input) = pipe()?;
        let (_parent_output, output) = pipe()?;
        let (_parent_error, error) = pipe()?;
        assert!(
            JobAttributes::with_pipe_stdio(
                &job,
                [input.as_handle(), output.as_handle(), output.as_handle()]
            )
            .is_err()
        );
        // SAFETY: null attributes and name create a non-inheritable event.
        let raw_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        ensure!(!raw_event.is_null(), "create test event");
        // SAFETY: CreateEventW returned a newly owned handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw_event.cast()) };
        assert!(
            JobAttributes::with_pipe_stdio(
                &job,
                [input.as_handle(), output.as_handle(), event.as_handle()]
            )
            .is_err()
        );
        // SAFETY: error is a valid, exclusively held test pipe handle.
        ensure!(
            unsafe {
                SetHandleInformation(
                    error.as_raw_handle().cast(),
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                )
            } != 0,
            "make test pipe inheritable"
        );
        assert!(
            JobAttributes::with_pipe_stdio(
                &job,
                [input.as_handle(), output.as_handle(), error.as_handle()]
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    #[ignore = "test-only child is launched explicitly by the job containment test"]
    fn job_test_child() {
        std::thread::sleep(std::time::Duration::from_secs(15));
    }

    #[test]
    #[ignore = "test-only child is launched explicitly by the pipe containment test"]
    fn job_stdio_test_child() -> Result<()> {
        let mut input = [0u8; 4];
        std::io::stdin().read_exact(&mut input)?;
        ensure!(&input == b"ping", "unexpected test input");
        let sentinel = std::env::var("ACP_TEST_SENTINEL_HANDLE")?.parse::<usize>()?;
        // SAFETY: SetEvent only inspects the supplied handle value and fails
        // if the parent's sentinel was not inherited as an event handle.
        let inherited = unsafe { SetEvent(sentinel as HANDLE) };
        write!(std::io::stdout(), "ACP-STDOUT-inherit-{inherited}")?;
        std::io::stdout().flush()?;
        std::io::stderr().write_all(b"ACP-STDERR-ok")?;
        std::io::stderr().flush()?;
        std::thread::sleep(Duration::from_secs(15));
        Ok(())
    }

    #[test]
    fn synthetic_child_gets_only_listed_pipes_and_is_contained() -> Result<()> {
        let (child_input, parent_input) = pipe()?;
        let (parent_output, child_output) = pipe()?;
        let (parent_error, child_error) = pipe()?;
        let security = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: 1,
        };
        // SAFETY: security describes an inheritable, unnamed test event.
        let raw_event = unsafe { CreateEventW(&security, 1, 0, ptr::null()) };
        ensure!(!raw_event.is_null(), "create inheritable test event");
        // SAFETY: CreateEventW returned a newly owned handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw_event.cast()) };
        let job = AgentJob::new()?;
        let mut attributes = JobAttributes::with_pipe_stdio(
            &job,
            [
                child_input.as_handle(),
                child_output.as_handle(),
                child_error.as_handle(),
            ],
        )?;
        let program = std::env::current_exe()?;
        let executable = program.as_os_str().encode_wide().collect::<Vec<_>>();
        let app = executable
            .iter()
            .copied()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let args = [
            "--ignored",
            "--exact",
            "windows_job::tests::job_stdio_test_child",
            "--nocapture",
        ]
        .map(|value| value.encode_utf16().collect::<Vec<_>>());
        let refs = args.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let mut command = crate::windows_commandline::build(&executable, &refs)?;
        let mut environment = format!(
            "ACP_TEST_SENTINEL_HANDLE={}\0",
            event.as_raw_handle() as usize
        )
        .encode_utf16()
        .collect::<Vec<_>>();
        if let Some(root) = std::env::var_os("SystemRoot") {
            environment.extend("SystemRoot=".encode_utf16());
            let root = root.encode_wide().collect::<Vec<_>>();
            ensure!(!root.contains(&0), "invalid SystemRoot");
            environment.extend(root);
            environment.push(0);
        }
        environment.push(0);
        let mut process = std::mem::MaybeUninit::<PROCESS_INFORMATION>::uninit();
        // SAFETY: the application is this test executable, the command and
        // environment are writable/terminated, and the explicit attribute
        // list and all three pipe handles remain live during CreateProcessW.
        let created = attributes.with_startup_info(|info, inherit| unsafe {
            CreateProcessW(
                app.as_ptr(),
                command.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                i32::from(inherit),
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast(),
                ptr::null(),
                &info.StartupInfo,
                process.as_mut_ptr(),
            )
        });
        if created == 0 {
            return Err(std::io::Error::last_os_error()).context("create synthetic pipe child");
        }
        // SAFETY: CreateProcessW returned newly owned process and thread handles.
        let process = unsafe { process.assume_init() };
        let mut child = SyntheticChild {
            handle: unsafe { OwnedHandle::from_raw_handle(process.hProcess.cast()) },
            stopped: false,
        };
        let _thread = unsafe { OwnedHandle::from_raw_handle(process.hThread.cast()) };
        drop(attributes);
        drop((child_input, child_output, child_error));
        let mut input = std::fs::File::from(parent_input);
        let mut output = std::fs::File::from(parent_output);
        let mut error = std::fs::File::from(parent_error);
        input.write_all(b"ping")?;
        read_pipe_until(&mut output, b"ACP-STDOUT-inherit-0")?;
        read_pipe_until(&mut error, b"ACP-STDERR-ok")?;
        ensure!(
            job.contains_process(child.handle.as_handle())?,
            "child is not in job"
        );
        // SAFETY: event is a live test event, and a zero timeout does not wait.
        ensure!(
            unsafe { WaitForSingleObject(event.as_raw_handle().cast(), 0) } == WAIT_TIMEOUT,
            "unlisted event was inherited"
        );
        drop(job);
        // SAFETY: child.handle remains live; the guard terminates on failure.
        ensure!(
            unsafe { WaitForSingleObject(child.handle.as_raw_handle().cast(), 5000) }
                == WAIT_OBJECT_0,
            "pipe child did not stop after job close"
        );
        child.stopped = true;
        Ok(())
    }

    #[test]
    fn synthetic_child_is_in_job_before_execution_and_ends_on_last_close() -> Result<()> {
        let program = std::env::current_exe()?;
        let executable = program.as_os_str().encode_wide().collect::<Vec<_>>();
        let app = executable
            .iter()
            .copied()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let args = [
            "--ignored",
            "--exact",
            "windows_job::tests::job_test_child",
            "--nocapture",
        ]
        .map(|value| value.encode_utf16().collect::<Vec<_>>());
        let refs = args.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let mut command = crate::windows_commandline::build(&executable, &refs)?;
        let job = AgentJob::new()?;
        let mut attributes = JobAttributes::without_inherited_handles(&job)?;
        let environment = [0u16, 0u16];
        let mut process = std::mem::MaybeUninit::<PROCESS_INFORMATION>::uninit();
        // SAFETY: this launches only the current test binary with a fixed
        // ignored child test, an empty environment, no inherited handles and
        // an attribute list that remains alive throughout CreateProcessW.
        let created = attributes.with_startup_info(|info, inherit| unsafe {
            CreateProcessW(
                app.as_ptr(),
                command.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                i32::from(inherit),
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast(),
                ptr::null(),
                &info.StartupInfo,
                process.as_mut_ptr(),
            )
        });
        if created == 0 {
            return Err(std::io::Error::last_os_error()).context("create synthetic job child");
        }
        // SAFETY: CreateProcessW succeeded and returned two newly owned handles.
        let process = unsafe { process.assume_init() };
        let mut child = SyntheticChild {
            handle: unsafe { OwnedHandle::from_raw_handle(process.hProcess.cast()) },
            stopped: false,
        };
        let _thread_handle = unsafe { OwnedHandle::from_raw_handle(process.hThread.cast()) };
        // SAFETY: process_handle is a valid child-process handle.
        ensure!(
            unsafe { WaitForSingleObject(child.handle.as_raw_handle().cast(), 0) } == WAIT_TIMEOUT,
            "synthetic child exited before job observation"
        );
        ensure!(
            job.contains_process(child.handle.as_handle())?,
            "synthetic child is not in job"
        );
        drop(attributes);
        drop(job);
        // SAFETY: the synthetic child's process handle is live. Its guard
        // terminates it if waiting fails or times out.
        let status = unsafe { WaitForSingleObject(child.handle.as_raw_handle().cast(), 5000) };
        if status != WAIT_OBJECT_0 {
            anyhow::bail!("synthetic job child did not stop after job close");
        }
        child.stopped = true;
        Ok(())
    }
}
