//! What a boot writes into the device and the Darling prefix before the container starts (all as property lists, the
//! formats the simulator's own programs read).
use crate::mksimdevice::{read_dict, write_binary, write_xml};
use anyhow::Result;
use plist::{Dictionary, Uid, Value};
use serde_json::json;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

const DV: &str = "/Volumes/SystemRoot";

/// `ln -sfn target at` (an existing real directory is left alone)
fn link(target: impl AsRef<Path>, at: &Path) {
    if at.is_symlink() || at.is_file() {
        let _ = std::fs::remove_file(at);
    } else if at.is_dir() {
        return;
    }
    if let Some(p) = at.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let _ = std::os::unix::fs::symlink(target, at);
}

fn dv(p: &Path) -> PathBuf {
    PathBuf::from(format!("{DV}{}", p.display()))
}

fn uuid4() -> String {
    let mut b = [0u8; 16];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn strs(v: &[&str]) -> Value {
    Value::Array(v.iter().map(|s| Value::from(*s)).collect())
}

fn dict<const N: usize>(kv: [(&str, Value); N]) -> Value {
    Value::Dictionary(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// A home screen element that is a widget (or the Shortcuts widget: elementType shortcutsSingle / shortcutsStack, no
/// widgetIdentifier), or any other custom grid element that is not a folder or a widget stack, or an emptied stack
fn widget(d: &Dictionary) -> bool {
    let et = d.get("elementType").and_then(Value::as_string);
    let custom = d.get("iconType").and_then(Value::as_string) == Some("custom");
    if matches!(et, Some("widget" | "shortcutsSingle" | "shortcutsStack")) || d.contains_key("widgetIdentifier") || (custom && !matches!(et, None | Some("folder" | "stack"))) {
        return true;
    }
    let empty = d.get("elements").is_none_or(|e| e.as_array().is_some_and(Vec::is_empty));
    const CHROME: [&str; 7] = ["allowsExternalSuggestions", "allowsSuggestions", "displayIdentifier", "elements", "gridSize", "iconType", "uniqueIdentifier"];
    custom && empty && et != Some("folder") && d.keys().all(|k| CHROME.contains(&k.as_str()))
}

fn strip(v: Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(
            a.into_iter()
                .filter(|x| !x.as_dictionary().is_some_and(widget))
                .map(strip)
                .filter(|x| {
                    !x.as_dictionary().is_some_and(|d| d.get("iconType").and_then(Value::as_string) == Some("custom") && d.get("elements").and_then(Value::as_array).is_some_and(Vec::is_empty))
                })
                .collect(),
        ),
        Value::Dictionary(d) => Value::Dictionary(d.into_iter().map(|(k, v)| (k, strip(v))).collect()),
        v => v,
    }
}

/// Strip home-screen / Today widgets so SpringBoard does not demand WidgetRenderer (even with park). Speed 9: a fresh
/// device has no IconState yet, so SpringBoard wrote its default layout on the first boot, with the Maps and Calendar
/// widgets (two blank white tiles: no chronod / WidgetRenderer): the same layout is seeded without widgets. iPad:
/// SpringBoard's iPad default (DefaultIconState~ipad.plist: Files, Reminders, Maps, News, Settings on the first page,
/// Messages / Safari / Calendar / Photos / Siri in the dock, as Apple's iPad simulator shows them) without its widgets
/// ("today", and the "small" / "medium" / "large" slots of its first page).
pub fn icon_state(sb: &Path, suffix: &str, sbapp: &Path) -> Result<()> {
    std::fs::create_dir_all(sb)?;
    let seed = sb.join("IconState.plist");
    if !seed.exists() {
        let ids = |n: usize| (0..n).map(|_| uuid4()).collect::<Vec<_>>();
        let layout = match read_dict(&sbapp.join("DefaultIconState~ipad.plist")).filter(|_| suffix == "ipad") {
            Some(d) => {
                // apps and folders only: widget slots are names ("small" ...) or custom elements
                let keep = |x: &&Value| match x {
                    Value::String(s) => !matches!(s.as_str(), "small" | "medium" | "large" | "extraLarge"),
                    Value::Dictionary(f) => f.get("listType").and_then(Value::as_string) == Some("folder"),
                    _ => false,
                };
                let lists: Vec<Vec<Value>> = d
                    .get("iconLists")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|l| Some(l.as_array()?.iter().filter(keep).cloned().collect()))
                    .filter(|l: &Vec<Value>| !l.is_empty())
                    .collect();
                json!({"buttonBar": d.get("buttonBar").cloned().unwrap_or(Value::Array(vec![])), "defaultDisplayName": "Folder", "displayName": "Folder",
                    "listUniqueIdentifiers": ids(lists.len()), "iconLists": lists, "ignored": d.get("ignored").cloned().unwrap_or(Value::Array(vec![])), "today": [], "uniqueIdentifier": uuid4()})
            }
            None => json!({"buttonBar": ["com.apple.mobilesafari", "com.apple.MobileSMS"], "defaultDisplayName": "Folder", "displayName": "Folder",
                "iconLists": [["com.apple.mobilecal", "com.apple.mobileslideshow", "com.apple.Maps", "com.apple.news", "com.apple.Health", "com.apple.Passbook", "com.apple.SiriApp", "com.apple.Preferences"],
                    ["com.apple.Fitness", "com.apple.Bridge", "com.apple.reminders", "com.apple.DocumentsApp", "com.apple.Preview",
                        {"defaultDisplayName": "Utilities", "displayName": "Utilities", "listType": "folder", "iconLists": [["com.apple.shortcuts", "com.apple.Passwords"]], "listUniqueIdentifiers": ids(1), "uniqueIdentifier": uuid4()},
                        "com.apple.MobileAddressBook"]],
                "ignored": ["com.apple.TVRemoteApp"], "listUniqueIdentifiers": ids(2), "today": [], "uniqueIdentifier": uuid4()}),
        };
        write_xml(&seed, plist::to_value(&layout)?)?;
        info!("seeded a widget-free IconState.plist (fresh {})", if suffix.is_empty() { "device" } else { suffix });
    }
    for name in ["IconState.plist", "DesiredIconState.plist"] {
        let path = sb.join(name);
        let Ok(v) = Value::from_file(&path) else { continue };
        let s = strip(v.clone());
        if s != v {
            write_xml(&path, s)?;
            info!("stripped widgets from {name}");
        }
    }
    Ok(())
}

/// Accessibility off at boot, as on a fresh simulator. host/simax turns automation and app accessibility on the first
/// time a process is asked for its tree, and those are the device's preferences: they stayed on across boots, so every
/// app of a phone inspected once exposed its accessibility elements as if VoiceOver ran (sdkcov
/// func:SwiftUI.p27-accessibility-elements: 4 elements, Apple's simulator 0). simax turns them on again when needed.
pub fn accessibility_off(path: &Path) -> Result<()> {
    let Some(dir) = path.parent() else { return Ok(()) };
    if !path.exists() {
        return Ok(());
    }
    let _guard = crate::devlife::flock_exclusive(&dir.join(".x86sim-plist.lock"))?;
    let Some(mut d) = read_dict(path) else { return Ok(()) };
    let truthy = |v: &Value| v.as_boolean().unwrap_or(false) || v.as_signed_integer().is_some_and(|i| i != 0) || v.as_real().is_some_and(|r| r != 0.0);
    let on: Vec<&str> = ["AutomationEnabled", "ApplicationAccessibilityEnabled"].into_iter().filter(|k| d.get(k).is_some_and(truthy)).collect();
    if on.is_empty() {
        return Ok(());
    }
    on.iter().for_each(|k| drop(d.insert(k.to_string(), 0i64.into())));
    d.sort_keys();
    let mut buf = Vec::new();
    Value::Dictionary(d).to_writer_binary(&mut buf)?;
    crate::devlife::atomic_write(path, &buf)?;
    info!("accessibility automation off (left on by an inspection: {})", on.join(", "));
    Ok(())
}

/// Drops `keys` (and keys starting with `prefix`) from a binary preferences plist; nothing when none is there
pub fn drop_prefs(path: &Path, keys: &[&str], prefix: Option<&str>) -> Result<()> {
    let Some(mut d) = read_dict(path) else { return Ok(()) };
    let gone: Vec<String> = d.keys().filter(|k| keys.contains(&k.as_str()) || prefix.is_some_and(|p| k.starts_with(p))).cloned().collect();
    if !gone.is_empty() {
        gone.iter().for_each(|k| drop(d.remove(k)));
        write_binary(path, d)?;
    }
    Ok(())
}

/// An empty Network Extension configuration store: NEConfigurationManager (NEVPNManager / NERelayManager /
/// NETunnelProviderManager loadFromPreferences) reads /Library/Preferences/com.apple.networkextension.plist by
/// absolute path, on a Mac the host's own (a keyed archive: Version, Generation, Index {UserMap,
/// ConfigurationProperties} + one entry per configuration). When it can't read it it asks com.apple.nehelper, which the
/// simulator runtime does not have: every load failed "IPC failed" (NEVPNErrorDomain 5, NEConfigurationErrorDomain 11)
/// where Apple's tvOS 27.2 simulator answers ok / 0 managers.
pub fn network_extension(path: &Path) -> Result<()> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
    let u = |n| Value::Uid(Uid::new(n));
    let empty = || dict([("NS.keys", Value::Array(vec![])), ("NS.objects", Value::Array(vec![])), ("$class", u(6))]);
    let objs = vec![
        "$null".into(),
        dict([("NS.keys", Value::Array(vec![u(2), u(4)])), ("NS.objects", Value::Array(vec![u(3), u(5)])), ("$class", u(6))]),
        "UserMap".into(),
        empty(),
        "ConfigurationProperties".into(),
        empty(),
        dict([("$classname", "NSMutableDictionary".into()), ("$classes", strs(&["NSMutableDictionary", "NSDictionary", "NSObject"]))]),
    ];
    let top = dict([("Version", 1.into()), ("Generation", 1.into()), ("Index", u(1))]);
    write_binary(path, dict([("$archiver", "NSKeyedArchiver".into()), ("$version", 100000.into()), ("$objects", Value::Array(objs)), ("$top", top)]))
}

