//! arm64 devices of the phone models (`x86sim device`): the models (cli/lib/devicetypes-a64.json, Xcode's device
//! types), the runtimes in runtimes/ per platform, and new devices (var/device-a64-<name>: model, name, runtime files,
//! then sim.env and the rest from crate::mksimdevice). A new device on the base phone's runtime starts as a copy
//! (reflinks) of var/device-a64's data once that has booted, so its first boot is a normal boot.
use crate::aot::repo_root;
use crate::devlife::runtime_dir;
use crate::sim::{platform_name, runtime_allows, runtime_restricted_to, runtime_unsupported};
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

pub const DEFAULT_RT: &str = "ios-27.2-24B8117-arm64";
/// device-a64-<slug>: every path in the phone grows with it, and Unix socket paths are short
const MAX_SLUG: usize = 24;

/// A devicetypes-a64.json entry
#[derive(serde::Deserialize, Clone)]
pub struct Model {
    #[serde(skip)]
    pub name: String,
    pub model: String,
    pub w: String,
    pub h: String,
    pub scale: String,
    #[serde(default = "ios")]
    pub platform: String,
}

fn ios() -> String {
    "ios".into()
}

/// The models in the file's order
pub fn models() -> Result<Vec<Model>> {
    let txt = std::fs::read_to_string(repo_root().join("cli/lib/devicetypes-a64.json"))?;
    let map: std::collections::HashMap<String, Model> = serde_json::from_str(&txt)?;
    let mut v: Vec<Model> = map.into_iter().map(|(name, m)| Model { name, ..m }).collect();
    v.sort_by_key(|m| txt.find(&format!("\"{}\":", m.name)));
    Ok(v)
}

/// An installed arm64 runtime of a platform: (version, build, runtimes/ dir)
#[derive(Clone, PartialEq)]
pub struct Runtime {
    pub version: String,
    pub build: String,
    pub dir: String,
}

impl Runtime {
    pub fn root(&self) -> PathBuf {
        repo_root().join("runtimes").join(&self.dir).join("RuntimeRoot")
    }

    fn takes(&self, model_id: &str) -> bool {
        runtime_allows(&self.root(), model_id)
    }

    /// A build made for this model (the iPhone Duo's 27.2 build)
    fn made_for(&self, model_id: &str) -> bool {
        runtime_restricted_to(&self.root()).iter().any(|m| m == model_id)
    }

    fn refuses(&self, model_id: &str) -> bool {
        runtime_unsupported(&self.root()).iter().any(|m| m == model_id)
    }
}

/// The platform's runtimes in runtimes/, oldest first (within a version a build limited to some models last)
pub fn runtimes(platform: &str) -> Vec<Runtime> {
    let mut v: Vec<Runtime> = std::fs::read_dir(repo_root().join("runtimes"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let dir = e.file_name().to_string_lossy().into_owned();
            let rest = dir.strip_prefix(platform)?.strip_prefix('-')?.strip_suffix("-arm64")?;
            let (version, build) = rest.split_once('-')?;
            let ok = !version.is_empty() && version.bytes().all(|c| c.is_ascii_digit() || c == b'.') && !build.is_empty() && build.bytes().all(|c| c.is_ascii_alphanumeric());
            let (version, build) = (version.to_string(), build.to_string());
            (ok && e.path().join("RuntimeRoot").is_dir()).then_some(Runtime { version, build, dir })
        })
        .collect();
    v.sort_by_cached_key(|r| (vkey(&r.version), !runtime_restricted_to(&r.root()).is_empty(), r.build.clone()));
    v
}

/// A version's numbers, for ordering
pub fn vkey(v: &str) -> Vec<u32> {
    v.split('.').map(|x| x.parse().unwrap_or(0)).collect()
}

/// `x86sim device list`: each var/device-a64* with a sim.env
pub fn list_text() -> String {
    list().into_iter().map(|[d, model, screen, plat, ver, name]| format!("{d:24} {model:24} {screen}  {plat:7} {ver:5} {name}\n")).collect()
}

/// `x86sim device runtimes`
pub fn runtimes_text() -> String {
    crate::sim::PLATFORMS.iter().flat_map(|p| runtimes(p).into_iter().map(move |r| format!("{:8} {:6} {:10} {}\n", platform_name(p), r.version, r.build, r.dir))).collect()
}

