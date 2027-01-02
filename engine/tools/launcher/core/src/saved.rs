//! Saved device states (x86sim saved; MCP sim_saved; pool up --from; x86sim test --from-saved): a device folder taken
//! while the device is off, in var/saved/<slug>/device (a reflink copy), described by var/saved/<slug>/saved.json. A
//! restore makes a new device of it the way clone does: its own paths, name and UDID.
use crate::aot::repo_root;
use crate::devlife::{self, realpath, Lifecycle};
use crate::exit::fail;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// cli/x86sim
pub use crate::aot::x86sim_cli as x86sim;

/// saved.json
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Meta {
    pub name: String,
    /// the device's name, and its folder
    pub from: String,
    pub from_path: String,
    pub model: String,
    pub runtime: String,
    /// it had reached its home screen: its copies boot without the first boot's work
    pub home_reached: bool,
    /// unix seconds
    pub created: i64,
}

/// `x86sim saved list --json`, MCP sim_saved list: the saved device states
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Saved {
    pub schema: crate::json::Schema<1>,
    pub saved: Vec<Entry>,
}

/// A saved state
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Entry {
    #[serde(flatten)]
    pub meta: Meta,
    /// its folder name
    pub id: String,
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_mb: Option<i64>,
}

fn var() -> PathBuf {
    realpath(&repo_root().join("var"))
}

/// var/saved
pub fn saved_dir() -> PathBuf {
    var().join("saved")
}