/// RAM 14: the container's own macOS daemons (Darling's launchd jobs, x86_64) that the simulator never needs at load.
/// Mach-service daemons start on demand instead (a lookup from the guest still starts them); eventmonitor (launchd's
/// WatchPaths for the container's own jobs) and settingsd (the Linux desktop's appearance for macOS apps) not at all.
/// ~35 MB per phone. The copies in the prefix's upper layer are made from the installed ones at every boot.
/// launchd skips a job whose plist (or a folder above it) others can write, as on macOS, and the system bootstrap then
/// never started shellspawn: no phone booted where the user's umask is 002 (Ubuntu's default for login users).
pub fn host_daemons(lower: &Path, prefix: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    const ONDEMAND: [&str; 6] = ["com.apple.usernoted", "com.apple.locationd", "com.apple.coreservices.launchservicesd", "com.apple.securityd", "com.apple.aslmanager", "com.apple.diskarbitrationd"];
    const OFF: [&str; 2] = ["org.darlinghq.eventmonitor", "com.darlinghq.settingsd"];
    let (src, dst) = (lower.join("System/Library/LaunchDaemons"), prefix.join("System/Library/LaunchDaemons"));
    std::fs::create_dir_all(&dst)?;
    for d in [prefix.join("System"), prefix.join("System/Library"), dst.clone()] {
        if std::fs::metadata(&d)?.permissions().mode() & 0o022 != 0 {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    for name in ONDEMAND.iter().chain(&OFF) {
        let Some(mut p) = read_dict(&src.join(format!("{name}.plist"))) else { continue };
        if OFF.contains(name) {
            p.insert("Disabled".into(), true.into());
        } else if p.get("MachServices").is_some_and(|m| m.as_dictionary().is_none_or(|d| !d.is_empty())) {
            p.remove("RunAtLoad");
            p.remove("KeepAlive");
        } else {
            continue;
        }
        let f = dst.join(format!("{name}.plist"));
        write_xml(&f, p)?;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

/// Bundles a Mac host has under /System/Library that the simulator opens there by absolute path, not under its runtime
/// root; the booted runtime's own copies are linked into the prefix's upper layer at every boot:
/// - Speed 27: CoreSpotlight's localized strings ([NSBundle bundleWithPath:@"/System/Library/Frameworks/
///   CoreSpotlight.framework"]): without them every CoreSpotlight string was nil and Spotlight crashed on the first
///   typed letter; _ManagedAppDistribution_SwiftUI (visionOS) likewise (ManagedContentView's offer button had no label).
/// - the LinguisticData catalog: DataDeliveryServices (kbd) reads the UAF locales of the linguistic assets from
///   /System/Library/LinguisticData/Info.plist; without it no locale was supported, the mBERT asset was never downloaded
///   and NLContextualEmbedding.hasAvailableAssets stayed false where Apple's visionOS 27.2 simulator answers true.
/// - TextToSpeechMauiSupport (the built-in voices): without it AVSpeechSynthesisVoice.speechVoices() was empty.
/// - the SF Symbols catalogs (CoreGlyphs*.bundle): without them CLLocationButton.sizeThatFits was 1x1 (Apple: 204x51).
/// - AuthKitUI: the Sign in with Apple button's logo PDF and strings (+[AKUIBundleProvider bundle]). Darling's own tree
///   has a macOS stub there (its x86_64 binary stays): the runtime copy's entries it lacks are linked into a real
///   directory in the upper layer, which the overlay merges with Darling's. With the stub alone every app showing an
///   ASAuthorizationAppleIDButton aborted (assertion "page" in _DrawLogoPDFIntoContext).
/// - ARKitCore (no runtime has it: the host's macOS framework, Info.plist only): ARKit's errors take their descriptions
///   from it (the description is the key, e.g. "Adding an object failed."); with no such bundle visionOS
///   WorldTrackingProvider.addAnchor failed "com.apple.arkit error 200". A bundle with the host's identifier.
/// - Speed 27: geod seeds its resource manifest from /System/Library/GeoServicesData/ResourceManifest.json (the runtime
///   has none); without it Maps drew a bare globe grid. The seed only has to name a tile group: geod then fetches
///   Apple's current manifest and every resource in it itself (runtimes/geo-seed; 2611252: a tile group of Apple's
///   manifest, 2026-11-25).
pub fn host_bundles(runtime: &Path, prefix: &Path, lower: &Path, root: &Path) -> Result<()> {
    let rt = std::fs::canonicalize(runtime).unwrap_or_else(|_| runtime.to_path_buf());
    let sl = |p: &str| rt.join("System/Library").join(p);
    for p in [
        "Frameworks/CoreSpotlight.framework",
        "Frameworks/_ManagedAppDistribution_SwiftUI.framework",
        "LinguisticData",
        "CoreServices/CoreGlyphs.bundle",
        "CoreServices/CoreGlyphsPriority.bundle",
        "CoreServices/CoreGlyphsPrivate.bundle",
    ] {
        if sl(p).is_dir() {
            link(dv(&sl(p)), &prefix.join("System/Library").join(p));
        }
    }
    link(dv(&sl("PrivateFrameworks/TextToSpeechMauiSupport.framework")), &prefix.join("System/Library/PrivateFrameworks/TextToSpeechMauiSupport.framework"));
    let auth = "PrivateFrameworks/AuthKitUI.framework";
    if sl(auth).is_dir() {
        let dst = prefix.join("System/Library").join(auth);
        if dst.is_symlink() {
            std::fs::remove_file(&dst)?;
        }
        std::fs::create_dir_all(&dst)?;
        for e in std::fs::read_dir(sl(auth))?.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')) {
            if !lower.join("System/Library").join(auth).join(e.file_name()).exists() {
                link(dv(&e.path()), &dst.join(e.file_name()));
            }
        }
    }
    let ar = prefix.join("System/Library/PrivateFrameworks/ARKitCore.framework");
    if !lower.join("System/Library/PrivateFrameworks/ARKitCore.framework").exists() && !ar.join("Info.plist").is_file() {
        std::fs::create_dir_all(&ar)?;
        let info = [
            ("CFBundleIdentifier", "com.apple.ARKitCore"),
            ("CFBundleName", "ARKitCore"),
            ("CFBundlePackageType", "FMWK"),
            ("CFBundleDevelopmentRegion", "en"),
            ("CFBundleInfoDictionaryVersion", "6.0"),
        ];
        write_xml(&ar.join("Info.plist"), Value::Dictionary(info.into_iter().map(|(k, v)| (k.to_string(), Value::from(v))).collect()))?;
    }
    let g = root.join("runtimes/geo-seed/GeoServicesData");
    if !g.join("ResourceManifest.json").is_file() {
        std::fs::create_dir_all(&g)?;
        std::fs::write(g.join("ResourceManifest.json"), "{\"tileGroup\": [{\"identifier\": 2611252}], \"resource\": []}\n")?;
    }
    link(dv(&g), &prefix.join("System/Library/GeoServicesData"));
    Ok(())
}

/// Retags a thin x86_64 Mach-O's LC_BUILD_VERSION as the iOS simulator's (platform 7, minos 14.0): dyld_sim refuses
/// macOS-platform images that are not the host's /usr/lib/system libraries (as tools/debug/set_macho_platform.py)
fn sim_platform(mut b: Vec<u8>) -> Option<Vec<u8>> {
    let u32at = |b: &[u8], o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?));
    if u32at(&b, 0)? != 0xFEED_FACF {
        return None;
    }
    let (mut off, mut done) = (32usize, false);
    for _ in 0..u32at(&b, 16)? {
        let (cmd, size) = (u32at(&b, off)?, u32at(&b, off + 4)? as usize);
        if size < 8 || off.saturating_add(size) > b.len() {
            return None;
        }
        if cmd == 0x32 {
            let minos: u32 = 14 << 16;
            for (i, v) in [7, minos, minos].into_iter().enumerate() {
                b.get_mut(off + 8 + i * 4..off + 12 + i * 4)?.copy_from_slice(&v.to_le_bytes());
            }
            done = true;
        }
        off += size;
    }
    done.then_some(b)
}

fn mtime(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Copy + rename (running processes keep their mapping), preserving permissions & source mtime (the age check compares build times)
fn install(bytes: &[u8], when: Option<std::time::SystemTime>, mode: Option<u32>, dst: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dst.parent().unwrap_or(Path::new("/")))?;
    let tmp = PathBuf::from(format!("{}.heal.{}", dst.display(), std::process::id()));
    std::fs::write(&tmp, bytes)?;
    if let Some(m) = mode {
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(m & 0o777));
    }
    if let Some(t) = when {
        std::fs::File::options().write(true).open(&tmp)?.set_modified(t)?;
    }
    std::fs::rename(&tmp, dst)?;
    info!("prefix heal: installed {}", dst.display());
    Ok(())
}

