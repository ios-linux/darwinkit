//! An .app and its dSYMs laid out as Xcode's .xcarchive (Products/Applications/<App>.app, dSYMs/, and the root
//! Info.plist Xcode's Organizer and altool read: ApplicationProperties, ArchiveVersion, CreationDate, Name,
//! SchemeName). Platform-neutral but for the Applications/ layout.
use super::{crypto, dict};
use crate::macho::{be32, le32, Fat, MH_MAGIC, MH_MAGIC_64};
use anyhow::{bail, ensure, Context, Result};
use plist::Value;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(clap::Args, Debug, Default)]
pub struct Opts {
    /// the built .app
    pub app: PathBuf,
    /// the .xcarchive to write (default: <App>.xcarchive beside the app)
    #[arg(short, long)]
    pub output: Option<PathBuf>,
    /// a .dSYM bundle or a directory of them (repeatable)
    #[arg(long = "dsym")]
    pub dsyms: Vec<PathBuf>,
    /// the archive's Name (default: CFBundleName, else the app's name)
    #[arg(long)]
    pub name: Option<String>,
    /// SchemeName (default: the Name)
    #[arg(long)]
    pub scheme: Option<String>,
    /// ApplicationProperties.SigningIdentity (default: the embedded profile's first certificate's name)
    #[arg(long)]
    pub signing_identity: Option<String>,
    /// ApplicationProperties.Team (default: the embedded profile's team)
    #[arg(long)]
    pub team: Option<String>,
    /// ISO-8601 UTC time or epoch seconds (default: SOURCE_DATE_EPOCH, else now)
    #[arg(long)]
    pub creation_date: Option<String>,
}

pub fn is_team(t: &str) -> bool {
    t.len() == 10 && t.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn creation_date(raw: Option<&str>) -> Result<plist::Date> {
    let src = raw.map(str::to_string).or_else(|| std::env::var("SOURCE_DATE_EPOCH").ok()).filter(|s| !s.is_empty());
    let Some(s) = src else {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs();
        return Ok(SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(now)).unwrap().into());
    };
    if let Ok(n) = s.parse::<i64>() {
        let t =
            if n >= 0 { SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(n as u64)) } else { SystemTime::UNIX_EPOCH.checked_sub(std::time::Duration::from_secs(n.unsigned_abs())) };
        return Ok(t.with_context(|| format!("invalid timestamp {s:?}"))?.into());
    }
    // ISO 8601: a date, a time, an optional UTC offset (none = UTC), fractions dropped
    let re = regex_lite::Regex::new(r"^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?)?(Z|[+-]\d{2}:?\d{2})?$").unwrap();
    let c = re.captures(&s).with_context(|| format!("invalid --creation-date {s:?}"))?;
    let n = |i: usize| c.get(i).map_or(0, |m| m.as_str().parse::<i64>().unwrap());
    let (y, mo, d) = (n(1), n(2), n(3));
    ensure!((1..=12).contains(&mo) && (1..=31).contains(&d) && n(4) < 24 && n(5) < 60 && n(6) < 60, "invalid --creation-date {s:?}");
    // days from the civil date (Howard Hinnant's algorithm)
    let (yy, m) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + d - 1 - 719468;
    let mut secs = days * 86400 + n(4) * 3600 + n(5) * 60 + n(6);
    if let Some(z) = c.get(7).map(|m| m.as_str()).filter(|z| *z != "Z") {
        let z = z.replace(':', "");
        let off = z[1..3].parse::<i64>()? * 3600 + z[3..5].parse::<i64>()? * 60;
        secs -= if z.starts_with('-') { -off } else { off };
    }
    creation_date(Some(&secs.to_string()))
}

/// The architectures of a Mach-O's slices, in order
pub fn architectures(exe: &Path) -> Vec<String> {
    let d = std::fs::read(exe).unwrap_or_default();
    if d.len() < 8 {
        return vec![];
    }
    // a thin image of either byte order: (cputype, cpusubtype)
    let thin = |rd: fn(&[u8], usize) -> Option<u32>| matches!(rd(&d, 0), Some(MH_MAGIC_64 | MH_MAGIC)).then(|| (rd(&d, 4).unwrap(), rd(&d, 8).unwrap_or(0)));
    let slices: Vec<(u32, u32)> = match thin(le32).or_else(|| thin(be32)) {
        Some(s) => vec![s],
        None => Fat::parse(&d).map(|f| f.archs().take(64).map(|a| (a.cputype, a.cpusubtype)).collect()).unwrap_or_default(),
    };
    let mut out: Vec<String> = vec![];
    for (ct, st) in slices {
        let a = match (ct, st & 0xff) {
            (0x0100000c, 2) => "arm64e",
            (0x0100000c, _) => "arm64",
            (0x01000007, _) => "x86_64",
            (12, 11) => "armv7s",
            (12, _) => "armv7",
            (7, _) => "i386",
            _ => continue,
        };
        if !out.iter().any(|x| x == a) {
            out.push(a.into());
        }
    }
    out
}

