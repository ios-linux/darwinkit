//! .NET for iOS on Linux (`x86sim dev setup dotnet`), in $XDG_DATA_HOME/omarchy-apple-dev/dotnet:
//!   1. a .NET SDK of its own (dotnet-install.sh): its workload manifests are changed, so never a system SDK;
//!   2. Linux added to the hosts of the Mono toolchain manifests (`dotnet workload install ios` refuses Linux; the packs
//!      are host-independent, and apps build with NativeAOT, whose compiler is published for Linux);
//!   3. the iOS workload manifest matching the Darwin SDK's version, from NuGet, checked against NuGet's SHA-512;
//!   4. the startup hook (tools/dev/dotnet): the workload's tasks P/Invoke /usr/lib/libc.dylib and libSystem.dylib by
//!      path, mapped to macshim.c (glibc plus the few macOS functions it lacks);
//!   5. an Xcode.app stand-in the tasks validate: plists and links to the Darwin SDK.
//!
//! DOTNET_CHANNEL and IOS_MANIFEST_VERSION override the pinned channel and the matching workload.
use super::super::{assets, data_dir, pins, sdk_bundle, stream, which};
use super::pods::sh;
use super::Say;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn home() -> PathBuf {
    data_dir("dotnet")
}

/// What `dotnet` runs with
pub fn env() -> Vec<(&'static str, PathBuf)> {
    vec![("DOTNET_ROOT", home().join("sdk")), ("DOTNET_CLI_TELEMETRY_OPTOUT", "1".into()), ("DOTNET_NOLOGO", "1".into()), ("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1".into())]
}

fn curl(url: &str) -> Result<Vec<u8>> {
    let o = Command::new("curl")
        .args(["-fsSL", "--connect-timeout", "30", "--max-time", "90", "--speed-limit", "1024", "--speed-time", "30", "--retry", "3", "--retry-delay", "2", url])
        .stdin(std::process::Stdio::null())
        .output()?;
    anyhow::ensure!(o.status.success(), "download failed: {url}");
    Ok(o.stdout)
}

/// Adds HOST to every "platforms" list that names a macOS host and not HOST
pub fn widen(manifest: &str, host: &str) -> String {
    let re = regex_lite::Regex::new(r#""platforms"\s*:\s*\[([^\]]*)\]"#).unwrap();
    re.replace_all(manifest, |c: &regex_lite::Captures| {
        let all = &c[0];
        if c[1].contains(host) || !c[1].contains("osx-") {
            all.to_string()
        } else {
            all.replacen(']', &format!(", \"{host}\" ]"), 1)
        }
    })
    .into_owned()
}

/// The newest stable workload manifest for iOS VERSION among NuGet's versions (27.2.10001 for 27.2)
pub fn pick_manifest<'a>(versions: &'a [String], ios: &str) -> Option<&'a String> {
    versions.iter().rfind(|v| !v.contains('-') && v.rsplit_once('.').is_some_and(|(a, _)| a == ios))
}

/// Xcode's DTXcode for a version: its digits, padded to four (27.2 -> 2720)
pub fn dt_xcode(v: &str) -> String {
    format!("{:0<4}", v.replace('.', ""))
}

fn log(say: Say, s: &str) {
    say(&format!("[dotnet] {s}"));
}

