//! The chunked AOT image.
//!
//! One chunk per library / executable: a dyld-cache dylib, a placed runtime Mach-O, or (app tier) a placed app
//! executable of the device. Each chunk is translated by libarm64jit's builder (X86SIM_A64_AOT_JOB, see
//! linux/arm64jit/jitcache.cpp) into its own *slot* of the code slab: translated code is slab-position dependent
//! (rel32 to the prelude, RIP-relative constants), so a slot is fixed once assigned and a rebuilt chunk goes back into
//! it. The image libarm64jit loads (`<uuid>-<build>.aot`, format A64JC06) is assembled here from the chunk files, so
//! the fast-load path (mapped `.map` / `.idx`, lazy registration) is unchanged.
//!
//! Layout under the jitcache dir J:
//!   J/placement.txt               non-cache Mach-O slots (crate::placement)
//!   J/aot/config.json             runtime, training dirs, scope, budget
//!   J/aot/manifest.json           built chunks (key, slot, sizes) and the assembled image
//!   J/aot/chunks/<id>.<key>.aotc  chunk files (A64CK01)
//!   J/aot/progress.json           live build progress (GUI / CLI)
//!   J/<uuid>-<build>.aot          the image
use crate::discover::{self, Kind, Source};
use crate::dyldcache::Cache;
use crate::features;
use crate::hot::{self, Hot};
use crate::key;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// libarm64jit's code cache is at most 2000 MB (RAM 13: host calls go through a stub page next to it, so only reach to
/// that page limits it; was 1344 MB, rel32 reach of libarm64jit and glibc); 384 MB of it stays free for
/// each process's own translations.
pub const SLAB_MB: u64 = 2000;
pub const DEFAULT_BUDGET_MB: u64 = SLAB_MB - 256;
/// Speed 35 / v1.1.8: slab space a full build leaves in the main 2000 MB slab for each process's live
/// translations. Since 2026-11-28, processes past the main slab overflow seamlessly into the 2016 MB
/// overflow region below `base - 8 MB` (no abort), so keeping 160 MB in the main slab frees +96 MB for
/// shared OS frameworks & installed apps (`1832 MB` hot-set room) without risking `rel32` overflow.
pub const FULL_LIVE_ROOM_MB: u64 = 160;
/// Cap on per-chunk static over-reservation for newly installed `Kind::App` Mach-O chunks (unless hot
/// profile demand itself exceeds this) so one large third-party app/framework never starves OS frameworks.
const APP_STATIC_CHUNK_CAP: u64 = 64 << 20;
/// Cap on total `Kind::App` static reservation across all installed apps inside the shared AOT slab.
const APP_STATIC_TOTAL_CAP: u64 = 256 << 20;
/// libarm64jit's per-process code cache: image + PROCESS_ROOM_MB, at least 768 MB, at most SLAB_MB (jit.cpp
/// code_cache_mb). What a process translates past it goes to the overflow region below the cache (no abort since
/// 2026-11-28), where its blocks link to image blocks only within rel32 reach.
pub const PROCESS_ROOM_MB: u64 = 384;

/// MB left in each process's code cache for its own translations, for an image of `image_mb` MB of code
pub fn process_room_mb(image_mb: u64) -> u64 {
    (image_mb + PROCESS_ROOM_MB).clamp(768, SLAB_MB).saturating_sub(image_mb)
}

/// the code size in an image's header (PersistHeader::code_size, at byte 32, as libarm64jit reads it)
pub fn image_code_bytes(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut h = [0u8; 40];
    std::fs::File::open(path).ok()?.read_exact(&mut h).ok()?;
    Some(u64::from_le_bytes(h[32..40].try_into().ok()?))
}
const HOT_BYTES_PER_BLOCK: f64 = 260.0;
/// x86 bytes per arm64 code byte for full static coverage (default until a measurement sets it in the manifest)
const DEFAULT_STATIC_RATIO: f64 = 3.0;
const SLOT_ALIGN: u64 = 64 << 10;
const POOL_TOTAL: u64 = 2 << 20;
const POOL_REGION: u64 = 32 << 10;

/// Wave R (E5): default cap for the `.hot.map` huge-page copy diet (~256 MB, 2 MB aligned),
/// saving >=1.4 GB of tmpfs RAM on a 1.84 GB relocated AOT image under Linux 6.8 `PR_SET_THP_DISABLE`.
pub const HOT_MAP_DEFAULT_CAP_BYTES: u64 = 256 << 20;
const HOT_MAP_ALIGN: u64 = 2 << 20;

/// Metadata emitted beside `<image>.aot` as `<image>.aot.hot.meta` so `a64hugecopy` knows the exact
/// 2 MB-aligned hot prefix to promote into tmpfs huge pages without copying the entire ~1.84 GB image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotMapMeta {
    pub hot_bytes: u64,
    pub total_code_bytes: u64,
    pub saved_tmpfs_bytes: u64,
    pub chunks_in_hot: usize,
    pub total_chunks: usize,
}

/// Computes the 2 MB-aligned `.hot.map` prefix covering hot chunks up to `cap_bytes` (default 256 MB).
pub fn compute_hot_map_meta(recs: &[ChunkRec], total_code_bytes: u64, cap_bytes: u64) -> HotMapMeta {
    let cap = if cap_bytes == 0 { HOT_MAP_DEFAULT_CAP_BYTES } else { cap_bytes };
    let cap_aligned = cap.div_ceil(HOT_MAP_ALIGN) * HOT_MAP_ALIGN;
    let mut hot_end = 0u64;
    let mut chunks_in_hot = 0usize;
    for r in recs {
        let is_cold = r.name.ends_with("#cold");
        if is_cold {
            continue;
        }
        let end = r.slot_off.saturating_add(r.used);
        if end <= cap_aligned {
            hot_end = hot_end.max(end);
            chunks_in_hot += 1;
        }
    }
    let aligned_hot = if hot_end > 0 {
        (hot_end.div_ceil(HOT_MAP_ALIGN) * HOT_MAP_ALIGN).min(total_code_bytes)
    } else {
        cap_aligned.min(total_code_bytes)
    };
    let hot_bytes = aligned_hot.min(cap_aligned).min(total_code_bytes);
    HotMapMeta {
        hot_bytes,
        total_code_bytes,
        saved_tmpfs_bytes: total_code_bytes.saturating_sub(hot_bytes),
        chunks_in_hot,
        total_chunks: recs.len(),
    }
}

/// Path to the headless multi-threaded native Linux ELF AOT worker (`a64-aot-elf`), if installed.
pub fn headless_elf_worker_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("X86SIM_AOT_ELF_BIN") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let cands = [
        repo_root().join("darling-prefix/libexec/darling/usr/libexec/darling/a64-aot-elf"),
        scratch().join("arm64/build-arm64jit/a64-aot-elf"),
    ];
    cands.into_iter().find(|p| p.is_file())
}

/// Returns true when headless multi-threaded ELF AOT mode is requested and available.
pub fn use_headless_elf(cfg: &Config) -> Option<PathBuf> {
    let env_on = std::env::var("X86SIM_AOT_HEADLESS").ok().is_some_and(|v| v.trim() == "1");
    if !(cfg.headless_elf || env_on) {
        return None;
    }
    headless_elf_worker_path()
}

/// The active x86sim CLI binary (AppImage-safe via current_exe, falling back to `<root>/cli/x86sim`).
pub fn x86sim_cli() -> PathBuf {
    let b = bin();
    if b.is_file() {
        b
    } else {
        repo_root().join("cli/x86sim")
    }
}

pub fn repo_root() -> PathBuf {
    if let Ok(r) = std::env::var("X86SIM_ROOT") {
        return PathBuf::from(r);
    }
    // a build in place (<root>/tools/launcher/target/release/<exe>, as in the AppImage's data dir): that root
    if let Some(r) = std::env::current_exe().ok().and_then(|e| e.ancestors().nth(5).map(Path::to_path_buf)) {
        if r.join("cli/lib/config.sh").exists() {
            return r;
        }
    }
    // tools/launcher/core -> repo
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    here.ancestors().nth(3).map(Path::to_path_buf).unwrap_or(here)
}

/// $X86SIM_SCRATCH as config.sh settles it (an AppImage install: its cache dir; a checkout: ~/scratch/x86sim)
pub fn scratch() -> PathBuf {
    crate::config::get("X86SIM_SCRATCH").map_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join("scratch/x86sim"), PathBuf::from)
}

/// The x86sim program: beside the running one (a build in place), else the repo's build
pub fn bin() -> PathBuf {
    std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("x86sim"))).filter(|p| p.is_file()).unwrap_or_else(|| repo_root().join("tools/launcher/target/release/x86sim"))
}

/// `x86sim TOOL` (ctl, aot, mcp, serve: a process named x86sim-TOOL)
pub fn tool(t: &str) -> std::process::Command {
    let mut c = std::process::Command::new(bin());
    c.arg(t);
    c
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub runtime_root: PathBuf,
    /// device dir (app tier and feature profile); None: system tier only
    pub device: Option<PathBuf>,
    pub training: Vec<PathBuf>,
    /// "hot": training blocks only (the pre-Speed 18 image); "loaded": libraries any process loads (dependency
    /// closure of the placed executables plus every library with training blocks), hot first, then static code up to
    /// the budget; "all": every library
    pub scope: String,
    pub budget_mb: u64,
    /// leave out the chunks of features turned off in the device's features.json
    pub follow_features: bool,
    /// Darling prefix for builder processes (never the live sim's)
    pub test_prefix: PathBuf,
    /// Speed 31: per-process training .bins newer than this (unix seconds) are left out of the hot set (`.live` files
    /// always count): keeps an image update to what was asked for (e.g. the .live feedback) instead of every profile
    /// recorded since. None: every file.
    pub train_until: Option<u64>,
    /// Speed 32 (opt-in, needs `build --full`): hot/cold layout. With N > 0 (scope "hot"), the globally hottest N% of
    /// the trained blocks of each cache library stay in its chunk and the rest goes to a "<name>#cold" chunk; every hot
    /// head is laid out before every cold tail, so the code that runs most is contiguous across libraries (fewer
    /// pages and cache sets). No successor is followed in scope "hot", so the two halves never share a block.
    pub hot_split_pct: u32,
    /// Wave R (E5): when true (or `X86SIM_AOT_HEADLESS=1`), dispatch cache-tier chunk translation to
    /// the headless multi-threaded Linux ELF worker `a64-aot-elf` without booting a Darling prefix.
    #[serde(default)]
    pub headless_elf: bool,
    /// Wave R (E5): maximum hot prefix size in MB for `.hot.map` huge-page promotion (0 = default 256 MB).
    #[serde(default)]
    pub hot_map_cap_mb: u64,
}

impl Default for Config {
    fn default() -> Self {
        let r = repo_root();
        let s = scratch();
        Config {
            runtime_root: r.join("runtimes/ios-27.2-24B8117-arm64/RuntimeRoot"),
            device: Some(r.join("var/device-a64")),
            training: vec![s.join("s15/train5"), s.join("s17/train6")],
            scope: "hot".into(),
            budget_mb: DEFAULT_BUDGET_MB,
            follow_features: false,
            test_prefix: s.join("a64testprefix"),
            train_until: None,
            hot_split_pct: 0,
            headless_elf: false,
            hot_map_cap_mb: 256,
        }
    }
}

/// A saved path that no longer exists, moved by the x86Code -> x86Sim rename (AppRun moves ~/.local/share/x86code and
/// ~/.cache/x86code once): the same path with the x86code component renamed, if that one exists.
fn renamed(p: &Path) -> Option<PathBuf> {
    if p.exists() {
        return None;
    }
    let mut hit = false;
    let q: PathBuf = p
        .components()
        .map(|c| match c.as_os_str().to_str() {
            Some("x86code") => {
                hit = true;
                std::ffi::OsStr::new("x86sim")
            }
            _ => c.as_os_str(),
        })
        .collect();
    (hit && q.exists()).then_some(q)
}

