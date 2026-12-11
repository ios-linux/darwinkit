//! A copied device's absolute data/ paths rewritten to its own (device create, clone, saved restore, the pool).
//!
//! The simulator sees a device's data as /Volumes/SystemRoot<repo>/var/<device>/data, and many stores keep that path
//! absolute: a copy of var/device-a64's data kept the base device's (lsd's csstore held every app's container there,
//! so a clone's apps ran in the base phone's containers). containermanagerd and MobileInstallation resolve containers
//! under HOME at run time; the rest are caches and preferences:
//!   - plists (also ones nested as data: NSKeyedArchiver blobs, FrontBoard's values): rewritten value by value;
//!   - sqlite dbs: text cells replaced, blob cells that are plists rewritten, then vacuumed (freed pages kept old rows);
//!   - other text: replaced; symlinks with an absolute target (MobileAsset's *_latest.locker): relinked;
//!   - lsd's csstores, CoreSpotlight indexes, e5rt caches, Biome stream segments and os_log archives: deleted (rebuilt,
//!     or past events);
//!   - anything else that still has the old path is reported.
//!
//! Only the copy's files are written (a reflinked file is copied on write; the base phone is never touched).
use anyhow::{bail, Context, Result};
use memchr::memmem;
use plist::Value;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The device's data as the simulator sees it, with a trailing slash
fn sim_path(dev: &Path) -> String {
    format!("{}{}/", crate::rundir::DARLING_VIEW, crate::devlife::realpath(dev).display())
}

struct Repath {
    old: String,
    new: String,
}

impl Repath {
    fn str(&self, s: &str) -> String {
        // the device dir itself (no trailing slash) too
        if s == self.old.trim_end_matches('/') { self.new.trim_end_matches('/').to_string() } else { s.replace(&self.old, &self.new) }
    }

    fn value(&self, v: Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.str(&s)),
            Value::Data(d) if d.starts_with(b"bplist00") || d.starts_with(b"<?xml") => Value::Data(self.plist(&d).unwrap_or(d)),
            Value::Array(a) => Value::Array(a.into_iter().map(|x| self.value(x)).collect()),
            Value::Dictionary(d) => Value::Dictionary(d.into_iter().map(|(k, x)| (self.str(&k), self.value(x))).collect()),
            v => v,
        }
    }

    /// A plist (binary or XML) with its paths rewritten, in its own format; None when it has none or is unreadable
    fn plist(&self, b: &[u8]) -> Option<Vec<u8>> {
        memmem::find(b, self.old.trim_end_matches('/').as_bytes())?;
        let v = self.value(Value::from_reader(std::io::Cursor::new(b)).ok()?);
        let mut out = vec![];
        if b.starts_with(b"bplist") { v.to_writer_binary(&mut out) } else { v.to_writer_xml(&mut out) }.ok()?;
        Some(out)
    }

    fn sqlite(&self, db: &Path) -> Result<usize> {
        use rusqlite::types::Value as Sql;
        let mut c = rusqlite::Connection::open(db)?;
        let tables: Vec<String> = c.prepare("select name from sqlite_master where type='table'")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let tx = c.transaction()?;
        let mut n = 0;
        for t in &tables {
            let cols: Vec<String> = tx.prepare(&format!("pragma table_info(\"{t}\")"))?.query_map([], |r| r.get(1))?.collect::<Result<_, _>>()?;
            for col in &cols {
                let rows: Vec<(i64, Sql)> = tx.prepare(&format!("select rowid, \"{col}\" from \"{t}\""))?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
                for (rowid, v) in rows {
                    let nv = match &v {
                        Sql::Text(s) if s.contains(&self.old) => Sql::Text(self.str(s)),
                        Sql::Blob(b) if memmem::find(b, self.old.as_bytes()).is_some() => Sql::Blob(self.plist(b).unwrap_or_else(|| b.clone())),
                        _ => continue,
                    };
                    if nv != v {
                        tx.execute(&format!("update \"{t}\" set \"{col}\"=?1 where rowid=?2"), rusqlite::params![nv, rowid])?;
                        n += 1;
                    }
                }
            }
        }
        tx.commit()?;
        c.execute_batch("vacuum")?;
        c.query_row("pragma wal_checkpoint(truncate)", [], |_| Ok(()))?;
        Ok(n)
    }
}

fn has(p: &Path, needle: &[u8]) -> bool {
    std::fs::read(p).is_ok_and(|b| memmem::find(&b, needle).is_some())
}

/// Every file under `dir` (symlinks too, but not ones to directories), not following links
fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            files(&e.path(), out);
        } else if !(t.is_symlink() && e.path().is_dir()) {
            out.push(e.path());
        }
    }
}

