//! Cache keys. Mirrors linux/arm64jit/jitcache.cpp: the image is `<cache uuid>-<build>.aot` with
//! build = CODEGEN_VERSION | code-shaping flags << 16 | (FNV-1a(placement.txt) ^ host_feature_hash()) << 32. A
//! chunk's key covers only what its translated code depends on: the library's identity (UUID or size+mtime), its load
//! address, CODEGEN_VERSION, the flags and the host CPU's features. libarm64jit's build-id is not part of either: a translator rebuild that leaves codegen alone keeps
//! everything.
use std::path::{Path, PathBuf};

/// Fallback only: kCodegenVersion when neither the installed libarm64jit.so nor jitcache.cpp can be read. Everything
/// asks `codegen()`, which reads the value from the translator itself, so a launcher built against an older value can't
/// disagree with the builder (it once showed 0x16 parts as stale while the builder and the image were 0x17).
pub const CODEGEN_VERSION: u64 = 0x61;
/// fuse_svc (bit 16), inline objc (bit 17), and Apple timebase (bit 18) are all default ON in
/// linux/arm64jit/jitcache.cpp (`g_build = kCodegenVersion | on(FUSE_SVC, true)<<16 |
/// on(INLINE_OBJC, true)<<17 | timebase_apple()<<18 ...`); strict exclusive monitor (bit 19)
/// and inline memory address check (bit 20, X86SIM_A64_MEMCHECK=1) are default off.
pub const FLAGS: u64 = 0x7 << 16;
/// Bit masks mirrored byte-for-byte with `engine/linux/arm64jit/build_id.h` (strictly disjoint across 0..63).
pub const MASK_CODEGEN: u64 = 0x0000_FFFF;
pub const BIT_FUSE_SVC: u64 = 1 << 16;
pub const BIT_INLINE_OBJC: u64 = 1 << 17;
pub const BIT_TIMEBASE_APPLE: u64 = 1 << 18;
pub const BIT_STRICT_MONITOR: u64 = 1 << 19;
pub const BIT_MEMCHECK: u64 = 1 << 20;
pub const MASK_DEVICE_CONF: u64 = 0x7F << 21; // bits 21..=27 (7 bits)
pub const BIT_TBI_ADAPTIVE: u64 = 1 << 28;
pub const BIT_SWIFT_ARC: u64 = 1 << 29;
pub const BIT_INLINE_MEM_OFF: u64 = 1 << 30;
pub const BIT_INLINE_ARC_OFF: u64 = 1 << 31;
pub const MASK_HIGH_HASH: u64 = 0xFFFF_FFFF_0000_0000;

/// FLAGS plus the code-shaping flags set in the environment (inherited by the builder): mirrors
/// `engine/linux/arm64jit/build_id.h` identically with bitwise OR across disjoint bits so the
/// assembled `<uuid>-<build>.aot` image name always matches `libarm64jit.so` and `a64-aot-elf`.
pub fn flags() -> u64 {
    let env_on = |k: &str, dflt: bool| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim() == "1")
            .unwrap_or(dflt)
    };
    let timebase_apple = std::env::var("X86SIM_A64_TIMEBASE")
        .ok()
        .map(|v| v.trim() != "ns")
        .unwrap_or(true);
    let mut f = 0u64;
    if env_on("X86SIM_A64_FUSE_SVC", true) {
        f |= BIT_FUSE_SVC;
    }
    if env_on("X86SIM_A64_INLINE_OBJC", true) {
        f |= BIT_INLINE_OBJC;
    }
    if timebase_apple {
        f |= BIT_TIMEBASE_APPLE;
    }
    if env_on("X86SIM_A64_STRICT_MONITOR", false) {
        f |= BIT_STRICT_MONITOR;
    }
    if env_on("X86SIM_A64_MEMCHECK", false) {
        f |= BIT_MEMCHECK;
    }
    if env_on("X86SIM_A64_TBI_ADAPTIVE", false) {
        f |= BIT_TBI_ADAPTIVE;
    }
    if env_on("X86SIM_A64_SWIFT_ARC", false) {
        f |= BIT_SWIFT_ARC;
    }
    if !env_on("X86SIM_A64_INLINE_MEM", true) {
        f |= BIT_INLINE_MEM_OFF;
    }
    if !env_on("X86SIM_A64_INLINE_ARC", true) {
        f |= BIT_INLINE_ARC_OFF;
    }
    f
}

