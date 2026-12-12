//! Wire mDNS (opt-in, `X86SIM_MDNS_WIRE`): the phone's Bonjour on the host's network, in both directions, the way the
//! iOS Simulator on a Mac shares the Mac's mDNSResponder (ios-linux/ios-on-linux#17: an app in a phone could not find
//! or be found by real LAN peers such as an Android device's NSD, only other phones through `x86sim ctl mdnsbroker`).
//!
//! `X86SIM_MDNS_WIRE=1` (or `all`) bridges every service type the phone browses or registers in `local.`;
//! `X86SIM_MDNS_WIRE=_parlor._tcp,_other._udp` only those. Unset, empty or `0`: off (the default; nothing is sent).
//!
//! One UDP socket on 0.0.0.0:5353 (SO_REUSEADDR/SO_REUSEPORT, so it shares the port with avahi-daemon) joined to
//! 224.0.0.251 on the interface of the default route (IPv4 only):
//! - the phone's live registrations of bridged types are announced (twice, a second apart), answered when asked
//!   (PTR / SRV / TXT / A, `_services._dns-sd._udp` enumeration, legacy unicast queries), and withdrawn with goodbye
//!   packets. Their SRV target is a host name of the bridge's own (`<peer>-x86sim.local.`) whose A record is the host's
//!   address (`X86SIM_MDNS_ADVERTISE_IP` when it is IPv4), so it never collides with avahi's host name.
//! - the bridged types are queried (1 s, 2 s, 4 s ... up to every 60 s); answers become remote registrations of the
//!   phone's daemon, exactly as the broker's are (peer `mdns-wire`), and go when their TTL runs out or a goodbye comes.
//!   The phone's own services coming back over the multicast loop are ignored.
use super::*;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Instant;

/// The broker peer the wire's services are filed under in the phone's daemon
pub(super) const WIRE_PEER: &str = "mdns-wire";
const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const T_PTR: u16 = 12;
const T_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CACHE_FLUSH: u16 = 0x8000;
const WIRE_TTL: u32 = 120;
const MAX_PACKET: usize = 9000;
const RESPONSE: u16 = 0x8400;

/// A DNS name as its labels (a service instance's first label may hold dots)
type Name = Vec<String>;

/// Case-insensitive key of a name (labels joined by NUL, which no label holds here)
fn key(n: &[String]) -> String {
    n.iter().map(|l| l.to_lowercase()).collect::<Vec<_>>().join("\u{0}")
}

/// "_parlor._tcp." / "host.local." as labels (these carry no escapes)
fn labels(dotted: &str) -> Name {
    dotted.trim_end_matches('.').split('.').filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// "_parlor._tcp." -> _parlor._tcp.local
fn type_name(rtype: &str) -> Name {
    let mut n = labels(rtype);
    n.push("local".to_string());
    n
}

/// _parlor._tcp.local -> "_parlor._tcp."
fn rtype_of(name: &[String]) -> Option<String> {
    (name.len() == 3 && name[2].eq_ignore_ascii_case("local")).then(|| format!("{}.{}.", name[0], name[1]).to_lowercase())
}

fn valid_type(t: &str) -> bool {
    let l = labels(t);
    l.len() == 2 && l[0].starts_with('_') && l[0].len() > 1 && (l[1] == "_tcp" || l[1] == "_udp")
}

fn fnv64(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Which service types cross to the wire
#[derive(Clone, Debug, PartialEq)]
pub(super) enum WireTypes {
    /// every type the phone browses or registers
    All,
    /// these ("_parlor._tcp.")
    Only(Vec<String>),
}

impl WireTypes {
    pub(super) fn from_env() -> Option<Self> {
        Self::parse(&std::env::var("X86SIM_MDNS_WIRE").ok()?)
    }

    fn parse(v: &str) -> Option<Self> {
        match v.trim().to_lowercase().as_str() {
            "" | "0" | "off" | "no" | "false" => None,
            "1" | "on" | "yes" | "true" | "all" => Some(WireTypes::All),
            list => {
                let mut v: Vec<String> = Vec::new();
                for t in list.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).filter(|s| !s.is_empty()) {
                    let t = norm_type(t);
                    if valid_type(&t) && !v.contains(&t) {
                        v.push(t);
                    }
                }
                (!v.is_empty()).then_some(WireTypes::Only(v))
            }
        }
    }

    fn allows(&self, rtype: &str) -> bool {
        match self {
            WireTypes::All => valid_type(rtype),
            WireTypes::Only(v) => v.iter().any(|t| t.eq_ignore_ascii_case(rtype)),
        }
    }
}

// ---- DNS messages (RFC 1035 / 6762): just what service discovery needs

#[derive(Clone, Debug, PartialEq)]
enum RData {
    Ptr(Name),
    Srv { port: u16, target: Name },
    Txt(Vec<u8>),
    A(Ipv4Addr),
    Other,
}

#[derive(Clone, Debug, PartialEq)]
struct Rec {
    name: Name,
    rtype: u16,
    class: u16,
    ttl: u32,
    data: RData,
}

#[derive(Debug, Default)]
struct Msg {
    id: u16,
    flags: u16,
    questions: Vec<(Name, u16)>,
    records: Vec<Rec>,
}

fn be16(b: &[u8], p: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]))
}

