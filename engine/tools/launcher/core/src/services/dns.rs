//! A small unicast DNS stub resolver for mdnsresponder: /etc/resolv.conf's servers over UDP (EDNS0 with `options
//! edns0`), TCP when an answer is truncated. A server that fails or answers SERVFAIL / REFUSED is dropped for the
//! lookup; timeouts go round the servers with a growing pause, 10 s in all. The answer section comes back as rrsets
//! (one owner and type together, the smallest TTL for all), owners as text, rdata with compressed names expanded.
use indexmap::IndexMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

const LIFETIME: f64 = 10.0;
const T_OPT: u16 = 41;

/// /etc/resolv.conf's settings
#[derive(Clone, Debug)]
pub struct Conf {
    pub nameservers: Vec<IpAddr>,
    pub timeout: f64,
    pub rotate: bool,
    pub edns: bool,
}

pub fn read_conf(text: &str) -> Option<Conf> {
    let mut c = Conf { nameservers: vec![], timeout: 2.0, rotate: false, edns: false };
    for l in text.lines().filter(|l| !l.starts_with(['#', ';'])) {
        let mut t = l.split_whitespace();
        match t.next() {
            // (a server that is not an address is skipped)
            Some("nameserver") => c.nameservers.extend(t.next().and_then(|a| a.split('%').next()?.parse::<IpAddr>().ok())),
            Some("options") => {
                for o in t {
                    match o.split_once(':') {
                        _ if o == "rotate" => c.rotate = true,
                        _ if o == "edns0" => c.edns = true,
                        Some(("timeout", v)) => c.timeout = v.parse::<i64>().map_or(c.timeout, |v| v as f64),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    (!c.nameservers.is_empty()).then_some(c)
}

/// A lookup's outcome: the answer section's records (empty: none of the type, or no answer at all), or NXDOMAIN
#[derive(Debug, PartialEq)]
pub enum Lookup {
    Records(Vec<Record>),
    NxDomain,
}

/// One answer record: owner as text ("www.example.com."), type, rdata (names uncompressed), its rrset's TTL
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub owner: String,
    pub rtype: u16,
    pub rdata: Vec<u8>,
    pub ttl: u32,
}

/// A name in presentation form to wire form, made absolute (`\.` and `\DDD` escapes; non-ASCII as UTF-8: the phone's
/// stack sends punycode). None: an empty label, a label over 63 bytes, a name over 255.
pub fn name_to_wire(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut label, b) = (vec![], vec![], text.as_bytes());
    let end = |label: &mut Vec<u8>, out: &mut Vec<u8>| (1..=63).contains(&label.len()).then(|| out.extend([&[label.len() as u8][..], &std::mem::take(label)].concat()));
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' if b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                label.push(std::str::from_utf8(b.get(i + 1..i + 4)?).ok()?.parse().ok()?);
                i += 3;
            }
            b'\\' => {
                label.push(*b.get(i + 1)?);
                i += 1;
            }
            // "." alone is the root; a final dot ends the name
            b'.' if text == "." => break,
            b'.' => end(&mut label, &mut out)?,
            c => label.push(c),
        }
        i += 1;
    }
    if !label.is_empty() {
        end(&mut label, &mut out)?;
    }
    out.push(0);
    (out.len() <= 255).then_some(out)
}

/// A wire name at `off`, compression pointers followed: (labels, the offset after it)
fn read_name(msg: &[u8], mut off: usize) -> Option<(Vec<Vec<u8>>, usize)> {
    let (mut labels, mut end) = (vec![], None);
    // (a bound on pointer loops)
    for _ in 0..256 {
        let len = *msg.get(off)? as usize;
        match len & 0xC0 {
            0xC0 => {
                end = end.or(Some(off + 2));
                off = ((len & 0x3F) << 8) | *msg.get(off + 1)? as usize;
            }
            0 if len == 0 => return Some((labels, end.unwrap_or(off + 1))),
            0 => {
                labels.push(msg.get(off + 1..off + 1 + len)?.to_vec());
                off += 1 + len;
            }
            _ => return None,
        }
    }
    None
}

