//! Cancelling a call that is under way (MCP notifications/cancelled): the MCP server runs each tool call on a thread
//! of its own with a flag set here; long waits check it and end early, and commands run through `output` are killed
//! (their whole process group) when it is set. Code outside an MCP call has no flag: nothing is ever cancelled.
use anyhow::{bail, Result};
use std::cell::RefCell;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

thread_local! {
    static FLAG: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// This thread works for a call that `flag` cancels
pub fn set(flag: Option<Arc<AtomicBool>>) {
    FLAG.with(|f| *f.borrow_mut() = flag);
}

/// The flag of this thread's call (to hand to a helper thread)
pub fn current() -> Option<Arc<AtomicBool>> {
    FLAG.with(|f| f.borrow().clone())
}

pub fn requested() -> bool {
    FLAG.with(|f| f.borrow().as_ref().is_some_and(|a| a.load(Ordering::Relaxed)))
}

/// An error when the call was cancelled
pub fn check() -> Result<()> {
    if requested() {
        bail!("cancelled");
    }
    Ok(())
}

/// Sleeps `d`, waking every 100 ms to see whether the call was cancelled (then an error)
pub fn sleep(d: Duration) -> Result<()> {
    let end = Instant::now() + d;
    loop {
        check()?;
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// `cmd.output()`, but a cancelled call kills the command's whole process group (it runs in a group of its own) and
/// answers an error. stdin is the command's own setting (null if unset).
pub fn output(cmd: &mut Command) -> Result<Output> {
    use std::os::unix::process::CommandExt;
    if current().is_none() {
        return Ok(cmd.output()?);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = cmd.spawn()?;
    let out_t = drain(child.stdout.take());
    let err_t = drain(child.stderr.take());
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Output { status, stdout: out_t.join().unwrap_or_default(), stderr: err_t.join().unwrap_or_default() });
        }
        if requested() {
            // our child's group (its pid is the group's id), then the child itself is reaped
            unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end && child.try_wait()?.is_none() {
                std::thread::sleep(Duration::from_millis(50));
            }
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
            bail!("cancelled");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Reads a pipe to its end on a thread of its own
pub(crate) fn drain<R: std::io::Read + Send + 'static>(p: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut b = vec![];
        if let Some(mut p) = p {
            let _ = p.read_to_end(&mut b);
        }
        b
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_kills_the_command() {
        let flag = Arc::new(AtomicBool::new(false));
        set(Some(flag.clone()));
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            f2.store(true, Ordering::Relaxed);
        });
        let t = Instant::now();
        let r = output(Command::new("sleep").arg("30").stdin(Stdio::null()));
        assert!(r.is_err() && t.elapsed() < Duration::from_secs(5));
        set(None);
        let r = output(Command::new("echo").arg("hi")).unwrap();
        assert_eq!(String::from_utf8_lossy(&r.stdout), "hi\n");
        assert!(sleep(Duration::from_millis(10)).is_ok());
    }
}
