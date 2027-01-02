//! Thread-safe on-disk content-addressable store (CAS), Action Cache (AC), sccache WebDAV store,
//! and Gradle Remote Build Cache store with deterministic LRU eviction and SHA-256 verification.

use crate::sha256::{sha256_hex, Sha256Hasher};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Namespace {
    /// Content-addressed blobs (`/cas/{sha256}`, `/blobs/{sha256}`); SHA-256 verified on PUT & GET.
    Cas,
    /// Action cache entries (`/ac/{key}`).
    Ac,
    /// sccache WebDAV/HTTP entries (`/sccache/{relpath}`).
    Sccache,
    /// Gradle Remote Build Cache entries (`/{hash}`, `/cache/{hash}`).
    Gradle,
}

impl Namespace {
    fn dir_name(self) -> &'static str {
        match self {
            Self::Cas => "cas",
            Self::Ac => "ac",
            Self::Sccache => "sccache",
            Self::Gradle => "gradle",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    InvalidKey(String),
    DigestMismatch { expected: String, actual: String },
    TooLarge { size: u64, limit: u64 },
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidKey(msg) => write!(f, "invalid cache key: {msg}"),
            Self::DigestMismatch { expected, actual } => {
                write!(f, "SHA-256 digest mismatch: expected {expected}, got {actual}")
            }
            Self::TooLarge { size, limit } => {
                write!(f, "object size {size} exceeds cache limit {limit}")
            }
            Self::Io(msg) => write!(f, "cache I/O error: {msg}"),
        }
    }
}

impl std::error::Error for StoreError {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub puts: u64,
    pub evictions: u64,
    pub bytes_used: u64,
    pub max_bytes: u64,
    pub entry_count: usize,
}

#[derive(Debug, Clone)]
struct IndexEntry {
    path: PathBuf,
    size: u64,
    last_access: u64,
}

struct StoreInner {
    entries: HashMap<(Namespace, String), IndexEntry>,
    bytes_used: u64,
    access_clock: u64,
    hits: u64,
    misses: u64,
    puts: u64,
    evictions: u64,
}

/// Thread-safe persistent build cache backing REAPI CAS, Action Cache, sccache, and Gradle.
#[derive(Clone)]
pub struct CacheStore {
    root: PathBuf,
    max_bytes: u64,
    tmp_seq: Arc<AtomicU64>,
    inner: Arc<Mutex<StoreInner>>,
}

