//! Fix #4: Short-path (<80-byte) Win32 `AF_UNIX` socket bridge (`ws2_32.dll`).
//!
//! Bridges local Windows `AF_UNIX` stream clients (such as `ui-test-actions/ios_x86sim.py`
//! and `scripts/win_af_unix.py`) to guest Unix sockets (`simhid.sock`, `ax.sock`) inside
//! `darwinkit-runtime` while keeping `sockaddr_un.sun_path` well below Win32's 108-byte cap.

use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const AF_UNIX: i32 = 1;
const SOCK_STREAM: i32 = 1;
const INVALID_SOCKET: usize = usize::MAX;
const SOCKET_ERROR: i32 = -1;
const SD_SEND: i32 = 1;
const MAX_WIN_AF_UNIX_PATH: usize = 80;
/// Grace window after client half-close before terminating the guest bridge (aligned with `socat -t 30`
/// so slow AX/HID responses are never truncated).
pub(crate) const HALF_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[repr(C)]
struct SockAddrUn {
    sun_family: u16,
    sun_path: [u8; 108],
}

#[repr(C)]
struct WsaData {
    w_version: u16,
    w_high_version: u16,
    i_max_sockets: u16,
    i_max_udp_dg: u16,
    lp_vendor_info: *mut u8,
    sz_description: [u8; 257],
    sz_system_status: [u8; 129],
}

#[link(name = "ws2_32")]
extern "system" {
    fn WSAStartup(version_requested: u16, wsa_data: *mut WsaData) -> i32;
    fn socket(af: i32, sock_type: i32, protocol: i32) -> usize;
    fn bind(s: usize, name: *const SockAddrUn, namelen: i32) -> i32;
    fn listen(s: usize, backlog: i32) -> i32;
    fn accept(s: usize, addr: *mut std::ffi::c_void, addrlen: *mut i32) -> usize;
    fn connect(s: usize, name: *const SockAddrUn, namelen: i32) -> i32;
    fn recv(s: usize, buf: *mut u8, len: i32, flags: i32) -> i32;
    fn send(s: usize, buf: *const u8, len: i32, flags: i32) -> i32;
    fn shutdown(s: usize, how: i32) -> i32;
    fn closesocket(s: usize) -> i32;
    fn WSAGetLastError() -> i32;
}

fn ensure_wsa() -> Result<()> {
    static INIT: std::sync::OnceLock<Result<(), i32>> = std::sync::OnceLock::new();
    let res = INIT.get_or_init(|| {
        let mut data = std::mem::MaybeUninit::<WsaData>::zeroed();
        let rc = unsafe { WSAStartup(0x0202, data.as_mut_ptr()) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    });
    match res {
        Ok(()) => Ok(()),
        Err(rc) => bail!("WSAStartup failed with error {rc}"),
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn GetShortPathNameW(lpsz_long_path: *const u16, lpsz_short_path: *mut u16, cch_buffer: u32) -> u32;
    fn GetCurrentProcess() -> isize;
    fn CloseHandle(handle: isize) -> i32;
    fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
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
    fn ConvertSidToStringSidW(sid: *mut std::ffi::c_void, string_sid: *mut *mut u16) -> i32;
}

#[repr(C)]
#[allow(dead_code)]
struct SidAndAttributes {
    sid: *mut std::ffi::c_void,
    attributes: u32,
}

#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
}

fn current_user_sid_string() -> Result<String> {
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    let mut token: isize = 0;
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 || token == 0 {
        bail!("OpenProcessToken failed: {}", std::io::Error::last_os_error());
    }
    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(token, TOKEN_USER_CLASS, std::ptr::null_mut(), 0, &mut needed);
    }
    if (needed as usize) < std::mem::size_of::<TokenUser>() {
        unsafe { CloseHandle(token) };
        bail!("GetTokenInformation(TokenUser) returned invalid length {needed}");
    }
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
        bail!(
            "GetTokenInformation(TokenUser) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let user = unsafe { &*(buf.as_ptr() as *const TokenUser) };
    let mut wide_ptr: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.user.sid, &mut wide_ptr) } == 0 || wide_ptr.is_null() {
        bail!(
            "ConvertSidToStringSidW failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let mut len = 0usize;
    while unsafe { *wide_ptr.add(len) } != 0 {
        len += 1;
    }
    let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(wide_ptr, len) });
    unsafe { LocalFree(wide_ptr as *mut std::ffi::c_void) };
    if sid.is_empty() {
        bail!("ConvertSidToStringSidW returned empty SID");
    }
    Ok(sid)
}

