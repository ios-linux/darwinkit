//! Native Windows 10/11 interactive workstation plumbing for `x86sim open` / `x86sim serve`:
//! - Loopback TCP peer ownership verification (`GetExtendedTcpTable` + `GetTokenInformation` + `EqualSid`),
//!   matching Linux's `/proc/net/tcp` `peer_uid == getuid()` security guarantee.
//! - Native Win32 clipboard (`CF_UNICODETEXT`) read/write for bidirectional host<->simulator sync.
//! - Frameless Edge app window launch (`msedge.exe --app=...`) for interactive 60/120 Hz workstation sessions.
//! - Win32 audio output device enumeration (`winmm.dll` `waveOutGetNumDevs`).

use anyhow::{bail, Context, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;

const AF_INET: u32 = 2;
const TCP_TABLE_OWNER_PID_ALL: u32 = 5;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const NO_ERROR: u32 = 0;

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;

#[repr(C)]
#[derive(Clone, Copy)]
struct MibTcpRowOwnerPid {
    state: u32,
    local_addr: u32,
    local_port: u32,
    remote_addr: u32,
    remote_port: u32,
    owning_pid: u32,
}

#[repr(C)]
struct SidAndAttributes {
    sid: *mut std::ffi::c_void,
    attributes: u32,
}

#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(
        p_tcp_table: *mut u8,
        pdw_size: *mut u32,
        b_order: i32,
        ul_af: u32,
        table_class: u32,
        reserved: u32,
    ) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> isize;
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> isize;
    fn CloseHandle(handle: isize) -> i32;
    fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
    fn GlobalLock(hmem: isize) -> *mut u8;
    fn GlobalUnlock(hmem: isize) -> i32;
    fn GlobalFree(hmem: isize) -> isize;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process_handle: isize, desired_access: u32, token_handle: *mut isize) -> i32;
    fn GetTokenInformation(
        token_handle: isize,
        token_info_class: u32,
        token_info: *mut u8,
        token_info_len: u32,
        return_len: *mut u32,
    ) -> i32;
    fn EqualSid(sid1: *mut std::ffi::c_void, sid2: *mut std::ffi::c_void) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(hwnd_new_owner: isize) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> isize;
    fn SetClipboardData(format: u32, hmem: isize) -> isize;
}

#[link(name = "winmm")]
extern "system" {
    fn waveOutGetNumDevs() -> u32;
}

fn ipv4_of(addr: SocketAddr) -> Option<(u32, u16)> {
    match addr.ip() {
        IpAddr::V4(v4) => Some((u32::from_ne_bytes(v4.octets()), addr.port())),
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(|v4| (u32::from_ne_bytes(v4.octets()), addr.port())),
    }
}

fn ntohs_port(raw_port: u32) -> u16 {
    u16::from_be((raw_port & 0xFFFF) as u16)
}

/// Finds the Windows PID owning the client side of TCP connection `peer -> local`.
pub fn peer_tcp_pid(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
    let (peer_ip, peer_port) = ipv4_of(peer)?;
    let (local_ip, local_port) = ipv4_of(local)?;

    let mut size: u32 = 0;
    let rc = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if rc != ERROR_INSUFFICIENT_BUFFER && rc != NO_ERROR {
        return None;
    }
    let mut buf = vec![0u8; (size as usize).saturating_add(4096)];
    let mut actual_size = buf.len() as u32;
    let rc = unsafe {
        GetExtendedTcpTable(
            buf.as_mut_ptr(),
            &mut actual_size,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if rc != NO_ERROR || actual_size < 4 {
        return None;
    }

    let num_entries = u32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
    let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
    let avail = (actual_size as usize).saturating_sub(4) / row_size;
    let count = num_entries.min(avail);

    for i in 0..count {
        let ptr = unsafe { buf.as_ptr().add(4 + i * row_size) as *const MibTcpRowOwnerPid };
        let row = unsafe { std::ptr::read_unaligned(ptr) };
        if row.local_addr == peer_ip
            && ntohs_port(row.local_port) == peer_port
            && row.remote_addr == local_ip
            && ntohs_port(row.remote_port) == local_port
        {
            return Some(row.owning_pid);
        }
    }
    None
}

fn process_user_sid(process_handle: isize) -> Option<Vec<u64>> {
    let mut token: isize = 0;
    if unsafe { OpenProcessToken(process_handle, TOKEN_QUERY, &mut token) } == 0 || token == 0 {
        return None;
    }
    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(token, TOKEN_USER_CLASS, std::ptr::null_mut(), 0, &mut needed);
    }
    if (needed as usize) < std::mem::size_of::<TokenUser>() {
        unsafe { CloseHandle(token) };
        return None;
    }
    // Back with u64 words so the buffer satisfies TokenUser / PSID pointer alignment.
    let words = ((needed as usize) + 7) / 8;
    let mut buf = vec![0u64; words];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            buf.as_mut_ptr() as *mut u8,
            (words * 8) as u32,
            &mut needed,
        )
    };
    unsafe { CloseHandle(token) };
    if ok == 0 || (needed as usize) < std::mem::size_of::<TokenUser>() {
        return None;
    }
    Some(buf)
}