/// A saved state's (or device's) folder name from its name (devlife::slug); exit 2 when it has no letter or digit
pub fn slug(name: &str) -> Result<String> {
    Some(devlife::slug(name)).filter(|s| !s.is_empty()).ok_or_else(|| fail(2, "give it a name (letters or digits)"))
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// A device's folder (real path) by name, folder name, path or UDID
pub fn device_dir(key: &str) -> Option<PathBuf> {
    crate::instance::pick(key).map(|i| realpath(&i.dir))
}

/// `du -sm --apparent-size` in MB
pub fn size_mb(path: &Path) -> Option<i64> {
    let o = devlife::output_within(Command::new("du").args(["-sm", "--apparent-size"]).arg(path), Duration::from_secs(120))?;
    String::from_utf8_lossy(&o.stdout).split_whitespace().next()?.parse().ok()
}

/// src's contents into a new folder dst (reflinks where the file system has them), run state left out
fn copy(src: &Path, dst: &Path) -> Result<()> {
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::create_dir(dst).map_err(|e| if e.kind() == std::io::ErrorKind::AlreadyExists { fail(1, format!("{} exists", dst.display())) } else { anyhow::anyhow!("{}: {e}", dst.display()) })?;
    let ok = Command::new("cp").args(["-a", "--reflink=auto"]).arg(src.join(".")).arg(dst).stdin(Stdio::null()).status().is_ok_and(|s| s.success());
    if !ok {
        let _ = std::fs::remove_dir_all(dst);
        anyhow::bail!("copying {} failed", src.display());
    }
    let _ = devlife::clean_copy(dst);
    Ok(())
}

/// A saved state's saved.json by its folder name
pub fn meta(s: &str) -> Option<Meta> {
    serde_json::from_slice(&std::fs::read(saved_dir().join(s).join("saved.json")).ok()?).ok()
}

/// Swaps a fully written `stage` directory into `dst` without ever deleting a prior `dst` before `stage` is complete.
fn swap_staged_dir(stage: &Path, dst: &Path, replace: bool) -> Result<()> {
    if dst.exists() {
        anyhow::ensure!(replace, "{} exists (--replace to save over it)", dst.display());
        let fname = dst.file_name().and_then(|s| s.to_str()).unwrap_or("saved");
        let backup = dst.with_file_name(format!(".{fname}.backup.{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&backup);
        std::fs::rename(dst, &backup).with_context(|| format!("backing up {}", dst.display()))?;
        if let Err(e) = std::fs::rename(stage, dst) {
            // Roll back prior saved state on rename failure so user data is never lost.
            let _ = std::fs::rename(&backup, dst);
            return Err(e).with_context(|| format!("committing {}", dst.display()));
        }
        let _ = std::fs::remove_dir_all(&backup);
    } else {
        std::fs::rename(stage, dst).with_context(|| format!("committing {}", dst.display()))?;
    }
    Ok(())
}

/// Keeps the state of the device `phone` (off) under `name`: the line `x86sim saved save` prints
pub fn save(phone: &str, name: &str, replace: bool) -> Result<String> {
    let src = device_dir(phone).ok_or_else(|| fail(2, format!("no device {phone} (x86sim device list)")))?;
    let s = slug(name)?;
    anyhow::ensure!(!devlife::running(&src), "{phone} is running: stop it first (x86sim stop {phone}); a saved state is taken from a device that is off");
    let dst = saved_dir().join(&s);
    if dst.exists() {
        anyhow::ensure!(replace, "{name} is saved already (--replace to save over it)");
    }
    // a device just stopped can have processes still going away (x86sim stop answers first)
    let end = Instant::now() + Duration::from_secs(60);
    while !devlife::boot_processes(&src).is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_secs(1));
    }
    let t0 = Instant::now();
    std::fs::create_dir_all(saved_dir())?;
    let stage = saved_dir().join(format!(".{s}.staging.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    struct StageCleanup(Option<PathBuf>);
    impl Drop for StageCleanup {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_dir_all(p);
            }
        }
    }
    let mut stage_guard = StageCleanup(Some(stage.clone()));
    {
        let _l = Lifecycle::take(&src, "save")?;
        anyhow::ensure!(!devlife::running(&src), "{phone} started while preparing to save");
        copy(&src, &stage.join("device"))?;
    }
    let from = Some(read(&src.join("name"))).filter(|n| !n.is_empty()).unwrap_or_else(|| src.file_name().unwrap_or_default().to_string_lossy().into_owned());
    let home = src.join(".home-reached").exists();
    let created = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let m = Meta { name: name.into(), from: from.clone(), from_path: src.display().to_string(), model: read(&src.join("model")), runtime: read(&src.join("runtime")), home_reached: home, created };
    std::fs::write(stage.join("saved.json"), serde_json::to_string_pretty(&m)?).with_context(|| stage.display().to_string())?;
    swap_staged_dir(&stage, &dst, replace)?;
    stage_guard.0 = None;
    let note = if home { "" } else { "; it never reached its home screen: its copies boot as new" };
    Ok(format!("saved {from} as {name} ({}, {:.1} s){note}", dst.display(), t0.elapsed().as_secs_f64()))
}

/// The saved states by folder name; their sizes too with `sizes`
pub fn entries(sizes: bool) -> Vec<Entry> {
    let dir = saved_dir();
    let mut names: Vec<String> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|id| {
            let path = dir.join(&id);
            Some(Entry { meta: meta(&id)?, size_mb: if sizes { size_mb(&path.join("device")) } else { None }, id, path })
        })
        .collect()
}

/// `x86sim saved list`'s text
pub fn list_text(es: &[Entry]) -> String {
    if es.is_empty() {
        return "no saved states (x86sim saved save PHONE NAME)\n".into();
    }
    let line = |e: &Entry| {
        let m = &e.meta;
        let size = e.size_mb.map(|s| format!("  {s} MB")).unwrap_or_default();
        format!("{:<20} {:<24} {:<28} from {:<16} {}{size}\n", m.name, m.model, m.runtime, m.from, &crate::capture::local_time(m.created as f64)[..16])
    };
    es.iter().map(line).collect()
}

/// A saved state by name: its folder name and saved.json
pub fn find(name: &str) -> Result<(String, Meta)> {
    let s = slug(name)?;
    let m = meta(&s).ok_or_else(|| fail(2, format!("no saved state {name} (x86sim saved list)")))?;
    Ok((s, m))
}

