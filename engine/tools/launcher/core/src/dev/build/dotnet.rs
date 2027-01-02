//! .NET for iOS apps: `dotnet build` with NativeAOT for iossimulator-arm64 (ios-arm64, unsigned, for a device), the
//! iOS workload's tasks running on Linux through what `x86sim dev setup dotnet` installs (its own SDK, the startup
//! hook, an Xcode.app stand-in; set up on the first build) and the Mac tools they run, first on PATH: xcrun, codesign
//! (ad hoc, through rcodesign: `x86sim tool codesign`) and derq (`x86sim tool derq`). Mono's AOT compiler, which
//! every arm64 iOS target needs otherwise, is published for macOS hosts only; NativeAOT's ILCompiler for Linux.
use super::super::project::{csproj, entries};
use super::super::setup::dotnet as setup;
use super::{path_first, shim_dir, Say};
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

fn ready(h: &Path) -> bool {
    h.join("sdk/dotnet").is_file() && h.join("linuxhost/LinuxHostHook.dll").is_file() && h.join("Xcode.app").is_dir()
}

pub fn build(d: &Path, device: bool, release: bool, say: Say) -> Result<PathBuf> {
    let h = setup::home();
    if !ready(&h) {
        say("== .NET for iOS is not set up: x86sim dev setup dotnet");
        anyhow::ensure!(setup::install(say)? == 0, ".NET for iOS setup failed (x86sim dev setup dotnet)");
    }
    let proj = csproj(d).with_context(|| format!("no net*-ios .csproj in {}", d.display()))?;
    let config = if release { "Release" } else { "Debug" };
    let rid = if device { "ios-arm64" } else { "iossimulator-arm64" };
    let shims = shim_dir("dotnet", &["codesign", "derq"])?;
    let mut c = super::super::command(h.join("sdk/dotnet"));
    c.envs(setup::env()).current_dir(d);
    path_first(&mut c, &[shims, h.join("sdk")]);
    // the MSBuild tasks' P/Invokes of macOS's libc / libSystem: every MSBuild node gets the hook, none is reused
    c.env("DOTNET_STARTUP_HOOKS", h.join("linuxhost/LinuxHostHook.dll")).env("MSBUILDDISABLENODEREUSE", "1");
    // NativeAOT is the publish path of the iOS SDK (_IsPublishing); a simulator build takes it the same way
    c.arg("build").arg(&proj).args(["-c", config, "-r", rid, "-nodeReuse:false", "-p:PublishAot=true", "-p:_IsPublishing=true"]);
    c.arg(format!("-p:XcodeLocation={}", h.join("Xcode.app").display()));
    if device {
        c.arg("-p:EnableCodeSigning=false");
    }
    let t0 = std::time::SystemTime::now();
    super::step(c, "dotnet build", say)?;
    // bin/<Configuration>/<tfm>/<rid>/<Name>.app: the one this build wrote, else any
    let apps: Vec<PathBuf> = entries(&d.join("bin").join(config)).iter().flat_map(|t| entries(&t.join(rid))).filter(|a| a.extension().is_some_and(|e| e == "app")).collect();
    let newer = apps.iter().find(|a| a.metadata().and_then(|m| m.modified()).is_ok_and(|m| m >= t0));
    newer.or(apps.first()).cloned().with_context(|| format!("the build wrote no .app under {}", d.join("bin").join(config).display()))
}

