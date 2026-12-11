//! The .xcresult bundle as Xcode 27.2 writes it (legacy commands format 3.60, storage "fileBacked2"), so that Apple's
//! xcresulttool reads it as one Xcode made. Format facts (measured on bundles Xcode 27.2 wrote):
//!
//! - Every object is Data/data.<id> (its stored bytes) and Data/refs.<id> (the ids it references). id = "0~" +
//!   base64url(BLAKE2b-512(R + stored)), padded, R being the refs file's entries (each 0x00 + the referenced object's
//!   64-byte digest): an object's id covers what it points to, a Merkle tree written leaves first.
//! - refs.<id>: a count, then per reference a length (65) and 0x00 + digest; counts and lengths DER-style (below 0x80
//!   one byte, else 0x80|n and n big-endian bytes). Typed objects list their refs sorted by id; directories in order.
//! - data.<id> is one zstd frame (content size in the header) or the raw bytes (incompressible payloads, tiny objects):
//!   xcresulttool tells them apart by zstd's magic.
//! - A typed object is `[` type fields `]`: type `T` + its typedef the first time the type is used in that blob, then
//!   `S<len>:Name`; typedef `[K2:_nV<len>:Name]`, with `K2:_s` + the supertype's typedef before `]`. Fields `K<len>:key`
//!   value, keys sorted; leaves `[<type>K2:_vV<len>:text]`; an Array is its type then its elements; a missing optional
//!   is left out; every <len> a UTF-8 byte length.
//! - Directories (diagnostics, coverage archives) are JSON listings [{"name", "type": 1 file | 2 dir}], their objects
//!   referenced in the same order.
use super::model::Summary;
use super::py_float;
use anyhow::{Context, Result};
use base64::Engine;
use blake2::Digest;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// A value of the result bundle's object graph
#[derive(Clone, Debug)]
pub enum Val {
    /// String, Int, Double, Bool, Date, URL, UInt8, Data: its type and text
    Leaf(&'static str, String),
    Obj(Obj),
    Arr(Vec<Val>),
    /// a reference: the object's id, its type
    Ref(String, Option<&'static str>),
}

#[derive(Clone, Debug)]
pub struct Obj {
    pub t: &'static str,
    pub f: Vec<(&'static str, Val)>,
}

impl Obj {
    pub fn get(&self, k: &str) -> Option<&Val> {
        self.f.iter().find(|(n, _)| *n == k).map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, k: &str) -> Option<&mut Val> {
        self.f.iter_mut().find(|(n, _)| *n == k).map(|(_, v)| v)
    }

    pub fn set(&mut self, k: &'static str, v: Val) {
        match self.get_mut(k) {
            Some(x) => *x = v,
            None => self.f.push((k, v)),
        }
    }

    pub fn remove(&mut self, k: &str) {
        self.f.retain(|(n, _)| *n != k);
    }

    /// a leaf field's text
    pub fn text(&self, k: &str) -> Option<&str> {
        match self.get(k) {
            Some(Val::Leaf(_, s)) => Some(s),
            _ => None,
        }
    }

    pub fn objs(&self, k: &str) -> Vec<&Obj> {
        match self.get(k) {
            Some(Val::Arr(v)) => v.iter().filter_map(Val::as_obj).collect(),
            _ => vec![],
        }
    }
}

impl Val {
    pub fn as_obj(&self) -> Option<&Obj> {
        match self {
            Val::Obj(o) => Some(o),
            _ => None,
        }
    }

    pub fn obj_mut(&mut self) -> &mut Obj {
        match self {
            Val::Obj(o) => o,
            _ => panic!("not an object"),
        }
    }
}

/// What a field's value can be given as: a value, or nothing (the field is left out)
pub trait Field {
    fn field(self) -> Option<Val>;
}

impl Field for Val {
    fn field(self) -> Option<Val> {
        Some(self)
    }
}

impl Field for Option<Val> {
    fn field(self) -> Option<Val> {
        self
    }
}

impl Field for Vec<Val> {
    fn field(self) -> Option<Val> {
        Some(Val::Arr(self))
    }
}

impl Field for Obj {
    fn field(self) -> Option<Val> {
        Some(Val::Obj(self))
    }
}

impl Field for Option<Obj> {
    fn field(self) -> Option<Val> {
        self.map(Val::Obj)
    }
}

/// A typed object: `o! { "Type", key = value, ... }`; a value that is None leaves its field out
#[macro_export]
macro_rules! xo {
    ($t:expr $(, $k:ident = $v:expr)* $(,)?) => {
        $crate::xctest::bundle::Val::Obj($crate::xctest::bundle::Obj { t: $t, f: vec![$((stringify!($k).trim_start_matches("r#"), $crate::xctest::bundle::Field::field($v))),*].into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect() })
    };
}
pub use crate::xo as o;

pub fn vs(x: impl Into<String>) -> Val {
    Val::Leaf("String", x.into())
}

pub fn vso(x: Option<impl Into<String>>) -> Option<Val> {
    x.map(vs)
}

pub fn vi(n: i64) -> Val {
    Val::Leaf("Int", n.to_string())
}

pub fn vd(x: f64) -> Val {
    Val::Leaf("Double", py_float(x))
}

pub fn vb(x: bool) -> Val {
    Val::Leaf("Bool", if x { "true" } else { "false" }.into())
}

/// A Date from a Unix time: local time with its offset, milliseconds, as Xcode writes them
pub fn vt(ts: f64) -> Val {
    let us = (ts * 1e6).round() as i64;
    let secs = us.div_euclid(1_000_000) as f64;
    let ms = us.rem_euclid(1_000_000) / 1000;
    Val::Leaf("Date", format!("{}.{ms:03}{}", super::strftime(secs, "%Y-%m-%dT%H:%M:%S", false), super::strftime(secs, "%z", false)))
}

pub fn vto(ts: Option<f64>) -> Option<Val> {
    ts.map(vt)
}

/// supertype chains, as Xcode's typedefs spell them
pub fn supers(name: &str) -> &'static [&'static str] {
    match name {
        "ActionTestMetadata" | "ActionTestSummary" | "ActionTestSummaryGroup" => &["ActionTestSummaryIdentifiableObject", "ActionAbstractTestSummary"],
        "ActionTestPlanRunSummary" | "ActionTestableSummary" => &["ActionAbstractTestSummary"],
        "ActivityLogCommandInvocationSection" | "ActivityLogMajorSection" | "ActivityLogUnitTestSection" => &["ActivityLogSection"],
        "TestFailureIssueSummary" => &["IssueSummary"],
        _ => &[],
    }
}

struct Encoder {
    seen: HashSet<&'static str>,
    refs: Vec<String>,
    out: Vec<u8>,
}

impl Encoder {
    fn lstr(&mut self, tag: u8, s: &str) {
        self.out.push(tag);
        self.out.extend_from_slice(format!("{}:", s.len()).as_bytes());
        self.out.extend_from_slice(s.as_bytes());
    }

    fn typedef(&mut self, chain: &[&str]) {
        self.out.extend_from_slice(b"[K2:_n");
        self.lstr(b'V', chain[0]);
        if chain.len() > 1 {
            self.out.extend_from_slice(b"K2:_s");
            self.typedef(&chain[1..]);
        }
        self.out.push(b']');
    }

    fn head(&mut self, name: &'static str) {
        if !self.seen.insert(name) {
            self.out.push(b'[');
            self.lstr(b'S', name);
            return;
        }
        self.out.extend_from_slice(b"[T");
        let chain: Vec<&str> = std::iter::once(name).chain(supers(name).iter().copied()).collect();
        self.typedef(&chain);
    }

    fn enc(&mut self, x: &Val) {
        match x {
            Val::Leaf(t, v) => {
                self.head(t);
                self.out.extend_from_slice(b"K2:_v");
                self.lstr(b'V', v);
                self.out.push(b']');
            }
            Val::Arr(v) => {
                self.head("Array");
                v.iter().for_each(|e| self.enc(e));
                self.out.push(b']');
            }
            Val::Ref(id, target) => {
                self.refs.push(id.clone());
                let r = o! { "Reference", id = vs(id.as_str()), targetType = target.map(|t| o! { "TypeDefinition", name = vs(t) }) };
                self.enc(&r);
            }
            Val::Obj(o) => {
                self.head(o.t);
                let mut f: Vec<&(&str, Val)> = o.f.iter().collect();
                f.sort_by_key(|(k, _)| *k);
                for (k, v) in f {
                    self.lstr(b'K', k);
                    self.enc(v);
                }
                self.out.push(b']');
            }
        }
    }
}

/// (bytes, referenced ids sorted) of a typed object
pub fn encode(x: &Val) -> (Vec<u8>, Vec<String>) {
    let mut e = Encoder { seen: HashSet::new(), refs: vec![], out: vec![] };
    e.enc(x);
    e.refs.sort();
    e.refs.dedup();
    (e.out, e.refs)
}

fn derlen(n: usize) -> Vec<u8> {
    if n < 0x80 {
        return vec![n as u8];
    }
    let b: Vec<u8> = n.to_be_bytes().into_iter().skip_while(|x| *x == 0).collect();
    std::iter::once(0x80 | b.len() as u8).chain(b).collect()
}

/// Data/: the objects, content-addressed
pub struct Store {
    dir: PathBuf,
    ids: HashSet<String>,
}

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE;

impl Store {
    pub fn new(bundle: &Path) -> Result<Store> {
        let dir = bundle.join("Data");
        std::fs::create_dir_all(&dir)?;
        Ok(Store { dir, ids: HashSet::new() })
    }

    pub fn put(&mut self, raw: &[u8], refs: &[String], squeeze: bool) -> Result<String> {
        let z = if squeeze && raw.len() > 32 { Some(zstd::bulk::compress(raw, 3)?) } else { None };
        let stored: &[u8] = z.as_deref().filter(|z| (z.len() as f64) < raw.len() as f64 * 0.95).unwrap_or(raw);
        let ents: Vec<Vec<u8>> = refs.iter().map(|r| std::iter::once(0u8).chain(B64.decode(&r[2..]).unwrap_or_default()).collect()).collect();
        let mut h = blake2::Blake2b512::new();
        ents.iter().for_each(|e| h.update(e));
        h.update(stored);
        let id = format!("0~{}", B64.encode(h.finalize()));
        if self.ids.insert(id.clone()) {
            std::fs::write(self.dir.join(format!("data.{id}")), stored)?;
            let mut r = derlen(ents.len());
            for e in &ents {
                r.extend(derlen(e.len()));
                r.extend(e);
            }
            std::fs::write(self.dir.join(format!("refs.{id}")), r)?;
        }
        Ok(id)
    }

    pub fn raw(&mut self, raw: &[u8]) -> Result<String> {
        self.put(raw, &[], true)
    }

    pub fn obj(&mut self, x: &Val) -> Result<String> {
        let (data, refs) = encode(x);
        self.put(&data, &refs, true)
    }

    /// A file's payload: (id, size); media and archives stored as they are
    pub fn file(&mut self, path: &Path) -> Result<(String, usize)> {
        let raw = std::fs::read(path).with_context(|| path.display().to_string())?;
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let squeeze = !["mp4", "mov", "jpg", "jpeg", "png", "heic", "gz", "zip"].contains(&ext.as_str());
        Ok((self.put(&raw, &[], squeeze)?, raw.len()))
    }

    /// A directory listing (entries: (name, is_dir, id)), sorted by name, as Xcode's JSON
    pub fn directory(&mut self, mut ents: Vec<(String, bool, String)>) -> Result<String> {
        ents.sort();
        let listing: Vec<String> = ents.iter().map(|(n, dir, _)| format!("{{\"name\":{},\"type\":{}}}", super::json_ascii(n), if *dir { 2 } else { 1 })).collect();
        let ids: Vec<String> = ents.into_iter().map(|(_, _, id)| id).collect();
        self.put(format!("[{}]", listing.join(",")).as_bytes(), &ids, true)
    }
}

fn info_plist(dir: &Path, root: &str) -> Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let mut d = plist::Dictionary::new();
    d.insert("dateCreated".into(), plist::Value::Date(std::time::SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(now)).unwrap_or(std::time::SystemTime::UNIX_EPOCH).into()));
    d.insert("directoryImportMode".into(), "concurrent".into());
    d.insert("externalLocations".into(), plist::Value::Array(vec![]));
    let mut r = plist::Dictionary::new();
    r.insert("hash".into(), root.into());
    d.insert("rootId".into(), r.into());
    let mut st = plist::Dictionary::new();
    st.insert("backend".into(), "fileBacked2".into());
    st.insert("compression".into(), "standard".into());
    d.insert("storage".into(), st.into());
    let mut v = plist::Dictionary::new();
    v.insert("major".into(), 3.into());
    v.insert("minor".into(), 60.into());
    d.insert("version".into(), v.into());
    plist::Value::Dictionary(d).to_file_xml(dir.join("Info.plist"))?;
    Ok(())
}

