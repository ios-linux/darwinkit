//! mDNSResponder stand-in (`x86sim ctl mdnsresponder SOCKET`, the boot): every process's libsystem_dnssd talks to
//! /var/run/mDNSResponder, linked to SOCKET, as the simulator talks to the Mac's daemon. Protocol: Apple's
//! mDNSShared/dnssd_ipc.h, VERSION 1: a 28-byte big-endian header (version, datalen, ipc_flags, op, client_context[8]
//! echoed raw, reg_index) and data. A request's 4-byte error code goes back on its connection, or on the socketpair end
//! a subordinate request (shared connection, record operations) sent with SCM_RIGHTS (its data then starts with an
//! empty control path). Replies: header with the reply op, then flags, interface, error and the operation's fields.
//! Answered: GetAddrInfo and QueryRecord (real DNS, services::dns; /etc/hosts as a fallback), GetProperty, GetPID, and
//! Bonjour on the device itself plus optional cross-device / cross-runner discovery via `x86sim ctl mdnsbroker` when
//! `X86SIM_MDNS_BROKER` is set, and optionally the host's network (wire mDNS, `X86SIM_MDNS_WIRE`: mdns/wire.rs).
//! Every request is logged at debug (X86SIM_LOG=x86sim_core::services::mdns=debug).
mod wire;

use super::dns::{self, Lookup, Record};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tracing::debug;

const VERSION: u32 = 1;
const IPC_FLAGS_NOREPLY: u32 = 1;
const IPC_FLAGS_NOERRSD: u32 = 4;
const CONNECTION: u32 = 1;
const REG_RECORD: u32 = 2;
const REMOVE_RECORD: u32 = 3;
const ENUMERATION: u32 = 4;
const REG_SERVICE: u32 = 5;
const BROWSE: u32 = 6;
const RESOLVE: u32 = 7;
const QUERY: u32 = 8;
const RECONFIRM: u32 = 9;
const ADD_RECORD: u32 = 10;
const UPDATE_RECORD: u32 = 11;
const SETDOMAIN: u32 = 12;
const GETPROPERTY: u32 = 13;
const PORT_MAPPING: u32 = 14;
const ADDRINFO: u32 = 15;
const GETPID: u32 = 17;
const RELEASE: u32 = 18;
const CONNECTION_DELEGATE: u32 = 19;
const CANCEL: u32 = 63;

const IF_LOCAL_ONLY: u32 = u32::MAX; // kDNSServiceInterfaceIndexLocalOnly
const LOOPBACK_IFINDEX: u32 = 1; // Linux lo
const PRIMARY_TXT_REG_INDEX: u32 = 0xffff_ffff;
const CONN_QUEUE_CAP: usize = 256;
const BROKER_MAX_LINE: usize = 65_536;
const BROKER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BROKER_PEERS: usize = 64;

/// enumeration_reply_op (64) .. addrinfo_reply_op (72)
fn reply_op(op: u32) -> u32 {
    match op {
        ENUMERATION..=QUERY => op + 60,
        REG_RECORD => 69,
        GETPROPERTY..=ADDRINFO => op + 57,
        _ => 0,
    }
}
const F_MORE_COMING: u32 = 0x1;
const F_ADD: u32 = 0x2;
const F_DEFAULT: u32 = 0x4;
const F_RETURN_INTERMEDIATES: u32 = 0x1000;
const F_TIMEOUT: u32 = 0x10000;
const ERR_NONE: i32 = 0;
const ERR_NOSUCHNAME: i32 = -65538;
const ERR_BADPARAM: i32 = -65540;
const ERR_NOSUCHRECORD: i32 = -65554;
const ERR_NATPM_UNSUPPORTED: i32 = -65564;
const T_A: u16 = 1;
const T_AAAA: u16 = 28;
const T_CNAME: u16 = 5;
const T_TXT: u16 = 16;
const T_SRV: u16 = 33;
/// mDNSResponder's probing before a registration is answered
const REG_PROBE: Duration = Duration::from_millis(750);

/// The Linux interface of the IPv4 default route (answers carry the interface they came in on, as the real daemon's
/// do). Darling's interface list (NET_RT_IFLIST, getifaddrs) is Linux's, so the index means the same.
pub fn default_ifindex() -> u32 {
    let t = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let dev = t.lines().skip(1).map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|p| p.len() > 3 && p[1] == "00000000" && u32::from_str_radix(p[3], 16).is_ok_and(|f| f & 2 != 0));
    let idx = dev.and_then(|p| std::fs::read_to_string(format!("/sys/class/net/{}/ifindex", p[0])).ok());
    idx.and_then(|i| i.trim().parse().ok()).unwrap_or(0)
}

/// Queries the Linux kernel routing table via NETLINK_ROUTE (RTM_GETROUTE) and extracts RTA_OIF,
/// which returns the exact egress interface index chosen by Linux policy routing and main tables
/// for both IPv4 and IPv6 (even when preferred source IP belongs to another interface).
fn netlink_route_oif(ip: IpAddr) -> Option<u32> {
    const RTM_GETROUTE: u16 = 26;
    const RTM_NEWROUTE: u16 = 24;
    const NLM_F_REQUEST: u16 = 1;
    const RTA_DST: u16 = 1;
    const RTA_OIF: u16 = 4;

    let (family, dst_len, dst_bytes): (u8, u8, Vec<u8>) = match ip {
        IpAddr::V4(v4) => (libc::AF_INET as u8, 32, v4.octets().to_vec()),
        IpAddr::V6(v6) => (libc::AF_INET6 as u8, 128, v6.octets().to_vec()),
    };
    let rta_len = (4 + dst_bytes.len()) as u16;
    let rta_padded = ((rta_len as usize) + 3) & !3;
    let total_len = (16 + 12 + rta_padded) as u32;

    let mut req = vec![0u8; total_len as usize];
    req[0..4].copy_from_slice(&total_len.to_ne_bytes());
    req[4..6].copy_from_slice(&RTM_GETROUTE.to_ne_bytes());
    req[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    req[8..12].copy_from_slice(&1u32.to_ne_bytes()); // seq
    // rtmsg (12 bytes at offset 16): family, dst_len, src_len, tos, table, protocol, scope, type, flags
    req[16] = family;
    req[17] = dst_len;
    // rtattr at offset 28: rta_len, rta_type=RTA_DST, payload
    req[28..30].copy_from_slice(&rta_len.to_ne_bytes());
    req[30..32].copy_from_slice(&RTA_DST.to_ne_bytes());
    req[32..32 + dst_bytes.len()].copy_from_slice(&dst_bytes);

    // SAFETY: Standard Linux NETLINK_ROUTE socket lifecycle; fd closed before returning.
    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE);
        if fd < 0 {
            return None;
        }
        let tv = libc::timeval { tv_sec: 1, tv_usec: 0 };
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        let mut sa: libc::sockaddr_nl = std::mem::zeroed();
        sa.nl_family = libc::AF_NETLINK as u16;
        let sent = libc::sendto(
            fd,
            req.as_ptr().cast(),
            req.len(),
            0,
            (&sa as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        );
        if sent != req.len() as isize {
            libc::close(fd);
            return None;
        }
        let mut buf = [0u8; 4096];
        let n = libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0);
        libc::close(fd);
        if n < 28 {
            return None;
        }
        let n = n as usize;
        let nlmsg_len = u32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
        let nlmsg_type = u16::from_ne_bytes(buf[4..6].try_into().ok()?);
        if nlmsg_type != RTM_NEWROUTE || nlmsg_len > n || nlmsg_len < 28 {
            return None;
        }
        let mut pos = 28usize;
        while pos + 4 <= nlmsg_len {
            let attr_len = u16::from_ne_bytes(buf[pos..pos + 2].try_into().ok()?) as usize;
            let attr_type = u16::from_ne_bytes(buf[pos + 2..pos + 4].try_into().ok()?);
            if attr_len < 4 || pos + attr_len > nlmsg_len {
                break;
            }
            if attr_type == RTA_OIF && attr_len >= 8 {
                let oif = u32::from_ne_bytes(buf[pos + 4..pos + 8].try_into().ok()?);
                if oif != 0 {
                    return Some(oif);
                }
            }
            pos += (attr_len + 3) & !3;
        }
        None
    }
}

fn proc_route_ifindex_v4(ip: Ipv4Addr) -> Option<u32> {
    let target = u32::from_ne_bytes(ip.octets());
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    let mut best: Option<(u32, u32, String)> = None;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() <= 7 {
            continue;
        }
        let Ok(dest) = u32::from_str_radix(cols[1], 16) else { continue };
        let Ok(flags) = u32::from_str_radix(cols[3], 16) else { continue };
        let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
        let Ok(mask) = u32::from_str_radix(cols[7], 16) else { continue };
        if flags & 1 == 0 {
            continue;
        }
        if (target & mask) == (dest & mask) {
            let prefix_len = mask.count_ones();
            let better = best.as_ref().is_none_or(|(bp, bm, _)| prefix_len > *bp || (prefix_len == *bp && metric < *bm));
            if better {
                best = Some((prefix_len, metric, cols[0].to_string()));
            }
        }
    }
    let (_, _, dev) = best?;
    std::fs::read_to_string(format!("/sys/class/net/{dev}/ifindex")).ok()?.trim().parse::<u32>().ok().filter(|&i| i != 0)
}

#[derive(Clone, Copy, Debug)]
struct PeerRoute {
    ifindex: u32,
    same_machine: bool,
}

fn advertised_route(ip: IpAddr, oif: Option<u32>, interfaces: &[crate::host::HostInterface]) -> Option<PeerRoute> {
    // Every runner owns loopback literals. A peer advertising one supplies no evidence of locality.
    if ip.is_loopback() {
        return None;
    }
    let owner = interfaces
        .iter()
        .filter(|i| i.ifindex != 0 && i.addr_info.iter().any(|a| a.local == ip))
        .min_by_key(|i| (i.has_flag("LOOPBACK"), i.ifindex))
        .map(|i| i.ifindex);
    let ifindex = owner.or(oif.filter(|&idx| idx != 0))?;
    Some(PeerRoute { ifindex, same_machine: owner.is_some() || oif == Some(LOOPBACK_IFINDEX) })
}

fn resolve_peer_route(ip: IpAddr) -> Option<PeerRoute> {
    let oif = netlink_route_oif(ip).or_else(|| match ip {
        IpAddr::V4(v4) => proc_route_ifindex_v4(v4),
        IpAddr::V6(_) => None,
    });
    advertised_route(ip, oif, &crate::host::ip_json(&["addr", "show"]))
}

/// DNS-SD interface for a peer address in the responder's network namespace.
pub fn resolve_route_ifindex(ip: IpAddr) -> Option<u32> {
    resolve_peer_route(ip).map(|route| route.ifindex)
}

#[derive(Debug)]
struct Short;

/// Big-endian field reader over a request's data (dnssd_ipc.c's get_* functions)
struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Short> {
        let b = self.d.get(self.p..self.p + N).ok_or(Short)?;
        self.p += N;
        Ok(b.try_into().unwrap())
    }
    fn u32(&mut self) -> Result<u32, Short> {
        self.take().map(u32::from_be_bytes)
    }
    fn u16(&mut self) -> Result<u16, Short> {
        self.take().map(u16::from_be_bytes)
    }
    fn exact(&mut self, n: usize) -> Result<Vec<u8>, Short> {
        let end = self.p.checked_add(n).ok_or(Short)?;
        let b = self.d.get(self.p..end).ok_or(Short)?;
        self.p = end;
        Ok(b.to_vec())
    }
    fn string(&mut self) -> Result<String, Short> {
        let rest = self.d.get(self.p..).ok_or(Short)?;
        let e = rest.iter().position(|&b| b == 0).ok_or(Short)?;
        let v = String::from_utf8_lossy(&rest[..e]).into_owned();
        self.p += e + 1;
        Ok(v)
    }
}

fn s(v: &str) -> Vec<u8> {
    let mut b = v.as_bytes().to_vec();
    b.push(0);
    b
}

/// "_x._tcp" / "_x._tcp." -> "_x._tcp." (lower case: DNS names compare case-insensitively; subtypes ignored)
pub fn norm_type(regtype: &str) -> String {
    dotted(&regtype.split(',').next().unwrap_or("").to_lowercase())
}

pub fn norm_domain(domain: &str) -> String {
    dotted(&if domain.is_empty() { "local.".to_string() } else { domain.to_lowercase() })
}

fn dotted(name: &str) -> String {
    if name.ends_with('.') {
        name.to_string()
    } else {
        name.to_string() + "."
    }
}

/// DNSServiceConstructFullName's escaping of a service instance name
pub fn escape_label(name: &str) -> String {
    name.chars().flat_map(|c| if c == '.' || c == '\\' { vec!['\\', c] } else { vec![c] }).collect()
}

fn wire_name(name: &str) -> Vec<u8> {
    name.trim_end_matches('.').split('.').flat_map(|l| std::iter::once(l.len() as u8).chain(l.bytes())).chain([0]).collect()
}

fn short_host() -> String {
    let h = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    h.trim().split('.').next().unwrap_or("").to_string()
}

fn sanitize_label(raw: &str, max_len: usize) -> String {
    let clean: String = raw.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(max_len).collect();
    if clean.is_empty() { "sim".to_string() } else { clean }
}

fn ct_eq(a: &str, b: &str) -> bool {
    use sha2::Digest;
    let ha = sha2::Sha256::digest(a.as_bytes());
    let hb = sha2::Sha256::digest(b.as_bytes());
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= ha[i] ^ hb[i];
    }
    diff == 0 && a.len() == b.len()
}

type Ctx = [u8; 8];
type Key = (u64, Ctx);

