//! `x86sim dev status`: every piece of the toolchain, from the files setup writes (the SDK's darwin-sdk-version.txt
//! against the pinned xtool's stamp, each tool's install dir)
use super::setup::{self, job::Job};
use super::{dev_home, home, linux_id, output, pins, sdk_bundle, swift, which, SWIFT_VERSION};
use serde::Serialize;
use std::collections::BTreeMap;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Piece {
    /// swift, xtool, packages, sdk, tools, sysroot, device, cocoapods, rust, swiftbuild, carthage, xcodegen, tuist,
    /// lldb, xcresulttool
    pub id: &'static str,
    pub title: &'static str,
    /// ok, missing, stale (installed, but not the pinned version), warn (optional / partly there)
    pub state: &'static str,
    pub detail: String,
    /// what to do (empty when nothing); `x86sim dev setup <piece>` when x86Sim can do it
    pub fix: String,
}

/// `x86sim dev status --json`, MCP dev_status: the app toolchain's state
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Status {
    pub schema: crate::json::Schema<2>,
    /// the install mode (`x86sim dev setup --mode`): full (the SDK from Xcode.xip), no-xcode (a sysroot from an
    /// iPhone or Apple's public iOS update), or "" before the first setup
    pub mode: String,
    pub pieces: Vec<Piece>,
    /// SDK platforms (iPhoneSimulator, AppleTVSimulator, ...)
    pub platforms: Vec<String>,
    /// simulator builds work (Swift, current xtool, a current SDK with the simulator platforms)
    pub ready_sim: bool,
    /// device installs work (ready_sim's pieces with iPhoneOS, plus pymobiledevice3 and an xtool sign-in)
    pub ready_device: bool,
    pub job: Option<Job>,
    /// the external tools setup installs: name -> pinned version (or commit)
    pub pins: BTreeMap<String, String>,
}

