//! Cross-platform child process supervision (`BUG-SUP-1`, `#126`).
//!
//! Ensures managed helper processes (tunnels, audio capture/playback, SSH relays,
//! LLDB/DAP sessions, AOT builders, MCP servers) never survive an abrupt crash,
//! `SIGKILL`, or `TerminateProcess` of their parent launcher process:
//! - On Linux: installs `PR_SET_PDEATHSIG(SIGTERM)` inside `CommandExt::pre_exec`
//!   with an immediate `getppid() != orig_ppid` race guard.
//! - On Windows: creates a process-wide Win32 Job Object configured with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assigns spawned children to it via
//!   `AssignProcessToJobObject`.
//! - Cross-platform: provides an RAII [`ChildGuard`] that kills and reaps a child
//!   on `Drop` unless explicitly awaited or detached, preventing zombies and
//!   orphaned processes on early `?` returns or unwinds.

use std::io;
use std::process::{Child, Command, ExitStatus};

/// Configures `cmd` before `spawn()` so the child dies if this parent process exits
/// unexpectedly. On Linux, sets `PR_SET_PDEATHSIG(SIGTERM)` with a `getppid()` race
/// guard. On Windows and other platforms, returns immediately (Windows attaches the
/// spawned handle to the process Job Object in [`attach_child`]).
pub fn configure_command(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    configure_command_with_signal(cmd, libc::SIGTERM);
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

/// Like [`configure_command`], but allows choosing the Linux death signal (e.g.,
/// `SIGTERM` or `SIGKILL`). On non-Linux targets this is a no-op.
pub fn configure_command_with_signal(cmd: &mut Command, sig: i32) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // Capture the parent PID before fork(). Inside pre_exec, check getppid()
        // immediately after prctl() to close the race where the parent dies between
        // fork() and prctl(PR_SET_PDEATHSIG).
        let parent_pid = unsafe { libc::getpid() };
        // SAFETY: prctl, getppid, raise, and _exit are all async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, sig as libc::c_ulong, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    libc::raise(sig);
                    libc::_exit(128 + (sig & 0x7f));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cmd, sig);
    }
}

/// Attaches an already-spawned child process to OS-level parent-death supervision.
/// On Windows, assigns the child to the process's `KILL_ON_JOB_CLOSE` Win32 Job Object.
/// On Unix platforms this is a no-op (handled pre-exec by [`configure_command`]).
pub fn attach_child(child: &Child) -> io::Result<()> {
    #[cfg(windows)]
    {
        win_job::assign_child(child)
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        Ok(())
    }
}

/// Applies [`configure_command`], spawns `cmd`, and attaches the child via
/// [`attach_child`]. On Windows, if Job Object assignment fails because of a
/// restricted legacy host job policy, the error is logged via `tracing` without
/// discarding the running child.
pub fn spawn_guarded(cmd: &mut Command) -> io::Result<Child> {
    configure_command(cmd);
    let child = cmd.spawn()?;
    if let Err(e) = attach_child(&child) {
        tracing::warn!(component = "proc_guard", "could not attach child pid {} to OS job object: {e}", child.id());
    }
    Ok(child)
}

/// RAII wrapper around [`Child`] that kills and reaps the child when dropped,
/// preventing zombie processes and leaked helpers on early error returns or panics.
pub struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    /// Wraps an already-spawned child and best-effort attaches it to OS-level
    /// parent-death supervision.
    pub fn new(child: Child) -> Self {
        let _ = attach_child(&child);
        Self { child: Some(child) }
    }

    /// Configures, spawns, and wraps `cmd` in a [`ChildGuard`].
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        Ok(Self { child: Some(spawn_guarded(cmd)?) })
    }

    /// Borrows the inner [`Child`], if still owned.
    pub fn child(&self) -> Option<&Child> {
        self.child.as_ref()
    }

    /// Mutably borrows the inner [`Child`], if still owned.
    pub fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    /// Releases ownership of the [`Child`] without killing it.
    pub fn take(&mut self) -> Option<Child> {
        self.child.take()
    }

    /// Waits for the child to exit cleanly, disarming the drop killer.
    pub fn wait(mut self) -> io::Result<ExitStatus> {
        match self.child.take() {
            Some(mut c) => c.wait(),
            None => Err(io::Error::new(io::ErrorKind::InvalidInput, "ChildGuard already taken")),
        }
    }

    /// Kills and reaps the child immediately (no-op if already exited or taken).
    pub fn kill_and_wait(&mut self) {
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None) | Err(_)) {
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::OnceLock;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    pub(super) struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    pub(super) struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    pub(super) struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub(super) struct JobHandle(*mut c_void);

    // SAFETY: Win32 kernel job object handles are thread-safe kernel handles.
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    impl JobHandle {
        pub(super) fn create_kill_on_close() -> io::Result<Self> {
            // SAFETY: null security attributes and null name create an anonymous job object.
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is a valid, properly sized JOBOBJECT_EXTENDED_LIMIT_INFORMATION struct.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(err);
            }
            Ok(Self(handle))
        }

        pub(super) fn assign_raw(&self, process_handle: *mut c_void) -> io::Result<()> {
            // SAFETY: `self.0` is a valid job object handle and `process_handle` is a live process handle.
            let ok = unsafe { AssignProcessToJobObject(self.0, process_handle) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: closing an owned kernel handle.
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = std::ptr::null_mut();
            }
        }
    }

    static SHARED_JOB: OnceLock<Option<JobHandle>> = OnceLock::new();

    pub(super) fn assign_child(child: &Child) -> io::Result<()> {
        let job = SHARED_JOB.get_or_init(|| JobHandle::create_kill_on_close().ok());
        match job {
            Some(j) => j.assign_raw(child.as_raw_handle()),
            None => Err(io::Error::other("failed to initialize Win32 Job Object")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_guard_waits_for_clean_exit() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "exit 0"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd.exe");
            c.args(["/d", "/c", "exit 0"]);
            c
        };
        let guard = ChildGuard::spawn(&mut cmd).unwrap();
        let status = guard.wait().unwrap();
        assert!(status.success());
    }

    #[test]
    fn child_guard_drop_terminates_running_child() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "sleep 30"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd.exe");
            c.args(["/d", "/c", "ping -n 30 127.0.0.1 >nul"]);
            c
        };
        let guard = ChildGuard::spawn(&mut cmd).unwrap();
        let pid = guard.child().unwrap().id();
        drop(guard);
        #[cfg(target_os = "linux")]
        {
            // After kill+wait on drop, the PID must not be a live process or zombie.
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().next().map(str::to_string)));
            assert!(state.is_none() || state.as_deref() == Some("X"), "unexpected surviving child {pid}: {state:?}");
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
        }
    }

    #[cfg(windows)]
    #[test]
    fn win_job_object_abi_and_creation() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<win_job::JobObjectExtendedLimitInformation>(), 144);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(std::mem::size_of::<win_job::JobObjectExtendedLimitInformation>(), 112);

        let job = win_job::JobHandle::create_kill_on_close().expect("CreateJobObjectW + SetInformationJobObject");
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/d", "/c", "exit 0"]);
        let mut child = cmd.spawn().unwrap();
        let _ = job.assign_raw(std::os::windows::io::AsRawHandle::as_raw_handle(&child));
        let _ = child.wait();
    }
}