/// What the cache keys hold (jitcache.cpp `x86sim_a64_key_scheme`): 1 codegen, code-shaping flags and placement table;
/// 2 also the host CPU's features (host_feature_hash). build_id and chunk_key below build scheme-2 keys, so a translator
/// of another scheme never finds an image or chunk this program names.
pub const KEY_SCHEME: u64 = 2;

/// The installed translator (what boots and what the builder runs).
pub fn translator() -> PathBuf {
    crate::aot::repo_root().join("darling-prefix/libexec/darling/usr/libexec/darling/libarm64jit.so")
}

/// Where the codegen version came from, for status lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, schemars::JsonSchema)]
pub enum CodegenSource {
    /// read from the installed libarm64jit.so (its g_build's initial value)
    #[default]
    Translator,
    /// kCodegenVersion in linux/arm64jit/jitcache.cpp (no readable translator)
    Source,
    /// compiled into this program
    Builtin,
}

/// What the installed translator is, read from its symbol table (never run: it is the library every phone process
/// loads). None fields: not readable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranslatorFacts {
    /// kCodegenVersion (g_build's initial value)
    pub codegen: Option<u64>,
    /// x86sim_a64_key_scheme; for a library from before that symbol, 2 when it has Jit::HostFeatures (a663a2dd put the
    /// host features in the key and added that function), else 1
    pub key_scheme: Option<u64>,
}

/// `x86sim aot translator --json`: can the installed translator use this checkout's pre-translated images
#[derive(Debug, Clone, Default, serde::Serialize, schemars::JsonSchema)]
pub struct TranslatorCheck {
    pub schema: crate::json::Schema<1>,
    /// the translator library
    pub path: std::path::PathBuf,
    /// its kCodegenVersion
    pub codegen: Option<u64>,
    /// what it puts in a cache key, and what this program's images hold
    pub key_scheme: Option<u64>,
    pub expected_key_scheme: u64,
    pub usable: bool,
    /// why not, with the fix
    pub mismatch: Option<String>,
    /// it is older than the checkout's source (a note: it still uses its own images)
    pub behind: Option<String>,
}

pub fn translator_check() -> TranslatorCheck {
    let (f, mismatch) = (translator_facts(), translator_mismatch());
    TranslatorCheck {
        path: translator(),
        codegen: f.codegen,
        key_scheme: f.key_scheme,
        expected_key_scheme: KEY_SCHEME,
        usable: mismatch.is_none(),
        mismatch,
        behind: translator_behind_source(),
        ..Default::default()
    }
}

/// The installed translator's facts, re-read when the file changes (size, mtime, inode).
pub fn translator_facts() -> TranslatorFacts {
    use std::os::unix::fs::MetadataExt;
    type Cached = (PathBuf, (u64, i64, u64), TranslatorFacts);
    static CACHE: std::sync::Mutex<Option<Cached>> = std::sync::Mutex::new(None);
    let so = translator();
    let stamp = std::fs::metadata(&so).map(|m| (m.size(), m.mtime(), m.ino())).unwrap_or_default();
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((p, s, f)) = c.as_ref() {
        if *p == so && *s == stamp {
            return f.clone();
        }
    }
    let f = read_facts(&so);
    *c = Some((so, stamp, f.clone()));
    f
}

pub fn read_facts(so: &Path) -> TranslatorFacts {
    const G_BUILD: &[u8] = b"_ZN3a6412_GLOBAL__N_17g_buildE";
    const SCHEME: &[u8] = b"x86sim_a64_key_scheme";
    const HOST_FEATURES: &[u8] = b"_ZN8Dynarmic3A643Jit12HostFeaturesEv";
    let Some(syms) = elf_symbols(so, &[G_BUILD, SCHEME, HOST_FEATURES]) else { return TranslatorFacts::default() };
    let get = |n: &[u8]| syms.iter().find(|s| s.0 == n).map(|s| s.1);
    let key_scheme = match get(SCHEME) {
        Some(Some(v)) => Some(v),
        Some(None) => None,
        None => Some(if get(HOST_FEATURES).is_some() { 2 } else { 1 }),
    };
    TranslatorFacts { codegen: get(G_BUILD).flatten().map(|v| v & 0xffff), key_scheme }
}

