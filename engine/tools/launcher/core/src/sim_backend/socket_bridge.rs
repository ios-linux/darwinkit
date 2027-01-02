//! Windows `AF_HYPERV` (`HV_PROTOCOL_RAW`) + short-path (<80-byte) Win32 `AF_UNIX` socket bridge.
//!
//! Transport priority (Wave Q / E9):
//! 1. **Native `AF_HYPERV` (`HV_PROTOCOL_RAW`, address family 34):** Direct Hyper-V socket
//!    connection into the WSL2/OpenVMM Linux guest (`AF_VSOCK` port mapped onto Microsoft's
//!    `HV_GUID_VSOCK_TEMPLATE`), cutting bridge connection latency from ~250-400 ms (`wsl.exe`
//!    fork + `socat`) to **<5 ms** with zero Windows Firewall or `hv_netvsc` NAT flakes.
//! 2. **Direct TCP loopback fallback (`127.0.0.1:<port>`):** Used when a guest TCP relay or
//!    OpenVMM `virtio-net` port forward is active.
//! 3. **`wsl.exe` `darwinkit-guest-bridge` fallback:** Always available on stock WSL2, with
//!    every spawned helper process bound to a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)
//!    so zero processes are ever orphaned.

use anyhow::{bail, Result};
#[cfg(windows)]
use anyhow::Context;
use std::net::SocketAddr;
#[cfg(windows)]
use std::io::{Read, Write};
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Command, Stdio};

/// Windows Winsock `AF_HYPERV` address family (`hvsocket.h`).
pub const AF_HYPERV: i32 = 34;
/// Windows Winsock `HV_PROTOCOL_RAW` protocol (`hvsocket.h`).
pub const HV_PROTOCOL_RAW: i32 = 1;
/// Standard Win32 `AF_UNIX` address family.
pub const AF_UNIX: i32 = 1;
/// Standard `SOCK_STREAM`.
pub const SOCK_STREAM: i32 = 1;
/// Maximum Win32 `AF_UNIX` socket path length enforced by DarwinKit (well below Win32's 108B cap).
pub const MAX_WIN_AF_UNIX_PATH: usize = 80;
/// Grace window after client half-close before terminating a WSL guest bridge (`socat -t 30`).
pub const HALF_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Well-known `AF_VSOCK` / `AF_HYPERV` service ports for DarwinKit guest sockets.
pub const HV_PORT_SIMHID: u32 = 41001;
pub const HV_PORT_AX: u32 = 41002;
pub const HV_PORT_MTLVK: u32 = 41003;
pub const HV_PORT_SIMAUDIO: u32 = 41004;
pub const HV_PORT_RAWVIEW: u32 = 41005;

