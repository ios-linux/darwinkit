//! Xcode.xip read on Linux as a stream: it is several GB, so it is never held in memory or unpacked. A .xip and the
//! .pkg files in it are xar archives (a header, a zlib-compressed XML table of contents, then the heap); the .xip's
//! Content member and a package's Payload are pbzx streams (aar.rs) of an odc cpio archive. Everything is read forward
//! only, so XcodeSystemResources.pkg is walked in place inside the .xip's cpio.
use crate::aar::{skip, Pbzx};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::io::{Cursor, Read};
use std::path::Path;

/// The package CoreSimulator and the simulator device types are installed from (a path in Xcode.app)
pub const SYSTEM_RESOURCES: &str = "Contents/Resources/Packages/XcodeSystemResources.pkg";

#[derive(Deserialize)]
struct Xar {
    toc: Dir,
}

#[derive(Deserialize)]
struct Dir {
    #[serde(default)]
    file: Vec<File>,
}

#[derive(Deserialize)]
struct File {
    name: String,
    data: Option<Data>,
}

#[derive(Deserialize)]
struct Data {
    offset: u64,
    length: u64,
    encoding: Option<Encoding>,
}

#[derive(Deserialize)]
struct Encoding {
    #[serde(rename = "@style")]
    style: String,
}

/// The data of the first of `names` (top-level members) that a xar archive read from `r`'s start has, decompressed
/// (pbzx, zlib / gzip, or as stored); `r` is read forward to it
fn member<'a>(mut r: impl Read + 'a, names: &[&'static str]) -> Result<(&'static str, Box<dyn Read + 'a>)> {
    let mut h = [0u8; 28];
    r.read_exact(&mut h).context("not a .xip / .pkg (xar) archive")?;
    ensure!(&h[..4] == b"xar!", "not a .xip / .pkg (xar) archive");
    let hsize = u16::from_be_bytes([h[4], h[5]]) as u64;
    skip(&mut r, hsize.saturating_sub(28))?;
    let toc_len = u64::from_be_bytes(h[8..16].try_into()?);
    ensure!(toc_len <= 64 << 20, "the table of contents ({toc_len} bytes) is too large");
    let mut toc = vec![0u8; toc_len as usize];
    r.read_exact(&mut toc)?;
    let mut xml = String::new();
    flate2::read::ZlibDecoder::new(&toc[..]).read_to_string(&mut xml).context("the table of contents doesn't decompress")?;
    let toc: Xar = quick_xml::de::from_str(&xml).context("the table of contents doesn't parse")?;
    let (name, d) = names.iter().find_map(|n| toc.toc.file.iter().find(|f| f.name == *n).and_then(|f| f.data.as_ref()).map(|d| (*n, d))).with_context(|| format!("no {} in it", names.join(" or ")))?;
    // the heap starts right after the table of contents
    skip(&mut r, d.offset)?;
    let mut data = r.take(d.length);
    let mut head = [0u8; 4];
    data.read_exact(&mut head)?;
    let data = Cursor::new(head).chain(data);
    Ok((
        name,
        match &head {
            b"pbzx" => Box::new(Pbzx::new(data)?),
            [0x1f, 0x8b, ..] => Box::new(flate2::read::GzDecoder::new(data)),
            _ if d.encoding.as_ref().is_some_and(|e| e.style.contains("gzip")) => Box::new(flate2::read::ZlibDecoder::new(data)),
            _ => Box::new(data),
        },
    ))
}

/// A member of a cpio archive
pub struct Entry {
    /// its path: in a .xip as in Xcode.app ("Contents/..."), in a package as installed ("Library/...")
    pub name: String,
    pub mode: u32,
    pub size: u64,
}

/// An odc ("070707") cpio archive read forward; it reads as the current member's data
pub struct Cpio<R> {
    r: R,
    left: u64,
}

impl<R: Read> Cpio<R> {
    pub fn new(r: R) -> Self {
        Cpio { r, left: 0 }
    }