impl CacheStore {
    /// Opens or creates a cache store at `root` bounded by `max_bytes`.
    pub fn open(root: impl Into<PathBuf>, max_bytes: u64) -> Result<Self, StoreError> {
        let root = root.into();
        for ns in [Namespace::Cas, Namespace::Ac, Namespace::Sccache, Namespace::Gradle] {
            std::fs::create_dir_all(root.join(ns.dir_name()))
                .map_err(|e| StoreError::Io(e.to_string()))?;
        }
        let mut entries = HashMap::new();
        let mut bytes_used = 0u64;
        let mut clock = 0u64;
        for ns in [Namespace::Cas, Namespace::Ac, Namespace::Sccache, Namespace::Gradle] {
            let base = root.join(ns.dir_name());
            scan_existing(&base, &base, ns, &mut entries, &mut bytes_used, &mut clock);
        }
        let store = Self {
            root,
            max_bytes: max_bytes.max(1),
            tmp_seq: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(Mutex::new(StoreInner {
                entries,
                bytes_used,
                access_clock: clock,
                hits: 0,
                misses: 0,
                puts: 0,
                evictions: 0,
            })),
        };
        store.evict_if_needed()?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn stats(&self) -> CacheStats {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        CacheStats {
            hits: g.hits,
            misses: g.misses,
            puts: g.puts,
            evictions: g.evictions,
            bytes_used: g.bytes_used,
            max_bytes: self.max_bytes,
            entry_count: g.entries.len(),
        }
    }

    /// Validates a key for the target namespace and returns its canonicalized key and on-disk path.
    pub fn resolve_key_path(&self, ns: Namespace, raw_key: &str) -> Result<(String, PathBuf), StoreError> {
        let key = validate_key(ns, raw_key)?;
        let base = self.root.join(ns.dir_name());
        let path = match ns {
            Namespace::Cas | Namespace::Ac => {
                let prefix = &key[..2.min(key.len())];
                base.join(prefix).join(&key)
            }
            Namespace::Gradle => {
                let prefix = &key[..2.min(key.len())];
                base.join(prefix).join(&key)
            }
            Namespace::Sccache => {
                let mut p = base;
                for seg in key.split('/') {
                    p.push(seg);
                }
                p
            }
        };
        Ok((key, path))
    }

    /// Stores `data` under `(ns, raw_key)`, enforcing SHA-256 verification for `Namespace::Cas`
    /// and running deterministic LRU eviction to keep total bytes `<= max_bytes`.
    pub fn put(&self, ns: Namespace, raw_key: &str, data: &[u8]) -> Result<(), StoreError> {
        let mut cursor = std::io::Cursor::new(data);
        self.put_from_reader(ns, raw_key, &mut cursor, self.max_bytes)
            .map(|_| ())
    }

    /// Streams an object from `reader` directly into a temporary file using a fixed 64 KiB buffer
    /// (constant memory regardless of object size), computing SHA-256 incrementally for
    /// `Namespace::Cas`, enforcing `object_limit.min(self.max_bytes)` while reading, and
    /// atomically moving the finalized file into place.
    pub fn put_from_reader<R: Read>(
        &self,
        ns: Namespace,
        raw_key: &str,
        reader: &mut R,
        object_limit: u64,
    ) -> Result<u64, StoreError> {
        let (key, dst) = self.resolve_key_path(ns, raw_key)?;
        let effective_limit = object_limit.min(self.max_bytes);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| StoreError::Io(e.to_string()))?;
        }
        let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".tmp.{}.{seq}", std::process::id());
        let tmp = dst.with_file_name(tmp_name);
        let mut guard = TempFileGuard::new(tmp.clone());

        let mut file = std::fs::File::create(&tmp).map_err(|e| StoreError::Io(e.to_string()))?;
        let mut hasher = (ns == Namespace::Cas).then(Sha256Hasher::new);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(StoreError::Io(e.to_string())),
            };
            total = total.saturating_add(n as u64);
            if total > effective_limit {
                return Err(StoreError::TooLarge {
                    size: total,
                    limit: effective_limit,
                });
            }
            file.write_all(&buf[..n])
                .map_err(|e| StoreError::Io(e.to_string()))?;
            if let Some(h) = hasher.as_mut() {
                h.update(&buf[..n]);
            }
        }
        file.flush().map_err(|e| StoreError::Io(e.to_string()))?;
        drop(file);

        if let Some(h) = hasher {
            let actual = h.finalize_hex();
            if actual != key {
                return Err(StoreError::DigestMismatch {
                    expected: key,
                    actual,
                });
            }
        }

        replace_file_atomic(&tmp, &dst)?;
        guard.defuse();

        let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.access_clock += 1;
        let clock = g.access_clock;
        if let Some(prev) = g.entries.insert(
            (ns, key),
            IndexEntry {
                path: dst,
                size: total,
                last_access: clock,
            },
        ) {
            g.bytes_used = g.bytes_used.saturating_sub(prev.size);
        }
        g.bytes_used = g.bytes_used.saturating_add(total);
        g.puts += 1;
        evict_locked(&mut g, self.max_bytes);
        Ok(total)
    }

    /// Reads an object from `(ns, raw_key)`, updating its LRU timestamp on hit.
    /// For `Namespace::Cas`, verifies on-disk SHA-256 integrity and evicts corrupted blobs.
    pub fn get(&self, ns: Namespace, raw_key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let (key, dst) = self.resolve_key_path(ns, raw_key)?;
        let bytes = match std::fs::read(&dst) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.misses += 1;
                if let Some(prev) = g.entries.remove(&(ns, key)) {
                    g.bytes_used = g.bytes_used.saturating_sub(prev.size);
                }
                return Ok(None);
            }
            Err(e) => return Err(StoreError::Io(e.to_string())),
        };
        if ns == Namespace::Cas {
            let actual = sha256_hex(&bytes);
            if actual != key {
                // Corrupt on-disk blob: delete & treat as cache miss so callers rebuild cleanly.
                let _ = std::fs::remove_file(&dst);
                let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.misses += 1;
                if let Some(prev) = g.entries.remove(&(ns, key)) {
                    g.bytes_used = g.bytes_used.saturating_sub(prev.size);
                }
                return Ok(None);
            }
        }
        let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.access_clock += 1;
        let clock = g.access_clock;
        g.hits += 1;
        let sz = bytes.len() as u64;
        match g.entries.get_mut(&(ns, key.clone())) {
            Some(entry) => entry.last_access = clock,
            None => {
                g.entries.insert(
                    (ns, key),
                    IndexEntry {
                        path: dst,
                        size: sz,
                        last_access: clock,
                    },
                );
                g.bytes_used = g.bytes_used.saturating_add(sz);
            }
        }
        Ok(Some(bytes))
    }

    /// Checks existence and returns object byte length without transferring payload bytes.
    pub fn head(&self, ns: Namespace, raw_key: &str) -> Result<Option<u64>, StoreError> {
        let (key, dst) = self.resolve_key_path(ns, raw_key)?;
        match std::fs::metadata(&dst) {
            Ok(meta) if meta.is_file() => {
                let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.access_clock += 1;
                let clock = g.access_clock;
                g.hits += 1;
                if let Some(entry) = g.entries.get_mut(&(ns, key)) {
                    entry.last_access = clock;
                }
                Ok(Some(meta.len()))
            }
            _ => {
                let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.misses += 1;
                Ok(None)
            }
        }
    }

    /// Deletes an entry from disk and index, returning true if it existed.
    pub fn delete(&self, ns: Namespace, raw_key: &str) -> Result<bool, StoreError> {
        let (key, dst) = self.resolve_key_path(ns, raw_key)?;
        let removed_file = match std::fs::remove_file(&dst) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(StoreError::Io(e.to_string())),
        };
        let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(prev) = g.entries.remove(&(ns, key)) {
            g.bytes_used = g.bytes_used.saturating_sub(prev.size);
            return Ok(true);
        }
        Ok(removed_file)
    }

    fn evict_if_needed(&self) -> Result<(), StoreError> {
        let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        evict_locked(&mut g, self.max_bytes);
        Ok(())
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn defuse(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Atomically moves `tmp` into `dst`. On Windows, if `rename` fails because `dst` already exists,
/// removes `dst` and retries `rename(tmp, dst)` (never deleting `tmp` early or doing a non-atomic
/// direct write).
fn replace_file_atomic(tmp: &Path, dst: &Path) -> Result<(), StoreError> {
    match std::fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(err) => {
            #[cfg(windows)]
            {
                let _ = err;
                let _ = std::fs::remove_file(dst);
                std::fs::rename(tmp, dst).map_err(|e2| StoreError::Io(e2.to_string()))
            }
            #[cfg(not(windows))]
            {
                Err(StoreError::Io(err.to_string()))
            }
        }
    }
}

fn evict_locked(g: &mut StoreInner, max_bytes: u64) {
    while g.bytes_used > max_bytes && !g.entries.is_empty() {
        let victim = g
            .entries
            .iter()
            .min_by_key(|(_, e)| e.last_access)
            .map(|(k, _)| k.clone());
        let Some(k) = victim else { break };
        if let Some(entry) = g.entries.remove(&k) {
            let _ = std::fs::remove_file(&entry.path);
            g.bytes_used = g.bytes_used.saturating_sub(entry.size);
            g.evictions += 1;
        }
    }
}

fn validate_key(ns: Namespace, raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err(StoreError::InvalidKey("key is empty or exceeds 256 bytes".into()));
    }
    if trimmed.contains('\0') || trimmed.contains('\\') || trimmed.contains(':') {
        return Err(StoreError::InvalidKey("key contains illegal path characters".into()));
    }
    match ns {
        Namespace::Cas => {
            let lower = trimmed.to_ascii_lowercase();
            if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(StoreError::InvalidKey(format!(
                    "CAS key must be 64-char hex SHA-256, got '{trimmed}'"
                )));
            }
            Ok(lower)
        }
        Namespace::Ac | Namespace::Gradle => {
            if trimmed.contains('/') || trimmed == "." || trimmed == ".." || trimmed.contains("..") {
                return Err(StoreError::InvalidKey(format!("illegal path segment in '{trimmed}'")));
            }
            if !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(StoreError::InvalidKey(format!("unsupported characters in '{trimmed}'")));
            }
            Ok(trimmed.to_string())
        }
        Namespace::Sccache => {
            let mut segs = Vec::new();
            for seg in trimmed.split('/') {
                if seg.is_empty() || seg == "." || seg == ".." || seg.contains("..") {
                    return Err(StoreError::InvalidKey(format!(
                        "illegal path traversal segment in sccache key '{trimmed}'"
                    )));
                }
                if !seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                {
                    return Err(StoreError::InvalidKey(format!(
                        "unsupported characters in sccache segment '{seg}'"
                    )));
                }
                segs.push(seg);
            }
            Ok(segs.join("/"))
        }
    }
}

fn scan_existing(
    base: &Path,
    dir: &Path,
    ns: Namespace,
    entries: &mut HashMap<(Namespace, String), IndexEntry>,
    bytes_used: &mut u64,
    clock: &mut u64,
) {
    if !dir.is_dir() {
        return;
    }
    let mut found: Vec<(u64, String, PathBuf, u64)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(iter) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in iter.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".tmp.") {
                let _ = std::fs::remove_file(&p);
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(meta) = entry.metadata() {
                let rel = p
                    .strip_prefix(base)
                    .ok()
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let key = match ns {
                    Namespace::Sccache => rel,
                    _ => p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                };
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                found.push((mtime, key, p, meta.len()));
            }
        }
    }
    found.sort_by_key(|(mtime, _, _, _)| *mtime);
    for (_, key, path, size) in found {
        if !key.is_empty() {
            *clock += 1;
            *bytes_used = bytes_used.saturating_add(size);
            entries.insert(
                (ns, key),
                IndexEntry {
                    path,
                    size,
                    last_access: *clock,
                },
            );
        }
    }
}
