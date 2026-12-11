//! The narrow curses sonames a swift.org toolchain (built on RHEL / Ubuntu) links, aliased to the wide libraries on
//! systems that have only those (Arch), or that the loader cannot find (NixOS's appimage-run FHS: in /usr/lib64 but
//! not in ld.so.cache, #35). The Swift toolchain imports no wide-char symbols and no symbol versions, so the wide
//! libraries serve it. The aliases live in a private dir (never /usr/lib, which the package manager owns); env() puts
//! it on LD_LIBRARY_PATH, and they are linked into the toolchain's own RUNPATH dirs too, because Swift Build runs
//! swiftc and the linker with a scrubbed environment.
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn compat_dir() -> PathBuf {
    super::super::home().join(".local/lib/curses-narrow-compat")
}

const LIB_DIRS: &[&str] = &["/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/lib64", "/lib", "/lib/x86_64-linux-gnu"];

fn find(name: &str) -> Option<PathBuf> {
    LIB_DIRS.iter().map(|d| Path::new(d).join(name)).find(|p| p.exists())
}

fn link(target: &Path, at: &Path) -> Result<()> {
    let _ = std::fs::remove_file(at);
    std::os::unix::fs::symlink(target, at)?;
    Ok(())
}

/// Makes the aliases, links them into the toolchain at `root` and checks that every binary and library there resolves
pub fn compat(root: &Path, say: &mut dyn FnMut(&str)) -> Result<()> {
    let dir = compat_dir();
    std::fs::create_dir_all(&dir)?;
    say(&format!("== curses compat aliases in {}", dir.display()));
    let cache = Command::new("ldconfig").arg("-p").stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let known = |n: &str| cache.lines().any(|l| l.split_whitespace().next() == Some(n));
    for stem in ["ncurses", "form", "panel", "menu", "tinfo"] {
        let narrow = format!("lib{stem}.so.6");
        let target = match find(&narrow) {
            // the host ships it: nothing to do when the loader finds it
            Some(_) if known(&narrow) => continue,
            Some(p) => p,
            None => match find(&format!("lib{stem}w.so.6")) {
                Some(p) => p,
                None => continue,
            },
        };
        link(&target, &dir.join(&narrow))?;
        say(&format!("  {narrow} -> {}", target.display()));
    }
    if !Path::new("/usr/lib/libxml2.so.2").exists() && Path::new("/usr/lib/libxml2.so.16").exists() {
        link(Path::new("/usr/lib/libxml2.so.16"), &dir.join("libxml2.so.2"))?;
    }
    let aliases: Vec<_> = std::fs::read_dir(&dir)?.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().contains(".so"))).collect();
    for sub in ["usr/lib", "usr/lib/swift/linux"] {
        let d = root.join(sub);
        if d.is_dir() {
            for a in &aliases {
                link(&std::fs::read_link(a)?, &d.join(a.file_name().unwrap()))?;
            }
        }
    }
    say(&format!("== curses compat: checking {}", root.display()));
    let ld_path = match std::env::var("LD_LIBRARY_PATH") {
        Ok(o) if !o.is_empty() => format!("{}:{o}", dir.display()),
        _ => dir.display().to_string(),
    };
    let mut missing = std::collections::BTreeSet::new();
    for f in files(root) {
        let Ok(o) = Command::new("ldd").arg("-r").arg(&f).env("LD_LIBRARY_PATH", &ld_path).stderr(Stdio::null()).output() else { continue };
        for l in String::from_utf8_lossy(&o.stdout).lines().filter(|l| l.contains("not found")) {
            missing.insert(l.split_whitespace().next().unwrap_or("").to_string());
        }
    }
    anyhow::ensure!(missing.is_empty(), "still unresolved (no wide twin on this host): {}", missing.into_iter().collect::<Vec<_>>().join(", "));
    say("  all sonames resolve");
    Ok(())
}

/// The toolchain's executables (in a bin/ dir) and shared libraries
fn files(root: &Path) -> Vec<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut v = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let (p, Ok(t)) = (e.path(), e.file_type()) else { continue };
            if t.is_dir() {
                stack.push(p);
            } else if t.is_file() {
                let name = e.file_name().to_string_lossy().into_owned();
                let exe = d.file_name().is_some_and(|n| n == "bin") && e.metadata().is_ok_and(|m| m.permissions().mode() & 0o100 != 0);
                if exe || name.contains(".so") {
                    v.push(p);
                }
            }
        }
    }
    v
}
