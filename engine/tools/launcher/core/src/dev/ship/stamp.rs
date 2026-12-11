//! What App Store processing reads that a Linux build does not write as Xcode does: the build-environment Info.plist
//! keys, the SDK version in every LC_BUILD_VERSION (the link writes the deployment target there: ITMS-90725, and iOS
//! 26+ runs such an app in compatibility mode), SwiftPM's dynamic products as frameworks (ITMS-90426), no .DS_Store,
//! and a marketing icon without alpha (ITMS-90717).
use super::{dict, files, write_binary};
use crate::dev::sdk_bundle;
use crate::macho;
use anyhow::{bail, ensure, Context, Result};
use plist::Value;
use std::path::{Path, PathBuf};

/// The iPhoneOS SDK: $DARWIN_SDK's (default: the registered Swift SDK), xtool's layout first; anything at that path,
/// even a dangling link, selects it (a broken xtool SDK fails rather than falling back)
pub fn iphoneos_sdk() -> PathBuf {
    let b = std::env::var_os("DARWIN_SDK").map(PathBuf::from).unwrap_or_else(sdk_bundle);
    let x = b.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
    if x.symlink_metadata().is_ok() {
        x
    } else {
        b.join("iPhoneOS.sdk")
    }
}

/// The SDK's Version as the Mach-O xxxx.yy.zz field, with SDKSettings.json
pub fn sdk_version() -> Result<(u32, serde_json::Value)> {
    let p = iphoneos_sdk().join("SDKSettings.json");
    let s: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?)?;
    let v = s["Version"].as_str().context("SDKSettings.json has no Version")?;
    let mut n = v.split('.').map(|p| p.parse::<u32>().with_context(|| format!("SDK Version {v}"))).collect::<Result<Vec<_>>>()?;
    n.resize(3, 0);
    ensure!(n[0] <= 0xffff && n[1] <= 0xff && n[2] <= 0xff, "SDK Version {v} does not fit the Mach-O xxxx.yy.zz field");
    Ok((n[0] << 16 | n[1] << 8 | n[2], s))
}

/// Xcode's version and build: the version.plist setup keeps beside the SDK cache, else XCODE_VERSION / XCODE_BUILD
pub fn xcode_version() -> Result<(String, String)> {
    if let Some(p) = super::glob_dir(&crate::dev::home().join(".cache/xtool"), "darwin-", ".xtoolsdk.version.plist").pop() {
        let d = dict(&p)?;
        let s = |k: &str| d.get(k).and_then(Value::as_string).map(str::to_string).with_context(|| format!("{} has no {k}", p.display()));
        return Ok((s("CFBundleShortVersionString")?, s("ProductBuildVersion")?));
    }
    match (std::env::var("XCODE_VERSION"), std::env::var("XCODE_BUILD")) {
        (Ok(v), Ok(b)) if !v.is_empty() && !b.is_empty() => Ok((v, b)),
        _ => bail!("no Xcode version recorded with the SDK; set XCODE_VERSION (27.0) and XCODE_BUILD (27A266a)"),
    }
}

/// The app and each PlugIns/*.appex, sorted
pub fn bundles(app: &Path) -> Vec<PathBuf> {
    let mut v = vec![app.to_path_buf()];
    v.extend(super::glob_dir(&app.join("PlugIns"), "", ".appex").into_iter().filter(|p| p.is_dir()));
    v
}

