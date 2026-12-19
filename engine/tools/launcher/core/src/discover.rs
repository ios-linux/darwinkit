//! Static discovery: every chunk source (one per dyld-cache dylib and per placed non-cache Mach-O) with its code
//! ranges at run-time addresses, its identity (Mach-O UUID, or size+mtime) and its function entries.
use crate::dyldcache::Cache;
use crate::hex;
use crate::macho::{function_entries, FileImage, Header, CPU_TYPE_ARM64};
use anyhow::{Context, Result};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub enum Kind {
    /// a dylib of the dyld shared cache (system tier)
    Cache,
    /// a placed Mach-O of the runtime (system tier)
    Placed,
    /// a placed app executable from a device's Containers/ (app tier)
    App,
}

#[derive(Debug, Clone)]
pub struct Source {
    /// unique chunk name: the install name (cache) or the placement key (placed files)
    pub name: String,
    pub kind: Kind,
    /// identity of the library's bytes: Mach-O UUID, else size:mtime
    pub ident: String,
    /// run-time load address (cache address or placement slot)
    pub addr: u64,
    /// code ranges at run-time addresses
    pub ranges: Vec<(u64, u64)>,
    pub code_bytes: u64,
}

/// One line of placement.txt: "addr slot fsize mtime key".
#[derive(Debug, Clone)]
pub struct Placement {
    pub addr: u64,
    pub slot: u64,
    pub fsize: u64,
    pub mtime: u64,
    pub key: String,
}

pub fn read_placement(path: &Path) -> Vec<Placement> {
    let Ok(s) = std::fs::read_to_string(path) else { return vec![] };
    s.lines()
        .filter_map(|l| {
            let mut it = l.splitn(5, ' ');
            let addr = u64::from_str_radix(it.next()?, 16).ok()?;
            let slot = u64::from_str_radix(it.next()?, 16).ok()?;
            let fsize = it.next()?.parse().ok()?;
            let mtime = it.next()?.parse().ok()?;
            let key = it.next()?.trim().to_string();
            (!key.is_empty()).then_some(Placement { addr, slot, fsize, mtime, key })
        })
        .collect()
}

pub fn cache_sources(cache: &Cache) -> Vec<Source> {
    cache
        .images
        .iter()
        .filter_map(|img| {
            let h = cache.header(img)?;
            let ranges = h.code_ranges();
            let code_bytes = ranges.iter().map(|r| r.1 - r.0).sum();
            Some(Source {
                name: img.path.clone(),
                kind: Kind::Cache,
                ident: h.uuid.map(|u| hex(&u)).unwrap_or_else(|| format!("addr:{:x}", img.addr)),
                addr: img.addr,
                ranges,
                code_bytes,
            })
        })
        .collect()
}

/// Entries of a cache source (function starts, symbols, unwind info), run-time addresses.
pub fn cache_entries(cache: &Cache, src: &Source) -> Vec<u64> {
    cache.images.iter().find(|i| i.path == src.name).and_then(|i| cache.header(i)).map(|h| function_entries(&h, cache)).unwrap_or_default()
}

/// True for app-tier placement keys: legacy per-container `Containers/...` or UUID-deduplicated `app/<uuid>/<rel>`.
pub fn is_app_key(key: &str) -> bool {
    key.starts_with("Containers/") || key.starts_with("app/")
}

/// Parses a UUID-deduplicated app placement key `app/<32-hex-uuid>/<rel>` into `(uuid_hex, rel)`.
pub fn parse_app_uuid_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix("app/")?;
    let (uuid, rel) = rest.split_once('/')?;
    (uuid.len() == 32 && uuid.bytes().all(|b| b.is_ascii_hexdigit()) && !rel.is_empty()).then_some((uuid, rel))
}