fn be32(b: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(p..p + 4)?.try_into().ok()?))
}

/// A name at `p` (compression pointers followed, at most 32 of them, 255 bytes) and where its encoding ends
fn read_name(b: &[u8], mut p: usize) -> Option<(Name, usize)> {
    let mut out = Name::new();
    let mut end = None;
    let mut jumps = 0;
    let mut total = 0;
    loop {
        let len = *b.get(p)? as usize;
        if len == 0 {
            p += 1;
            break;
        }
        if len & 0xc0 == 0xc0 {
            let ptr = ((len & 0x3f) << 8) | *b.get(p + 1)? as usize;
            if end.is_none() {
                end = Some(p + 2);
            }
            jumps += 1;
            if jumps > 32 || ptr >= b.len() {
                return None;
            }
            p = ptr;
            continue;
        }
        if len & 0xc0 != 0 {
            return None;
        }
        let lab = b.get(p + 1..p + 1 + len)?;
        total += len + 1;
        if total > 255 {
            return None;
        }
        out.push(String::from_utf8_lossy(lab).into_owned());
        p += 1 + len;
    }
    Some((out, end.unwrap_or(p)))
}

fn parse(b: &[u8]) -> Option<Msg> {
    let mut m = Msg { id: be16(b, 0)?, flags: be16(b, 2)?, ..Default::default() };
    let qd = be16(b, 4)? as usize;
    let rrs = be16(b, 6)? as usize + be16(b, 8)? as usize + be16(b, 10)? as usize;
    let mut p = 12;
    for _ in 0..qd {
        let (n, np) = read_name(b, p)?;
        m.questions.push((n, be16(b, np)?));
        p = np + 4;
    }
    for _ in 0..rrs {
        let (name, np) = read_name(b, p)?;
        let rtype = be16(b, np)?;
        let class = be16(b, np + 2)?;
        let ttl = be32(b, np + 4)?;
        let rdlen = be16(b, np + 8)? as usize;
        let rd = np + 10;
        let rdata = b.get(rd..rd + rdlen)?;
        let data = match rtype {
            T_PTR => RData::Ptr(read_name(b, rd)?.0),
            T_SRV if rdlen >= 7 => RData::Srv { port: be16(b, rd + 4)?, target: read_name(b, rd + 6)?.0 },
            T_TXT => RData::Txt(rdata.to_vec()),
            T_A if rdlen == 4 => RData::A(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3])),
            _ => RData::Other,
        };
        m.records.push(Rec { name, rtype, class, ttl, data });
        p = rd + rdlen;
    }
    Some(m)
}

fn put_name(out: &mut Vec<u8>, n: &[String]) {
    for l in n {
        let b = l.as_bytes();
        let len = b.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&b[..len]);
    }
    out.push(0);
}

fn put_rec(out: &mut Vec<u8>, r: &Rec) {
    put_name(out, &r.name);
    out.extend_from_slice(&r.rtype.to_be_bytes());
    out.extend_from_slice(&r.class.to_be_bytes());
    out.extend_from_slice(&r.ttl.to_be_bytes());
    let mut rd = Vec::new();
    match &r.data {
        RData::Ptr(n) => put_name(&mut rd, n),
        RData::Srv { port, target } => {
            rd.extend_from_slice(&[0, 0, 0, 0]);
            rd.extend_from_slice(&port.to_be_bytes());
            put_name(&mut rd, target);
        }
        RData::Txt(t) => {
            if t.is_empty() {
                rd.push(0);
            } else {
                rd.extend_from_slice(t);
            }
        }
        RData::A(ip) => rd.extend_from_slice(&ip.octets()),
        RData::Other => {}
    }
    out.extend_from_slice(&(rd.len() as u16).to_be_bytes());
    out.extend_from_slice(&rd);
}