    /// The next member (what is left of the previous one's data skipped); None after the last
    pub fn next_entry(&mut self) -> Result<Option<Entry>> {
        #[cfg(unix)]
        crate::cancel::check()?;
        skip(&mut self.r, std::mem::take(&mut self.left))?;
        let mut h = [0u8; 76];
        self.r.read_exact(&mut h).context("the cpio archive ended early")?;
        ensure!(&h[..6] == b"070707", "not an odc cpio archive");
        let oct = |a: usize, b: usize| std::str::from_utf8(&h[a..b]).ok().and_then(|s| u64::from_str_radix(s, 8).ok()).context("a damaged cpio header");
        let (mode, nsize, size) = (oct(18, 24)? as u32, oct(59, 65)? as usize, oct(65, 76)?);
        let mut name = vec![0u8; nsize];
        self.r.read_exact(&mut name)?;
        name.pop();
        let name = String::from_utf8_lossy(&name).into_owned();
        if name == "TRAILER!!!" {
            return Ok(None);
        }
        self.left = size;
        Ok(Some(Entry { name, mode, size }))
    }
}

impl<R: Read> Read for Cpio<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = out.len().min(self.left as usize);
        let n = self.r.read(&mut out[..n])?;
        if n == 0 && self.left > 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Sees a cpio member and reads what it wants of its data; false ends the walk
pub type Visit<'a> = &'a mut dyn FnMut(&Entry, &mut dyn Read) -> Result<bool>;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// an Xcode .xip (its Content)
    Xip,
    /// an installer package (its Payload)
    Pkg,
}

fn walk_cpio(r: impl Read, kind: Kind, f: Visit) -> Result<()> {
    let mut c = Cpio::new(r);
    while let Some(mut e) = c.next_entry()? {
        let n = e.name.strip_prefix("./").unwrap_or(&e.name);
        // Xcode.app/Contents/... -> Contents/...
        let n = match n.split_once('/') {
            Some((app, rest)) if kind == Kind::Xip && app.ends_with(".app") => rest,
            _ => n,
        };
        e.name = n.to_string();
        if !f(&e, &mut c)? {
            break;
        }
    }
    Ok(())
}

/// Walks a .xip's or a .pkg's cpio archive until `f` says stop
pub fn walk(path: &Path, f: Visit) -> Result<Kind> {
    let file = std::fs::File::open(path).with_context(|| path.display().to_string())?;
    let (name, data) = member(std::io::BufReader::with_capacity(1 << 20, file), &["Content", "Payload"]).with_context(|| path.display().to_string())?;
    let kind = if name == "Content" { Kind::Xip } else { Kind::Pkg };
    walk_cpio(data, kind, f)?;
    Ok(kind)
}

/// Walks a package's Payload from the package's data (e.g. a member of a .xip being walked)
pub fn walk_pkg(r: &mut dyn Read, f: Visit) -> Result<()> {
    let (_, data) = member(r, &["Payload"])?;
    walk_cpio(data, Kind::Pkg, f)
}

/// Walks XcodeSystemResources.pkg's Payload (`pkg`) from an Xcode.xip or that package itself. In a .xip, `rest` sees
/// the other members and says whether it wants more; the walk ends once the package is read and `rest` is done.
pub fn system_resources(path: &Path, pkg: Visit, rest: Visit) -> Result<()> {
    let (mut found, mut more) = (false, true);
    let kind = walk(path, &mut |e, r| {
        if found || e.name != SYSTEM_RESOURCES {
            more = more && rest(e, r)?;
        } else {
            walk_pkg(r, pkg).with_context(|| SYSTEM_RESOURCES)?;
            found = true;
        }
        Ok(!found || more)
    });
    match kind {
        // a package given: its own Payload
        Ok(Kind::Pkg) => walk(path, pkg).map(drop),
        Ok(Kind::Xip) if !found => anyhow::bail!("{}: no {SYSTEM_RESOURCES} in it", path.display()),
        r => r.map(drop),
    }
}

/// Xcode's Contents/version.plist out of an Xcode.xip (ship builds stamp DTXcode / DTXcodeBuild from it), and its
/// "CFBundleShortVersionString ProductBuildVersion"
pub fn version_plist(xip: &Path) -> Result<(Vec<u8>, String)> {
    let mut found = None;
    walk(xip, &mut |e, r| {
        if e.name == "Contents/version.plist" {
            ensure!(e.size <= 1 << 20, "version.plist is too large");
            found = Some(read_all(r)?);
        }
        Ok(found.is_none())
    })?;
    let b = found.with_context(|| format!("{}: no Xcode.app/Contents/version.plist", xip.display()))?;
    let d: plist::Dictionary = plist::from_bytes(&b).context("version.plist is not a property list")?;
    let get = |k: &str| d.get(k).and_then(|v| v.as_string()).unwrap_or("").to_string();
    let version = format!("{} {}", get("CFBundleShortVersionString"), get("ProductBuildVersion"));
    Ok((b, version))
}