fn file_mode(p: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).ok().map(|m| m.permissions().mode())
}

/// Makes the Darling pieces a boot uses match our build, so a recreated prefix can't lose fixes again (2026-11-01: the
/// prefix was recreated and lost the libsystem_kernel whose dserver RPC fix stops "Bad S2C call" aborts). A piece whose
/// build output (external/darling/build) is newer than the installed one goes into the install root (the lower layer
/// every prefix overlays); a differing copy in the prefix's own upper layer would shadow it and is replaced the same
/// way. Never older (2026-12-02): every checkout heals from its own build into the shared install, so a boot from a
/// checkout with an older Darling build put the old pieces back (the long AF_UNIX path fix: XCTest lost its IDE
/// session). libsystem_kernel and darlingserver share one RPC call table, so darlingserver follows libsystem_kernel's
/// choice (installed without it, every container's darlingserver aborted in its first calls, 2026-11-27).
/// libkqueue_sim is retagged for the simulator first. A64_PREFIX_HEAL=force: install the build even when older.
pub fn heal(root: &Path, lower: &Path, prefix: &Path, force: bool) {
    const PIECES: [(&str, &str); 5] = [
        ("src/external/xnu/darling/src/libsystem_kernel/libsystem_kernel.dylib", "usr/lib/system/libsystem_kernel.dylib"),
        ("src/external/libc/libsystem_c.dylib", "usr/lib/system/libsystem_c.dylib"),
        ("src/external/libsystem/libSystem.B.dylib", "usr/lib/libSystem.B.dylib"),
        ("src/external/libkqueue/libkqueue_sim.dylib", "usr/lib/darling/libkqueue_sim.dylib"),
        ("src/external/darlingserver/darlingserver", "../../bin/darlingserver"),
    ];
    let b = root.join("external/darling/build");
    if !b.is_dir() {
        return;
    }
    let (rpc, ds) = (root.join("external/darling/src/external/darlingserver/scripts/generate-rpc-wrappers.py"), b.join(PIECES[4].0));
    if mtime(&rpc).zip(mtime(&ds)).is_some_and(|(r, d)| r > d) {
        warn!("prefix heal: {} is older than its RPC table: rebuild it (ninja -C {} darlingserver)", ds.display(), b.display());
    }
    let same_meta = |a: &Path, b: &Path| -> bool {
        let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
        ma.len() == mb.len() && ma.modified().ok().zip(mb.modified().ok()).is_some_and(|(ta, tb)| ta == tb)
    };
    let mut kern_new = None;
    for (src, dst) in PIECES {
        let (built, inst) = (b.join(src), lower.join(dst));
        let host = dst.starts_with("..");
        let is_kqueue = dst.ends_with("libkqueue_sim.dylib");
        // Fast-path on warm boots: if size + mtime match, skip reading multi-MB Darling binaries from disk twice.
        let need_lower = force || !same_meta(&built, &inst);
        if need_lower {
            let Ok(mut bytes) = std::fs::read(&built) else {
                warn!("prefix heal: no build output {src} (not built?)");
                continue;
            };
            if is_kqueue {
                let Some(t) = sim_platform(bytes) else { continue };
                bytes = t;
            }
            if std::fs::read(&inst).ok().as_deref() != Some(&bytes[..]) {
                let mut new = force || mtime(&inst).is_none_or(|i| mtime(&built).is_some_and(|m| m > i));
                if host {
                    new = kern_new.unwrap_or(new);
                }
                if dst.ends_with("libsystem_kernel.dylib") {
                    kern_new = Some(new);
                }
                if new {
                    let mode = file_mode(&built).or_else(|| host.then_some(0o755));
                    if let Err(e) = install(&bytes, mtime(&built), mode, &inst) {
                        warn!("prefix heal: {}: {e:#}", inst.display());
                    }
                } else {
                    info!("prefix heal: kept the installed {} (newer than this checkout's build)", Path::new(dst).file_name().unwrap_or_default().to_string_lossy());
                }
            }
        }
        let p = prefix.join(dst);
        if host || !p.is_file() || (!force && same_meta(&inst, &p)) {
            continue;
        }
        if let Ok(i) = std::fs::read(&inst) {
            if std::fs::read(&p).ok().as_deref() != Some(&i[..]) {
                let _ = install(&i, mtime(&inst), file_mode(&inst), &p);
            }
        }
    }
}