fn labels_wire(labels: &[Vec<u8>]) -> Vec<u8> {
    labels.iter().flat_map(|l| std::iter::once(l.len() as u8).chain(l.iter().copied())).chain([0]).collect()
}

/// A name's presentation form: special and non-printable bytes escaped, a final dot
pub fn name_text(labels: &[Vec<u8>]) -> String {
    if labels.is_empty() {
        return ".".into();
    }
    let esc = |c: u8| match c {
        b'"' | b'(' | b')' | b'.' | b';' | b'\\' | b'@' | b'$' => format!("\\{}", c as char),
        0x21..0x7F => (c as char).to_string(),
        _ => format!("\\{c:03}"),
    };
    labels.iter().map(|l| l.iter().map(|&c| esc(c)).collect::<String>() + ".").collect()
}

/// rdata at msg[off..off+len] with the compressed names in it expanded (RFC 1035's types and SRV)
fn rdata_expanded(msg: &[u8], off: usize, len: usize, rtype: u16) -> Option<Vec<u8>> {
    let end = off + len;
    // (fixed bytes before the names, names)
    let (fixed, names) = match rtype {
        // CNAME NS PTR DNAME MB MG MR
        5 | 2 | 12 | 39 | 7 | 8 | 9 => (0, 1),
        15 => (2, 1),
        33 => (6, 1),
        6 => (0, 2),
        _ => return Some(msg.get(off..end)?.to_vec()),
    };
    let mut out = msg.get(off..off + fixed).filter(|_| off + fixed <= end)?.to_vec();
    let mut o = off + fixed;
    for _ in 0..names {
        let (l, e) = read_name(msg, o).filter(|(_, e)| *e <= end)?;
        out.extend(labels_wire(&l));
        o = e;
    }
    out.extend_from_slice(msg.get(o..end)?);
    Some(out)
}

fn query_msg(id: u16, qname: &[u8], qtype: u16, edns: bool) -> Vec<u8> {
    // RD, one question, an OPT record with EDNS
    let mut m = [id.to_be_bytes(), [1, 0], [0, 1], [0, 0], [0, 0], [0, edns as u8]].concat();
    m.extend([qname, &qtype.to_be_bytes(), &[0, 1]].concat());
    if edns {
        // root owner, payload 1232, extended rcode / version / flags 0, no options
        m.extend([0, 0, 41, 0x04, 0xD0, 0, 0, 0, 0, 0, 0]);
    }
    m
}

enum Reply {
    NoError(Vec<Record>),
    NxDomain,
    /// YXDOMAIN: no records
    Empty,
    Truncated,
}

fn u16_at(m: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_be_bytes(m.get(o..o + 2)?.try_into().ok()?))
}

fn lower(l: &[Vec<u8>]) -> Vec<u8> {
    labels_wire(l).to_ascii_lowercase()
}

