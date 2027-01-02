//! CocoaPods, user-local and pinned: Homebrew's portable Ruby (relocatable, any glibc Linux) and the gems of
//! tools/dev/cocoapods/gems.lock at their exact versions, in $XDG_DATA_HOME/omarchy-apple-dev/cocoapods (POD_HOME). The
//! `pod` tool runs it with what Podfiles and podspec hooks expect of a Mac answered on Linux (linux.rb and
//! node-linux.js preloaded, the shims first on PATH); ~/.local/bin/pod links to its wrapper.
use super::super::status::Piece;
use super::super::{assets, command, data_dir, home, pins, stream, tools};
use super::download;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const GEMS: &str = include_str!("../../../../../dev/cocoapods/gems.lock");

pub fn pod_home() -> PathBuf {
    data_dir("cocoapods")
}

/// Where the `pod` wrapper is (~/.local/bin/pod links to it)
pub fn bin_dir() -> PathBuf {
    pod_home().join("bin")
}

/// The `pod` wrapper, when installed
pub fn pod() -> Option<PathBuf> {
    let p = bin_dir().join("pod");
    p.is_file().then_some(p)
}

/// (name, version) per gem
fn gems() -> impl Iterator<Item = (&'static str, &'static str)> {
    GEMS.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(' '))
}

fn pinned() -> &'static str {
    gems().find(|(n, _)| *n == "cocoapods").map(|(_, v)| v).unwrap_or("")
}

/// What the install writes to POD_HOME/stamp: the Ruby version and a hash of the gem list
fn stamp() -> String {
    use sha2::Digest;
    let list: String = GEMS.lines().filter(|l| !l.starts_with('#')).map(|l| format!("{l}\n")).collect();
    let h = sha2::Sha256::digest(list.as_bytes());
    format!("ruby {}, {}", pins::get("ruby").version, &format!("{h:x}")[..16])
}

fn installed() -> bool {
    let h = pod_home();
    // the wrapper too: an older install's ran the gems with files from omarchy-apple-dev's checkout
    h.join("ruby/bin/ruby").is_file()
        && std::fs::read_to_string(h.join("stamp")).is_ok_and(|s| s.trim() == stamp())
        && std::fs::read_to_string(bin_dir().join("pod")).is_ok_and(|s| s.contains(" tool pod "))
}

pub fn piece() -> Piece {
    let (state, detail) = match (pod(), installed()) {
        (Some(_), true) => ("ok", format!("CocoaPods {} in {}", pinned(), pod_home().display())),
        (Some(_), false) => ("stale", format!("installed, but not the pinned set (CocoaPods {})", pinned())),
        // optional: only React Native, Expo and Flutter apps with CocoaPods plugins need it
        (None, _) => ("warn", "not installed (React Native, Expo and Flutter plugins with a Podfile need it; about 70 MB, no root)".to_string()),
    };
    Piece::new("cocoapods", "CocoaPods", state, detail, if state == "ok" { "" } else { "x86sim dev setup cocoapods" })
}

/// `x86sim dev setup cocoapods`: Ruby, the gems, the wrapper
pub fn install(say: &mut dyn FnMut(&str)) -> Result<i32> {
    say("== cocoapods: install");
    let h = pod_home();
    let ruby = h.join("ruby/bin/ruby");
    let rv = pins::get("ruby");
    if installed() {
        say(&format!("CocoaPods {} (Ruby {}) already installed in {}", pinned(), rv.version, h.display()));
    } else {
        std::fs::create_dir_all(&h)?;
        let have = Command::new(&ruby).args(["-e", "print RUBY_VERSION"]).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        if have != rv.version {
            say(&format!("== Ruby {} (Homebrew portable Ruby)", rv.version));
            let tmp = tempdir(&h, ".dl")?;
            download(rv, &tmp.0.join("ruby.tar.gz"), say)?;
            sh(Command::new("tar").arg("xzf").arg(tmp.0.join("ruby.tar.gz")).arg("-C").arg(&tmp.0))?;
            for d in ["ruby", "gems"] {
                let _ = std::fs::remove_dir_all(h.join(d));
            }
            std::fs::rename(tmp.0.join("portable-ruby").join(&rv.version), h.join("ruby"))?;
        }
        say(&format!("== CocoaPods {} and its gems (gems.lock)", pinned()));
        let gem = |args: &[&str]| {
            let mut c = Command::new(h.join("ruby/bin/gem"));
            c.args(args).env("GEM_HOME", h.join("gems")).env("GEM_PATH", h.join("gems")).env_remove("RUBYOPT").env_remove("RUBYLIB").stdin(Stdio::null());
            c
        };
        // bigdecimal and nkf build a native extension: cc and make (base-devel / build-essential)
        for (name, ver) in gems() {
            if !gem(&["list", "-i", &format!("^{name}$"), "-v", ver]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
                anyhow::ensure!(stream(gem(&["install", "--no-document", "--ignore-dependencies", "-v", ver, name]), &mut |_| {})? == 0, "gem install {name} {ver} failed");
                say(&format!("   {name} {ver}"));
            }
        }
        std::fs::write(h.join("stamp"), format!("{}\n", stamp()))?;
    }
    tools::write_wrapper(&bin_dir(), "pod")?;
    // on PATH: ours, or none at all (a `pod` there that is not this install's is left alone)
    let link = home().join(".local/bin/pod");
    let ours = std::fs::read_link(&link).is_ok_and(|t| t == bin_dir().join("pod"))
        || std::fs::read_to_string(&link).is_ok_and(|s| s.contains("tool pod") || s.contains("omarchy-apple-dev cocoapods wrapper"));
    if !link.exists() || ours {
        std::fs::create_dir_all(link.parent().unwrap())?;
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(bin_dir().join("pod"), &link)?;
        say(&format!("pod: {} -> {}", link.display(), bin_dir().join("pod").display()));
    } else {
        say(&format!("pod: {} is not this install's; use {}", link.display(), bin_dir().join("pod").display()));
    }
    let mut c = command(bin_dir().join("pod"));
    c.arg("--version");
    stream(c, say)
}