/// (dir name, model name or id, screen, platform name, version, device name) of each var/device-a64* with a sim.env
pub fn list() -> Vec<[String; 6]> {
    let names: std::collections::HashMap<String, String> = models().unwrap_or_default().into_iter().map(|m| (m.model, m.name)).collect();
    let var = repo_root().join("var");
    let mut dirs: Vec<String> = std::fs::read_dir(&var)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|d| d.starts_with("device-a64") && var.join(d).join("sim.env").exists())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .map(|d| {
            let p = var.join(&d);
            let env = std::fs::read_to_string(p.join("sim.env")).unwrap_or_default();
            let g = |k: &str| env.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).unwrap_or("").to_string();
            let model = g("SIMULATOR_MODEL_IDENTIFIER");
            let (plat, ver) = crate::sim::parse_runtime_dir(&runtime_dir(&p)).map(|(p, v, _)| (platform_name(p), v)).unwrap_or(("iOS", "?".into()));
            [d, names.get(&model).cloned().unwrap_or(model), format!("{}x{}", g("SIMULATOR_MAINSCREEN_WIDTH"), g("SIMULATOR_MAINSCREEN_HEIGHT")), plat.into(), ver, g("SIMULATOR_DEVICE_NAME")]
        })
        .collect()
}

/// What the base phone's keyboard learned stays there (issue #113): a new device in Apple's simulator has none of it,
/// and its hardware-keyboard state kept a new device's software keyboard minimized
const FRESH_KEYBOARD: [&str; 4] = ["Library/Keyboard", "Library/Preferences/com.apple.keyboard.preferences.plist", "Library/Preferences/com.apple.keyboard.plist", "hwkeyboard"];

