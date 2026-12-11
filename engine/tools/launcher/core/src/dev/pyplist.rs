//! Property lists laid out byte for byte as Python's plistlib writes them (keys sorted; in binary, equal strings and
//! numbers shared, containers and UIDs shared only when they are the same object): the bytes momc and xcstringstool
//! wrote before the port, which Swift Build copies into app bundles
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub enum V {
    Str(String),
    Int(i64),
    Real(f64),
    Bool(bool),
    Data(Vec<u8>),
    /// A UID; values with the same `Some(identity)` are one object
    Uid(u64, Option<usize>),
    Array(Vec<V>),
    Dict(Vec<(String, V)>),
}

/// What plistlib shares one object for: equal scalars (by type and value), and the same UID object
#[derive(PartialEq, Eq, Hash)]
enum Key<'a> {
    Str(&'a str),
    Int(i64),
    Real(u64),
    Bool(bool),
    Data(&'a [u8]),
    Uid(usize),
}

fn key(v: &V) -> Option<Key<'_>> {
    Some(match v {
        V::Str(s) => Key::Str(s),
        V::Int(i) => Key::Int(*i),
        V::Real(f) if !f.is_nan() => Key::Real(if *f == 0.0 { 0 } else { f.to_bits() }),
        V::Bool(b) => Key::Bool(*b),
        V::Data(d) => Key::Data(d),
        V::Uid(_, Some(id)) => Key::Uid(*id),
        _ => return None,
    })
}

fn sorted(d: &[(String, V)]) -> Vec<&(String, V)> {
    let mut v: Vec<_> = d.iter().collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[derive(Default)]
struct Walk<'a> {
    objs: Vec<&'a V>,
    keys: Vec<Option<&'a str>>,
    shared: HashMap<Key<'a>, usize>,
    own: HashMap<*const V, usize>,
}

impl<'a> Walk<'a> {
    fn num(&self, v: &V) -> usize {
        key(v).map_or_else(|| self.own[&(v as *const V)], |k| self.shared[&k])
    }

    /// plistlib's _flatten: the value, then (for a dict) its keys, then its children
    fn flatten(&mut self, v: &'a V) {
        let n = self.objs.len();
        match key(v) {
            Some(k) if self.shared.contains_key(&k) => return,
            Some(k) => self.shared.insert(k, n),
            None => self.own.insert(v as *const V, n),
        };
        self.objs.push(v);
        self.keys.push(None);
        match v {
            V::Array(a) => a.iter().for_each(|x| self.flatten(x)),
            V::Dict(d) => {
                let items = sorted(d);
                for (k, _) in &items {
                    if !self.shared.contains_key(&Key::Str(k)) {
                        self.shared.insert(Key::Str(k), self.objs.len());
                        self.objs.push(v);
                        self.keys.push(Some(k));
                    }
                }
                items.into_iter().for_each(|(_, x)| self.flatten(x));
            }
            _ => {}
        }
    }
}

fn size_of(n: u64) -> usize {
    match n {
        n if n < 1 << 8 => 1,
        n if n < 1 << 16 => 2,
        n if n < 1 << 32 => 4,
        _ => 8,
    }
}

fn be(n: u64, size: usize) -> impl Iterator<Item = u8> {
    n.to_be_bytes().into_iter().skip(8 - size)
}