/// A directory removed when dropped
pub(crate) struct TempDir(pub PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn tempdir(parent: &Path, prefix: &str) -> Result<TempDir> {
    use rand_core::RngCore;
    use std::os::unix::fs::DirBuilderExt;
    std::fs::create_dir_all(parent)?;
    for _ in 0..16 {
        let mut rnd = [0u8; 16];
        rand_core::OsRng.fill_bytes(&mut rnd);
        let d = parent.join(format!("{prefix}.{}", crate::hex(&rnd)));
        match std::fs::DirBuilder::new().mode(0o700).create(&d) {
            Ok(()) => return Ok(TempDir(d)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating temp dir {}", d.display())),
        }
    }
    anyhow::bail!("could not create exclusive temp dir in {}", parent.display())
}

pub(crate) fn sh(c: &mut Command) -> Result<()> {
    let s = c.status().with_context(|| format!("running {:?}", c.get_program()))?;
    anyhow::ensure!(s.success(), "{:?} failed ({s})", c.get_program());
    Ok(())
}

fn pod_ruby_args(linux_rb: &Path, pod_bin: &Path, args: Vec<OsString>) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len() + 3);
    out.push(OsString::from("-r"));
    out.push(linux_rb.as_os_str().to_os_string());
    out.push(pod_bin.as_os_str().to_os_string());
    out.extend(args);
    out
}

fn effective_locale<'a>(lc_all: Option<&'a str>, lc_ctype: Option<&'a str>, lang: Option<&'a str>) -> &'a str {
    lc_all
        .filter(|s| !s.is_empty())
        .or_else(|| lc_ctype.filter(|s| !s.is_empty()))
        .or_else(|| lang.filter(|s| !s.is_empty()))
        .unwrap_or("")
}

fn is_utf8_locale(loc: &str) -> bool {
    let lower = loc.to_ascii_lowercase();
    lower.contains("utf-8") || lower.contains("utf8")
}

/// `x86sim tool pod ARGS`: CocoaPods in its own Ruby
pub fn run(args: Vec<OsString>) -> Result<i32> {
    let h = pod_home();
    let d = assets().join("cocoapods");
    let node = match std::env::var("NODE_OPTIONS") {
        Ok(o) if !o.is_empty() => format!("--require \"{}\" {o}", d.join("node-linux.js").display()),
        _ => format!("--require \"{}\"", d.join("node-linux.js").display()),
    };
    // the Swift toolchain's clang (the shims call it) and the shims first
    let swift = super::super::which("swift").unwrap_or_else(|| "/usr/bin/swift".into());
    let tc = std::fs::canonicalize(&swift).unwrap_or(swift).parent().map(Path::to_path_buf).unwrap_or_default();
    let mut path = super::super::shims::path_dirs();
    path.extend([h.join("gems/bin"), h.join("ruby/bin"), tc]);
    path.extend(std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default());
    let mut c = Command::new(h.join("ruby/bin/ruby"));
    c.args(pod_ruby_args(&d.join("linux.rb"), &h.join("gems/bin/pod"), args));
    c.env("GEM_HOME", h.join("gems")).env("GEM_PATH", h.join("gems")).env_remove("RUBYLIB").env_remove("RUBYOPT").env_remove("BUNDLE_GEMFILE");
    c.env("NODE_OPTIONS", node).env("PATH", std::env::join_paths(path)?);
    // CocoaPods refuses to run without a UTF-8 locale; POSIX precedence is LC_ALL > LC_CTYPE > LANG
    let lc_all = std::env::var("LC_ALL").ok();
    let lc_ctype = std::env::var("LC_CTYPE").ok();
    let lang = std::env::var("LANG").ok();
    if !is_utf8_locale(effective_locale(lc_all.as_deref(), lc_ctype.as_deref(), lang.as_deref())) {
        c.env("LC_ALL", "C.UTF-8").env("LANG", "C.UTF-8");
    }
    Err(anyhow::Error::from(c.exec()).context(format!("running {}", h.join("ruby/bin/ruby").display())))
}