pub fn fresh_keyboard(data: &Path) {
    for x in FRESH_KEYBOARD {
        let p = data.join(x);
        if p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// The runtime a new device of `model` gets: the build made for it, else the default iOS runtime, else the platform's
/// newest that takes it; `os` picks one by version, build or dir
fn pick_runtime(model: &Model, os: Option<&str>) -> Result<String> {
    let plat = &model.platform;
    let id = &model.model;
    let rts = runtimes(plat);
    let fits: Vec<&Runtime> = rts.iter().filter(|r| r.takes(id)).collect();
    let own: Vec<&&Runtime> = fits.iter().filter(|r| r.made_for(id)).collect();
    let refused = |r: &&Runtime| r.refuses(id);
    let Some(newest) = fits.last() else {
        let no: Vec<String> = rts.iter().filter(refused).map(|r| format!("{} ({})", r.version, r.build)).collect();
        let why = if no.is_empty() { String::new() } else { format!(" ({} does not support it)", no.join(", ")) };
        bail!("{} needs a {} runtime that supports it in runtimes/{why} (x86sim runtime list {plat}, then fetch BUILD)", model.name, platform_name(plat));
    };
    let Some(os) = os else {
        return Ok(match own.first() {
            Some(r) => r.dir.clone(),
            None if plat == "ios" && fits.iter().any(|r| r.dir == DEFAULT_RT) => DEFAULT_RT.into(),
            None => newest.dir.clone(),
        });
    };
    let is = |r: &Runtime| [&r.version, &r.build, &r.dir].iter().any(|x| *x == os);
    let hit: Vec<&&Runtime> = fits.iter().filter(|r| is(r)).collect();
    if let Some(r) = hit.iter().find(|r| own.contains(r)).or(hit.first()) {
        return Ok(r.dir.clone());
    }
    if let Some(r) = rts.iter().filter(|r| is(r)).find(refused) {
        bail!(
            "{} {} ({}) does not support {} (Apple's simulator refuses it too); --ios one of: {}",
            platform_name(plat),
            r.version,
            r.build,
            model.name,
            fits.iter().map(|r| r.build.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    bail!("--ios one of: {}", fits.iter().map(|r| r.version.as_str()).collect::<Vec<_>>().join(", "))
}

/// A new device of `model` (a name in devicetypes-a64.json) on the runtime `os` picks; returns its dir. The report of
/// copying the base phone's data goes to `log`.
pub fn create(model: &str, os: Option<&str>, name: Option<&str>, log: &mut dyn std::io::Write) -> Result<PathBuf> {
    let all = models()?;
    let Some(m) = all.iter().find(|m| m.name == model) else {
        bail!("--model one of: {}", all.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", "));
    };
    let rt = pick_runtime(m, os)?;
    let name = name.unwrap_or(model);
    let var = repo_root().join("var");
    let full = crate::devlife::slug_full(name);
    let slug = crate::devlife::slug(name);
    let mut dev = var.join(format!("device-a64-{slug}"));
    // two long names that start alike
    let mut n = 2;
    while slug != full && dev.exists() {
        let short: String = full.chars().take(MAX_SLUG - 3).collect();
        dev = var.join(format!("device-a64-{}-{n}", short.trim_matches('-')));
        n += 1;
    }
    if dev.exists() {
        bail!("{} exists", dev.display());
    }
    std::fs::create_dir_all(&dev)?;
    for (f, v) in [("model", model), ("name", name), ("runtime", &rt)] {
        std::fs::write(dev.join(f), format!("{v}\n"))?;
    }
    let base = var.join("device-a64");
    if rt == runtime_dir(&base) && base.join("data/var/db/lsd").is_dir() {
        let ok = std::process::Command::new("cp").args(["-a", "--reflink=auto"]).arg(base.join("data")).arg(dev.join("data")).status()?.success();
        if !ok {
            bail!("copying {} failed", base.join("data").display());
        }
        crate::devlife::clean_copy(&dev).map_err(|(p, e)| anyhow::anyhow!("{}: {e}", p.display()))?;
        fresh_keyboard(&dev.join("data"));
        // the copy's stores keep var/device-a64's absolute paths (lsd's csstore: every app's container)
        if let Err(e) = crate::repath::repath(&dev, &base, false, log) {
            writeln!(log, "device-repath: {e:#}")?;
        }
    }
    let state = std::env::var_os("A64_STATE").map(PathBuf::from).unwrap_or_else(|| var.join("run-a64"));
    let env = crate::mksimdevice::Env::process()
        .set("X86SIM_ARCH", "arm64")
        .set("X86SIM_DEVICE", &dev)
        .set("X86SIM_RUNTIME", repo_root().join("runtimes").join(&rt).join("RuntimeRoot"))
        .set("X86SIM_STATE", state)
        .set("X86SIM_JOBLOG", "1");
    crate::mksimdevice::make(&dev, &[], &env)?;
    // Default new iOS/iPadOS devices to disconnected hardware keyboard so tapping text fields
    // immediately opens the on-screen iOS software keyboard while host keyboard input still works
    // (toggleable live anytime via `x86sim keyboard hardware on|off` or `F6`/`Ctrl+Shift+K`).
    if m.platform == "ios" {
        let hwkb = dev.join("data/hwkeyboard");
        if !hwkb.exists() {
            if let Some(parent) = hwkb.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&hwkb, "disconnected\n");
        }
    }
    Ok(dev)
}

#[cfg(test)]
mod tests {
    // issue #113: the keyboard state goes, nothing else of the copy does (twice: a second pass finds nothing)
    #[test]
    fn fresh_keyboard_keeps_the_rest() {
        let data = std::env::temp_dir().join(format!("fresh-keyboard-{}", std::process::id()));
        let keep = [
            "Library/Preferences/com.apple.Preferences.plist",
            "Library/Preferences/com.apple.textInput.keyboardServices.textReplacement.plist",
            "Containers/Data/Application/X/Library/Preferences/com.example.plist",
        ];
        for f in keep.iter().chain(&["Library/Keyboard/en-dynamic.lm/x", "Library/Preferences/com.apple.keyboard.preferences.plist", "Library/Preferences/com.apple.keyboard.plist", "hwkeyboard"]) {
            std::fs::create_dir_all(data.join(f).parent().unwrap()).unwrap();
            std::fs::write(data.join(f), "x").unwrap();
        }
        super::fresh_keyboard(&data);
        super::fresh_keyboard(&data);
        assert!(super::FRESH_KEYBOARD.iter().all(|x| data.join(x).symlink_metadata().is_err()));
        assert!(keep.iter().all(|k| data.join(k).exists()));
        let _ = std::fs::remove_dir_all(&data);
    }
}