fn encode(id: u16, flags: u16, questions: &[(Name, u16)], answers: &[Rec], additional: &[Rec]) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    for v in [id, flags, questions.len() as u16, answers.len() as u16, 0, additional.len() as u16] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    for (n, t) in questions {
        put_name(&mut out, n);
        out.extend_from_slice(&t.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
    }
    for r in answers.iter().chain(additional) {
        put_rec(&mut out, r);
    }
    out
}

fn dedup(v: &mut Vec<Rec>) {
    let mut out: Vec<Rec> = Vec::new();
    for r in v.drain(..) {
        if !out.contains(&r) {
            out.push(r);
        }
    }
    *v = out;
}

// ---- the bridge

/// One of the phone's registrations, as the wire sees it
#[derive(Clone, Debug, PartialEq)]
struct Local {
    name: String,
    rtype: String,
    port: u16,
    txt: Vec<u8>,
    generation: u64,
}

impl Local {
    fn instance(&self) -> Name {
        let mut n = vec![self.name.clone()];
        n.extend(type_name(&self.rtype));
        n
    }
}

struct Announce {
    svc: Local,
    sent: u8,
    next: Instant,
}

/// A service learned from the wire
struct Remote {
    instance: Name,
    rtype: String,
    reg_id: u64,
    generation: u64,
    srv: Option<(u16, Name)>,
    txt: Vec<u8>,
    expires: Instant,
    asked: Option<Instant>,
    /// what the phone's daemon was given last (None: not yet)
    sent: Option<BrokerReg>,
}

pub(super) struct Wire {
    srv: Arc<Server>,
    sock: UdpSocket,
    types: WireTypes,
    /// the SRV target of the phone's services (`<peer>-x86sim.local`) and its address
    host: Name,
    ip: Ipv4Addr,
    locals: HashMap<u64, Announce>,
    remotes: HashMap<String, Remote>,
    addrs: HashMap<String, (Ipv4Addr, Instant)>,
    /// bridged types being queried: next query, interval
    browse: HashMap<String, (Instant, Duration)>,
    next_gen: u64,
}

/// Starts the bridge for the phone's daemon (its own thread; a failure to open the socket is logged, Bonjour on the
/// device and the broker carry on)
pub(super) fn start(srv: &Arc<Server>, types: WireTypes) {
    let srv = srv.clone();
    std::thread::spawn(move || match Wire::open(srv, types) {
        Ok(mut w) => w.run(),
        Err(e) => tracing::warn!("mdns wire bridge (X86SIM_MDNS_WIRE) not started: {e}"),
    });
}

/// The host's address toward 224.0.0.251 (the default route's interface)
fn primary_ipv4() -> std::io::Result<Ipv4Addr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    s.connect((GROUP, PORT))?;
    match s.local_addr()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() => Ok(*a.ip()),
        _ => Err(std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no IPv4 route to 224.0.0.251")),
    }
}

/// 0.0.0.0:5353, shared (SO_REUSEADDR + SO_REUSEPORT) with any other mDNS stack on the host
fn bind_mdns() -> std::io::Result<UdpSocket> {
    // SAFETY: a fresh socket fd, owned by the UdpSocket from here on; setsockopt/bind get valid pointers and sizes
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    let one: libc::c_int = 1;
    for opt in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
        let r = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                &one as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: PORT.to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    let r = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(sock)
}

impl Wire {
    fn new(srv: Arc<Server>, sock: UdpSocket, types: WireTypes, ip: Ipv4Addr) -> Self {
        let host = vec![format!("{}-x86sim", sanitize_label(&srv.peer_id, 40)), "local".to_string()];
        Wire {
            srv,
            sock,
            types,
            host,
            ip,
            locals: HashMap::new(),
            remotes: HashMap::new(),
            addrs: HashMap::new(),
            browse: HashMap::new(),
            next_gen: 1,
        }
    }