fn try_short_win_path(p: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let mut wide: Vec<u16> = p.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut buf = vec![0u16; 512];
    let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buf)))
}

/// Returns a guaranteed short, non-admin-writable, owner-scoped directory for Win32 `AF_UNIX`
/// sockets (`D:\dk\s` on CI runners, `%TEMP%\dk-s` or its 8.3 short path on workstations, or
/// `%PUBLIC%\dk-s-<user>` with owner-only ACL if `%TEMP%` exceeds 56 bytes without 8.3 names).
pub fn short_socket_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DARWINKIT_SHORT_SOCK_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    let in_ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
    if in_ci && Path::new(r"D:\").is_dir() {
        return PathBuf::from(r"D:\dk\s");
    }
    let temp_root = std::env::temp_dir();
    let tmp = temp_root.join("dk-s");
    if tmp.to_string_lossy().len() <= 56 {
        return tmp;
    }
    // Try Win32 8.3 short path for %TEMP% (e.g. C:\Users\DARWIN~1\AppData\Local\Temp\dk-s),
    // which stays inside the user's own profile with zero admin privileges needed.
    if let Some(short_root) = try_short_win_path(&temp_root) {
        let short_tmp = short_root.join("dk-s");
        if short_tmp.to_string_lossy().len() <= 56 {
            return short_tmp;
        }
    }
    // Non-admin-writable fallback under %PUBLIC% (C:\Users\Public\dk-s-<hash8>), using a SHA-256
    // hash of USERDOMAIN\USERNAME to prevent truncation collisions and locked owner-only on bind.
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    let username = std::env::var("USERNAME").unwrap_or_else(|_| "u".to_string());
    let identity = format!("{domain}\\{username}");
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(identity.as_bytes());
    let tag = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );
    if let Some(pub_dir) = std::env::var_os("PUBLIC").filter(|v| !v.is_empty()) {
        let cand = PathBuf::from(pub_dir).join(format!("dk-s-{tag}"));
        if cand.to_string_lossy().len() <= 56 {
            return cand;
        }
    }
    tmp
}

fn lock_socket_dir_owner_only(dir: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("inspecting socket dir {}", dir.display()))?;
    if meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        bail!(
            "refusing to use reparse point / symlink as Win32 AF_UNIX socket directory: {}",
            dir.display()
        );
    }
    let sid = current_user_sid_string()
        .context("resolving current process token SID for Win32 AF_UNIX socket ACL")?;
    let grant = format!("*{sid}:(OI)(CI)F");
    let st = Command::new("icacls")
        .arg(dir)
        .args(["/inheritance:r", "/grant:r", &grant])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("spawning icacls for {}", dir.display()))?;
    if !st.success() {
        bail!(
            "failed to enforce owner-only ACL on socket dir {} (icacls exit {:?})",
            dir.display(),
            st.code()
        );
    }
    Ok(())
}

/// Generates a short `<80`-byte Win32 `AF_UNIX` socket path for `label`.
pub fn short_socket_path(label: &str) -> PathBuf {
    let clean: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(12)
        .collect();
    let name = if clean.is_empty() { "sim".to_string() } else { clean };
    short_socket_dir().join(format!("{name}.sock"))
}

