//! Apple's own simulator parts the phones run (SimulatorHID, CoreSimulatorBridge, ...): taken from the user's
//! Xcode.xip (`extract`, read as a stream by xip.rs) into `$XDG_DATA_HOME/x86sim/applesim` (X86SIM_APPLESIM
//! overrides), never committed or shipped. The boot checks them (`problem`).
use anyhow::{bail, ensure, Result};
use serde::Serialize;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Bumped when what is taken changes: an older tree counts as missing
const FORMAT: u64 = 1;
/// x86Sim's platform names and CoreSimulator's Platforms/<name>
const PLATFORMS: [(&str, &str); 4] = [("ios", "iphoneos"), ("tvos", "appletvos"), ("watchos", "watchos"), ("xros", "xros")];
const REQUIRED: [&str; 4] = [
    "Library/Frameworks/SimulatorHID.framework/SimulatorHID",
    "Library/Frameworks/SimulatorHID.framework/Info.plist",
    "usr/libexec/CoreSimulatorBridge",
    "Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist",
];
pub const FIX: &str = "x86sim dev setup sdk --xip <Xcode.xip> (or x86sim account download-xcode)";

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("X86SIM_APPLESIM") {
        return PathBuf::from(d);
    }
    let data = crate::platform::xdg_dir("XDG_DATA_HOME", ".local/share");
    data.join("x86sim/applesim")
}

/// A platform's dir of them ("ios": .../Platforms/iphoneos)
pub fn platform_dir(platform: &str) -> PathBuf {
    let name = PLATFORMS.iter().find(|p| p.0 == platform).map_or(platform, |p| p.1);
    dir().join("Platforms").join(name)
}

/// Apple's SimulatorHID.framework for the platform (backboardd's SIMULATOR_HID_SYSTEM_MANAGER), when it is there
pub fn simulator_hid(platform: &str) -> Option<PathBuf> {
    let p = platform_dir(platform).join("Library/Frameworks/SimulatorHID.framework");
    p.join("SimulatorHID").is_file().then_some(p)
}

/// None when the parts are there, else why not and the fix. `platform` ("ios", ...): what a phone of it needs for input
/// (SimulatorHID; the boot leaves the Bridge out on its own when missing); None: every part of every platform.
pub fn problem(platform: Option<&str>) -> Option<String> {
    problem_in(&dir(), platform)
}