/// (team, signing identity) of the embedded profile: its TeamIdentifier and its first certificate's common name
fn profile_signing(app: &Path) -> (Option<String>, Option<String>) {
    let Some(p) = std::fs::read(app.join("embedded.mobileprovision")).ok().and_then(|b| crypto::profile_payload(&b).ok()) else { return (None, None) };
    let s = |v: Option<&Value>| v.and_then(Value::as_string).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let team = s(p.get("TeamIdentifier").and_then(|v| v.as_array()?.first())).or_else(|| s(p.get("Entitlements").and_then(|e| e.as_dictionary()?.get("com.apple.developer.team-identifier"))));
    let ident = p.get("DeveloperCertificates").and_then(Value::as_array).and_then(|cs| cs.iter().filter_map(Value::as_data).find_map(|c| crypto::cert_info(c).ok()?.common_name));
    (team, ident)
}

/// The top-level PNG icons the Info.plist declares, as paths under Products/
fn icon_paths(app: &Path, info: &plist::Dictionary) -> Vec<String> {
    let mut prefixes: Vec<String> = vec![];
    let mut add = |v: Option<&Value>| {
        if let Some(s) = v.and_then(Value::as_string).map(str::trim).filter(|s| !s.is_empty()) {
            let s = if s.to_lowercase().ends_with(".png") { &s[..s.len() - 4] } else { s };
            if !s.is_empty() && !prefixes.iter().any(|p| p == s) {
                prefixes.push(s.into());
            }
        }
    };
    for key in ["CFBundleIcons", "CFBundleIcons~ipad"] {
        if let Some(p) = info.get(key).and_then(|d| d.as_dictionary()?.get("CFBundlePrimaryIcon")?.as_dictionary()) {
            p.get("CFBundleIconFiles").and_then(Value::as_array).into_iter().flatten().for_each(|v| add(Some(v)));
            add(p.get("CFBundleIconName"));
        }
    }
    info.get("CFBundleIconFiles").and_then(Value::as_array).into_iter().flatten().for_each(|v| add(Some(v)));
    add(info.get("CFBundleIconFile"));
    let app_name = app.file_name().unwrap().to_string_lossy();
    crate::dev::project::entries(app)
        .into_iter()
        .filter(|e| e.symlink_metadata().is_ok_and(|m| m.is_file()) && e.extension().is_some_and(|x| x.eq_ignore_ascii_case("png")))
        .filter_map(|e| {
            let n = e.file_name()?.to_string_lossy().into_owned();
            let stem = e.file_stem()?.to_string_lossy().into_owned();
            prefixes.iter().any(|p| stem == *p || n.starts_with(p.as_str())).then(|| format!("Applications/{app_name}/{n}"))
        })
        .collect()
}

fn dsym_bundles(raw: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = vec![];
    for r in raw {
        let p = r.canonicalize().ok().filter(|p| p.is_dir()).with_context(|| format!("dSYM path does not exist or is not a directory: {}", r.display()))?;
        let bundles = if p.extension().is_some_and(|e| e == "dSYM") {
            vec![p]
        } else {
            let v: Vec<_> = super::glob_dir(&p, "", ".dSYM").into_iter().filter(|c| c.is_dir()).collect();
            ensure!(!v.is_empty(), "no *.dSYM bundles found in directory: {}", r.display());
            v
        };
        for b in bundles {
            ensure!(b.join("Contents/Info.plist").is_file(), "missing Contents/Info.plist in {}", b.display());
            let dwarf = b.join("Contents/Resources/DWARF");
            ensure!(crate::dev::project::entries(&dwarf).iter().any(|f| f.is_file()), "missing DWARF payload in {}", dwarf.display());
            ensure!(!out.iter().any(|o| o.file_name() == b.file_name()), "duplicate dSYM bundle name: {}", b.file_name().unwrap().to_string_lossy());
            out.push(b);
        }
    }
    Ok(out)
}