/// `pod ARGS` in DIR (the ios/ folder of a React Native app, or wherever the Podfile is)
pub fn pod_command(dir: &Path, args: &[String]) -> Result<Command> {
    let p = pod().context("CocoaPods is not installed: x86sim dev setup cocoapods")?;
    let mut c = command(p);
    c.args(args).current_dir(dir);
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_matches_the_installers() {
        // install.sh: "ruby $RUBY_VERSION, $(grep -v '^#' gems.lock | sha256sum | cut -c1-16)"
        assert_eq!(stamp(), "ruby 3.4.6, 4e912e2d12c76e5b");
        assert_eq!(pinned(), "1.16.2");
        assert_eq!(gems().count(), 41);
    }

    #[test]
    fn tempdir_is_exclusive_random_0700_and_ignores_pid_precreation() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("x86sim-pods-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // Attacker pre-creates the old predictable PID path; tempdir must never reuse or remove it.
        let predictable = base.join(format!("x86sim-device.{}", std::process::id()));
        std::fs::create_dir_all(&predictable).unwrap();
        let sentinel = predictable.join("attacker-file");
        std::fs::write(&sentinel, b"trap").unwrap();

        let t1 = tempdir(&base, "x86sim-device").unwrap();
        let t2 = tempdir(&base, "x86sim-device").unwrap();
        assert_ne!(t1.0, predictable);
        assert_ne!(t2.0, predictable);
        assert_ne!(t1.0, t2.0);
        assert!(sentinel.is_file(), "pre-existing predictable dir must not be touched");
        for t in [&t1, &t2] {
            let mode = std::fs::symlink_metadata(&t.0).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "tempdir must be owner-only 0700");
            let fname = t.0.file_name().unwrap().to_str().unwrap();
            let suffix = fname.strip_prefix("x86sim-device.").unwrap();
            assert_eq!(suffix.len(), 32, "expected 16 random bytes (32 hex chars), got {suffix}");
            assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        let p1 = t1.0.clone();
        drop(t1);
        assert!(!p1.exists());
        assert!(t2.0.exists());
        drop(t2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ruby_args_pass_linux_rb_with_spaces_directly_on_argv() {
        let rb = Path::new("/home/jane doe/my assets/cocoapods/linux.rb");
        let pod_bin = Path::new("/home/jane doe/pods/gems/bin/pod");
        let got = pod_ruby_args(rb, pod_bin, vec![OsString::from("install"), OsString::from("--verbose")]);
        assert_eq!(
            got,
            vec![
                OsString::from("-r"),
                OsString::from("/home/jane doe/my assets/cocoapods/linux.rb"),
                OsString::from("/home/jane doe/pods/gems/bin/pod"),
                OsString::from("install"),
                OsString::from("--verbose"),
            ]
        );
    }

    #[test]
    fn locale_detection_honors_posix_precedence() {
        assert!(!is_utf8_locale(effective_locale(Some("C"), None, Some("en_US.UTF-8"))));
        assert!(!is_utf8_locale(effective_locale(Some(""), Some("C"), Some("en_US.UTF-8"))));
        assert!(!is_utf8_locale(effective_locale(None, Some("POSIX"), Some("en_US.UTF-8"))));
        assert!(!is_utf8_locale(effective_locale(None, None, None)));
        assert!(is_utf8_locale(effective_locale(None, None, Some("en_US.UTF-8"))));
        assert!(is_utf8_locale(effective_locale(Some("C.utf8"), None, Some("C"))));
        assert!(is_utf8_locale(effective_locale(Some(""), Some("en_US.utf-8"), Some("C"))));
    }
}