impl Piece {
    pub fn new(id: &'static str, title: &'static str, state: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Piece {
        Piece { id, title, state, detail: detail.into(), fix: fix.into() }
    }
}

/// The system packages xtool's build and the toolchain need, as one install command for this distribution
pub fn packages_command() -> String {
    let (id, like, _) = linux_id();
    let fam = format!("{id} {like}");
    if fam.contains("arch") {
        "sudo pacman -S --needed usbmuxd zip base-devel git libimobiledevice openssl poppler libheif ninja rsync".into()
    } else if fam.contains("debian") || fam.contains("ubuntu") {
        "sudo apt install build-essential git zip unzip curl pkg-config libimobiledevice-dev libssl-dev libcurl4-openssl-dev libxml2-dev libncurses6 python3 python3-venv usbmuxd poppler-utils libheif-examples libheif-plugin-libde265 ninja-build rsync (Ubuntu 24.04's libimobiledevice is too old for xtool: docs/BUILDING-APPS.md)".into()
    } else if fam.contains("fedora") || fam.contains("rhel") {
        "sudo dnf install gcc gcc-c++ make git zip unzip curl pkgconf libimobiledevice-devel openssl-devel libcurl-devel libxml2-devel ncurses-libs python3 usbmuxd poppler-utils libheif-tools ninja-build rsync".into()
    } else {
        "install: a C compiler, git, zip, curl, pkg-config, libimobiledevice (development files), openssl (development files), python3 with venv, usbmuxd (docs/BUILDING-APPS.md)".into()
    }
}

fn pkg_config_ok() -> bool {
    Command::new("pkg-config").args(["--exists", "libimobiledevice-1.0", "openssl"]).stdin(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn status() -> Status {
    let mut v = vec![];

    // Swift
    let sw = swift();
    let managed = dev_home().join("swift/usr/bin/swift").exists();
    v.push(match &sw {
        Some((p, ver)) if ver.starts_with("6.4") || ver.starts_with("6.3") => {
            Piece::new("swift", "Swift", "ok", format!("Swift {ver} ({}{})", p.display(), if managed { ", installed by x86Sim" } else { "" }), "")
        }
        Some((p, ver)) => Piece::new("swift", "Swift", "stale", format!("Swift {ver} at {}: the SDK needs 6.4 (Xcode 27) or 6.3 (Xcode 26)", p.display()), "x86sim dev setup swift"),
        None => Piece::new("swift", "Swift", "missing", "no swift on PATH", format!("x86sim dev setup swift (downloads Swift {SWIFT_VERSION} from swift.org into {}, no root)", dev_home().display())),
    });

    // xtool (+ rcodesign, ipsw: the installer's step 3)
    let xt = home().join(".local/bin/xtool");
    let pinned = &pins::get("xtool").commit;
    let have = if xt.exists() { output(&xt, &["--version"]).unwrap_or_default() } else { String::new() };
    let commit = have.split_whitespace().last().unwrap_or("").to_string();
    let extras: Vec<&str> = ["rcodesign", "ipsw"].into_iter().filter(|t| !home().join(".local/bin").join(t).exists()).collect();
    let xtool_state = if !xt.exists() {
        "missing"
    } else if !pinned.is_empty() && commit != *pinned {
        "stale"
    } else if !extras.is_empty() {
        "warn"
    } else {
        "ok"
    };
    let short = |s: &str| s.chars().take(9).collect::<String>();
    v.push(Piece::new(
        "xtool",
        "xtool",
        xtool_state,
        match xtool_state {
            "missing" => "not installed (built from source, about 7 minutes)".to_string(),
            "stale" => format!("commit {} installed, x86Sim pins {}", short(&commit), short(pinned)),
            "warn" => format!("commit {}; missing {}", short(&commit), extras.join(", ")),
            _ => format!("commit {}, rcodesign, ipsw", short(&commit)),
        },
        if xtool_state == "ok" { "" } else { "x86sim dev setup toolchain" },
    ));
    // system packages: only what building xtool needs, and only while xtool isn't built
    if xtool_state == "missing" || xtool_state == "stale" {
        let miss: Vec<&str> = ["git", "zip", "cc", "python3", "pkg-config"].into_iter().filter(|t| which(t).is_none()).collect();
        let ok = miss.is_empty() && pkg_config_ok();
        v.push(Piece::new(
            "packages",
            "System packages",
            if ok { "ok" } else { "missing" },
            if ok {
                "compiler, git, libimobiledevice, openssl".to_string()
            } else if miss.is_empty() {
                "libimobiledevice or openssl development files missing".to_string()
            } else {
                format!("missing: {}", miss.join(", "))
            },
            if ok { String::new() } else { packages_command() },
        ));
    }

    // the Darwin SDK
    let md = setup::mode();
    let bundle = sdk_bundle();
    let expected = &pins::get("xtool").sdk_stamp;
    let stamp = std::fs::read_to_string(bundle.join("darwin-sdk-version.txt")).map(|s| s.trim().to_string()).unwrap_or_default();
    let mut platforms: Vec<String> =
        std::fs::read_dir(bundle.join("Developer/Platforms")).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".platform").map(String::from)).collect();
    platforms.sort();
    let sims: Vec<&str> = platforms.iter().filter(|p| p.ends_with("Simulator")).map(|s| s.as_str()).collect();
    let sdk_state = if !bundle.exists() {
        "missing"
    } else if stamp != *expected {
        "stale"
    } else if sims.is_empty() {
        "warn"
    } else {
        "ok"
    };
    let xip_fix = "x86sim dev setup sdk --xip /path/to/Xcode_27.xip (Xcode 27 from developer.apple.com/download/all, free Apple ID)";
    v.push(Piece::new(
        "sdk",
        "iOS SDK",
        sdk_state,
        match sdk_state {
            "missing" if md == "no-xcode" => "no-Xcode mode: device builds use the sysroot (stubs from an iPhone or Apple's iOS update); simulator builds need the full SDK".to_string(),
            "missing" => "not built yet: it comes from Xcode.xip (one download from Apple)".to_string(),
            "stale" => format!("built by an older xtool (stamp '{}', the pinned xtool needs '{expected}'): rebuilt from Xcode.xip", if stamp.is_empty() { "none" } else { &stamp }),
            "warn" => format!("{} without simulator platforms: an Xcode with the simulator SDKs is needed for x86Sim builds", platforms.join(", ")),
            _ => format!("{} ({})", platforms.join(", "), bundle.display()),
        },
        match sdk_state {
            "ok" => "",
            "stale" => "x86sim dev setup repair (or setup sdk --xip PATH)",
            _ => xip_fix,
        },
    ));

    // tool files an older install wrote (links into omarchy-apple-dev's checkout, another x86sim's path)
    let stale = super::tools::stale();
    if let Some(first) = stale.first() {
        v.push(Piece::new(
            "tools",
            "Tool files",
            "stale",
            format!("{} from an older install ({}{})", stale.len(), first.display(), if stale.len() > 1 { ", ..." } else { "" }),
            "x86sim dev setup repair",
        ));
    }

    // device installs and publishing (optional for x86Sim)
    let venv = home().join("pymobile3-venv/bin/python").exists();
    // xtool reads its sign-in only from ~/.config/xtool/data/XTLAuthToken (it does not consult XDG_CONFIG_HOME);
    // an older build's ~/.local/share/xtool is never read, so it does not count as signed in
    let auth = home().join(".config/xtool/data/XTLAuthToken").exists();
    v.push(Piece::new(
        "device",
        "Real devices",
        if venv && auth { "ok" } else { "warn" },
        match (venv, auth) {
            (true, true) => "pymobiledevice3 and an Apple ID sign-in: device installs work".to_string(),
            (true, false) => "pymobiledevice3 ready; not signed in to an Apple ID (only for installs on a real iPhone)".to_string(),
            (false, _) => "pymobiledevice3 not installed (only for real iPhones; the toolchain step installs it)".to_string(),
        },
        if auth { "" } else { "x86sim account login --signing-only (or Settings > Apple Account in the launcher)" },
    ));

    // the no-Xcode sysroot
    if md == "no-xcode" {
        v.push(setup::nosdk::piece());
    }
    // optional: CocoaPods (React Native, Expo, Flutter plugins with a Podfile), Rust apps, Swift Build (Xcode
    // projects), dependency managers and project generators (Carthage, XcodeGen, Tuist)
    v.push(setup::pods::piece());
    v.push(setup::rust::piece());
    v.push(setup::swiftbuild::piece());
    v.extend(setup::gen::pieces());

    // the Swift toolchain's lldb for `x86sim debug` (optional: /usr/bin/lldb is the fallback)
    v.push(swift_lldb_status());
    // Apple's xcresulttool from the same Xcode.xip, set up to run in a phone (core xctest::xcrt): it reads result
    // bundles (x86sim xcresulttool, xcrun xcresulttool); missing or from another Xcode than the SDK's is an error
    v.push(xcrt_status());

    let ok = |id: &str| v.iter().any(|p| p.id == id && (p.state == "ok" || (id == "xtool" && p.state == "warn")));
    let ready_sim = ok("swift") && ok("xtool") && ok("sdk");
    let ready_device = ready_sim && platforms.iter().any(|p| p == "iPhoneOS") && venv && auth;
    let pins = pins::all().iter().map(|(k, p)| (k.clone(), if p.version.is_empty() { p.commit.clone() } else { p.version.clone() })).collect();
    Status { mode: md, pieces: v, platforms, ready_sim, ready_device, job: setup::job::job(), pins, ..Default::default() }
}

/// The "lldb" status piece (crate::swiftlldb)
fn swift_lldb_status() -> Piece {
    let (state, detail, fix) = crate::swiftlldb::status();
    let detail = if state == "ok" { format!("{detail} (x86sim debug: Swift values, po, expression)") } else { format!("{detail}; x86sim debug uses /usr/bin/lldb (no Swift values)") };
    Piece::new("lldb", "Swift lldb", state, detail, fix)
}

/// The "xcresulttool" status piece: Apple's xcresulttool set up to run in a phone (core xctest::xcrt)
fn xcrt_status() -> Piece {
    let (ok, detail) = crate::xctest::xcrt::check(true);
    Piece::new("xcresulttool", "Apple's xcresulttool (from Xcode.xip, in a phone)", if ok { "ok" } else { "missing" }, detail, if ok { "" } else { "x86sim dev setup sdk --xip Xcode.xip" })
}