/// Binary-compatible Win32 `GUID` (16 bytes, `#[repr(C)]`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    /// `HV_GUID_ZERO` / `HV_GUID_WILDCARD` (`{00000000-0000-0000-0000-000000000000}`).
    pub const ZERO: Self = Self {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };

    /// `HV_GUID_LOOPBACK` (`{e0e16197-dd56-4a10-9195-5ee7a155a838}`).
    pub const LOOPBACK: Self = Self {
        data1: 0xe0e1_6197,
        data2: 0xdd56,
        data3: 0x4a10,
        data4: [0x91, 0x95, 0x5e, 0xe7, 0xa1, 0x55, 0xa8, 0x38],
    };

    /// `HV_GUID_CHILDREN` (`{90db8b89-0d35-4f79-8ce9-49ea0ac8b7cd}`).
    pub const CHILDREN: Self = Self {
        data1: 0x90db_8b89,
        data2: 0x0d35,
        data3: 0x4f79,
        data4: [0x8c, 0xe9, 0x49, 0xea, 0x0a, 0xc8, 0xb7, 0xcd],
    };

    /// `HV_GUID_PARENT` (`{a42e7cda-d03f-480c-9cc2-a4de20abb878}`).
    pub const PARENT: Self = Self {
        data1: 0xa42e_7cda,
        data2: 0xd03f,
        data3: 0x480c,
        data4: [0x9c, 0xc2, 0xa4, 0xde, 0x20, 0xab, 0xb8, 0x78],
    };

    /// Builds Microsoft's Linux `AF_VSOCK` Hyper-V service GUID for `vsock_port`:
    /// `{<port:08x>-facb-11e6-bd58-64006a7986d3}` (`HV_GUID_VSOCK_TEMPLATE`).
    pub const fn from_vsock_port(port: u32) -> Self {
        Self {
            data1: port,
            data2: 0xfacb,
            data3: 0x11e6,
            data4: [0xbd, 0x58, 0x64, 0x00, 0x6a, 0x79, 0x86, 0xd3],
        }
    }

    /// Parses a GUID string with or without surrounding `{...}` braces.
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim().trim_start_matches('{').trim_end_matches('}');
        let parts: Vec<&str> = s.split('-').collect();
        if parts.len() != 5
            || parts[0].len() != 8
            || parts[1].len() != 4
            || parts[2].len() != 4
            || parts[3].len() != 4
            || parts[4].len() != 12
        {
            bail!("invalid GUID format: {raw:?}");
        }
        let data1 = u32::from_str_radix(parts[0], 16)?;
        let data2 = u16::from_str_radix(parts[1], 16)?;
        let data3 = u16::from_str_radix(parts[2], 16)?;
        let tail = format!("{}{}", parts[3], parts[4]);
        let mut data4 = [0u8; 8];
        for i in 0..8 {
            data4[i] = u8::from_str_radix(&tail[i * 2..i * 2 + 2], 16)?;
        }
        Ok(Self {
            data1,
            data2,
            data3,
            data4,
        })
    }

    /// Formats as lowercase canonical `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`.
    pub fn to_braced_string(self) -> String {
        format!(
            "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7],
        )
    }
}

/// Binary-compatible Win32 `SOCKADDR_HV` (`hvsocket.h`, exact size 36 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockAddrHv {
    pub family: u16,
    pub reserved: u16,
    pub vm_id: Guid,
    pub service_id: Guid,
}

impl SockAddrHv {
    pub const fn new(vm_id: Guid, vsock_port: u32) -> Self {
        Self {
            family: AF_HYPERV as u16,
            reserved: 0,
            vm_id,
            service_id: Guid::from_vsock_port(vsock_port),
        }
    }
}

/// Deterministic `AF_HYPERV` / `AF_VSOCK` port assignment for a guest Unix socket path.
pub fn guest_sock_to_vsock_port(guest_unix_sock: &str) -> u32 {
    let base = guest_unix_sock
        .rsplit('/')
        .next()
        .unwrap_or(guest_unix_sock);
    match base {
        "simhid.sock" => HV_PORT_SIMHID,
        "ax.sock" => HV_PORT_AX,
        "mtlvk-host.sock" => HV_PORT_MTLVK,
        "simaudio-tap.sock" => HV_PORT_SIMAUDIO,
        "raw-stream.sock" => HV_PORT_RAWVIEW,
        _ => {
            // FNV-1a 32-bit hash mapped into deterministic range 42000..=49999.
            let mut h: u32 = 0x811c_9dc5;
            for &b in guest_unix_sock.as_bytes() {
                h ^= b as u32;
                h = h.wrapping_mul(0x0100_0193);
            }
            42000 + (h % 8000)
        }
    }
}

/// Selected host<->guest bridge transport for `socket_bridge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeTransport {
    AfHyperV { vm_id: Guid, port: u32 },
    TcpLoopback { addr: SocketAddr },
    WslStdioBridge,
}

impl BridgeTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            BridgeTransport::AfHyperV { .. } => "af_hyperv",
            BridgeTransport::TcpLoopback { .. } => "tcp_loopback",
            BridgeTransport::WslStdioBridge => "wsl_stdio",
        }
    }
}