pub fn install(say: Say) -> Result<i32> {
    let h = home();
    let host = match std::env::consts::ARCH {
        "x86_64" => "linux-x64",
        "aarch64" => "linux-arm64",
        _ => bail!("Linux x86_64 or aarch64 only"),
    };
    let b = sdk_bundle();
    let settings = b.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk/SDKSettings.plist");
    let d: plist::Dictionary = plist::from_file(&settings).with_context(|| format!("no Darwin SDK in {}: x86sim dev setup sdk first", b.display()))?;
    let ios = d.get("Version").and_then(|v| v.as_string()).context("SDKSettings.plist has no Version")?.to_string();
    which("cc").context("a C compiler (cc) is needed for the hook's native part")?;

    // 1. the SDK
    let dotnet = h.join("sdk/dotnet");
    let channel = std::env::var("DOTNET_CHANNEL").unwrap_or_else(|_| pins::get("dotnet").version.clone());
    if !dotnet.is_file() {
        log(say, &format!(".NET SDK {channel} into {} (dotnet-install.sh)", h.join("sdk").display()));
        std::fs::create_dir_all(h.join("download"))?;
        std::fs::write(h.join("download/dotnet-install.sh"), curl(&pins::get("dotnet").url)?)?;
        let mut c = Command::new("bash");
        c.arg(h.join("download/dotnet-install.sh")).args(["--channel", &channel, "--install-dir"]).arg(h.join("sdk")).arg("--no-path");
        anyhow::ensure!(stream(c, say)? == 0, "dotnet-install.sh failed");
    }
    let run = || {
        let mut c = Command::new(&dotnet);
        c.envs(env());
        c
    };
    let v = run().arg("--version").output()?;
    log(say, &format!("{} in {}", String::from_utf8_lossy(&v.stdout).trim(), h.join("sdk").display()));

    // 2. Linux in the platform lists of the Mono toolchain manifests
    let manifests = h.join("sdk/sdk-manifests");
    let mut bands: Vec<String> =
        std::fs::read_dir(&manifests)?.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(|c: char| c.is_ascii_digit())).collect();
    bands.sort_by_key(|a| crate::devices::vkey(a));
    let band = bands.last().with_context(|| format!("no workload manifests in {}", manifests.display()))?.clone();
    let band_dir = manifests.join(&band);
    for e in std::fs::read_dir(&band_dir)?.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("microsoft.net.workload.mono.toolchain.")) {
        for v in std::fs::read_dir(e.path())?.flatten() {
            let m = v.path().join("WorkloadManifest.json");
            if let Ok(t) = std::fs::read_to_string(&m) {
                let n = widen(&t, host);
                if n != t {
                    std::fs::write(&m, n)?;
                }
            }
        }
    }
    log(say, &format!("mono toolchain manifests of band {band}: {host} added to their platforms"));

    // 3. the iOS workload manifest of the Darwin SDK's version
    let id = format!("microsoft.net.sdk.ios.manifest-{band}");
    let ver = match std::env::var("IOS_MANIFEST_VERSION") {
        Ok(v) if !v.is_empty() => v,
        _ => {
            #[derive(serde::Deserialize)]
            struct Index {
                versions: Vec<String>,
            }
            let idx: Index = serde_json::from_slice(&curl(&format!("https://api.nuget.org/v3-flatcontainer/{id}/index.json"))?)?;
            pick_manifest(&idx.versions, &ios).cloned().with_context(|| format!("no iOS workload for iOS {ios} in NuGet's {id} (set IOS_MANIFEST_VERSION)"))?
        }
    };
    let mdir = band_dir.join("microsoft.net.sdk.ios").join(&ver);
    if !mdir.join("WorkloadManifest.json").is_file() {
        log(say, &format!("iOS workload manifest {ver} (iOS {ios}) from NuGet"));
        let pkg = curl(&format!("https://api.nuget.org/v3-flatcontainer/{id}/{ver}/{id}.{ver}.nupkg"))?;
        // NuGet's catalog entry carries the package's SHA-512
        let reg: serde_json::Value = serde_json::from_slice(&curl(&format!("https://api.nuget.org/v3/registration5-semver1/{id}/{ver}.json"))?)?;
        let entry: serde_json::Value = serde_json::from_slice(&curl(reg["catalogEntry"].as_str().context("no catalogEntry")?)?)?;
        use base64::Engine;
        use sha2::Digest;
        let got = base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(&pkg));
        anyhow::ensure!(entry["packageHash"].as_str() == Some(got.as_str()), "{id}.{ver}.nupkg: SHA-512 does not match NuGet's catalog");
        let _ = std::fs::remove_dir_all(band_dir.join("microsoft.net.sdk.ios"));
        std::fs::create_dir_all(&mdir)?;
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(pkg))?;
        for i in 0..z.len() {
            let mut f = z.by_index(i)?;
            let name = f.name()?.to_string();
            if let Some(rel) = name.strip_prefix("data/").filter(|r| !r.is_empty() && !name.ends_with('/')) {
                let to = mdir.join(rel);
                std::fs::create_dir_all(to.parent().unwrap())?;
                std::io::copy(&mut f, &mut std::fs::File::create(to)?)?;
            }
        }
    }
    log(say, &format!("dotnet workload install ios ({ver})"));
    let mut c = run();
    c.args(["workload", "install", "ios", "--skip-manifest-update"]);
    anyhow::ensure!(stream(c, say)? == 0, "dotnet workload install ios failed");

    // 4. the startup hook and its native library
    let lh = h.join("linuxhost");
    log(say, &format!("startup hook: {}", lh.display()));
    let hb = h.join("hook-build");
    std::fs::create_dir_all(&lh)?;
    std::fs::create_dir_all(&hb)?;
    let src = assets().join("dotnet");
    for f in ["LinuxHostHook.csproj", "StartupHook.cs"] {
        std::fs::copy(src.join(f), hb.join(f))?;
    }
    let mut c = run();
    c.arg("build").arg(hb.join("LinuxHostHook.csproj")).args(["-c", "Release", "-o"]).arg(&lh).args(["-nologo", "-v:q"]);
    anyhow::ensure!(stream(c, say)? == 0, "building the startup hook failed");
    sh(Command::new("cc").args(["-shared", "-fPIC", "-O2", "-Wall", "-o"]).arg(lh.join("libmacshim.so")).arg(src.join("macshim.c")))?;

    // 5. the Xcode.app stand-in
    let x = h.join("Xcode.app");
    log(say, &format!("Xcode.app stand-in: {} (Xcode {ios}: the Darwin SDK's)", x.display()));
    xcode_app(&x, &b, &ios)?;
    std::fs::write(h.join("ios-workload-version"), format!("{ver}\n"))?;
    log(say, "ready: .NET for iOS projects build (x86sim dev build)");
    Ok(0)
}