/// The bundle written in a sibling directory and renamed into place (an old bundle there replaced: only one)
fn staged(bundle: &Path, f: impl FnOnce(&Path, &Path) -> Result<String>) -> Result<String> {
    let path = PathBuf::from(bundle.to_string_lossy().trim_end_matches('/'));
    if let Ok(m) = std::fs::symlink_metadata(&path) {
        if m.is_dir() {
            anyhow::ensure!(path.to_string_lossy().ends_with(".xcresult") || path.join("Info.plist").is_file(), "{} is there and is not an .xcresult bundle", path.display());
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    let tmp = PathBuf::from(format!("{}.tmp-{}", path.display(), std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let fin = std::path::absolute(&path)?;
    let r = f(&tmp, &fin).and_then(|root| {
        info_plist(&tmp, &root)?;
        std::fs::rename(&tmp, &path)?;
        Ok(root)
    });
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    r
}

/// Writes a run (results.json's summary) as the .xcresult `bundle` (replaced if there), and its result stream when
/// the summary asks for one. products: where the run's products and .xctestrun are. The root object's id.
pub fn write(s: &Summary, bundle: &Path, products: Option<&Path>) -> Result<String> {
    staged(bundle, |tmp, fin| {
        let mut w = super::writer::Writer::new(s, tmp, products, fin)?;
        let root = w.write()?;
        if let (Some(p), true) = (&s.result_stream, w.stream.record.is_some()) {
            super::stream::write(&w, &root, Path::new(p))?;
        }
        Ok(root)
    })
}

/// One .xcresult of the same tests run on several devices (xcodebuild test with several -destination: an action per
/// device, as Xcode 27.2 writes it)
pub fn write_many(ss: &[Summary], bundle: &Path, products: Option<&Path>) -> Result<String> {
    staged(bundle, |tmp, fin| {
        let mut ws = vec![];
        for s in ss {
            let mut w = super::writer::Writer::new(s, tmp, products, fin)?;
            w.write()?;
            ws.push(w);
        }
        let parts: Vec<_> = ws.iter().map(|w| w.parts.clone().unwrap_or_default()).collect();
        let merge = |k: fn(&super::writer::Parts) -> &Val| merge_objects(parts.iter().map(k).collect());
        let root = o! {
            "ActionsInvocationRecord", metadataRef = Val::Ref(parts[0].meta.clone(), Some("ActionsInvocationMetadata")), metrics = merge(|p| &p.metrics), issues = merge(|p| &p.issues),
            actions = parts.iter().map(|p| p.action.clone()).collect::<Vec<_>>()
        };
        let st = &mut ws[0].st;
        st.obj(&root)
    })
}

/// ResultMetrics / ResultIssueSummaries of several runs as one: counts added, lists joined
fn merge_objects(objs: Vec<&Val>) -> Val {
    let mut out = objs[0].clone();
    let o = out.obj_mut();
    for x in &objs[1..] {
        for (k, v) in x.as_obj().into_iter().flat_map(|x| &x.f) {
            match (o.get_mut(k), v) {
                (Some(Val::Leaf("Int", cur)), Val::Leaf("Int", n)) => *cur = (cur.parse::<i64>().unwrap_or(0) + n.parse::<i64>().unwrap_or(0)).to_string(),
                (Some(Val::Arr(cur)), Val::Arr(n)) => cur.extend(n.iter().cloned()),
                (None, v) => o.f.push((k, v.clone())),
                _ => {}
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_encoding() {
        let x =
            o! { "ActionTestMetadata", name = vs("t()"), duration = vd(0.5), summaryRef = Val::Ref("0~AA".into(), Some("ActionTestSummary")), tags = Vec::<Val>::new(), missing = vso(None::<String>) };
        let (b, refs) = encode(&x);
        // (the Python writer's bytes for the same object)
        assert_eq!(String::from_utf8(b).unwrap(), "[T[K2:_nV18:ActionTestMetadataK2:_s[K2:_nV35:ActionTestSummaryIdentifiableObjectK2:_s[K2:_nV25:ActionAbstractTestSummary]]]K8:duration[T[K2:_nV6:Double]K2:_vV3:0.5]K4:name[T[K2:_nV6:String]K2:_vV3:t()]K10:summaryRef[T[K2:_nV9:Reference]K2:id[S6:StringK2:_vV4:0~AA]K10:targetType[T[K2:_nV14:TypeDefinition]K4:name[S6:StringK2:_vV17:ActionTestSummary]]]K4:tags[T[K2:_nV5:Array]]]");
        assert_eq!(refs, vec!["0~AA".to_string()]);
        assert_eq!(derlen(206), vec![0x81, 0xce]);
        assert_eq!(derlen(5), vec![5]);
    }
}