#[derive(Clone, Debug)]
struct Reg {
    reg_id: u64,
    generation: u64,
    name: String,
    rtype: String,
    domain: String,
    host: String,
    port: Vec<u8>,
    txt: Vec<u8>,
    ttl: u32,
    ifindex: u32,
    live: bool,
    advertise_ip: Option<IpAddr>,
    same_machine: bool,
}

impl Reg {
    fn full_name(&self) -> String {
        escape_label(&self.name) + "." + &self.rtype + &self.domain
    }
}

/// Broker wire-format registration owned by a peer responder session.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerReg {
    pub peer_id: String,
    pub reg_id: u64,
    pub generation: u64,
    pub name: String,
    pub rtype: String,
    pub domain: String,
    pub host: String,
    pub port: [u8; 2],
    pub txt: Vec<u8>,
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    pub advertise_ip: Option<String>,
}

fn default_ttl() -> u32 {
    120
}

impl BrokerReg {
    fn from_local(peer_id: &str, r: &Reg, fallback_ip: Option<IpAddr>) -> Option<Self> {
        if r.ifindex == IF_LOCAL_ONLY {
            return None;
        }
        let port = if r.port.len() >= 2 { [r.port[0], r.port[1]] } else { [0, 0] };
        Some(BrokerReg {
            peer_id: peer_id.to_string(),
            reg_id: r.reg_id,
            generation: r.generation,
            name: r.name.clone(),
            rtype: r.rtype.clone(),
            domain: r.domain.clone(),
            host: r.host.clone(),
            port,
            txt: r.txt.clone(),
            ttl: if r.ttl > 0 { r.ttl } else { 120 },
            advertise_ip: r.advertise_ip.or(fallback_ip).map(|ip| ip.to_string()),
        })
    }