fn make_sockaddr(path: &Path) -> Result<SockAddrUn> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    anyhow::ensure!(
        bytes.len() < MAX_WIN_AF_UNIX_PATH,
        "Win32 AF_UNIX socket path must be < {MAX_WIN_AF_UNIX_PATH} bytes (got {}): {s}",
        bytes.len()
    );
    let mut addr = SockAddrUn {
        sun_family: AF_UNIX as u16,
        sun_path: [0u8; 108],
    };
    addr.sun_path[..bytes.len()].copy_from_slice(bytes);
    Ok(addr)
}

pub struct WinAfUnixListener {
    fd: usize,
    path: PathBuf,
}

impl WinAfUnixListener {
    pub fn bind(path: &Path) -> Result<Self> {
        ensure_wsa()?;
        // Validate sockaddr path length before creating directories or unlinking anything.
        let addr = make_sockaddr(path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            // Always verify non-reparse-point and enforce owner-only ACL even if parent pre-existed
            // (defends against pre-created squatting directories under %PUBLIC%).
            lock_socket_dir_owner_only(parent)?;
        }
        let _ = std::fs::remove_file(path);
        let fd = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 socket(AF_UNIX) failed: WSA error {err}");
        }
        let rc = unsafe { bind(fd, &addr, std::mem::size_of::<SockAddrUn>() as i32) };
        if rc == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            unsafe { closesocket(fd) };
            bail!("ws2_32 bind({}) failed: WSA error {err}", path.display());
        }
        let rc = unsafe { listen(fd, 16) };
        if rc == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            unsafe { closesocket(fd) };
            bail!("ws2_32 listen({}) failed: WSA error {err}", path.display());
        }
        Ok(Self {
            fd,
            path: path.to_path_buf(),
        })
    }

    pub fn accept(&self) -> Result<WinAfUnixStream> {
        let client = unsafe { accept(self.fd, std::ptr::null_mut(), std::ptr::null_mut()) };
        if client == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 accept failed: WSA error {err}");
        }
        Ok(WinAfUnixStream { fd: client })
    }
}

impl Drop for WinAfUnixListener {
    fn drop(&mut self) {
        unsafe { closesocket(self.fd) };
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct WinAfUnixStream {
    fd: usize,
}

impl WinAfUnixStream {
    pub fn connect(path: &Path) -> Result<Self> {
        ensure_wsa()?;
        let addr = make_sockaddr(path)?;
        let fd = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 socket(AF_UNIX) failed: WSA error {err}");
        }
        let rc = unsafe { connect(fd, &addr, std::mem::size_of::<SockAddrUn>() as i32) };
        if rc == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            unsafe { closesocket(fd) };
            bail!("ws2_32 connect({}) failed: WSA error {err}", path.display());
        }
        Ok(Self { fd })
    }

    pub fn read_chunk(&self, buf: &mut [u8]) -> Result<usize> {
        let n = unsafe { recv(self.fd, buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 recv failed: WSA error {err}");
        }
        Ok(n as usize)
    }

    pub fn write_all_bytes(&self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let n = unsafe { send(self.fd, data.as_ptr(), data.len() as i32, 0) };
            if n == SOCKET_ERROR || n == 0 {
                let err = unsafe { WSAGetLastError() };
                bail!("ws2_32 send failed: WSA error {err}");
            }
            data = &data[n as usize..];
        }
        Ok(())
    }
}

impl Drop for WinAfUnixStream {
    fn drop(&mut self) {
        unsafe { closesocket(self.fd) };
    }
}