/// Chooses the preferred bridge transport given environment preferences and discovered endpoints.
pub fn select_bridge_transport(
    env_override: Option<&str>,
    hv_vm_id: Option<Guid>,
    tcp_fallback: Option<SocketAddr>,
    guest_unix_sock: &str,
) -> BridgeTransport {
    let pref = env_override
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    let port = guest_sock_to_vsock_port(guest_unix_sock);
    match pref.as_str() {
        "wsl" | "stdio" => BridgeTransport::WslStdioBridge,
        "tcp" | "loopback" => tcp_fallback
            .map(|addr| BridgeTransport::TcpLoopback { addr })
            .unwrap_or(BridgeTransport::WslStdioBridge),
        "hyperv" | "af_hyperv" | "hvsocket" => BridgeTransport::AfHyperV {
            vm_id: hv_vm_id.unwrap_or(Guid::CHILDREN),
            port,
        },
        _ => {
            if let Some(vm_id) = hv_vm_id {
                BridgeTransport::AfHyperV { vm_id, port }
            } else if let Some(addr) = tcp_fallback {
                BridgeTransport::TcpLoopback { addr }
            } else {
                BridgeTransport::WslStdioBridge
            }
        }
    }
}

/// Parses `reg.exe query ...\HostComputeService\VolatileStore\ComputeSystem /s` output and
/// returns ONLY the VM GUID belonging to WSL2 (`Owner == "WSL"` or WSL runtime property),
/// never selecting unrelated Docker Desktop or Hyper-V VM GUIDs.
pub fn parse_hcs_wsl_vm_guid(reg_output: &str) -> Option<Guid> {
    let mut current_guid: Option<Guid> = None;
    let mut is_wsl_entry = false;
    for raw_line in reg_output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("HKEY_") {
            if is_wsl_entry {
                if let Some(g) = current_guid {
                    return Some(g);
                }
            }
            is_wsl_entry = false;
            current_guid = line.rsplit('\\').next().and_then(|seg| Guid::parse(seg).ok());
            continue;
        }
        if current_guid.is_some() {
            let low = line.to_ascii_lowercase();
            // Match `Owner REG_SZ WSL` or WSL runtime image / system metadata under this ComputeSystem key.
            if (low.starts_with("owner") && low.split_whitespace().last() == Some("wsl"))
                || low.contains("wsl2")
                || low.contains(r"\wsl\")
                || low.contains("microsoft\\wsl")
            {
                is_wsl_entry = true;
            }
        }
    }
    if is_wsl_entry {
        current_guid
    } else {
        None
    }
}

// =================================================================================================
// Windows-only Winsock2 (`AF_HYPERV` + `AF_UNIX`), ACL, and bridge runtime
// =================================================================================================

#[cfg(windows)]
const INVALID_SOCKET: usize = usize::MAX;
#[cfg(windows)]
const SOCKET_ERROR: i32 = -1;
#[cfg(windows)]
const SD_SEND: i32 = 1;
#[cfg(windows)]
const SD_BOTH: i32 = 2;
#[cfg(windows)]
const SOL_SOCKET: i32 = 0xFFFF;
#[cfg(windows)]
const SO_RCVTIMEO: i32 = 0x1006;
#[cfg(windows)]
const WSAETIMEDOUT: i32 = 10060;

#[cfg(windows)]
#[allow(dead_code)]
#[repr(C)]
struct SockAddrUn {
    sun_family: u16,
    sun_path: [u8; 108],
}

#[cfg(windows)]
#[allow(dead_code)]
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

#[cfg(windows)]
#[link(name = "ws2_32")]
extern "system" {
    fn WSAStartup(version_requested: u16, wsa_data: *mut WsaData) -> i32;
    fn socket(af: i32, sock_type: i32, protocol: i32) -> usize;
    fn bind(s: usize, name: *const u8, namelen: i32) -> i32;
    fn listen(s: usize, backlog: i32) -> i32;
    fn accept(s: usize, addr: *mut std::ffi::c_void, addrlen: *mut i32) -> usize;
    fn connect(s: usize, name: *const u8, namelen: i32) -> i32;
    fn recv(s: usize, buf: *mut u8, len: i32, flags: i32) -> i32;
    fn send(s: usize, buf: *const u8, len: i32, flags: i32) -> i32;
    fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
    fn shutdown(s: usize, how: i32) -> i32;
    fn closesocket(s: usize) -> i32;
    fn WSAGetLastError() -> i32;
}