/// Removes a saved state: the line `x86sim saved delete` prints
pub fn delete(name: &str) -> Result<String> {
    let (s, m) = find(name)?;
    let p = saved_dir().join(s);
    std::fs::remove_dir_all(&p).with_context(|| p.display().to_string())?;
    Ok(format!("deleted {}", m.name))
}

/// A new device `new` made from the saved state `name` (its own paths and UDID, as clone); `replace`: an existing
/// device of that name (off) is deleted first. Its folder, and "made NEW from NAME in S s".
pub fn restore(name: &str, new: &str, replace: bool) -> Result<(PathBuf, String)> {
    let (s, m) = find(name)?;
    let dst = var().join(format!("device-a64-{}", slug(new)?));
    if dst.exists() {
        anyhow::ensure!(replace, "device {new} exists (--replace: delete it first and make it again)");
        anyhow::ensure!(!devlife::running(&dst), "device {new} is running: stop it first");
        let r = devlife::run_within(Command::new(x86sim()).args(["device", "delete"]).arg(&dst), Duration::from_secs(300));
        let why = match r {
            Ok(Some(o)) if o.status.success() && !dst.exists() => None,
            Ok(Some(o)) => Some(String::from_utf8_lossy(if o.stderr.is_empty() { &o.stdout } else { &o.stderr }).trim().to_string()),
            Ok(None) => Some("no answer in 300 s".into()),
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = why {
            anyhow::bail!("deleting {new} failed: {why}");
        }
    }
    let t0 = Instant::now();
    copy(&saved_dir().join(&s).join("device"), &dst)?;
    std::fs::write(dst.join("name"), format!("{new}\n")).with_context(|| dst.display().to_string())?;
    // the copy's stores hold the saved device's absolute paths: rewritten to its own, then its sim.env and UDID
    crate::repath::repath(&dst, Path::new(&m.from_path), false, &mut std::io::sink()).context("rewriting saved device paths")?;
    devlife::regenerate(&dst, &repo_root())?;
    Ok((dst, format!("made {new} from {} in {:.1} s", m.name, t0.elapsed().as_secs_f64())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Home Screen").unwrap(), "home-screen");
        assert_eq!(slug("  --My__Phone 17!! ").unwrap(), "my-phone-17");
        assert_eq!(crate::exit::code(&slug("!!").unwrap_err()), 2);
    }

    #[test]
    fn meta_round_trip() {
        let m: Meta =
            serde_json::from_str(r#"{"name": "home", "from": "a", "from_path": "/v/device-a64-a", "model": "iPhone 17 Pro", "runtime": "ios-27.2", "home_reached": true, "created": 5}"#).unwrap();
        let e = Entry { meta: m, id: "home".into(), path: "/v/saved/home".into(), size_mb: Some(12) };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!((v["name"].as_str(), v["id"].as_str(), v["size_mb"].as_i64()), (Some("home"), Some("home"), Some(12)));
        assert!(list_text(&[e]).ends_with("  12 MB\n"));
    }

    #[test]
    fn swap_staged_dir_preserves_prior_state_until_commit() {
        let base = std::env::temp_dir().join(format!("x86sim-saved-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dst = base.join("home");
        let stage = base.join(".home.staging");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("saved.json"), b"old").unwrap();

        // Refuses overwrite when replace=false without touching prior state.
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("saved.json"), b"new").unwrap();
        assert!(swap_staged_dir(&stage, &dst, false).is_err());
        assert_eq!(std::fs::read(dst.join("saved.json")).unwrap(), b"old");

        // Atomically replaces prior state when replace=true.
        swap_staged_dir(&stage, &dst, true).unwrap();
        assert_eq!(std::fs::read(dst.join("saved.json")).unwrap(), b"new");
        assert!(!stage.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