    fn into_remote_reg(self, srv: &Server) -> Reg {
        let advertise_ip = self.advertise_ip.as_deref().and_then(|s| s.parse::<IpAddr>().ok());
        let route = advertise_ip.filter(|ip| !ip.is_loopback()).and_then(|ip| (srv.route_resolver)(ip));
        Reg {
            reg_id: self.reg_id,
            generation: self.generation,
            name: self.name,
            rtype: norm_type(&self.rtype),
            domain: norm_domain(&self.domain),
            host: dotted(&self.host),
            port: self.port.to_vec(),
            txt: if self.txt.is_empty() { vec![0] } else { self.txt },
            ttl: if self.ttl > 0 { self.ttl } else { 120 },
            ifindex: route.map_or(srv.ifindex, |r| r.ifindex),
            live: true,
            advertise_ip,
            same_machine: route.is_some_and(|r| r.same_machine),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
enum BrokerMsg {
    Hello { peer_id: String, token: Option<String> },
    Snapshot { peer_id: String, #[serde(default)] epoch: u64, regs: Vec<BrokerReg> },
    Upsert { peer_id: String, #[serde(default)] epoch: u64, reg: BrokerReg },
    Remove { peer_id: String, #[serde(default)] epoch: u64, reg_id: u64 },
    PeerGone { peer_id: String, #[serde(default)] epoch: u64 },
}

/// A client connection (bounded non-blocking outbound writer so a stalled guest can never block the registry)
pub struct Conn {
    id: u64,
    tx: Mutex<Option<SyncSender<Vec<u8>>>>,
    sock_shutdown: Mutex<Option<UnixStream>>,
    cancelled: Mutex<HashSet<Ctx>>,
    closed: AtomicBool,
}

impl Conn {
    fn new(id: u64, write_sock: UnixStream) -> Arc<Self> {
        let shutdown_dup = write_sock.try_clone().ok();
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(CONN_QUEUE_CAP);
        let conn = Arc::new(Conn {
            id,
            tx: Mutex::new(Some(tx)),
            sock_shutdown: Mutex::new(shutdown_dup),
            cancelled: Mutex::new(HashSet::new()),
            closed: AtomicBool::new(false),
        });
        let conn_w = conn.clone();
        std::thread::spawn(move || {
            let mut sock = write_sock;
            while let Ok(buf) = rx.recv() {
                if sock.write_all(&buf).is_err() {
                    conn_w.mark_closed();
                    break;
                }
            }
        });
        conn
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.tx.lock().unwrap().take();
        if let Some(s) = self.sock_shutdown.lock().unwrap().take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn send(&self, data: &[u8]) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let guard = self.tx.lock().unwrap();
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        match tx.try_send(data.to_vec()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                drop(guard);
                self.mark_closed();
                false
            }
        }
    }

    /// header (version, length, ipc flags, op, context, reg index), then flags, interface, error and `body`
    fn reply(&self, op: u32, ctx: &Ctx, flags: u32, ifindex: u32, err: i32, body: &[u8]) {
        if self.closed.load(Ordering::SeqCst) || self.cancelled.lock().unwrap().contains(ctx) {
            return;
        }
        let head = [VERSION, 12 + body.len() as u32, 0, op].map(u32::to_be_bytes).concat();
        self.send(&[&head, &ctx[..], &[0; 4], &flags.to_be_bytes(), &ifindex.to_be_bytes(), &err.to_be_bytes(), body].concat());
    }
}

struct QuerySub {
    key: Key,
    name_lc: String,
    rrtype: u16,
    rrclass: u16,
    ifindex: u32,
    conn: Arc<Conn>,
}

#[derive(Default)]
struct Registry {
    regs: Vec<(Key, Reg)>,
    /// Remote registrations imported from `mdnsbroker`, keyed by (peer_id, reg_id)
    remote_regs: HashMap<(String, u64), Reg>,
    /// Highest broker epoch observed per remote peer_id so stale PeerGone/deltas cannot clobber reconnects
    remote_epoch: HashMap<String, u64>,
    browses: Vec<(Key, (String, String, u32), Arc<Conn>)>,
    txt_queries: Vec<QuerySub>,
}

/// Configuration for optional cross-device / cross-runner discovery broker syncing.
#[derive(Clone, Debug, Default)]
pub struct BrokerConfig {
    pub broker_addr: Option<String>,
    pub token: Option<String>,
    pub advertise_ip: Option<IpAddr>,
    pub node_name: Option<String>,
    pub probe_delay: Option<Duration>,
}

impl BrokerConfig {
    pub fn from_env() -> Self {
        let broker_addr = std::env::var("X86SIM_MDNS_BROKER").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let token = std::env::var("X86SIM_MDNS_TOKEN").ok().filter(|s| !s.is_empty());
        let advertise_ip = std::env::var("X86SIM_MDNS_ADVERTISE_IP").ok().and_then(|s| s.trim().parse::<IpAddr>().ok());
        let node_name = std::env::var("X86SIM_MDNS_NODE").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        BrokerConfig { broker_addr, token, advertise_ip, node_name, probe_delay: None }
    }
}

/// The daemon: Bonjour on this device (registrations and browses of every client connection) plus optional broker sync.
pub struct Server {
    ifindex: u32,
    peer_id: String,
    local_hostname: String,
    advertise_ip: Option<IpAddr>,
    probe_delay: Duration,
    route_resolver: Arc<dyn Fn(IpAddr) -> Option<PeerRoute> + Send + Sync>,
    reg: Mutex<Registry>,
    next: AtomicU64,
    next_reg_id: AtomicU64,
    next_gen: AtomicU64,
    broker_tx: Mutex<Option<SyncSender<BrokerMsg>>>,
    broker_dirty: AtomicBool,
}

fn browse_body(r: &Reg) -> Vec<u8> {
    [s(&r.name), s(&r.rtype), s(&r.domain)].concat()
}

fn rr(name: &str, t: u16, class: u16, rdata: &[u8], ttl: u32) -> Vec<u8> {
    [&s(name), &t.to_be_bytes()[..], &class.to_be_bytes(), &(rdata.len() as u16).to_be_bytes(), rdata, &ttl.to_be_bytes()].concat()
}

impl Server {
    pub fn new(ifindex: u32, cfg: BrokerConfig) -> Arc<Self> {
        Self::with_peer_routes(ifindex, cfg, Arc::new(resolve_peer_route))
    }

    pub fn new_with_route_resolver(
        ifindex: u32,
        cfg: BrokerConfig,
        route_resolver: Arc<dyn Fn(IpAddr) -> Option<u32> + Send + Sync>,
    ) -> Arc<Self> {
        Self::with_peer_routes(ifindex, cfg, Arc::new(move |ip| {
            route_resolver(ip).filter(|&idx| idx != 0).map(|ifindex| PeerRoute { ifindex, same_machine: ifindex == LOOPBACK_IFINDEX })
        }))
    }

    fn with_peer_routes(ifindex: u32, cfg: BrokerConfig, route_resolver: Arc<dyn Fn(IpAddr) -> Option<PeerRoute> + Send + Sync>) -> Arc<Self> {
        let pid = std::process::id();
        static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let base_node = cfg.node_name.clone().unwrap_or_else(short_host);
        let suffix = format!("-{pid}-{seq}");
        let peer_id = format!("{}{suffix}", sanitize_label(&base_node, 32));
        let local_hostname = if cfg.broker_addr.is_some() || cfg.node_name.is_some() {
            format!("{}{suffix}.local.", sanitize_label(&base_node, 32))
        } else {
            format!("{}.local.", sanitize_label(&base_node, 48))
        };
        let srv = Arc::new(Server {
            ifindex,
            peer_id,
            local_hostname,
            advertise_ip: cfg.advertise_ip,
            probe_delay: cfg.probe_delay.unwrap_or(REG_PROBE),
            route_resolver,
            reg: Mutex::new(Registry::default()),
            next: AtomicU64::new(1),
            next_reg_id: AtomicU64::new(1),
            next_gen: AtomicU64::new(1),
            broker_tx: Mutex::new(None),
            broker_dirty: AtomicBool::new(false),
        });
        if let Some(addr) = cfg.broker_addr {
            srv.start_broker_client(addr, cfg.token);
        }
        srv
    }

    fn start_broker_client(self: &Arc<Self>, addr: String, token: Option<String>) {
        let (tx, rx) = mpsc::sync_channel::<BrokerMsg>(256);
        *self.broker_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let srv = self.clone();
        std::thread::spawn(move || {
            let mut backoff = Duration::from_millis(100);
            loop {
                match TcpStream::connect(&addr) {
                    Ok(mut write_stream) => {
                        backoff = Duration::from_millis(100);
                        let _ = write_stream.set_nodelay(true);
                        let _ = write_stream.set_write_timeout(Some(BROKER_WRITE_TIMEOUT));
                        let Ok(reader_stream) = write_stream.try_clone() else {
                            std::thread::sleep(backoff);
                            continue;
                        };
                        let hello = BrokerMsg::Hello { peer_id: srv.peer_id.clone(), token: token.clone() };
                        if write_broker_msg(&mut write_stream, &hello).is_err() {
                            std::thread::sleep(backoff);
                            continue;
                        }
                        srv.broker_dirty.store(false, Ordering::Release);
                        let init_regs = srv.live_local_broker_regs();
                        let mut init_ok = true;
                        for frame in broker_snapshot_frames(&srv.peer_id, 0, &init_regs) {
                            if write_broker_msg(&mut write_stream, &frame).is_err() {
                                init_ok = false;
                                break;
                            }
                        }
                        if !init_ok {
                            std::thread::sleep(backoff);
                            continue;
                        }
                        let stop = Arc::new(AtomicBool::new(false));
                        let stop_r = stop.clone();
                        let srv_r = srv.clone();
                        let reader_handle = std::thread::spawn(move || {
                            let mut br = BufReader::new(reader_stream);
                            while !stop_r.load(Ordering::Relaxed) {
                                match read_broker_msg(&mut br) {
                                    Ok(Some(msg)) => srv_r.apply_broker_msg(msg),
                                    Ok(None) | Err(_) => break,
                                }
                            }
                            stop_r.store(true, Ordering::Relaxed);
                        });
                        while !stop.load(Ordering::Relaxed) {
                            if srv.broker_dirty.swap(false, Ordering::AcqRel) {
                                let regs = srv.live_local_broker_regs();
                                let mut failed = false;
                                for frame in broker_snapshot_frames(&srv.peer_id, 0, &regs) {
                                    if write_broker_msg(&mut write_stream, &frame).is_err() {
                                        failed = true;
                                        break;
                                    }
                                }
                                if failed {
                                    stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                                continue;
                            }
                            match rx.recv_timeout(Duration::from_millis(200)) {
                                Ok(msg) => {
                                    let frames = match msg {
                                        BrokerMsg::Snapshot { peer_id, epoch, regs } => broker_snapshot_frames(&peer_id, epoch, &regs),
                                        other => vec![other],
                                    };
                                    let mut failed = false;
                                    for frame in &frames {
                                        if write_broker_msg(&mut write_stream, frame).is_err() {
                                            failed = true;
                                            break;
                                        }
                                    }
                                    if failed {
                                        stop.store(true, Ordering::Relaxed);
                                        break;
                                    }
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                                Err(mpsc::RecvTimeoutError::Disconnected) => {
                                    stop.store(true, Ordering::Relaxed);
                                    return;
                                }
                            }
                        }
                        let _ = write_stream.shutdown(std::net::Shutdown::Both);
                        let _ = reader_handle.join();
                        srv.clear_all_remote();
                    }
                    Err(_) => {
                        // Drain queued deltas while offline; reconnect sends a fresh Snapshot.
                        while rx.try_recv().is_ok() {}
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(2));
                    }
                }
            }
        });
    }

    fn emit_broker(&self, msg: BrokerMsg) {
        if let Some(tx) = self.broker_tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if tx.try_send(msg).is_err() {
                // Queue overflow: mark dirty so the broker writer loop emits a fresh Snapshot once space frees.
                self.broker_dirty.store(true, Ordering::Release);
            }
        }
    }

    fn live_local_broker_regs(&self) -> Vec<BrokerReg> {
        let rg = self.reg.lock().unwrap();
        rg.regs
            .iter()
            .filter(|(_, r)| r.live)
            .filter_map(|(_, r)| BrokerReg::from_local(&self.peer_id, r, self.advertise_ip))
            .collect()
    }

    fn apply_broker_msg(&self, msg: BrokerMsg) {
        let mut rg = self.reg.lock().unwrap();
        match msg {
            BrokerMsg::Hello { .. } => {}
            BrokerMsg::Snapshot { peer_id, epoch, regs } => {
                if peer_id == self.peer_id {
                    return;
                }
                let cur_epoch = rg.remote_epoch.get(&peer_id).copied().unwrap_or(0);
                if epoch != 0 && epoch < cur_epoch {
                    return;
                }
                if epoch > cur_epoch {
                    rg.remote_epoch.insert(peer_id.clone(), epoch);
                }
                let incoming_ids: HashSet<u64> = regs.iter().map(|r| r.reg_id).collect();
                let gone_keys: Vec<(String, u64)> = rg
                    .remote_regs
                    .keys()
                    .filter(|(p, id)| p == &peer_id && !incoming_ids.contains(id))
                    .cloned()
                    .collect();
                for k in gone_keys {
                    if let Some(old) = rg.remote_regs.remove(&k) {
                        self.enqueue_browse(&rg, &old, false);
                        self.enqueue_txt_remove(&rg, &old);
                    }
                }
                for br in regs {
                    if br.peer_id == self.peer_id {
                        continue;
                    }
                    let key = (br.peer_id.clone(), br.reg_id);
                    let reg = br.into_remote_reg(self);
                    let prev = rg.remote_regs.get(&key).cloned();
                    if epoch == cur_epoch && prev.as_ref().is_some_and(|p| p.generation > reg.generation) {
                        continue;
                    }
                    let is_new_or_renamed = prev.as_ref().is_none_or(|p| {
                        p.name != reg.name || p.rtype != reg.rtype || p.domain != reg.domain || p.ifindex != reg.ifindex
                            || p.same_machine != reg.same_machine
                    });
                    if is_new_or_renamed {
                        if let Some(old) = &prev {
                            self.enqueue_browse(&rg, old, false);
                            self.enqueue_txt_remove(&rg, old);
                        }
                        self.enqueue_browse(&rg, &reg, true);
                        self.enqueue_txt(&rg, &reg, None);
                    } else if let Some(old) = prev.as_ref().filter(|p| p.txt != reg.txt) {
                        self.enqueue_txt(&rg, &reg, Some(&old.txt));
                    }
                    rg.remote_regs.insert(key, reg);
                }
            }
            BrokerMsg::Upsert { peer_id, epoch, reg: br } => {
                if peer_id == self.peer_id || br.peer_id == self.peer_id {
                    return;
                }
                let cur_epoch = rg.remote_epoch.get(&peer_id).copied().unwrap_or(0);
                if epoch != 0 && epoch < cur_epoch {
                    return;
                }
                if epoch > cur_epoch {
                    rg.remote_epoch.insert(peer_id.clone(), epoch);
                }
                let key = (br.peer_id.clone(), br.reg_id);
                let reg = br.into_remote_reg(self);
                let prev = rg.remote_regs.get(&key).cloned();
                if epoch == cur_epoch && prev.as_ref().is_some_and(|p| p.generation > reg.generation) {
                    return;
                }
                let is_new_or_renamed = prev.as_ref().is_none_or(|p| {
                    p.name != reg.name || p.rtype != reg.rtype || p.domain != reg.domain || p.ifindex != reg.ifindex
                        || p.same_machine != reg.same_machine
                });
                debug!(
                    "broker upsert peer={peer_id} name={:?} ifindex={} gen={} new={is_new_or_renamed} txt_len={}",
                    reg.name,
                    reg.ifindex,
                    reg.generation,
                    reg.txt.len()
                );
                if is_new_or_renamed {
                    if let Some(old) = &prev {
                        self.enqueue_browse(&rg, old, false);
                        self.enqueue_txt_remove(&rg, old);
                    }
                    self.enqueue_browse(&rg, &reg, true);
                    self.enqueue_txt(&rg, &reg, None);
                } else if let Some(old) = prev.as_ref().filter(|p| p.txt != reg.txt) {
                    self.enqueue_txt(&rg, &reg, Some(&old.txt));
                }
                rg.remote_regs.insert(key, reg);
            }
            BrokerMsg::Remove { peer_id, epoch, reg_id } => {
                if peer_id == self.peer_id {
                    return;
                }
                let cur_epoch = rg.remote_epoch.get(&peer_id).copied().unwrap_or(0);
                if epoch != 0 && epoch < cur_epoch {
                    return;
                }
                if let Some(old) = rg.remote_regs.remove(&(peer_id, reg_id)) {
                    self.enqueue_browse(&rg, &old, false);
                    self.enqueue_txt_remove(&rg, &old);
                }
            }
            BrokerMsg::PeerGone { peer_id, epoch } => {
                if peer_id == self.peer_id {
                    return;
                }
                let cur_epoch = rg.remote_epoch.get(&peer_id).copied().unwrap_or(0);
                if epoch != 0 && epoch < cur_epoch {
                    return;
                }
                let keys: Vec<(String, u64)> = rg.remote_regs.keys().filter(|(p, _)| p == &peer_id).cloned().collect();
                for k in keys {
                    if let Some(old) = rg.remote_regs.remove(&k) {
                        self.enqueue_browse(&rg, &old, false);
                        self.enqueue_txt_remove(&rg, &old);
                    }
                }
            }
        }
    }

    fn clear_all_remote(&self) {
        let mut rg = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        // Preserve LAN services discovered by `wire.rs` (peer_id == WIRE_PEER): only broker-synced
        // entries belong to the disconnected broker TCP session.
        let gone_keys: Vec<(String, u64)> = rg
            .remote_regs
            .keys()
            .filter(|(p, _)| p != wire::WIRE_PEER)
            .cloned()
            .collect();
        let mut old = Vec::with_capacity(gone_keys.len());
        for k in gone_keys {
            if let Some(r) = rg.remote_regs.remove(&k) {
                old.push(r);
            }
        }
        rg.remote_epoch.retain(|p, _| p == wire::WIRE_PEER);
        for reg in &old {
            self.enqueue_browse(&rg, reg, false);
            self.enqueue_txt_remove(&rg, reg);
        }
    }

    /// An answer's interface: the one asked about, else the default route's
    fn iface(&self, ifindex: u32) -> u32 {
        if ifindex != 0 {
            ifindex
        } else {
            self.ifindex
        }
    }

    fn matches_scope(&self, reg: &Reg, ifindex: u32) -> bool {
        match ifindex {
            0 => true,
            IF_LOCAL_ONLY => reg.same_machine,
            _ => ifindex == self.iface(reg.ifindex),
        }
    }

    fn scoped_reply_iface(&self, reg: &Reg, ifindex: u32) -> u32 {
        if ifindex == 0 { self.iface(reg.ifindex) } else { ifindex }
    }

    /// Enqueues non-blocking in-memory browse frames in exact mutation order (socket writes happen on each Conn's writer thread).
    fn enqueue_browse(&self, rg: &Registry, reg: &Reg, add: bool) {
        let body = browse_body(reg);
        let flags = if add { F_ADD } else { 0 };
        for (k, (t, d, b_if), conn) in &rg.browses {
            if *t == reg.rtype && *d == reg.domain && self.matches_scope(reg, *b_if) {
                conn.reply(reply_op(BROWSE), &k.1, flags, self.scoped_reply_iface(reg, *b_if), ERR_NONE, &body);
            }
        }
    }

    fn enqueue_txt(&self, rg: &Registry, reg: &Reg, prev_txt: Option<&[u8]>) {
        let full = reg.full_name();
        let full_lc = full.to_lowercase();
        let ttl = if reg.ttl > 0 { reg.ttl } else { 120 };
        let reg_iface = self.iface(reg.ifindex);
        let mut delivered = 0usize;
        for q in &rg.txt_queries {
            if q.rrtype == T_TXT && q.name_lc == full_lc && self.matches_scope(reg, q.ifindex) {
                let reply_iface = self.scoped_reply_iface(reg, q.ifindex);
                // Match Apple mDNSResponder: remove the replaced TXT record before adding the new one
                // so NWBrowser / libsystem_dnssd updates its cached metadata immediately.
                if let Some(old) = prev_txt.filter(|o| *o != reg.txt.as_slice()) {
                    let rm_body = rr(&full, T_TXT, q.rrclass, old, 0);
                    q.conn.reply(reply_op(QUERY), &q.key.1, F_MORE_COMING, reply_iface, ERR_NONE, &rm_body);
                }
                let body = rr(&full, T_TXT, q.rrclass, &reg.txt, ttl);
                q.conn.reply(reply_op(QUERY), &q.key.1, F_ADD, reply_iface, ERR_NONE, &body);
                delivered += 1;
            }
        }
        debug!("enqueue_txt {full} -> {delivered} subscriber(s) (txt_len={} iface={reg_iface})", reg.txt.len());
    }

    fn enqueue_txt_remove(&self, rg: &Registry, old: &Reg) {
        let full = old.full_name();
        let full_lc = full.to_lowercase();
        for q in &rg.txt_queries {
            if q.rrtype == T_TXT && q.name_lc == full_lc && self.matches_scope(old, q.ifindex) {
                let reply_iface = self.scoped_reply_iface(old, q.ifindex);
                let rm_body = rr(&full, T_TXT, q.rrclass, &old.txt, 0);
                q.conn.reply(reply_op(QUERY), &q.key.1, 0, reply_iface, ERR_NONE, &rm_body);
            }
        }
    }

    fn register(self: &Arc<Self>, conn: &Arc<Conn>, ctx: Ctx, mut reg: Reg) {
        let key = (conn.id, ctx);
        let reg_id = self.next_reg_id.fetch_add(1, Ordering::Relaxed);
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        reg.reg_id = reg_id;
        reg.generation = generation;
        reg.advertise_ip = self.advertise_ip;
        let mut old_removed: Option<u64> = None;
        {
            let mut rg = self.reg.lock().unwrap();
            match rg.regs.iter_mut().find(|r| r.0 == key) {
                Some(r) => {
                    let prev = std::mem::replace(&mut r.1, reg);
                    if prev.live {
                        self.enqueue_browse(&rg, &prev, false);
                        self.enqueue_txt_remove(&rg, &prev);
                        old_removed = (prev.ifindex != IF_LOCAL_ONLY).then_some(prev.reg_id);
                    }
                }
                None => rg.regs.push((key, reg)),
            }
        }
        if let Some(old_id) = old_removed {
            self.emit_broker(BrokerMsg::Remove { peer_id: self.peer_id.clone(), epoch: 0, reg_id: old_id });
        }
        // browsers hear of it once it would have been probed, as with the real daemon
        if self.probe_delay != Duration::MAX {
            let me = self.clone();
            let delay = self.probe_delay;
            std::thread::spawn(move || {
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                me.publish_local_reg(key, reg_id);
            });
        }
    }

    fn publish_local_reg(&self, key: (u64, Ctx), reg_id: u64) -> bool {
        let broker_reg = {
            let mut rg = self.reg.lock().unwrap();
            // Guard by stable reg_id so a TXT update during probing still publishes with the updated TXT,
            // and never publish twice if already live.
            let Some(i) = rg.regs.iter().position(|r| r.0 == key && r.1.reg_id == reg_id && !r.1.live) else {
                return false;
            };
            rg.regs[i].1.live = true;
            let reg = rg.regs[i].1.clone();
            self.enqueue_browse(&rg, &reg, true);
            self.enqueue_txt(&rg, &reg, None);
            BrokerReg::from_local(&self.peer_id, &reg, self.advertise_ip)
        };
        if let Some(reg) = broker_reg {
            self.emit_broker(BrokerMsg::Upsert { peer_id: self.peer_id.clone(), epoch: 0, reg });
        }
        true
    }

    fn update_txt(&self, conn: &Conn, ctx: Ctx, reg_index: u32, txt: Vec<u8>, ttl: u32) -> i32 {
        if reg_index != PRIMARY_TXT_REG_INDEX {
            return ERR_BADPARAM;
        }
        let norm_txt = if txt.is_empty() { vec![0] } else { txt };
        let broker_reg = {
            let mut rg = self.reg.lock().unwrap();
            let key = (conn.id, ctx);
            let idx = rg.regs.iter().position(|r| r.0 == key).or_else(|| {
                let owned: Vec<usize> = rg.regs.iter().enumerate().filter(|(_, r)| r.0.0 == conn.id).map(|(i, _)| i).collect();
                match owned.as_slice() {
                    [i] => Some(*i),
                    _ => None,
                }
            });
            let Some(i) = idx else {
                debug!("update_txt: no matching reg for conn={} ctx={}", conn.id, crate::hex(&ctx));
                return ERR_NOSUCHRECORD;
            };
            let prev_txt = std::mem::replace(&mut rg.regs[i].1.txt, norm_txt);
            if ttl > 0 {
                rg.regs[i].1.ttl = ttl;
            }
            rg.regs[i].1.generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
            let updated = rg.regs[i].1.clone();
            if updated.live {
                self.enqueue_txt(&rg, &updated, Some(&prev_txt));
                BrokerReg::from_local(&self.peer_id, &updated, self.advertise_ip)
            } else {
                None
            }
        };
        if let Some(br) = broker_reg {
            self.emit_broker(BrokerMsg::Upsert { peer_id: self.peer_id.clone(), epoch: 0, reg: br });
        }
        ERR_NONE
    }

    fn browse(&self, conn: &Arc<Conn>, ctx: Ctx, ifindex: u32, regtype: String, domain: String) {
        let mut rg = self.reg.lock().unwrap();
        let key = (conn.id, ctx);
        match rg.browses.iter_mut().find(|b| b.0 == key) {
            Some(b) => b.1 = (regtype.clone(), domain.clone(), ifindex),
            None => rg.browses.push((key, (regtype.clone(), domain.clone(), ifindex), conn.clone())),
        }
        for reg in rg.regs.iter().map(|(_, r)| r).chain(rg.remote_regs.values()) {
            if reg.live && reg.rtype == regtype && reg.domain == domain && self.matches_scope(reg, ifindex) {
                conn.reply(reply_op(BROWSE), &ctx, F_ADD, self.scoped_reply_iface(reg, ifindex), ERR_NONE, &browse_body(reg));
            }
        }
    }

    /// Registers a T_TXT query subscriber and atomically delivers any currently live matching TXT record
    /// under the same Registry lock so probing/publication transitions can never duplicate or miss records.
    /// Returns true if a live local/remote TXT record was already answered atomically.
    fn subscribe_txt_query(&self, conn: &Arc<Conn>, ctx: Ctx, name: &str, rrtype: u16, rrclass: u16, ifindex: u32) -> bool {
        if rrtype != T_TXT {
            return false;
        }
        let mut rg = self.reg.lock().unwrap();
        let key = (conn.id, ctx);
        let name_lc = dotted(name).to_lowercase();
        rg.txt_queries.retain(|q| q.key != key);
        rg.txt_queries.push(QuerySub { key, name_lc: name_lc.clone(), rrtype, rrclass, ifindex, conn: conn.clone() });
        let mut answered = false;
        for reg in rg.regs.iter().map(|(_, r)| r).chain(rg.remote_regs.values()) {
            if reg.live && reg.full_name().to_lowercase() == name_lc && self.matches_scope(reg, ifindex) {
                let ttl = if reg.ttl > 0 { reg.ttl } else { 120 };
                let reply_iface = self.scoped_reply_iface(reg, ifindex);
                let body = rr(&dotted(name), T_TXT, rrclass, &reg.txt, ttl);
                conn.reply(reply_op(QUERY), &ctx, F_ADD, reply_iface, ERR_NONE, &body);
                answered = true;
            }
        }
        answered
    }

    /// a cancelled operation (ctx) or a closed connection (ctx None): its registrations go, browsers hear it
    fn forget(&self, conn: &Conn, ctx: Option<Ctx>) {
        let mut removed_ids = Vec::new();
        {
            let mut rg = self.reg.lock().unwrap();
            let hit = |k: &Key| k.0 == conn.id && ctx.is_none_or(|c| k.1 == c);
            let mut i = 0;
            while i < rg.regs.len() {
                if hit(&rg.regs[i].0) {
                    let (_, reg) = rg.regs.remove(i);
                    if reg.live {
                        self.enqueue_browse(&rg, &reg, false);
                        self.enqueue_txt_remove(&rg, &reg);
                        if reg.ifindex != IF_LOCAL_ONLY {
                            removed_ids.push(reg.reg_id);
                        }
                    }
                } else {
                    i += 1;
                }
            }
            rg.browses.retain(|b| !hit(&b.0));
            rg.txt_queries.retain(|q| !hit(&q.key));
        }
        for reg_id in removed_ids {
            self.emit_broker(BrokerMsg::Remove { peer_id: self.peer_id.clone(), epoch: 0, reg_id });
        }
    }

    #[cfg(test)]
    fn find(&self, name: &str, regtype: &str, domain: &str) -> Option<Reg> {
        self.find_scoped(name, regtype, domain, 0)
    }

    fn find_scoped(&self, name: &str, regtype: &str, domain: &str, ifindex: u32) -> Option<Reg> {
        let rg = self.reg.lock().unwrap();
        rg.regs
            .iter()
            .map(|r| &r.1)
            .chain(rg.remote_regs.values())
            .find(|r| {
                r.name == name
                    && r.rtype == regtype
                    && r.domain == domain
                    && self.matches_scope(r, ifindex)
            })
            .cloned()
    }

    /// Returns matching advertised (IP, receiver-local ifindex) pairs for a registered service host
    /// (None if host is not a known service host on the requested interface scope).
    fn host_addrs(&self, host_dot_lc: &str, ifindex: u32) -> Option<Vec<(IpAddr, u32)>> {
        let rg = self.reg.lock().unwrap();
        let mut addrs: Vec<(IpAddr, u32)> = Vec::new();
        let mut matched = false;
        for reg in rg.regs.iter().map(|(_, r)| r).chain(rg.remote_regs.values()) {
            if reg.host.to_lowercase() == host_dot_lc && self.matches_scope(reg, ifindex) {
                matched = true;
                let reply_iface = self.scoped_reply_iface(reg, ifindex);
                match reg.advertise_ip {
                    Some(ip) => {
                        if !addrs.contains(&(ip, reply_iface)) {
                            addrs.push((ip, reply_iface));
                        }
                    }
                    None => {
                        for ip in [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
                            if !addrs.contains(&(ip, reply_iface)) {
                                addrs.push((ip, reply_iface));
                            }
                        }
                    }
                }
            }
        }
        matched.then_some(addrs)
    }

    /// True if `name` matches any registered local or remote service (live or still probing) on `ifindex`.
    fn has_service(&self, name: &str, ifindex: u32) -> bool {
        let n = dotted(name).to_lowercase();
        let rg = self.reg.lock().unwrap();
        rg.regs.iter().map(|(_, r)| r).chain(rg.remote_regs.values()).any(|reg| {
            n == reg.full_name().to_lowercase() && self.matches_scope(reg, ifindex)
        })
    }

    /// (rdata, ifindex) list + ttl for SRV / TXT of a registered service's full name, A / AAAA of a registering host;
    /// None if the name is not ours
    fn local_records(&self, name: &str, rrtype: u16, ifindex: u32) -> Option<(Vec<(Vec<u8>, u32)>, u32)> {
        let n = dotted(name).to_lowercase();
        let rg = self.reg.lock().unwrap();
        for reg in rg.regs.iter().map(|(_, r)| r).chain(rg.remote_regs.values()) {
            if !reg.live {
                continue;
            }
            let full = reg.full_name().to_lowercase();
            if n == full && self.matches_scope(reg, ifindex) {
                let ttl = if reg.ttl > 0 { reg.ttl } else { 120 };
                let reply_iface = self.scoped_reply_iface(reg, ifindex);
                return Some((
                    match rrtype {
                        T_TXT => vec![(reg.txt.clone(), reply_iface)],
                        T_SRV => vec![([vec![0, 0, 0, 0], reg.port.clone(), wire_name(&reg.host)].concat(), reply_iface)],
                        _ => Vec::new(),
                    },
                    ttl,
                ));
            }
        }
        drop(rg);
        if let Some(ips) = self.host_addrs(&n, ifindex) {
            let out: Vec<(Vec<u8>, u32)> = ips
                .into_iter()
                .filter_map(|(ip, reply_iface)| match (rrtype, ip) {
                    (T_A, IpAddr::V4(v4)) => Some((v4.octets().to_vec(), reply_iface)),
                    (T_AAAA, IpAddr::V6(v6)) => Some((v6.octets().to_vec(), reply_iface)),
                    _ => None,
                })
                .collect();
            return Some((out, 120));
        }
        None
    }
}

// ---- lookups (worker threads) ----

/// The host's resolver settings, read at the first lookup that needs them
fn conf() -> Option<&'static dns::Conf> {
    static C: OnceLock<Option<dns::Conf>> = OnceLock::new();
    C.get_or_init(|| std::fs::read_to_string("/etc/resolv.conf").ok().and_then(|t| dns::read_conf(&t))).as_ref()
}

/// [(owner, type, rdata, ttl)] for name/rrtype from the host's resolver, the CNAME chain first; [] if the name has no
/// such record; None if the name doesn't exist
fn lookup(name: &str, rrtype: u16) -> Option<Vec<Record>> {
    // (no resolver configuration: no records, so /etc/hosts still answers)
    let Some(c) = conf() else { return Some(Vec::new()) };
    match dns::resolve(c, name, rrtype) {
        Lookup::Records(r) => Some(r),
        Lookup::NxDomain => None,
    }
}

/// getaddrinfo's addresses of `host`: /etc/hosts, localhost and the like (nsswitch)
fn system_addrs(host: &str, v6: bool) -> Vec<Vec<u8>> {
    use std::net::ToSocketAddrs;
    let addrs = (host, 0).to_socket_addrs().into_iter().flatten();
    addrs
        .filter_map(|a| match a.ip() {
            IpAddr::V4(ip) if !v6 => Some(ip.octets().to_vec()),
            IpAddr::V6(ip) if v6 => Some(ip.octets().to_vec()),
            _ => None,
        })
        .collect()
}

fn do_addrinfo(srv: &Server, conn: &Conn, ctx: Ctx, flags: u32, ifindex: u32, proto: u32, host: String) {
    let want: Vec<u16> = [(1, T_A), (2, T_AAAA)].into_iter().filter(|(b, _)| proto & b != 0 || proto == 0).map(|(_, t)| t).collect();
    let iface = srv.iface(ifindex);
    let hostdot = dotted(&host);
    if let Some(ips) = srv.host_addrs(&hostdot.to_lowercase(), ifindex) {
        let neg_iface = ips.first().map(|(_, i)| *i).unwrap_or(iface);
        for &t in &want {
            let mut sent = false;
            for (ip, ip_iface) in &ips {
                let rdata = match (t, ip) {
                    (T_A, IpAddr::V4(v4)) => Some(v4.octets().to_vec()),
                    (T_AAAA, IpAddr::V6(v6)) => Some(v6.octets().to_vec()),
                    _ => None,
                };
                if let Some(r) = rdata {
                    conn.reply(reply_op(ADDRINFO), &ctx, F_ADD, *ip_iface, ERR_NONE, &rr(&hostdot, t, 1, &r, 120));
                    sent = true;
                }
            }
            if !sent && (flags & F_RETURN_INTERMEDIATES != 0 || flags & F_TIMEOUT != 0) {
                conn.reply(reply_op(ADDRINFO), &ctx, 0, neg_iface, ERR_NOSUCHRECORD, &rr(&hostdot, t, 1, &[], 0));
            }
        }
        debug!("  -> {host} registered service host: {:?}", ips);
        return;
    }
    for &t in &want {
        // A LocalOnly miss must stay local. Neither DNS nor NSS is interface-scoped.
        let recs = if ifindex == IF_LOCAL_ONLY { Some(Vec::new()) } else { lookup(&host, t) };
        let mut got: Vec<(Vec<u8>, u32)> = recs.iter().flatten().filter(|x| x.rtype == t).map(|x| (x.rdata.clone(), x.ttl)).collect();
        if ifindex != IF_LOCAL_ONLY && ((recs.is_some() && got.is_empty() && t == T_A) || recs.is_none()) {
            // not in DNS: /etc/hosts, localhost and the like (nsswitch), as the Mac's daemon also reads /etc/hosts
            got.extend(system_addrs(&host, t == T_AAAA).into_iter().map(|a| (a, 60)));
        }
        if !got.is_empty() {
            for (rdata, ttl) in &got {
                conn.reply(reply_op(ADDRINFO), &ctx, F_ADD, iface, ERR_NONE, &rr(&hostdot, t, 1, rdata, *ttl));
            }
            debug!("  -> {host} {t} {} answers", got.len());
        } else if flags & F_RETURN_INTERMEDIATES != 0 || flags & F_TIMEOUT != 0 {
            let err = if recs.is_none() { ERR_NOSUCHNAME } else { ERR_NOSUCHRECORD };
            conn.reply(reply_op(ADDRINFO), &ctx, 0, iface, err, &rr(&hostdot, t, 1, &[], 0));
            debug!("  -> {host} {t} negative {err}");
        }
    }
}

fn do_query(srv: &Server, conn: &Conn, ctx: Ctx, flags: u32, ifindex: u32, (name, rrtype, rrclass): (String, u16, u16), skip_local_txt: bool) {
    let iface = srv.iface(ifindex);
    if skip_local_txt && rrtype == T_TXT {
        if srv.has_service(&name, ifindex) {
            return;
        }
        if srv.host_addrs(&dotted(&name).to_lowercase(), ifindex).is_some() {
            if flags & (F_RETURN_INTERMEDIATES | F_TIMEOUT) != 0 {
                conn.reply(reply_op(QUERY), &ctx, 0, iface, ERR_NOSUCHRECORD, &rr(&dotted(&name), rrtype, rrclass, &[], 0));
            }
            return;
        }
    } else if let Some((local, ttl)) = srv.local_records(&name, rrtype, ifindex) {
        for (rdata, reply_iface) in &local {
            conn.reply(reply_op(QUERY), &ctx, F_ADD, *reply_iface, ERR_NONE, &rr(&dotted(&name), rrtype, rrclass, rdata, ttl));
        }
        debug!("  -> {name} {rrtype} {} local answers", local.len());
        if local.is_empty() && flags & (F_RETURN_INTERMEDIATES | F_TIMEOUT) != 0 {
            conn.reply(reply_op(QUERY), &ctx, 0, iface, ERR_NOSUCHRECORD, &rr(&dotted(&name), rrtype, rrclass, &[], 0));
        }
        return;
    }
    let recs = if ifindex == IF_LOCAL_ONLY { Some(Vec::new()) } else { lookup(&name, rrtype) };
    let got: Vec<&Record> = recs.iter().flatten().filter(|x| x.rtype == rrtype || (flags & F_RETURN_INTERMEDIATES != 0 && x.rtype == T_CNAME)).collect();
    if !got.is_empty() {
        for x in &got {
            conn.reply(reply_op(QUERY), &ctx, F_ADD, iface, ERR_NONE, &rr(&x.owner, x.rtype, rrclass, &x.rdata, x.ttl));
        }
        debug!("  -> {name} {rrtype} {} answers", got.len());
    } else if flags & (F_RETURN_INTERMEDIATES | F_TIMEOUT) != 0 {
        let err = if recs.is_none() { ERR_NOSUCHNAME } else { ERR_NOSUCHRECORD };
        conn.reply(reply_op(QUERY), &ctx, 0, iface, err, &rr(&dotted(&name), rrtype, rrclass, &[], 0));
        debug!("  -> {name} {rrtype} negative {err}");
    }
}

// ---- a connection's requests ----

/// recvmsg until n bytes came (the SCM_RIGHTS descriptors along with them into fds); None at the end of the stream
fn recv_exact(sock: &UnixStream, n: usize, fds: &mut Vec<OwnedFd>) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        let mut iov = libc::iovec { iov_base: buf[got..].as_mut_ptr() as *mut libc::c_void, iov_len: n - got };
        // SAFETY: CMSG_SPACE is a pure size computation
        let space = unsafe { libc::CMSG_SPACE((16 * 4) as u32) } as usize;
        let mut cbuf = vec![0u64; space.div_ceil(8)];
        // SAFETY: a zeroed msghdr is valid; it points at iov and cbuf, which outlive the call
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        let r = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if r < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        // SAFETY: walking the control messages recvmsg filled in
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(c) as *const i32;
                    let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..len / 4 {
                        fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(i))));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        if r == 0 {
            return None;
        }
        got += r as usize;
    }
    Some(buf)
}

struct Request {
    op: u32,
    ipc_flags: u32,
    ctx: Ctx,
    reg_index: u32,
    data: Vec<u8>,
    fds: Vec<OwnedFd>,
}

struct Session {
    srv: Arc<Server>,
    conn: Arc<Conn>,
    /// a DNSServiceCreateConnection connection (subordinate requests follow)
    shared: bool,
}

impl Session {
    fn handle(&mut self, req: Request) -> Result<(), ()> {
        let mut r = Reader { d: &req.data, p: 0 };
        // A separate error-return socket (SCM_RIGHTS) means the data starts with its (empty) control path
        let sub_ops = [REG_RECORD, ADD_RECORD, UPDATE_RECORD, REMOVE_RECORD];
        let op = req.op;
        let separate = !req.fds.is_empty() || sub_ops.contains(&op) || (self.shared && op != CANCEL && op != CONNECTION);
        if separate && op != CANCEL && !req.data.is_empty() {
            r.string().map_err(|_| debug!("bad request op {op} (no control path)"))?;
        }
        let mut fds = req.fds.into_iter();
        // (the others are closed as they drop)
        let errsock: Option<UnixStream> = fds.next().map(UnixStream::from);
        let conn = self.conn.clone();
        let answer_error = |err: i32| {
            if req.ipc_flags & IPC_FLAGS_NOERRSD != 0 {
                return;
            }
            match &errsock {
                Some(e) => drop((&*e).write_all(&err.to_be_bytes())),
                None => drop(conn.send(&err.to_be_bytes())),
            }
        };
        if let Err(Short) = self.dispatch(op, req.ipc_flags, req.ctx, req.reg_index, &mut r, &answer_error) {
            debug!("bad request op {op} (too short)");
            answer_error(ERR_BADPARAM);
        }
        Ok(())
    }