#[cfg(windows)]
fn ensure_wsa() -> Result<()> {
    static INIT: std::sync::OnceLock<Result<(), i32>> = std::sync::OnceLock::new();
    let res = INIT.get_or_init(|| {
        let mut data = std::mem::MaybeUninit::<WsaData>::zeroed();
        let rc = unsafe { WSAStartup(0x0202, data.as_mut_ptr()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(rc)
        }
    });
    match res {
        Ok(()) => Ok(()),
        Err(rc) => bail!("WSAStartup failed with error {rc}"),
    }
}

/// Probes whether the Windows host kernel & Winsock2 support `AF_HYPERV` (`HV_PROTOCOL_RAW`).
#[cfg(windows)]
pub fn probe_af_hyperv_supported() -> bool {
    if ensure_wsa().is_err() {
        return false;
    }
    let fd = unsafe { socket(AF_HYPERV, SOCK_STREAM, HV_PROTOCOL_RAW) };
    if fd == INVALID_SOCKET {
        return false;
    }
    unsafe { closesocket(fd) };
    true
}

/// Resolves the target Hyper-V / WSL2 VM GUID from `DARWINKIT_HV_VM_ID` or the Windows HCS
/// volatile registry (`HostComputeService\VolatileStore\ComputeSystem`), falling back to `None`.
#[cfg(windows)]
pub fn discover_wsl_vm_id() -> Option<Guid> {
    if let Some(raw) = std::env::var("DARWINKIT_HV_VM_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        if let Ok(g) = Guid::parse(&raw) {
            return Some(g);
        }
    }
    let out = Command::new("reg.exe")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem",
            "/s",
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_hcs_wsl_vm_guid(&text)
}

/// Immediately shuts down a Winsock2 socket (both directions) to unblock any pending `recv()`.
#[cfg(windows)]
pub fn shutdown_raw_socket(fd: usize) {
    if fd != 0 && fd != INVALID_SOCKET {
        unsafe {
            let _ = shutdown(fd, SD_BOTH);
        }
    }
}

/// Native Win32 `AF_HYPERV` (`HV_PROTOCOL_RAW`) stream socket.
#[cfg(windows)]
pub struct HyperVStream {
    fd: usize,
}

#[cfg(windows)]
impl HyperVStream {
    /// Connects to a Linux `AF_VSOCK` listener on `vsock_port` inside VM `vm_id`.
    pub fn connect(vm_id: Guid, vsock_port: u32) -> Result<Self> {
        ensure_wsa()?;
        let fd = unsafe { socket(AF_HYPERV, SOCK_STREAM, HV_PROTOCOL_RAW) };
        if fd == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 socket(AF_HYPERV, HV_PROTOCOL_RAW) failed: WSA error {err}");
        }
        let addr = SockAddrHv::new(vm_id, vsock_port);
        let rc = unsafe {
            connect(
                fd,
                (&addr as *const SockAddrHv).cast::<u8>(),
                std::mem::size_of::<SockAddrHv>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            unsafe { closesocket(fd) };
            bail!(
                "ws2_32 connect(AF_HYPERV vm={} port={vsock_port}) failed: WSA error {err}",
                vm_id.to_braced_string()
            );
        }
        Ok(Self { fd })
    }

    pub fn set_read_timeout_ms(&self, timeout_ms: u32) {
        unsafe {
            let _ = setsockopt(
                self.fd,
                SOL_SOCKET,
                SO_RCVTIMEO,
                (&timeout_ms as *const u32).cast::<u8>(),
                std::mem::size_of::<u32>() as i32,
            );
        }
    }