/// Returns `true` iff TCP loopback connection `peer -> local` is owned by the exact same
/// Windows user SID as the current process.
pub fn peer_is_current_user(peer: SocketAddr, local: SocketAddr) -> bool {
    if !peer.ip().is_loopback() {
        return false;
    }
    let Some(pid) = peer_tcp_pid(peer, local) else {
        return false;
    };
    if pid == std::process::id() {
        return true;
    }
    let Some(self_buf) = process_user_sid(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if proc_handle == 0 {
        return false;
    }
    let peer_buf = process_user_sid(proc_handle);
    unsafe { CloseHandle(proc_handle) };
    let Some(peer_buf) = peer_buf else {
        return false;
    };
    let self_tu = unsafe { std::ptr::read_unaligned(self_buf.as_ptr() as *const TokenUser) };
    let peer_tu = unsafe { std::ptr::read_unaligned(peer_buf.as_ptr() as *const TokenUser) };
    if self_tu.user.sid.is_null() || peer_tu.user.sid.is_null() {
        return false;
    }
    unsafe { EqualSid(self_tu.user.sid, peer_tu.user.sid) != 0 }
}

/// Reads UTF-8 text from the native Win32 clipboard (`CF_UNICODETEXT`).
pub fn clipboard_get() -> Result<String> {
    if unsafe { OpenClipboard(0) } == 0 {
        bail!("OpenClipboard failed");
    }
    let result = (|| -> Result<String> {
        let h = unsafe { GetClipboardData(CF_UNICODETEXT) };
        if h == 0 {
            return Ok(String::new());
        }
        let ptr = unsafe { GlobalLock(h) } as *const u16;
        if ptr.is_null() {
            bail!("GlobalLock failed on clipboard handle");
        }
        let mut len = 0usize;
        while unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        let text = String::from_utf16_lossy(slice);
        unsafe { GlobalUnlock(h) };
        Ok(text)
    })();
    unsafe { CloseClipboard() };
    result
}

/// Writes UTF-8 text to the native Win32 clipboard (`CF_UNICODETEXT`).
pub fn clipboard_set(text: &str) -> Result<()> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
    if hmem == 0 {
        bail!("GlobalAlloc failed for clipboard text");
    }
    let ptr = unsafe { GlobalLock(hmem) } as *mut u16;
    if ptr.is_null() {
        unsafe { GlobalFree(hmem) };
        bail!("GlobalLock failed for clipboard text");
    }
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        GlobalUnlock(hmem);
    }

    if unsafe { OpenClipboard(0) } == 0 {
        unsafe { GlobalFree(hmem) };
        bail!("OpenClipboard failed");
    }
    unsafe { EmptyClipboard() };
    let res = unsafe { SetClipboardData(CF_UNICODETEXT, hmem) };
    unsafe { CloseClipboard() };
    if res == 0 {
        unsafe { GlobalFree(hmem) };
        bail!("SetClipboardData(CF_UNICODETEXT) failed");
    }
    Ok(())
}

/// Locates Microsoft Edge (`msedge.exe`) for launching a frameless interactive simulator window.
pub fn find_edge_exe() -> Option<PathBuf> {
    for cand in [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ] {
        let p = PathBuf::from(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn validate_loopback_hub_url(url: &str) -> Result<()> {
    let ok_prefix = url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://localhost:")
        || url.starts_with("https://127.0.0.1:")
        || url.starts_with("https://localhost:");
    anyhow::ensure!(
        ok_prefix,
        "refusing non-loopback hub URL: {url:?}"
    );
    let safe_chars = url.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b':' | b'/' | b'.' | b'-' | b'_' | b'?' | b'=' | b'#' | b'~' | b'+')
    });
    anyhow::ensure!(
        safe_chars,
        "refusing hub URL with unsafe shell characters: {url:?}"
    );
    Ok(())
}

/// Launches the interactive desktop simulator hub in a frameless Edge app window (falling back
/// to the user's default browser if Edge is absent).
pub fn open_workstation_window(url: &str) -> Result<()> {
    validate_loopback_hub_url(url)?;
    if let Some(edge) = find_edge_exe() {
        Command::new(&edge)
            .arg(format!("--app={url}"))
            .arg("--window-size=440,920")
            .spawn()
            .with_context(|| format!("launching {}", edge.display()))?;
        return Ok(());
    }
    Command::new("cmd.exe")
        .args(["/C", "start", "", url])
        .spawn()
        .context("launching default browser")?;
    Ok(())
}

/// Returns the number of Win32 audio output devices available for interactive playback.
pub fn audio_output_devices() -> u32 {
    unsafe { waveOutGetNumDevs() }
}

/// Suppress unused import warnings when IPv4 helper is used only in tests.
#[allow(dead_code)]
fn _localhost_v4(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn win32_loopback_peer_owner_matches_self() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server_conn, _) = listener.accept().unwrap();
        let peer = server_conn.peer_addr().unwrap();
        let local = server_conn.local_addr().unwrap();

        assert_eq!(peer_tcp_pid(peer, local), Some(std::process::id()));
        assert!(peer_is_current_user(peer, local));
        // Non-existent loopback socket pair must be rejected cleanly.
        assert!(!peer_is_current_user(_localhost_v4(1), local));
        drop(client);
    }

    #[test]
    fn audio_device_query_succeeds() {
        // Headless CI runners may have 0 audio devices; ensure the WinMM FFI call never crashes.
        let _count = audio_output_devices();
    }
}