/// `stamp`: the keys App Store processing reads from every Info.plist, the SDK in every Mach-O, no .DS_Store, the
/// marketing icon flattened. Extensions get the app's version, arm64 and its device family as Xcode writes them.
pub fn stamp(app: &Path, build_number: &str) -> Result<String> {
    let (raw, settings) = sdk_version()?;
    let sdk_build = dict(&iphoneos_sdk().join("System/Library/CoreServices/SystemVersion.plist"))?
        .get("ProductBuildVersion")
        .and_then(Value::as_string)
        .context("SystemVersion.plist has no ProductBuildVersion")?
        .to_string();
    let (xv, xb) = xcode_version()?;
    let mut p: Vec<&str> = xv.split('.').collect();
    p.resize(3, "0");
    let ver = settings["Version"].as_str().unwrap_or_default().to_string();
    let canonical = settings["CanonicalName"].as_str().context("SDKSettings.json has no CanonicalName")?.to_string();
    let keys: [(&str, String); 9] = [
        ("CFBundleVersion", build_number.into()),
        ("DTCompiler", "com.apple.compilers.llvm.clang.1_0".into()),
        ("DTPlatformBuild", sdk_build.clone()),
        ("DTPlatformName", "iphoneos".into()),
        ("DTPlatformVersion", ver.clone()),
        ("DTSDKBuild", sdk_build.clone()),
        ("DTSDKName", canonical.clone()),
        ("DTXcode", format!("{:02}{}{}", p[0].parse::<u32>().context("Xcode version")?, p[1], p[2])),
        ("DTXcodeBuild", xb.clone()),
    ];
    let mut app_info: Option<plist::Dictionary> = None;
    for b in bundles(app) {
        let ip = b.join("Info.plist");
        let mut d = dict(&ip)?;
        for (k, v) in &keys {
            d.insert(k.to_string(), Value::String(v.clone()));
        }
        let mut setdefault = |k: &str, v: Value| {
            if !d.contains_key(k) {
                d.insert(k.into(), v);
            }
        };
        setdefault("CFBundleSupportedPlatforms", Value::Array(vec!["iPhoneOS".into()]));
        if let Ok(m) = std::env::var("BUILD_MACHINE_OS_BUILD") {
            setdefault("BuildMachineOSBuild", Value::String(m));
        }
        match &app_info {
            None => app_info = Some(d.clone()),
            Some(a) => {
                if let Some(v) = a.get("CFBundleShortVersionString") {
                    d.insert("CFBundleShortVersionString".into(), v.clone());
                }
                match d.get_mut("UIRequiredDeviceCapabilities") {
                    Some(Value::Array(caps)) if !caps.iter().any(|c| c.as_string() == Some("arm64")) => caps.push("arm64".into()),
                    None => _ = d.insert("UIRequiredDeviceCapabilities".into(), Value::Array(vec!["arm64".into()])),
                    _ => {}
                }
                let fam = a.get("UIDeviceFamily").cloned().unwrap_or_else(|| Value::Array(vec![1.into(), 2.into()]));
                if !d.contains_key("UIDeviceFamily") {
                    d.insert("UIDeviceFamily".into(), fam);
                }
            }
        }
        write_binary(&ip, d)?;
    }
    let info = app_info.context("no app")?;
    let patched = set_sdk_all(app, raw)?;
    let junk: Vec<_> = files(app).into_iter().filter(|p| p.file_name().is_some_and(|n| n == ".DS_Store")).collect();
    for j in &junk {
        std::fs::remove_file(j)?;
    }
    let icon = info.get("CFBundleIcons").and_then(|v| v.as_dictionary()?.get("CFBundlePrimaryIcon")?.as_dictionary()?.get("CFBundleIconName")?.as_string()).unwrap_or_default();
    let marketing = app.join(format!("{icon}1024x1024.png"));
    let flattened = !icon.is_empty() && marketing.is_file() && flatten_png_alpha(&marketing)?;
    let s = |k: &str| info.get(k).and_then(Value::as_string).unwrap_or_default().to_string();
    Ok(format!(
        "stamped {} {} ({build_number}), {canonical} {sdk_build}, Xcode {xv} {xb}, Mach-O sdk {ver} in {patched} file(s){}{}",
        s("CFBundleIdentifier"),
        s("CFBundleShortVersionString"),
        if junk.is_empty() { String::new() } else { format!(", removed {} .DS_Store", junk.len()) },
        if flattened { format!(", flattened {}", marketing.file_name().unwrap().to_string_lossy()) } else { String::new() }
    ))
}