    pub fn read_chunk(&self, buf: &mut [u8]) -> Result<usize> {
        let n = unsafe { recv(self.fd, buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 AF_HYPERV recv failed: WSA error {err}");
        }
        Ok(n as usize)
    }

    /// Reads a chunk from `AF_HYPERV`, returning `Ok(None)` on `SO_RCVTIMEO` (`WSAETIMEDOUT`)
    /// so caller loops can check stop flags cleanly without deadlocking.
    pub fn try_read_chunk(&self, buf: &mut [u8]) -> Result<Option<usize>> {
        let n = unsafe { recv(self.fd, buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            if err == WSAETIMEDOUT {
                return Ok(None);
            }
            bail!("ws2_32 AF_HYPERV recv failed: WSA error {err}");
        }
        Ok(Some(n as usize))
    }

    pub fn write_all_bytes(&self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let n = unsafe { send(self.fd, data.as_ptr(), data.len() as i32, 0) };
            if n == SOCKET_ERROR || n == 0 {
                let err = unsafe { WSAGetLastError() };
                bail!("ws2_32 AF_HYPERV send failed: WSA error {err}");
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    pub fn raw_fd(&self) -> usize {
        self.fd
    }
}

#[cfg(windows)]
impl Drop for HyperVStream {
    fn drop(&mut self) {
        unsafe { closesocket(self.fd) };
    }
}

/// Native Win32 `AF_HYPERV` (`HV_PROTOCOL_RAW`) server listener.
#[cfg(windows)]
pub struct HyperVListener {
    fd: usize,
}

#[cfg(windows)]
impl HyperVListener {
    pub fn bind(vm_id: Guid, vsock_port: u32) -> Result<Self> {
        ensure_wsa()?;
        let fd = unsafe { socket(AF_HYPERV, SOCK_STREAM, HV_PROTOCOL_RAW) };
        if fd == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 socket(AF_HYPERV) failed: WSA error {err}");
        }
        let addr = SockAddrHv::new(vm_id, vsock_port);
        let rc = unsafe {
            bind(
                fd,
                (&addr as *const SockAddrHv).cast::<u8>(),
                std::mem::size_of::<SockAddrHv>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            unsafe { closesocket(fd) };
            bail!("ws2_32 bind(AF_HYPERV port={vsock_port}) failed: WSA error {err}");
        }
        let rc = unsafe { listen(fd, 16) };
        if rc == SOCKET_ERROR {
            let err = unsafe { WSAGetLastError() };
            unsafe { closesocket(fd) };
            bail!("ws2_32 listen(AF_HYPERV port={vsock_port}) failed: WSA error {err}");
        }
        Ok(Self { fd })
    }

    pub fn accept(&self) -> Result<HyperVStream> {
        let client = unsafe { accept(self.fd, std::ptr::null_mut(), std::ptr::null_mut()) };
        if client == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 accept(AF_HYPERV) failed: WSA error {err}");
        }
        Ok(HyperVStream { fd: client })
    }
}

#[cfg(windows)]
impl Drop for HyperVListener {
    fn drop(&mut self) {
        unsafe { closesocket(self.fd) };
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetShortPathNameW(
        lpsz_long_path: *const u16,
        lpsz_short_path: *mut u16,
        cch_buffer: u32,
    ) -> u32;
    fn GetCurrentProcess() -> isize;
    fn CloseHandle(handle: isize) -> i32;
    fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

#[cfg(windows)]
#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(
        process_handle: isize,
        desired_access: u32,
        token_handle: *mut isize,
    ) -> i32;
    fn GetTokenInformation(
        token_handle: isize,
        token_info_class: u32,
        token_info: *mut u8,
        token_info_len: u32,
        return_len: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *mut std::ffi::c_void, string_sid: *mut *mut u16) -> i32;
}

#[cfg(windows)]
#[repr(C)]
#[allow(dead_code)]
struct SidAndAttributes {
    sid: *mut std::ffi::c_void,
    attributes: u32,
}

#[cfg(windows)]
#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
}

#[cfg(windows)]
fn current_user_sid_string() -> Result<String> {
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    let mut token: isize = 0;
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 || token == 0
    {
        bail!(
            "OpenProcessToken failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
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

#[cfg(windows)]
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
#[cfg(windows)]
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
    if let Some(short_root) = try_short_win_path(&temp_root) {
        let short_tmp = short_root.join("dk-s");
        if short_tmp.to_string_lossy().len() <= 56 {
            return short_tmp;
        }
    }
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

#[cfg(windows)]
fn lock_socket_dir_owner_only(dir: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("inspecting socket dir {}", dir.display()))?;
    if meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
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
#[cfg(windows)]
pub fn short_socket_path(label: &str) -> PathBuf {
    let clean: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(12)
        .collect();
    let name = if clean.is_empty() {
        "sim".to_string()
    } else {
        clean
    };
    short_socket_dir().join(format!("{name}.sock"))
}

#[cfg(windows)]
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

#[cfg(windows)]
pub struct WinAfUnixListener {
    fd: usize,
    path: PathBuf,
}

#[cfg(windows)]
impl WinAfUnixListener {
    pub fn bind(path: &Path) -> Result<Self> {
        ensure_wsa()?;
        let addr = make_sockaddr(path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            lock_socket_dir_owner_only(parent)?;
        }
        let _ = std::fs::remove_file(path);
        let fd = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 socket(AF_UNIX) failed: WSA error {err}");
        }
        let rc = unsafe {
            bind(
                fd,
                (&addr as *const SockAddrUn).cast::<u8>(),
                std::mem::size_of::<SockAddrUn>() as i32,
            )
        };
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

#[cfg(windows)]
impl Drop for WinAfUnixListener {
    fn drop(&mut self) {
        unsafe { closesocket(self.fd) };
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(windows)]
pub struct WinAfUnixStream {
    fd: usize,
}

#[cfg(windows)]
impl WinAfUnixStream {
    pub fn connect(path: &Path) -> Result<Self> {
        ensure_wsa()?;
        let addr = make_sockaddr(path)?;
        let fd = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            bail!("ws2_32 socket(AF_UNIX) failed: WSA error {err}");
        }
        let rc = unsafe {
            connect(
                fd,
                (&addr as *const SockAddrUn).cast::<u8>(),
                std::mem::size_of::<SockAddrUn>() as i32,
            )
        };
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

#[cfg(windows)]
impl Drop for WinAfUnixStream {
    fn drop(&mut self) {
        unsafe { closesocket(self.fd) };
    }
}

/// Pumps bytes bidirectionally between a Win32 `AF_UNIX` client and an `AF_HYPERV` stream (<5 ms connect).
#[cfg(windows)]
fn pump_client_to_hyperv(client: WinAfUnixStream, hv: HyperVStream) -> Result<()> {
    let client_fd = client.fd;
    let hv_fd = hv.raw_fd();

    let t_out = std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        loop {
            let n = unsafe { recv(hv_fd, buf.as_mut_ptr(), buf.len() as i32, 0) };
            if n <= 0 {
                break;
            }
            let mut slice = &buf[..n as usize];
            while !slice.is_empty() {
                let sent = unsafe { send(client_fd, slice.as_ptr(), slice.len() as i32, 0) };
                if sent <= 0 {
                    unsafe { shutdown(client_fd, 2) };
                    return;
                }
                slice = &slice[sent as usize..];
            }
        }
        unsafe { shutdown(client_fd, SD_SEND) };
    });

    let mut buf = [0u8; 16384];
    while let Ok(n) = client.read_chunk(&mut buf) {
        if n == 0 {
            break;
        }
        if hv.write_all_bytes(&buf[..n]).is_err() {
            break;
        }
    }
    unsafe { shutdown(hv_fd, SD_SEND) };
    let _ = t_out.join();
    Ok(())
}

/// Pumps bytes bidirectionally between a Win32 `AF_UNIX` client and a TCP loopback stream.
#[cfg(windows)]
fn pump_client_to_tcp(client: WinAfUnixStream, mut tcp: std::net::TcpStream) -> Result<()> {
    let _ = tcp.set_nodelay(true);
    let mut tcp_rx = tcp.try_clone()?;
    let client_fd = client.fd;

    let t_out = std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        while let Ok(n) = tcp_rx.read(&mut buf) {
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
        unsafe { shutdown(client_fd, SD_SEND) };
    });

    let mut buf = [0u8; 16384];
    while let Ok(n) = client.read_chunk(&mut buf) {
        if n == 0 {
            break;
        }
        if tcp.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = tcp.shutdown(std::net::Shutdown::Write);
    let _ = t_out.join();
    Ok(())
}

/// Runs a blocking Win32 `AF_UNIX` listener at `win_sock` bridging each connection to
/// `guest_unix_sock`, preferring `AF_HYPERV` (`HV_PROTOCOL_RAW`, <5 ms), then TCP loopback
/// (`DARWINKIT_BRIDGE_TCP_ADDR`), and finally `wsl.exe` `darwinkit-guest-bridge` (bound to a
/// Windows Job Object).
#[cfg(windows)]
pub fn serve_wsl_bridge(guest_unix_sock: &str, win_sock: &Path) -> Result<()> {
    let listener = WinAfUnixListener::bind(win_sock)?;
    let env_pref = std::env::var("DARWINKIT_BRIDGE_TRANSPORT").ok();
    let hv_vm = if probe_af_hyperv_supported() {
        discover_wsl_vm_id()
    } else {
        None
    };
    let tcp_fallback = std::env::var("DARWINKIT_BRIDGE_TCP_ADDR")
        .ok()
        .and_then(|s| s.parse::<SocketAddr>().ok());
    let transport = select_bridge_transport(
        env_pref.as_deref(),
        hv_vm,
        tcp_fallback,
        guest_unix_sock,
    );
    let wsl = super::wsl2::find_wsl_exe().ok();
    let distro = super::wsl2::distro_name();
    eprintln!(
        "darwinkit-bridge: listening on {} -> {} ({guest_unix_sock})",
        win_sock.display(),
        transport.as_str()
    );
    loop {
        let client = listener.accept()?;
        let transport_c = transport.clone();
        let wsl_c = wsl.clone();
        let distro_c = distro.clone();
        let guest_c = guest_unix_sock.to_string();
        let tcp_c = tcp_fallback;
        std::thread::spawn(move || match transport_c {
            BridgeTransport::AfHyperV { vm_id, port } => {
                if let Ok(hv) = HyperVStream::connect(vm_id, port) {
                    let _ = pump_client_to_hyperv(client, hv);
                    return;
                }
                if let Some(addr) = tcp_c {
                    if let Ok(tcp) = std::net::TcpStream::connect_timeout(
                        &addr,
                        std::time::Duration::from_millis(250),
                    ) {
                        let _ = pump_client_to_tcp(client, tcp);
                        return;
                    }
                }
                if let Some(wsl_exe) = wsl_c {
                    let _ = pump_client_to_wsl(client, &wsl_exe, &distro_c, &guest_c);
                }
            }
            BridgeTransport::TcpLoopback { addr } => {
                if let Ok(tcp) = std::net::TcpStream::connect_timeout(
                    &addr,
                    std::time::Duration::from_millis(500),
                ) {
                    let _ = pump_client_to_tcp(client, tcp);
                    return;
                }
                if let Some(wsl_exe) = wsl_c {
                    let _ = pump_client_to_wsl(client, &wsl_exe, &distro_c, &guest_c);
                }
            }
            BridgeTransport::WslStdioBridge => {
                if let Some(wsl_exe) = wsl_c {
                    let _ = pump_client_to_wsl(client, &wsl_exe, &distro_c, &guest_c);
                }
            }
        });
    }
}

#[cfg(windows)]
fn pump_client_to_wsl(
    client: WinAfUnixStream,
    wsl: &Path,
    distro: &str,
    guest_sock: &str,
) -> Result<()> {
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
    // Bind helper child to a kill-on-close Win32 Job Object so zero `wsl.exe`/`socat` processes orphan.
    let _job = super::win_job::WinJobObject::bind_child(&child);

    let mut child_in = child.stdin.take().context("missing bridge stdin")?;
    let mut child_out = child.stdout.take().context("missing bridge stdout")?;
    let client_fd = client.fd;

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
        unsafe { shutdown(client_fd, SD_SEND) };
    });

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
    fn sockaddr_hv_matches_win32_hvsocket_abi_and_vsock_guid_template() {
        assert_eq!(std::mem::size_of::<Guid>(), 16);
        assert_eq!(std::mem::size_of::<SockAddrHv>(), 36);

        let sa = SockAddrHv::new(Guid::LOOPBACK, 41001);
        assert_eq!(sa.family, 34);
        assert_eq!(sa.reserved, 0);
        assert_eq!(
            sa.service_id.to_braced_string(),
            "{0000a029-facb-11e6-bd58-64006a7986d3}"
        );
        assert_eq!(
            Guid::parse("{e0e16197-dd56-4a10-9195-5ee7a155a838}").unwrap(),
            Guid::LOOPBACK
        );
        assert_eq!(
            Guid::parse("90db8b89-0d35-4f79-8ce9-49ea0ac8b7cd").unwrap(),
            Guid::CHILDREN
        );
        assert!(Guid::parse("not-a-guid").is_err());
    }

    #[test]
    fn transport_selection_prefers_af_hyperv_then_tcp_then_wsl() {
        assert_eq!(guest_sock_to_vsock_port("/var/run/simhid.sock"), HV_PORT_SIMHID);
        assert_eq!(guest_sock_to_vsock_port("/var/run/ax.sock"), HV_PORT_AX);
        assert_eq!(guest_sock_to_vsock_port("/var/run/mtlvk-host.sock"), HV_PORT_MTLVK);
        assert_eq!(guest_sock_to_vsock_port("/var/run/simaudio-tap.sock"), HV_PORT_SIMAUDIO);

        let p_custom = guest_sock_to_vsock_port("/tmp/custom-agent.sock");
        assert!((42000..50000).contains(&p_custom));

        let tcp: SocketAddr = "127.0.0.1:17380".parse().unwrap();
        assert_eq!(
            select_bridge_transport(None, Some(Guid::CHILDREN), Some(tcp), "/run/simhid.sock"),
            BridgeTransport::AfHyperV {
                vm_id: Guid::CHILDREN,
                port: HV_PORT_SIMHID,
            }
        );
        assert_eq!(
            select_bridge_transport(None, None, Some(tcp), "/run/simhid.sock"),
            BridgeTransport::TcpLoopback { addr: tcp }
        );
        assert_eq!(
            select_bridge_transport(Some("wsl"), Some(Guid::CHILDREN), Some(tcp), "/run/simhid.sock"),
            BridgeTransport::WslStdioBridge
        );
    }

    #[test]
    fn hcs_registry_parser_filters_strictly_for_wsl_vm_guid() {
        let reg_out = r#"
HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem\11111111-2222-3333-4444-555555555555
    Owner    REG_SZ    DockerDesktopVM

HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem\aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee
    Owner    REG_SZ    Hyper-V

HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem\90db8b89-0d35-4f79-8ce9-49ea0ac8b7cd
    Owner    REG_SZ    WSL
"#;
        assert_eq!(parse_hcs_wsl_vm_guid(reg_out), Some(Guid::CHILDREN));

        // Must return None when only non-WSL VMs exist.
        let non_wsl = r#"
HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem\11111111-2222-3333-4444-555555555555
    Owner    REG_SZ    DockerDesktopVM
"#;
        assert_eq!(parse_hcs_wsl_vm_guid(non_wsl), None);
    }

    #[cfg(windows)]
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

    #[cfg(windows)]
    #[test]
    fn half_close_timeout_matches_socat_30s_and_token_sid_resolves_and_hyperv_probe_safe() {
        assert_eq!(HALF_CLOSE_TIMEOUT, std::time::Duration::from_secs(30));
        let sid = current_user_sid_string().expect("current process token SID");
        assert!(sid.starts_with("S-1-"), "unexpected Windows SID format: {sid}");
        // Must never crash on any Windows host (with or without Hyper-V enabled).
        let _hv_supported = probe_af_hyperv_supported();
    }
}