/// kCodegenVersion of the installed translator. Read from libarm64jit.so's `g_build` (initialised to
/// kCodegenVersion in .data); re-read when the file changes. Falls back to jitcache.cpp, then the compiled value.
pub fn codegen() -> u64 {
    codegen_info().0
}

pub fn codegen_info() -> (u64, CodegenSource) {
    match translator_facts().codegen {
        Some(v) => (v, CodegenSource::Translator),
        None => match source_codegen() {
            Some(v) => (v, CodegenSource::Source),
            None => (CODEGEN_VERSION, CodegenSource::Builtin),
        },
    }
}

/// Why the installed translator can't use the images and chunks this program names (None: it can, or there is no
/// readable translator: no phone boots then anyway). One line, with the fix.
pub fn translator_mismatch() -> Option<String> {
    mismatch_of(&translator_facts())
}

pub fn mismatch_of(f: &TranslatorFacts) -> Option<String> {
    let s = f.key_scheme?;
    if s < KEY_SCHEME {
        Some(format!(
            "installed translator is older than the image (its cache key {}): phones can't use it; reinstall with linux/arm64jit/install.sh",
            if s < 2 { "has no host CPU features" } else { "is an older kind" }
        ))
    } else if s > KEY_SCHEME {
        Some(format!("installed translator is newer than x86sim-aot (cache key kind {s}, this one knows {KEY_SCHEME}): phones can't use the image; rebuild tools/launcher (cargo build --release)"))
    } else {
        None
    }
}

/// The installed translator's codegen is older than the source's (linux/arm64jit/jitcache.cpp, in a checkout): it works
/// with the images it builds, but isn't what the checkout would build. None: same, newer, or not known.
pub fn translator_behind_source() -> Option<String> {
    behind_of(translator_facts().codegen, source_codegen())
}

pub fn behind_of(installed: Option<u64>, source: Option<u64>) -> Option<String> {
    let (i, s) = (installed?, source?);
    (i < s).then(|| format!("installed translator (codegen {i:#x}) is older than the source ({s:#x}): reinstall with linux/arm64jit/install.sh"))
}

fn source_codegen() -> Option<u64> {
    let s = std::fs::read_to_string(crate::aot::repo_root().join("linux/arm64jit/jitcache.cpp")).ok()?;
    let l = s.lines().find(|l| l.trim_start().starts_with("constexpr u64 kCodegenVersion"))?;
    let v = l.split('=').nth(1)?.split(';').next()?.trim().trim_end_matches("ull").trim_end_matches("ULL");
    u64::from_str_radix(v.trim_start_matches("0x"), 16).ok().map(|v| v & 0xffff)
}