fn problem_in(d: &Path, platform: Option<&str>) -> Option<String> {
    let stamp: Option<serde_json::Value> = std::fs::read(d.join("stamp.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let Some(stamp) = stamp else {
        return Some(format!("Apple's simulator parts (SimulatorHID, CoreSimulatorBridge) are not set up: {FIX}"));
    };
    if stamp.get("format").and_then(|v| v.as_u64()) != Some(FORMAT) {
        return Some(format!("Apple's simulator parts in {} are from an older x86Sim: {FIX}", d.display()));
    }
    let required = if platform.is_some() { &REQUIRED[..1] } else { &REQUIRED[..] };
    for (p, name) in PLATFORMS.iter().filter(|p| platform.is_none_or(|x| x == p.0)) {
        for r in required {
            if !d.join("Platforms").join(name).join(r).exists() {
                return Some(format!("{} is missing for {p} in {}: {FIX}", r.rsplit('/').next().unwrap_or(r), d.display()));
            }
        }
    }
    None
}

/// CoreSimulator's version the parts came from, when they are there
pub fn version() -> Option<String> {
    let b = std::fs::read(dir().join("stamp.json")).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
    v.get("coresimulator").and_then(|s| s.as_str()).map(String::from)
}

/// Under the package's CoreSimulator.framework: its version.plist and Platforms/<platform>/...
const CS: &str = "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/";
const XCODE_VERSION: &str = "Contents/version.plist";

/// stamp.json: where the parts came from (CoreSimulator's and Xcode's versions, the source file)
#[derive(Serialize)]
struct Stamp {
    component: &'static str,
    format: u64,
    coresimulator: Option<String>,
    xcode: Option<String>,
    build: Option<String>,
    source: PathBuf,
    source_size: u64,
    source_mtime: i64,
    files: usize,
    patched: Vec<String>,
}

/// Takes the parts out of an Xcode.xip (or Xcode.app / XcodeSystemResources.pkg) into `out`, replacing what is there
/// at once; members: other files of the .xip (a path as in Xcode.app, where to write it) taken in the same read of
/// the archive. Returns the line saying what it took.
pub fn extract_into(src: &Path, out: &Path, members: &[(String, PathBuf)], say: &mut dyn FnMut(&str)) -> Result<String> {
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = {
        use rand_core::RngCore;
        let mut created = None;
        for _ in 0..16 {
            let mut rnd = [0u8; 16];
            rand_core::OsRng.fill_bytes(&mut rnd);
            let cand = parent.join(format!(".applesim.{}", crate::hex(&rnd)));
            #[cfg(unix)]
            let res = std::fs::DirBuilder::new().mode(0o700).create(&cand);
            #[cfg(not(unix))]
            let res = std::fs::DirBuilder::new().create(&cand);
            match res {
                Ok(()) => {
                    created = Some(cand);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        created.ok_or_else(|| anyhow::anyhow!("could not create exclusive staging dir in {}", parent.display()))?
    };
    let r = take(src, &tmp, members, say).and_then(|stamp| {
        if let Some(why) = problem_in(&tmp, None) {
            bail!("{}: {why}", src.display());
        }
        let old = PathBuf::from(format!("{}.old", out.display()));
        let moved_old = if out.exists() {
            let _ = std::fs::remove_dir_all(&old);
            std::fs::rename(out, &old)?;
            true
        } else {
            false
        };
        if let Err(e) = std::fs::rename(&tmp, out) {
            if moved_old {
                let _ = std::fs::rename(&old, out);
            }
            return Err(e.into());
        }
        if moved_old {
            let _ = std::fs::remove_dir_all(&old);
        }
        Ok(format!("Apple's simulator parts: CoreSimulator {}, {} files in {}", stamp.coresimulator.unwrap_or_default(), stamp.files, out.display()))
    });
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

/// Takes them into `dir()`
pub fn extract(src: &Path, members: &[(String, PathBuf)], say: &mut dyn FnMut(&str)) -> Result<()> {
    let line = extract_into(src, &dir(), members, say)?;
    say(&line);
    Ok(())
}

fn take(src: &Path, root: &Path, members: &[(String, PathBuf)], say: &mut dyn FnMut(&str)) -> Result<Stamp> {
    let pkg = if src.is_dir() { src.join(crate::xip::SYSTEM_RESOURCES) } else { src.to_path_buf() };
    say(&format!("reading {} (the archive is streamed until the parts asked for)", src.display()));
    let (mut files, mut version, mut xcode) = (0, None::<plist::Dictionary>, None::<plist::Dictionary>);
    let mut left: Vec<&str> = members.iter().map(|m| m.0.as_str()).chain([XCODE_VERSION]).collect();
    left.sort();
    left.dedup();
    let mut deferred_links: Vec<(String, String)> = vec![];
    crate::xip::system_resources(
        &pkg,
        &mut |e, r| {
            let Some(rel) = e.name.strip_prefix(CS) else { return Ok(true) };
            if rel == "version.plist" {
                version = Some(plist::from_bytes(&crate::xip::read_all(r)?)?);
            } else if rel.starts_with("Platforms/") {
                match e.mode & 0o170000 {
                    0o040000 => {
                        crate::safepath::create_dir_all(root, rel)?;
                    }
                    0o120000 => {
                        let _ = crate::safepath::join(root, rel)?;
                        ensure!(e.size <= 4096, "link {rel} has a {}-byte target", e.size);
                        let raw_target = crate::xip::read_all(r)?;
                        let target_str = String::from_utf8(raw_target)
                            .map_err(|_| anyhow::anyhow!("link {rel} has non-UTF-8 target"))?;
                        let _ = crate::safepath::validate_symlink_target(
                            root,
                            Path::new(rel),
                            Path::new(&target_str),
                        )?;
                        deferred_links.push((rel.to_string(), target_str));
                    }
                    0o100000 => {
                        let p = crate::safepath::join(root, rel)?;
                        if let Some(parent_rel) = Path::new(rel).parent() {
                            crate::safepath::create_dir_all(root, parent_rel)?;
                        }
                        std::io::copy(r, &mut crate::safepath::create_file(&p)?)?;
                        #[cfg(unix)]
                        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(e.mode & 0o777))?;
                        files += 1;
                    }
                    _ => {}
                }
            }
            Ok(true)
        },
        &mut |e, r| {
            if let Some(i) = left.iter().position(|m| *m == e.name) {
                left.swap_remove(i);
                let data = crate::xip::read_all(r)?;
                if e.name == XCODE_VERSION {
                    xcode = Some(plist::from_bytes(&data)?);
                }
                if let Some((_, dest)) = members.iter().find(|m| m.0 == e.name) {
                    std::fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")))?;
                    std::fs::write(dest, data)?;
                }
            }
            Ok(!left.is_empty())
        },
    )?;
    // Materialize deferred symlinks ONLY after all directories and regular files are extracted so
    // no regular file can ever be written through an earlier symlink entry.
    #[cfg(unix)]
    {
        for (rel, target_str) in deferred_links {
            let p = crate::safepath::join(root, &rel)?;
            if let Some(parent_rel) = Path::new(&rel).parent() {
                crate::safepath::create_dir_all(root, parent_rel)?;
            }
            if std::fs::symlink_metadata(&p).is_err() {
                std::os::unix::fs::symlink(&target_str, &p)?;
            }
        }
        verify_contained_symlinks(root)?;
    }
    #[cfg(windows)]
    {
        // Multi-pass resolution (up to 8 passes) handles reverse-ordered chained framework symlinks
        // (e.g. `Foo -> Versions/Current/Foo` emitted before `Versions/Current -> A`) while checking
        // canonical containment inside `root` at every step.
        let mut pending = deferred_links;
        for _ in 0..8 {
            if pending.is_empty() {
                break;
            }
            let mut next = Vec::new();
            let mut made_progress = false;
            for (rel, target_str) in pending {
                let dst = crate::safepath::join(root, &rel)?;
                if std::fs::symlink_metadata(&dst).is_ok() {
                    continue;
                }
                let target_path = dst.parent().unwrap_or(root).join(&target_str);
                if target_path.exists() {
                    if let Some(parent_rel) = Path::new(&rel).parent() {
                        crate::safepath::create_dir_all(root, parent_rel)?;
                    }
                    crate::platform::symlink_archive_confined(root, Path::new(&target_str), &dst)?;
                    made_progress = true;
                } else {
                    next.push((rel, target_str));
                }
            }
            pending = next;
            if !made_progress {
                break;
            }
        }
    }
    left.retain(|m| *m != XCODE_VERSION);
    anyhow::ensure!(left.is_empty(), "{}: not in it: {}", src.display(), left.join(", "));
    anyhow::ensure!(files > 0, "{}: no CoreSimulator platform files in it", src.display());
    let get = |d: &Option<plist::Dictionary>, k: &str| d.as_ref().and_then(|d| d.get(k)).and_then(|v| v.as_string()).map(String::from);
    let meta = std::fs::metadata(src)?;
    let stamp = Stamp {
        component: "simulator-parts",
        format: FORMAT,
        coresimulator: get(&version, "CFBundleVersion"),
        xcode: get(&xcode, "CFBundleShortVersionString"),
        build: get(&xcode, "ProductBuildVersion"),
        source: std::path::absolute(src)?,
        source_size: meta.len(),
        source_mtime: {
            #[cfg(unix)]
            { meta.mtime() }
            #[cfg(not(unix))]
            {
                meta.modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64)
            }
        },
        files,
        patched: vec![],
    };
    let mut b = vec![];
    stamp.serialize(&mut serde_json::Serializer::with_formatter(&mut b, serde_json::ser::PrettyFormatter::with_indent(b" ")))?;
    std::fs::write(root.join("stamp.json"), b)?;
    Ok(stamp)
}

/// Post-extraction canonical containment audit over every symlink materialized inside `root`.
/// Ensures chained symlinks (and dangling symlinks) can never resolve outside `root.canonicalize()`.
#[cfg(unix)]
fn verify_contained_symlinks(root: &Path) -> Result<()> {
    let canon_root = root.canonicalize()?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let p = entry.path();
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                let target = std::fs::read_link(&p)?;
                ensure!(
                    !target.is_absolute(),
                    "extracted symlink {} has absolute target {}",
                    p.display(),
                    target.display()
                );
                if p.exists() {
                    let canon = p.canonicalize()?;
                    ensure!(
                        canon.starts_with(&canon_root),
                        "extracted symlink {} resolves outside extraction root ({})",
                        p.display(),
                        canon.display()
                    );
                } else {
                    // Dangling symlink: walk hop-by-hop checking canonical parent containment.
                    let mut cur = p.clone();
                    let mut hops = 0usize;
                    while cur.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                        hops += 1;
                        ensure!(hops <= 40, "extracted symlink loop at {}", p.display());
                        let t = std::fs::read_link(&cur)?;
                        ensure!(!t.is_absolute(), "extracted symlink chain {} became absolute", p.display());
                        let parent_canon = cur.parent().unwrap_or(root).canonicalize()?;
                        ensure!(
                            parent_canon.starts_with(&canon_root),
                            "extracted symlink chain {} escaped extraction root",
                            p.display()
                        );
                        cur = parent_canon.join(t);
                    }
                    // Verify lexical/canonical position of final non-existent target stays inside canon_root.
                    let mut norm = PathBuf::new();
                    for c in cur.components() {
                        match c {
                            std::path::Component::ParentDir => {
                                norm.pop();
                            }
                            std::path::Component::CurDir => {}
                            other => norm.push(other.as_os_str()),
                        }
                    }
                    ensure!(
                        norm.starts_with(&canon_root),
                        "extracted dangling symlink {} points outside extraction root ({})",
                        p.display(),
                        norm.display()
                    );
                }
            } else if ft.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xip::tests::xip;

    #[test]
    fn extracts_platforms_stamp_and_members() {
        let d = std::env::temp_dir().join(format!("x86sim-applesim-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ver = |k: &str, v: &str| {
            let mut b = vec![];
            plist::to_writer_xml(&mut b, &plist::Value::Dictionary([(k.to_string(), plist::Value::from(v))].into_iter().collect())).unwrap();
            b
        };
        let names: Vec<String> = PLATFORMS.iter().flat_map(|(_, p)| REQUIRED.iter().map(move |r| format!("./{CS}Platforms/{p}/{r}"))).collect();
        let (cs, xc) = (ver("CFBundleVersion", "1174.21"), ver("CFBundleShortVersionString", "27.2"));
        let csv = format!("./{CS}version.plist");
        let link = format!("./{CS}Platforms/xros/Library/Current");
        let mut pkg: Vec<(&str, u32, &[u8])> = names.iter().map(|n| (n.as_str(), 0o100755, &b"x"[..])).collect();
        pkg.extend([(csv.as_str(), 0o100644, &cs[..]), (link.as_str(), 0o120777, b"Frameworks"), ("./Library/Other", 0o100644, b"no")]);
        let app = [("./Xcode.app/Contents/version.plist", 0o100644, &xc[..]), ("./Xcode.app/Contents/Developer/usr/bin/tool", 0o100755, b"tool")];
        let src = d.join("Xcode.xip");
        std::fs::write(&src, xip(&app, &pkg)).unwrap();
        let out = d.join("applesim");
        let members = [("Contents/Developer/usr/bin/tool".to_string(), d.join("m/tool")), ("Contents/version.plist".to_string(), d.join("m/version.plist"))];
        let line = extract_into(&src, &out, &members, &mut |_| {}).unwrap();
        assert!(line.contains("CoreSimulator 1174.21, 16 files"), "{line}");
        assert_eq!(problem_in(&out, None), None);
        let hid = out.join("Platforms/iphoneos").join(REQUIRED[0]);
        assert!(hid.is_file());
        #[cfg(unix)]
        {
            assert_eq!(std::fs::metadata(&hid).unwrap().permissions().mode() & 0o777, 0o755);
            assert_eq!(std::fs::read_link(out.join("Platforms/xros/Library/Current")).unwrap(), Path::new("Frameworks"));
        }
        assert!(!out.join("Library").exists());
        assert_eq!(std::fs::read(d.join("m/tool")).unwrap(), b"tool");
        assert_eq!(std::fs::read(d.join("m/version.plist")).unwrap(), xc);
        let stamp: serde_json::Value = serde_json::from_slice(&std::fs::read(out.join("stamp.json")).unwrap()).unwrap();
        assert_eq!((stamp["format"].as_u64(), stamp["xcode"].as_str(), stamp["files"].as_u64()), (Some(FORMAT), Some("27.2"), Some(16)));
        // a member not in the .xip fails and leaves the old tree
        assert!(extract_into(&src, &out, &[("Contents/none".into(), d.join("m/none"))], &mut |_| {}).is_err());
        assert_eq!(problem_in(&out, None), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_escaping_symlink_and_subsequent_overwrite_attempt() {
        let d = std::env::temp_dir().join(format!("x86sim-applesim-esc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let victim = d.join("victim.txt");
        std::fs::write(&victim, b"untouched").unwrap();

        // 1. Direct escaping symlink + overwrite attempt.
        let bad_link = format!("./{CS}Platforms/ios/evil");
        let pkg = vec![
            (bad_link.as_str(), 0o120777u32, &b"../../../../victim.txt"[..]),
            (bad_link.as_str(), 0o100644u32, &b"pwned"[..]),
        ];
        let src = d.join("Evil.xip");
        std::fs::write(&src, xip(&[], &pkg)).unwrap();
        let out = d.join("applesim");
        assert!(extract_into(&src, &out, &[], &mut |_| {}).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");

        // 2. Chained-symlink lexical-normalization escape (`s1 -> ../../..`, `escape -> a/b/s1/../../../../victim.txt`).
        let s1 = format!("./{CS}Platforms/ios/a/b/s1");
        let esc = format!("./{CS}Platforms/ios/escape");
        let chain_pkg = vec![
            (s1.as_str(), 0o120777u32, &b"../../.."[..]),
            (esc.as_str(), 0o120777u32, &b"a/b/s1/../../../../victim.txt"[..]),
        ];
        let chain_src = d.join("ChainEvil.xip");
        std::fs::write(&chain_src, xip(&[], &chain_pkg)).unwrap();
        assert!(extract_into(&chain_src, &out, &[], &mut |_| {}).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");

        let _ = std::fs::remove_dir_all(&d);
    }
}