/// Xcode's SiriSSUKitModel resources (the App Shortcuts phrase lists ship builds train with) out of an Xcode.xip into
/// DEST; false when the .xip has none
pub fn siri_ssu(xip: &Path, dest: &Path) -> Result<bool> {
    const DIR: &str = "Contents/Frameworks/SiriSSUKitModel.framework/Versions/A/Resources";
    let mut found = false;
    walk(xip, &mut |e, r| {
        let Some(rel) = e.name.strip_prefix(DIR).filter(|r| r.is_empty() || r.starts_with('/')) else { return Ok(true) };
        found = true;
        let to = crate::safepath::join(dest, rel.trim_start_matches('/'))?;
        match e.mode & 0o170000 {
            0o040000 => std::fs::create_dir_all(&to)?,
            0o100000 => {
                crate::safepath::create_parent(&to)?;
                std::io::copy(r, &mut crate::safepath::create_file(&to)?)?;
            }
            _ => {}
        }
        Ok(true)
    })?;
    Ok(found)
}

/// All of a member's data
pub fn read_all(r: &mut dyn Read) -> Result<Vec<u8>> {
    let mut b = vec![];
    r.read_to_end(&mut b)?;
    Ok(b)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    /// An odc cpio archive of (name, mode, data)
    pub fn cpio(members: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut v = vec![];
        for (name, mode, data) in members.iter().copied().chain([("TRAILER!!!", 0, &b""[..])]) {
            write!(v, "070707{:06o}{:06o}{:06o}{:06o}{:06o}{:06o}{:06o}{:011o}{:06o}{:011o}", 0, 1, mode, 0, 0, 1, 0, 0, name.len() + 1, data.len()).unwrap();
            v.extend_from_slice(name.as_bytes());
            v.push(0);
            v.extend_from_slice(data);
        }
        v
    }

    /// A pbzx stream of `data` in chunks of `chunk` bytes, xz-compressed or stored
    pub fn pbzx(data: &[u8], chunk: usize) -> Vec<u8> {
        let mut v = b"pbzx".to_vec();
        v.extend_from_slice(&(chunk as u64).to_be_bytes());
        for (i, c) in data.chunks(chunk).enumerate() {
            let mut z = vec![];
            if i % 2 == 0 {
                liblzma::read::XzEncoder::new(c, 6).read_to_end(&mut z).unwrap();
            } else {
                z = c.to_vec();
            }
            v.extend_from_slice(&(c.len() as u64).to_be_bytes());
            v.extend_from_slice(&(z.len() as u64).to_be_bytes());
            v.extend_from_slice(&z);
        }
        v
    }

    /// A xar archive with these top-level members (stored as given), after a 20-byte checksum in the heap
    pub fn xar(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut heap = vec![0u8; 20];
        let mut files = String::new();
        for (i, (name, data)) in members.iter().enumerate() {
            files += &format!(
                r#"<file id="{}"><data><length>{}</length><offset>{}</offset><size>{}</size><encoding style="application/octet-stream"/></data><name>{name}</name><type>file</type></file>"#,
                i + 1,
                data.len(),
                heap.len(),
                data.len()
            );
            heap.extend_from_slice(data);
        }
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><xar><toc><checksum style="sha1"><offset>0</offset><size>20</size></checksum><creation-time>2026-12-03T00:00:00</creation-time>{files}</toc></xar>"#
        );
        let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default());
        z.write_all(xml.as_bytes()).unwrap();
        let z = z.finish().unwrap();
        let mut v = b"xar!".to_vec();
        v.extend_from_slice(&28u16.to_be_bytes());
        v.extend_from_slice(&1u16.to_be_bytes());
        v.extend_from_slice(&(z.len() as u64).to_be_bytes());
        v.extend_from_slice(&(xml.len() as u64).to_be_bytes());
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&z);
        v.extend_from_slice(&heap);
        v
    }

    /// A synthetic Xcode.xip: `app` (Xcode.app's members) plus XcodeSystemResources.pkg holding `pkg`
    pub fn xip(app: &[(&str, u32, &[u8])], pkg: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let pkg = xar(&[("Bom", b"bom"), ("Payload", &pbzx(&cpio(pkg), 64))]);
        let pkg_name = format!("./Xcode.app/{SYSTEM_RESOURCES}");
        let mut all: Vec<(&str, u32, &[u8])> = vec![("./Xcode.app", 0o40755, b"")];
        all.extend(app.iter().map(|m| (m.0, m.1, m.2)));
        all.push((&pkg_name, 0o100644, &pkg));
        let content = pbzx(&cpio(&all), 100);
        xar(&[("Metadata", b"<plist/>"), ("Content", &content)])
    }

    fn names(path: &Path) -> (Kind, Vec<(String, u32, Vec<u8>)>) {
        let mut v = vec![];
        let k = walk(path, &mut |e, r| {
            v.push((e.name.clone(), e.mode, read_all(r)?));
            Ok(true)
        })
        .unwrap();
        (k, v)
    }

    #[test]
    fn cpio_reads_members_and_skips_unread_data() {
        let a = cpio(&[("./a", 0o100644, b"hello"), ("./d", 0o40755, b""), ("./b", 0o120777, b"a")]);
        let mut c = Cpio::new(&a[..]);
        let e = c.next_entry().unwrap().unwrap();
        assert_eq!((e.name.as_str(), e.mode, e.size), ("./a", 0o100644, 5));
        // a's data left unread
        assert_eq!(c.next_entry().unwrap().unwrap().name, "./d");
        let e = c.next_entry().unwrap().unwrap();
        assert_eq!(read_all(&mut c).unwrap(), b"a");
        assert_eq!(e.mode & 0o170000, 0o120000);
        assert!(c.next_entry().unwrap().is_none());
        // newc, and an archive cut short (no trailer)
        assert!(Cpio::new(&b"070701"[..]).next_entry().is_err());
        let mut c = Cpio::new(&a[..a.len() - 30]);
        assert!((0..4).try_for_each(|_| c.next_entry().map(drop)).is_err());
    }

    #[test]
    fn pbzx_chunks_xz_and_stored() {
        let data: Vec<u8> = (0..1000u32).flat_map(|i| i.to_le_bytes()).collect();
        let mut out = vec![];
        Pbzx::new(&pbzx(&data, 300)[..]).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn xip_and_pkg_walked_in_one_pass() {
        let dir = std::env::temp_dir().join(format!("x86sim-xip-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("Xcode.xip");
        std::fs::write(&p, xip(&[("./Xcode.app/Contents/version.plist", 0o100644, b"v")], &[("./Library/x", 0o100755, b"xx")])).unwrap();
        let (k, v) = names(&p);
        assert_eq!(k, Kind::Xip);
        assert_eq!(v[1], ("Contents/version.plist".to_string(), 0o100644, b"v".to_vec()));
        assert_eq!(v[2].0, SYSTEM_RESOURCES);
        let (mut inner, mut rest) = (vec![], vec![]);
        system_resources(
            &p,
            &mut |e, r| {
                inner.push((e.name.clone(), read_all(r)?));
                Ok(true)
            },
            &mut |e, _| {
                rest.push(e.name.clone());
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(inner, [("Library/x".to_string(), b"xx".to_vec())]);
        assert_eq!(rest, ["Xcode.app", "Contents/version.plist"]);
        // the package on its own
        let pkg = dir.join("x.pkg");
        std::fs::write(&pkg, xar(&[("Payload", &pbzx(&cpio(&[("./Library/x", 0o100644, b"y")]), 64))])).unwrap();
        assert_eq!(names(&pkg), (Kind::Pkg, vec![("Library/x".to_string(), 0o100644, b"y".to_vec())]));
        std::fs::write(&pkg, b"not xar at all, longer than a header").unwrap();
        assert!(walk(&pkg, &mut |_, _| Ok(true)).is_err());
        // Xcode's version
        let vp = br#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>27.2</string><key>ProductBuildVersion</key><string>27C5</string></dict></plist>"#;
        std::fs::write(&p, xip(&[("./Xcode.app/Contents/version.plist", 0o100644, vp)], &[])).unwrap();
        assert_eq!(version_plist(&p).unwrap(), (vp.to_vec(), "27.2 27C5".to_string()));
        std::fs::write(&p, xip(&[("./Xcode.app/Contents/Info.plist", 0o100644, vp)], &[])).unwrap();
        assert!(version_plist(&p).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