/// The named symbols of an ELF64 little-endian file (.symtab and .dynsym), each with its initial 8-byte value (None in
/// .bss or past the file). None: not such a file.
fn elf_symbols(path: &Path, names: &[&[u8]]) -> Option<Vec<(Vec<u8>, Option<u64>)>> {
    let f = std::fs::File::open(path).ok()?;
    let b = unsafe { memmap2::Mmap::map(&f).ok()? };
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return None;
    }
    let u16_at = |o: usize| -> Option<u64> { Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as u64) };
    let u32_at = |o: usize| -> Option<u64> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as u64) };
    let u64_at = |o: usize| -> Option<u64> { Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?)) };
    let (shoff, shentsize, shnum) = (u64_at(0x28)? as usize, u16_at(0x3a)? as usize, u16_at(0x3c)? as usize);
    // (type, addr, offset, size, link, entsize)
    let sh = |i: usize| -> Option<(u64, u64, u64, u64, u64, u64)> {
        let o = shoff + i * shentsize;
        Some((u32_at(o + 4)?, u64_at(o + 0x10)?, u64_at(o + 0x18)?, u64_at(o + 0x20)?, u32_at(o + 0x28)?, u64_at(o + 0x38)?))
    };
    let mut out: Vec<(Vec<u8>, Option<u64>)> = vec![];
    for i in 0..shnum {
        let (ty, _, off, size, link, ent) = sh(i)?;
        if !(ty == 2 || ty == 11) || ent < 24 {
            continue; // SHT_SYMTAB, SHT_DYNSYM
        }
        let (_, _, stroff, strsize, _, _) = sh(link as usize)?;
        let strtab = b.get(stroff as usize..(stroff + strsize) as usize)?;
        for k in 0..(size / ent) as usize {
            let o = off as usize + k * ent as usize;
            let name = strtab.get(u32_at(o)? as usize..)?.split(|&c| c == 0).next()?;
            if !names.contains(&name) || out.iter().any(|s| s.0 == name) {
                continue;
            }
            let shndx = u16_at(o + 6)? as usize;
            if shndx == 0 {
                continue; // undefined (imported)
            }
            let value = u64_at(o + 8)?;
            let init = sh(shndx).filter(|s| s.0 != 8 && value >= s.1).and_then(|(_, saddr, soff, _, _, _)| u64_at((soff + value - saddr) as usize));
            out.push((name.to_vec(), init));
        }
    }
    Some(out)
}

pub struct Fnv64(u64);
impl Fnv64 {
    pub fn new() -> Self {
        Fnv64(0xcbf2_9ce4_8422_2325)
    }
    pub fn bytes(&mut self, b: &[u8]) {
        for &c in b {
            self.0 = (self.0 ^ c as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
        self.bytes(&[0]);
    }
    pub fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
    pub fn finish(&self) -> u64 {
        self.0
    }
}

impl Default for Fnv64 {
    fn default() -> Self {
        Self::new()
    }
}

/// FNV-1a (32-bit)
fn fnv32(b: &[u8]) -> u32 {
    b.iter().fold(2_166_136_261, |h: u32, &c| (h ^ c as u32).wrapping_mul(16_777_619))
}

/// libarm64jit's placement_load hash: FNV-1a (32-bit) over every byte of placement.txt; 0 without a usable table.
pub fn placement_hash(path: &Path) -> u32 {
    let Ok(b) = std::fs::read(path) else { return 0 };
    if crate::discover::read_placement(path).is_empty() {
        return 0;
    }
    fnv32(&b)
}

pub fn build_id(placement: &Path) -> u64 {
    codegen() | flags() | ((placement_hash(placement) ^ host_feature_hash()) as u64) << 32
}

/// The host CPU features dynarmic's emitter uses, as its GetHostFeatures (backend/x64/block_of_code.cpp, Xbyak's Cpu)
/// reports them: bit k is HostFeature's bit k (host_feature.h). Code translated with a feature dies of SIGILL on a CPU
/// without it, so the features are part of every key (jitcache.cpp host_feature_hash).
pub fn host_features() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // Xbyak::util::Cpu's conditions (externals/xbyak/xbyak/xbyak_util.h), read the same way from CPUID
        use std::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
        let bit = |r: u32, k: u32| r >> k & 1 != 0;
        let l0 = __cpuid(0);
        let amd = [l0.ebx, l0.edx, l0.ecx] == [0x6874_7541, 0x6974_6e65, 0x444d_4163]; // "AuthenticAMD"
        let ext = __cpuid(0x8000_0000).eax >= 0x8000_0001 && bit(__cpuid(0x8000_0001).ecx, 5); // LZCNT
        let l1 = __cpuid(1);
        let (mut avx, mut fma, mut avx512) = (false, false, None);
        if bit(l1.ecx, 27) {
            // OSXSAVE: XCR0[2:1] = 11b for AVX / FMA, XCR0[7:5] = 111b for AVX-512
            let xcr0 = unsafe { _xgetbv(0) };
            if xcr0 & 6 == 6 {
                fma = bit(l1.ecx, 12);
                avx = bit(l1.ecx, 28);
                if (xcr0 >> 5) & 7 == 7 {
                    let l7 = __cpuid_count(7, 0);
                    if bit(l7.ebx, 16) {
                        avx512 = Some(l7);
                    }
                }
            }
        }
        let l7 = if l0.eax >= 7 { Some(__cpuid_count(7, 0)) } else { None };
        let l7b = |k| l7.is_some_and(|r| bit(r.ebx, k));
        let l7c = |k| l7.is_some_and(|r| bit(r.ecx, k));
        let a5b = |k| avx512.is_some_and(|r| bit(r.ebx, k));
        let a5c = |k| avx512.is_some_and(|r| bit(r.ecx, k));
        let bmi2 = l7b(8);
        // HostFeature's bits 0..=22 in order (host_feature.h)
        let bits = [
            bit(l1.ecx, 9),   // SSSE3
            bit(l1.ecx, 19),  // SSE41
            bit(l1.ecx, 20),  // SSE42
            avx,              // AVX
            avx && l7b(5),    // AVX2
            avx512.is_some(), // AVX512F
            a5b(28),          // AVX512CD
            a5b(31),          // AVX512VL
            a5b(30),          // AVX512BW
            a5b(17),          // AVX512DQ
            a5c(12),          // AVX512BITALG
            a5c(1),           // AVX512VBMI
            bit(l1.ecx, 1),   // PCLMULQDQ
            bit(l1.ecx, 29),  // F16C
            fma,              // FMA
            bit(l1.ecx, 25),  // AES
            l7b(29),          // SHA
            bit(l1.ecx, 23),  // POPCNT
            l7b(3),           // BMI1
            bmi2,             // BMI2
            ext,              // LZCNT
            l7c(8),           // GFNI
            // FastBMI2: dynarmic takes BMI2 as fast except on AMD before Zen 3 (family base + extended < 0x19)
            bmi2 && (!amd || ((l1.eax >> 8) & 0xf) + ((l1.eax >> 20) & 0xff) >= 0x19),
        ];
        bits.iter().enumerate().fold(0u64, |m, (k, &on)| m | (on as u64) << k)
    }
    #[cfg(not(target_arch = "x86_64"))]
    0
}