/// `stamp-sdk` (device installs): only the real SDK version in every LC_BUILD_VERSION
pub fn stamp_sdk(app: &Path) -> Result<String> {
    let (raw, settings) = sdk_version()?;
    ensure!(app.is_dir(), "{}: not a directory", app.display());
    let n = set_sdk_all(app, raw)?;
    Ok(format!("Mach-O sdk {} in {n} file(s)", settings["Version"].as_str().unwrap_or_default()))
}

fn set_sdk_all(app: &Path, raw: u32) -> Result<usize> {
    let mut n = 0;
    for f in files(app) {
        let mut data = std::fs::read(&f)?;
        if set_macho_sdk(&mut data, raw) {
            std::fs::write(&f, data)?;
            n += 1;
        }
    }
    Ok(n)
}

fn u32le(d: &[u8], o: usize) -> u32 {
    macho::le32(d, o).unwrap_or(0)
}

/// The load commands of a thin 64-bit little-endian Mach-O: (offset, cmd, size)
pub fn load_commands(d: &[u8]) -> Vec<(usize, u32, usize)> {
    if macho::le32(d, 0) != Some(macho::MH_MAGIC_64) {
        return vec![];
    }
    let cmds = macho::LoadCommands::new(d).into_iter().flatten();
    cmds.take_while(|c| c.size != 0 && c.off + c.size <= d.len()).map(|c| (c.off, c.cmd, c.size)).collect()
}

/// Sets the sdk of every iOS LC_BUILD_VERSION; true if one was found
pub fn set_macho_sdk(d: &mut [u8], raw: u32) -> bool {
    let mut changed = false;
    for (off, cmd, _) in load_commands(d) {
        if cmd == 0x32 && u32le(d, off + 8) == 2 {
            d[off + 16..off + 20].copy_from_slice(&raw.to_le_bytes());
            changed = true;
        }
    }
    changed
}

/// LC_LOAD_DYLIB, LC_ID_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB, LC_LOAD_UPWARD_DYLIB
pub const DYLIB_COMMANDS: [u32; 5] = [0xC, 0xD, 0x8000_0018, 0x8000_001F, 0x8000_0023];

pub fn dylib_name(d: &[u8], off: usize, size: usize) -> &[u8] {
    let s = (off + u32le(d, off + 8) as usize).min(off + size);
    let b = &d[s..off + size];
    &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]
}

const FRAMEWORK_INFO_KEYS: &str = "CFBundleShortVersionString CFBundleVersion CFBundleSupportedPlatforms MinimumOSVersion UIDeviceFamily DTCompiler \
    DTPlatformBuild DTPlatformName DTPlatformVersion DTSDKBuild DTSDKName DTXcode DTXcodeBuild";