/// A reply for this query; None: another rcode, or one that does not parse or is not for this question
fn parse_reply(m: &[u8], id: u16, qname: &[u8], qtype: u16, tcp: bool) -> Option<Reply> {
    let flags = u16_at(m, 2)?;
    if u16_at(m, 0)? != id || flags & 0x8000 == 0 {
        return None;
    }
    if flags & 0x0200 != 0 && !tcp {
        return Some(Reply::Truncated);
    }
    let (qd, an) = (u16_at(m, 4)?, u16_at(m, 6)? as usize);
    let n = an + u16_at(m, 8)? as usize + u16_at(m, 10)? as usize;
    let mut o = 12;
    let mut questions = vec![];
    for _ in 0..qd {
        let (l, e) = read_name(m, o)?;
        questions.push((lower(&l), u16_at(m, e)?, u16_at(m, e + 2)?));
        o = e + 4;
    }
    let mut rcode = flags & 0xF;
    let mut rrs = vec![];
    for i in 0..n {
        let (l, e) = read_name(m, o)?;
        let (t, ttl, len) = (u16_at(m, e)?, u32::from_be_bytes(m.get(e + 4..e + 8)?.try_into().ok()?), u16_at(m, e + 8)? as usize);
        if e + 10 + len > m.len() {
            return None;
        }
        if t == T_OPT {
            rcode |= ((ttl >> 24) as u16) << 4;
        }
        if i < an {
            rrs.push((l, t, ttl, rdata_expanded(m, e + 10, len, t)?));
        }
        o = e + 10 + len;
    }
    // for this question (an error answer may come without one)
    let mine = questions.len() == 1 && questions[0] == (qname.to_ascii_lowercase(), qtype, 1);
    if !mine && !(questions.is_empty() && matches!(rcode, 1 | 2 | 4 | 5)) {
        return None;
    }
    match rcode {
        0 => {
            // rrsets in the order first seen (RRSIGs by the type they cover), duplicates once
            let mut sets: IndexMap<(Vec<u8>, u16, u16), Vec<Record>> = IndexMap::new();
            for (l, t, ttl, rd) in rrs {
                let set = sets.entry((lower(&l), t, if t == 46 { u16_at(&rd, 0).unwrap_or(0) } else { 0 })).or_default();
                let ttl = set.first().map_or(ttl, |r| r.ttl.min(ttl));
                set.iter_mut().for_each(|r| r.ttl = ttl);
                if !set.iter().any(|r| r.rdata == rd) {
                    let owner = set.first().map_or_else(|| name_text(&l), |r| r.owner.clone());
                    set.push(Record { owner, rtype: t, rdata: rd, ttl });
                }
            }
            Some(Reply::NoError(sets.into_values().flatten().collect()))
        }
        3 => Some(Reply::NxDomain),
        6 => Some(Reply::Empty),
        _ => None,
    }
}

fn rand16() -> u16 {
    std::collections::hash_map::RandomState::new().build_hasher().finish() as u16
}