/// Writes the .xcarchive (replacing one at that path only once the new one is complete); the line to print
pub fn write(o: &Opts) -> Result<String> {
    let app = o.app.canonicalize().ok().filter(|p| p.is_dir()).with_context(|| format!("app bundle does not exist or is not a directory: {}", o.app.display()))?;
    ensure!(app.extension().is_some_and(|e| e == "app"), "app bundle must end in .app: {}", app.display());
    let info = dict(&app.join("Info.plist")).with_context(|| format!("unreadable Info.plist in {}", app.display()))?;
    let s = |k: &str| info.get(k).and_then(Value::as_string).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    for k in ["CFBundleIdentifier", "CFBundleExecutable", "CFBundleShortVersionString", "CFBundleVersion"] {
        ensure!(s(k).is_some(), "Info.plist in {} is missing required string key {k}", app.display());
    }
    let exe = app.join(info["CFBundleExecutable"].as_string().unwrap());
    ensure!(exe.is_file(), "missing app executable {}", exe.display());
    let out = match &o.output {
        Some(p) => std::path::absolute(p)?,
        None => app.with_extension("xcarchive"),
    };
    ensure!(out.extension().is_some_and(|e| e == "xcarchive"), "output path must end in .xcarchive: {}", out.display());
    ensure!(!(out.starts_with(&app) || app.starts_with(&out)), "output path {} cannot overlap app bundle {}", out.display(), app.display());
    let date = creation_date(o.creation_date.as_deref())?;
    let dsyms = dsym_bundles(&o.dsyms)?;
    let (pteam, pident) = profile_signing(&app);
    let team = o.team.as_deref().map(str::trim).map(str::to_string).or(pteam);
    if let Some(t) = &team {
        ensure!(is_team(t), "team id {t:?} is not a bare 10-character team id");
    }
    let ident = o.signing_identity.as_deref().map(str::trim).map(str::to_string).or(pident);
    let name = o.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).or_else(|| s("CFBundleName")).unwrap_or_else(|| app.file_stem().unwrap().to_string_lossy().into_owned());
    let scheme = o.scheme.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| name.clone());

    let parent = out.parent().context("output path")?;
    std::fs::create_dir_all(parent)?;
    let stage = crate::dev::setup::pods::tempdir(parent, ".xcarchive-stage")?;
    let apps = stage.0.join("Products/Applications");
    std::fs::create_dir_all(&apps)?;
    super::copy_tree(&app, &apps.join(app.file_name().unwrap()))?;
    std::fs::create_dir(stage.0.join("dSYMs"))?;
    for d in &dsyms {
        super::copy_tree(d, &stage.0.join("dSYMs").join(d.file_name().unwrap()))?;
    }
    let mut props = plist::Dictionary::new();
    props.insert("ApplicationPath".into(), format!("Applications/{}", app.file_name().unwrap().to_string_lossy()).into());
    for k in ["CFBundleIdentifier", "CFBundleShortVersionString", "CFBundleVersion"] {
        props.insert(k.into(), info[k].clone());
    }
    let archs = architectures(&exe);
    if !archs.is_empty() {
        props.insert("Architectures".into(), Value::Array(archs.into_iter().map(Value::from).collect()));
    }
    let icons = icon_paths(&app, &info);
    if !icons.is_empty() {
        props.insert("IconPaths".into(), Value::Array(icons.into_iter().map(Value::from).collect()));
    }
    if let Some(i) = ident.filter(|i| !i.is_empty()) {
        props.insert("SigningIdentity".into(), i.into());
    }
    if let Some(t) = &team {
        props.insert("Team".into(), t.clone().into());
    }
    let mut root = plist::Dictionary::new();
    root.insert("ApplicationProperties".into(), Value::Dictionary(props));
    root.insert("ArchiveVersion".into(), 2.into());
    root.insert("CreationDate".into(), Value::Date(date));
    root.insert("Name".into(), name.into());
    root.insert("SchemeName".into(), scheme.into());
    std::fs::write(stage.0.join("Info.plist"), crate::dev::build::xtool::xml(Value::Dictionary(root))?)?;

    let backup = if out.symlink_metadata().is_ok() {
        let b = parent.join(format!(".xcarchive-old-{}", std::process::id()));
        std::fs::rename(&out, &b)?;
        Some(b)
    } else {
        None
    };
    if let Err(e) = std::fs::rename(&stage.0, &out) {
        if let Some(b) = &backup {
            let _ = std::fs::rename(b, &out);
        }
        bail!("{}: {e}", out.display());
    }
    if let Some(b) = backup {
        super::remove_tree(&b)?;
    }
    Ok(format!("wrote {} ({} {} ({}), {} dSYM(s))", out.display(), s("CFBundleIdentifier").unwrap(), s("CFBundleShortVersionString").unwrap(), s("CFBundleVersion").unwrap(), dsyms.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        let secs = |s: &str| SystemTime::from(creation_date(Some(s)).unwrap()).duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs("1700000000"), 1700000000);
        assert_eq!(secs("2023-11-14T22:13:20Z"), 1700000000);
        assert_eq!(secs("2023-11-14T23:13:20+01:00"), 1700000000);
        assert_eq!(secs("2023-11-14T22:13:20.75"), 1700000000);
        assert!(creation_date(Some("yesterday")).is_err());
        assert!(is_team("ABCDE12345") && !is_team("abcde12345") && !is_team("ABC"));
    }
}