    fn dispatch(&mut self, op: u32, ipc_flags: u32, ctx: Ctx, reg_index: u32, r: &mut Reader, answer_error: &dyn Fn(i32)) -> Result<(), Short> {
        let (srv, conn) = (self.srv.clone(), self.conn.clone());
        match op {
            CONNECTION | CONNECTION_DELEGATE => {
                self.shared = true;
                debug!("connection{}", if op == CONNECTION_DELEGATE { " delegate" } else { "" });
                answer_error(ERR_NONE);
            }
            CANCEL => {
                debug!("cancel {}", crate::hex(&ctx));
                conn.cancelled.lock().unwrap().insert(ctx);
                srv.forget(&conn, Some(ctx));
            }
            ADDRINFO => {
                let (flags, ifindex, proto) = (r.u32()?, r.u32()?, r.u32()?);
                let host = r.string()?;
                debug!("getaddrinfo {host} flags={flags:#x} proto={proto} if={ifindex}");
                answer_error(ERR_NONE);
                std::thread::spawn(move || do_addrinfo(&srv, &conn, ctx, flags, ifindex, proto, host));
            }
            QUERY => {
                let (flags, ifindex) = (r.u32()?, r.u32()?);
                let name = r.string()?;
                let (rrtype, rrclass) = (r.u16()?, r.u16()?);
                debug!("query {name} {rrtype} {rrclass} flags={flags:#x}");
                answer_error(ERR_NONE);
                let already_answered = srv.subscribe_txt_query(&conn, ctx, &name, rrtype, rrclass, ifindex);
                if !already_answered {
                    // For T_TXT queries, subscribe_txt_query already checked local/remote live records under the Registry lock,
                    // so do_query skips the second local registry lookup (preventing duplicate F_ADD across probing->live)
                    // while still resolving external DNS TXT records if any.
                    std::thread::spawn(move || do_query(&srv, &conn, ctx, flags, ifindex, (name, rrtype, rrclass), rrtype == T_TXT));
                }
            }
            GETPROPERTY => {
                let prop = r.string()?;
                debug!("getproperty {prop}");
                answer_error(ERR_NONE);
                if prop == "DaemonVersion" {
                    conn.send(&[4u32.to_be_bytes(), (2881u32 * 10000 + 1200 + 11).to_be_bytes()].concat());
                } else {
                    conn.send(&0u32.to_be_bytes());
                }
            }
            GETPID => {
                answer_error(ERR_NONE);
                conn.send(&0i32.to_ne_bytes());
            }
            REG_SERVICE => {
                let (_flags, ifindex) = (r.u32()?, r.u32()?);
                let (name, regtype, domain, host) = (r.string()?, r.string()?, r.string()?, r.string()?);
                // network byte order, as the client stub copies it
                let port = r.exact(2)?;
                let txt = if r.p + 2 <= r.d.len() {
                    let n = r.u16()? as usize;
                    r.exact(n)?
                } else {
                    Vec::new()
                };
                let port_n = u16::from_be_bytes([port[0], port[1]]);
                debug!("register {name:?} {regtype} {domain} {host} {port_n} {}", txt.len());
                answer_error(ERR_NONE);
                let name = if name.is_empty() { short_host() } else { name };
                let resolved_host = if host.is_empty() { srv.local_hostname.clone() } else { dotted(&host) };
                srv.register(
                    &conn,
                    ctx,
                    Reg {
                        reg_id: 0,
                        generation: 0,
                        name: name.clone(),
                        rtype: norm_type(&regtype),
                        domain: norm_domain(&domain),
                        host: resolved_host,
                        port,
                        txt: if txt.is_empty() { vec![0] } else { txt },
                        ttl: 120,
                        ifindex,
                        live: false,
                        advertise_ip: None,
                        same_machine: true,
                    },
                );
                if ipc_flags & IPC_FLAGS_NOREPLY == 0 {
                    // after probing, as mDNSResponder: an immediate reply to a register + cancel crashed libsystem_dnssd
                    // (NULL callback); reply() drops it once the client cancelled or closed
                    let body = [s(&name), s(&dotted(&regtype)), s(if domain.is_empty() { "local." } else { &domain })].concat();
                    let delay = srv.probe_delay;
                    std::thread::spawn(move || {
                        if !delay.is_zero() {
                            std::thread::sleep(delay);
                        }
                        conn.reply(reply_op(REG_SERVICE), &ctx, F_ADD, ifindex, ERR_NONE, &body);
                    });
                }
            }
            UPDATE_RECORD => {
                let _flags = r.u32()?;
                let rdlen = r.u16()? as usize;
                let rdata = r.exact(rdlen)?;
                let ttl = r.u32()?;
                let err = srv.update_txt(&conn, ctx, reg_index, rdata, ttl);
                debug!("update_record reg_index={reg_index:#x} rdlen={rdlen} ttl={ttl} err={err}");
                answer_error(err);
            }
            REG_RECORD => {
                debug!("register record");
                answer_error(ERR_NONE);
                if ipc_flags & IPC_FLAGS_NOREPLY == 0 {
                    // the reply's context is the record's (create_hdr put its uid there)
                    conn.reply(reply_op(REG_RECORD), &ctx, 0, 0, ERR_NONE, &[]);
                }
            }
            ADD_RECORD | REMOVE_RECORD | RECONFIRM | SETDOMAIN | RELEASE => {
                debug!("record/domain op {op}");
                answer_error(ERR_NONE);
            }
            BROWSE => {
                let (_flags, ifindex) = (r.u32()?, r.u32()?);
                let (regtype, domain) = (r.string()?, r.string()?);
                debug!("browse {regtype} {domain} if={ifindex}");
                answer_error(ERR_NONE);
                srv.browse(&conn, ctx, ifindex, norm_type(&regtype), norm_domain(&domain));
            }
            RESOLVE => {
                let (_flags, ifindex) = (r.u32()?, r.u32()?);
                let (name, regtype, domain) = (r.string()?, r.string()?, r.string()?);
                let reg = srv.find_scoped(&name, &norm_type(&regtype), &norm_domain(&domain), ifindex);
                debug!("resolve {name:?} {regtype} {domain} if={ifindex} -> {}", if reg.is_some() { "found" } else { "unknown" });
                answer_error(ERR_NONE);
                if let Some(reg) = reg {
                    let full = reg.full_name();
                    let body = [s(&full), s(&reg.host), reg.port.clone(), (reg.txt.len() as u16).to_be_bytes().to_vec(), reg.txt.clone()].concat();
                    conn.reply(reply_op(RESOLVE), &ctx, 0, srv.scoped_reply_iface(&reg, ifindex), ERR_NONE, &body);
                }
            }
            ENUMERATION => {
                let (_flags, _ifindex) = (r.u32()?, r.u32()?);
                answer_error(ERR_NONE);
                conn.reply(reply_op(ENUMERATION), &ctx, F_ADD | F_DEFAULT, 0, ERR_NONE, &s("local."));
            }
            PORT_MAPPING => {
                answer_error(ERR_NONE);
                conn.reply(reply_op(PORT_MAPPING), &ctx, 0, 0, ERR_NATPM_UNSUPPORTED, &[0u8; 13]);
            }
            _ => {
                debug!("unsupported op {op}");
                answer_error(ERR_NONE);
            }
        }
        Ok(())
    }