fn write_size(out: &mut Vec<u8>, token: u8, n: usize) {
    if n < 15 {
        out.push(token | n as u8);
    } else {
        out.push(token | 0xF);
        let s = size_of(n as u64);
        out.push(0x10 | s.trailing_zeros() as u8);
        out.extend(be(n as u64, s));
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    if s.is_ascii() {
        write_size(out, 0x50, s.len());
        out.extend(s.as_bytes());
    } else {
        let u: Vec<u16> = s.encode_utf16().collect();
        write_size(out, 0x60, u.len());
        u.iter().for_each(|c| out.extend(c.to_be_bytes()));
    }
}

/// plistlib.dumps(v, fmt=FMT_BINARY)
pub fn binary(v: &V) -> Vec<u8> {
    let mut w = Walk::default();
    w.flatten(v);
    let rs = size_of(w.objs.len() as u64);
    let mut out = b"bplist00".to_vec();
    let mut offsets = vec![];
    for (obj, k) in w.objs.iter().zip(&w.keys) {
        offsets.push(out.len() as u64);
        if let Some(k) = k {
            write_str(&mut out, k);
            continue;
        }
        match obj {
            V::Str(s) => write_str(&mut out, s),
            V::Bool(b) => out.push(if *b { 9 } else { 8 }),
            V::Int(i) if *i < 0 => {
                out.push(0x13);
                out.extend(i.to_be_bytes());
            }
            V::Int(i) => {
                let s = size_of(*i as u64);
                out.push(0x10 | s.trailing_zeros() as u8);
                out.extend(be(*i as u64, s));
            }
            V::Real(r) => {
                out.push(0x23);
                out.extend(r.to_be_bytes());
            }
            V::Data(d) => {
                write_size(&mut out, 0x40, d.len());
                out.extend(d);
            }
            V::Uid(u, _) => {
                let s = size_of(*u);
                out.push(0x80 | (s as u8 - 1));
                out.extend(be(*u, s));
            }
            V::Array(a) => {
                write_size(&mut out, 0xA0, a.len());
                a.iter().for_each(|x| out.extend(be(w.num(x) as u64, rs)));
            }
            V::Dict(d) => {
                let items = sorted(d);
                write_size(&mut out, 0xD0, items.len());
                items.iter().for_each(|(k, _)| out.extend(be(w.shared[&Key::Str(k)] as u64, rs)));
                items.iter().for_each(|(_, x)| out.extend(be(w.num(x) as u64, rs)));
            }
        }
    }
    let table = out.len() as u64;
    let os = size_of(table);
    offsets.iter().for_each(|o| out.extend(be(*o, os)));
    out.extend([0, 0, 0, 0, 0, 0, os as u8, rs as u8]);
    out.extend((w.objs.len() as u64).to_be_bytes());
    out.extend(0u64.to_be_bytes());
    out.extend(table.to_be_bytes());
    out
}

/// plistlib.dumps(v) (XML); None where plistlib raises (control characters in a string)
pub fn xml(v: &V) -> Option<Vec<u8>> {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n",
    );
    xml_value(v, 0, &mut out)?;
    out.push_str("</plist>\n");
    Some(out.into_bytes())
}

fn escape(s: &str) -> Option<String> {
    if s.chars().any(|c| (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r')) {
        return None;
    }
    Some(s.replace("\r\n", "\n").replace('\r', "\n").replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))
}

fn xml_value(v: &V, depth: usize, out: &mut String) -> Option<()> {
    use std::fmt::Write;
    let ind = "\t".repeat(depth);
    let _ = match v {
        V::Str(s) => writeln!(out, "{ind}<string>{}</string>", escape(s)?),
        V::Int(i) => writeln!(out, "{ind}<integer>{i}</integer>"),
        V::Real(r) => writeln!(out, "{ind}<real>{}</real>", super::py::repr_f64(*r)),
        V::Bool(b) => writeln!(out, "{ind}<{b}/>"),
        V::Dict(d) if d.is_empty() => writeln!(out, "{ind}<dict/>"),
        V::Dict(d) => {
            let _ = writeln!(out, "{ind}<dict>");
            for (k, x) in sorted(d) {
                let _ = writeln!(out, "{ind}\t<key>{}</key>", escape(k)?);
                xml_value(x, depth + 1, out)?;
            }
            writeln!(out, "{ind}</dict>")
        }
        V::Array(a) if a.is_empty() => writeln!(out, "{ind}<array/>"),
        V::Array(a) => {
            let _ = writeln!(out, "{ind}<array>");
            for x in a {
                xml_value(x, depth + 1, out)?;
            }
            writeln!(out, "{ind}</array>")
        }
        V::Data(_) | V::Uid(..) => return None,
    };
    Some(())
}