/// Parses the arm64 Mach-O header of `path` (thin or fat slice) without reading the whole binary.
pub fn read_arm64_header(path: &Path) -> Option<Header> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = |off: u64| -> Option<Vec<u8>> {
        f.seek(std::io::SeekFrom::Start(off)).ok()?;
        let mut b = Vec::with_capacity(1 << 16);
        (&mut f).take(1 << 16).read_to_end(&mut b).ok()?;
        Some(b)
    };
    let mut b = head(0)?;
    if b.starts_with(&[0xca, 0xfe, 0xba, 0xbe]) {
        let be = |o: usize| b.get(o..o + 4).map(|x| u32::from_be_bytes(x.try_into().unwrap()));
        let off = (0..be(4)? as usize)
            .map(|i| 8 + 20 * i)
            .map_while(|e| Some((be(e)?, be(e + 8)?)))
            .find(|(ct, _)| *ct == CPU_TYPE_ARM64)?
            .1;
        b = head(off as u64)?;
    }
    Header::parse(&b)
}

/// Returns the lowercase 32-hex `LC_UUID` of the arm64 Mach-O at `path`, if present.
pub fn macho_uuid_hex(path: &Path) -> Option<String> {
    read_arm64_header(path)?.uuid.map(|u| hex(&u))
}