    fn run(&mut self, sock: UnixStream) {
        loop {
            let mut fds = Vec::new();
            let Some(hdr) = recv_exact(&sock, 28, &mut fds) else { break };
            let be = |i: usize| u32::from_be_bytes([hdr[i], hdr[i + 1], hdr[i + 2], hdr[i + 3]]);
            let (version, datalen, ipc_flags, op, reg_index) = (be(0), be(4), be(8), be(12), be(24));
            let mut ctx = [0u8; 8];
            ctx.copy_from_slice(&hdr[16..24]);
            if version != VERSION || datalen > 70000 {
                debug!("bad header {version} {datalen}");
                break;
            }
            let Some(data) = (if datalen > 0 { recv_exact(&sock, datalen as usize, &mut fds) } else { Some(vec![]) }) else { break };
            if self.handle(Request { op, ipc_flags, ctx, reg_index, data, fds }).is_err() {
                break;
            }
        }
        self.conn.mark_closed();
        self.srv.forget(&self.conn, None);
        let _ = sock.shutdown(std::net::Shutdown::Both);
    }
}

// ---- Discovery Broker (`x86sim ctl mdnsbroker`) ----

fn write_broker_msg(sock: &mut TcpStream, msg: &BrokerMsg) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(msg).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if line.len() >= BROKER_MAX_LINE {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "outbound broker frame too large"));
    }
    line.push(b'\n');
    sock.write_all(&line)?;
    sock.flush()
}

/// Splits a peer's snapshot so every serialized JSON frame stays strictly below `BROKER_MAX_LINE`.
/// Emits a single `Snapshot` carrying the largest prefix that fits (atomically clearing stale keys),
/// followed by per-registration `Upsert` frames for any remaining entries.
fn broker_snapshot_frames(peer_id: &str, epoch: u64, regs: &[BrokerReg]) -> Vec<BrokerMsg> {
    let fits = |n: usize| {
        let msg = BrokerMsg::Snapshot {
            peer_id: peer_id.to_string(),
            epoch,
            regs: regs[..n].to_vec(),
        };
        serde_json::to_vec(&msg).is_ok_and(|v| v.len() < BROKER_MAX_LINE)
    };
    if fits(regs.len()) {
        return vec![BrokerMsg::Snapshot {
            peer_id: peer_id.to_string(),
            epoch,
            regs: regs.to_vec(),
        }];
    }
    let (mut lo, mut hi) = (0usize, regs.len());
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut frames = Vec::with_capacity(1 + regs.len().saturating_sub(lo));
    frames.push(BrokerMsg::Snapshot {
        peer_id: peer_id.to_string(),
        epoch,
        regs: regs[..lo].to_vec(),
    });
    for r in &regs[lo..] {
        frames.push(BrokerMsg::Upsert {
            peer_id: peer_id.to_string(),
            epoch,
            reg: r.clone(),
        });
    }
    frames
}