/// Runs a blocking Win32 `AF_UNIX` listener at `win_sock` bridging each connection to
/// `guest_unix_sock` inside the isolated `darwinkit-runtime` WSL2 distro.
pub fn serve_wsl_bridge(guest_unix_sock: &str, win_sock: &Path) -> Result<()> {
    let listener = WinAfUnixListener::bind(win_sock)?;
    let wsl = super::wsl2::find_wsl_exe()?;
    let distro = super::wsl2::distro_name();
    eprintln!(
        "darwinkit-bridge: listening on {} -> wsl:{distro}:{guest_unix_sock}",
        win_sock.display()
    );
    loop {
        let client = listener.accept()?;
        let wsl_c = wsl.clone();
        let distro_c = distro.clone();
        let guest_c = guest_unix_sock.to_string();
        std::thread::spawn(move || {
            let _ = pump_client_to_wsl(client, &wsl_c, &distro_c, &guest_c);
        });
    }
}

fn pump_client_to_wsl(client: WinAfUnixStream, wsl: &Path, distro: &str, guest_sock: &str) -> Result<()> {
    let mut child = Command::new(wsl)
        .args([
            "-d",
            distro,
            "-u",
            "darwinkit",
            "--",
            "/usr/local/bin/darwinkit-guest-bridge",
            guest_sock,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawning wsl guest socket bridge")?;

    let mut child_in = child.stdin.take().context("missing bridge stdin")?;
    let mut child_out = child.stdout.take().context("missing bridge stdout")?;
    let client_fd = client.fd;

    // Pump guest stdout -> Win32 AF_UNIX client
    let t_out = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = child_out.read(&mut buf) {
            if n == 0 {
                break;
            }
            let mut slice = &buf[..n];
            while !slice.is_empty() {
                let sent = unsafe { send(client_fd, slice.as_ptr(), slice.len() as i32, 0) };
                if sent <= 0 {
                    unsafe { shutdown(client_fd, 2) };
                    return;
                }
                slice = &slice[sent as usize..];
            }
        }
        // Signal EOF to the Win32 AF_UNIX client when the guest stream closes so clients never deadlock.
        unsafe { shutdown(client_fd, SD_SEND) };
    });

    // Pump Win32 AF_UNIX client -> guest stdin
    let mut buf = [0u8; 8192];
    while let Ok(n) = client.read_chunk(&mut buf) {
        if n == 0 {
            break;
        }
        if child_in.write_all(&buf[..n]).is_err() {
            break;
        }
        let _ = child_in.flush();
    }
    drop(child_in);
    // Give the guest bridge up to HALF_CLOSE_TIMEOUT (30s, matching `socat -t 30`) to flush
    // final AX/HID response bytes after client half-close before terminating if stalled.
    let deadline = std::time::Instant::now() + HALF_CLOSE_TIMEOUT;
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    unsafe { shutdown(client_fd, 2) };
    let _ = t_out.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_short_af_unix_echo_roundtrip() {
        let dir = short_socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join(format!("t-{}.sock", std::process::id()));
        assert!(sock_path.to_string_lossy().len() < MAX_WIN_AF_UNIX_PATH);

        let listener = WinAfUnixListener::bind(&sock_path).unwrap();
        let sock_clone = sock_path.clone();
        let server = std::thread::spawn(move || {
            let conn = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = conn.read_chunk(&mut buf).unwrap();
            conn.write_all_bytes(&buf[..n]).unwrap();
        });

        let client = WinAfUnixStream::connect(&sock_clone).unwrap();
        client.write_all_bytes(b"DARWINKIT_AF_UNIX_OK").unwrap();
        let mut reply = [0u8; 64];
        let n = client.read_chunk(&mut reply).unwrap();
        assert_eq!(&reply[..n], b"DARWINKIT_AF_UNIX_OK");
        server.join().unwrap();
    }

    #[test]
    fn half_close_timeout_matches_socat_30s_and_token_sid_resolves() {
        assert_eq!(HALF_CLOSE_TIMEOUT, std::time::Duration::from_secs(30));
        let sid = current_user_sid_string().expect("current process token SID");
        assert!(sid.starts_with("S-1-"), "unexpected Windows SID format: {sid}");
    }
}