/// `frameworks` (after stamp): each Frameworks/lib<Name>.dylib (a SwiftPM .dynamic product) wrapped as
/// <Name>.framework, as Xcode does, and the load commands naming it rewritten; a static framework (ar archives
/// linked into the executable that the build copied anyway: rcodesign cannot sign them) removed. Lines to print.
pub fn frameworks(app: &Path) -> Result<Vec<String>> {
    let info = dict(&app.join("Info.plist"))?;
    let mut out = vec![];
    for fw in super::glob_dir(&app.join("Frameworks"), "", ".framework") {
        let bin = fw.join(fw.file_stem().unwrap());
        if bin.is_file() && is_static_archive(&std::fs::read(&bin)?).with_context(|| bin.display().to_string())? {
            std::fs::remove_dir_all(&fw)?;
            out.push(format!("removed static {} (linked into the executable, not embedded)", fw.file_name().unwrap().to_string_lossy()));
        }
    }
    let mut renames: Vec<(Vec<u8>, Vec<u8>)> = vec![];
    for dylib in super::glob_dir(&app.join("Frameworks"), "lib", ".dylib") {
        let file = dylib.file_name().unwrap().to_string_lossy().into_owned();
        let name = file["lib".len()..file.len() - ".dylib".len()].to_string();
        let fw = dylib.with_file_name(format!("{name}.framework"));
        std::fs::create_dir(&fw)?;
        std::fs::rename(&dylib, fw.join(&name))?;
        renames.push((format!("@rpath/{file}").into_bytes(), format!("@rpath/{name}.framework/{name}").into_bytes()));
        let mut d: plist::Dictionary = FRAMEWORK_INFO_KEYS.split_whitespace().filter_map(|k| Some((k.to_string(), info.get(k)?.clone()))).collect();
        let id = info.get("CFBundleIdentifier").and_then(Value::as_string).unwrap_or_default();
        let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '-' }).collect();
        for (k, v) in [
            ("CFBundleExecutable", name.clone()),
            ("CFBundleIdentifier", format!("{id}.{safe}")),
            ("CFBundleInfoDictionaryVersion", "6.0".into()),
            ("CFBundleName", name.clone()),
            ("CFBundlePackageType", "FMWK".into()),
        ] {
            d.insert(k.into(), v.into());
        }
        write_binary(&fw.join("Info.plist"), d)?;
    }
    if !renames.is_empty() {
        for f in files(app) {
            let d = std::fs::read(&f)?;
            if let Some(n) = rename_dylibs(&d, &renames).with_context(|| f.display().to_string())? {
                std::fs::write(&f, n)?;
            }
        }
    }
    out.push(format!("wrapped {} dylib(s) as frameworks", renames.len()));
    Ok(out)
}

/// An ar archive, or a fat file whose every slice is one
pub fn is_static_archive(d: &[u8]) -> Result<bool> {
    const AR: &[u8] = b"!<arch>\n";
    if d.starts_with(AR) {
        return Ok(true);
    }
    let Some(fat) = macho::Fat::parse(d) else { return Ok(false) };
    let n = fat.count.unwrap_or(0);
    ensure!(d.len() >= 8 + n * fat.entry, "truncated fat header ({} bytes)", d.len());
    Ok(n > 0 && fat.archs().all(|a| d.get(a.offset as usize..a.offset as usize + 8) == Some(AR)))
}

/// The Mach-O with its dylib install names renamed in its load commands (longer names use the header padding before
/// the first section), or None when it names none of them
pub fn rename_dylibs(d: &[u8], renames: &[(Vec<u8>, Vec<u8>)]) -> Result<Option<Vec<u8>>> {
    let cmds = load_commands(d);
    if cmds.is_empty() {
        return Ok(None);
    }
    let sizeofcmds = u32le(d, 20) as usize;
    let (mut new, mut changed, mut first_section) = (vec![], false, d.len());
    for &(off, cmd, size) in &cmds {
        let raw = &d[off..off + size];
        if DYLIB_COMMANDS.contains(&cmd) {
            if let Some((_, to)) = renames.iter().find(|(from, _)| from.as_slice() == dylib_name(d, off, size)) {
                let mut name = to.clone();
                name.resize(to.len() + 8 - to.len() % 8, 0);
                new.extend((cmd).to_le_bytes());
                new.extend((24 + name.len() as u32).to_le_bytes());
                new.extend(24u32.to_le_bytes());
                new.extend(&raw[12..24]);
                new.extend(name);
                changed = true;
                continue;
            }
        } else if cmd == 0x19 {
            // LC_SEGMENT_64: zerofill sections have no bytes
            for i in 0..u32le(raw, 64) as usize {
                let s = 72 + i * 80;
                let (offset, kind) = (u32le(raw, s + 48) as usize, u32le(raw, s + 64) & 0xff);
                if offset != 0 && ![0x1, 0xc, 0x12].contains(&kind) {
                    first_section = first_section.min(offset);
                }
            }
        }
        new.extend(raw);
    }
    if !changed {
        return Ok(None);
    }
    ensure!(32 + new.len() <= first_section, "no header room to rename its dylibs (link with -headerpad_max_install_names)");
    let mut out = d.to_vec();
    out[20..24].copy_from_slice(&(new.len() as u32).to_le_bytes());
    let end = 32 + new.len().max(sizeofcmds);
    new.resize(end - 32, 0);
    out[32..end].copy_from_slice(&new);
    Ok(Some(out))
}