/// Rewrites `dev`'s data from `base`'s paths to its own, reporting each change to `log`; Ok(files that still have the
/// old path). Refuses a booted `dev` unless `force`.
pub fn repath(dev: &Path, base: &Path, force: bool, log: &mut dyn Write) -> Result<Vec<String>> {
    if crate::devlife::realpath(dev) == crate::devlife::realpath(base) {
        bail!("DEVICE is the base device");
    }
    if !force && crate::devlife::data_procs(dev) > 0 {
        bail!("{} is booted (stop it first)", dev.display());
    }
    let r = Repath { old: sim_path(base), new: sim_path(dev) };
    let old = r.old.as_bytes();
    let data = dev.join("data");
    let rel = |p: &Path| p.strip_prefix(&data).unwrap_or(p).display().to_string();
    let mut all = vec![];
    files(&data, &mut all);
    let mut hits = vec![];
    for p in all {
        if let Ok(t) = std::fs::read_link(&p) {
            let t = t.to_string_lossy();
            if t.contains(&r.old) {
                std::fs::remove_file(&p)?;
                std::os::unix::fs::symlink(r.str(&t), &p)?;
                writeln!(log, "  relinked {}", rel(&p))?;
            }
        } else if has(&p, old) {
            hits.push(p);
        }
    }
    let (mut gone, mut dbs, mut bad): (Vec<PathBuf>, Vec<PathBuf>, Vec<String>) = (vec![], vec![], vec![]);
    for p in &hits {
        let name = p.to_string_lossy();
        if gone.iter().any(|g| p.starts_with(g)) {
            continue;
        }
        if rel(p).starts_with("var/db/lsd/") && name.ends_with(".csstore") {
            std::fs::remove_file(p)?;
            writeln!(log, "  deleted {} (lsd rebuilds it)", rel(p))?;
            continue;
        }
        // a Biome stream segment: a fixed-size framed event log (only past events go)
        let segment = p.parent().is_some_and(|d| d.ends_with("local")) && p.file_name().is_some_and(|n| n.to_string_lossy().bytes().all(|c| c.is_ascii_digit()));
        if name.contains("/db/biome/streams/") && segment {
            std::fs::remove_file(p)?;
            writeln!(log, "  deleted {} (Biome stream segment)", rel(p))?;
            continue;
        }
        // os_log's archive (the base's past log entries) and the format strings they use
        if rel(p).starts_with("var/db/diagnostics/") || rel(p).starts_with("var/db/uuidtext/") {
            std::fs::remove_file(p)?;
            writeln!(log, "  deleted {} (past os_log entries)", rel(p))?;
            continue;
        }
        let cache = ["/index.spotlightV2/", "/CoreSpotlight/Priority/", "/com.apple.e5rt.e5bundlecache/"].iter().filter_map(|k| name.find(k).map(|i| PathBuf::from(&name[..i + k.len() - 1]))).next_back();
        if let Some(cut) = cache {
            let _ = std::fs::remove_dir_all(&cut);
            writeln!(log, "  deleted {}/ (cache)", rel(&cut))?;
            gone.push(cut);
            continue;
        }
        // a database's journal or WAL: its database
        let p = ["-wal", "-shm", "-journal"].iter().filter_map(|s| name.strip_suffix(s).map(PathBuf::from)).find(|d| d.exists()).unwrap_or_else(|| p.clone());
        let b = std::fs::read(&p)?;
        if b.starts_with(b"SQLite format 3") {
            if !dbs.contains(&p) {
                dbs.push(p);
            }
            continue;
        }
        let nb = if b.starts_with(b"bplist00") || b.starts_with(b"<?xml") {
            let nb = r.plist(&b).unwrap_or(b);
            // not a plist it could read (odd content): as bytes
            if memmem::find(&nb, old).is_some() { replace(&nb, old, r.new.as_bytes()) } else { nb }
        } else {
            match String::from_utf8(b) {
                Ok(s) => s.replace(&r.old, &r.new).into_bytes(),
                Err(_) => {
                    bad.push(rel(&p));
                    continue;
                }
            }
        };
        let tmp = PathBuf::from(format!("{}.repath", p.display()));
        std::fs::write(&tmp, nb)?;
        copy_stat(&p, &tmp)?;
        std::fs::rename(&tmp, &p)?;
        writeln!(log, "  rewrote {}", rel(&p))?;
    }
    dbs.sort();
    for db in dbs {
        let n = r.sqlite(&db).with_context(|| db.display().to_string())?;
        writeln!(log, "  rewrote {} ({n} cells)", rel(&db))?;
    }
    for p in &hits {
        if p.exists() && has(p, old) && !bad.contains(&rel(p)) {
            bad.push(rel(p));
        }
    }
    for b in &bad {
        writeln!(log, "  STILL HAS {}: {b}", r.old)?;
    }
    Ok(bad)
}

fn replace(b: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut last = 0;
    for i in memmem::find_iter(b, from) {
        if i >= last {
            out.extend_from_slice(&b[last..i]);
            out.extend_from_slice(to);
            last = i + from.len();
        }
    }
    out.extend_from_slice(&b[last..]);
    out
}

/// `dst` gets `src`'s mode and times
fn copy_stat(src: &Path, dst: &Path) -> std::io::Result<()> {
    let md = std::fs::metadata(src)?;
    std::fs::set_permissions(dst, md.permissions())?;
    std::fs::File::options().write(true).open(dst)?.set_times(std::fs::FileTimes::new().set_accessed(md.accessed()?).set_modified(md.modified()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_strings_keys_and_nested_plists() {
        let r = Repath { old: "/V/a/dev/".into(), new: "/V/a/dev-2/".into() };
        let mut inner = vec![];
        Value::Array(vec!["/V/a/dev/x".into()]).to_writer_binary(&mut inner).unwrap();
        let d: plist::Dictionary = [("/V/a/dev/k".to_string(), Value::from("/V/a/dev")), ("n".into(), Value::Data(inner))].into_iter().collect();
        let mut b = vec![];
        Value::Dictionary(d).to_writer_binary(&mut b).unwrap();
        let v = Value::from_reader(std::io::Cursor::new(r.plist(&b).unwrap())).unwrap();
        let d = v.as_dictionary().unwrap();
        assert_eq!(d.get("/V/a/dev-2/k").and_then(Value::as_string), Some("/V/a/dev-2"));
        let inner = Value::from_reader(std::io::Cursor::new(d.get("n").and_then(Value::as_data).unwrap())).unwrap();
        assert_eq!(inner, Value::Array(vec!["/V/a/dev-2/x".into()]));
        assert_eq!(replace(b"a/V/a/dev/b/V/a/dev/", b"/V/a/dev/", b"/N/"), b"a/N/b/N/");
    }
}