fn read_broker_msg<R: BufRead>(r: &mut R) -> std::io::Result<Option<BrokerMsg>> {
    let mut buf = Vec::new();
    let mut limited = r.take((BROKER_MAX_LINE + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > BROKER_MAX_LINE || !buf.ends_with(b"\n") {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid or truncated broker frame"));
    }
    let msg = serde_json::from_slice::<BrokerMsg>(&buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(msg))
}

#[derive(Default)]
struct BrokerState {
    /// Active peers: `(peer_id, outbound channel, unlocked shutdown socket handle)`.
    /// The socket handle is never wrapped in a `Mutex` so shutting down a stalled peer can never
    /// contend with its writer thread blocked in `write_all`.
    peers: HashMap<u64, (String, SyncSender<BrokerMsg>, Arc<TcpStream>)>,
    peer_epoch: HashMap<String, u64>,
    regs: HashMap<(String, u64), BrokerReg>,
}

/// RAII slot bounding concurrent broker peer threads against FD/thread exhaustion.
struct BrokerPeerSlot(Arc<AtomicUsize>);

impl BrokerPeerSlot {
    fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        let mut cur = active.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_BROKER_PEERS {
                return None;
            }
            match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(Self(active.clone())),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for BrokerPeerSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Starts a broker on an already-bound `TcpListener` (used by `run_broker` and unit tests).
pub fn serve_broker(listener: TcpListener, token: Option<String>) -> std::io::Result<()> {
    let state = Arc::new(Mutex::new(BrokerState::default()));
    let next_conn = Arc::new(AtomicU64::new(1));
    let active_peers = Arc::new(AtomicUsize::new(0));
    let token = Arc::new(token);
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else { continue };
        let Some(slot) = BrokerPeerSlot::try_acquire(&active_peers) else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let state = state.clone();
        let token = token.clone();
        let conn_id = next_conn.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            let _slot = slot;
            handle_broker_peer(conn_id, stream, state, token);
        });
    }
    Ok(())
}

fn enqueue_or_collect_drop(
    tx: &SyncSender<BrokerMsg>,
    sock: &Arc<TcpStream>,
    msg: BrokerMsg,
    to_shutdown: &mut Vec<Arc<TcpStream>>,
) -> bool {
    if tx.try_send(msg).is_err() {
        to_shutdown.push(sock.clone());
        return false;
    }
    true
}

fn shutdown_peers(socks: Vec<Arc<TcpStream>>) {
    for s in socks {
        let _ = s.shutdown(std::net::Shutdown::Both);
    }
}