/// Rewrites an 8-bit gray / truecolour PNG with alpha over white, keeping its other chunks; true if rewritten
pub fn flatten_png_alpha(p: &Path) -> Result<bool> {
    let raw = std::fs::read(p)?;
    let Some(out) = flatten(&raw) else { return Ok(false) };
    std::fs::write(p, out)?;
    Ok(true)
}

fn flatten(raw: &[u8]) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    if !raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let (mut chunks, mut idat, mut pos) = (vec![], vec![], 8);
    while pos + 12 <= raw.len() {
        let len = u32::from_be_bytes(raw[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &raw[pos + 4..pos + 8];
        let body = raw.get(pos + 8..pos + 8 + len)?;
        match kind {
            b"IDAT" => idat.extend(body),
            b"IEND" => break,
            _ => chunks.push((kind.to_vec(), body.to_vec())),
        }
        pos += 12 + len;
    }
    let ihdr = &chunks.first()?.1;
    let (w, h) = (u32::from_be_bytes(ihdr[0..4].try_into().ok()?) as usize, u32::from_be_bytes(ihdr[4..8].try_into().ok()?) as usize);
    let (depth, color, interlace) = (ihdr[8], ihdr[9], ihdr[12]);
    if depth != 8 || !(color == 4 || color == 6) || interlace != 0 {
        return None;
    }
    let bpp = if color == 4 { 2 } else { 4 };
    let stride = w * bpp;
    let mut buf = vec![];
    flate2::read::ZlibDecoder::new(&idat[..]).read_to_end(&mut buf).ok()?;
    if buf.len() != h * (stride + 1) {
        return None;
    }
    let mut prev = vec![0u8; stride];
    let mut out = Vec::with_capacity(h * (w * (bpp - 1) + 1));
    for y in 0..h {
        let ft = buf[y * (stride + 1)];
        let mut line = buf[y * (stride + 1) + 1..(y + 1) * (stride + 1)].to_vec();
        for i in 0..stride {
            let a = if i >= bpp { line[i - bpp] as i32 } else { 0 };
            let (b, c) = (prev[i] as i32, if i >= bpp { prev[i - bpp] as i32 } else { 0 });
            let add = match ft {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) >> 1,
                4 => {
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
                _ => return None,
            };
            line[i] = line[i].wrapping_add(add as u8);
        }
        out.push(0);
        for px in line.chunks(bpp) {
            let a = px[bpp - 1] as u32;
            out.extend(px[..bpp - 1].iter().map(|&s| ((s as u32 * a + 255 * (255 - a) + 127) / 255) as u8));
        }
        prev = line;
    }
    chunks[0].1[9] = if color == 6 { 2 } else { 0 };
    let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::best());
    z.write_all(&out).ok()?;
    chunks.push((b"IDAT".to_vec(), z.finish().ok()?));
    chunks.push((b"IEND".to_vec(), vec![]));
    let mut png = raw[..8].to_vec();
    for (kind, body) in chunks {
        let mut crc = flate2::Crc::new();
        crc.update(&kind);
        crc.update(&body);
        png.extend((body.len() as u32).to_be_bytes());
        png.extend(&kind);
        png.extend(&body);
        png.extend(crc.sum().to_be_bytes());
    }
    Some(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn macho(cmds: &[Vec<u8>], pad: usize) -> Vec<u8> {
        let body: Vec<u8> = cmds.concat();
        let mut d = vec![];
        for v in [0xfeedfacfu32, 0x0100000c, 0, 2, cmds.len() as u32, body.len() as u32, 0x200000, 0] {
            d.extend(v.to_le_bytes());
        }
        d.extend(body);
        d.resize(d.len() + pad, 0);
        d
    }

    fn dylib_cmd(cmd: u32, name: &str) -> Vec<u8> {
        let mut n = name.as_bytes().to_vec();
        n.resize(name.len() + 8 - name.len() % 8, 0);
        let mut c = vec![];
        for v in [cmd, 24 + n.len() as u32, 24, 2, 0x10000, 0x10000] {
            c.extend(v.to_le_bytes());
        }
        c.extend(n);
        c
    }

    #[test]
    fn sdk_and_renames() {
        let bv: Vec<u8> = [0x32u32, 24, 2, 0x00110000, 0x00110000, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut d = macho(&[bv, dylib_cmd(0xC, "@rpath/libFoo.dylib")], 256);
        assert!(set_macho_sdk(&mut d, 0x001b0000));
        assert_eq!(u32le(&d, 32 + 16), 0x001b0000);
        let r = rename_dylibs(&d, &[(b"@rpath/libFoo.dylib".to_vec(), b"@rpath/Foo.framework/Foo".to_vec())]).unwrap().unwrap();
        let cmds = load_commands(&r);
        assert_eq!(dylib_name(&r, cmds[1].0, cmds[1].2), b"@rpath/Foo.framework/Foo");
        assert_eq!(u32le(&r, 20) as usize, cmds.iter().map(|c| c.2).sum::<usize>());
        assert!(rename_dylibs(&r, &[(b"@rpath/libBar.dylib".to_vec(), b"x".to_vec())]).unwrap().is_none());
        // no room: a section starts right after the commands
        let tight = macho(&[dylib_cmd(0xC, "@rpath/libFoo.dylib")], 0);
        let mut seg = vec![0u8; 72 + 80];
        seg[..4].copy_from_slice(&0x19u32.to_le_bytes());
        seg[4..8].copy_from_slice(&152u32.to_le_bytes());
        seg[64..68].copy_from_slice(&1u32.to_le_bytes());
        seg[72 + 48..72 + 52].copy_from_slice(&(tight.len() as u32 + 152).to_le_bytes());
        let tight = macho(&[seg, dylib_cmd(0xC, "@rpath/libFoo.dylib")], 0);
        assert!(rename_dylibs(&tight, &[(b"@rpath/libFoo.dylib".to_vec(), b"@rpath/Foo.framework/Foo".to_vec())]).is_err());
    }

    #[test]
    fn static_archives() {
        assert!(is_static_archive(b"!<arch>\nxx").unwrap());
        let mut fat = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 1];
        fat.extend([0u8; 8]);
        fat.extend(28u32.to_be_bytes());
        fat.extend([0u8; 8]);
        fat.extend(b"!<arch>\n");
        assert!(is_static_archive(&fat).unwrap());
        fat[28] = b'x';
        assert!(!is_static_archive(&fat).unwrap());
        assert!(is_static_archive(&fat[..12]).is_err());
        assert!(!is_static_archive(&macho::MH_MAGIC_64.to_le_bytes()).unwrap());
    }

    #[test]
    fn flatten_rgba() {
        let mut png = vec![];
        {
            let mut e = png::Encoder::new(&mut png, 2, 1);
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().unwrap().write_image_data(&[255, 0, 0, 255, 0, 0, 0, 0]).unwrap();
        }
        let out = flatten(&png).unwrap();
        let mut r = png::Decoder::new(std::io::Cursor::new(out)).read_info().unwrap();
        let mut px = vec![0; r.output_buffer_size().unwrap()];
        r.next_frame(&mut px).unwrap();
        assert_eq!(r.info().color_type, png::ColorType::Rgb);
        assert_eq!(&px[..6], &[255, 0, 0, 255, 255, 255]);
        assert!(flatten(b"not a png").is_none());
    }
}