/// Curated cache-only frameworks whose on-disk bundle contains `XPCServices/*.xpc` (iOS 27 ships their executables
/// only in `dyld_sim_shared_cache_arm64`). Without the on-disk executable `CFBundle` / `xpc_bundle` cannot resolve
/// the host framework for the embedded XPC service, so lookups such as `MTLCompilerService.xpc`,
/// `com.apple.photos.ImageConversionService.xpc`, `com.apple.photos.PCCService.xpc`, `ImageIOXPCService.xpc`,
/// `ResolverService.xpc`, and `com.apple.DocumentManagerCore.{Downloads,Rename}.xpc` fail with "No such process".
/// `libarm64jit` (`linux/arm64jit/host.cpp` `load_cached_paths` / `dyld_hides`) hides every extracted shared-cache
/// image from `dyld_sim` while keeping it visible to `CFBundle` / `xpc_bundle`.
///
/// Kept as a targeted allowlist (instead of scanning all 130+ system frameworks) so cold simulator boot does not
/// spend ~6.5 minutes running sequential `ipsw dyld extract` calls on unused frameworks.
const XPC_FRAMEWORKS: &[&str] = &[
    "System/Library/Frameworks/Metal.framework",
    "System/Library/Frameworks/ImageIO.framework",
    "System/Library/Frameworks/Photos.framework",
    "System/Library/Frameworks/PhotosUI.framework",
    "System/Library/Frameworks/ContactsUI.framework",
    "System/Library/PrivateFrameworks/MediaConversionService.framework",
    "System/Library/PrivateFrameworks/PhotoLibraryServicesCore.framework",
    "System/Library/PrivateFrameworks/FileProviderResolver.framework",
    "System/Library/PrivateFrameworks/DocumentManagerCore.framework",
    "System/Library/PrivateFrameworks/FileBrowsingServices.framework",
];