/// `x86sim tool codesign`: codesign for the iOS workload's tasks: ad-hoc signatures (what a simulator build gets) and
/// --verify, through rcodesign. A device build is signed afterwards with the user's identity (x86sim dev device).
pub fn codesign(args: Vec<OsString>) -> Result<i32> {
    let args = crate::dev::tools::strings(args);
    if let Some(log) = std::env::var_os("XCRUN_LOG") {
        use std::io::Write;
        let _ = std::fs::OpenOptions::new().append(true).create(true).open(log).and_then(|mut f| writeln!(f, "codesign {}", args.join(" ")));
    }
    let rc =
        super::super::which("rcodesign").or_else(|| Some(super::super::home().join(".cargo/bin/rcodesign")).filter(|p| p.is_file())).context("rcodesign not found (x86sim dev setup toolchain)")?;
    let (mut ent, mut path, mut verify, mut sign) = (None, None, false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-s" | "--sign" => {
                sign = true;
                if it.next().map(String::as_str) != Some("-") {
                    bail!("only ad-hoc signing (--sign -); a device build is signed by x86sim dev device");
                }
            }
            "--entitlements" => ent = it.next().cloned(),
            "-f" | "--force" | "--strict" | "--deep" | "--timestamp" | "--generate-entitlement-der" => {}
            "-v" | "--verify" | "--verbose" | "-vv" | "-vvv" | "-vvvv" => verify = true,
            a if a.starts_with("--timestamp=") || a.starts_with("--preserve-metadata=") => {}
            a if a.starts_with('-') => bail!("unsupported option {a}"),
            a => path = Some(PathBuf::from(a)),
        }
    }
    let mut path = path.context("no path")?;
    if !sign {
        // -v alone is --verify (next to --sign it is --verbose): rcodesign checks the code directory hashes
        anyhow::ensure!(verify, "nothing to do");
        if path.is_dir() {
            let exe =
                plist::Value::from_file(path.join("Info.plist")).ok().and_then(|v| Some(v.as_dictionary()?.get("CFBundleExecutable")?.as_string()?.to_string())).context("no CFBundleExecutable")?;
            path = path.join(exe);
        }
        let ok = Command::new(&rc).arg("verify").arg(&path).output().is_ok_and(|o| o.status.success())
            || Command::new(&rc).arg("print-signature-info").arg(&path).output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("ADHOC"));
        return Ok(if ok { 0 } else { 1 });
    }
    let mut c = Command::new(&rc);
    c.arg("sign");
    if let Some(e) = ent {
        let scoped = if e.starts_with("@main:") { e } else { format!("@main:{e}") };
        c.args(["--entitlements-xml-file", &scoped]);
    }
    Ok(c.arg(&path).status()?.code().unwrap_or(1))
}

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    if body.len() < 0x80 {
        v.push(body.len() as u8);
    } else {
        let n = body.len().to_be_bytes();
        let n = &n[n.iter().position(|&b| b != 0).unwrap()..];
        v.push(0x80 | n.len() as u8);
        v.extend(n);
    }
    v.extend(body);
    v
}

/// An entitlement value in the DER form Apple's derq writes
fn der(v: &plist::Value) -> Result<Vec<u8>> {
    Ok(match v {
        plist::Value::Boolean(b) => tlv(0x01, &[if *b { 0xff } else { 0 }]),
        plist::Value::Integer(i) => {
            let n = i.as_signed().context("integer out of range")?;
            let bits = 64 - ((n ^ (n >> 63)) as u64).leading_zeros() as usize;
            let len = (bits / 8) + 1;
            tlv(0x02, &n.to_be_bytes()[8 - len..])
        }
        plist::Value::String(s) => tlv(0x0c, s.as_bytes()),
        plist::Value::Array(a) => tlv(0x30, &a.iter().map(der).collect::<Result<Vec<_>>>()?.concat()),
        plist::Value::Dictionary(d) => {
            let mut keys: Vec<&String> = d.keys().collect();
            keys.sort();
            let mut body = vec![];
            for k in keys {
                body.extend(tlv(0x30, &[tlv(0x0c, k.as_bytes()), der(&d[k])?].concat()));
            }
            tlv(0xb0, &body)
        }
        v => bail!("unsupported entitlement value {v:?}"),
    })
}

/// An entitlements plist as DER: [APPLICATION 16] { INTEGER 1, <dict> } (byte-identical to Apple's derq, Xcode 27.2)
pub fn entitlements_der(ents: &plist::Value) -> Result<Vec<u8>> {
    Ok(tlv(0x70, &[tlv(0x02, &[1]), der(ents)?].concat()))
}