impl Config {
    /// config.json keeps absolute paths. After the rename move they pointed into the old directories: the test prefix
    /// under a missing ~/.cache/x86code made every pre-translate worker fail ("only 0 of N chunks finished"), the
    /// training dirs were silently missing. Renamed paths are followed; a test prefix whose directory is gone is the
    /// default one.
    pub fn healed(mut self) -> Config {
        let heal = |p: &mut PathBuf| {
            if let Some(q) = renamed(p) {
                *p = q;
            }
        };
        heal(&mut self.runtime_root);
        if let Some(d) = self.device.as_mut() {
            heal(d);
        }
        self.training.iter_mut().for_each(heal);
        heal(&mut self.test_prefix);
        if !self.test_prefix.parent().is_some_and(|d| d.is_dir()) {
            self.test_prefix = scratch().join("a64testprefix");
        }
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChunkRec {
    pub name: String,
    pub kind: Option<Kind>,
    pub key: String,
    pub ident: String,
    pub addr: u64,
    pub codegen: u64,
    pub slot_off: u64,
    pub slot_size: u64,
    pub used: u64,
    pub blocks: u64,
    pub hot: u64,
    pub file: Option<String>,
    pub bytes: u64,
    /// "built" | "empty" (nothing persistable) | "truncated" (slot full: the rest stays lazy) | "evicted" (no room) |
    /// "conflict" (constant pool clash) | "failed" (its builder failed twice with this key: left out, see `error`)
    pub state: String,
    pub secs: f64,
    pub pool: u64,
    pub built_at: u64,
    /// Speed 33: .live blocks in this chunk's ranges when it was built (bounds feedback rebuilds: only new live
    /// blocks since then make it stale, so a chunk whose slot cannot hold them all is not rebuilt on every update)
    #[serde(default)]
    pub live_seen: u64,
    /// state "failed": why its builder failed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ChunkRec {
    /// A record of a chunk with no build under its current key (`state` "failed" / "evicted")
    fn unbuilt(c: &PlanChunk, state: &str) -> ChunkRec {
        ChunkRec {
            name: c.src.name.clone(),
            kind: Some(c.src.kind.clone()),
            key: c.key.clone(),
            ident: c.src.ident.clone(),
            addr: c.src.addr,
            codegen: key::codegen(),
            hot: c.hot.len() as u64,
            state: state.into(),
            built_at: now(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Image {
    pub file: String,
    pub size: u64,
    pub code_size: u64,
    pub chunks: usize,
    pub blocks: u64,
    pub built_at: u64,
    /// Wave R (E5): 2 MB-aligned `.hot.map` prefix byte budget emitted to `<file>.hot.meta`.
    #[serde(default)]
    pub hot_code_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub version: u32,
    pub cache_uuid: String,
    pub static_ratio: Option<f64>,
    pub chunks: BTreeMap<String, ChunkRec>,
    pub image: Option<Image>,
}

pub struct Paths {
    pub jc: PathBuf,
    pub aot: PathBuf,
    /// AOT cache 1: the placement table a plan / build uses: J/placement.txt, or a staged table (an app install's,
    /// committed only once an image for it exists, see appcache.rs). The builders run with its directory as their
    /// jitcache dir (libarm64jit maps the placed files from the table it finds there).
    pub place: PathBuf,
}

impl Paths {
    pub fn new(jc: &Path) -> Paths {
        Paths { jc: jc.to_path_buf(), aot: jc.join("aot"), place: jc.join("placement.txt") }
    }
    /// The same cache dir with a staged placement table (`<dir>/placement.txt`).
    pub fn staged(jc: &Path, dir: &Path) -> Paths {
        Paths { place: dir.join("placement.txt"), ..Paths::new(jc) }
    }
    pub fn is_staged(&self) -> bool {
        self.place != self.jc.join("placement.txt")
    }
    /// The builders' jitcache dir: where the table is.
    pub fn builder_jc(&self) -> PathBuf {
        self.place.parent().map(Path::to_path_buf).unwrap_or_else(|| self.jc.clone())
    }
    pub fn default_jc() -> PathBuf {
        std::env::var("X86SIM_A64_JITCACHE_DIR").map(PathBuf::from).unwrap_or_else(|_| scratch().join("jitcache"))
    }
    pub fn config(&self) -> PathBuf {
        self.aot.join("config.json")
    }
    pub fn manifest(&self) -> PathBuf {
        self.aot.join("manifest.json")
    }
    pub fn progress(&self) -> PathBuf {
        self.aot.join("progress.json")
    }
    pub fn chunks(&self) -> PathBuf {
        self.aot.join("chunks")
    }
    pub fn placement(&self) -> PathBuf {
        self.place.clone()
    }
    /// The iOS build a cache dir is for ("jc-<build>")
    fn build_name(&self) -> Option<&str> {
        self.jc.file_name()?.to_str()?.strip_prefix("jc-")
    }
    /// The table every phone reads: the placement table is part of the image's key, and a phone's first boot copies
    /// the committed one into the cache dir (the boot). Work before any boot (the setup page's pre-translation, an app
    /// install) must use that same table, or it builds an image under a key no phone looks for.
    pub fn ensure_table(&self) -> Result<()> {
        if self.placement().exists() {
            return Ok(());
        }
        let build = self.build_name().unwrap_or("");
        let shipped = repo_root().join(format!("cli/libexec/arm64/placement-{build}.txt"));
        if !build.is_empty() && shipped.exists() {
            std::fs::create_dir_all(&self.jc)?;
            std::fs::copy(&shipped, self.placement()).with_context(|| format!("copying {}", shipped.display()))?;
        }
        Ok(())
    }
    pub fn load_config(&self) -> Config {
        let c: Config = std::fs::read(self.config()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        c.healed()
    }
    pub fn save_config(&self, c: &Config) -> Result<()> {
        write_json(&self.config(), c)
    }
    pub fn load_manifest(&self) -> Manifest {
        std::fs::read(self.manifest()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
}

pub fn write_json<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    crate::devlife::atomic_write(p, &serde_json::to_vec_pretty(v)?)?;
    Ok(())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A chunk of the current plan.
#[derive(Debug, Clone)]
pub struct PlanChunk {
    pub src: Source,
    pub key: String,
    pub hot: Vec<(u64, u32)>,
    pub est_hot: u64,
    pub est_full: u64,
    /// slot size this plan wants for a fresh build
    pub want: u64,
    pub feature: Option<String>,
    pub placed_path: Option<PathBuf>,
    /// AOT cache 1: an app chunk of another phone (its file is not under this build's device data): kept in the image
    /// when built, never built here
    pub foreign: bool,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ChunkStatus {
    pub name: String,
    pub kind: Kind,
    /// "up-to-date" | "stale" | "missing" | "failed" (its build failed with this key: left out, translated live,
    /// retried when the key changes or by `update --only NAME --force`)
    pub state: String,
    pub reasons: Vec<String>,
    pub hot_blocks: usize,
    pub blocks: u64,
    pub bytes: u64,
    pub slot_mb: f64,
    pub feature: Option<String>,
}

/// `x86sim aot status --json`: the pre-translated image of a runtime and its chunks
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct Status {
    pub schema: crate::json::Schema<1>,
    pub cache_uuid: String,
    pub image: String,
    pub image_present: bool,
    /// the image on disk was assembled from exactly the up-to-date chunks
    pub image_current: bool,
    pub scope: String,
    pub budget_mb: u64,
    pub total: usize,
    pub up_to_date: usize,
    pub stale: usize,
    pub missing: usize,
    /// chunks whose build failed with their current key (left out until the key changes; not counted as stale)
    #[serde(default)]
    pub failed: usize,
    pub dropped: usize,
    pub training_files: usize,
    pub hot_blocks: usize,
    /// the installed translator's codegen version (and where it was read): keys and the image name follow it
    pub codegen: u64,
    pub codegen_source: key::CodegenSource,
    /// what the installed translator puts in a cache key (key::TranslatorFacts; None: not readable) and what this
    /// program's image and chunk names hold (key::KEY_SCHEME)
    pub translator_key_scheme: Option<u64>,
    pub key_scheme: u64,
    /// the installed translator can't use the image this program names (image_current is false then): why, with the fix
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translator_mismatch: Option<String>,
    /// the installed translator is older than the checkout's source (a note: it still uses its own images)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translator_behind: Option<String>,
    /// MB of code in the image on disk (0: none) and what that leaves each process's code cache for its own code;
    /// room_low: under FULL_LIVE_ROOM_MB (busy apps continue in the overflow region; a full build trims the image)
    pub image_mb: u64,
    pub process_room_mb: u64,
    pub room_low: bool,
    /// chunks in the image on disk (0: none), and a warning when that is far fewer than the plan wants
    #[serde(default)]
    pub image_chunks: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_low: Option<String>,
    pub chunks: Vec<ChunkStatus>,
}

pub struct Plan {
    pub cfg: Config,
    pub cache_uuid: String,
    pub build: u64,
    pub image_name: String,
    pub chunks: Vec<PlanChunk>,
    pub hot: Hot,
}

/// The release's training file for this cache dir's iOS build (cli/libexec/arm64/training-<build>.x86t).
pub fn shipped_training(p: &Paths) -> Option<PathBuf> {
    Some(repo_root().join(format!("cli/libexec/arm64/training-{}.x86t", p.build_name()?)))
}

/// Perf 8: libarm64jit maps the libsystem stub dylibs it generates at fixed addresses at the top of the cache window
/// (linux/arm64jit/a64.h kStubBase, kStubSlot), so their blocks belong in the image (the cache's import stubs link to
/// them). One chunk each, trained blocks only (no file to scan); identity = the stubs' code hash that the first process
/// of the image key recorded in `<image key>.stubs`.
pub(crate) const STUB_BASE: u64 = crate::placement::HI;
const STUB_SLOT: u64 = 0x4_0000;
fn stub_sources(p: &Paths, uuid: &str) -> Vec<discover::Source> {
    let image = key::image_name(uuid, key::build_id(&p.placement()));
    let mut hash = std::fs::read_to_string(p.jc.join(image.replace(".aot", ".stubs"))).unwrap_or_default();
    // 2026-11-13: a new placement (an app install) is a new key, whose .stubs file the first process started under it
    // writes. An update before that (an app install's) planned no stub chunks, so the image left out the libsystem stub
    // dylibs every process calls (1169 of 1172 chunks on visionOS): every process then translated and linked them
    // itself, ~50 MB more each (idle 1.2 -> 2.9-3.1 GB). The stubs' code hash does not depend on the placement
    // (every key of a runtime records the same one), so the newest .stubs of this cache stands in; the file itself is
    // still left to the first process (it records what the running libarm64jit really has).
    if hash.trim().is_empty() {
        let newest = std::fs::read_dir(&p.jc)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(uuid) && e.file_name().to_string_lossy().ends_with(".stubs"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .max_by_key(|(t, _)| *t);
        if let Some((_, f)) = newest {
            hash = std::fs::read_to_string(f).unwrap_or_default();
        }
    }
    let hash = hash.trim();
    if hash.is_empty() {
        return vec![];
    }
    ["libsystem_kernel", "libsystem_platform", "libsystem_pthread"]
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let addr = STUB_BASE + i as u64 * STUB_SLOT;
            discover::Source { name: format!("x86sim-stubs/{n}.dylib"), kind: Kind::Placed, ident: hash.to_string(), addr, ranges: vec![(addr, addr + STUB_SLOT)], code_bytes: STUB_SLOT }
        })
        .collect()
}

/// Discover the chunk sources, the hot set and the scope (no translation).
pub fn plan(p: &Paths, cfg: &Config) -> Result<Plan> {
    p.ensure_table()?;
    let cache = Cache::open(&cfg.runtime_root).context("opening the dyld cache")?;
    let uuid = cache.uuid_hex();
    // the cache dir's own per-process JIT caches are training profiles too (the sim records them on every boot)
    let mut training = cfg.training.clone();
    if !training.contains(&p.jc) {
        training.push(p.jc.clone());
    }
    let shipped = shipped_training(p);
    let mut hot = hot::load(&training, &uuid, &p.aot.join("hot.bin"), cfg.train_until, shipped.as_deref().filter(|s| s.exists()))?;
    // "hot" and "loaded" pick what phones have run; with no training yet (a fresh install) they would pick nothing, so
    // the first build translates everything
    let mut cfg = cfg.clone();
    if hot.blocks.is_empty() && hot.live.is_empty() && cfg.scope != "all" {
        cfg.scope = "all".into();
    }
    let cfg = &cfg;
    let mut sources = discover::cache_sources(&cache);
    let mut placed_paths = HashMap::new();
    let placements = discover::read_placement(&p.placement());
    let mut placed_deps: Vec<String> = Vec::new();
    // AOT cache 1: the cache dir (and its image) is shared by every phone of the runtime, so an app key resolves under
    // any phone's data: before, an update run for one phone left every other phone's apps out of the image. Only the
    // phone the builders run for (cfg.device) can have its apps' chunks built; another phone's built chunks are kept.
    let datas = app_data_dirs(cfg.device.as_deref());
    let mut foreign: HashSet<String> = HashSet::new();
    for pl in &placements {
        let resolved = if discover::is_app_key(&pl.key) {
            let mut hit = None;
            let uuid_key = discover::parse_app_uuid_key(&pl.key);
            for (i, d) in datas.iter().enumerate() {
                let path = match uuid_key {
                    Some((uuid_hex, rel)) => {
                        let Some(found) = discover::find_app_file(d, uuid_hex, rel, pl.fsize) else { continue };
                        found
                    }
                    None => d.join(&pl.key),
                };
                if let Some(pf) = discover::placed_source(pl, &path)? {
                    if i > 0 || cfg.device.is_none() {
                        foreign.insert(pl.key.clone());
                    }
                    hit = Some((path, pf));
                    break;
                }
            }
            hit
        } else {
            let Some(path) = discover::placed_path(pl, &cfg.runtime_root, cfg.device.as_deref()) else { continue };
            discover::placed_source(pl, &path)?.map(|pf| (path, pf))
        };
        if let Some((path, pf)) = resolved {
            if let Ok(data) = std::fs::read(&path) {
                if let Some(img) = crate::macho::FileImage::parse(&data) {
                    placed_deps.extend(img.header.dylibs.iter().cloned());
                }
            }
            placed_paths.insert(pf.source.name.clone(), path);
            sources.push(pf.source);
        }
    }
    sources.extend(stub_sources(p, &uuid));
    let man0 = p.load_manifest();
    let ratio = man0.static_ratio.unwrap_or(DEFAULT_STATIC_RATIO);
    // RAM 2 (JIT): x86 bytes per hot block from the chunks built so far (per library, else the image's mean) instead
    // of a fixed 260 (measured 2026-11-03: 218 on average): the fixed figure plus a 1/4 margin left 330 of 1088 MB of
    // slots empty while 969 libraries were out of the image.
    let built: Vec<&ChunkRec> = man0.chunks.values().filter(|r| r.blocks >= 256 && r.used > 0 && r.state == "built").collect();
    let mean_bpb = if built.is_empty() { HOT_BYTES_PER_BLOCK } else { built.iter().map(|r| r.used).sum::<u64>() as f64 / built.iter().map(|r| r.blocks).sum::<u64>() as f64 };
    // Perf 22: a truncated chunk's own bytes per block too (its blocks are as dense as the full set's): with the mean
    // instead its estimate fit the slot it overflows, and update rebuilt it there, truncated again
    let bpb: HashMap<String, f64> =
        man0.chunks.values().filter(|r| r.blocks >= 256 && r.used > 0 && (r.state == "built" || r.state == "truncated")).map(|r| (r.name.clone(), r.used as f64 / r.blocks as f64)).collect();
    // a measurement (x86sim aot measure: every chunk translated without a size limit) gives real sizes
    let measured: HashMap<String, (u64, u64)> = std::fs::read(p.aot.join("measure.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["chunks"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|c| Some((c["name"].as_str()?.to_string(), (c["hot_used"].as_u64()?, c["used"].as_u64()?))))
        .collect();
    let feats = cfg.device.as_deref().map(features::load).unwrap_or_default();
    let mut chunks: Vec<PlanChunk> = sources
        .into_iter()
        .map(|src| {
            let h = hot.in_ranges(&src.ranges);
            let (est_hot, est_full) = match measured.get(&src.name) {
                Some(&(hu, fu)) => (hu, fu.max(hu)),
                None => {
                    let eh = (h.len() as f64 * bpb.get(&src.name).copied().unwrap_or(mean_bpb)) as u64;
                    (eh, ((src.code_bytes as f64 * ratio) as u64).max(eh))
                }
            };
            PlanChunk {
                key: key::chunk_key(&src.name, &src.ident, src.addr),
                feature: features::feature_of_chunk(&src.name),
                placed_path: placed_paths.get(&src.name).cloned(),
                foreign: foreign.contains(&src.name),
                src,
                hot: h,
                est_hot,
                est_full,
                want: 0,
            }
        })
        .collect();
    // RAM 14: every hot block now sits in its chunk; the global copies (~13M blocks, ~250 MB) are not read again
    hot.blocks = Vec::new();
    hot.live = Vec::new();
    // scope
    let loaded: HashSet<String> = if cfg.scope == "loaded" { dependency_closure(&cache, &placed_deps) } else { HashSet::new() };
    if std::env::var_os("X86SIM_AOT_DEBUG").is_some() && cfg.scope == "hot" {
        for c in chunks.iter().filter(|c| c.hot.is_empty() && !whole_static(c)) {
            if let Some(r) = man0.chunks.get(&c.src.name).filter(|r| r.file.is_some() && r.slot_size > 0) {
                eprintln!("plan: built chunk with no training now (dropped): {} (state {}, {} blocks)", c.src.name, r.state, r.blocks);
            }
        }
    }
    chunks.retain(|c| match cfg.scope.as_str() {
        // Speed 31: app-tier chunks always (an app on the image never trains: it would translate its own code live)
        "hot" => !c.hot.is_empty() || whole_static(c),
        "all" => true,
        _ => !c.hot.is_empty() || c.src.kind != Kind::Cache || loaded.contains(&c.src.name),
    });
    if cfg.follow_features {
        chunks.retain(|c| c.feature.as_ref().is_none_or(|f| feats.enabled(f)));
    }
    if cfg.hot_split_pct > 0 && cfg.scope == "hot" {
        split_hot_cold(&mut chunks, cfg.hot_split_pct);
    }
    allocate(&mut chunks, cfg);
    if cfg.scope == "hot" && trim_to_slab(&mut chunks) {
        allocate(&mut chunks, cfg);
    }
    if cfg.hot_split_pct > 0 && cfg.scope == "hot" {
        // allocate() orders by hot blocks; keep every hot head before every cold tail (stable: hottest first within)
        chunks.sort_by_key(|c| c.src.name.ends_with(COLD_SUFFIX));
    }
    let build = key::build_id(&p.placement());
    // X86SIM_AOT_DEBUG_PLAN=<file>: append this plan's chunks (want > 0) with their hot counts, to compare two plans
    if let Some(f) = std::env::var_os("X86SIM_AOT_DEBUG_PLAN") {
        use std::io::Write;
        if let Ok(mut w) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
            let _ = writeln!(w, "== plan {} pid {} build {build:x}", now(), std::process::id());
            for c in chunks.iter().filter(|c| c.want > 0) {
                let _ = writeln!(w, "{}\t{}\t{}\t{:?}", c.src.name, c.hot.len(), c.want, c.src.kind);
            }
        }
    }
    Ok(Plan { image_name: key::image_name(&uuid, build), cache_uuid: uuid, build, chunks, hot, cfg: cfg.clone() })
}

/// Data dirs an app key ("Containers/...") can resolve under: this build's phone first, then every phone of the repo
/// (var/device-*/data), each once.
pub fn app_data_dirs(device: Option<&Path>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = device.map(|d| d.join("data")).into_iter().collect();
    let mut all: Vec<PathBuf> = std::fs::read_dir(repo_root().join("var"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("device"))
        .map(|e| e.path().join("data"))
        .filter(|d| d.is_dir())
        .collect();
    all.sort();
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    for d in all {
        if !v.iter().any(|x| canon(x) == canon(&d)) {
            v.push(d);
        }
    }
    v
}

pub const COLD_SUFFIX: &str = "#cold";

/// RAM 13: chunks translated whole from their static entries (function starts etc.) whatever the scope: the app tier
/// (Speed 31) and a system app's own executable (placed "Applications/<X>.app/<X>") that has no training yet (newly
/// placed): otherwise none of its code is in the image until training reaches it. Trained ones stay hot-only (Maps
/// whole: 136+ MB, mostly cold, vs 21 MB hot).
fn whole_static(c: &PlanChunk) -> bool {
    c.src.kind == Kind::App || (c.src.kind == Kind::Placed && c.hot.is_empty() && is_system_app_exe(&c.src.name))
}

fn is_system_app_exe(key: &str) -> bool {
    let f: Vec<&str> = key.split('/').collect();
    f.len() == 3 && f[0] == "Applications" && f[1].strip_suffix(".app") == Some(f[2])
}

/// RAM 2 (JIT): when the hot set does not fit the slab (less FULL_LIVE_ROOM_MB), keep the highest-ranked blocks over
/// all libraries (hot::rank: most programs first) and cut each library's hot list at that line, instead of leaving
/// whole libraries out at build time. The training set may keep growing (every boot adds .live blocks); what grows
/// is its tail of blocks one program ran, and that tail is what stays out. Returns whether anything was cut.
fn trim_to_slab(chunks: &mut Vec<PlanChunk>) -> bool {
    let room = (SLAB_MB - FULL_LIVE_ROOM_MB - 8) << 20;
    let total: u64 = chunks.iter().map(|c| c.want).sum();
    if std::env::var_os("X86SIM_AOT_DEBUG").is_some() {
        eprintln!("trim_to_slab: chunks want {} MB of {} MB ({} chunks)", total >> 20, room >> 20, chunks.len());
    }
    if total <= room {
        return false;
    }
    // fixed part: app chunks (translated whole) and each library slot's alignment / margin over its blocks' bytes
    let mut fixed = 0u64;
    // RAM 14: (rank, chunk) in 8 bytes, the bytes per block looked up per chunk, sorted in place: the (rank, chunk,
    // bytes) triples and the stable sort's buffer took ~470 MB at every boot's upkeep (13M hot blocks). Ties keep
    // chunk order, as the stable sort did.
    let mut cand: Vec<(u32, u32)> = vec![];
    let mut per = vec![0f64; chunks.len()];
    for (i, c) in chunks.iter().enumerate() {
        if whole_static(c) || c.hot.is_empty() {
            fixed += c.want;
            continue;
        }
        per[i] = c.est_hot as f64 / c.hot.len() as f64 * 9.0 / 8.0;
        fixed += c.want - c.est_hot - c.est_hot / 8;
        cand.extend(c.hot.iter().map(|h| (h.1, i as u32)));
    }
    cand.sort_unstable_by_key(|&(r, i)| (std::cmp::Reverse(r), i));
    let mut left = room.saturating_sub(fixed) as f64;
    let mut keep = vec![0usize; chunks.len()];
    let mut cut_rank = 0;
    for &(r, i) in &cand {
        let (i, b) = (i as usize, per[i as usize]);
        if left < b {
            cut_rank = r;
            break;
        }
        left -= b;
        keep[i] += 1;
    }
    let before: usize = chunks.iter().map(|c| c.hot.len()).sum();
    for (i, c) in chunks.iter_mut().enumerate() {
        if whole_static(c) || c.hot.is_empty() {
            continue;
        }
        let n = c.hot.len() as u64;
        // c.hot is hottest first (Hot::in_ranges)
        c.hot.truncate(keep[i]);
        c.hot.shrink_to_fit();
        c.est_hot = c.est_hot * keep[i] as u64 / n;
        c.est_full = c.est_full.max(c.est_hot);
    }
    chunks.retain(|c| !c.hot.is_empty() || whole_static(c));
    let after: usize = chunks.iter().map(|c| c.hot.len()).sum();
    eprintln!(
        "x86sim-aot: hot set wants {} MB, slab holds {} MB: kept {after} of {before} hot blocks (cut at {} programs{})",
        total >> 20,
        room >> 20,
        hot::exes(cut_rank),
        if hot::is_live(cut_rank) { ", live-translated" } else { "" }
    );
    true
}

/// Speed 32: see Config::hot_split_pct. The cut is one global profile-count threshold: a block is hot when its count
/// is among the top pct% of all trained blocks (ties stay hot).
fn split_hot_cold(chunks: &mut Vec<PlanChunk>, pct: u32) {
    let mut counts: Vec<u32> = chunks.iter().filter(|c| c.src.kind == Kind::Cache).flat_map(|c| c.hot.iter().map(|h| h.1)).collect();
    if counts.is_empty() {
        return;
    }
    counts.sort_unstable_by(|a, b| b.cmp(a));
    let k = ((counts.len() as u64 * pct.min(100) as u64) / 100).clamp(1, counts.len() as u64) as usize;
    // profile counts are coarse (in how many profiles a block was seen): when the cut falls on the lowest count, ties
    // there go cold instead of keeping everything hot
    let thr = if counts[k - 1] == *counts.last().unwrap() { counts[k - 1].saturating_add(1) } else { counts[k - 1] };
    let mut cold = vec![];
    for c in chunks.iter_mut().filter(|c| c.src.kind == Kind::Cache) {
        let (h, t): (Vec<_>, Vec<_>) = c.hot.iter().partition(|h| h.1 >= thr);
        if t.is_empty() {
            continue;
        }
        let n = c.hot.len().max(1) as u64;
        let mut cc = c.clone();
        cc.src.name = format!("{}{}", c.src.name, COLD_SUFFIX);
        cc.key = key::chunk_key(&cc.src.name, &cc.src.ident, cc.src.addr);
        cc.est_hot = c.est_hot * t.len() as u64 / n;
        cc.est_full = cc.est_hot;
        cc.hot = t;
        c.est_hot = c.est_hot * h.len() as u64 / n;
        c.est_full = c.est_full.max(c.est_hot);
        c.hot = h;
        cold.push(cc);
    }
    chunks.retain(|c| !c.hot.is_empty() || c.src.kind != Kind::Cache);
    chunks.extend(cold);
}

fn dependency_closure(cache: &Cache, roots: &[String]) -> HashSet<String> {
    let by_path: HashMap<&str, &crate::dyldcache::CacheImage> = cache.images.iter().map(|i| (i.path.as_str(), i)).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut work: Vec<String> = roots.to_vec();
    while let Some(n) = work.pop() {
        if !seen.insert(n.clone()) {
            continue;
        }
        if let Some(h) = by_path.get(n.as_str()).and_then(|i| cache.header(i)) {
            work.extend(h.dylibs.iter().filter(|d| !seen.contains(*d)).cloned());
        }
    }
    seen
}

/// Slot sizes for fresh builds: every chunk gets its hot part; the static rest is granted by hot density (hot blocks
/// per code byte: the most used libraries get full coverage first) until the budget is used up. Order = priority.
fn allocate(chunks: &mut [PlanChunk], cfg: &Config) {
    let budget = cfg.budget_mb << 20;
    let align = |v: u64| v.div_ceil(SLOT_ALIGN) * SLOT_ALIGN;
    let mut used = 0u64;
    for c in chunks.iter_mut() {
        c.want = if c.hot.is_empty() { 0 } else { align(c.est_hot + c.est_hot / 8 + (64 << 10)) };
        used += c.want;
    }
    // Speed 31 / v1.1.8: app-tier chunks get their whole static code (function starts etc.), whatever the scope,
    // right-sized (`6x` instead of `12x`, capped per-chunk at `APP_STATIC_CHUNK_CAP` and across all apps at
    // `APP_STATIC_TOTAL_CAP`) so installing a large 3rd-party `.app` + embedded frameworks warms smoothly
    // without evicting core OS shared-cache frameworks (`UIKitCore`, `WebCore`, `QuartzCore`, etc.).
    // Prioritize main app executables ahead of embedded `.framework`/`.dylib` binaries so embedded
    // libraries cannot exhaust `APP_STATIC_TOTAL_CAP` before the app's own executable.
    let mut app_static_indices: Vec<usize> = chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| whole_static(c) && c.src.kind == Kind::App)
        .map(|(i, _)| i)
        .collect();
    app_static_indices.sort_by(|&a, &b| {
        let is_embedded = |name: &str| name.contains(".framework/") || name.ends_with(".dylib");
        is_embedded(&chunks[a].src.name)
            .cmp(&is_embedded(&chunks[b].src.name))
            .then_with(|| chunks[a].src.name.cmp(&chunks[b].src.name))
    });
    let mut app_static_used = 0u64;
    for i in app_static_indices {
        let c = &mut chunks[i];
        let dense = c.src.code_bytes.saturating_mul(6);
        let raw_full = align((c.est_full * 9 / 8).max(dense) + (64 << 10));
        let capped = raw_full.min(APP_STATIC_CHUNK_CAP).max(c.want);
        let room = APP_STATIC_TOTAL_CAP.saturating_sub(app_static_used);
        let full = capped.min(c.want.saturating_add(room)).max(c.want);
        let delta = full.saturating_sub(c.want);
        app_static_used = app_static_used.saturating_add(delta);
        used += delta;
        c.want = full;
    }
    for c in chunks.iter_mut().filter(|c| whole_static(c) && c.src.kind != Kind::App) {
        // RAM 13: untrained system apps (Health, News) keep their static floor.
        let dense = c.src.code_bytes.saturating_mul(12);
        let full = align((c.est_full * 9 / 8).max(dense) + (64 << 10)).max(c.want);
        used += full - c.want;
        c.want = full;
    }
    if cfg.scope != "hot" {
        let mut order: Vec<usize> = (0..chunks.len()).collect();
        let density = |c: &PlanChunk| c.hot.len() as f64 / c.src.code_bytes.max(1) as f64;
        order.sort_by(|&a, &b| density(&chunks[b]).total_cmp(&density(&chunks[a])).then(chunks[a].src.name.cmp(&chunks[b].src.name)));
        for i in order {
            let c = &mut chunks[i];
            let extra = align((c.est_full.saturating_sub(c.est_hot)) * 9 / 8 + if c.want == 0 { 64 << 10 } else { 0 });
            let grant = extra.min(budget.saturating_sub(used));
            if grant >= SLOT_ALIGN * 2 || (grant == extra && grant > 0) {
                c.want += grant;
                used += grant;
            }
        }
    }
    // hot libraries first (contiguous hot code), then by name
    chunks.sort_by(|a, b| b.hot.len().cmp(&a.hot.len()).then(a.src.name.cmp(&b.src.name)));
}

impl Plan {
    pub fn status(&self, p: &Paths) -> Status {
        let m = p.load_manifest();
        let (codegen, codegen_source) = key::codegen_info();
        let mut st = Status {
            cache_uuid: self.cache_uuid.clone(),
            image: self.image_name.clone(),
            image_present: p.jc.join(&self.image_name).exists(),
            scope: self.cfg.scope.clone(),
            budget_mb: self.cfg.budget_mb,
            training_files: self.hot.files,
            hot_blocks: self.hot.total,
            codegen,
            codegen_source,
            translator_key_scheme: key::translator_facts().key_scheme,
            key_scheme: key::KEY_SCHEME,
            translator_mismatch: key::translator_mismatch(),
            translator_behind: key::translator_behind_source(),
            ..Default::default()
        };
        if let Some(code) = st.image_present.then(|| image_code_bytes(&p.jc.join(&self.image_name))).flatten() {
            st.image_mb = code >> 20;
            st.process_room_mb = process_room_mb(st.image_mb);
            st.room_low = st.process_room_mb < FULL_LIVE_ROOM_MB;
        }
        for c in &self.chunks {
            if c.want == 0 {
                st.dropped += 1;
                continue;
            }
            let (state, reasons) = chunk_state(p, &m, c);
            if c.foreign && state != "up-to-date" {
                // another phone's app: built by that phone's install / update, not by this one
                st.dropped += 1;
                continue;
            }
            match state.as_str() {
                "up-to-date" => st.up_to_date += 1,
                "stale" => st.stale += 1,
                "failed" => st.failed += 1,
                _ => st.missing += 1,
            }
            let rec = m.chunks.get(&c.src.name);
            st.chunks.push(ChunkStatus {
                name: c.src.name.clone(),
                kind: c.src.kind.clone(),
                state,
                reasons,
                hot_blocks: c.hot.len(),
                blocks: rec.map(|r| r.blocks).unwrap_or(0),
                bytes: rec.map(|r| r.bytes).unwrap_or(0),
                slot_mb: rec.map(|r| r.slot_size).unwrap_or(c.want) as f64 / 1048576.0,
                feature: c.feature.clone(),
            });
        }
        st.total = st.chunks.len();
        st.image_chunks = m.image.as_ref().filter(|i| st.image_present && i.file == self.image_name).map(|i| i.chunks).unwrap_or(0);
        // chunks with real training (32+ hot blocks, as chunk_state counts an empty build a fault) are expected in the
        // image, except those an up-to-date build left out on purpose (evicted past the room limit, empty); the rest
        // are rightly empty and have no file
        let trained = st.chunks.iter().filter(|c| c.hot_blocks >= 32).filter(|c| !(c.state == "up-to-date" && m.chunks.get(&c.name).is_some_and(|r| r.file.is_none()))).count();
        if st.image_present && image_coverage_low(st.image_chunks, trained) {
            st.coverage_low = Some(format!(
                "the image holds {} chunks of the {} with training: phones translate the rest live (slower); x86sim aot update builds them{}",
                st.image_chunks,
                trained,
                if st.failed > 0 { format!(" ({} recorded as failed: update --force retries them)", st.failed) } else { String::new() }
            ));
        }
        // AOT cache 1: and no chunk was built after the image (an update that failed after building some chunks left
        // the image without them while the count still matched: "up to date", so they never reached it)
        let recs = self.built_records(&m);
        // and only if the installed translator keys images as this program names them: a translator from before the host
        // CPU features went into the key (a663a2dd) never found the image every app install re-keyed, while this said
        // "current" (2026-12-01: no process of any phone booted from main mapped an image)
        st.image_current = st.image_present
            && st.translator_mismatch.is_none()
            && st.stale == 0
            && st.missing == 0
            && m.image.as_ref().is_some_and(|i| i.file == self.image_name && i.chunks == recs.len() && recs.iter().all(|r| r.built_at <= i.built_at));
        st
    }

    fn built_records<'a>(&self, m: &'a Manifest) -> Vec<&'a ChunkRec> {
        self.chunks.iter().filter(|c| c.want > 0).filter_map(|c| m.chunks.get(&c.src.name).filter(|r| r.key == c.key && r.file.is_some())).collect()
    }
}

fn chunk_state(p: &Paths, m: &Manifest, c: &PlanChunk) -> (String, Vec<String>) {
    let Some(r) = m.chunks.get(&c.src.name) else { return ("missing".into(), vec![]) };
    if r.key == c.key {
        if let Some(f) = r.file.as_ref() {
            let chunk_path = p.chunks().join(f);
            if !chunk_path.exists() {
                return ("missing".into(), vec!["chunk file deleted".into()]);
            }
            if !ChunkFile::is_intact(&chunk_path) {
                return ("stale".into(), vec!["chunk file truncated or incompatible header".into()]);
            }
        }
        // RAM 14: a chunk with training that came out empty is a builder fault, not "nothing to persist": builders with
        // the cold-code interpreter on (2026-11-25 to 11-26) left every runtime's image with libsystem alone
        // 2026-11-29: a chunk whose builder fails on every try (two XCTestDemo .dSYM files on tvOS) was rebuilt twice
        // by every update and left out each time: an update that never finished cleanly. Recorded once, it stays out
        // under this key with its error; a new key (file, slot or translator changed) or --force retries it
        if r.state == "failed" {
            let why = r.error.as_deref().unwrap_or("builder error");
            // recorded by an older update for a reason of the host, not of the chunk (a home on a FUSE mount where
            // Darling could not bind its sockets left 1233 chunks "failed" and the image a fifth of its size): retried
            if host_error(why) {
                return ("stale".into(), vec![format!("failed for a host reason, retried: {why}")]);
            }
            return ("failed".into(), vec![format!("build failed: {why}"), format!("retry: x86sim aot update --only '{}' --force", c.src.name)]);
        }
        if r.state == "conflict" {
            return ("stale".into(), vec!["left out of the image: its constant pool clashed with another chunk's".into()]);
        }
        if r.state == "empty" && r.blocks == 0 && c.hot.len() >= 32 {
            return ("stale".into(), vec![format!("built empty although {} blocks are trained", c.hot.len())]);
        }
        if c.src.kind == Kind::App && r.state == "truncated" && r.slot_size < c.want {
            return ("stale".into(), vec!["slot too small (app code is translated whole)".into()]);
        }
        // Speed 31: blocks processes on the image had to translate themselves (.live files) that this chunk lacks:
        // rebuild it into its slot (they rank first, see hot::LIVE_RANK). Other training growth does not make a
        // chunk stale (that would grow the image past what each process needs free for its own code).
        let live: Vec<u64> = c.hot.iter().filter(|h| hot::is_live(h.1)).map(|h| h.0).collect();
        if live.len() as u64 >= r.live_seen + 32 {
            if let Some(f) = r.file.as_ref() {
                let have: HashSet<u64> = hot::read_descs(&p.chunks().join(f)).unwrap_or_default().into_iter().collect();
                let miss = live.iter().filter(|d| !have.contains(d)).count();
                if miss >= 32 {
                    return ("stale".into(), vec![format!("{miss} live-translated blocks not in the chunk")]);
                }
            }
        }
        return ("up-to-date".into(), vec![]);
    }
    let mut why = vec![];
    if r.ident != c.src.ident {
        why.push(match c.src.kind {
            Kind::Cache => "runtime update (library changed)".to_string(),
            Kind::Placed => "runtime update (file changed)".to_string(),
            Kind::App => "app changed".to_string(),
        });
    }
    if r.addr != c.src.addr {
        why.push("load address moved (placement / cache layout)".into());
    }
    if r.codegen != key::codegen() {
        why.push(format!("translator update (codegen {:#x} -> {:#x})", r.codegen, key::codegen()));
    }
    if why.is_empty() {
        // the rest of the key (key::chunk_key) is the translator's: its code-shaping flags and the host CPU features
        // (a663a2dd made them part of every key: every chunk built before went stale at once, and boot's auto-update,
        // which looked for a codegen change only, left each phone without an image: every process translated all of
        // its code itself)
        why.push("translator update (code flags or host CPU features)".into());
    }
    ("stale".into(), why)
}

// ---------------------------------------------------------------------------------------------------------------
// Building

/// An AOT build's progress (`x86sim aot update --json`: one a line; also <cache>/progress.json)
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Progress {
    #[serde(default)]
    pub schema: crate::json::Schema<1>,
    /// "idle" | "planning" | "building" | "assembling" | "done" | "cancelled" | "error"
    pub state: String,
    pub message: String,
    pub current: Vec<String>,
    pub chunks_done: usize,
    pub chunks_total: usize,
    pub chunks_skipped: usize,
    pub blocks: u64,
    pub mb_written: f64,
    pub elapsed_ms: u64,
    pub eta_ms: Option<u64>,
    pub workers: usize,
    pub pid: u32,
    pub updated: u64,
    /// AOT cache 1: chunks whose builder failed (left out of this image; the next update retries them)
    #[serde(default)]
    pub failed: Vec<String>,
    /// chunks left out of this image because their constant pool clashed with another chunk's (rebuilt next)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_clash: Vec<String>,
    /// the error a builder reported for a failed chunk
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub failed_why: BTreeMap<String, String>,
    /// of `failed`, the chunks a builder was working on when it stopped (the others were never reached)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_reached: Vec<String>,
}

pub struct BuildOpts {
    pub workers: usize,
    /// relayout every chunk (fresh slots, fresh constant pool)
    pub full: bool,
    /// measurement: every chunk at slot 0 with the whole slab, written to aot/measure (no image)
    pub measure: bool,
    pub cancel: Arc<AtomicBool>,
    pub only: Option<Vec<String>>,
    /// Speed 32: rebuild the --only chunks even when up to date (a translator change that only affects some
    /// libraries' code, e.g. a MemoryReadCode substitution at an entry point)
    pub force: bool,
    /// AOT cache 1: build nothing, assemble the image for the current placement from the chunks that are up to date
    /// (seconds: brings back an image after its key changed without one, e.g. a placement edit)
    pub assemble_only: bool,
}

impl Default for BuildOpts {
    fn default() -> Self {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        BuildOpts { workers: (n / 2).max(1), full: false, measure: false, cancel: Arc::new(AtomicBool::new(false)), only: None, force: false, assemble_only: false }
    }
}

struct Job {
    chunks: Vec<(String, u64, u64)>, // name, slot_off, slot_size
}

fn write_entries(path: &Path, c: &PlanChunk, statics: &[u64]) -> Result<()> {
    let mut b: Vec<u8> = Vec::with_capacity(8 * (4 + c.src.ranges.len() * 2 + c.hot.len() + statics.len()));
    let mut put = |v: u64| b.extend_from_slice(&v.to_le_bytes());
    put(c.src.ranges.len() as u64);
    for &(lo, hi) in &c.src.ranges {
        put(lo);
        put(hi);
    }
    put(c.hot.len() as u64);
    for &(d, _) in &c.hot {
        put(d);
    }
    put(statics.len() as u64);
    for &s in statics {
        put(s);
    }
    std::fs::write(path, b)?;
    Ok(())
}

/// Build what is stale or missing (all with opts.full), then assemble the image. Progress goes to aot/progress.json
/// (and to `on_progress`). An update whose kept chunks have filled the shared constant pool is redone as a full build
/// (a fresh pool): every update adds constants, so a long-lived image eventually fills it, and the launcher's
/// automatic update then failed for good ("the constant pool is nearly full: run a full rebuild").
pub fn build(p: &Paths, cfg: &Config, opts: &BuildOpts, on_progress: &mut dyn FnMut(&Progress)) -> Result<Progress> {
    // an image the installed translator can't look up is no use to any phone: say why instead of building it
    if let Some(why) = key::translator_mismatch() {
        bail!("{why}");
    }
    let _lock = Lock::acquire(&jc_lock_path(p), "the AOT cache")?;
    let r = build_locked(p, cfg, opts, on_progress)?;
    // AOT cache 1: every finished update collects what no image, placement or phone uses any more (appcache.rs)
    if r.state == "done" && !opts.measure && !p.is_staged() {
        if let Err(e) = crate::appcache::collect(p, cfg, true) {
            eprintln!("x86sim-aot: cache cleanup: {e:#}");
        }
    }
    Ok(r)
}

/// `build` for a caller that holds the cache dir's lock (jc_lock_path). AOT cache 1: chunks whose builder failed are
/// retried once; if they fail again the image is assembled from every chunk that is up to date, so only the failed
/// chunks are skipped (translated live until a later update builds them) and a failed app chunk never costs the system
/// tier its image (2026-11-14: a failed install left every iOS 27.2 phone translating everything live for 1.5 h).
pub fn build_locked(p: &Paths, cfg: &Config, opts: &BuildOpts, on_progress: &mut dyn FnMut(&Progress)) -> Result<Progress> {
    let r = build_failed_once(p, cfg, opts, on_progress)?;
    // chunks the assembly left out (constant pool clash, see assemble) are stale now: one more build rebuilds them
    // (their new constants go above every chunk the image can hold) and assembles them back in
    if r.state == "done" && !r.pool_clash.is_empty() && !opts.measure {
        eprintln!("x86sim-aot: rebuilding {} chunk(s) the image left out ({})", r.pool_clash.len(), short_list(&r.pool_clash));
        let again = BuildOpts { workers: opts.workers, cancel: opts.cancel.clone(), only: Some(r.pool_clash.clone()), ..Default::default() };
        return build_failed_once(p, cfg, &again, on_progress);
    }
    Ok(r)
}

fn build_failed_once(p: &Paths, cfg: &Config, opts: &BuildOpts, on_progress: &mut dyn FnMut(&Progress)) -> Result<Progress> {
    let mut r = build_pool(p, cfg, opts, on_progress)?;
    if opts.measure || opts.assemble_only || r.state != "error" {
        return Ok(r);
    }
    if !r.failed.is_empty() {
        eprintln!("x86sim-aot: {} chunk(s) failed ({}): retrying once", r.failed.len(), short_list(&r.failed));
        r = build_pool(p, cfg, opts, on_progress)?;
        if r.state != "error" {
            return Ok(r);
        }
    }
    let failed = r.failed.clone();
    if failed.is_empty() {
        // nothing was built (no builder ran): what there is stays
        return Ok(r);
    }
    // not one chunk finished: the builders cannot run at all (issue #10: Darling could not start, every builder log
    // said why), so assembling from the previous chunks would only hide it behind a "done" and remove those logs
    if r.chunks_done == 0 {
        bail!("{} (no chunk finished in either try: the builders could not run; their logs are kept there)", r.message);
    }
    let pl = plan(p, cfg)?;
    let name = pl.image_name.clone();
    // the chunks that did finish are recorded; a chunk whose rebuild failed keeps its previous build when its key
    // did not change (feedback rebuilds), else it is left out: only the failed ones are skipped
    eprintln!("x86sim-aot: {} chunk(s) failed twice ({}): assembling {name} without them", failed.len(), short_list(&failed));
    // only a chunk a builder was on when it failed is recorded as failing: the rest were never tried. Builders that
    // all stop at once (their Darling container went away: another phone's boot or stop, "Error connecting to
    // shellspawn") left every unreached chunk "failed" under its key (1302 of 1715 on 2026-11-30), so later updates skipped them
    // and the phone ran without most of its image until each was retried with --force
    let reached: Vec<String> = failed.iter().filter(|n| r.failed_reached.contains(n)).cloned().collect();
    if reached.len() < failed.len() {
        eprintln!("x86sim-aot: {} of them were never started (their builder stopped first): left stale, the next update builds them", failed.len() - reached.len());
    }
    // A failure that says the host is at fault (sockets, disk, a Darling container that went away), or one that hit
    // many chunks at once, is not the chunks': recorded as failed they were skipped by every later update, and boot's
    // upkeep assembled an image of 337 of 1720 chunks that ran phones at half speed until `update --force`. Those stay
    // stale (the next update retries them); only an isolated chunk failure is recorded.
    let (host, own) = split_host_failures(&reached, &r.failed_why, r.chunks_done);
    if !host.is_empty() {
        eprintln!("x86sim-aot: {} chunk(s) failed for a reason of the host, not of the chunk ({}): left stale, the next update retries them", host.len(), host_reason(&host, &r.failed_why));
    }
    record_failed(p, &pl, &own, &r.failed_why)?;
    // and a much smaller image does not replace a good one: phones keep the previous image (its chunks still match
    // their libraries unless they changed) until an update builds the rest
    let man = p.load_manifest();
    let new_chunks = pl.built_records(&man).len();
    if let Some(old) = man.image.as_ref().filter(|i| i.file == name && p.jc.join(&i.file).exists()) {
        if !opts.force && shrinks_too_much(old.chunks, new_chunks) {
            let mut r = r;
            r.message = format!(
                "kept the image of {} chunks: this update would leave {} ({} failed: {}); run the update again (x86sim aot update), or --force to build it anyway",
                old.chunks,
                new_chunks,
                failed.len(),
                host_reason(&failed, &r.failed_why)
            );
            eprintln!("x86sim-aot: {}", r.message);
            r.failed = failed;
            let _ = write_json(&p.progress(), &r);
            return Ok(r);
        }
    }
    let a = BuildOpts { workers: opts.workers, cancel: opts.cancel.clone(), assemble_only: true, ..Default::default() };
    let mut r2 = build_once(p, cfg, &a, on_progress)?;
    if r2.state == "done" {
        r2.message = format!("{} ({} chunk(s) failed, left out and translated live until they change: {})", r2.message, failed.len(), short_list(&failed));
        r2.failed = failed;
        let _ = write_json(&p.progress(), &r2);
    }
    Ok(r2)
}

/// Chunks that failed twice in one update get a "failed" record under their current key (unless a previous build with
/// that key is kept): later updates skip them, with the error in `status`, instead of failing on them every run.
fn record_failed(p: &Paths, pl: &Plan, failed: &[String], why: &BTreeMap<String, String>) -> Result<()> {
    let mut man = p.load_manifest();
    for name in failed {
        let Some(c) = pl.chunks.iter().find(|c| &c.src.name == name) else { continue };
        if man.chunks.get(name).is_some_and(|r| r.key == c.key && r.file.is_some()) {
            continue;
        }
        let error = why.get(name).cloned().unwrap_or_else(|| "its builder stopped before finishing it".into());
        eprintln!("x86sim-aot: {name}: build failed twice ({error}): left out until it changes (retry: update --only '{name}' --force)");
        man.chunks.insert(name.clone(), ChunkRec { error: Some(error), ..ChunkRec::unbuilt(c, "failed") });
    }
    write_json(&p.manifest(), &man)
}

/// Error text that names the host, not the chunk: the builder could not reach Darling, its sockets or the disk.
pub fn host_error(why: &str) -> bool {
    const HOST: &[&str] = &[
        "cross-device link",
        "error connecting",
        "shellspawn",
        "no space left",
        "too many open files",
        "failed to create socket",
        "connection refused",
        "connection reset",
        "read-only file system",
        "disk quota",
        "cannot allocate memory",
        "out of memory",
        "transport endpoint",
        "darlingserver",
        "address already in use",
    ];
    let w = why.to_ascii_lowercase();
    HOST.iter().any(|h| w.contains(h))
}

/// Of the chunks a builder failed on: those whose failure the host caused, and the rest (the chunks' own). Past a few
/// failures, a failure that hit a quarter of what was tried or more is the host's too, whatever it says.
fn split_host_failures(reached: &[String], why: &BTreeMap<String, String>, done: usize) -> (Vec<String>, Vec<String>) {
    let mass = reached.len() > 8 && reached.len() * 4 >= reached.len() + done;
    reached.iter().cloned().partition(|n| mass || why.get(n).is_some_and(|w| host_error(w)))
}

/// The most common reason among `names` (for a one-line message)
fn host_reason(names: &[String], why: &BTreeMap<String, String>) -> String {
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for n in names {
        *count.entry(why.get(n).map(String::as_str).unwrap_or("its builder stopped")).or_default() += 1;
    }
    count.into_iter().max_by_key(|(_, c)| *c).map(|(w, _)| w.chars().take(160).collect()).unwrap_or_default()
}

/// An image of `new` chunks would replace one of `old`: too small to be an improvement (under three quarters)
fn shrinks_too_much(old: usize, new: usize) -> bool {
    old >= 8 && new * 4 < old * 3
}

/// The image on disk holds far fewer chunks than the plan wants (under 60%): phones translate the rest live
pub fn image_coverage_low(image_chunks: usize, total: usize) -> bool {
    total >= 8 && image_chunks * 5 < total * 3
}

fn short_list(v: &[String]) -> String {
    let mut s = v.iter().take(4).map(|n| n.rsplit('/').next().unwrap_or(n)).collect::<Vec<_>>().join(", ");
    if v.len() > 4 {
        s += &format!(" and {} more", v.len() - 4);
    }
    s
}

fn build_pool(p: &Paths, cfg: &Config, opts: &BuildOpts, on_progress: &mut dyn FnMut(&Progress)) -> Result<Progress> {
    match build_once(p, cfg, opts, on_progress) {
        Err(e) if !opts.full && !opts.measure && !opts.assemble_only && e.to_string().contains(POOL_FULL) => {
            eprintln!("x86sim-aot: {POOL_FULL}: rebuilding everything");
            let full = BuildOpts { workers: opts.workers, full: true, cancel: opts.cancel.clone(), ..Default::default() };
            build_once(p, cfg, &full, on_progress)
        }
        r => r,
    }
}

/// AOT cache 1: one writer per cache dir. Every change of the placement table, the chunks, the manifest or the image
/// (builds, app installs / uninstalls, cleanup) holds this lock; readers (status, phones) need none: each of those
/// files is replaced by a rename.
pub fn jc_lock_path(p: &Paths) -> PathBuf {
    p.jc.join("aot").join("lock")
}

fn prefix_lock_path(cfg: &Config) -> PathBuf {
    PathBuf::from(format!("{}.aot-lock", cfg.test_prefix.display()))
}

/// An exclusive flock on a lock file, released on drop (the descriptor is close-on-exec: builders don't inherit it).
pub struct Lock {
    _file: std::fs::File,
}

impl Lock {
    fn open(path: &Path) -> Result<std::fs::File> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).with_context(|| format!("opening {}", path.display()))
    }
    pub fn acquire(path: &Path, what: &str) -> Result<Lock> {
        use std::os::fd::AsRawFd;
        let f = Self::open(path)?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            eprintln!("x86sim-aot: waiting for {what} (another build or install holds {})", path.display());
            while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    bail!("locking {}: {}", path.display(), std::io::Error::last_os_error());
                }
            }
        }
        Ok(Lock { _file: f })
    }
    pub fn try_acquire(path: &Path) -> Result<Option<Lock>> {
        use std::os::fd::AsRawFd;
        let f = Self::open(path)?;
        Ok((unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(Lock { _file: f }))
    }
}

/// Deletes the images of other keys (and every derived file of theirs: .map / .idx / .prelude / .lock): once the
/// placement table names `keep`, no process looks for them again. Processes that have one mapped keep their mapping.
pub fn drop_other_images(p: &Paths, keep: &str) {
    let Ok(rd) = std::fs::read_dir(&p.jc) else { return };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with(keep) || n.contains(".tmp.") || n.ends_with(".lock") || n.len() <= 40 || n.as_bytes()[32] != b'-' {
            continue;
        }
        if n.ends_with(".aot") || n.contains(".aot.") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

const POOL_FULL: &str = "the constant pool is nearly full";

fn build_once(p: &Paths, cfg: &Config, opts: &BuildOpts, on_progress: &mut dyn FnMut(&Progress)) -> Result<Progress> {
    let t0 = Instant::now();
    let mut prog = Progress { state: "planning".into(), pid: std::process::id(), workers: opts.workers, ..Default::default() };
    let publish = |prog: &mut Progress, on: &mut dyn FnMut(&Progress)| {
        prog.elapsed_ms = t0.elapsed().as_millis() as u64;
        prog.updated = now();
        let _ = write_json(&p.progress(), prog);
        on(prog);
    };
    publish(&mut prog, on_progress);
    let plan = plan(p, cfg)?;
    let cache = Cache::open(&cfg.runtime_root)?;
    let mut man = p.load_manifest();
    if man.cache_uuid != plan.cache_uuid || opts.full {
        // a new runtime keeps chunks whose library is unchanged (same key); slots stay as they are
        man.cache_uuid = plan.cache_uuid.clone();
    }
    if opts.full && !opts.measure {
        man.chunks.clear();
    }
    let mut todo: Vec<&PlanChunk> = plan
        .chunks
        .iter()
        .filter(|c| c.want > 0 || opts.measure)
        .filter(|c| opts.only.as_ref().is_none_or(|o| o.iter().any(|n| c.src.name.contains(n.as_str()))))
        .filter(|c| opts.measure || (opts.force && opts.only.is_some()) || !matches!(chunk_state(p, &man, c).0.as_str(), "up-to-date" | "failed"))
        .filter(|c| !c.foreign && !opts.assemble_only)
        .collect();
    prog.chunks_total = todo.len();
    if todo.is_empty() && !opts.measure && plan.status(p).image_current {
        prog.state = "done".into();
        prog.chunks_skipped = plan.chunks.iter().filter(|c| c.want > 0).count();
        prog.message = format!("image {} is up to date ({} chunks unchanged)", plan.image_name, prog.chunks_skipped);
        publish(&mut prog, on_progress);
        return Ok(prog);
    }
    prog.chunks_skipped = plan.chunks.iter().filter(|c| c.want > 0).count().saturating_sub(todo.len());
    prog.state = "building".into();
    prog.message = format!("{} of {} chunks need rebuilding", todo.len(), todo.len() + prog.chunks_skipped);
    publish(&mut prog, on_progress);

    let slab = SLAB_MB << 20;
    let out_dir = if opts.measure { p.aot.join("measure") } else { p.chunks() };
    std::fs::create_dir_all(&out_dir)?;
    let work = p.aot.join("work");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;

    // slots: keep assigned ones (incremental). Speed 33: a chunk whose key did not change (only training feedback,
    // e.g. .live blocks) is rebuilt in its own slot even when it was truncated (hottest first, so the slot drops the
    // coldest blocks) instead of being re-slotted at the end: feedback rebuilds no longer grow the slab. New chunks
    // go into the first free gap (slots of dropped / re-keyed chunks), then after the last slot; when the slab is
    // full the coldest library chunks (fewest profile hits per slot byte) are evicted: their record stays (same
    // key, no file: up to date, not in the image; their processes translate that library live).
    let reslot = |c: &PlanChunk, r: Option<&ChunkRec>| -> bool {
        match r {
            Some(r) if r.slot_size >= c.want && r.slot_size > 0 => false,
            Some(r) if r.slot_size > 0 && r.state != "truncated" && c.src.kind != Kind::App && c.est_hot + c.est_hot / 8 <= r.slot_size => false,
            // Perf 22: a truncated library chunk rebuilt for feedback (.live blocks it lacks) moves to a slot its
            // hot set fits: in its own slot the rebuild dropped them again (the slot was sized for the first build's
            // training), so its processes translated the same blocks live on every start (Settings: 3.4K blocks a
            // launch + first page in chunks truncated this way; 410K blocks over the image).
            // (truncated: its slot held fewer blocks than the hot set has now, whatever the size estimate says)
            Some(r) if r.slot_size > 0 && r.key == c.key && c.src.kind != Kind::App => (r.state == "truncated" && c.hot.len() as u64 > r.blocks) || c.est_hot + c.est_hot / 8 > r.slot_size,
            // Speed 35: the same library at the same address (only the translator / code-shaping flags changed, e.g. a
            // codegen bump) is rebuilt in its own slot too: a codegen bump keeps the image's layout and coverage
            Some(r) if r.slot_size > 0 && r.ident == c.src.ident && r.addr == c.src.addr && c.src.kind != Kind::App => false,
            _ => true,
        }
    };
    let mut slots: HashMap<String, (u64, u64)> = HashMap::new();
    let mut evicted: Vec<String> = vec![];
    let limit = slab - (8 << 20);
    // Speed 35: a full build whose training set outgrew the slab (every chunk is in todo, so nothing could be
    // evicted) leaves out the coldest library chunks (profile hits per slot byte) until the rest fits; they are
    // recorded as evicted (same key, no file), so a later update re-admits them when space frees. It leaves
    // FULL_LIVE_ROOM_MB of the slab free: the per-process code cache is min(image + 384, SLAB_MB) MB, and a slab packed
    // to 1336 MB left 8 MB for live translation (SpringBoard aborted "shared code cache full" in a loop).
    if opts.full && !opts.measure {
        let total: u64 = todo.iter().map(|c| c.want).sum();
        let limit = slab - (FULL_LIVE_ROOM_MB << 20);
        if total > limit {
            let heat_of = |c: &PlanChunk| c.hot.iter().map(|h| h.1 as u64).sum::<u64>() as f64 / c.want.max(1) as f64;
            let mut libs: Vec<usize> = (0..todo.len()).filter(|&i| todo[i].src.kind != Kind::App).collect();
            libs.sort_by(|&a, &b| heat_of(todo[a]).total_cmp(&heat_of(todo[b])));
            let mut over = total - limit;
            let mut drop: HashSet<usize> = HashSet::new();
            for i in libs {
                if over == 0 {
                    break;
                }
                over = over.saturating_sub(todo[i].want);
                drop.insert(i);
            }
            for &i in &drop {
                man.chunks.insert(todo[i].src.name.clone(), ChunkRec::unbuilt(todo[i], "evicted"));
            }
            eprintln!("x86sim-aot: full build wants {} MB, slab holds {} MB: left out {} coldest library chunks", total >> 20, limit >> 20, drop.len());
            todo = todo.into_iter().enumerate().filter(|(i, _)| !drop.contains(i)).map(|(_, c)| c).collect();
            prog.chunks_total = todo.len();
            write_json(&p.manifest(), &man)?;
        }
    }
    if opts.measure {
        for c in &todo {
            slots.insert(c.src.name.clone(), (0, limit));
        }
    } else {
        let live_names: HashMap<&str, &PlanChunk> = plan.chunks.iter().filter(|c| c.want > 0).map(|c| (c.src.name.as_str(), c)).collect();
        let todo_names: HashSet<&str> = todo.iter().map(|c| c.src.name.as_str()).collect();
        // occupied: slots of chunks in this plan that stay (or are rebuilt in place)
        let mut occ: Vec<(u64, u64, String)> = vec![];
        for (n, r) in &man.chunks {
            if r.slot_size == 0 || !live_names.contains_key(n.as_str()) {
                continue;
            }
            let c = live_names[n.as_str()];
            if todo_names.contains(n.as_str()) {
                if !reslot(c, Some(r)) {
                    slots.insert(n.clone(), (r.slot_off, r.slot_size));
                    occ.push((r.slot_off, r.slot_size, n.clone()));
                }
            } else if r.key == c.key && r.file.is_some() {
                occ.push((r.slot_off, r.slot_size, n.clone()));
            }
        }
        // Slots that overlap (a chunk that left the image kept its record and slot, another chunk was later placed
        // there, then the first came back unchanged: assembly failed "slot overlaps the previous chunk" on every
        // update): keep the first by address; a later one being rebuilt gets a new slot, one that is not is evicted
        // (its record stays with no file: re-admitted into free space by a later update).
        occ.sort_by_key(|o| o.0);
        let mut end = 0u64;
        let mut clash: Vec<String> = vec![];
        occ.retain(|o| {
            if o.0 < end {
                clash.push(o.2.clone());
                return false;
            }
            end = o.0 + o.1;
            true
        });
        for n in &clash {
            if slots.remove(n).is_none() {
                evict_rec(&mut man, n);
            }
        }
        if !clash.is_empty() {
            eprintln!("x86sim-aot: {} chunks had overlapping slots: moved", clash.len());
        }
        // Precompute each chunk's summed hot weight once so eviction scans are O(log N) per anchor
        // instead of re-summing millions of hot descriptors on every candidate window.
        let raw_heat: HashMap<&str, u64> = live_names
            .iter()
            .map(|(&n, c)| (n, c.hot.iter().map(|h| h.1 as u64).sum::<u64>()))
            .collect();
        let heat = |n: &str, size: u64| -> f64 {
            let h = raw_heat.get(n).copied().unwrap_or(0);
            h as f64 / size.max(1) as f64
        };
        // 2026-11-28: a new slot never ends past FULL_LIVE_ROOM_MB below the slab end, as a full build and re-admitted
        // chunks (was the slab end - 8 MB: updates grew images to 1.7-1.9 GB, leaving each process 100-260 MB for its
        // own code; busy apps then aborted "shared code cache full"). Chunks rebuilt in their slot keep it.
        let place_limit = slab - (FULL_LIVE_ROOM_MB << 20);
        let fit = |occ: &mut Vec<(u64, u64, String)>, size: u64| -> Option<u64> {
            occ.sort_by_key(|o| o.0);
            let mut at = 0u64;
            for o in occ.iter() {
                if o.0 >= at + size {
                    return Some(at);
                }
                at = at.max(o.0 + o.1);
            }
            (at + size <= place_limit).then_some(at)
        };
        let mut need: Vec<&&PlanChunk> = todo.iter().filter(|c| !slots.contains_key(&c.src.name)).collect();
        need.sort_by_key(|c| std::cmp::Reverse(c.want));
        // v1.1.8: contiguous-window minimum-heat eviction replaces global-coldest single-victim eviction.
        // Previously, fitting a large chunk into a fragmented slab evicted hundreds of unrelated scattered
        // chunks (`MobileSafari`, `Photos`, `PosterBoard`, +450 chunks) one by one until holes happened to
        // coalesce. Now we scan candidate contiguous windows `[cand, cand + size)` anchored at `0` and chunk
        // ends, preferring non-`Kind::Cache` (tier-protected) victims first, and evict ONLY the minimal-heat
        // contiguous subset overlapping the winning window.
        let mut lazy: Vec<String> = vec![];
        for c in need {
            let size = c.want;
            if size > place_limit {
                if c.src.kind != Kind::App {
                    lazy.push(c.src.name.clone());
                    continue;
                }
                bail!("app chunk {} ({} MB) exceeds slab placement limit ({} MB)", c.src.name, size >> 20, place_limit >> 20);
            }
            if let Some(at) = fit(&mut occ, size) {
                slots.insert(c.src.name.clone(), (at, size));
                occ.push((at, size, c.src.name.clone()));
                continue;
            }
            let mine = heat(&c.src.name, size);
            let is_app = c.src.kind == Kind::App;
            let max_avg = (!is_app).then_some(mine);
            // Pass 1: protect hot OS shared-cache (`Kind::Cache`) and `Kind::App` chunks when admitting an app chunk.
            // Pass 1.5: under multi-app load, evict older/non-todo `Kind::App` chunks BEFORE evicting hot OS `Kind::Cache` frameworks.
            // Pass 2: final fallback allowing hot `Kind::Cache` frameworks (never evicting `todo_names`).
            let chosen = if is_app {
                find_min_heat_contiguous_window(
                    &occ,
                    size,
                    place_limit,
                    |name| {
                        !todo_names.contains(name)
                            && live_names.get(name).is_some_and(|lc| {
                                lc.src.kind != Kind::App
                                    && !(lc.src.kind == Kind::Cache && !lc.hot.is_empty())
                            })
                    },
                    |name, sz| heat(name, sz),
                    None,
                )
                .or_else(|| {
                    find_min_heat_contiguous_window(
                        &occ,
                        size,
                        place_limit,
                        |name| {
                            !todo_names.contains(name)
                                && live_names.get(name).is_some_and(|lc| {
                                    !(lc.src.kind == Kind::Cache && !lc.hot.is_empty())
                                })
                        },
                        |name, sz| heat(name, sz),
                        None,
                    )
                })
                .or_else(|| {
                    find_min_heat_contiguous_window(
                        &occ,
                        size,
                        place_limit,
                        |name| !todo_names.contains(name),
                        |name, sz| heat(name, sz),
                        None,
                    )
                })
            } else {
                find_min_heat_contiguous_window(
                    &occ,
                    size,
                    place_limit,
                    |name| {
                        !todo_names.contains(name)
                            && live_names.get(name).is_some_and(|lc| lc.src.kind != Kind::App)
                    },
                    |name, sz| heat(name, sz),
                    max_avg,
                )
            };
            let Some((at, mut victim_indices)) = chosen else {
                if !is_app {
                    lazy.push(c.src.name.clone());
                    continue;
                }
                bail!(
                    "the slab is full ({} MB used) and nothing is left to evict: run a full rebuild (x86sim aot build --full)",
                    place_limit >> 20
                );
            };
            // Remove highest index first so indices stay valid.
            victim_indices.sort_unstable_by(|a, b| b.cmp(a));
            for idx in victim_indices {
                let (_, _, n) = occ.remove(idx);
                evicted.push(n);
            }
            slots.insert(c.src.name.clone(), (at, size));
            occ.push((at, size, c.src.name.clone()));
        }
        if !lazy.is_empty() {
            eprintln!("x86sim-aot: slab full, {} library chunks stay lazy (colder than every chunk in the image): {}", lazy.len(), lazy.iter().take(8).cloned().collect::<Vec<_>>().join(", "));
            todo.retain(|c| !lazy.contains(&c.src.name));
            prog.chunks_total = todo.len();
        }
        // Speed 34: chunks evicted by an earlier update come back when space has freed (dropped / pruned /
        // re-keyed chunks left gaps): hottest per byte first, only into free space (never evicting for them), not
        // during an --only (app install) update.
        // Speed 35: not after a full build's trim, and never past FULL_LIVE_ROOM_MB below the slab end (re-admitted
        // chunks filled a trimmed full build back to 1336 MB).
        if opts.only.is_none() && evicted.is_empty() && !opts.full && !opts.assemble_only {
            let mut back: Vec<&PlanChunk> = plan
                .chunks
                .iter()
                .filter(|c| c.want > 0 && c.src.kind != Kind::App && !todo_names.contains(c.src.name.as_str()))
                .filter(|c| man.chunks.get(&c.src.name).is_some_and(|r| r.state == "evicted" && r.slot_size == 0 && r.key == c.key))
                .collect();
            back.sort_by(|a, b| heat(&b.src.name, b.want).total_cmp(&heat(&a.src.name, a.want)));
            let mut n_back = 0;
            for c in back {
                if let Some(at) = fit(&mut occ, c.want).filter(|&at| at + c.want <= slab - (FULL_LIVE_ROOM_MB << 20)) {
                    slots.insert(c.src.name.clone(), (at, c.want));
                    occ.push((at, c.want, c.src.name.clone()));
                    todo.push(c);
                    n_back += 1;
                }
            }
            if n_back > 0 {
                prog.chunks_total = todo.len();
                eprintln!("x86sim-aot: {n_back} evicted chunks re-admitted into freed space");
            }
        }
        // a chunk outside this image keeps no claim on its old slot once another chunk sits there (see above)
        let names: HashSet<&str> = occ.iter().map(|o| o.2.as_str()).collect();
        let lost: Vec<String> = man
            .chunks
            .iter()
            .filter(|(n, r)| r.file.is_some() && r.slot_size > 0 && !names.contains(n.as_str()) && !evicted.contains(n))
            .filter(|(_, r)| occ.iter().any(|o| o.0 < r.slot_off + r.slot_size && r.slot_off < o.0 + o.1))
            .map(|(n, _)| n.clone())
            .collect();
        for n in &lost {
            evict_rec(&mut man, n);
        }
    }
    if !evicted.is_empty() {
        let dir = p.aot.join("evicted");
        std::fs::create_dir_all(&dir)?;
        for n in &evicted {
            if let Some(r) = man.chunks.get_mut(n) {
                if let Some(f) = r.file.take() {
                    let _ = std::fs::rename(p.chunks().join(&f), dir.join(&f));
                }
                r.slot_size = 0;
                r.state = "evicted".into();
            }
        }
        eprintln!("x86sim-aot: slab full, evicted {} coldest chunks: {}", evicted.len(), evicted.iter().take(8).cloned().collect::<Vec<_>>().join(", "));
        write_json(&p.manifest(), &man)?;
    }

    // constant pool: the union of every kept chunk's pool; new constants from the largest pool end on, a disjoint
    // region per worker
    // Speed 35: chunks no longer in the plan (an uninstalled / replaced app's container) are not in the image
    let in_plan = |n: &str| plan.chunks.iter().any(|c| c.want > 0 && c.src.name == n);
    let kept: Vec<PathBuf> = if opts.full || opts.measure {
        vec![]
    } else {
        man.chunks.values().filter(|r| in_plan(&r.name) && !todo.iter().any(|c| c.src.name == r.name)).filter_map(|r| r.file.as_ref().map(|f| p.chunks().join(f))).collect()
    };
    // Speed 35: the end of the pools of the chunks an image can still hold: a codegen bump rebuilds every chunk in
    // place (a new key: none count). Not only the kept ones: a chunk being rebuilt with its key unchanged (feedback)
    // keeps its previous file when the rebuild fails, and one out of the plan now (its app not installed) comes back
    // with its file when its key returns; new constants in their range made the assembly clash.
    let assemblable = |r: &ChunkRec| r.file.is_some() && plan.chunks.iter().any(|c| c.src.name == r.name && c.key == r.key);
    let pool_base = if opts.full || opts.measure { 0 } else { man.chunks.values().filter(|r| assemblable(r)).map(|r| r.pool).max().unwrap_or(0) }.div_ceil(16) * 16;
    // each worker gets its own pool region after the kept chunks' pools: when they no longer all fit, fewer workers
    // (an update stays incremental), and only when not even one fits is the pool full (build() then redoes it all)
    let room = (POOL_TOTAL - (64 << 10)).saturating_sub(pool_base) / POOL_REGION;
    // (before the chunks are dealt out: workers past the room still got chunks, and a pool region past its end)
    let mut w = opts.workers.clamp(1, 16).min(todo.len().max(1));
    if (w as u64) > room {
        if room == 0 {
            bail!("{POOL_FULL}: run a full rebuild (x86sim aot build --full)");
        }
        eprintln!("x86sim-aot: constant pool room for {room} of {w} workers");
        w = room as usize;
    }

    // balance the chunks over the workers by slot size
    let mut jobs: Vec<Job> = (0..w).map(|_| Job { chunks: vec![] }).collect();
    let mut load = vec![0u64; w];
    let mut order: Vec<&&PlanChunk> = todo.iter().collect();
    order.sort_by_key(|c| std::cmp::Reverse(slots[&c.src.name].1.min(c.est_full.max(c.est_hot))));
    for c in order {
        let i = (0..w).min_by_key(|&i| load[i]).unwrap();
        let (off, size) = slots[&c.src.name];
        load[i] += c.est_full.min(size);
        jobs[i].chunks.push((c.src.name.clone(), off, size));
    }

    // entries files (static discovery)
    let by_name: HashMap<&str, &PlanChunk> = plan.chunks.iter().map(|c| (c.src.name.as_str(), c)).collect();
    let placements: HashMap<String, discover::Placement> = discover::read_placement(&p.placement()).into_iter().map(|x| (x.key.clone(), x)).collect();
    let mut ent_paths: HashMap<String, PathBuf> = HashMap::new();
    for c in &todo {
        let statics = if cfg.scope == "hot" && !opts.measure && !whole_static(c) {
            vec![]
        } else {
            match c.src.kind {
                Kind::Cache => discover::cache_entries(&cache, &c.src),
                _ => match (placements.get(&c.src.name), &c.placed_path) {
                    (Some(pl), Some(path)) => discover::placed_entries(pl, path),
                    _ => vec![],
                },
            }
        };
        let statics = near_hot_first(statics, &c.hot);
        let ep = work.join(format!("{}.ent", key::name_id(&c.src.name)));
        write_entries(&ep, c, &statics)?;
        ent_paths.insert(c.src.name.clone(), ep);
    }

    let repo = repo_root();
    // AOT cache 1: every runtime's builders run in the one test prefix, and each build ends with `darling shutdown` of
    // it: two builds at once (two runtimes, or before the cache dir lock, two phones' app installs) killed each other's
    // builders ("only 0 of 1 chunks finished"). One build at a time per prefix.
    let headless_bin = use_headless_elf(cfg);
    let all_cache_chunks = todo.iter().all(|c| matches!(c.src.kind, Kind::Cache));
    let use_headless = headless_bin.is_some() && all_cache_chunks && jobs.iter().any(|j| !j.chunks.is_empty());
    let prefix_lock = if !use_headless && jobs.iter().any(|j| !j.chunks.is_empty()) {
        Some(Lock::acquire(&prefix_lock_path(cfg), "the builders' test prefix")?)
    } else {
        None
    };
    if prefix_lock.is_some() {
        // 2026-11-29: a darlingserver left without its .init.pid (its launcher killed while it started the container)
        // made every builder refuse to start ("only 0 of 1 chunks finished"). With the lock held nobody else is
        // starting this prefix: stop it (by its pid) and say so.
        if let Some(note) = free_test_prefix(&cfg.test_prefix, std::time::Duration::from_secs(15))? {
            eprintln!("x86sim-aot: {note}");
        }
    }
    let mut children: Vec<(Child, PathBuf, usize)> = vec![];
    if let (true, Some(elf_bin)) = (use_headless, headless_bin.as_ref()) {
        let jp = work.join("w0.job");
        let pp = work.join("w0.progress");
        let mut s = format!("progress {}\n", pp.display());
        for k in &kept {
            s += &format!("pool {}\n", k.display());
        }
        s += &format!("region {pool_base}\n");
        for j in &jobs {
            for (name, off, size) in &j.chunks {
                if std::env::var("X86SIM_AOT_DEBUG_FAIL").is_ok_and(|f| !f.is_empty() && name.contains(&f)) {
                    continue;
                }
                let c = by_name[name.as_str()];
                let out = out_dir.join(format!("{}.{}.aotc", key::name_id(name), c.key));
                s += &format!("chunk {} {} {} {} {}\n", name.replace(' ', "%20"), off, size, out.display(), ent_paths[name].display());
            }
        }
        std::fs::write(&jp, s)?;
        let log = std::fs::File::create(work.join("w0.log"))?;
        let cache_file = cfg.runtime_root.join("System/Library/Caches/com.apple.dyld/dyld_sim_shared_cache_arm64");
        let placement_file = p.jc.join("placement.txt");
        let expected_build = key::build_id(&placement_file);
        let mut cmd = Command::new("nice");
        cmd.args(["-n", "19", "ionice", "-c", "3"])
            .arg(elf_bin)
            .arg("--cache")
            .arg(&cache_file)
            .arg("--job")
            .arg(&jp)
            .arg("--build-id")
            .arg(format!("{expected_build:016x}"))
            .arg("--threads")
            .arg(opts.workers.max(1).to_string())
            .arg("--slab-mb")
            .arg(SLAB_MB.to_string())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        if placement_file.is_file() {
            cmd.arg("--placement").arg(&placement_file);
        }
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let child = cmd.spawn().context("starting headless ELF AOT worker (a64-aot-elf)")?;
        children.push((child, pp, 0));
    } else {
    for (i, j) in jobs.iter().enumerate() {
        if j.chunks.is_empty() {
            continue;
        }
        let jp = work.join(format!("w{i}.job"));
        let pp = work.join(format!("w{i}.progress"));
        let mut s = format!("progress {}\n", pp.display());
        for k in &kept {
            s += &format!("pool {}\n", k.display());
        }
        s += &format!("region {}\n", pool_base + POOL_REGION * i as u64);
        for (name, off, size) in &j.chunks {
            // X86SIM_AOT_DEBUG_FAIL=<substring>: chunks whose name contains it are not handed to the builder, as if
            // it had died on them (tests the retry / skip-only-the-failed-chunk path)
            if std::env::var("X86SIM_AOT_DEBUG_FAIL").is_ok_and(|f| !f.is_empty() && name.contains(&f)) {
                continue;
            }
            let c = by_name[name.as_str()];
            let out = out_dir.join(format!("{}.{}.aotc", key::name_id(name), c.key));
            s += &format!("chunk {} {} {} {} {}\n", name.replace(' ', "%20"), off, size, out.display(), ent_paths[name].display());
        }
        std::fs::write(&jp, s)?;
        let log = std::fs::File::create(work.join(format!("w{i}.log")))?;
        // capped and low priority: nice 19, idle IO class; one builder per core
        let mut cmd = Command::new("nice");
        cmd.args(["-n", "19", "ionice", "-c", "3"])
            .arg(repo.join("tests/arm64/run.sh"))
            .arg(repo.join(builder_exe(&cfg.runtime_root)))
            .current_dir(&repo)
            .env("A64_DPREFIX", &cfg.test_prefix)
            // Speed 23: the builder maps this runtime's cache (run.sh defaults to 27.0: another runtime's image
            // was 27.0 code under the other cache's UUID, and its processes jumped to garbage)
            .env("A64_RUNTIME", &cfg.runtime_root)
            .env("TIMEOUT", "86400")
            .env("X86SIM_A64_AOT_BUILD", "1")
            .env("X86SIM_A64_AOT_DEVICE_DATA", cfg.device.as_ref().map(|d| d.join("data")).unwrap_or_default())
            .env("X86SIM_A64_AOT_JOB", &jp)
            .env("X86SIM_A64_JITCACHE_DIR", p.builder_jc())
            .env("X86SIM_A64_CODECACHE_MB", SLAB_MB.to_string())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let mut child = cmd.spawn().context("starting a builder")?;
        if children.is_empty() {
            // the first one starts the container. A second builder started while the first one's darlingserver had
            // not written .init.pid yet found a server without one and refused to start ("retry shortly"): the others
            // start once it has (a fixed 1.5 s was too short on a loaded host).
            wait_test_prefix_up(&cfg.test_prefix, &mut child, std::time::Duration::from_secs(120));
        }
        children.push((child, pp, i));
    }
    }

    // follow the workers' progress files
    let mut offsets: HashMap<usize, u64> = HashMap::new();
    let mut current: HashMap<usize, String> = HashMap::new();
    let mut reached: HashSet<String> = HashSet::new();
    let mut partial: HashMap<usize, (u64, u64)> = HashMap::new(); // blocks, used of the running chunk
    let mut done_blocks = 0u64;
    let mut done_bytes = 0u64;
    let mut done_est = 0u64;
    let total_est: u64 = todo.iter().map(|c| c.est_full.min(slots[&c.src.name].1)).sum();
    let mut measured: Vec<serde_json::Value> = vec![];
    let mut codegen_checked = false;
    let mut cancelled = false;
    let mut finished: HashSet<String> = HashSet::new();
    let mut manifest_dirty = false;
    let mut last_manifest_flush = std::time::Instant::now();
    loop {
        let mut alive = 0;
        for (ch, pp, i) in children.iter_mut() {
            if ch.try_wait()?.is_none() {
                alive += 1;
            }
            let Ok(f) = std::fs::File::open(&*pp) else { continue };
            let off = offsets.entry(*i).or_default();
            let mut r = std::io::BufReader::new(f);
            use std::io::Seek;
            r.seek(std::io::SeekFrom::Start(*off))?;
            let mut line = String::new();
            while r.read_line(&mut line)? > 0 {
                if !line.ends_with('\n') {
                    break; // partial line: read it next time
                }
                *off += line.len() as u64;
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    line.clear();
                    continue;
                };
                let ev = v["event"].as_str().unwrap_or("");
                let name = v["name"].as_str().unwrap_or("").replace("%20", " ");
                match ev {
                    "start" => {
                        if let Some(cg) = v["codegen"].as_u64() {
                            if cg != key::codegen() && !codegen_checked {
                                stop_builders(&mut children);
                                bail!("the translator reports codegen {cg:#x}, but {} reads {:#x}: was it rebuilt during the run? Start again", key::translator().display(), key::codegen());
                            }
                            codegen_checked = true;
                        }
                    }
                    "progress" => {
                        reached.insert(name.clone());
                        current.insert(*i, name.clone());
                        partial.insert(*i, (v["blocks"].as_u64().unwrap_or(0), v["used"].as_u64().unwrap_or(0)));
                    }
                    "chunk" => {
                        partial.remove(i);
                        current.remove(i);
                        let c = by_name[name.as_str()];
                        let blocks = v["blocks"].as_u64().unwrap_or(0);
                        let bytes = v["bytes"].as_u64().unwrap_or(0);
                        let used = v["used"].as_u64().unwrap_or(0);
                        let state = v["state"].as_str().unwrap_or("error");
                        done_blocks += blocks;
                        done_bytes += bytes;
                        done_est += c.est_full.min(slots[&name].1);
                        prog.chunks_done += 1;
                        if opts.measure {
                            measured.push(serde_json::json!({"name": name, "blocks": blocks, "bytes": bytes, "used": used,
                                "hot_used": v["hot_used"], "hot_blocks": v["hot_blocks"],
                                "code": c.src.code_bytes, "hot": c.hot.len(), "secs": v["secs"], "kind": c.src.kind}));
                            let _ = std::fs::remove_file(out_dir.join(format!("{}.{}.aotc", key::name_id(&name), c.key)));
                        } else if state == "done" || state == "empty" {
                            finished.insert(name.clone());
                            let (off, size) = slots[&name];
                            let file = (state == "done").then(|| format!("{}.{}.aotc", key::name_id(&name), c.key));
                            // drop the replaced chunk file
                            if let Some(old) = man.chunks.get(&name).and_then(|r| r.file.clone()) {
                                if Some(&old) != file.as_ref() {
                                    let _ = std::fs::remove_file(p.chunks().join(old));
                                }
                            }
                            man.chunks.insert(
                                name.clone(),
                                ChunkRec {
                                    name: name.clone(),
                                    kind: Some(c.src.kind.clone()),
                                    key: c.key.clone(),
                                    ident: c.src.ident.clone(),
                                    addr: c.src.addr,
                                    codegen: key::codegen(),
                                    slot_off: off,
                                    slot_size: size,
                                    used,
                                    blocks,
                                    hot: c.hot.len() as u64,
                                    file,
                                    bytes,
                                    state: if v["overflow"].as_bool() == Some(true) {
                                        "truncated".into()
                                    } else if state == "done" {
                                        "built".into()
                                    } else {
                                        "empty".into()
                                    },
                                    secs: v["secs"].as_f64().unwrap_or(0.0),
                                    pool: v["pool"].as_u64().unwrap_or(0),
                                    built_at: now(),
                                    live_seen: c.hot.iter().filter(|h| hot::is_live(h.1)).count() as u64,
                                    error: None,
                                },
                            );
                            manifest_dirty = true;
                            if last_manifest_flush.elapsed() >= std::time::Duration::from_secs(3) {
                                write_json(&p.manifest(), &man)?;
                                manifest_dirty = false;
                                last_manifest_flush = std::time::Instant::now();
                            }
                        } else {
                            let why = v["why"].as_str().map(String::from).unwrap_or_else(|| format!("{state}, {blocks} blocks, nothing saved"));
                            prog.message = format!("chunk {name} failed: {why}");
                            prog.failed_why.insert(name.clone(), why);
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        }
        let pb: u64 = partial.values().map(|x| x.0).sum();
        let pu: u64 = partial.values().map(|x| x.1).sum();
        prog.blocks = done_blocks + pb;
        prog.mb_written = done_bytes as f64 / 1048576.0;
        let mut cur: Vec<String> = current.values().cloned().collect();
        cur.sort();
        prog.current = cur;
        let frac = (done_est + pu) as f64 / total_est.max(1) as f64;
        let el = t0.elapsed().as_secs_f64();
        prog.eta_ms = (frac > 0.02).then(|| (el / frac * (1.0 - frac).max(0.0) * 1000.0) as u64);
        publish(&mut prog, on_progress);
        if opts.cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        if alive == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if cancelled {
        stop_builders(&mut children);
    }
    if manifest_dirty {
        let _ = write_json(&p.manifest(), &man);
    }
    if prefix_lock.is_some() {
        shutdown_test_prefix(cfg);
    }
    drop(prefix_lock);
    if cancelled {
        prog.state = "cancelled".into();
        prog.message = format!("cancelled after {} of {} chunks (resume picks up the rest)", prog.chunks_done, prog.chunks_total);
        publish(&mut prog, on_progress);
        return Ok(prog);
    }
    if opts.measure {
        let tot_bytes: u64 = measured.iter().map(|m| m["bytes"].as_u64().unwrap_or(0)).sum();
        let tot_code: u64 = measured.iter().map(|m| m["code"].as_u64().unwrap_or(0)).sum();
        if tot_code > 0 {
            man.static_ratio = Some(tot_bytes as f64 / tot_code as f64);
            write_json(&p.manifest(), &man)?;
        }
        write_json(
            &p.aot.join("measure.json"),
            &serde_json::json!({"scope": cfg.scope, "workers": w, "secs": t0.elapsed().as_secs_f64(),
            "bytes": tot_bytes, "blocks": done_blocks, "code": tot_code, "chunks": measured}),
        )?;
        prog.state = "done".into();
        prog.message = format!("measured {} chunks: {:.0} MB, {} blocks", measured.len(), tot_bytes as f64 / 1048576.0, done_blocks);
        publish(&mut prog, on_progress);
        return Ok(prog);
    }
    if prog.chunks_done < prog.chunks_total || finished.len() < todo.len() {
        prog.failed = todo.iter().filter(|c| !finished.contains(&c.src.name)).map(|c| c.src.name.clone()).collect();
        prog.failed_reached = prog.failed.iter().filter(|n| reached.contains(*n) || prog.failed_why.contains_key(*n)).cloned().collect();
        prog.state = "error".into();
        if prog.message.is_empty() || !prog.message.starts_with("chunk") {
            prog.message = format!("only {} of {} chunks finished: see {}", prog.chunks_done, prog.chunks_total, work.display());
            if prog.chunks_done == 0 {
                if let Some(line) = first_worker_error(&work) {
                    prog.message.push_str(&format!(" (first worker error: {line})"));
                }
            }
        }
        publish(&mut prog, on_progress);
        return Ok(prog);
    }
    prog.state = "assembling".into();
    publish(&mut prog, on_progress);
    let prev_chunks = man.image.as_ref().map(|i| i.chunks);
    let img = assemble(p, &plan, &mut man, &mut prog.pool_clash)?;
    write_json(&p.manifest(), &man)?;
    if !p.is_staged() {
        drop_other_images(p, &img.file);
    }
    // 2026-11-13: an image with fewer chunks than the one it replaces cost every process ~50 MB (the 3 stub-dylib
    // chunks left out after an install, see stub_sources). An --only update (an app install) should never shrink it:
    // say so if one does.
    // (not for a staged table: an install that prunes a replaced / uninstalled app's rows has fewer chunks by design)
    if opts.only.is_some() && !p.is_staged() && prog.pool_clash.is_empty() && prev_chunks.is_some_and(|n| img.chunks < n) {
        eprintln!(
            "x86sim-aot: this --only image has {} chunks, the one before had {}: run `x86sim aot update` (processes on an incomplete image use more memory)",
            img.chunks,
            prev_chunks.unwrap_or(0)
        );
    }
    let _ = std::fs::remove_dir_all(&work);
    prog.state = "done".into();
    prog.message = format!("image {} ({:.0} MB code, {} chunks, {} blocks)", img.file, img.code_size as f64 / 1048576.0, img.chunks, img.blocks);
    if !prog.pool_clash.is_empty() {
        prog.message += &format!(" ({} chunk(s) left out: constant pool clash: {})", prog.pool_clash.len(), short_list(&prog.pool_clash));
    }
    publish(&mut prog, on_progress);
    Ok(prog)
}

/// SIGTERM to each builder's process group (they run in their own), then reaped
fn stop_builders(children: &mut [(Child, PathBuf, usize)]) {
    for (ch, _, _) in children.iter_mut() {
        unsafe {
            libc::kill(-(ch.id() as i32), libc::SIGTERM);
        }
        let _ = ch.wait();
    }
}

pub fn shutdown_test_prefix(cfg: &Config) {
    let darling = repo_root().join("darling-prefix/bin/darling");
    let _ = Command::new(darling).arg("shutdown").env("DPREFIX", &cfg.test_prefix).stdout(Stdio::null()).stderr(Stdio::null()).status();
    // `darling shutdown` waits for the server it names in .init.pid; one without a valid .init.pid it does not see:
    // the next build (any runtime: they share the prefix) would refuse to start. End that one too.
    match free_test_prefix(&cfg.test_prefix, std::time::Duration::ZERO) {
        Ok(Some(note)) => eprintln!("x86sim-aot: {note}"),
        Ok(None) => {}
        Err(e) => eprintln!("x86sim-aot: {e:#}"),
    }
}

/// The pids of this user's darlingservers for `prefix` (comm `darlingserver`, the argument after the server's own
/// path is the prefix: what Darling's launcherFindPrefixServer matches).
fn prefix_servers(prefix: &Path) -> Vec<i32> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let want = prefix.as_os_str().as_encoded_bytes();
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir("/proc") else { return out };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let d = e.path();
        if std::fs::read_to_string(d.join("comm")).ok().as_deref().map(str::trim) != Some("darlingserver") {
            continue;
        }
        if std::fs::metadata(&d).map(|m| m.uid()).ok() != Some(uid) && proc_real_uid(&d) != Some(uid) {
            continue;
        }
        let Ok(cmd) = std::fs::read(d.join("cmdline")) else { continue };
        let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
        let Some(k) = args.iter().position(|a| a.rsplit(|&b| b == b'/').next() == Some(b"darlingserver")) else { continue };
        if args.get(k + 1) == Some(&want) && !proc_is_zombie(&d) {
            out.push(pid);
        }
    }
    out
}

fn proc_real_uid(d: &Path) -> Option<u32> {
    let s = std::fs::read_to_string(d.join("status")).ok()?;
    s.lines().find_map(|l| l.strip_prefix("Uid:"))?.split_whitespace().next()?.parse().ok()
}

fn proc_is_zombie(d: &Path) -> bool {
    std::fs::read_to_string(d.join("status")).is_ok_and(|s| s.lines().any(|l| l.starts_with("State:") && l.contains('Z')))
}

fn init_pid(prefix: &Path) -> Option<i32> {
    std::fs::read_to_string(prefix.join(".init.pid")).ok()?.trim().parse().ok()
}

/// A darlingserver of the builders' test prefix that its .init.pid does not name: Darling refuses to start another
/// one ("darlingserver N is still running for <prefix> but its .init.pid is missing or invalid"), so every builder of
/// every runtime failed until it was gone. Call with the prefix lock held (nobody else may be starting the prefix):
/// waits up to `grace` for a server being started outside the lock to write .init.pid, then stops the ones that did
/// not (SIGKILL by pid, as `darling shutdown` does, and waits until they are gone). Returns what it did; an error
/// only when a server cannot be stopped, naming it.
fn free_test_prefix(prefix: &Path, grace: std::time::Duration) -> Result<Option<String>> {
    let t0 = std::time::Instant::now();
    let stray = loop {
        let ip = init_pid(prefix);
        let stray: Vec<i32> = prefix_servers(prefix).into_iter().filter(|&p| Some(p) != ip).collect();
        if stray.is_empty() {
            return Ok(None);
        }
        if t0.elapsed() >= grace {
            break stray;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    };
    for &p in &stray {
        unsafe {
            libc::kill(p, libc::SIGKILL);
        }
    }
    let t1 = std::time::Instant::now();
    loop {
        let left: Vec<i32> = prefix_servers(prefix).into_iter().filter(|p| stray.contains(p)).collect();
        if left.is_empty() {
            break;
        }
        if t1.elapsed() > std::time::Duration::from_secs(10) {
            bail!(
                "darlingserver {} of the builders' test prefix {} has no .init.pid and does not exit on SIGKILL: stop it (kill -9 {}, or DPREFIX={} darling shutdown) and start again",
                left.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", "),
                prefix.display(),
                left.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" "),
                prefix.display()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // the container's launchd may have outlived its server: `darling shutdown` ends that one (launcherFindOrphanedInit)
    let darling = repo_root().join("darling-prefix/bin/darling");
    if darling.exists() && !cfg!(test) {
        let _ = Command::new(darling).arg("shutdown").env("DPREFIX", prefix).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    Ok(Some(format!(
        "stopped darlingserver {} of {}: it was running without a valid .init.pid (its launcher had been killed while it started)",
        stray.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", "),
        prefix.display()
    )))
}

/// Waits until the first builder's container is up (.init.pid names a running darlingserver of the prefix and its
/// launchd has made var/run/shellspawn.sock), the builder exits, or `max` passes; the other builders then join that
/// container instead of racing its start. A builder that joined before shellspawn.sock existed ("Error connecting to
/// shellspawn") exited at once: on a rootless prefix all but the first builder did, and the image was assembled
/// without the ~1000 chunks they held (UIKitCore, libobjc, Foundation...).
fn wait_test_prefix_up(prefix: &Path, first: &mut Child, max: std::time::Duration) {
    let t0 = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(200));
    while t0.elapsed() < max {
        let up = init_pid(prefix).is_some_and(|ip| prefix_servers(prefix).contains(&ip)) && shellspawn_up(prefix);
        if up || !matches!(first.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    eprintln!("x86sim-aot: the first builder's container of {} was not up after {} s: starting the others anyway", prefix.display(), max.as_secs());
}

/// whether the prefix's running container has made its shellspawn.sock: one at least as new as its .init.pid (a socket
/// an earlier container left stays on disk)
fn shellspawn_up(prefix: &Path) -> bool {
    let mtime = |n: &str| std::fs::metadata(prefix.join(n)).and_then(|m| m.modified()).ok();
    matches!((mtime("var/run/shellspawn.sock"), mtime(".init.pid")), (Some(s), Some(i)) if s >= i)
}

// ---------------------------------------------------------------------------------------------------------------
// Assembly (A64CK01 chunks -> one A64JC06 image). Layout: PersistHeader (168 bytes: magic, uuid, build_id, code_size,
// n_blocks, prelude_size, n_relocs, n_fastmem, old_bases[10], const_pool_used, n_links), [chunk: u64 code_off],
// blocks (24 B), relocs (8 B), fastmem sites (24 B), links (16 B), code, constant pool.

const HDR: usize = 168;
const NB: usize = 10;

struct ChunkFile {
    data: memmap2::Mmap,
    code_off: u64,
    code_size: u64,
    n: [u64; 4], // blocks, relocs, fastmem, links
    prelude: u64,
    bases: [u64; NB],
    pool_used: u64,
    build: u64,
}

impl ChunkFile {
    /// Lightweight header + file-length integrity check used during planning so a truncated or
    /// mismatched-ABI `.aotc` chunk is marked stale and rebuilt instead of aborting image assembly.
    fn is_intact(path: &Path) -> bool {
        use std::io::Read;
        let Ok(mut f) = std::fs::File::open(path) else {
            return false;
        };
        let Ok(meta) = f.metadata() else {
            return false;
        };
        let file_len = meta.len();
        if file_len < (HDR + 8) as u64 {
            return false;
        }
        let mut h = [0u8; HDR + 8];
        if f.read_exact(&mut h).is_err() || &h[..8] != b"A64CK01\0" {
            return false;
        }
        let g = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
        let code_off = g(HDR);
        let code_size = g(32);
        let n = [g(40), g(56), g(64), g(160)];
        let pool_used = g(152);
        if code_off > code_size {
            return false;
        }
        let sz = [24u64, 8, 24, 16];
        let mut need = (HDR + 8) as u64;
        for (cnt, elem) in n.iter().zip(sz) {
            let Some(bytes) = cnt.checked_mul(elem) else { return false };
            let Some(next) = need.checked_add(bytes) else { return false };
            need = next;
        }
        let Some(next) = need.checked_add(code_size - code_off) else { return false };
        let Some(end) = next.checked_add(pool_used) else { return false };
        end <= file_len
    }

    fn open(path: &Path) -> Result<ChunkFile> {
        let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let data = unsafe { memmap2::Mmap::map(&f)? };
        if data.len() < HDR + 8 || &data[..8] != b"A64CK01\0" {
            bail!("{} is not a chunk", path.display());
        }
        let g = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
        let mut bases = [0u64; NB];
        for (k, b) in bases.iter_mut().enumerate() {
            *b = g(72 + 8 * k);
        }
        let cf = ChunkFile { code_off: g(HDR), code_size: g(32), n: [g(40), g(56), g(64), g(160)], prelude: g(48), bases, pool_used: g(152), build: g(24), data };
        if cf.code_off > cf.code_size || cf.pool_end() > cf.data.len() {
            bail!("{} is truncated", path.display());
        }
        Ok(cf)
    }
    fn sect(&self, i: usize) -> (usize, usize) {
        let sz = [24usize, 8, 24, 16];
        let o = HDR + 8 + self.n[..i].iter().zip(sz).map(|(n, s)| *n as usize * s).sum::<usize>();
        (o, self.n[i] as usize * sz[i])
    }
    fn code(&self) -> (usize, usize) {
        let (o, l) = self.sect(3);
        (o + l, (self.code_size - self.code_off) as usize)
    }
    fn pool(&self) -> &[u8] {
        let (o, l) = self.code();
        &self.data[o + l..self.pool_end()]
    }
    fn pool_end(&self) -> usize {
        let (o, l) = self.code();
        o + l + self.pool_used as usize
    }
}

/// Assembles the image from every built chunk of the plan. `dropped` gets the chunks left out because their constant
/// pool clashed with another chunk's (their records are marked "conflict": stale, rebuilt by the next build).
pub fn assemble(p: &Paths, plan: &Plan, man: &mut Manifest, dropped: &mut Vec<String>) -> Result<Image> {
    // X86SIM_AOT_DEBUG=1: the plan's chunks this image leaves out, and why
    if std::env::var_os("X86SIM_AOT_DEBUG").is_some() {
        for c in plan.chunks.iter().filter(|c| c.want > 0) {
            match man.chunks.get(&c.src.name) {
                None => eprintln!("assemble: out (no record): {}", c.src.name),
                Some(r) if r.key != c.key => eprintln!("assemble: out (key {} != plan {}): {}", r.key, c.key, c.src.name),
                Some(r) if r.file.is_none() => eprintln!("assemble: out (no file, state {} slot {}): {}", r.state, r.slot_size, c.src.name),
                _ => {}
            }
        }
    }
    let mut recs: Vec<ChunkRec> = plan.built_records(man).into_iter().cloned().collect();
    recs.sort_by_key(|r| r.slot_off);
    let mut files: Vec<ChunkFile> = recs.iter().map(|r| ChunkFile::open(&p.chunks().join(r.file.as_ref().unwrap()))).collect::<Result<_>>()?;
    // constant pool: every chunk's pool in one (a 16-byte slot is one constant). A chunk whose constant differs from
    // another chunk's in the same slot is left out of the image instead of failing the whole update ("constant pool
    // conflict": two chunks were built with their new constants in the same pool range, e.g. a chunk whose feedback
    // rebuild failed kept its old file while the update gave its range to the other builders). Its record is marked
    // so the next build rebuilds it (build_locked does so at once).
    let (pool, clash) = merge_pools(&files.iter().map(|f| f.pool()).collect::<Vec<_>>());
    if !clash.is_empty() {
        for &i in clash.iter().rev() {
            let r = recs.remove(i);
            files.remove(i);
            eprintln!("x86sim-aot: {}: its constant pool clashes with another chunk's: left out, rebuilt next", r.name);
            if let Some(m) = man.chunks.get_mut(&r.name) {
                if let Some(f) = m.file.take() {
                    let _ = std::fs::remove_file(p.chunks().join(f));
                }
                m.state = "conflict".into();
            }
            dropped.push(r.name);
        }
        dropped.reverse();
    }
    if files.is_empty() {
        bail!("nothing to pre-translate yet");
    }
    let f0 = &files[0];
    let cb = 0usize;
    let mut code_size = 0u64;
    let mut n = [0u64; 4];
    let mut last_end = 0u64;
    for (f, r) in files.iter().zip(&recs) {
        if f.prelude != f0.prelude {
            bail!("{}: prelude size differs", r.name);
        }
        for k in 1..=4 {
            if f.bases[k].wrapping_sub(f.bases[cb]) != f0.bases[k].wrapping_sub(f0.bases[cb]) {
                bail!("{}: prelude layout differs", r.name);
            }
        }
        for k in 0..NB {
            if (f.bases[k] == 0) != (f0.bases[k] == 0) {
                bail!("{}: reloc kinds differ", r.name);
            }
        }
        if f.build & 0x3_ffff != f0.build & 0x3_ffff {
            bail!("{}: codegen / flags differ", r.name);
        }
        if f.code_off < last_end {
            bail!("{}: slot overlaps the previous chunk", r.name);
        }
        last_end = f.code_size;
        code_size = code_size.max(f.code_size);
        for (a, b) in n.iter_mut().zip(f.n) {
            *a += b;
        }
    }
    let out = p.jc.join(&plan.image_name);
    let tmp = out.with_extension(format!("aot.tmp.{}", std::process::id()));
    let mut w = std::io::BufWriter::with_capacity(8 << 20, std::fs::File::create(&tmp)?);
    let mut hdr = f0.data[..HDR].to_vec();
    hdr[..8].copy_from_slice(b"A64JC06\0");
    let uuid = (0..16).map(|i| u8::from_str_radix(&plan.cache_uuid[2 * i..2 * i + 2], 16).unwrap_or(0)).collect::<Vec<_>>();
    hdr[8..24].copy_from_slice(&uuid);
    hdr[24..32].copy_from_slice(&plan.build.to_le_bytes());
    let put = |h: &mut Vec<u8>, o: usize, v: u64| h[o..o + 8].copy_from_slice(&v.to_le_bytes());
    put(&mut hdr, 32, code_size);
    put(&mut hdr, 40, n[0]);
    put(&mut hdr, 56, n[1]);
    put(&mut hdr, 64, n[2]);
    put(&mut hdr, 152, pool.len() as u64);
    put(&mut hdr, 160, n[3]);
    w.write_all(&hdr)?;
    for s in 0..4 {
        for f in &files {
            let (o, l) = f.sect(s);
            w.write_all(&f.data[o..o + l])?;
        }
    }
    // code: each chunk's bytes at its slot, absolute embeds rebased to the first chunk's bases, holes zero
    let mut at = 0u64;
    let mut code_buf: Vec<u8> = Vec::new();
    for f in &files {
        // slot headroom: a hole (sparse file; reads back as zeros) instead of written zeros
        if at < f.code_off {
            use std::io::Seek;
            w.seek(std::io::SeekFrom::Current((f.code_off - at) as i64))?;
            at = f.code_off;
        }
        let (co, cl) = f.code();
        code_buf.clear();
        code_buf.extend_from_slice(&f.data[co..co + cl]);
        let (ro, rl) = f.sect(1);
        for e in f.data[ro..ro + rl].as_chunks::<8>().0 {
            let off = u32::from_le_bytes(e[..4].try_into().unwrap()) as u64;
            let kind = e[4] as usize;
            if kind >= NB || off < f.code_off || off + 8 > f.code_size {
                continue;
            }
            let i = (off - f.code_off) as usize;
            let v = u64::from_le_bytes(code_buf[i..i + 8].try_into().unwrap()).wrapping_add(f0.bases[kind].wrapping_sub(f.bases[kind]));
            code_buf[i..i + 8].copy_from_slice(&v.to_le_bytes());
        }
        w.write_all(&code_buf)?;
        #[cfg(target_os = "linux")]
        // SAFETY: `f.data` is an immutable file-backed mmap; MADV_DONTNEED drops clean page-cache pages
        // immediately after streaming so assembling dozens of chunks does not inflate peak RSS.
        unsafe {
            libc::madvise(f.data.as_ptr() as *mut libc::c_void, f.data.len(), libc::MADV_DONTNEED);
        }
        at += cl as u64;
    }
    w.write_all(&pool)?;
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, &out)?;
    let size = std::fs::metadata(&out)?.len();
    // the replaced image's derived files (.map/.idx/.prelude of any layout); images of other keys go once the
    // placement that names this image is the current one (drop_other_images)
    for e in std::fs::read_dir(&p.jc)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with(&plan.image_name) && n != plan.image_name && !n.contains(".tmp.") {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let hot_meta = compute_hot_map_meta(&recs, code_size, HOT_MAP_DEFAULT_CAP_BYTES);
    let hot_meta_path = p.jc.join(format!("{}.hot.meta", plan.image_name));
    let _ = write_json(&hot_meta_path, &hot_meta);
    let img = Image {
        file: plan.image_name.clone(),
        size,
        code_size,
        chunks: files.len(),
        blocks: n[0],
        built_at: now(),
        hot_code_bytes: hot_meta.hot_bytes,
    };
    man.image = Some(img.clone());
    Ok(img)
}

/// The union of the chunks' constant pools (16-byte slots, all-zero = unused) and the indices of the chunks left out
/// because one of their constants differs from an earlier chunk's in the same slot (a left-out chunk adds nothing).
fn merge_pools(pools: &[&[u8]]) -> (Vec<u8>, Vec<usize>) {
    let mut pool: Vec<u8> = vec![];
    let mut clash = vec![];
    for (ci, fp) in pools.iter().enumerate() {
        let n = fp.len() / 16 * 16;
        let used = |i: usize| fp[i..i + 16].iter().any(|&b| b != 0);
        if (0..n).step_by(16).any(|i| used(i) && i + 16 <= pool.len() && pool[i..i + 16].iter().any(|&b| b != 0) && pool[i..i + 16] != fp[i..i + 16]) {
            clash.push(ci);
            continue;
        }
        if n > pool.len() {
            pool.resize(n, 0);
        }
        for i in (0..n).step_by(16).filter(|&i| used(i)) {
            pool[i..i + 16].copy_from_slice(&fp[i..i + 16]);
        }
    }
    (pool, clash)
}

/// x86sim aot maintain: an image that leaves each process under FULL_LIVE_ROOM_MB of its code cache (slots an update
/// placed up to the slab end before every placement kept that room) loses its topmost chunks until its code (which
/// ends where the highest chunk's code ends: slot offset + used) ends within the limit, and no more. They are recorded
/// as evicted (files in aot/evicted, which the cleanup removes): a later update re-admits them into free space under
/// the limit, and an app's own device rebuilds its chunk (maintain, install). Seconds instead of a full build.
/// Returns the names left out (empty: the image fits).
pub fn evict_past_room(p: &Paths) -> Result<Vec<String>> {
    let mut man = p.load_manifest();
    let limit = (SLAB_MB - FULL_LIVE_ROOM_MB) << 20;
    let mut top: Vec<(u64, String)> = man.chunks.iter().filter(|(_, r)| r.file.is_some() && r.slot_size > 0).map(|(n, r)| (r.slot_off + r.used, n.clone())).collect();
    top.sort();
    let mut names = vec![];
    while top.last().is_some_and(|t| t.0 > limit) {
        names.push(top.pop().unwrap().1);
    }
    if names.is_empty() {
        return Ok(names);
    }
    let dir = p.aot.join("evicted");
    std::fs::create_dir_all(&dir)?;
    for n in &names {
        if let Some(f) = man.chunks.get_mut(n).and_then(|r| r.file.take()) {
            let _ = std::fs::rename(p.chunks().join(&f), dir.join(&f));
        }
        evict_rec(&mut man, n);
    }
    write_json(&p.manifest(), &man)?;
    Ok(names)
}

/// Marks a chunk record evicted: same key, no slot, no file (up to date, not in the image; a later update re-admits it
/// into free space). Its chunk file stays until the chunk is rebuilt.
fn evict_rec(man: &mut Manifest, name: &str) {
    if let Some(r) = man.chunks.get_mut(name) {
        r.slot_off = 0;
        r.slot_size = 0;
        r.file = None;
        r.state = "evicted".into();
    }
}

/// Static entries closest to code that ran first. Calls through objc_msgSend / Swift witness tables / vtables are not
/// followed from the hot blocks (indirect), but the linker keeps a class's (a source file's) functions together, so
/// the functions next to ones a program ran are the likeliest to run next. Before, a slot filled after the hot blocks
/// took static entries in address order: whatever came first in the library. Settings with its own profile held out
/// of this machine's: 72.1% -> 73.2% of the blocks it ran in the image (no change once the shipped training has it).
fn near_hot_first(mut statics: Vec<u64>, hot: &[(u64, u32)]) -> Vec<u64> {
    if hot.is_empty() || statics.is_empty() {
        return statics;
    }
    let mut pcs: Vec<u64> = hot.iter().map(|h| h.0 & ((1 << 56) - 1)).collect();
    pcs.sort_unstable();
    let dist = |e: u64| {
        let i = pcs.partition_point(|&p| p < e);
        let a = if i < pcs.len() { pcs[i] - e } else { u64::MAX };
        let b = if i > 0 { e - pcs[i - 1] } else { u64::MAX };
        a.min(b)
    };
    statics.sort_by_cached_key(|&e| (dist(e), e));
    statics
}

/// Platforms 1: the builder process (tests/arm64/icstress*.sim) must be built for the runtime's platform: dyld_sim
/// refuses a main executable of another one ("built for platform iOS-simulator"), so a tvOS / watchOS image built
/// nothing. The platform is the runtime's SystemVersion.plist ProductName, as mksimdevice reads it.
fn builder_exe(runtime_root: &Path) -> &'static str {
    let sv = std::fs::read(runtime_root.join("System/Library/CoreServices/SystemVersion.plist")).unwrap_or_default();
    let sv = String::from_utf8_lossy(&sv);
    if sv.contains("Apple TVOS") || sv.contains("tvOS") {
        "tests/arm64/icstress-tvos.sim"
    } else if sv.contains("Watch OS") || sv.contains("watchOS") {
        "tests/arm64/icstress-watchos.sim"
    } else if sv.contains("xrOS") || sv.contains("visionOS") {
        "tests/arm64/icstress-xros.sim"
    } else {
        "tests/arm64/icstress.sim"
    }
}

/// The first error line any w*.log in `work` holds (or its first line when none says "error"), so a build where no
/// chunk finished says why: for example "darlingserver: error while loading shared libraries: ..." (issue #16).
fn first_worker_error(work: &Path) -> Option<String> {
    let mut logs: Vec<_> =
        std::fs::read_dir(work).ok()?.flatten().map(|e| e.path()).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('w') && n.ends_with(".log"))).collect();
    logs.sort();
    let mut first = None;
    for log in logs {
        let Ok(text) = std::fs::read_to_string(&log) else { continue };
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if line.to_ascii_lowercase().contains("error") {
                return Some(line.chars().take(300).collect());
            }
            first.get_or_insert_with(|| line.chars().take(300).collect());
        }
    }
    first
}

/// Finds the contiguous window `[at, at + size)` inside `[0, place_limit)` whose overlapping
/// occupied chunks are all `is_evictable` and have the smallest total weighted heat (`sum(heat * sz)`).
/// When `max_avg_heat` is `Some(limit)`, rejects windows whose evicted weighted heat divided by `size`
/// is `>= limit` (preserving RAM 2's colder-only guarantee for non-app library chunks).
fn find_min_heat_contiguous_window(
    occ: &[(u64, u64, String)],
    size: u64,
    place_limit: u64,
    is_evictable: impl Fn(&str) -> bool,
    heat: impl Fn(&str, u64) -> f64,
    max_avg_heat: Option<f64>,
) -> Option<(u64, Vec<usize>)> {
    if size == 0 || size > place_limit {
        return None;
    }
    let mut anchors: Vec<u64> = Vec::with_capacity(occ.len() * 3 + 2);
    anchors.push(0);
    if place_limit >= size {
        anchors.push((place_limit - size) & !(SLOT_ALIGN - 1));
    }
    for o in occ {
        if o.0.checked_add(size).is_some_and(|e| e <= place_limit) {
            anchors.push(o.0);
        }
        if o.0 >= size {
            let left = (o.0 - size) & !(SLOT_ALIGN - 1);
            if left.checked_add(size).is_some_and(|e| e <= place_limit) {
                anchors.push(left);
            }
        }
        if let Some(end) = o.0.checked_add(o.1) {
            if end.checked_add(size).is_some_and(|e| e <= place_limit) {
                anchors.push(end);
            }
        }
    }
    anchors.sort_unstable();
    anchors.dedup();

    // `occ` is sorted by `o.0` with non-overlapping intervals: binary search the first overlapping slot
    // and break as soon as `o.0 >= end` for O(log N + K) per anchor instead of O(N).
    let mut best: Option<(f64, usize, u64, Vec<usize>)> = None;
    for at in anchors {
        let end = at + size;
        let mut victims: Vec<usize> = Vec::new();
        let mut total_heat = 0.0f64;
        let mut ok = true;
        let start_idx = occ.partition_point(|o| o.0.saturating_add(o.1) <= at);
        for (idx, o) in occ.iter().enumerate().skip(start_idx) {
            if o.0 >= end {
                break;
            }
            if !is_evictable(o.2.as_str()) {
                ok = false;
                break;
            }
            total_heat += heat(o.2.as_str(), o.1) * (o.1.max(1) as f64);
            victims.push(idx);
        }
        if !ok {
            continue;
        }
        if let Some(limit) = max_avg_heat {
            let avg_heat = total_heat / (size.max(1) as f64);
            if avg_heat >= limit {
                continue;
            }
        }
        let better = match &best {
            None => true,
            Some((b_heat, b_cnt, b_at, _)) => {
                total_heat < *b_heat
                    || (total_heat == *b_heat && (victims.len() < *b_cnt || (victims.len() == *b_cnt && at < *b_at)))
            }
        };
        if better {
            best = Some((total_heat, victims.len(), at, victims));
        }
    }
    best.map(|(_, _, at, victims)| (at, victims))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-11-29: a phone boot killed an AOT builder's `darling shell` while it started the test prefix; its
    // darlingserver ran on without .init.pid and every later build refused to start. A stand-in server (a script named
    // darlingserver: comm and argument as the real one's) with and without a valid .init.pid.
    // Manual check against a real Darling prefix (hold its .aot-lock): X86SIM_STRAY_PREFIX=<prefix> cargo test -p
    // x86sim-core --lib stray_server_real -- --ignored --nocapture
    #[test]
    #[ignore]
    fn stray_server_real() {
        let prefix = PathBuf::from(std::env::var("X86SIM_STRAY_PREFIX").expect("X86SIM_STRAY_PREFIX"));
        println!("servers before: {:?}, .init.pid {:?}", prefix_servers(&prefix), init_pid(&prefix));
        println!("{:?}", free_test_prefix(&prefix, std::time::Duration::from_secs(2)));
        println!("servers after: {:?}", prefix_servers(&prefix));
    }

    #[test]
    fn stray_test_prefix_server_is_stopped() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::ExitStatusExt;
        let t = std::env::temp_dir().join(format!("x86sim-aot-stray-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let prefix = t.join("a64testprefix");
        std::fs::create_dir_all(&prefix).unwrap();
        let server = t.join("darlingserver");
        // Block in a shell builtin: a forked helper briefly inherits the server comm and argv.
        std::fs::write(&server, "#!/bin/sh\nread -r line\n").unwrap();
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = || {
            let c = Command::new(&server)
                .args([prefix.as_os_str(), "1000".as_ref(), "1000".as_ref(), "4".as_ref(), "0".as_ref()])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let t0 = std::time::Instant::now();
            while !prefix_servers(&prefix).contains(&(c.id() as i32)) {
                assert!(t0.elapsed().as_secs() < 5, "stand-in server not found");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            c
        };

        // named by .init.pid: a running container, left alone
        let mut up = start();
        std::fs::write(prefix.join(".init.pid"), up.id().to_string()).unwrap();
        assert!(free_test_prefix(&prefix, std::time::Duration::ZERO).unwrap().is_none());
        assert!(up.try_wait().unwrap().is_none());
        let _ = up.kill();
        let _ = up.wait();

        // no .init.pid: waits the grace (a start in progress may still write it), then stops it by pid
        std::fs::remove_file(prefix.join(".init.pid")).unwrap();
        let mut stray = start();
        let t0 = std::time::Instant::now();
        let note = free_test_prefix(&prefix, std::time::Duration::from_millis(500)).unwrap().expect("stray server stopped");
        assert!(t0.elapsed() >= std::time::Duration::from_millis(500));
        assert!(note.contains(&stray.id().to_string()), "{note}");
        assert!(stray.wait().unwrap().signal() == Some(libc::SIGKILL));
        assert!(prefix_servers(&prefix).is_empty());

        // .init.pid naming another (dead) process: still stray
        std::fs::write(prefix.join(".init.pid"), "1").unwrap();
        let mut stray = start();
        assert!(free_test_prefix(&prefix, std::time::Duration::ZERO).unwrap().is_some());
        let _ = stray.wait();

        // a server written into .init.pid during the grace (another start finishing): left alone
        std::fs::remove_file(prefix.join(".init.pid")).unwrap();
        let mut late = start();
        let (pf, id) = (prefix.join(".init.pid"), late.id());
        let w = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::fs::write(pf, id.to_string()).unwrap();
        });
        assert!(free_test_prefix(&prefix, std::time::Duration::from_secs(5)).unwrap().is_none());
        w.join().unwrap();
        assert!(late.try_wait().unwrap().is_none());
        let _ = late.kill();
        let _ = late.wait();
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn pool_clash_leaves_the_chunk_out() {
        let slot = |v: u8| [v; 16];
        let pool = |slots: &[[u8; 16]]| slots.concat();
        // a: prelude + its constant at slot 2; b: same prelude, slot 2 empty, its own at slot 3 (merged)
        let a = pool(&[slot(1), slot(0), slot(7)]);
        let b = pool(&[slot(1), slot(0), slot(0), slot(9)]);
        // c: built with its new constants where a has its own (a failed feedback rebuild kept a's file)
        let c = pool(&[slot(1), slot(0), slot(8)]);
        // d: agrees with everything kept
        let d = pool(&[slot(1), slot(5)]);
        let (merged, clash) = merge_pools(&[&a, &b, &c, &d]);
        assert_eq!(clash, vec![2]);
        assert_eq!(merged, pool(&[slot(1), slot(5), slot(7), slot(9)]));
        // a chunk that clashes adds nothing, also not its slots that would not clash
        let e = pool(&[slot(1), slot(0), slot(6), slot(0), slot(4)]);
        let (merged, clash) = merge_pools(&[&a, &e]);
        assert_eq!(clash, vec![1]);
        assert_eq!(merged, a);
    }

    #[test]
    fn contiguous_window_eviction_avoids_fragmentation_cascade() {
        // 10 contiguous 10 MB chunks filling a 100 MB slab:
        // chunks 0..3 and 6..9 are hot OS frameworks (heat 100), chunks 4..5 are cold (heat 1).
        // Inserting a 20 MB chunk must evict ONLY the 2 adjacent cold chunks (4 & 5), never scattered chunks.
        let mb = 1u64 << 20;
        let occ: Vec<(u64, u64, String)> = (0..10)
            .map(|i| (i * 10 * mb, 10 * mb, format!("chunk-{i}")))
            .collect();
        let heat = |n: &str, _sz: u64| match n {
            "chunk-4" | "chunk-5" => 1.0,
            _ => 100.0,
        };
        let (at, victims) = find_min_heat_contiguous_window(
            &occ,
            20 * mb,
            100 * mb,
            |_| true,
            heat,
            Some(50.0),
        )
        .expect("should find cold 20 MB window");
        assert_eq!(at, 40 * mb);
        assert_eq!(victims, vec![4, 5]);

        // If the only cold chunks are protected (`is_evictable = false`), window must fail when max_avg < 100.
        let blocked = find_min_heat_contiguous_window(
            &occ,
            20 * mb,
            100 * mb,
            |n| n != "chunk-4" && n != "chunk-5",
            heat,
            Some(50.0),
        );
        assert!(blocked.is_none());
    }

    #[test]
    fn process_room_follows_the_translator() {
        // jit.cpp code_cache_mb: clamp(image + 384, 768, 2000)
        assert_eq!(process_room_mb(0), 768);
        assert_eq!(process_room_mb(955), 384);
        assert_eq!(process_room_mb(1736), 264);
        assert_eq!(process_room_mb(1842), 158);
        assert_eq!(process_room_mb(2100), 0);
        assert!(process_room_mb(SLAB_MB - FULL_LIVE_ROOM_MB) >= FULL_LIVE_ROOM_MB);
    }

    #[test]
    fn failed_chunk_is_recorded_and_skipped_until_its_key_changes() {
        let d = std::env::temp_dir().join(format!("aot-failed-test-{}", std::process::id()));
        let p = Paths::new(&d);
        std::fs::create_dir_all(p.chunks()).unwrap();
        write_json(&p.manifest(), &Manifest::default()).unwrap();
        let src = Source { name: "Containers/X/A.app/A".into(), kind: Kind::App, ident: "u.1".into(), addr: 0x2_0000_0000, ranges: vec![], code_bytes: 0 };
        let c = PlanChunk { key: "k1".into(), src, hot: vec![], est_hot: 0, est_full: 0, want: 1 << 20, feature: None, placed_path: None, foreign: false };
        let pl = Plan {
            cfg: Config::default(),
            cache_uuid: String::new(),
            build: 0,
            image_name: "i.aot".into(),
            chunks: vec![c.clone()],
            hot: Hot { blocks: vec![], files: 0, total: 0, live: vec![], sampled: 0 },
        };
        assert_eq!(chunk_state(&p, &p.load_manifest(), &c).0, "missing");
        let why: BTreeMap<String, String> = [(c.src.name.clone(), "entries".to_string())].into();
        record_failed(&p, &pl, std::slice::from_ref(&c.src.name), &why).unwrap();
        let m = p.load_manifest();
        let (state, reasons) = chunk_state(&p, &m, &c);
        assert_eq!(state, "failed");
        assert!(reasons[0].contains("entries") && reasons[1].contains("--force"), "{reasons:?}");
        let st = pl.status(&p);
        assert_eq!((st.failed, st.stale, st.missing), (1, 0, 0));
        // a new key (app rebuilt, translator update) builds it again
        let c2 = PlanChunk { key: "k2".into(), ..c.clone() };
        assert_eq!(chunk_state(&p, &m, &c2).0, "stale");
        // a previous build under the same key is kept, not replaced by the failure
        let mut m = Manifest::default();
        std::fs::write(p.chunks().join("a.aotc"), b"x").unwrap();
        m.chunks.insert(c.src.name.clone(), ChunkRec { name: c.src.name.clone(), key: "k1".into(), file: Some("a.aotc".into()), state: "built".into(), ..Default::default() });
        write_json(&p.manifest(), &m).unwrap();
        record_failed(&p, &pl, std::slice::from_ref(&c.src.name), &why).unwrap();
        assert_eq!(p.load_manifest().chunks[&c.src.name].state, "built");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn host_failures_stay_stale_and_never_shrink_the_image() {
        // the host's errors (a FUSE home where Darling could not bind sockets) are not recorded against the chunk
        assert!(host_error("bind: Invalid cross-device link"));
        assert!(host_error("Error connecting to shellspawn"));
        assert!(!host_error("entries: block 0x1234 out of slot"));
        let names: Vec<String> = (0..20).map(|i| format!("c{i}")).collect();
        let mut why: BTreeMap<String, String> = names.iter().map(|n| (n.clone(), "entries".to_string())).collect();
        why.insert("c0".into(), "socket: Invalid cross-device link".into());
        // two failures among many finished chunks: only the host one is the host's
        let (host, own) = split_host_failures(&names[..2], &why, 500);
        assert_eq!((host, own), (vec!["c0".to_string()], vec!["c1".to_string()]));
        // 20 of 60 tried failed at once: the host's, whatever they say
        let (host, own) = split_host_failures(&names, &why, 40);
        assert_eq!((host.len(), own.len()), (20, 0));
        assert!(shrinks_too_much(1720, 337) && !shrinks_too_much(1720, 1700) && !shrinks_too_much(4, 1));
        assert!(image_coverage_low(337, 1720) && !image_coverage_low(1600, 1720));
        // a record an older update wrote for a host error reads as stale: the next update retries it
        let d = std::env::temp_dir().join(format!("aot-hostfail-test-{}", std::process::id()));
        let p = Paths::new(&d);
        std::fs::create_dir_all(p.chunks()).unwrap();
        let src = Source { name: "/usr/lib/libfoo.dylib".into(), kind: Kind::Cache, ident: "u.1".into(), addr: 0x1_8000_0000, ranges: vec![], code_bytes: 0 };
        let c = PlanChunk { key: "k1".into(), src, hot: vec![], est_hot: 0, est_full: 0, want: 1 << 20, feature: None, placed_path: None, foreign: false };
        let mut m = Manifest::default();
        m.chunks
            .insert(c.src.name.clone(), ChunkRec { name: c.src.name.clone(), key: "k1".into(), state: "failed".into(), error: Some("bind: Invalid cross-device link".into()), ..Default::default() });
        let (state, reasons) = chunk_state(&p, &m, &c);
        assert_eq!(state, "stale", "{reasons:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_key_changed_by_the_translator_alone_reads_as_a_translator_update() {
        // same file, address and codegen, another key: the translator's flags or the host CPU features changed (as
        // every chunk did with a663a2dd). The boot rebuilds on "[translator update" by itself.
        let d = std::env::temp_dir().join(format!("aot-keychg-test-{}", std::process::id()));
        let p = Paths::new(&d);
        std::fs::create_dir_all(p.chunks()).unwrap();
        let src = Source { name: "/usr/lib/libfoo.dylib".into(), kind: Kind::Cache, ident: "u.1".into(), addr: 0x1_8000_0000, ranges: vec![], code_bytes: 0 };
        let c = PlanChunk { key: "k2".into(), src, hot: vec![], est_hot: 0, est_full: 0, want: 1 << 20, feature: None, placed_path: None, foreign: false };
        let mut m = Manifest::default();
        m.chunks.insert(
            c.src.name.clone(),
            ChunkRec {
                name: c.src.name.clone(),
                key: "k1".into(),
                ident: "u.1".into(),
                addr: 0x1_8000_0000,
                codegen: key::codegen(),
                file: Some("a.aotc".into()),
                state: "built".into(),
                ..Default::default()
            },
        );
        let (state, why) = chunk_state(&p, &m, &c);
        assert_eq!(state, "stale");
        assert!(why[0].starts_with("translator update"), "{why:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn evict_past_room_leaves_out_slots_past_the_limit() {
        let d = std::env::temp_dir().join(format!("aot-room-test-{}", std::process::id()));
        let p = Paths::new(&d);
        std::fs::create_dir_all(p.chunks()).unwrap();
        let mut man = Manifest::default();
        let mb = 1u64 << 20;
        // as the 24N120 image of 2026-11-28: B's slot ends past the limit, its code does not; C's code ends at 1842 MB
        for (n, off, size, used) in [("lib/A", 0, 1690 * mb, 1680 * mb), ("lib/B", 1690 * mb, 55 * mb, 48 * mb), ("app/C", 1744 * mb, 171 * mb, 98 * mb)] {
            std::fs::write(p.chunks().join(format!("{}.chunk", n.replace('/', "_"))), b"x").unwrap();
            man.chunks
                .insert(n.into(), ChunkRec { name: n.into(), slot_off: off, slot_size: size, used, file: Some(format!("{}.chunk", n.replace('/', "_"))), state: "built".into(), ..Default::default() });
        }
        write_json(&p.manifest(), &man).unwrap();
        assert_eq!(evict_past_room(&p).unwrap(), ["app/C"]);
        let m = p.load_manifest();
        assert_eq!((m.chunks["app/C"].state.as_str(), m.chunks["app/C"].slot_size, m.chunks["app/C"].file.is_none()), ("evicted", 0, true));
        assert_eq!(m.chunks["lib/B"].state, "built");
        assert!(p.aot.join("evicted/app_C.chunk").exists() && !p.chunks().join("app_C.chunk").exists());
        assert!(evict_past_room(&p).unwrap().is_empty());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn config_follows_the_rename_move() {
        let t = std::env::temp_dir().join(format!("x86sim-aot-heal-{}", std::process::id()));
        let new_cache = t.join("cache/x86sim");
        std::fs::create_dir_all(new_cache.join("s15/train5")).unwrap();
        std::fs::create_dir_all(t.join("share/x86sim/var/device-a64-p")).unwrap();
        let c = Config {
            device: Some(t.join("share/x86code/var/device-a64-p")),
            training: vec![t.join("cache/x86code/s15/train5"), t.join("cache/x86code/gone")],
            test_prefix: t.join("cache/x86code/a64testprefix"),
            ..Config::default()
        }
        .healed();
        assert_eq!(c.device, Some(t.join("share/x86sim/var/device-a64-p")));
        assert_eq!(c.training, vec![new_cache.join("s15/train5"), t.join("cache/x86code/gone")]);
        // the prefix itself need not exist (Darling makes it), its directory must
        assert_eq!(c.test_prefix, scratch().join("a64testprefix"));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn chunk_file_hdr168_intact_and_truncated_detection() {
        let d = std::env::temp_dir().join(format!("x86sim-aot-intact-{}", std::process::id()));
        let p = Paths::new(&d);
        std::fs::create_dir_all(p.chunks()).unwrap();
        let good = p.chunks().join("good.aotc");
        // Build a minimal valid HDR=168 (NB=10) A64CK01 chunk: 1 block (24B), 16B code, 8B pool.
        let mut buf = vec![0u8; HDR + 8 + 24 + 16 + 8];
        buf[..8].copy_from_slice(b"A64CK01\0");
        buf[32..40].copy_from_slice(&0x1010u64.to_le_bytes()); // code_size
        buf[40..48].copy_from_slice(&1u64.to_le_bytes()); // n_blocks = 1
        buf[152..160].copy_from_slice(&8u64.to_le_bytes()); // pool_used = 8
        buf[160..168].copy_from_slice(&0u64.to_le_bytes()); // n_links = 0
        buf[HDR..HDR + 8].copy_from_slice(&0x1000u64.to_le_bytes()); // code_off
        std::fs::write(&good, &buf).unwrap();
        assert!(ChunkFile::is_intact(&good));
        let cf = ChunkFile::open(&good).expect("valid HDR=168 chunk");
        assert_eq!(cf.code_off, 0x1000);
        assert_eq!(cf.code_size, 0x1010);
        assert_eq!(cf.pool_used, 8);

        // Truncate by 1 byte -> must fail integrity check and mark chunk stale in chunk_state.
        let bad = p.chunks().join("bad.aotc");
        std::fs::write(&bad, &buf[..buf.len() - 1]).unwrap();
        assert!(!ChunkFile::is_intact(&bad));
        let src = Source { name: "/usr/lib/libfoo.dylib".into(), kind: Kind::Cache, ident: "u.1".into(), addr: 0x1_8000_0000, ranges: vec![], code_bytes: 0 };
        let c = PlanChunk { key: "k1".into(), src, hot: vec![], est_hot: 0, est_full: 0, want: 1 << 20, feature: None, placed_path: None, foreign: false };
        let mut m = Manifest::default();
        m.chunks.insert(c.src.name.clone(), ChunkRec { name: c.src.name.clone(), key: "k1".into(), file: Some("bad.aotc".into()), state: "built".into(), ..Default::default() });
        let (state, why) = chunk_state(&p, &m, &c);
        assert_eq!(state, "stale", "{why:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_min_heat_contiguous_window_avoids_scattered_evictions_and_overflow() {
        let mb = 1u64 << 20;
        let occ = vec![
            (0, 10 * mb, "hot/A".to_string()),
            (10 * mb, 10 * mb, "warm/B".to_string()),
            (20 * mb, 10 * mb, "cold/C".to_string()),
            (30 * mb, 10 * mb, "cold/D".to_string()),
            (u64::MAX - 4096, 8192, "edge/E".to_string()),
        ];
        let heat = |name: &str, _sz: u64| match name {
            "hot/A" => 10.0,
            "warm/B" => 3.0,
            "cold/C" | "cold/D" => 0.1,
            _ => 0.0,
        };
        let (at, victims) = find_min_heat_contiguous_window(
            &occ,
            20 * mb,
            40 * mb,
            |n| n != "edge/E",
            heat,
            Some(1.0),
        )
        .expect("should select contiguous cold/C + cold/D window");
        assert_eq!(at, 20 * mb);
        assert_eq!(victims, vec![2, 3]);

        // Reject when best window's avg heat >= max_avg_heat.
        assert!(find_min_heat_contiguous_window(&occ, 20 * mb, 40 * mb, |n| n != "edge/E", heat, Some(0.05)).is_none());
    }

    #[test]
    fn allocate_app_static_prioritizes_main_exe_and_counts_delta_only() {
        let mb = 1u64 << 20;
        let mut chunks: Vec<PlanChunk> = (0..5)
            .map(|idx| PlanChunk {
                key: format!("fw{idx}"),
                src: Source {
                    name: format!("/var/containers/Bundle/Application/X/Demo.app/Frameworks/Huge{idx}.framework/Huge{idx}"),
                    kind: Kind::App,
                    ident: format!("fw.{idx}"),
                    addr: 0x1000 + (idx as u64) * 0x1000,
                    ranges: vec![],
                    code_bytes: 20 * mb,
                },
                hot: vec![],
                est_hot: 0,
                est_full: 120 * mb,
                want: 0,
                feature: None,
                placed_path: None,
                foreign: false,
            })
            .collect();
        chunks.push(PlanChunk {
            key: "exe".into(),
            src: Source {
                name: "/var/containers/Bundle/Application/X/Demo.app/Demo".into(),
                kind: Kind::App,
                ident: "exe.1".into(),
                addr: 0x10000,
                ranges: vec![],
                code_bytes: 8 * mb,
            },
            hot: vec![(0x10000, 1)],
            est_hot: 16 * mb,
            est_full: 32 * mb,
            want: 0,
            feature: None,
            placed_path: None,
            foreign: false,
        });
        let cfg = Config { budget_mb: 1600, scope: "hot".into(), ..Config::default() };
        allocate(&mut chunks, &cfg);
        let exe = chunks.iter().find(|c| c.key == "exe").unwrap();
        // Main executable is prioritized BEFORE the 5 huge embedded frameworks (which total > APP_STATIC_TOTAL_CAP).
        assert!(exe.want >= 48 * mb, "main exe should get full right-sized static allocation: {}", exe.want);
        assert!(exe.want <= APP_STATIC_CHUNK_CAP);
        // Total static delta granted across all 6 App chunks (subtracting exe's hot baseline) equals APP_STATIC_TOTAL_CAP.
        let hot_baseline = (16 * mb + (16 * mb) / 8 + (64 << 10)).div_ceil(SLOT_ALIGN) * SLOT_ALIGN;
        let fw_sum: u64 = chunks.iter().filter(|c| c.key != "exe").map(|c| c.want).sum();
        let total_delta = fw_sum + exe.want.saturating_sub(hot_baseline);
        assert_eq!(total_delta, APP_STATIC_TOTAL_CAP);
        for fw in chunks.iter().filter(|c| c.key != "exe") {
            assert!(fw.want <= APP_STATIC_CHUNK_CAP);
        }
    }

    #[test]
    fn hot_map_diet_saves_at_least_1_4_gib_on_1_84_gib_image() {
        let mb = 1u64 << 20;
        let total = 1884 * mb; // ~1.84 GiB AOT slab
        let recs = vec![
            ChunkRec { name: "/usr/lib/libobjc.A.dylib".into(), slot_off: 0, used: 90 * mb, state: "built".into(), ..Default::default() },
            ChunkRec { name: "/System/Library/Frameworks/SwiftUI.framework/SwiftUI".into(), slot_off: 90 * mb, used: 150 * mb, state: "built".into(), ..Default::default() },
            ChunkRec { name: "/System/Library/Frameworks/SwiftUI.framework/SwiftUI#cold".into(), slot_off: 256 * mb, used: 900 * mb, state: "built".into(), ..Default::default() },
            ChunkRec { name: "/System/Library/Frameworks/WebCore.framework/WebCore#cold".into(), slot_off: 1156 * mb, used: 728 * mb, state: "built".into(), ..Default::default() },
        ];
        let meta = compute_hot_map_meta(&recs, total, HOT_MAP_DEFAULT_CAP_BYTES);
        assert_eq!(meta.hot_bytes, 240 * mb);
        assert_eq!(meta.chunks_in_hot, 2);
        assert_eq!(meta.total_chunks, 4);
        assert!(meta.saved_tmpfs_bytes >= 1434 * mb, "expected >=1.4 GiB tmpfs savings, got {} MiB", meta.saved_tmpfs_bytes >> 20);
        // Verify JSON serialization matches what a64hugecopy.c parses ("hot_bytes":...).
        let js = serde_json::to_string(&meta).unwrap();
        assert!(js.contains("\"hot_bytes\":251658240"), "{js}");
    }
}