fn framework_executable_name(fw_dir: &Path, stem: &str) -> String {
    let plist_path = fw_dir.join("Info.plist");
    if let Some(dict) = read_dict(&plist_path) {
        if let Some(exe) = dict.get("CFBundleExecutable").and_then(|v| v.as_string()) {
            if !exe.is_empty() && !exe.contains('/') {
                return exe.to_string();
            }
        }
    }
    stem.to_string()
}

fn discover_xpc_frameworks(runtime: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for fw_rel in XPC_FRAMEWORKS {
        let fw_dir = runtime.join(fw_rel);
        if !fw_dir.is_dir() {
            continue;
        }
        let Some(stem) = fw_dir.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".framework")) else {
            continue;
        };
        let xpc_dir = fw_dir.join("XPCServices");
        let has_xpc = std::fs::read_dir(&xpc_dir)
            .ok()
            .is_some_and(|it| it.flatten().any(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".xpc"))));
        if !has_xpc {
            continue;
        }
        let name = framework_executable_name(&fw_dir, stem);
        let bin = fw_dir.join(&name);
        if std::fs::metadata(&bin).is_ok_and(|m| m.len() > 0) {
            continue;
        }
        found.push((fw_dir, name));
    }
    found.sort();
    found
}

fn extract_cached_framework(
    runtime: &Path,
    fw_dir: &Path,
    scratch: &Path,
    cache: &Path,
    dsc: Option<&crate::dyldcache::Cache>,
    name: &str,
) -> Result<()> {
    let out = fw_dir.join(name);
    if std::fs::metadata(&out).is_ok_and(|m| m.len() > 0) {
        return Ok(());
    }
    let rel = fw_dir.strip_prefix(runtime).unwrap_or(fw_dir);
    let cache_path = format!("/{}/{name}", rel.to_string_lossy().trim_start_matches('/'));
    let stage = fw_dir.join(format!(".{name}.extract.{}.tmp", std::process::id()));
    if let Some(dsc) = dsc {
        match dsc.extract_image(&cache_path, &stage) {
            Ok(bytes) => {
                std::fs::set_permissions(&stage, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
                std::fs::rename(&stage, &out)?;
                info!("extracted {cache_path} from the dyld cache ({} KB)", bytes >> 10);
                return Ok(());
            }
            Err(e) => {
                let _ = std::fs::remove_file(&stage);
                warn!("native dyld cache extract failed for {cache_path} ({e:#}); falling back to ipsw");
            }
        }
    }
    let tmp = scratch.join(format!("xpc-framework-extract-{name}"));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    info!("extracting {cache_path} from the dyld cache via ipsw...");
    let mut cmd = std::process::Command::new("ipsw");
    cmd.args(["dyld", "extract"]).arg(cache).args([cache_path.as_str(), "-o"]).arg(&tmp);
    if std::env::var_os("GOGC").is_none() {
        cmd.env("GOGC", "25");
    }
    if std::env::var_os("GOMEMLIMIT").is_none() {
        cmd.env("GOMEMLIMIT", "3GiB");
    }
    let res = cmd.output().map_err(|e| anyhow::anyhow!("need ipsw (dyld extract): {e}"))?;
    let extracted = [tmp.join(name), tmp.join(rel).join(name)].into_iter().find(|p| p.is_file());
    if !res.status.success() || extracted.is_none() {
        let stderr = String::from_utf8_lossy(&res.stderr);
        let _ = std::fs::remove_dir_all(&tmp);
        anyhow::bail!("ipsw dyld extract {cache_path} failed ({}): {}", res.status, stderr.trim());
    }
    std::fs::copy(extracted.unwrap(), &stage)?;
    std::fs::set_permissions(&stage, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    std::fs::rename(&stage, &out)?;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

/// Extracts on-disk executables for cache-only frameworks hosting embedded `XPCServices/*.xpc` bundles.
///
/// Streams each target Mach-O directly from the read-only memory-mapped dyld shared cache (`crate::dyldcache::Cache`)
/// in-process (~milliseconds, ~tens of MB RAM). Previously this ran up to 4 concurrent `ipsw dyld extract` Go
/// processes (~3.5-4 GB anonymous RSS each), causing a ~13-14.5 GB transient spike before Darling's overlay mount
/// that starved 16 GB CI runners. If native extraction ever fails on an unexpected cache layout, it falls back
/// strictly sequentially to `ipsw dyld extract` with a bounded Go heap (`GOGC=25`, `GOMEMLIMIT=3GiB`).
pub fn extract_xpc_frameworks(runtime: &Path, scratch: &Path) -> Result<()> {
    let cache = runtime.join("System/Library/Caches/com.apple.dyld/dyld_sim_shared_cache_arm64");
    anyhow::ensure!(cache.is_file(), "missing cache {}", cache.display());
    let pending: Vec<(PathBuf, String)> = discover_xpc_frameworks(runtime)
        .into_iter()
        .filter(|(fw_dir, name)| !std::fs::metadata(fw_dir.join(name)).is_ok_and(|m| m.len() > 0))
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let dsc = match crate::dyldcache::Cache::open(runtime) {
        Ok(c) => Some(c),
        Err(e) => {
            warn!("failed to open dyld cache for native extraction ({e:#}); falling back to sequential ipsw");
            None
        }
    };
    let mut metal_err: Option<anyhow::Error> = None;
    for (fw_dir, name) in &pending {
        if let Err(e) = extract_cached_framework(runtime, fw_dir, scratch, &cache, dsc.as_ref(), name) {
            if name == "Metal" {
                metal_err = Some(e);
            } else {
                warn!("{name}.framework: {e:#}; embedded XPC services may not resolve");
            }
        }
    }
    if let Some(e) = metal_err {
        return Err(e);
    }
    Ok(())
}

/// Backwards-compatible wrapper for extracting Metal (plus peer XPC-hosting frameworks) from the dyld cache.
pub fn metal_framework(runtime: &Path, scratch: &Path) -> Result<()> {
    extract_xpc_frameworks(runtime, scratch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_widgets() {
        let d = |kv: &[(&str, Value)]| Value::Dictionary(kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect());
        let folder = d(&[("listType", "folder".into()), ("iconLists", Value::Array(vec![strs(&["a"])]))]);
        let stack = d(&[("iconType", "custom".into()), ("elementType", "stack".into()), ("elements", Value::Array(vec![d(&[("widgetIdentifier", "w".into())])]))]);
        let page = Value::Array(vec![
            "com.apple.app".into(),
            d(&[("elementType", "widget".into())]),
            d(&[("elementType", "shortcutsSingle".into())]),
            d(&[("iconType", "custom".into()), ("elementType", "suggestions".into())]),
            d(&[("iconType", "custom".into()), ("uniqueIdentifier", "x".into())]),
            folder.clone(),
            stack,
        ]);
        let got = strip(d(&[("iconLists", Value::Array(vec![page]))]));
        assert_eq!(got, d(&[("iconLists", Value::Array(vec![Value::Array(vec!["com.apple.app".into(), folder])]))]));
    }

    #[test]
    fn retags_build_version() {
        let mut b = vec![0u8; 32 + 24];
        b[..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
        b[16..20].copy_from_slice(&1u32.to_le_bytes());
        b[32..36].copy_from_slice(&0x32u32.to_le_bytes());
        b[36..40].copy_from_slice(&24u32.to_le_bytes());
        b[40..44].copy_from_slice(&1u32.to_le_bytes());
        let t = sim_platform(b).unwrap();
        assert_eq!(&t[40..52], &[7, 0, 0, 0, 0, 0, 14, 0, 0, 0, 14, 0]);
    }

    #[test]
    fn discovers_cache_only_xpc_frameworks() {
        let root = std::env::temp_dir().join(format!("x86sim-prep-xpc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fw = root.join("System/Library/Frameworks");
        let pfw = root.join("System/Library/PrivateFrameworks");

        // Allowlisted cache-only framework with XPCServices/*.xpc -> discovered.
        std::fs::create_dir_all(fw.join("Metal.framework/XPCServices/MTLCompilerService.xpc")).unwrap();
        // Allowlisted framework whose binary is already present on disk -> skipped.
        std::fs::create_dir_all(fw.join("ImageIO.framework/XPCServices/ImageIOXPCService.xpc")).unwrap();
        std::fs::write(fw.join("ImageIO.framework/ImageIO"), b"macho").unwrap();
        // Non-allowlisted framework with XPCServices -> skipped to keep cold boot fast.
        std::fs::create_dir_all(pfw.join("UnusedHost.framework/XPCServices/Unused.xpc")).unwrap();
        // Allowlisted private framework with custom CFBundleExecutable -> discovered with Info.plist executable name.
        let custom = pfw.join("DocumentManagerCore.framework");
        std::fs::create_dir_all(custom.join("XPCServices/Helper.xpc")).unwrap();
        let mut info = Dictionary::new();
        info.insert("CFBundleExecutable".into(), Value::String("CustomDocMgr".into()));
        write_xml(&custom.join("Info.plist"), Value::Dictionary(info)).unwrap();

        let got: Vec<String> = discover_xpc_frameworks(&root).into_iter().map(|(_, n)| n).collect();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(got, vec!["Metal".to_string(), "CustomDocMgr".to_string()]);
    }

    #[test]
    fn extracts_xpc_framework_natively_without_ipsw() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("x86sim-prep-native-xpc-{}", std::process::id()));
        let scratch = root.join("scratch");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("System/Library/Frameworks/Metal.framework/XPCServices/MTLCompilerService.xpc")).unwrap();
        let cache_dir = crate::dyldcache::Cache::cache_dir(&root);
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();

        let text_vm: u64 = 0x1_8000_0000;
        let mut dsc = vec![0u8; 0x8000];
        dsc[..16].copy_from_slice(b"dyld_v1   arm64\0");
        dsc[0x10..0x14].copy_from_slice(&0x200u32.to_le_bytes());
        dsc[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        dsc[0x1c0..0x1c4].copy_from_slice(&0x300u32.to_le_bytes());
        dsc[0x1c4..0x1c8].copy_from_slice(&1u32.to_le_bytes());
        dsc[0x200..0x208].copy_from_slice(&text_vm.to_le_bytes());
        dsc[0x208..0x210].copy_from_slice(&0x4000u64.to_le_bytes());
        dsc[0x210..0x218].copy_from_slice(&0x4000u64.to_le_bytes());
        let img_path = b"/System/Library/Frameworks/Metal.framework/Metal";
        dsc[0x300..0x308].copy_from_slice(&text_vm.to_le_bytes());
        dsc[0x318..0x31c].copy_from_slice(&0x340u32.to_le_bytes());
        dsc[0x340..0x340 + img_path.len()].copy_from_slice(img_path);

        // Minimal 64-bit arm64 MH_DYLIB with a single __TEXT segment at 0x4000
        let mut lc = [0u8; 72];
        lc[0..4].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
        lc[4..8].copy_from_slice(&72u32.to_le_bytes());
        lc[8..14].copy_from_slice(b"__TEXT");
        lc[24..32].copy_from_slice(&text_vm.to_le_bytes());
        lc[32..40].copy_from_slice(&0x4000u64.to_le_bytes());
        lc[40..48].copy_from_slice(&0x4000u64.to_le_bytes());
        lc[48..56].copy_from_slice(&0x4000u64.to_le_bytes());
        lc[56..60].copy_from_slice(&5u32.to_le_bytes());
        lc[60..64].copy_from_slice(&5u32.to_le_bytes());
        let mh: [u32; 8] = [0xfeed_facf, 0x0100_000c, 0, 0x6, 1, 72, 0x8000_0085, 0];
        for (i, w) in mh.into_iter().enumerate() {
            dsc[0x4000 + i * 4..0x4000 + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        dsc[0x4020..0x4020 + 72].copy_from_slice(&lc);
        std::fs::write(cache_dir.join(crate::dyldcache::CACHE_NAME), &dsc).unwrap();

        extract_xpc_frameworks(&root, &scratch).expect("native extraction succeeds without ipsw");

        let out = root.join("System/Library/Frameworks/Metal.framework/Metal");
        let meta = std::fs::metadata(&out).unwrap();
        assert_eq!(meta.len(), 0x4000);
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        let bytes = std::fs::read(&out).unwrap();
        assert!(crate::macho::FileImage::parse(&bytes).is_some());
        let _ = std::fs::remove_dir_all(&root);
    }
}
