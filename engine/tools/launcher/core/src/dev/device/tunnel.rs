//! iPhones over Tailscale (or any routed address) with no cable and no Mac, iOS 27. lockdownd answers only the phone's
//! own subnet and mDNS does not cross the tailnet, but the RemotePairing port (49152 to 49167) answers any routed
//! address that holds a pairing record, made once over USB (`pair`). The tunnel itself is pymobiledevice3's, so it
//! runs in its venv's Python (tools/dev/device/tailnet.py), as root for the TUN device; it prints
//! "RSD <address> <port>" for --rsd and holds the tunnel until killed or the hold ends.
use super::{home, run, Killed};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn records_dir() -> PathBuf {
    home().join(".local/share/pymobiledevice3")
}

fn records() -> Vec<PathBuf> {
    super::ls_ext(records_dir(), "plist").into_iter().filter(|p| super::name(p).starts_with("remote_")).collect()
}

/// The glue in pymobiledevice3's own Python
fn python(pmd3: &Path) -> (PathBuf, PathBuf) {
    (pmd3.with_file_name("python"), crate::dev::assets().join("device/tailnet.py"))
}

/// `lockdown remotepairing --pair` over USB, then the host identifier pinned into each record: the phone ties the
/// key to it and pymobiledevice3 derives it from this host's name, so without it a record works only where it was made
pub fn pair(pmd3: &Path) -> Result<()> {
    run(Command::new(pmd3).args(["lockdown", "remotepairing", "--pair"]).stdout(Stdio::null()))?;
    let mut host_id = None;
    for p in records() {
        let mut d: plist::Dictionary = plist::from_file(&p).with_context(|| format!("reading {}", p.display()))?;
        if !d.contains_key("host_identifier") {
            if host_id.is_none() {
                let (py, script) = python(pmd3);
                let o = Command::new(py).arg(script).arg("host-id").stderr(Stdio::inherit()).output()?;
                anyhow::ensure!(o.status.success(), "pymobiledevice3's host identifier: exit {}", super::rc(o.status));
                host_id = Some(String::from_utf8_lossy(&o.stdout).trim().to_string());
            }
            d.insert("host_identifier".into(), host_id.clone().unwrap().into());
        }
        plist::to_file_xml(&p, &d)?;
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        println!("pairing record ready: {} (copy this file to any host that should reach the phone)", p.display());
    }
    Ok(())
}

/// The tunnel to HOST (PORT, else a scan of 49152 to 49167), held HOLD seconds: run as root (sudo -n)
pub fn command(pmd3: &Path, udid: Option<&str>, host: &str, port: Option<u16>, hold: u64) -> Result<Command> {
    let udid = match udid {
        Some(u) => u.to_string(),
        None => {
            let found: Vec<String> = records().iter().map(|p| p.file_stem().unwrap().to_string_lossy().trim_start_matches("remote_").to_string()).collect();
            anyhow::ensure!(found.len() == 1, "need --udid: {} RemotePairing records in {}", found.len(), records_dir().display());
            found[0].clone()
        }
    };
    let (py, script) = python(pmd3);
    // SAFETY: plain libc call
    let mut c = if unsafe { libc::geteuid() } == 0 {
        Command::new(py)
    } else {
        let mut c = Command::new("sudo");
        c.args(["-n", "env"]).arg(format!("HOME={}", home().display())).arg(py);
        c
    };
    c.arg(script).args([udid, host.to_string(), port.map_or("scan".into(), |p| p.to_string()), hold.to_string()]);
    Ok(c)
}

/// The tunnel for --over-tailnet, up: (its process, killed when dropped; RSD host; RSD port)
pub(super) fn open(pmd3: &Path, udid: Option<&str>, host: &str, log: &Path) -> Result<(Killed, String, String)> {
    if !Command::new("sudo").arg("-v").status().is_ok_and(|s| s.success()) {
        bail!("--over-tailnet needs sudo for the TUN device");
    }
    let f = std::fs::File::create(log)?;
    let mut t = Killed(command(pmd3, udid, host, None, 3600)?.stdout(f.try_clone()?).stderr(f).spawn()?);
    let rsd = || std::fs::read_to_string(log).unwrap_or_default().lines().find(|l| l.starts_with("RSD ")).map(String::from);
    super::poll(30.0, || rsd().is_some() || !t.0.try_wait().is_ok_and(|s| s.is_none()));
    match rsd().as_deref().map(|l| l.split_whitespace().collect::<Vec<_>>()).as_deref() {
        Some([_, h, p, ..]) => Ok((t, h.to_string(), p.to_string())),
        _ => {
            eprint!("{}", std::fs::read_to_string(log).unwrap_or_default());
            Err(super::quiet(1))
        }
    }
}