/// Contents/{Info,version}.plist, MacOS/Xcode (a refusal), Developer/{Platforms,Toolchains} -> the Darwin SDK
pub fn xcode_app(x: &Path, bundle: &Path, ios: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_dir_all(x);
    let c = x.join("Contents");
    std::fs::create_dir_all(c.join("MacOS"))?;
    std::fs::create_dir_all(c.join("Developer"))?;
    for d in ["Platforms", "Toolchains"] {
        std::os::unix::fs::symlink(bundle.join("Developer").join(d), c.join("Developer").join(d))?;
    }
    std::fs::write(c.join("MacOS/Xcode"), "#!/bin/sh\necho \"Xcode does not run on Linux: this Xcode.app is the Darwin SDK, for .NET for iOS (x86sim dev)\" >&2\nexit 1\n")?;
    std::fs::set_permissions(c.join("MacOS/Xcode"), std::fs::Permissions::from_mode(0o755))?;
    let dict = |kv: &[(&str, String)]| kv.iter().map(|(k, v)| (k.to_string(), plist::Value::String(v.clone()))).collect::<plist::Dictionary>();
    plist::to_file_xml(
        c.join("Info.plist"),
        &dict(&[("CFBundleIdentifier", "com.apple.dt.Xcode".into()), ("CFBundleName", "Xcode".into()), ("CFBundleShortVersionString", ios.into()), ("DTXcode", dt_xcode(ios))]),
    )?;
    plist::to_file_xml(c.join("version.plist"), &dict(&[("CFBundleShortVersionString", ios.into()), ("ProductBuildVersion", "linux".into()), ("ProjectName", "IDEFrameworks".into())]))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests() {
        let m = r#"{"packs": {"a": {"platforms": [ "win-x64", "osx-x64", "osx-arm64" ]}, "b": {"platforms": ["win-x64"]}, "c": {"platforms": [ "osx-x64", "linux-x64" ]}}}"#;
        let w = widen(m, "linux-x64");
        assert!(w.contains(r#"[ "win-x64", "osx-x64", "osx-arm64" , "linux-x64" ]"#), "{w}");
        assert!(w.contains(r#"["win-x64"]"#) && w.contains(r#"[ "osx-x64", "linux-x64" ]"#));
        let vs: Vec<String> = ["26.2.10233", "27.2.10001", "27.2.10002-preview.1", "27.2.10005", "27.20.1"].map(String::from).to_vec();
        assert_eq!(pick_manifest(&vs, "27.2").unwrap(), "27.2.10005");
        assert!(pick_manifest(&vs, "28.0").is_none());
        assert_eq!(dt_xcode("27.2"), "2720");
        assert_eq!(dt_xcode("26.0.1"), "2601");
    }
}
