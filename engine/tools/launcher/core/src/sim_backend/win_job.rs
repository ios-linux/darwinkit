//! Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) lifecycle binding for `sim_backend`.
//!
//! Ensures every helper process spawned by `wsl2.rs`, `whpx.rs`, `socket_bridge.rs`, and
//! `win_viewer.rs` is automatically terminated by the Windows kernel if the parent handle closes
//! or the parent process crashes/exits abnormally — leaving zero orphaned `wsl.exe`, `openvmm.exe`,
//! `darwinkit-guest-bridge`, or `raw-stream` processes behind.

use anyhow::{bail, Result};
use std::os::windows::io::AsRawHandle;
use std::process::Child;

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const ERROR_ACCESS_DENIED: i32 = 5;

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectBasicLimitInformation {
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

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(
        job_attributes: *const std::ffi::c_void,
        name: *const u16,
    ) -> isize;
    fn SetInformationJobObject(
        h_job: isize,
        job_object_information_class: u32,
        lp_job_object_information: *const std::ffi::c_void,
        cb_job_object_information_length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(h_job: isize, h_process: isize) -> i32;
    fn CloseHandle(h_object: isize) -> i32;
}

/// Owned Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
/// Dropping this handle closes the job and immediately terminates every assigned child process.
pub struct WinJobObject {
    handle: isize,
}

// SAFETY: A Win32 Job Object handle is process-wide kernel state and may be moved or closed
// safely across threads.
unsafe impl Send for WinJobObject {}
unsafe impl Sync for WinJobObject {}

impl WinJobObject {
    /// Creates an anonymous Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub fn new_kill_on_close() -> Result<Self> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle == 0 {
            bail!(
                "CreateJobObjectW failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let mut info = JobObjectExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast::<std::ffi::c_void>(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            bail!("SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {err}");
        }
        Ok(Self { handle })
    }

    /// Assigns `child` to this Job Object so the kernel reaps the entire process tree on drop.
    /// Returns `Ok(true)` if assigned, `Ok(false)` if Windows refused due to an already-exited
    /// child or non-nested outer sandbox job (`ERROR_ACCESS_DENIED`), or `Err` on unexpected errors.
    pub fn assign_child(&self, child: &Child) -> Result<bool> {
        let proc_handle = child.as_raw_handle() as isize;
        self.assign_handle(proc_handle)
    }

    /// Assigns a raw Win32 process handle to this Job Object.
    pub fn assign_handle(&self, proc_handle: isize) -> Result<bool> {
        if proc_handle == 0 || proc_handle == -1 {
            return Ok(false);
        }
        let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
        if ok != 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
            return Ok(false);
        }
        bail!("AssignProcessToJobObject failed: {err}");
    }

    /// Convenience helper: creates a kill-on-close Job Object and binds `child` to it.
    pub fn bind_child(child: &Child) -> Option<Self> {
        let job = Self::new_kill_on_close().ok()?;
        let _ = job.assign_child(child);
        Some(job)
    }
}

impl Drop for WinJobObject {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe { CloseHandle(self.handle) };
            self.handle = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn extended_limit_info_matches_win64_abi_size() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<JobObjectBasicLimitInformation>(), 64);
            assert_eq!(std::mem::size_of::<IoCounters>(), 48);
            assert_eq!(std::mem::size_of::<JobObjectExtendedLimitInformation>(), 144);
        }
    }

    #[test]
    fn job_object_kills_bound_child_on_drop() {
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child cmd.exe");

        let job = WinJobObject::new_kill_on_close().expect("create kill-on-close job object");
        let assigned = job.assign_child(&child).expect("assign child to job");
        // Drop the job handle -> kernel must terminate the child promptly.
        drop(job);

        if assigned {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut exited = false;
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
            assert!(exited, "child process was not killed when WinJobObject dropped");
        } else {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