fn ask(ns: IpAddr, msg: &[u8], timeout: Duration, tcp: bool) -> std::io::Result<Vec<u8>> {
    let (to, t) = (SocketAddr::new(ns, 53), timeout.max(Duration::from_millis(1)));
    if !tcp {
        let s = UdpSocket::bind(if ns.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
        s.connect(to)?;
        s.set_read_timeout(Some(t))?;
        s.send(msg)?;
        let mut buf = vec![0u8; 65535];
        let n = s.recv(&mut buf)?;
        buf.truncate(n);
        return Ok(buf);
    }
    let mut s = TcpStream::connect_timeout(&to, t)?;
    s.set_read_timeout(Some(t))?;
    s.set_write_timeout(Some(t))?;
    s.write_all(&[&(msg.len() as u16).to_be_bytes()[..], msg].concat())?;
    let mut l = [0u8; 2];
    s.read_exact(&mut l)?;
    let mut buf = vec![0u8; u16::from_be_bytes(l) as usize];
    s.read_exact(&mut buf)?;
    Ok(buf)
}

/// Resolves `name` / `qtype` (class IN, no search list)
pub fn resolve(conf: &Conf, name: &str, qtype: u16) -> Lookup {
    let none = Lookup::Records(vec![]);
    // the meta types (ANY, AXFR, OPT, ...) are not asked for
    let Some(qname) = name_to_wire(name).filter(|_| qtype != T_OPT && !(249..=255).contains(&qtype)) else { return none };
    let start = Instant::now();
    let mut servers = conf.nameservers.clone();
    if conf.rotate {
        let n = servers.len();
        servers.rotate_left(rand16() as usize % n.max(1));
    }
    let (mut round, mut backoff) = (servers.clone(), 0.1f64);
    loop {
        // a round over the servers left, then a pause before the next
        if round.is_empty() {
            if servers.is_empty() {
                return none;
            }
            round = servers.clone();
            std::thread::sleep(Duration::from_secs_f64(backoff));
            backoff = (backoff * 2.0).min(2.0);
        }
        let ns = round.remove(0);
        let mut tcp = false;
        loop {
            let left = LIFETIME - start.elapsed().as_secs_f64();
            if left <= 0.0 {
                return none;
            }
            let id = rand16();
            let r = ask(ns, &query_msg(id, &qname, qtype, conf.edns), Duration::from_secs_f64(left.min(conf.timeout)), tcp);
            match r.as_ref().map(|m| parse_reply(m, id, &qname, qtype, tcp)) {
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                Ok(Some(Reply::NoError(recs))) => return Lookup::Records(recs),
                Ok(Some(Reply::NxDomain)) => return Lookup::NxDomain,
                Ok(Some(Reply::Empty)) => return none,
                Ok(Some(Reply::Truncated)) => tcp = true,
                // a failed server or a bad answer: not asked again
                _ => {
                    servers.retain(|s| *s != ns);
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_to_wire() {
        let hex = |v: Option<Vec<u8>>| v.map(|v| crate::hex(&v));
        assert_eq!(hex(name_to_wire("ExAmple.com")).as_deref(), Some("074578416d706c6503636f6d00"));
        assert_eq!(hex(name_to_wire("a\\.b.c.")).as_deref(), Some("03612e62016300"));
        assert_eq!(hex(name_to_wire("\\065bc.d")).as_deref(), Some("03416263016400"));
        assert_eq!(hex(name_to_wire("")).as_deref(), Some("00"));
        assert_eq!(hex(name_to_wire(".")).as_deref(), Some("00"));
        assert_eq!(name_to_wire("a..b"), None);
        assert_eq!(name_to_wire(".a"), None);
        assert_eq!(name_to_wire(&"x".repeat(64)), None);
    }

    #[test]
    fn text_of_names() {
        assert_eq!(name_text(&[b"a.b".to_vec(), b"x y".to_vec(), b"com".to_vec()]), "a\\.b.x\\032y.com.");
        assert_eq!(name_text(&[]), ".");
    }

    #[test]
    fn reply_rrsets() {
        // www.a. CNAME b.a. (compressed), b.a. A x2 with TTLs 300 / 60, a duplicate, on question www.a. A
        let q = name_to_wire("www.a.").unwrap();
        let mut m = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 4, 0, 0, 0, 0];
        m.extend_from_slice(&q);
        m.extend_from_slice(&[0, 1, 0, 1]);
        // CNAME: owner ptr 12, rdata "b" + ptr to "a." (offset 16)
        m.extend_from_slice(&[0xC0, 12, 0, 5, 0, 1, 0, 0, 0, 100, 0, 4, 1, b'b', 0xC0, 16]);
        let b_at = (m.len() - 4) as u8;
        m.extend_from_slice(&[0xC0, b_at, 0, 1, 0, 1, 0, 0, 1, 44, 0, 4, 1, 2, 3, 4]);
        m.extend_from_slice(&[0xC0, b_at, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 5, 6, 7, 8]);
        m.extend_from_slice(&[0xC0, b_at, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 5, 6, 7, 8]);
        let Some(Reply::NoError(r)) = parse_reply(&m, 0x1234, &q, 1, false) else { panic!() };
        assert_eq!(r.len(), 3);
        assert_eq!((r[0].owner.as_str(), r[0].rtype, r[0].rdata.clone(), r[0].ttl), ("www.a.", 5, vec![1, b'b', 1, b'a', 0], 100));
        assert_eq!((r[1].owner.as_str(), r[1].ttl, r[2].ttl), ("b.a.", 60, 60));
        assert!(parse_reply(&m, 0x1235, &q, 1, false).is_none());
        m[2] |= 0x02; // TC
        assert!(matches!(parse_reply(&m, 0x1234, &q, 1, false), Some(Reply::Truncated)));
    }

    #[test]
    fn conf() {
        let c = read_conf("# x\nnameserver 127.0.0.53\noptions edns0 trust-ad timeout:3\nsearch a b\n").unwrap();
        assert_eq!(c.nameservers, vec!["127.0.0.53".parse::<IpAddr>().unwrap()]);
        assert!(c.edns);
        assert_eq!(c.timeout, 3.0);
        assert!(read_conf("search x\n").is_none());
    }
}