/// `x86sim tool derq query -f xml -i ENTITLEMENTS.plist -o OUT.der --raw`: what a simulator executable embeds in its
/// __ents_der section
pub fn derq(args: Vec<OsString>) -> Result<i32> {
    let a = crate::dev::tools::strings(args);
    anyhow::ensure!(a.first().map(String::as_str) == Some("query"), "only `derq query -f xml -i IN -o OUT --raw`");
    let opt = |o: &str| a.iter().position(|x| x == o).and_then(|i| a.get(i + 1)).with_context(|| "-i and -o are needed");
    let ents = plist::Value::from_file(opt("-i")?)?;
    std::fs::write(opt("-o")?, entitlements_der(&ents)?)?;
    Ok(0)
}

/// The text answer of the Linux actool / ibtool ("/* com.apple.actool.compilation-results */" then a file a line, or
/// "/* com.apple.ibtool.errors */" ...) as the xml1 plist Xcode's print with --output-format xml1 (for xcrun)
pub fn xml1(text: &str) -> Result<Vec<u8>> {
    let re = regex_lite::Regex::new(r"^/\* (com\.apple\.[\w.]+?\.[\w-]+) \*/$").unwrap();
    let mut out = plist::Dictionary::new();
    let mut key: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if let Some(c) = re.captures(line) {
            let k = c[1].to_string();
            if !out.contains_key(&k) {
                out.insert(k.clone(), if k.ends_with("compilation-results") { plist::Dictionary::new().into() } else { plist::Value::Array(vec![]) });
            }
            key = Some(k);
            continue;
        }
        let (Some(k), false) = (&key, line.is_empty()) else { continue };
        match out.get_mut(k) {
            Some(plist::Value::Dictionary(d)) => match d.get_mut("output-files") {
                Some(plist::Value::Array(a)) => a.push(line.into()),
                _ => {
                    d.insert("output-files".into(), plist::Value::Array(vec![line.into()]));
                }
            },
            Some(plist::Value::Array(a)) => a.push(plist::Value::Dictionary([("description".to_string(), plist::Value::from(line))].into_iter().collect())),
            _ => {}
        }
    }
    super::xtool::xml(plist::Value::Dictionary(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_as_apple() {
        let mut d = plist::Dictionary::new();
        d.insert("n".into(), plist::Value::Integer(128.into()));
        d.insert("m".into(), plist::Value::Integer((-129).into()));
        d.insert("get-task-allow".into(), true.into());
        d.insert("application-identifier".into(), "T.x".into());
        let hex = crate::hex(&entitlements_der(&plist::Value::Dictionary(d)).unwrap());
        // the fork's derq.py on the same entitlements
        assert_eq!(hex, "704b020101b046301d0c166170706c69636174696f6e2d6964656e7469666965720c03542e7830130c0e6765742d7461736b2d616c6c6f770101ff30070c016d0202ff7f30070c016e02020080");
    }

    #[test]
    fn der_minimal_signed_integer_boundaries() {
        for (n, want) in [
            (0i64, "020100"),
            (1, "020101"),
            (127, "02017f"),
            (128, "02020080"),
            (-1, "0201ff"),
            (-128, "020180"),
            (-129, "0202ff7f"),
            (-32768, "02028000"),
            (-32769, "0203ff7fff"),
            (-8388608, "0203800000"),
            (i64::MIN, "02088000000000000000"),
            (i64::MAX, "02087fffffffffffffff"),
        ] {
            let got = crate::hex(&der(&plist::Value::Integer(n.into())).unwrap());
            assert_eq!(got, want, "DER integer encoding for {n}");
        }
    }

    #[test]
    fn xml1_answer() {
        let x = String::from_utf8(xml1("/* com.apple.actool.compilation-results */\n/a/Assets.car\n/b/x.plist\n\n/* com.apple.ibtool.errors */\nbad thing\n").unwrap()).unwrap();
        // the fork's tool-xml1.py's answer, parsed the same
        let want = "<dict><key>com.apple.actool.compilation-results</key><dict><key>output-files</key><array><string>/a/Assets.car</string><string>/b/x.plist</string></array></dict><key>com.apple.ibtool.errors</key><array><dict><key>description</key><string>bad thing</string></dict></array></dict>";
        let flat: String = x.lines().map(str::trim).collect();
        assert!(flat.contains(want), "{x}");
    }
}