fn handle_broker_peer(conn_id: u64, stream: TcpStream, state: Arc<Mutex<BrokerState>>, expected_token: Arc<Option<String>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(mut write_stream) = stream.try_clone() else { return };
    let Ok(shutdown_stream) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    // Require authenticated Hello within handshake deadline before accepting or sending any discovery state.
    let Ok(Some(BrokerMsg::Hello { peer_id, token })) = read_broker_msg(&mut reader) else {
        return;
    };
    let _ = reader.get_ref().set_read_timeout(None);
    if peer_id.is_empty() || peer_id.len() > 128 {
        return;
    }
    if let Some(exp) = expected_token.as_deref() {
        match token.as_deref() {
            Some(got) if ct_eq(got, exp) => {}
            _ => return,
        }
    }
    let _ = write_stream.set_write_timeout(Some(BROKER_WRITE_TIMEOUT));
    let (tx, rx) = mpsc::sync_channel::<BrokerMsg>(256);
    let shutdown_sock = Arc::new(shutdown_stream);
    let writer_shutdown = shutdown_sock.clone();
    std::thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            if write_broker_msg(&mut write_stream, &msg).is_err() {
                let _ = writer_shutdown.shutdown(std::net::Shutdown::Both);
                break;
            }
        }
    });

    // Register peer, assign monotonic epoch, and enqueue initial snapshots atomically before any later deltas.
    // All socket shutdowns are collected and performed strictly outside `state.lock()`.
    let my_epoch = conn_id;
    {
        let mut to_shutdown: Vec<Arc<TcpStream>> = Vec::new();
        {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            // Disconnect any older connection claiming the same peer_id so only one active session owns it.
            for (_, (p, _, s)) in &st.peers {
                if *p == peer_id {
                    to_shutdown.push(s.clone());
                }
            }
            st.peer_epoch.insert(peer_id.clone(), my_epoch);
            let mut initial_by_peer: HashMap<String, Vec<BrokerReg>> = HashMap::new();
            for ((p, _), reg) in &st.regs {
                if *p != peer_id {
                    initial_by_peer.entry(p.clone()).or_default().push(reg.clone());
                }
            }
            let mut init_dropped = false;
            for (p, regs) in initial_by_peer {
                if init_dropped {
                    break;
                }
                let ep = st.peer_epoch.get(&p).copied().unwrap_or(0);
                for frame in broker_snapshot_frames(&p, ep, &regs) {
                    if !enqueue_or_collect_drop(&tx, &shutdown_sock, frame, &mut to_shutdown) {
                        init_dropped = true;
                        break;
                    }
                }
            }
            st.peers.insert(conn_id, (peer_id.clone(), tx.clone(), shutdown_sock.clone()));
        }
        shutdown_peers(to_shutdown);
    }

    while let Ok(Some(msg)) = read_broker_msg(&mut reader) {
        let mut to_shutdown: Vec<Arc<TcpStream>> = Vec::new();
        let mut superseded = false;
        {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.peer_epoch.get(&peer_id).copied() != Some(my_epoch) {
                superseded = true;
            } else {
                match msg {
                    BrokerMsg::Snapshot { regs, .. } => {
                        st.regs.retain(|(p, _), _| *p != peer_id);
                        let mut owned = Vec::with_capacity(regs.len());
                        for mut r in regs {
                            r.peer_id = peer_id.clone();
                            st.regs.insert((peer_id.clone(), r.reg_id), r.clone());
                            owned.push(r);
                        }
                        let frames = broker_snapshot_frames(&peer_id, my_epoch, &owned);
                        for (&cid, (_, ptx, psock)) in &st.peers {
                            if cid != conn_id {
                                for frame in &frames {
                                    if !enqueue_or_collect_drop(ptx, psock, frame.clone(), &mut to_shutdown) {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    BrokerMsg::Upsert { mut reg, .. } => {
                        reg.peer_id = peer_id.clone();
                        let key = (peer_id.clone(), reg.reg_id);
                        if !st.regs.get(&key).is_some_and(|cur| cur.generation > reg.generation) {
                            st.regs.insert(key, reg.clone());
                            let out = BrokerMsg::Upsert { peer_id: peer_id.clone(), epoch: my_epoch, reg };
                            for (&cid, (_, ptx, psock)) in &st.peers {
                                if cid != conn_id {
                                    enqueue_or_collect_drop(ptx, psock, out.clone(), &mut to_shutdown);
                                }
                            }
                        }
                    }
                    BrokerMsg::Remove { reg_id, .. } => {
                        if st.regs.remove(&(peer_id.clone(), reg_id)).is_some() {
                            let out = BrokerMsg::Remove { peer_id: peer_id.clone(), epoch: my_epoch, reg_id };
                            for (&cid, (_, ptx, psock)) in &st.peers {
                                if cid != conn_id {
                                    enqueue_or_collect_drop(ptx, psock, out.clone(), &mut to_shutdown);
                                }
                            }
                        }
                    }
                    BrokerMsg::Hello { .. } | BrokerMsg::PeerGone { .. } => {}
                }
            }
        }
        shutdown_peers(to_shutdown);
        if superseded {
            break;
        }
    }

    // Disconnect cleanup: remove only this peer's records if this connection is still the latest epoch for peer_id.
    let mut to_shutdown: Vec<Arc<TcpStream>> = Vec::new();
    {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.peers.remove(&conn_id);
        if st.peer_epoch.get(&peer_id).copied() == Some(my_epoch) {
            let before = st.regs.len();
            st.regs.retain(|(p, _), _| *p != peer_id);
            if st.regs.len() != before {
                let msg = BrokerMsg::PeerGone { peer_id: peer_id.clone(), epoch: my_epoch };
                for (_, ptx, psock) in st.peers.values() {
                    enqueue_or_collect_drop(ptx, psock, msg.clone(), &mut to_shutdown);
                }
            }
        }
    }
    shutdown_peers(to_shutdown);
    let _ = shutdown_sock.shutdown(std::net::Shutdown::Both);
}

/// `x86sim ctl mdnsbroker --listen ADDR`: serves cross-device Bonjour synchronization until killed.
pub fn run_broker(listen_addr: &str, token: Option<String>) -> std::io::Result<()> {
    let listener = TcpListener::bind(listen_addr)?;
    debug!("mdnsbroker listening on {listen_addr}");
    serve_broker(listener, token)
}

fn peer_uid_ok(c: &UnixStream) -> bool {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are valid out-parameters for SO_PEERCRED
    let r = unsafe {
        libc::getsockopt(
            c.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    r == 0 && len as usize == std::mem::size_of::<libc::ucred>() && cred.uid == unsafe { libc::geteuid() }
}

fn ensure_private_socket_dir(d: &Path) -> std::io::Result<()> {
    if let Err(e) = std::fs::symlink_metadata(d) {
        if e.kind() == std::io::ErrorKind::NotFound {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
        } else {
            return Err(e);
        }
    }
    let m = std::fs::symlink_metadata(d)?;
    let uid = unsafe { libc::geteuid() };
    if !m.file_type().is_dir() || m.file_type().is_symlink() || m.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("unsafe socket directory {}", d.display()),
        ));
    }
    if m.mode() & 0o077 != 0 {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn bind_mdns_socket(path: &Path) -> std::io::Result<UnixListener> {
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        ensure_private_socket_dir(d)?;
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// `x86sim ctl mdnsresponder PATH`: serves until killed
pub fn run(path: &Path) -> std::io::Result<()> {
    let ifindex = default_ifindex();
    let l = bind_mdns_socket(path)?;
    let srv = Server::new(ifindex, BrokerConfig::from_env());
    if let Some(types) = wire::WireTypes::from_env() {
        wire::start(&srv, types);
    }
    debug!("listening on {} default interface {ifindex}", path.display());
    for c in l.incoming() {
        let Ok(c) = c else { continue };
        if !peer_uid_ok(&c) {
            continue;
        }
        let Ok(w) = c.try_clone() else { continue };
        let conn = Conn::new(srv.next.fetch_add(1, Ordering::SeqCst), w);
        let mut sess = Session { srv: srv.clone(), conn, shared: false };
        std::thread::spawn(move || sess.run(c));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(norm_type("_Http._tcp,_printer"), "_http._tcp.");
        assert_eq!(norm_type("_x._udp."), "_x._udp.");
        assert_eq!(norm_domain(""), "local.");
        assert_eq!(norm_domain("Local"), "local.");
        assert_eq!(escape_label("My.Svc\\x"), "My\\.Svc\\\\x");
        assert_eq!(wire_name("host.local."), b"\x04host\x05local\x00".to_vec());
    }

    #[test]
    fn reader() {
        let d = b"\0\0\0\x05ab\0\x01";
        let mut r = Reader { d, p: 0 };
        assert_eq!(r.u32().unwrap(), 5);
        assert_eq!(r.string().unwrap(), "ab");
        assert!(r.u16().is_err());
        assert!(r.exact(2).is_err());
        assert!(r.string().is_err());
    }

    #[test]
    fn broker_sync_txt_update_and_advertise_ip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let token = "test-secret-token".to_string();
        let tok_srv = token.clone();
        std::thread::spawn(move || {
            let _ = serve_broker(listener, Some(tok_srv));
        });

        let srv_a = Server::new(
            2,
            BrokerConfig {
                broker_addr: Some(addr.clone()),
                token: Some(token.clone()),
                advertise_ip: Some("10.77.0.1".parse().unwrap()),
                node_name: Some("device-a".into()),
                probe_delay: Some(Duration::from_millis(5)),
            },
        );
        let srv_b = Server::new(
            3,
            BrokerConfig {
                broker_addr: Some(addr.clone()),
                token: Some(token),
                advertise_ip: Some("10.77.0.2".parse().unwrap()),
                node_name: Some("device-b".into()),
                probe_delay: Some(Duration::from_millis(5)),
            },
        );

        let (a_w, _a_r) = UnixStream::pair().unwrap();
        let conn_a = Conn::new(1, a_w);
        let ctx_a: Ctx = [1, 2, 3, 4, 5, 6, 7, 8];
        srv_a.register(
            &conn_a,
            ctx_a,
            Reg {
                reg_id: 0,
                generation: 0,
                name: "ParlorHost".into(),
                rtype: norm_type("_p2pkit2._tcp"),
                domain: norm_domain("local."),
                host: srv_a.local_hostname.clone(),
                port: 54321u16.to_be_bytes().to_vec(),
                txt: b"\x04v=1!".to_vec(),
                ttl: 120,
                ifindex: 2,
                live: false,
                advertise_ip: None,
                same_machine: true,
            },
        );
        // Updating TXT before probe finishes must still allow publication with updated TXT, and invalid index must fail.
        assert_eq!(srv_a.update_txt(&conn_a, ctx_a, 0, b"\x04bad!".to_vec(), 60), ERR_BADPARAM);
        assert_eq!(srv_a.update_txt(&conn_a, [0; 8], PRIMARY_TXT_REG_INDEX, b"\x04v=1b".to_vec(), 90), ERR_NONE);

        let mut found = None;
        for _ in 0..80 {
            if let Some(r) = srv_b.find("ParlorHost", "_p2pkit2._tcp.", "local.") {
                found = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let reg = found.expect("device B should discover device A service via broker");
        assert_eq!(reg.port, 54321u16.to_be_bytes().to_vec());
        assert_eq!(reg.txt, b"\x04v=1b".to_vec());
        assert_eq!(reg.ttl, 90);
        assert_eq!(reg.advertise_ip, Some("10.77.0.1".parse().unwrap()));
        // Verify A record resolves to advertised IP and AAAA is empty (family match).
        assert_eq!(srv_b.local_records(&reg.host, T_A, 0).unwrap().0, vec![(vec![10, 77, 0, 1], reg.ifindex)]);
        assert!(srv_b.local_records(&reg.host, T_AAAA, 0).unwrap().0.is_empty());

        // Update TXT on device A after live and verify propagation + preserved TTL to device B.
        assert_eq!(srv_a.update_txt(&conn_a, ctx_a, PRIMARY_TXT_REG_INDEX, b"\x04v=2!".to_vec(), 240), ERR_NONE);
        let mut updated = false;
        for _ in 0..80 {
            if srv_b.find("ParlorHost", "_p2pkit2._tcp.", "local.").is_some_and(|r| r.txt == b"\x04v=2!" && r.ttl == 240) {
                updated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(updated, "device B should see updated TXT record");

        // Zero-context update on a connection owning no registration must return ERR_NOSUCHRECORD (never panic).
        let (c_w, _c_r) = UnixStream::pair().unwrap();
        let conn_empty = Conn::new(99, c_w);
        assert_eq!(srv_a.update_txt(&conn_empty, [0; 8], PRIMARY_TXT_REG_INDEX, b"\x01x".to_vec(), 60), ERR_NOSUCHRECORD);

        // Reject unauthenticated client with wrong token.
        let mut bad = TcpStream::connect(&addr).unwrap();
        let bad_hello = serde_json::to_vec(&BrokerMsg::Hello { peer_id: "rogue".into(), token: Some("wrong".into()) }).unwrap();
        let _ = bad.write_all(&bad_hello);
        let _ = bad.write_all(b"\n");
        let bad_upsert = serde_json::to_vec(&BrokerMsg::Upsert {
            peer_id: "rogue".into(),
            epoch: 1,
            reg: BrokerReg {
                peer_id: "rogue".into(),
                reg_id: 99,
                generation: 1,
                name: "Injected".into(),
                rtype: "_p2pkit2._tcp.".into(),
                domain: "local.".into(),
                host: "rogue.local.".into(),
                port: [0x12, 0x34],
                txt: vec![0],
                ttl: 120,
                advertise_ip: Some("10.99.99.99".into()),
            },
        })
        .unwrap();
        let _ = bad.write_all(&bad_upsert);
        let _ = bad.write_all(b"\n");
        std::thread::sleep(Duration::from_millis(100));
        assert!(srv_b.find("Injected", "_p2pkit2._tcp.", "local.").is_none());

        // Forget on device A removes from device B.
        srv_a.forget(&conn_a, Some(ctx_a));
        let mut gone = false;
        for _ in 0..80 {
            if srv_b.find("ParlorHost", "_p2pkit2._tcp.", "local.").is_none() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(gone, "device B should drop service after device A forgets it");
    }

    fn read_reply(sock: &mut UnixStream) -> (u32, u32, u32, i32, Vec<u8>) {
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut hdr = [0u8; 28];
        sock.read_exact(&mut hdr).unwrap();
        let datalen = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let op = u32::from_be_bytes(hdr[12..16].try_into().unwrap());
        let mut data = vec![0u8; datalen];
        sock.read_exact(&mut data).unwrap();
        let flags = u32::from_be_bytes(data[0..4].try_into().unwrap());
        let ifindex = u32::from_be_bytes(data[4..8].try_into().unwrap());
        let err = i32::from_be_bytes(data[8..12].try_into().unwrap());
        (op, flags, ifindex, err, data[12..].to_vec())
    }

    #[test]
    fn local_only_resolves_same_machine_broker_addresses() {
        let same_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 131, 250));
        let remote_ip = IpAddr::V4(Ipv4Addr::new(10, 204, 0, 2));
        let interfaces = serde_json::from_value::<Vec<crate::host::HostInterface>>(serde_json::json!([
            {"ifname":"eth0","ifindex":2,"flags":["UP"],"addr_info":[{"local":same_ip,"scope":"global","prefixlen":24}]}
        ])).unwrap();
        assert!(advertised_route(IpAddr::V4(Ipv4Addr::LOCALHOST), Some(LOOPBACK_IFINDEX), &interfaces).is_none());
        assert!(advertised_route(same_ip, Some(2), &interfaces).unwrap().same_machine);
        assert!(advertised_route(same_ip, Some(LOOPBACK_IFINDEX), &[]).unwrap().same_machine);
        let srv = Server::with_peer_routes(2, BrokerConfig::default(), Arc::new(move |ip| {
            let oif = if ip == same_ip { LOOPBACK_IFINDEX } else { 4 };
            advertised_route(ip, Some(oif), &interfaces)
        }));
        let host = "shared.local.";
        for (peer, ip) in [("same-runner", same_ip), ("remote-runner", remote_ip)] {
            srv.apply_broker_msg(BrokerMsg::Upsert {
                peer_id: peer.into(),
                epoch: 1,
                reg: BrokerReg {
                    peer_id: peer.into(),
                    reg_id: 1,
                    generation: 1,
                    name: peer.into(),
                    rtype: "_x86sim-mc._tcp.".into(),
                    domain: "local.".into(),
                    host: host.into(),
                    port: 43000u16.to_be_bytes(),
                    txt: vec![0],
                    ttl: 120,
                    advertise_ip: Some(ip.to_string()),
                },
            });
        }

        let (writer, mut reader) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let conn = Conn::new(1, writer);
        for (scope, expected) in [(IF_LOCAL_ONLY, same_ip), (2, same_ip), (4, remote_ip)] {
            // A shared hostname makes an out-of-scope address visible if filtering regresses.
            assert_eq!(srv.host_addrs(host, scope), Some(vec![(expected, scope)]));
            do_addrinfo(&srv, &conn, [0; 8], F_TIMEOUT, scope, 1, host.into());
            let IpAddr::V4(expected) = expected else { unreachable!() };
            assert_eq!(
                read_reply(&mut reader),
                (reply_op(ADDRINFO), F_ADD, scope, ERR_NONE, rr(host, T_A, 1, &expected.octets(), 120)),
            );
        }
        conn.mark_closed();
    }

    #[test]
    fn broker_sync_resolves_per_peer_route_ifindex() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let _ = serve_broker(listener, None);
        });

        let wg_ip: IpAddr = "10.204.0.2".parse().unwrap();
        let lan_ip: IpAddr = "192.168.50.9".parse().unwrap();
        let wg_ifindex = Arc::new(std::sync::atomic::AtomicU32::new(7));
        let wg_if_resolver = wg_ifindex.clone();
        let resolver = Arc::new(move |ip: IpAddr| -> Option<u32> {
            if ip == wg_ip {
                Some(wg_if_resolver.load(Ordering::SeqCst))
            } else if ip == lan_ip {
                Some(4)
            } else {
                None
            }
        });

        // Receiver default route is ifindex=2 (eth0), broker runs on loopback 127.0.0.1.
        let srv_recv = Server::new_with_route_resolver(
            2,
            BrokerConfig {
                broker_addr: Some(addr.clone()),
                token: None,
                advertise_ip: Some("10.204.0.1".parse().unwrap()),
                node_name: Some("recv".into()),
                probe_delay: Some(Duration::from_millis(5)),
            },
            resolver,
        );
        let srv_wg = Server::new(
            2,
            BrokerConfig {
                broker_addr: Some(addr.clone()),
                token: None,
                advertise_ip: Some(wg_ip),
                node_name: Some("wg-peer".into()),
                probe_delay: Some(Duration::from_millis(5)),
            },
        );
        let srv_lan = Server::new(
            2,
            BrokerConfig {
                broker_addr: Some(addr),
                token: None,
                advertise_ip: Some(lan_ip),
                node_name: Some("lan-peer".into()),
                probe_delay: Some(Duration::from_millis(5)),
            },
        );

        let (b_w, mut b_r) = UnixStream::pair().unwrap();
        let conn_browse = Conn::new(10, b_w);
        let ctx_browse: Ctx = [9; 8];
        srv_recv.browse(&conn_browse, ctx_browse, 0, "_x86sim-mc._tcp.".into(), "local.".into());

        // Scoped browse on eth0 (ifindex=2) must NOT receive wg-peer (ifindex=7).
        let (b2_w, mut b2_r) = UnixStream::pair().unwrap();
        let conn_eth0 = Conn::new(11, b2_w);
        srv_recv.browse(&conn_eth0, [8; 8], 2, "_x86sim-mc._tcp.".into(), "local.".into());

        let (pw, _pr) = UnixStream::pair().unwrap();
        let conn_wg = Conn::new(20, pw);
        let ctx_wg: Ctx = [2; 8];
        srv_wg.register(
            &conn_wg,
            ctx_wg,
            Reg {
                reg_id: 0,
                generation: 0,
                name: "WgPeer".into(),
                rtype: "_x86sim-mc._tcp.".into(),
                domain: "local.".into(),
                host: srv_wg.local_hostname.clone(),
                port: 41000u16.to_be_bytes().to_vec(),
                txt: b"\x04r=1!".to_vec(),
                ttl: 120,
                ifindex: 2,
                live: false,
                advertise_ip: None,
                same_machine: true,
            },
        );
        let (lw, _lr) = UnixStream::pair().unwrap();
        let conn_lan = Conn::new(21, lw);
        srv_lan.register(
            &conn_lan,
            [3; 8],
            Reg {
                reg_id: 0,
                generation: 0,
                name: "LanPeer".into(),
                rtype: "_x86sim-mc._tcp.".into(),
                domain: "local.".into(),
                host: srv_lan.local_hostname.clone(),
                port: 42000u16.to_be_bytes().to_vec(),
                txt: b"\x04l=1!".to_vec(),
                ttl: 120,
                ifindex: 2,
                live: false,
                advertise_ip: None,
                same_machine: true,
            },
        );

        let mut seen = HashMap::new();
        for _ in 0..2 {
            let (op, flags, iface, err, body) = read_reply(&mut b_r);
            assert_eq!(op, reply_op(BROWSE));
            assert_eq!(flags, F_ADD);
            assert_eq!(err, ERR_NONE);
            let mut rdr = Reader { d: &body, p: 0 };
            let name = rdr.string().unwrap();
            seen.insert(name, iface);
        }
        assert_eq!(seen.get("WgPeer"), Some(&7), "WireGuard peer must carry ui-wg ifindex=7");
        assert_eq!(seen.get("LanPeer"), Some(&4), "LAN peer must carry eth1 ifindex=4");

        // Incompatible scoped browse on ifindex=2 must receive nothing.
        b2_r.set_read_timeout(Some(Duration::from_millis(120))).unwrap();
        let mut scratch = [0u8; 4];
        assert!(b2_r.read(&mut scratch).is_err(), "eth0-scoped browse must ignore wg/lan peers");

        // Verify scoped/unscoped resolve, host_addrs, and local_records propagate ifindex=7.
        let wg_reg = srv_recv.find_scoped("WgPeer", "_x86sim-mc._tcp.", "local.", 0).unwrap();
        assert_eq!(wg_reg.ifindex, 7);
        assert!(srv_recv.find_scoped("WgPeer", "_x86sim-mc._tcp.", "local.", 2).is_none());
        assert_eq!(srv_recv.host_addrs(&wg_reg.host.to_lowercase(), 0), Some(vec![(wg_ip, 7)]));
        assert!(srv_recv.host_addrs(&wg_reg.host.to_lowercase(), 2).is_none());
        assert_eq!(srv_recv.local_records(&wg_reg.host, T_A, 0).unwrap().0, vec![(vec![10, 204, 0, 2], 7)]);
        assert_eq!(srv_recv.local_records(&wg_reg.full_name(), T_TXT, 0).unwrap().0, vec![(b"\x04r=1!".to_vec(), 7)]);

        // Subscribe unscoped TXT query: verifies atomic initial delivery AND live update carry ifindex=7 (not default 2).
        let (tw, mut tr) = UnixStream::pair().unwrap();
        let conn_txt = Conn::new(30, tw);
        assert!(srv_recv.subscribe_txt_query(&conn_txt, [5; 8], &wg_reg.full_name(), T_TXT, 1, 0));
        let (op_init, flags_init, if_init, _, _) = read_reply(&mut tr);
        assert_eq!((op_init, flags_init, if_init), (reply_op(QUERY), F_ADD, 7));
        assert_eq!(srv_wg.update_txt(&conn_wg, ctx_wg, PRIMARY_TXT_REG_INDEX, b"\x04r=2!".to_vec(), 120), ERR_NONE);
        let (op_rm, flags_rm, if_rm, _, _) = read_reply(&mut tr);
        let (op_add, flags_add, if_add, _, _) = read_reply(&mut tr);
        assert_eq!((op_rm, flags_rm, if_rm), (reply_op(QUERY), F_MORE_COMING, 7));
        assert_eq!((op_add, flags_add, if_add), (reply_op(QUERY), F_ADD, 7));

        // Route change on subsequent upsert withdraws old ifindex=7 and re-adds on new ifindex=9
        // for BOTH browse subscribers and TXT subscribers.
        wg_ifindex.store(9, Ordering::SeqCst);
        assert_eq!(srv_wg.update_txt(&conn_wg, ctx_wg, PRIMARY_TXT_REG_INDEX, b"\x04r=3!".to_vec(), 120), ERR_NONE);
        let (op1, f1, if1, _, _) = read_reply(&mut b_r);
        let (op2, f2, if2, _, _) = read_reply(&mut b_r);
        assert_eq!((op1, f1, if1), (reply_op(BROWSE), 0, 7));
        assert_eq!((op2, f2, if2), (reply_op(BROWSE), F_ADD, 9));
        let (top1, tf1, tif1, _, _) = read_reply(&mut tr);
        let (top2, tf2, tif2, _, _) = read_reply(&mut tr);
        assert_eq!((top1, tf1, tif1), (reply_op(QUERY), 0, 7));
        assert_eq!((top2, tf2, tif2), (reply_op(QUERY), F_ADD, 9));

        // Removal withdraws on the updated ifindex=9 for BOTH browse and TXT subscribers.
        srv_wg.forget(&conn_wg, Some(ctx_wg));
        let (op_gone, f_gone, if_gone, _, _) = read_reply(&mut b_r);
        assert_eq!((op_gone, f_gone, if_gone), (reply_op(BROWSE), 0, 9));
        let (top_gone, tf_gone, tif_gone, _, _) = read_reply(&mut tr);
        assert_eq!((top_gone, tf_gone, tif_gone), (reply_op(QUERY), 0, 9));
    }

    #[test]
    fn local_only_registration_stays_off_the_broker() {
        let srv = Server::new(2, BrokerConfig { probe_delay: Some(Duration::MAX), ..Default::default() });
        let (tx, rx) = mpsc::sync_channel(8);
        *srv.broker_tx.lock().unwrap() = Some(tx);
        let (writer, _reader) = UnixStream::pair().unwrap();
        let conn = Conn::new(1, writer);
        let ctx = [1; 8];
        srv.register(&conn, ctx, Reg {
            reg_id: 0, generation: 0, name: "Private".into(), rtype: "_private._tcp.".into(),
            domain: "local.".into(), host: srv.local_hostname.clone(), port: vec![0, 80], txt: vec![0],
            ttl: 120, ifindex: IF_LOCAL_ONLY, live: false, advertise_ip: None, same_machine: true,
        });
        let id = srv.reg.lock().unwrap().regs[0].1.reg_id;
        assert!(srv.publish_local_reg((conn.id, ctx), id));
        assert_eq!(srv.update_txt(&conn, ctx, PRIMARY_TXT_REG_INDEX, vec![1, b'x'], 60), ERR_NONE);
        assert_eq!(srv.find("Private", "_private._tcp.", "local.").unwrap().txt, vec![1, b'x']);
        assert!(srv.live_local_broker_regs().is_empty());
        srv.forget(&conn, Some(ctx));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn txt_query_during_probing_delivers_single_add_without_duplicate() {
        let srv = Server::new(
            2,
            BrokerConfig {
                broker_addr: None,
                token: None,
                advertise_ip: None,
                node_name: Some("probe-test".into()),
                // Disable automatic publication so explicit publish_local_reg controls the transition deterministically.
                probe_delay: Some(Duration::MAX),
            },
        );
        let (rw, _rr) = UnixStream::pair().unwrap();
        let conn_reg = Conn::new(1, rw);
        let reg_ctx: Ctx = [1; 8];
        srv.register(
            &conn_reg,
            reg_ctx,
            Reg {
                reg_id: 0,
                generation: 0,
                name: "ProbingPeer".into(),
                rtype: "_x86sim-mc._tcp.".into(),
                domain: "local.".into(),
                host: srv.local_hostname.clone(),
                port: 43000u16.to_be_bytes().to_vec(),
                txt: b"\x04p=1!".to_vec(),
                ttl: 120,
                ifindex: 2,
                live: false,
                advertise_ip: None,
                same_machine: true,
            },
        );
        let reg_id = srv.reg.lock().unwrap().regs[0].1.reg_id;

        let full_name = "ProbingPeer._x86sim-mc._tcp.local.".to_string();
        let (qw, mut qr) = UnixStream::pair().unwrap();
        let conn_q = Conn::new(2, qw);
        let ctx_q: Ctx = [7; 8];

        // Subscribe deterministically while the service is still probing (live == false).
        assert!(!srv.subscribe_txt_query(&conn_q, ctx_q, &full_name, T_TXT, 1, 0));

        // Explicitly release publication now and verify a single F_ADD reply is delivered.
        assert!(srv.publish_local_reg((conn_reg.id, reg_ctx), reg_id));
        let (op, flags, ifindex, err, _body) = read_reply(&mut qr);
        assert_eq!((op, flags, ifindex, err), (reply_op(QUERY), F_ADD, 2, ERR_NONE));
        assert!(srv.find("ProbingPeer", "_x86sim-mc._tcp.", "local.").is_some());

        // Now run the deferred worker do_query(..., skip_local_txt = true) AFTER publication,
        // including F_TIMEOUT | F_RETURN_INTERMEDIATES flags: must neither duplicate F_ADD nor emit negative reply.
        do_query(&srv, &conn_q, ctx_q, F_TIMEOUT | F_RETURN_INTERMEDIATES, 0, (full_name, T_TXT, 1), true);

        qr.set_read_timeout(Some(Duration::from_millis(120))).unwrap();
        let mut scratch = [0u8; 4];
        assert!(qr.read(&mut scratch).is_err(), "deferred do_query must not send a second TXT reply after probing publication");

        // Registered-host TXT queries must preserve local ERR_NOSUCHRECORD instead of falling through to external DNS.
        let (hw, mut hr) = UnixStream::pair().unwrap();
        let conn_h = Conn::new(3, hw);
        let ctx_h: Ctx = [8; 8];
        let host = srv.local_hostname.clone();
        assert!(!srv.subscribe_txt_query(&conn_h, ctx_h, &host, T_TXT, 1, 0));
        do_query(&srv, &conn_h, ctx_h, F_TIMEOUT | F_RETURN_INTERMEDIATES, 0, (host, T_TXT, 1), true);
        let (hop, hflags, hifindex, herr, _hbody) = read_reply(&mut hr);
        assert_eq!((hop, hflags, hifindex, herr), (reply_op(QUERY), 0, 2, ERR_NOSUCHRECORD));
    }

    #[test]
    fn mdns_socket_uses_private_0600_mode_and_bounds_broker_peers() {
        let dir = std::env::temp_dir().join(format!("x86sim-mdns-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = dir.join("mDNSResponder");
        let _l = bind_mdns_socket(&sock).unwrap();
        assert_eq!(std::fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(peer_uid_ok(&a));
        let link = std::env::temp_dir().join(format!("x86sim-mdns-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(bind_mdns_socket(&link.join("mDNSResponder")).is_err());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&dir);

        let active = Arc::new(AtomicUsize::new(0));
        let slots: Vec<_> = (0..MAX_BROKER_PEERS).map(|_| BrokerPeerSlot::try_acquire(&active).unwrap()).collect();
        assert!(BrokerPeerSlot::try_acquire(&active).is_none());
        drop(slots);
        assert!(BrokerPeerSlot::try_acquire(&active).is_some());
    }

    #[test]
    fn broker_stalled_peer_does_not_deadlock_and_write_timeout_fires() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let _ = serve_broker(listener, None);
        });

        // Connect a stalled peer that never reads, shrink its SO_RCVBUF so kernel buffers fill fast.
        let mut stalled = TcpStream::connect(&addr).unwrap();
        let rcvbuf: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                stalled.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                &rcvbuf as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let mk_reg = |peer: &str, reg_id: u64, txt: Vec<u8>| BrokerReg {
            peer_id: peer.into(),
            reg_id,
            generation: 1,
            name: format!("Svc{reg_id}"),
            rtype: "_x86sim-mc._tcp.".into(),
            domain: "local.".into(),
            host: format!("{peer}.local."),
            port: [0x1f, 0x90],
            txt,
            ttl: 120,
            advertise_ip: None,
        };
        write_broker_msg(&mut stalled, &BrokerMsg::Hello { peer_id: "stalled".into(), token: None }).unwrap();
        write_broker_msg(
            &mut stalled,
            &BrokerMsg::Upsert { peer_id: "stalled".into(), epoch: 1, reg: mk_reg("stalled", 9999, vec![0]) },
        )
        .unwrap();

        let mut sender = TcpStream::connect(&addr).unwrap();
        sender.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        write_broker_msg(&mut sender, &BrokerMsg::Hello { peer_id: "sender".into(), token: None }).unwrap();
        write_broker_msg(
            &mut sender,
            &BrokerMsg::Upsert { peer_id: "sender".into(), epoch: 1, reg: mk_reg("sender", 9998, vec![0]) },
        )
        .unwrap();

        let mut healthy = TcpStream::connect(&addr).unwrap();
        healthy.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write_broker_msg(&mut healthy, &BrokerMsg::Hello { peer_id: "healthy".into(), token: None }).unwrap();
        let mut br = BufReader::new(healthy);

        // Deterministically confirm all three peers are registered before blasting (zero sleeps).
        let (mut saw_stalled, mut saw_sender) = (false, false);
        while !saw_stalled || !saw_sender {
            match read_broker_msg(&mut br).unwrap().expect("healthy must stay connected during handshake") {
                BrokerMsg::Snapshot { peer_id, .. } | BrokerMsg::Upsert { peer_id, .. } => {
                    if peer_id == "stalled" {
                        saw_stalled = true;
                    } else if peer_id == "sender" {
                        saw_sender = true;
                    }
                }
                _ => {}
            }
        }

        // Send 25 batches x 16 messages (400 msgs, ~8 MiB total): lock-stepping healthy per batch
        // guarantees healthy never overflows its 256-slot channel while stalled overflows & is evicted
        // without blocking BrokerState.
        let payload = vec![1u8; 10_000]; // ~20 KiB serialized JSON (< BROKER_MAX_LINE)
        let t0 = std::time::Instant::now();
        let mut got = 0u64;
        for batch in 0..25u64 {
            for k in 0..16u64 {
                let id = batch * 16 + k;
                write_broker_msg(
                    &mut sender,
                    &BrokerMsg::Upsert {
                        peer_id: "sender".into(),
                        epoch: 1,
                        reg: mk_reg("sender", id, payload.clone()),
                    },
                )
                .unwrap();
            }
            let target = (batch + 1) * 16;
            while got < target {
                match read_broker_msg(&mut br).unwrap().expect("healthy must receive all sender updates") {
                    BrokerMsg::Upsert { peer_id, reg, .. } if peer_id == "sender" && reg.reg_id < 400 => got += 1,
                    _ => {}
                }
            }
        }
        assert_eq!(got, 400, "healthy peer must receive all updates even while another peer stalls");
        assert!(t0.elapsed() < Duration::from_secs(5), "broker stalled while evicting slow peer");
        drop(stalled);

        // Verify write_broker_msg respects SO_SNDTIMEO on a stalled peer socket.
        let blackhole = TcpListener::bind("127.0.0.1:0").unwrap();
        let bh_addr = blackhole.local_addr().unwrap();
        let mut client = TcpStream::connect(bh_addr).unwrap();
        let (_accepted, _) = blackhole.accept().unwrap();
        let sndbuf: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                client.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &sndbuf as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        client.set_write_timeout(Some(Duration::from_millis(50))).unwrap();
        let msg = BrokerMsg::Upsert {
            peer_id: "t".into(),
            epoch: 1,
            reg: BrokerReg {
                peer_id: "t".into(),
                reg_id: 1,
                generation: 1,
                name: "Big".into(),
                rtype: "_x._tcp.".into(),
                domain: "local.".into(),
                host: "t.local.".into(),
                port: [0, 80],
                txt: vec![1u8; 10_000],
                ttl: 120,
                advertise_ip: None,
            },
        };
        let t_wr = std::time::Instant::now();
        let mut timed_out = false;
        for _ in 0..2000 {
            if write_broker_msg(&mut client, &msg).is_err() {
                timed_out = true;
                break;
            }
        }
        assert!(timed_out, "write_broker_msg must fail via write timeout when peer stops reading");
        assert!(t_wr.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn broker_snapshot_frames_chunks_large_payloads_and_clear_remote_preserves_wire() {
        let regs: Vec<BrokerReg> = (0..40u64)
            .map(|i| BrokerReg {
                peer_id: "big-peer".into(),
                reg_id: i,
                generation: 1,
                name: format!("BigSvc{i}"),
                rtype: "_p2pkit2._tcp.".into(),
                domain: "local.".into(),
                host: "big-peer.local.".into(),
                port: [0x12, 0x34],
                txt: vec![1u8; 1500],
                ttl: 120,
                advertise_ip: Some("10.77.0.9".into()),
            })
            .collect();
        let raw_len = serde_json::to_vec(&BrokerMsg::Snapshot {
            peer_id: "big-peer".into(),
            epoch: 7,
            regs: regs.clone(),
        })
        .unwrap()
        .len();
        assert!(raw_len > BROKER_MAX_LINE, "fixture must exceed BROKER_MAX_LINE");

        let frames = broker_snapshot_frames("big-peer", 7, &regs);
        assert!(frames.len() > 1, "oversized snapshot must split into Snapshot + Upsert frames");
        assert!(matches!(frames[0], BrokerMsg::Snapshot { .. }));
        assert!(frames[1..].iter().all(|f| matches!(f, BrokerMsg::Upsert { .. })));
        for f in &frames {
            let sz = serde_json::to_vec(f).unwrap().len();
            assert!(sz < BROKER_MAX_LINE, "frame size {sz} must be < BROKER_MAX_LINE");
        }

        let srv = Server::new(2, BrokerConfig::default());
        for f in frames {
            srv.apply_broker_msg(f);
        }
        assert_eq!(srv.reg.lock().unwrap().remote_regs.len(), 40);

        // Add a LAN `mdns-wire` service and verify clear_all_remote drops broker services but keeps wire services.
        srv.apply_broker_msg(BrokerMsg::Upsert {
            peer_id: wire::WIRE_PEER.into(),
            epoch: 1,
            reg: BrokerReg {
                peer_id: wire::WIRE_PEER.into(),
                reg_id: 999,
                generation: 1,
                name: "LanDevice".into(),
                rtype: "_p2pkit2._tcp.".into(),
                domain: "local.".into(),
                host: "lan.local.".into(),
                port: [0x11, 0x22],
                txt: vec![0],
                ttl: 120,
                advertise_ip: Some("192.168.1.50".into()),
            },
        });
        srv.clear_all_remote();
        assert!(srv.find("BigSvc0", "_p2pkit2._tcp.", "local.").is_none());
        assert!(srv.find("LanDevice", "_p2pkit2._tcp.", "local.").is_some());
    }
}