    fn open(srv: Arc<Server>, types: WireTypes) -> std::io::Result<Self> {
        let ip = match srv.advertise_ip {
            Some(IpAddr::V4(v4)) if !v4.is_loopback() && !v4.is_unspecified() => v4,
            _ => primary_ipv4()?,
        };
        let sock = bind_mdns()?;
        if sock.join_multicast_v4(&GROUP, &ip).is_err() {
            sock.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)?;
        }
        sock.set_multicast_loop_v4(true)?;
        sock.set_multicast_ttl_v4(255)?;
        sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        let w = Wire::new(srv, sock, types, ip);
        tracing::info!("mdns wire bridge on {}:{PORT} as {} ({:?})", w.ip, w.host.join("."), w.types);
        Ok(w)
    }

    fn run(&mut self) {
        let mut buf = vec![0u8; MAX_PACKET];
        let mut last_poll: Option<Instant> = None;
        loop {
            let now = Instant::now();
            if last_poll.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(500)) {
                last_poll = Some(now);
                self.poll_locals(now);
                self.poll_browses(now);
            }
            self.tick(now);
            match self.sock.recv_from(&mut buf) {
                Ok((n, from)) => self.handle(&buf[..n], from, Instant::now()),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                Err(e) => {
                    tracing::warn!("mdns wire bridge: receive: {e}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }

    fn send(&self, pkt: &[u8], to: Option<SocketAddr>) {
        let dst = to.unwrap_or(SocketAddr::V4(SocketAddrV4::new(GROUP, PORT)));
        if let Err(e) = self.sock.send_to(pkt, dst) {
            tracing::debug!("mdns wire: send to {dst}: {e}");
        }
    }

    /// The phone's registrations of bridged types: new and changed ones are (re)announced, gone ones withdrawn
    fn poll_locals(&mut self, now: Instant) {
        let cur: Vec<BrokerReg> = self
            .srv
            .live_local_broker_regs()
            .into_iter()
            .filter(|r| norm_domain(&r.domain) == "local." && self.types.allows(&norm_type(&r.rtype)))
            .collect();
        self.sync_locals(cur, now);
    }

    fn sync_locals(&mut self, cur: Vec<BrokerReg>, now: Instant) {
        let ids: HashSet<u64> = cur.iter().map(|r| r.reg_id).collect();
        let mut goodbyes: Vec<Local> = Vec::new();
        self.locals.retain(|id, a| {
            let keep = ids.contains(id);
            if !keep {
                goodbyes.push(a.svc.clone());
            }
            keep
        });
        for r in cur {
            let svc = Local { name: r.name.clone(), rtype: norm_type(&r.rtype), port: u16::from_be_bytes(r.port), txt: r.txt.clone(), generation: r.generation };
            match self.locals.get_mut(&r.reg_id) {
                Some(a) if a.svc == svc => {}
                Some(a) => {
                    if a.svc.name != svc.name || a.svc.rtype != svc.rtype {
                        goodbyes.push(a.svc.clone());
                    }
                    a.svc = svc;
                    a.sent = 0;
                    a.next = now;
                }
                None => {
                    self.locals.insert(r.reg_id, Announce { svc, sent: 0, next: now });
                }
            }
        }
        for s in goodbyes {
            let recs: Vec<Rec> = self.records(&s, 0).into_iter().filter(|r| r.rtype != T_A).collect();
            self.send(&encode(0, RESPONSE, &[], &recs, &[]), None);
        }
    }

    /// The bridged types to query: the configured ones, or (`all`) those the phone browses
    fn poll_browses(&mut self, now: Instant) {
        let want: HashSet<String> = match &self.types {
            WireTypes::Only(v) => v.iter().cloned().collect(),
            WireTypes::All => {
                let rg = self.srv.reg.lock().unwrap();
                rg.browses
                    .iter()
                    .filter(|(_, (_, d, _), _)| norm_domain(d) == "local.")
                    .map(|(_, (t, _, _), _)| norm_type(t))
                    .filter(|t| valid_type(t))
                    .collect()
            }
        };
        self.browse.retain(|t, _| want.contains(t));
        for t in want {
            self.browse.entry(t).or_insert((now, Duration::from_secs(1)));
        }
    }

    /// PTR, SRV, TXT and A of one of the phone's services
    fn records(&self, s: &Local, ttl: u32) -> Vec<Rec> {
        let inst = s.instance();
        vec![
            Rec { name: type_name(&s.rtype), rtype: T_PTR, class: CLASS_IN, ttl, data: RData::Ptr(inst.clone()) },
            Rec { name: inst.clone(), rtype: T_SRV, class: CLASS_IN | CACHE_FLUSH, ttl, data: RData::Srv { port: s.port, target: self.host.clone() } },
            Rec { name: inst, rtype: T_TXT, class: CLASS_IN | CACHE_FLUSH, ttl, data: RData::Txt(s.txt.clone()) },
            Rec { name: self.host.clone(), rtype: T_A, class: CLASS_IN | CACHE_FLUSH, ttl, data: RData::A(self.ip) },
        ]
    }

    fn tick(&mut self, now: Instant) {
        let due: Vec<String> = self.browse.iter().filter(|(_, (next, _))| *next <= now).map(|(t, _)| t.clone()).collect();
        if !due.is_empty() {
            let qs: Vec<(Name, u16)> = due.iter().map(|t| (type_name(t), T_PTR)).collect();
            self.send(&encode(0, 0, &qs, &[], &[]), None);
            for t in due {
                if let Some(e) = self.browse.get_mut(&t) {
                    e.0 = now + e.1;
                    e.1 = (e.1 * 2).min(Duration::from_secs(60));
                }
            }
        }
        let mut ann: Vec<Local> = Vec::new();
        for a in self.locals.values_mut() {
            if a.sent < 2 && a.next <= now {
                a.sent += 1;
                a.next = now + Duration::from_secs(1);
                ann.push(a.svc.clone());
            }
        }
        for s in ann {
            self.send(&encode(0, RESPONSE, &[], &self.records(&s, WIRE_TTL), &[]), None);
        }
        let expired: Vec<String> = self.remotes.iter().filter(|(_, r)| r.expires <= now).map(|(k, _)| k.clone()).collect();
        for k in expired {
            if let Some(r) = self.remotes.remove(&k) {
                if r.sent.is_some() {
                    self.srv.apply_broker_msg(BrokerMsg::Remove { peer_id: WIRE_PEER.to_string(), epoch: 0, reg_id: r.reg_id });
                }
            }
        }
        self.addrs.retain(|_, (_, exp)| *exp > now);
    }

    fn handle(&mut self, b: &[u8], from: SocketAddr, now: Instant) {
        let Some(m) = parse(b) else { return };
        if m.flags & 0x8000 == 0 {
            if let Some((pkt, to)) = self.reply(&m, from) {
                self.send(&pkt, to);
            }
        } else {
            self.learn(&m, now);
        }
    }

    /// The answer to a query about the phone's services, and where it goes (None: the group; a legacy unicast
    /// query, from a port other than 5353, is answered to its sender with its id and questions)
    fn reply(&self, m: &Msg, from: SocketAddr) -> Option<(Vec<u8>, Option<SocketAddr>)> {
        let mut an: Vec<Rec> = Vec::new();
        let mut ad: Vec<Rec> = Vec::new();
        let enumeration = key(&labels("_services._dns-sd._udp.local."));
        for (q, t) in &m.questions {
            let qk = key(q);
            let any = *t == T_ANY;
            if (any || *t == T_PTR) && qk == enumeration {
                for a in self.locals.values() {
                    an.push(Rec { name: q.clone(), rtype: T_PTR, class: CLASS_IN, ttl: WIRE_TTL, data: RData::Ptr(type_name(&a.svc.rtype)) });
                }
            }
            for a in self.locals.values() {
                let recs = self.records(&a.svc, WIRE_TTL);
                if (any || *t == T_PTR) && qk == key(&type_name(&a.svc.rtype)) {
                    an.push(recs[0].clone());
                    ad.extend_from_slice(&recs[1..]);
                }
                if (any || *t == T_SRV || *t == T_TXT) && qk == key(&a.svc.instance()) {
                    an.extend(recs[1..3].iter().filter(|r| any || r.rtype == *t).cloned());
                    ad.push(recs[3].clone());
                }
            }
            if (any || *t == T_A) && qk == key(&self.host) && !self.locals.is_empty() {
                an.push(Rec { name: self.host.clone(), rtype: T_A, class: CLASS_IN | CACHE_FLUSH, ttl: WIRE_TTL, data: RData::A(self.ip) });
            }
        }
        if an.is_empty() {
            return None;
        }
        dedup(&mut an);
        ad.retain(|r| !an.contains(r));
        dedup(&mut ad);
        Some(if from.port() != PORT {
            (encode(m.id, RESPONSE, &m.questions, &an, &ad), Some(from))
        } else {
            (encode(0, RESPONSE, &[], &an, &ad), None)
        })
    }

    /// A response on the wire: services of the bridged types (not the phone's own) and the addresses they name
    fn learn(&mut self, m: &Msg, now: Instant) {
        let own: HashSet<String> = self.locals.values().map(|a| key(&a.svc.instance())).collect();
        let host_k = key(&self.host);
        let expiry = |ttl: u32| now + Duration::from_secs(if ttl == 0 { 1 } else { ttl.min(4500) as u64 });
        for r in m.records.iter().filter(|r| r.rtype == T_PTR) {
            let RData::Ptr(inst) = &r.data else { continue };
            let Some(rtype) = rtype_of(&r.name) else { continue };
            if !self.browse.contains_key(&rtype) {
                continue;
            }
            let k = key(inst);
            if own.contains(&k) || inst.len() != 4 || key(&inst[1..]) != key(&r.name) {
                continue;
            }
            let reg_id = fnv64(k.as_bytes());
            let e = self.remotes.entry(k).or_insert_with(|| Remote {
                instance: inst.clone(),
                rtype,
                reg_id,
                generation: 0,
                srv: None,
                txt: Vec::new(),
                expires: now,
                asked: None,
                sent: None,
            });
            e.expires = expiry(r.ttl);
        }
        for r in m.records.iter().filter(|r| r.rtype != T_PTR) {
            match &r.data {
                RData::A(ip) => {
                    let k = key(&r.name);
                    if k != host_k {
                        self.addrs.insert(k, (*ip, expiry(r.ttl)));
                    }
                }
                RData::Srv { port, target } => {
                    if let Some(e) = self.remotes.get_mut(&key(&r.name)) {
                        e.srv = Some((*port, target.clone()));
                        if r.ttl == 0 {
                            e.expires = expiry(0);
                        }
                    }
                }
                RData::Txt(t) => {
                    if let Some(e) = self.remotes.get_mut(&key(&r.name)) {
                        e.txt = t.clone();
                    }
                }
                _ => {}
            }
        }
        self.sync_remotes(now);
    }

    /// Complete services go to the phone's daemon (again when they changed); incomplete ones are asked for what they
    /// lack (SRV + TXT, then the target's A), at most every 2 s
    fn sync_remotes(&mut self, now: Instant) {
        let mut ask: Vec<(Name, u16)> = Vec::new();
        let mut msgs: Vec<BrokerMsg> = Vec::new();
        for r in self.remotes.values_mut() {
            if r.expires <= now {
                continue;
            }
            let may_ask = r.asked.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2));
            let Some((port, target)) = r.srv.clone() else {
                if may_ask {
                    r.asked = Some(now);
                    ask.push((r.instance.clone(), T_SRV));
                    ask.push((r.instance.clone(), T_TXT));
                }
                continue;
            };
            let Some((ip, _)) = self.addrs.get(&key(&target)).copied() else {
                if may_ask {
                    r.asked = Some(now);
                    ask.push((target.clone(), T_A));
                }
                continue;
            };
            let mut reg = BrokerReg {
                peer_id: WIRE_PEER.to_string(),
                reg_id: r.reg_id,
                generation: r.generation,
                name: r.instance[0].clone(),
                rtype: r.rtype.clone(),
                domain: "local.".to_string(),
                host: target.join(".") + ".",
                port: port.to_be_bytes(),
                txt: if r.txt.is_empty() { vec![0] } else { r.txt.clone() },
                ttl: WIRE_TTL,
                advertise_ip: Some(ip.to_string()),
            };
            if r.sent.as_ref() != Some(&reg) {
                self.next_gen += 1;
                reg.generation = self.next_gen;
                r.generation = self.next_gen;
                r.sent = Some(reg.clone());
                msgs.push(BrokerMsg::Upsert { peer_id: WIRE_PEER.to_string(), epoch: 0, reg });
            }
        }
        if !ask.is_empty() {
            self.send(&encode(0, 0, &ask, &[], &[]), None);
        }
        for m in msgs {
            self.srv.apply_broker_msg(m);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Name {
        labels(s)
    }

    fn test_wire() -> Wire {
        let srv = Server::new(2, BrokerConfig { probe_delay: Some(Duration::MAX), ..Default::default() });
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut w = Wire::new(srv, sock, WireTypes::Only(vec!["_parlor._tcp.".to_string()]), Ipv4Addr::new(10, 1, 0, 5));
        w.poll_browses(Instant::now());
        w
    }

    fn peer_response(ttl: u32) -> Vec<u8> {
        let inst = vec!["Host Game".to_string(), "_parlor".to_string(), "_tcp".to_string(), "local".to_string()];
        encode(
            0,
            RESPONSE,
            &[],
            &[Rec { name: n("_parlor._tcp.local."), rtype: T_PTR, class: CLASS_IN, ttl, data: RData::Ptr(inst.clone()) }],
            &[
                Rec { name: inst.clone(), rtype: T_SRV, class: CLASS_IN | CACHE_FLUSH, ttl, data: RData::Srv { port: 47000, target: n("android.local.") } },
                Rec { name: inst, rtype: T_TXT, class: CLASS_IN | CACHE_FLUSH, ttl, data: RData::Txt(b"\x06role=h".to_vec()) },
                Rec { name: n("android.local."), rtype: T_A, class: CLASS_IN | CACHE_FLUSH, ttl, data: RData::A(Ipv4Addr::new(10, 1, 0, 9)) },
            ],
        )
    }

    /// engine-ci job mdns-wire-avahi: avahi-daemon runs on this host and publishes ParlorProbe (_parlor._tcp, 47000)
    #[test]
    #[ignore = "needs avahi-daemon and `avahi-publish-service ParlorProbe _parlor._tcp 47000` on this host"]
    fn wire_bridge_against_avahi() {
        let srv = Server::new(default_ifindex(), BrokerConfig { probe_delay: Some(Duration::MAX), ..Default::default() });
        // one live registration of the phone, as publish_local_reg leaves it
        {
            let mut rg = srv.reg.lock().unwrap();
            let reg = Reg {
                reg_id: 900,
                generation: 1,
                name: "PhoneGame".to_string(),
                rtype: "_parlor._tcp.".to_string(),
                domain: "local.".to_string(),
                host: srv.local_hostname.clone(),
                port: 47001u16.to_be_bytes().to_vec(),
                txt: b"\x06role=p".to_vec(),
                ttl: 120,
                ifindex: srv.ifindex,
                live: true,
                advertise_ip: None,
                same_machine: false,
            };
            rg.regs.push(((u64::MAX, [0; 8]), reg));
        }
        start(&srv, WireTypes::Only(vec!["_parlor._tcp.".to_string()]));
        // the wire -> the phone
        let t0 = Instant::now();
        loop {
            let found = srv.reg.lock().unwrap().remote_regs.values().find(|r| r.name == "ParlorProbe").cloned();
            if let Some(r) = found {
                println!("phone sees {} {} port {:?} at {:?}", r.name, r.host, r.port, r.advertise_ip);
                assert_eq!(r.port, 47000u16.to_be_bytes().to_vec());
                assert!(r.advertise_ip.is_some());
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "avahi's ParlorProbe never reached the phone's daemon");
            std::thread::sleep(Duration::from_millis(200));
        }
        // the phone -> the wire: avahi resolves the phone's service
        let mut last = String::new();
        for _ in 0..10 {
            let out = std::process::Command::new("avahi-browse").args(["-rpt", "_parlor._tcp"]).output().expect("avahi-browse");
            last = String::from_utf8_lossy(&out.stdout).into_owned();
            if last.lines().any(|l| l.starts_with('=') && l.contains("PhoneGame") && l.contains(";47001;")) {
                println!("{last}");
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        panic!("avahi did not resolve the phone's PhoneGame service:\n{last}");
    }

    #[test]
    fn types_from_env_values() {
        assert_eq!(WireTypes::parse(""), None);
        assert_eq!(WireTypes::parse("0"), None);
        assert_eq!(WireTypes::parse("all"), Some(WireTypes::All));
        assert_eq!(WireTypes::parse("1"), Some(WireTypes::All));
        assert_eq!(
            WireTypes::parse("_Parlor._tcp, _x._udp;bogus _parlor._tcp"),
            Some(WireTypes::Only(vec!["_parlor._tcp.".to_string(), "_x._udp.".to_string()]))
        );
        assert_eq!(WireTypes::parse("bogus"), None);
        assert!(WireTypes::All.allows("_parlor._tcp."));
        assert!(!WireTypes::All.allows("_services._dns-sd._udp."));
    }

    #[test]
    fn messages_round_trip_and_names_are_bounded() {
        let m = parse(&peer_response(120)).unwrap();
        assert_eq!(m.flags, RESPONSE);
        assert_eq!(m.records.len(), 4);
        assert_eq!(m.records[1].data, RData::Srv { port: 47000, target: n("android.local.") });
        assert_eq!(m.records[3].data, RData::A(Ipv4Addr::new(10, 1, 0, 9)));
        // a compression pointer to an earlier name
        let mut b = vec![0u8; 12];
        put_name(&mut b, &n("a.local."));
        b.extend_from_slice(&[1, b'x', 0xc0, 12]);
        assert_eq!(read_name(&b, 21).unwrap(), (n("x.a.local."), 25));
        // a pointer loop is refused, not followed forever
        let looped = [0xc0u8, 0];
        assert!(read_name(&looped, 0).is_none());
        // truncated input
        assert!(parse(&peer_response(120)[..40]).is_none());
    }

    #[test]
    fn wire_services_become_remote_registrations_and_go_with_a_goodbye() {
        let mut w = test_wire();
        let now = Instant::now();
        let from = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 1, 0, 9), PORT));
        w.handle(&peer_response(120), from, now);
        {
            let rg = w.srv.reg.lock().unwrap();
            let reg = rg.remote_regs.values().find(|r| r.name == "Host Game").expect("imported");
            assert_eq!(reg.rtype, "_parlor._tcp.");
            assert_eq!(reg.port, 47000u16.to_be_bytes().to_vec());
            assert_eq!(reg.advertise_ip, Some(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 9))));
            assert_eq!(reg.txt, b"\x06role=h".to_vec());
        }
        // the same answer again changes nothing; a goodbye removes it after a second
        w.handle(&peer_response(120), from, now);
        assert_eq!(w.srv.reg.lock().unwrap().remote_regs.len(), 1);
        w.handle(&peer_response(0), from, now);
        w.tick(now + Duration::from_secs(2));
        assert!(w.srv.reg.lock().unwrap().remote_regs.is_empty());
    }

    #[test]
    fn other_types_and_own_services_are_not_imported() {
        let mut w = test_wire();
        let now = Instant::now();
        w.sync_locals(
            vec![BrokerReg {
                peer_id: "p".to_string(),
                reg_id: 7,
                generation: 1,
                name: "Host Game".to_string(),
                rtype: "_parlor._tcp.".to_string(),
                domain: "local.".to_string(),
                host: "x.local.".to_string(),
                port: 47000u16.to_be_bytes(),
                txt: vec![0],
                ttl: 120,
                advertise_ip: None,
            }],
            now,
        );
        let from = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 1, 0, 9), PORT));
        w.handle(&peer_response(120), from, now);
        assert!(w.srv.reg.lock().unwrap().remote_regs.is_empty(), "the phone's own service came back over the loop");
        let mut other = test_wire();
        other.types = WireTypes::Only(vec!["_other._tcp.".to_string()]);
        other.browse.clear();
        other.poll_browses(now);
        other.handle(&peer_response(120), from, now);
        assert!(other.srv.reg.lock().unwrap().remote_regs.is_empty());
    }

    #[test]
    fn queries_for_the_phones_services_are_answered() {
        let mut w = test_wire();
        let now = Instant::now();
        w.sync_locals(
            vec![BrokerReg {
                peer_id: "p".to_string(),
                reg_id: 1,
                generation: 1,
                name: "Phone Game".to_string(),
                rtype: "_parlor._tcp.".to_string(),
                domain: "local.".to_string(),
                host: "x.local.".to_string(),
                port: 47001u16.to_be_bytes(),
                txt: b"\x06role=p".to_vec(),
                ttl: 120,
                advertise_ip: None,
            }],
            now,
        );
        let q = parse(&encode(0x1234, 0, &[(n("_parlor._tcp.local."), T_PTR)], &[], &[])).unwrap();
        // multicast query (port 5353): to the group
        let (pkt, to) = w.reply(&q, SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 1, 0, 9), PORT))).unwrap();
        assert_eq!(to, None);
        let m = parse(&pkt).unwrap();
        let inst = vec!["Phone Game".to_string(), "_parlor".to_string(), "_tcp".to_string(), "local".to_string()];
        assert!(m.records.iter().any(|r| r.data == RData::Ptr(inst.clone())));
        assert!(m.records.iter().any(|r| r.data == RData::Srv { port: 47001, target: w.host.clone() }));
        assert!(m.records.iter().any(|r| r.data == RData::A(Ipv4Addr::new(10, 1, 0, 5))));
        // legacy unicast query: to its sender, with its id
        let from = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 1, 0, 9), 40000));
        let (pkt, to) = w.reply(&q, from).unwrap();
        assert_eq!(to, Some(from));
        assert_eq!(parse(&pkt).unwrap().id, 0x1234);
        // a type it does not have: no answer
        let q2 = parse(&encode(0, 0, &[(n("_other._tcp.local."), T_PTR)], &[], &[])).unwrap();
        assert!(w.reply(&q2, from).is_none());
        // removed: no answer any more
        w.sync_locals(vec![], now);
        assert!(w.reply(&q, from).is_none());
    }
}