/// FNV-1a (32-bit) over host_features()' 8 bytes, little-endian: jitcache.cpp's host_feature_hash.
pub fn host_feature_hash() -> u32 {
    fnv32(&host_features().to_le_bytes())
}

pub fn image_name(cache_uuid: &str, build: u64) -> String {
    format!("{cache_uuid}-{build:016x}.aot")
}

pub fn chunk_key(name: &str, ident: &str, addr: u64) -> String {
    let mut h = Fnv64::new();
    h.str(name);
    h.str(ident);
    h.u64(addr);
    h.u64(codegen());
    h.u64(flags());
    h.u64(host_features());
    format!("{:016x}", h.finish())
}

pub fn name_id(name: &str) -> String {
    let mut h = Fnv64::new();
    h.str(name);
    let base = name.rsplit('/').next().unwrap_or(name);
    let clean: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).take(40).collect();
    format!("{clean}.{:08x}", h.finish() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_features_follow_dynarmic_rules() {
        let m = host_features();
        // FastBMI2 (22) only with BMI2 (19); every AVX-512 part (6..=11) only with AVX512F (5); AVX2 (4) only with AVX (3)
        assert!(m & 1 << 22 == 0 || m & 1 << 19 != 0);
        assert!(m & 0xfc0 == 0 || m & 1 << 5 != 0);
        assert!(m & 1 << 4 == 0 || m & 1 << 3 != 0);
        assert_eq!(m >> 23, 0);
    }

    /// A minimal ELF64 with a .symtab: each (name, value) is an 8-byte object in .data (value Some) or .bss (None).
    fn fake_elf(syms: &[(&str, Option<u64>)]) -> Vec<u8> {
        let (data_addr, bss_addr) = (0x1000u64, 0x8000u64);
        let mut data = vec![];
        let mut strtab = vec![0u8];
        let mut symtab = vec![0u8; 24]; // the null symbol
        let mut nbss = 0u64;
        for (name, v) in syms {
            let name_off = strtab.len() as u32;
            strtab.extend_from_slice(name.as_bytes());
            strtab.push(0);
            let (shndx, value) = match v {
                Some(v) => {
                    let a = data_addr + data.len() as u64;
                    data.extend_from_slice(&v.to_le_bytes());
                    (1u16, a)
                }
                None => {
                    nbss += 8;
                    (2u16, bss_addr + nbss - 8)
                }
            };
            symtab.extend_from_slice(&name_off.to_le_bytes());
            symtab.extend_from_slice(&[0x11, 0]); // STB_GLOBAL, STT_OBJECT
            symtab.extend_from_slice(&shndx.to_le_bytes());
            symtab.extend_from_slice(&value.to_le_bytes());
            symtab.extend_from_slice(&8u64.to_le_bytes());
        }
        let mut f = vec![0u8; 64];
        let data_off = f.len() as u64;
        f.extend_from_slice(&data);
        let str_off = f.len() as u64;
        f.extend_from_slice(&strtab);
        while !f.len().is_multiple_of(8) {
            f.push(0);
        }
        let sym_off = f.len() as u64;
        f.extend_from_slice(&symtab);
        let shoff = f.len() as u64;
        // (type, addr, offset, size, link, entsize)
        let shdrs: [(u32, u64, u64, u64, u32, u64); 5] = [
            (0, 0, 0, 0, 0, 0),
            (1, data_addr, data_off, data.len() as u64, 0, 0),
            (8, bss_addr, 0, nbss, 0, 0),
            (3, 0, str_off, strtab.len() as u64, 0, 0),
            (2, 0, sym_off, symtab.len() as u64, 3, 24),
        ];
        for (ty, addr, off, size, link, ent) in shdrs {
            let mut h = vec![0u8; 64];
            h[4..8].copy_from_slice(&ty.to_le_bytes());
            h[0x10..0x18].copy_from_slice(&addr.to_le_bytes());
            h[0x18..0x20].copy_from_slice(&off.to_le_bytes());
            h[0x20..0x28].copy_from_slice(&size.to_le_bytes());
            h[0x28..0x2c].copy_from_slice(&link.to_le_bytes());
            h[0x38..0x40].copy_from_slice(&ent.to_le_bytes());
            f.extend_from_slice(&h);
        }
        f[..4].copy_from_slice(b"\x7fELF");
        f[4] = 2; // ELFCLASS64
        f[5] = 1; // little-endian
        f[0x28..0x30].copy_from_slice(&shoff.to_le_bytes());
        f[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        f[0x3c..0x3e].copy_from_slice(&5u16.to_le_bytes());
        f
    }

    fn facts_of(syms: &[(&str, Option<u64>)]) -> TranslatorFacts {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("x86sim-key-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let so = dir.join("libarm64jit.so");
        std::fs::write(&so, fake_elf(syms)).unwrap();
        let f = read_facts(&so);
        let _ = std::fs::remove_dir_all(&dir);
        f
    }

    const G_BUILD: &str = "_ZN3a6412_GLOBAL__N_17g_buildE";
    const HOST_FEATURES: &str = "_ZN8Dynarmic3A643Jit12HostFeaturesEv";

    #[test]
    fn translator_before_host_features_is_a_mismatch() {
        // 2026-12-01: main's install predated a663a2dd (codegen 0x43, no Jit::HostFeatures): no phone found the image
        let f = facts_of(&[(G_BUILD, Some(0x43))]);
        assert_eq!(f, TranslatorFacts { codegen: Some(0x43), key_scheme: Some(1) });
        let m = mismatch_of(&f).expect("a scheme-1 translator can't use scheme-2 images");
        assert!(m.contains("older than the image") && m.contains("linux/arm64jit/install.sh"), "{m}");
    }

    #[test]
    fn translator_with_host_features_but_no_marker_matches() {
        // built between a663a2dd and the marker: Jit::HostFeatures is there, so its keys hold the features
        let f = facts_of(&[(G_BUILD, Some(0x46)), (HOST_FEATURES, Some(0xc3))]);
        assert_eq!(f.key_scheme, Some(2));
        assert_eq!(mismatch_of(&f), None);
    }

    #[test]
    fn marker_wins_and_newer_scheme_is_a_mismatch() {
        let f = facts_of(&[(G_BUILD, Some(0x10046)), ("x86sim_a64_key_scheme", Some(KEY_SCHEME))]);
        assert_eq!(f, TranslatorFacts { codegen: Some(0x46), key_scheme: Some(KEY_SCHEME) });
        assert_eq!(mismatch_of(&f), None);
        // the marker says 1 even with Jit::HostFeatures present: the marker is the library's own word
        assert_eq!(facts_of(&[("x86sim_a64_key_scheme", Some(1)), (HOST_FEATURES, Some(1))]).key_scheme, Some(1));
        let newer = facts_of(&[("x86sim_a64_key_scheme", Some(KEY_SCHEME + 1))]);
        assert!(mismatch_of(&newer).is_some_and(|m| m.contains("newer than x86sim-aot")));
    }

    #[test]
    fn unreadable_translator_is_no_mismatch() {
        // no translator (or not ELF): nothing to compare; Darling's setup check covers a missing install
        assert_eq!(read_facts(Path::new("/nonexistent/libarm64jit.so")), TranslatorFacts::default());
        assert_eq!(mismatch_of(&TranslatorFacts::default()), None);
        // the marker in .bss (no initial value): not known, not a mismatch
        assert_eq!(mismatch_of(&facts_of(&[("x86sim_a64_key_scheme", None)])), None);
    }

    #[test]
    fn behind_source_only_when_older() {
        assert!(behind_of(Some(0x43), Some(0x46)).is_some_and(|m| m.contains("0x43") && m.contains("0x46")));
        assert_eq!(behind_of(Some(0x46), Some(0x46)), None);
        assert_eq!(behind_of(Some(0x47), Some(0x46)), None);
        assert_eq!(behind_of(None, Some(0x46)), None);
        assert_eq!(behind_of(Some(0x43), None), None);
    }

    #[test]
    fn feature_hash_is_fnv1a_of_the_mask() {
        // jitcache.cpp's host_feature_hash: FNV-1a (32-bit) over the mask's 8 little-endian bytes
        let mut h: u32 = 2_166_136_261;
        for c in host_features().to_le_bytes() {
            h = (h ^ c as u32).wrapping_mul(16_777_619);
        }
        assert_eq!(host_feature_hash(), h);
    }

    #[test]
    fn codegen_0x61_invalidates_older_0x60_images_and_bits_are_disjoint() {
        assert_eq!(CODEGEN_VERSION, 0x61);
        assert!(behind_of(Some(0x60), Some(CODEGEN_VERSION)).is_some_and(|m| m.contains("0x60") && m.contains("0x61")));
        assert_eq!(behind_of(Some(0x61), Some(CODEGEN_VERSION)), None);
        let old_img = image_name("00112233445566778899aabbccddeeff", 0x60 | FLAGS);
        let new_img = image_name("00112233445566778899aabbccddeeff", 0x61 | FLAGS);
        assert_ne!(old_img, new_img);

        // H3: verify EVERY build_id field across all 64 bits is strictly disjoint with zero collision!
        let masks = [
            MASK_CODEGEN,
            BIT_FUSE_SVC,
            BIT_INLINE_OBJC,
            BIT_TIMEBASE_APPLE,
            BIT_STRICT_MONITOR,
            BIT_MEMCHECK,
            MASK_DEVICE_CONF,
            BIT_TBI_ADAPTIVE,
            BIT_SWIFT_ARC,
            BIT_INLINE_MEM_OFF,
            BIT_INLINE_ARC_OFF,
            MASK_HIGH_HASH,
        ];
        let mut union = 0u64;
        for m in masks {
            assert_eq!(union & m, 0, "build_id bit mask overlap detected for {m:#018x}");
            union |= m;
        }
        assert_eq!(union, u64::MAX);
    }
}