/// Finds `<data_dir>/Containers/Bundle/Application/<any-container>/<rel>` whose size and `LC_UUID` match.
pub fn find_app_file(data_dir: &Path, uuid_hex: &str, rel: &str, fsize: u64) -> Option<PathBuf> {
    let apps = data_dir.join("Containers/Bundle/Application");
    let rd = std::fs::read_dir(&apps).ok()?;
    for e in rd.flatten() {
        let candidate = e.path().join(rel);
        let Ok(md) = std::fs::metadata(&candidate) else { continue };
        if !md.is_file() || md.len() != fsize {
            continue;
        }
        if macho_uuid_hex(&candidate).as_deref() == Some(uuid_hex) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve a placement key to the file: runtime keys under RuntimeRoot/, app keys (`Containers/...` or
/// `app/<uuid>/<rel>`) under the device's data dir.
pub fn placed_path(p: &Placement, runtime_root: &Path, device: Option<&Path>) -> Option<PathBuf> {
    if let Some((uuid_hex, rel)) = parse_app_uuid_key(&p.key) {
        device.and_then(|d| find_app_file(&d.join("data"), uuid_hex, rel, p.fsize))
    } else if p.key.starts_with("Containers/") {
        device.map(|d| d.join("data").join(&p.key))
    } else {
        Some(runtime_root.join(&p.key))
    }
}

pub struct PlacedFile {
    pub source: Source,
    pub path: PathBuf,
}

/// A placed file as a chunk source (None if missing, changed since placement, or not arm64 Mach-O).
pub fn placed_source(p: &Placement, path: &Path) -> Result<Option<PlacedFile>> {
    let Ok(md) = std::fs::metadata(path) else { return Ok(None) };
    use std::os::unix::fs::MetadataExt;
    let uuid_key = parse_app_uuid_key(&p.key);
    if uuid_key.is_some() {
        if md.len() != p.fsize {
            return Ok(None);
        }
    } else if md.len() != p.fsize || md.mtime() as u64 != p.mtime {
        return Ok(None); // libarm64jit would not place it either
    }
    // #417: app identity needs full-file content hash; runtime placements only need the Mach-O header
    let is_app = is_app_key(&p.key);
    let ctx = || format!("reading {}", path.display());
    let data = is_app.then(|| std::fs::read(path)).transpose().with_context(ctx)?;
    let header = match data.as_deref() {
        Some(bytes) => FileImage::parse(bytes).map(|img| img.header),
        None => std::fs::File::open(path).and_then(crate::macho::read_header).with_context(ctx)?,
    };
    let Some(header) = header else { return Ok(None) };
    if let Some((want_uuid, _)) = uuid_key {
        if header.uuid.map(|u| hex(&u)).as_deref() != Some(want_uuid) {
            return Ok(None);
        }
    }
    // 2026-11-29: a test bundle's .dSYM DWARF file (MH_DSYM) is placed when something maps it (symbolication), and
    // its __TEXT sections keep the code flags with no bytes: every update's builder failed on it, twice. By file type,
    // not by path: no code to translate in anything dyld does not load and run
    if !header.is_loadable() {
        return Ok(None);
    }
    let base = header.base();
    let ranges: Vec<(u64, u64)> = header.code_ranges().iter().map(|&(lo, hi)| (p.addr + lo - base, p.addr + hi - base)).collect();
    let code_bytes = ranges.iter().map(|r| r.1 - r.0).sum();
    let mut ident = header.uuid.map(|u| hex(&u)).unwrap_or_else(|| format!("{}:{}", p.fsize, p.mtime));
    if let Some(data) = data {
        // Speed 31: app files are rebuilt by developers without a UUID change (debug builds): key by content too
        let mut h = crate::key::Fnv64::new();
        h.bytes(&data);
        ident = format!("{ident}.{:016x}", h.finish());
    }
    Ok(Some(PlacedFile {
        source: Source {
            name: p.key.clone(),
            kind: if is_app { Kind::App } else { Kind::Placed },
            ident,
            addr: p.addr,
            ranges,
            code_bytes,
        },
        path: path.to_path_buf(),
    }))
}

pub fn placed_entries(p: &Placement, path: &Path) -> Vec<u64> {
    let Ok(data) = std::fs::read(path) else { return vec![] };
    let Some(img) = FileImage::parse(&data) else { return vec![] };
    let base = img.header.base();
    function_entries(&img.header, &img).into_iter().map(|a| p.addr + a - base).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thin arm64 Mach-O of `filetype`: one __TEXT segment with a __text section flagged as code (a .dSYM keeps
    /// these from its image, with no code bytes in the file).
    fn macho(filetype: u32) -> Vec<u8> {
        let mut b = vec![0u8; 0x1000];
        let w32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let w64 = |b: &mut Vec<u8>, o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        w32(&mut b, 0, crate::macho::MH_MAGIC_64);
        w32(&mut b, 4, crate::macho::CPU_TYPE_ARM64);
        w32(&mut b, 12, filetype);
        w32(&mut b, 16, 1); // ncmds
        w32(&mut b, 20, 72 + 80);
        let c = 32;
        w32(&mut b, c, 0x19); // LC_SEGMENT_64
        w32(&mut b, c + 4, 72 + 80);
        b[c + 8..c + 14].copy_from_slice(b"__TEXT");
        w64(&mut b, c + 24, 0); // vmaddr
        w64(&mut b, c + 32, 0x1000); // vmsize
        w64(&mut b, c + 48, 0x1000); // filesize
        w32(&mut b, c + 64, 1); // nsects
        let s = c + 72;
        b[s..s + 6].copy_from_slice(b"__text");
        b[s + 16..s + 22].copy_from_slice(b"__TEXT");
        w64(&mut b, s + 32, 0x800); // addr
        w64(&mut b, s + 40, 0x100); // size
        w32(&mut b, s + 64, 0x8000_0400); // S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS
        b
    }

    // 2026-11-29: XCTestDemo's .dSYM DWARF files (MH_DSYM) were placed and became chunks that failed every update
    #[test]
    fn dsym_and_other_non_loadable_files_are_no_chunk() {
        let d = std::env::temp_dir().join(format!("discover-dsym-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        use std::os::unix::fs::MetadataExt;
        for (ft, loadable) in [(crate::macho::MH_DSYM, false), (0x1, false), (0xb, false), (crate::macho::MH_EXECUTE, true), (crate::macho::MH_BUNDLE, true)] {
            let f = d.join(format!("t{ft}"));
            std::fs::write(&f, macho(ft)).unwrap();
            let md = std::fs::metadata(&f).unwrap();
            let key = format!("Containers/Bundle/Application/X/T.app/PlugIns/T.xctest.dSYM/Contents/Resources/DWARF/t{ft}");
            let pl = Placement { addr: 0x2_0000_0000, slot: 0x10000, fsize: md.len(), mtime: md.mtime() as u64, key };
            let got = placed_source(&pl, &f).unwrap();
            assert_eq!(got.is_some(), loadable, "file type {ft:#x}");
            if let Some(pf) = got {
                assert_eq!(pf.source.ranges, vec![(0x2_0000_0800, 0x2_0000_0900)]);
            }
        }
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn app_uuid_key_deduplicates_across_device_containers_and_ignores_mtime() {
        let mut b = macho(crate::macho::MH_EXECUTE);
        // Append LC_UUID (cmd=0x1b, cmdsize=24) right after LC_SEGMENT_64 (32 + 152 = 184).
        let uuid: [u8; 16] = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10];
        b[16..20].copy_from_slice(&2u32.to_le_bytes()); // ncmds = 2
        b[20..24].copy_from_slice(&(72u32 + 80 + 24).to_le_bytes()); // sizeofcmds
        let uoff = 32 + 72 + 80;
        b[uoff..uoff + 4].copy_from_slice(&0x1bu32.to_le_bytes()); // LC_UUID
        b[uoff + 4..uoff + 8].copy_from_slice(&24u32.to_le_bytes());
        b[uoff + 8..uoff + 24].copy_from_slice(&uuid);

        let uuid_hex = hex(&uuid);
        let key = format!("app/{uuid_hex}/Demo.app/Demo");
        assert!(is_app_key(&key));
        assert!(is_app_key("Containers/Bundle/Application/U/Demo.app/Demo"));
        assert!(!is_app_key("System/Library/Frameworks/UIKit.framework/UIKit"));
        assert_eq!(parse_app_uuid_key(&key), Some((uuid_hex.as_str(), "Demo.app/Demo")));
        assert_eq!(parse_app_uuid_key("app/short/Demo.app/Demo"), None);
        assert_eq!(parse_app_uuid_key("app/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz/Demo.app/Demo"), None);

        let d = std::env::temp_dir().join(format!("discover-uuid-dedup-test-{}", std::process::id()));
        let dev1 = d.join("dev1/data/Containers/Bundle/Application/UUID-A/Demo.app");
        let dev2 = d.join("dev2/data/Containers/Bundle/Application/UUID-B/Demo.app");
        std::fs::create_dir_all(&dev1).unwrap();
        std::fs::create_dir_all(&dev2).unwrap();
        let p1 = dev1.join("Demo");
        let p2 = dev2.join("Demo");
        std::fs::write(&p1, &b).unwrap();
        std::fs::write(&p2, &b).unwrap();

        assert_eq!(macho_uuid_hex(&p1).as_deref(), Some(uuid_hex.as_str()));
        assert_eq!(
            crate::placement::app_key_for(&p1, "Containers/Bundle/Application/UUID-A/Demo.app/Demo"),
            key
        );
        assert_eq!(
            crate::placement::app_key_for(&p2, "Containers/Bundle/Application/UUID-B/Demo.app/Demo"),
            key
        );

        let fsize = b.len() as u64;
        assert_eq!(find_app_file(&d.join("dev1/data"), &uuid_hex, "Demo.app/Demo", fsize), Some(p1.clone()));
        assert_eq!(find_app_file(&d.join("dev2/data"), &uuid_hex, "Demo.app/Demo", fsize), Some(p2.clone()));

        // mtime=0 matches regardless of actual file mtime; mismatched UUID or fsize is rejected.
        let pl = Placement { addr: 0x2_ac00_0000, slot: 0x10000, fsize, mtime: 0, key: key.clone() };
        let pf = placed_source(&pl, &p2).unwrap().expect("uuid app key should resolve");
        assert_eq!(pf.source.kind, Kind::App);
        assert_eq!(pf.source.name, key);

        let wrong_uuid = Placement {
            key: "app/00000000000000000000000000000000/Demo.app/Demo".into(),
            ..pl.clone()
        };
        assert!(placed_source(&wrong_uuid, &p2).unwrap().is_none());
        let wrong_size = Placement { fsize: fsize + 1, ..pl };
        assert!(placed_source(&wrong_size, &p2).unwrap().is_none());

        std::fs::remove_dir_all(&d).ok();
    }
}
