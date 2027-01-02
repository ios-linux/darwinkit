//! Wave S / E7 Tier-1 CPU-independent SPIR-V cache and `DKSV` direct SPIR-V loader (`E13` bridge).
//!
//! Two complementary capabilities live here:
//! 1. **Exact Seam A `MTLB` + `DKSV` loader** for `darwinkit-metalc`:
//!    Parses `DKSV` envelopes embedded inside spec-valid `MTLB` bitcode/payload sections (or raw
//!    `DKSV` streams) so `LIB_NEW` consumes precompiled SPIR-V directly without invoking
//!    `metal2vulkan` AIR bitcode decoding/lowering.
//!    Exact `DKSV` wire envelope (little-endian):
//!    - `[0..4]`: `magic: [u8; 4] = *b"DKSV"`
//!    - `[4..8]`: `version: u32 = 1`
//!    - `[8..12]`: `entry_len: u32`
//!    - `[12]`: `stage: u8` (`0 = vertex`, `1 = fragment`, `2 = compute`)
//!    - `[13..16]`: `reserved: [u8; 3]`
//!    - `[16..20]`: `spirv_byte_len: u32` (non-zero multiple of 4, >= 20)
//!    - `[20 .. 20 + entry_len]`: UTF-8 `entry_name`
//!    - `[20 + entry_len .. 20 + entry_len + spirv_byte_len]`: validated SPIR-V bytes starting
//!      with LE magic `0x07230203` (`[0x03, 0x02, 0x23, 0x07]`)
//! 2. **Tier-1 CPU-independent SPIR-V disk cache (`SpirvCache`)**:
//!    Keyed purely by `(metal_lib_sha256, entry_point, stage, specialization_constants_sha256)` —
//!    completely independent of host CPU ISA SKU (AVX2 vs AVX-512 vs ARM64) and Mesa / Vulkan
//!    driver versions, so cached SPIR-V survives Mesa upgrades and transfers across CI runners.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// Exact Seam A `DKSV` envelope magic bytes.
pub const DKSV_MAGIC: [u8; 4] = *b"DKSV";
/// Exact Seam A `DKSV` envelope version.
pub const DKSV_VERSION: u32 = 1;
/// Exact Seam A fixed `DKSV` header length in bytes (20 bytes).
pub const DKSV_HEADER_LEN: usize = 20;
/// Little-endian SPIR-V magic word `0x07230203`.
pub const SPIRV_MAGIC_U32: u32 = 0x0723_0203;
/// Little-endian SPIR-V magic bytes `[0x03, 0x02, 0x23, 0x07]`.
pub const SPIRV_MAGIC_LE: [u8; 4] = [0x03, 0x02, 0x23, 0x07];
/// Standard Apple `MTLB` container magic bytes.
pub const MTLB_MAGIC: [u8; 4] = *b"MTLB";
/// Standard Apple `MTLB` header size (`0x58` bytes).
pub const MTLB_HEADER_LEN: usize = 0x58;

const SPVC_MAGIC: [u8; 4] = *b"SPVC";
const SPVC_VERSION: u32 = 1;
const SPVC_HEADER_LEN: usize = 4 + 4 + 32 + 4 + 32; // 76 bytes
const MAX_DKSV_ENTRY_NAME_LEN: usize = 4096;
const MAX_DKSV_SPIRV_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_SPIRV_CACHE_MAX_BYTES: u64 = 128 << 20;
const BUDGET_CHECK_STORE_INTERVAL: u64 = 32;
const BUDGET_CHECK_BYTE_INTERVAL: u64 = 8 << 20;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependencies for --locked CI)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming SHA-256 hasher (FIPS 180-4) using zero external dependencies.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..(i + 1) * 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
}

/// Computes SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

/// Formats a 32-byte digest as 64 lowercase hexadecimal characters.
pub fn hex32(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// Exact Seam A DKSV & MTLB+DKSV direct SPIR-V container parser / encoder
// ---------------------------------------------------------------------------

/// Shader stage encoded in a `DKSV` envelope (`0 = vertex`, `1 = fragment`, `2 = compute`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DksvStage {
    Vertex = 0,
    Fragment = 1,
    Compute = 2,
}

impl DksvStage {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Vertex),
            1 => Some(Self::Fragment),
            2 => Some(Self::Compute),
            _ => None,
        }
    }

    /// Maps to `MTLFunctionType` (`Vertex=1, Fragment=2, Kernel=3`) used by `LIB_NEW` / `FUNC_NEW`.
    pub const fn to_metal_function_type(self) -> u32 {
        match self {
            Self::Vertex => 1,
            Self::Fragment => 2,
            Self::Compute => 3,
        }
    }

    /// Maps to `MTLB` `TYPE` tag byte (`0=Vertex, 1=Fragment, 2=Kernel`).
    #[allow(dead_code)]
    pub const fn to_mtlb_type_tag(self) -> u8 {
        match self {
            Self::Vertex => 0,
            Self::Fragment => 1,
            Self::Compute => 2,
        }
    }
}

/// One precompiled SPIR-V entry point extracted from a `DKSV` envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DksvModule {
    pub entry_name: String,
    pub stage: DksvStage,
    pub spirv_words: Vec<u32>,
    pub spirv_bytes: Vec<u8>,
}

/// A parsed `DKSV` library (either from an `MTLB` container or a standalone `DKSV` stream).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DksvLibrary {
    pub modules: Vec<DksvModule>,
}

impl DksvLibrary {
    pub fn function(&self, name: &str) -> Option<&DksvModule> {
        self.modules.iter().find(|m| m.entry_name == name)
    }
}

/// Validates a little-endian SPIR-V binary byte slice and decodes it to `Vec<u32>` words.
/// Checks: non-empty, >= 20 bytes (5-word SPIR-V header), multiple of 4, LE magic `0x07230203`,
/// non-zero ID bound, and structural instruction word-count framing across the entire stream.
pub fn validate_and_decode_spirv(bytes: &[u8]) -> Result<Vec<u32>, String> {
    if bytes.len() < 20 {
        return Err(format!("SPIR-V too short ({} bytes < 20-byte header)", bytes.len()));
    }
    if bytes.len() > MAX_DKSV_SPIRV_BYTES {
        return Err(format!("SPIR-V exceeds maximum allowed size ({} bytes)", bytes.len()));
    }
    if bytes.len() % 4 != 0 {
        return Err(format!("SPIR-V byte length {} is not a multiple of 4", bytes.len()));
    }
    if bytes[..4] != SPIRV_MAGIC_LE {
        return Err(format!(
            "invalid SPIR-V magic {:02x}{:02x}{:02x}{:02x} (expected 03022307)",
            bytes[0], bytes[1], bytes[2], bytes[3]
        ));
    }
    let mut words = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        words.push(u32::from_le_bytes(chunk.try_into().unwrap()));
    }
    validate_spirv_words(&words)?;
    Ok(words)
}

/// Structurally validates a SPIR-V word stream (header + instruction word-count framing).
pub fn validate_spirv_words(words: &[u32]) -> Result<(), String> {
    if words.len() < 5 {
        return Err(format!("SPIR-V word count {} < 5", words.len()));
    }
    if words[0] != SPIRV_MAGIC_U32 {
        return Err(format!("invalid SPIR-V magic {:#010x}", words[0]));
    }
    let version = words[1];
    let major = (version >> 16) & 0xff;
    let minor = (version >> 8) & 0xff;
    if major != 1 || minor > 6 || (version & 0xff00_00ff) != 0 {
        return Err(format!("unsupported SPIR-V version {major}.{minor} ({version:#010x})"));
    }
    if words[3] == 0 {
        return Err("SPIR-V header has zero ID bound".into());
    }
    if words[4] != 0 {
        return Err(format!("SPIR-V header reserved schema word must be 0 (got {})", words[4]));
    }
    // Walk instruction framing from word 5 to EOF to ensure zero truncated or 0-length opcodes.
    let mut idx = 5usize;
    while idx < words.len() {
        let word_count = (words[idx] >> 16) as usize;
        if word_count == 0 {
            return Err(format!("SPIR-V instruction at word {idx} has word_count == 0"));
        }
        let next = idx
            .checked_add(word_count)
            .ok_or_else(|| "SPIR-V instruction length overflow".to_string())?;
        if next > words.len() {
            return Err(format!(
                "SPIR-V instruction at word {idx} overruns module (need {next}, have {})",
                words.len()
            ));
        }
        idx = next;
    }
    Ok(())
}

/// Parses one exact Seam A `DKSV` envelope at the start of `data`, returning `(DksvModule, bytes_consumed)`.
pub fn parse_dksv_envelope(data: &[u8]) -> Result<(DksvModule, usize), String> {
    if data.len() < DKSV_HEADER_LEN {
        return Err(format!("truncated DKSV header ({} < {DKSV_HEADER_LEN})", data.len()));
    }
    if data[0..4] != DKSV_MAGIC {
        return Err("missing DKSV magic".into());
    }
    let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
    if version != DKSV_VERSION {
        return Err(format!("unsupported DKSV version {version} (expected {DKSV_VERSION})"));
    }
    let entry_len = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    if entry_len == 0 || entry_len > MAX_DKSV_ENTRY_NAME_LEN {
        return Err(format!("invalid DKSV entry_len {entry_len}"));
    }
    let stage = DksvStage::from_u8(data[12])
        .ok_or_else(|| format!("invalid DKSV stage {}", data[12]))?;
    if data[13..16] != [0, 0, 0] {
        return Err(format!("non-zero DKSV reserved bytes {:02x?}", &data[13..16]));
    }
    let spirv_byte_len = u32::from_le_bytes(data[16..20].try_into().unwrap()) as usize;
    if spirv_byte_len == 0 || spirv_byte_len % 4 != 0 || spirv_byte_len > MAX_DKSV_SPIRV_BYTES {
        return Err(format!("invalid DKSV spirv_byte_len {spirv_byte_len}"));
    }
    let entry_end = DKSV_HEADER_LEN
        .checked_add(entry_len)
        .ok_or_else(|| "DKSV entry_len overflow".to_string())?;
    let total = entry_end
        .checked_add(spirv_byte_len)
        .ok_or_else(|| "DKSV total size overflow".to_string())?;
    if total > data.len() {
        return Err(format!("truncated DKSV payload (need {total}, have {})", data.len()));
    }
    let entry_name = std::str::from_utf8(&data[DKSV_HEADER_LEN..entry_end])
        .map_err(|e| format!("DKSV entry_name invalid UTF-8: {e}"))?
        .to_string();
    let spirv_slice = &data[entry_end..total];
    let spirv_words = validate_and_decode_spirv(spirv_slice)?;
    Ok((
        DksvModule {
            entry_name,
            stage,
            spirv_words,
            spirv_bytes: spirv_slice.to_vec(),
        },
        total,
    ))
}

/// Encodes one Seam A `DKSV` envelope.
#[allow(dead_code)]
pub fn encode_dksv_envelope(
    entry_name: &str,
    stage: DksvStage,
    spirv_bytes: &[u8],
) -> Result<Vec<u8>, String> {
    if entry_name.is_empty() || entry_name.len() > MAX_DKSV_ENTRY_NAME_LEN {
        return Err(format!("invalid DKSV entry_name length {}", entry_name.len()));
    }
    validate_and_decode_spirv(spirv_bytes)?;
    let mut out = Vec::with_capacity(DKSV_HEADER_LEN + entry_name.len() + spirv_bytes.len());
    out.extend_from_slice(&DKSV_MAGIC);
    out.extend_from_slice(&DKSV_VERSION.to_le_bytes());
    out.extend_from_slice(&(entry_name.len() as u32).to_le_bytes());
    out.push(stage as u8);
    out.extend_from_slice(&[0u8; 3]); // reserved
    out.extend_from_slice(&(spirv_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(entry_name.as_bytes());
    out.extend_from_slice(spirv_bytes);
    Ok(out)
}

#[derive(Debug)]
struct MtlbFuncRecord<'a> {
    name: Option<String>,
    stage: Option<DksvStage>,
    hash: Option<[u8; 32]>,
    bitcode_off: Option<u64>,
    mdsz: Option<u64>,
    inline_dksv: Option<&'a [u8]>,
}

fn parse_mtlb_tag_list<'a>(
    bytes: &'a [u8],
    mut at: usize,
    end: usize,
) -> Result<(MtlbFuncRecord<'a>, usize), String> {
    let mut rec = MtlbFuncRecord {
        name: None,
        stage: None,
        hash: None,
        bitcode_off: None,
        mdsz: None,
        inline_dksv: None,
    };
    loop {
        if at + 4 > end {
            return Err("truncated MTLB tag fourcc".into());
        }
        let fourcc: [u8; 4] = bytes[at..at + 4].try_into().unwrap();
        if fourcc == *b"ENDT" {
            return Ok((rec, at + 4));
        }
        if at + 6 > end {
            return Err("truncated MTLB tag length".into());
        }
        let len = u16::from_le_bytes(bytes[at + 4..at + 6].try_into().unwrap()) as usize;
        let val_start = at + 6;
        let val_end = val_start
            .checked_add(len)
            .filter(|&e| e <= end)
            .ok_or_else(|| "MTLB tag value past entry end".to_string())?;
        let val = &bytes[val_start..val_end];
        match &fourcc {
            b"NAME" => {
                let s = val.split(|&b| b == 0).next().unwrap_or(val);
                if let Ok(name) = std::str::from_utf8(s) {
                    if !name.is_empty() {
                        rec.name = Some(name.to_string());
                    }
                }
            }
            b"TYPE" if !val.is_empty() => {
                rec.stage = DksvStage::from_u8(val[0]);
            }
            b"HASH" if val.len() == 32 => {
                rec.hash = Some(val.try_into().unwrap());
            }
            b"OFFT" if val.len() >= 24 => {
                // MTLB OFFT: (public_off: u64, private_off: u64, bitcode_off: u64)
                rec.bitcode_off = Some(u64::from_le_bytes(val[16..24].try_into().unwrap()));
            }
            b"OFFT" if val.len() == 8 => {
                rec.bitcode_off = Some(u64::from_le_bytes(val[0..8].try_into().unwrap()));
            }
            b"MDSZ" if val.len() >= 8 => {
                rec.mdsz = Some(u64::from_le_bytes(val[0..8].try_into().unwrap()));
            }
            b"DKSV" => {
                rec.inline_dksv = Some(val);
            }
            b"FUNC" => {
                // Optional nested FUNC tag wrapping a tag list (e.g. NAME/TYPE/OFFT/MDSZ/ENDT).
                if let Ok((nested, _)) = parse_mtlb_tag_list(val, 0, val.len()) {
                    if rec.name.is_none() {
                        rec.name = nested.name;
                    }
                    if rec.stage.is_none() {
                        rec.stage = nested.stage;
                    }
                    if rec.hash.is_none() {
                        rec.hash = nested.hash;
                    }
                    if rec.bitcode_off.is_none() {
                        rec.bitcode_off = nested.bitcode_off;
                    }
                    if rec.mdsz.is_none() {
                        rec.mdsz = nested.mdsz;
                    }
                    if rec.inline_dksv.is_none() {
                        rec.inline_dksv = nested.inline_dksv;
                    }
                }
            }
            _ => {}
        }
        at = val_end;
    }
}

fn parse_concatenated_dksv(slice: &[u8]) -> Result<Vec<DksvModule>, String> {
    let mut modules = Vec::new();
    let mut at = 0usize;
    while at < slice.len() {
        // Allow trailing zero padding (up to 16-byte alignment padding common in MTLB bitcode).
        if slice[at..].iter().all(|&b| b == 0) {
            break;
        }
        let (m, used) = parse_dksv_envelope(&slice[at..])?;
        modules.push(m);
        at += used;
    }
    if modules.is_empty() {
        return Err("DKSV container held zero modules".into());
    }
    Ok(modules)
}

/// Inspects a `LIB_NEW` payload for precompiled `DKSV` SPIR-V modules:
/// - Returns `Ok(Some(DksvLibrary))` if `data` is a standalone `DKSV` stream OR a spec-valid
///   `MTLB` container whose bitcode/function sections carry `DKSV` envelopes.
/// - Returns `Ok(None)` if `data` is a normal Apple AIR metallib/bitcode (no `DKSV` present),
///   so `LIB_NEW` proceeds through standard `metal2vulkan::library::Library::parse`.
/// - Returns `Err(msg)` if a `DKSV` envelope is present but malformed / invalid SPIR-V.
pub fn try_extract_dksv_library(data: &[u8]) -> Result<Option<DksvLibrary>, String> {
    if data.len() >= 4 && data[..4] == DKSV_MAGIC {
        let modules = parse_concatenated_dksv(data)?;
        return Ok(Some(DksvLibrary { modules }));
    }
    if data.len() < MTLB_HEADER_LEN || data[..4] != MTLB_MAGIC {
        return Ok(None);
    }

    let u64_at = |off: usize| -> u64 { u64::from_le_bytes(data[off..off + 8].try_into().unwrap()) };
    let file_size = u64_at(16);
    if file_size < MTLB_HEADER_LEN as u64 || file_size > data.len() as u64 {
        // Let standard Library::parse report container errors on non-DKSV inputs.
        return Ok(None);
    }
    let file = &data[..file_size as usize];
    let fl_off = u64_at(24);
    let fl_size = u64_at(32);
    let bc_off = u64_at(72);
    let bc_size = u64_at(80);

    let Some(bc_end) = bc_off.checked_add(bc_size).filter(|&e| e <= file_size) else {
        return Ok(None);
    };
    let bc_slice = &file[bc_off as usize..bc_end as usize];

    let mut records: Vec<MtlbFuncRecord<'_>> = Vec::new();
    if fl_size > 0 {
        if let Some(entries_end_u64) = fl_off
            .checked_add(4)
            .and_then(|s| s.checked_add(fl_size))
            .filter(|&e| e <= file_size)
        {
            let count_at = fl_off as usize;
            let count = u32::from_le_bytes(file[count_at..count_at + 4].try_into().unwrap()) as usize;
            let entries_end = entries_end_u64 as usize;
            if count <= (fl_size as usize) / 8 {
                let mut at = count_at + 4;
                let mut ok_list = true;
                for _ in 0..count {
                    if at + 4 > entries_end {
                        ok_list = false;
                        break;
                    }
                    let entry_size =
                        u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
                    if entry_size < 8 || at + entry_size > entries_end {
                        ok_list = false;
                        break;
                    }
                    match parse_mtlb_tag_list(file, at + 4, at + entry_size) {
                        Ok((rec, _)) => records.push(rec),
                        Err(_) => {
                            ok_list = false;
                            break;
                        }
                    }
                    at += entry_size;
                }
                if !ok_list {
                    records.clear();
                }
            }
        }
    }

    // Check function records for inline DKSV tags or bitcode slices starting with `DKSV`.
    let has_any_dksv = (bc_slice.len() >= 4 && bc_slice[..4] == DKSV_MAGIC)
        || records.iter().any(|r| {
            r.inline_dksv.is_some()
                || r.bitcode_off
                    .and_then(|off| usize::try_from(off).ok())
                    .and_then(|o| bc_slice.get(o..o.saturating_add(4)))
                    .is_some_and(|m| m == DKSV_MAGIC)
        });

    let mut modules = Vec::new();
    let mut saw_dksv = false;
    let mut sorted_starts: Vec<u64> = records.iter().filter_map(|r| r.bitcode_off).collect();
    sorted_starts.sort_unstable();
    sorted_starts.dedup();
    let mut seen_ranges: Vec<(u64, u64)> = Vec::new();
    let mut cumulative_spirv_bytes: usize = 0;
    let max_total_spirv = MAX_DKSV_SPIRV_BYTES.min(bc_size as usize);

    for rec in &records {
        if let Some(inline) = rec.inline_dksv {
            saw_dksv = true;
            if let Some(expected_hash) = rec.hash {
                if sha256(inline) != expected_hash {
                    return Err("MTLB HASH tag mismatch on inline DKSV module".into());
                }
            }
            let (m, _) = parse_dksv_envelope(inline)?;
            cumulative_spirv_bytes = cumulative_spirv_bytes
                .checked_add(m.spirv_bytes.len())
                .filter(|&tot| tot <= MAX_DKSV_SPIRV_BYTES)
                .ok_or_else(|| "cumulative MTLB DKSV SPIR-V size exceeds budget".to_string())?;
            modules.push(m);
            continue;
        }
        let Some(off) = rec.bitcode_off else { continue };
        if off >= bc_size {
            if has_any_dksv {
                return Err(format!("MTLB OFFT {off} out of bounds for bitcode size {bc_size}"));
            }
            continue;
        }
        let len = match rec.mdsz {
            Some(sz) => sz,
            None => sorted_starts
                .iter()
                .copied()
                .find(|&s| s > off)
                .unwrap_or(bc_size)
                .saturating_sub(off),
        };
        let Some(end) = off.checked_add(len).filter(|&e| e <= bc_size) else {
            if has_any_dksv {
                return Err(format!(
                    "MTLB OFFT/MDSZ range ({off} + {len}) exceeds bitcode size {bc_size}"
                ));
            }
            continue;
        };
        let slice = &bc_slice[off as usize..end as usize];
        if slice.len() >= 4 && slice[..4] == DKSV_MAGIC {
            // Reject duplicate or overlapping bitcode slices to prevent O(N * 64 MiB) OOM DoS.
            if seen_ranges
                .iter()
                .any(|&(prev_s, prev_e)| off < prev_e && prev_s < end)
            {
                return Err(format!(
                    "overlapping or duplicate MTLB DKSV bitcode slice [{off}..{end})"
                ));
            }
            seen_ranges.push((off, end));
            if let Some(expected_hash) = rec.hash {
                if sha256(slice) != expected_hash {
                    return Err(format!(
                        "MTLB HASH tag SHA-256 mismatch for bitcode slice [{off}..{end})"
                    ));
                }
            }
            saw_dksv = true;
            let (m, _) = parse_dksv_envelope(slice)?;
            cumulative_spirv_bytes = cumulative_spirv_bytes
                .checked_add(m.spirv_bytes.len())
                .filter(|&tot| tot <= max_total_spirv)
                .ok_or_else(|| {
                    format!(
                        "cumulative MTLB DKSV SPIR-V size exceeds budget ({max_total_spirv} bytes)"
                    )
                })?;
            if let Some(tag_name) = &rec.name {
                if tag_name != &m.entry_name {
                    return Err(format!(
                        "MTLB NAME tag '{tag_name}' mismatches DKSV entry_name '{}'",
                        m.entry_name
                    ));
                }
            }
            if let Some(tag_stage) = rec.stage {
                if tag_stage != m.stage {
                    return Err(format!(
                        "MTLB TYPE tag {:?} mismatches DKSV stage {:?} for '{}'",
                        tag_stage, m.stage, m.entry_name
                    ));
                }
            }
            modules.push(m);
        }
    }

    if saw_dksv {
        return Ok(Some(DksvLibrary { modules }));
    }

    // Fallback: MTLB bitcode section itself starts directly with concatenated DKSV envelopes.
    if bc_slice.len() >= 4 && bc_slice[..4] == DKSV_MAGIC {
        let modules = parse_concatenated_dksv(bc_slice)?;
        let total: usize = modules.iter().map(|m| m.spirv_bytes.len()).sum();
        if total > max_total_spirv {
            return Err("concatenated MTLB DKSV SPIR-V exceeds bitcode budget".into());
        }
        return Ok(Some(DksvLibrary { modules }));
    }

    Ok(None)
}

/// Reflected descriptor binding declared by a SPIR-V shader module (`OpDecorate` + `OpVariable`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SpirvBindingInfo {
    pub set: u32,
    pub binding: u32,
    pub descriptor_type: ash::vk::DescriptorType,
}

impl std::fmt::Debug for SpirvBindingInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpirvBindingInfo")
            .field("set", &self.set)
            .field("binding", &self.binding)
            .field("descriptor_type", &self.descriptor_type.as_raw())
            .finish()
    }
}

/// Minimal SPIR-V descriptor-set & push-constant reflection extracted directly from SPIR-V words
/// so `DKSV` pipelines construct exact matching `VkDescriptorSetLayout` and `VkPipelineLayout`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpirvReflection {
    pub bindings: Vec<SpirvBindingInfo>,
    pub has_push_constants: bool,
}

pub fn reflect_spirv_bindings(words: &[u32]) -> SpirvReflection {
    let mut sets: HashMap<u32, u32> = HashMap::new();
    let mut bindings: HashMap<u32, u32> = HashMap::new();
    let mut buffer_block_types: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut ptr_pointee: HashMap<u32, (u32, u32)> = HashMap::new(); // ptr_id -> (storage_class, pointee_id)
    let mut image_sampled: HashMap<u32, u32> = HashMap::new(); // image_type_id -> sampled (1=sampled, 2=storage)
    let mut sampler_types: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut sampled_image_types: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut vars: Vec<(u32, u32, u32)> = Vec::new(); // (res_type, res_id, storage_class)

    let mut idx = 5usize;
    while idx < words.len() {
        let wc = (words[idx] >> 16) as usize;
        let op = (words[idx] & 0xffff) as u16;
        if wc == 0 || idx + wc > words.len() {
            break;
        }
        let ops = &words[idx + 1..idx + wc];
        match op {
            71 if ops.len() >= 2 => {
                // OpDecorate target decoration [literals...]
                let target = ops[0];
                let deco = ops[1];
                if deco == 34 && ops.len() >= 3 {
                    sets.insert(target, ops[2]);
                } else if deco == 33 && ops.len() >= 3 {
                    bindings.insert(target, ops[2]);
                } else if deco == 3 {
                    buffer_block_types.insert(target);
                }
            }
            32 if ops.len() >= 3 => {
                // OpTypePointer id storage_class type
                ptr_pointee.insert(ops[0], (ops[1], ops[2]));
            }
            25 if ops.len() >= 7 => {
                // OpTypeImage id sampled_type dim depth arrayed ms sampled [format]
                image_sampled.insert(ops[0], ops[6]);
            }
            26 if !ops.is_empty() => {
                sampler_types.insert(ops[0]);
            }
            27 if !ops.is_empty() => {
                sampled_image_types.insert(ops[0]);
            }
            59 if ops.len() >= 3 => {
                // OpVariable res_type res_id storage_class
                vars.push((ops[0], ops[1], ops[2]));
            }
            _ => {}
        }
        idx += wc;
    }

    let mut has_push_constants = false;
    let mut out_bindings = Vec::new();
    for (res_type, res_id, storage_class) in vars {
        if storage_class == 9 {
            has_push_constants = true;
            continue;
        }
        let Some(&binding) = bindings.get(&res_id) else {
            continue;
        };
        let set = sets.get(&res_id).copied().unwrap_or(0);
        let pointee = ptr_pointee.get(&res_type).map(|&(_, pt)| pt).unwrap_or(0);
        let descriptor_type = match storage_class {
            12 => ash::vk::DescriptorType::STORAGE_BUFFER, // StorageBuffer
            2 => {
                // Uniform: legacy BufferBlock => STORAGE_BUFFER, else UNIFORM_BUFFER
                if buffer_block_types.contains(&pointee) {
                    ash::vk::DescriptorType::STORAGE_BUFFER
                } else {
                    ash::vk::DescriptorType::UNIFORM_BUFFER
                }
            }
            0 => {
                // UniformConstant
                if sampled_image_types.contains(&pointee) {
                    ash::vk::DescriptorType::COMBINED_IMAGE_SAMPLER
                } else if sampler_types.contains(&pointee) {
                    ash::vk::DescriptorType::SAMPLER
                } else if image_sampled.get(&pointee) == Some(&2) {
                    ash::vk::DescriptorType::STORAGE_IMAGE
                } else {
                    ash::vk::DescriptorType::SAMPLED_IMAGE
                }
            }
            _ => ash::vk::DescriptorType::STORAGE_BUFFER,
        };
        out_bindings.push(SpirvBindingInfo {
            set,
            binding,
            descriptor_type,
        });
    }
    out_bindings.sort_by_key(|b| (b.set, b.binding));
    out_bindings.dedup_by_key(|b| (b.set, b.binding));
    SpirvReflection {
        bindings: out_bindings,
        has_push_constants,
    }
}

/// Builds a spec-valid `MTLB` (v2.7) container holding `DKSV` envelopes in its bitcode section,
/// complete with `NAME`, `TYPE`, `HASH` (SHA-256), `OFFT`, `MDSZ`, `VERS`, and `ENDT` tags.
#[allow(dead_code)]
pub fn build_mtlb_with_dksv(entries: &[(&str, DksvStage, &[u8])]) -> Result<Vec<u8>, String> {
    if entries.is_empty() {
        return Err("cannot build empty MTLB+DKSV library".into());
    }
    let mut bitcode = Vec::new();
    let mut bitcode_ranges = Vec::with_capacity(entries.len());
    for &(name, stage, spirv_bytes) in entries {
        let off = bitcode.len() as u64;
        let env = encode_dksv_envelope(name, stage, spirv_bytes)?;
        let digest = sha256(&env);
        let len = env.len() as u64;
        bitcode.extend_from_slice(&env);
        bitcode_ranges.push((name, stage, off, len, digest));
    }

    let push_tag = |dst: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]| {
        dst.extend_from_slice(fourcc);
        dst.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        dst.extend_from_slice(payload);
    };

    let mut fn_entries = Vec::new();
    let mut public_meta = Vec::new();
    let mut private_meta = Vec::new();

    for &(name, stage, bc_off, bc_len, hash) in &bitcode_ranges {
        let pub_off = public_meta.len() as u64;
        public_meta.extend_from_slice(&4u32.to_le_bytes());
        public_meta.extend_from_slice(b"ENDT");

        let priv_off = private_meta.len() as u64;
        private_meta.extend_from_slice(&4u32.to_le_bytes());
        private_meta.extend_from_slice(b"ENDT");

        let mut tags = Vec::new();
        let mut name_nul = name.as_bytes().to_vec();
        name_nul.push(0);
        push_tag(&mut tags, b"NAME", &name_nul);
        push_tag(&mut tags, b"TYPE", &[stage.to_mtlb_type_tag()]);
        push_tag(&mut tags, b"HASH", &hash);
        let mut offt = [0u8; 24];
        offt[0..8].copy_from_slice(&pub_off.to_le_bytes());
        offt[8..16].copy_from_slice(&priv_off.to_le_bytes());
        offt[16..24].copy_from_slice(&bc_off.to_le_bytes());
        push_tag(&mut tags, b"OFFT", &offt);
        push_tag(&mut tags, b"MDSZ", &bc_len.to_le_bytes());
        // VERS: AIR 2.7, Metal 3.2
        let vers: [u8; 8] = [2, 0, 7, 0, 3, 0, 2, 0];
        push_tag(&mut tags, b"VERS", &vers);
        tags.extend_from_slice(b"ENDT");

        let entry_size = (4 + tags.len()) as u32;
        fn_entries.extend_from_slice(&entry_size.to_le_bytes());
        fn_entries.extend_from_slice(&tags);
    }

    let fl_off = MTLB_HEADER_LEN as u64;
    let fl_size = fn_entries.len() as u64;
    // Extended header terminator (`ENDT`) sits after function entries.
    let ext_hdr = *b"ENDT";
    let pub_off = fl_off + 4 + fl_size + ext_hdr.len() as u64;
    let pub_size = public_meta.len() as u64;
    let priv_off = pub_off + pub_size;
    let priv_size = private_meta.len() as u64;
    let bc_off = priv_off + priv_size;
    let bc_size = bitcode.len() as u64;
    let file_size = bc_off + bc_size;

    let mut out = Vec::with_capacity(file_size as usize);
    out.extend_from_slice(&MTLB_MAGIC);
    out.extend_from_slice(&0x8002u16.to_le_bytes()); // platform (iOS simulator)
    out.extend_from_slice(&2u16.to_le_bytes()); // version major
    out.extend_from_slice(&7u16.to_le_bytes()); // version minor
    out.push(0u8); // file_type = executable
    out.push(2u8); // os = iOS
    out.extend_from_slice(&18u16.to_le_bytes()); // os major
    out.extend_from_slice(&0u16.to_le_bytes()); // os minor
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&fl_off.to_le_bytes());
    out.extend_from_slice(&fl_size.to_le_bytes());
    out.extend_from_slice(&pub_off.to_le_bytes());
    out.extend_from_slice(&pub_size.to_le_bytes());
    out.extend_from_slice(&priv_off.to_le_bytes());
    out.extend_from_slice(&priv_size.to_le_bytes());
    out.extend_from_slice(&bc_off.to_le_bytes());
    out.extend_from_slice(&bc_size.to_le_bytes());
    debug_assert_eq!(out.len(), MTLB_HEADER_LEN);

    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    out.extend_from_slice(&fn_entries);
    out.extend_from_slice(&ext_hdr);
    out.extend_from_slice(&public_meta);
    out.extend_from_slice(&private_meta);
    out.extend_from_slice(&bitcode);
    debug_assert_eq!(out.len() as u64, file_size);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tier-1 CPU-Independent SPIR-V Disk Cache
// ---------------------------------------------------------------------------

/// Content-addressed key for the Tier-1 SPIR-V cache.
/// Intentionally excludes CPU ISA SKU, GPU device UUID, and Mesa/driver version so cached
/// SPIR-V is 100% portable across AVX2/AVX-512/ARM64 hosts and survives Mesa upgrades.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SpirvCacheKey {
    pub lib_sha256: [u8; 32],
    pub entry_point: String,
    pub stage: u8,
    pub constants_sha256: [u8; 32],
}

impl SpirvCacheKey {
    #[allow(dead_code)]
    pub fn new(
        lib_bytes: &[u8],
        entry_point: &str,
        stage: u8,
        spec_constants_canonical: &[u8],
    ) -> Self {
        Self {
            lib_sha256: sha256(lib_bytes),
            entry_point: entry_point.to_string(),
            stage,
            constants_sha256: sha256(spec_constants_canonical),
        }
    }

    pub fn from_hashes(
        lib_sha256: [u8; 32],
        entry_point: &str,
        stage: u8,
        constants_sha256: [u8; 32],
    ) -> Self {
        Self {
            lib_sha256,
            entry_point: entry_point.to_string(),
            stage,
            constants_sha256,
        }
    }

    /// Computes the canonical 32-byte SHA-256 cache digest.
    pub fn digest(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"DK-TIER1-SPIRV-V1\0");
        h.update(&self.lib_sha256);
        h.update(&[self.stage]);
        h.update(&(self.entry_point.len() as u32).to_le_bytes());
        h.update(self.entry_point.as_bytes());
        h.update(&self.constants_sha256);
        h.finalize()
    }
}

/// Cumulative counters for the Tier-1 SPIR-V cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct SpirvCacheStats {
    pub mem_hits: u64,
    pub disk_hits: u64,
    pub misses: u64,
    pub stores: u64,
    pub dksv_direct_loads: u64,
    pub corrupt_evictions: u64,
}

/// Thread-safe, atomic on-disk + in-memory Tier-1 SPIR-V cache.
pub struct SpirvCache {
    root: Option<PathBuf>,
    max_bytes: u64,
    mem: Mutex<HashMap<[u8; 32], Arc<Vec<u32>>>>,
    stats: Mutex<SpirvCacheStats>,
    stores_since_evict: AtomicU64,
    bytes_since_evict: AtomicU64,
}

impl SpirvCache {
    pub fn new(root: Option<PathBuf>, max_bytes: u64) -> Self {
        let dir = root.map(|d| d.join("spirv-tier1-v1"));
        if let Some(ref d) = dir {
            let _ = fs::create_dir_all(d);
        }
        Self {
            root: dir,
            max_bytes: max_bytes.max(1 << 20),
            mem: Mutex::new(HashMap::new()),
            stats: Mutex::new(SpirvCacheStats::default()),
            stores_since_evict: AtomicU64::new(0),
            bytes_since_evict: AtomicU64::new(0),
        }
    }

    pub fn stats(&self) -> SpirvCacheStats {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn note_dksv_direct_load(&self) {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).dksv_direct_loads += 1;
    }

    fn entry_path(&self, digest: &[u8; 32]) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        let hex = hex32(digest);
        Some(root.join(&hex[..2]).join(format!("{hex}.spvcache")))
    }

    /// Looks up validated SPIR-V words for `key`, checking in-memory first and disk second.
    pub fn get(&self, key: &SpirvCacheKey) -> Option<Arc<Vec<u32>>> {
        let digest = key.digest();
        if let Some(hit) = self.mem.lock().unwrap_or_else(|e| e.into_inner()).get(&digest).cloned() {
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).mem_hits += 1;
            return Some(hit);
        }
        let path = self.entry_path(&digest)?;
        match fs::read(&path) {
            Ok(raw) => match decode_spvc_blob(&raw, &digest) {
                Ok(words) => {
                    let arc = Arc::new(words);
                    let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
                    if mem.len() >= 2048 {
                        mem.clear();
                    }
                    mem.insert(digest, arc.clone());
                    drop(mem);
                    self.stats.lock().unwrap_or_else(|e| e.into_inner()).disk_hits += 1;
                    Some(arc)
                }
                Err(_) => {
                    let _ = fs::remove_file(&path);
                    let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                    st.corrupt_evictions += 1;
                    st.misses += 1;
                    None
                }
            },
            Err(_) => {
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).misses += 1;
                None
            }
        }
    }

    /// Validates and stores SPIR-V bytes atomically (`write tmp -> rename`) under `key`.
    pub fn put_bytes(&self, key: &SpirvCacheKey, spirv_bytes: &[u8]) -> Result<Arc<Vec<u32>>, String> {
        let words = validate_and_decode_spirv(spirv_bytes)?;
        let digest = key.digest();
        let arc = Arc::new(words);
        {
            let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
            if mem.len() >= 2048 {
                mem.clear();
            }
            mem.insert(digest, arc.clone());
        }
        if let Some(path) = self.entry_path(&digest) {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let blob = encode_spvc_blob(&digest, spirv_bytes);
            if write_atomic(&path, &blob).is_ok() {
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).stores += 1;
                let n_stores = self.stores_since_evict.fetch_add(1, Ordering::Relaxed) + 1;
                let n_bytes = self
                    .bytes_since_evict
                    .fetch_add(blob.len() as u64, Ordering::Relaxed)
                    .saturating_add(blob.len() as u64);
                if n_stores >= BUDGET_CHECK_STORE_INTERVAL || n_bytes >= BUDGET_CHECK_BYTE_INTERVAL {
                    self.stores_since_evict.store(0, Ordering::Relaxed);
                    self.bytes_since_evict.store(0, Ordering::Relaxed);
                    self.enforce_disk_budget();
                }
            }
        }
        Ok(arc)
    }

    /// Stores validated SPIR-V words under `key`.
    #[allow(dead_code)]
    pub fn put_words(&self, key: &SpirvCacheKey, words: &[u32]) -> Result<Arc<Vec<u32>>, String> {
        validate_spirv_words(words)?;
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for &w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        self.put_bytes(key, &bytes)
    }

    fn enforce_disk_budget(&self) {
        let Some(root) = self.root.as_ref() else { return };
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total = 0u64;
        let Ok(buckets) = fs::read_dir(root) else { return };
        for bucket in buckets.flatten() {
            let bp = bucket.path();
            if !bp.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&bp) else { continue };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().is_none_or(|e| e != "spvcache") {
                    continue;
                }
                if let Ok(md) = entry.metadata() {
                    let len = md.len();
                    let mtime = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    total = total.saturating_add(len);
                    files.push((p, len, mtime));
                }
            }
        }
        if total <= self.max_bytes {
            return;
        }
        files.sort_by_key(|(_, _, t)| *t);
        let target = self.max_bytes / 2;
        for (p, len, _) in files {
            if total <= target {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

fn encode_spvc_blob(key_digest: &[u8; 32], spirv_bytes: &[u8]) -> Vec<u8> {
    let payload_hash = sha256(spirv_bytes);
    let mut out = Vec::with_capacity(SPVC_HEADER_LEN + spirv_bytes.len());
    out.extend_from_slice(&SPVC_MAGIC);
    out.extend_from_slice(&SPVC_VERSION.to_le_bytes());
    out.extend_from_slice(key_digest);
    out.extend_from_slice(&(spirv_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload_hash);
    out.extend_from_slice(spirv_bytes);
    out
}

fn decode_spvc_blob(raw: &[u8], expected_key: &[u8; 32]) -> Result<Vec<u32>, String> {
    if raw.len() < SPVC_HEADER_LEN {
        return Err("truncated spvcache header".into());
    }
    if raw[0..4] != SPVC_MAGIC {
        return Err("invalid spvcache magic".into());
    }
    let ver = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    if ver != SPVC_VERSION {
        return Err(format!("unsupported spvcache version {ver}"));
    }
    if &raw[8..40] != expected_key {
        return Err("spvcache key mismatch".into());
    }
    let len = u32::from_le_bytes(raw[40..44].try_into().unwrap()) as usize;
    if raw.len() != SPVC_HEADER_LEN + len {
        return Err("spvcache length mismatch".into());
    }
    let expected_hash: [u8; 32] = raw[44..76].try_into().unwrap();
    let payload = &raw[SPVC_HEADER_LEN..];
    if sha256(payload) != expected_hash {
        return Err("spvcache checksum mismatch".into());
    }
    validate_and_decode_spirv(payload)
}

fn write_atomic(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        // On Windows, `rename` may fail if destination exists concurrently; remove and retry once.
        #[cfg(windows)]
        {
            let _ = fs::remove_file(dest);
            if fs::rename(&tmp, dest).is_ok() {
                return Ok(());
            }
        }
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

static GLOBAL_SPIRV_CACHE: OnceLock<Arc<SpirvCache>> = OnceLock::new();

/// Initializes the process-wide Tier-1 SPIR-V cache directory (idempotent; first caller wins).
pub fn init_global_spirv_cache(base_dir: Option<&Path>) -> Arc<SpirvCache> {
    let max_bytes = std::env::var("MTLVK_SPIRV_CACHE_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|mb| mb.saturating_mul(1 << 20))
        .unwrap_or(DEFAULT_SPIRV_CACHE_MAX_BYTES);
    GLOBAL_SPIRV_CACHE
        .get_or_init(|| Arc::new(SpirvCache::new(base_dir.map(Path::to_path_buf), max_bytes)))
        .clone()
}

/// Returns the process-wide Tier-1 SPIR-V cache (in-memory only if not initialized with a directory).
pub fn global_spirv_cache() -> Arc<SpirvCache> {
    GLOBAL_SPIRV_CACHE
        .get_or_init(|| Arc::new(SpirvCache::new(None, DEFAULT_SPIRV_CACHE_MAX_BYTES)))
        .clone()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Minimal structurally valid SPIR-V 1.3 compute shader module (empty `main`).
    pub(crate) fn minimal_valid_spirv_bytes() -> Vec<u8> {
        let words: Vec<u32> = vec![
            SPIRV_MAGIC_U32, // Magic
            0x0001_0300,     // SPIR-V 1.3
            0x0000_0000,     // Generator
            6,               // Bound
            0,               // Schema
            (2 << 16) | 17,  // OpCapability Shader
            1,
            (3 << 16) | 14,  // OpMemoryModel Logical GLSL450
            0,
            1,
            (5 << 16) | 15,  // OpEntryPoint GLCompute %4 "main"
            5,               // GLCompute
            4,
            u32::from_le_bytes(*b"main"),
            0,
            (6 << 16) | 16,  // OpExecutionMode %4 LocalSize 1 1 1
            4,
            17,
            1,
            1,
            1,
            (2 << 16) | 19,  // OpTypeVoid %1
            1,
            (3 << 16) | 33,  // OpTypeFunction %2 %1
            2,
            1,
            (5 << 16) | 54,  // OpFunction %1 %4 None %2
            1,
            4,
            0,
            2,
            (2 << 16) | 248, // OpLabel %5
            5,
            (1 << 16) | 253, // OpReturn
            (1 << 16) | 56,  // OpFunctionEnd
        ];
        let mut out = Vec::with_capacity(words.len() * 4);
        for w in words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            hex32(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex32(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex32(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn dksv_envelope_roundtrip_and_malformed_rejection() {
        let spv = minimal_valid_spirv_bytes();
        let env = encode_dksv_envelope("cs_blur", DksvStage::Compute, &spv).unwrap();
        // Verify exact Seam A byte offsets:
        assert_eq!(&env[0..4], b"DKSV");
        assert_eq!(u32::from_le_bytes(env[4..8].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(env[8..12].try_into().unwrap()), 7);
        assert_eq!(env[12], 2); // compute
        assert_eq!(&env[13..16], &[0, 0, 0]);
        assert_eq!(
            u32::from_le_bytes(env[16..20].try_into().unwrap()) as usize,
            spv.len()
        );
        assert_eq!(&env[20..27], b"cs_blur");
        assert_eq!(&env[27..31], &SPIRV_MAGIC_LE);

        let (m, consumed) = parse_dksv_envelope(&env).unwrap();
        assert_eq!(consumed, env.len());
        assert_eq!(m.entry_name, "cs_blur");
        assert_eq!(m.stage, DksvStage::Compute);
        assert_eq!(m.stage.to_metal_function_type(), 3);
        assert_eq!(m.spirv_bytes, spv);

        // Reject bad magic, bad version, bad stage, bad SPIR-V magic, truncated payload.
        let mut bad = env.clone();
        bad[0] = b'X';
        assert!(parse_dksv_envelope(&bad).is_err());

        let mut bad_ver = env.clone();
        bad_ver[4] = 9;
        assert!(parse_dksv_envelope(&bad_ver).is_err());

        let mut bad_stage = env.clone();
        bad_stage[12] = 7;
        assert!(parse_dksv_envelope(&bad_stage).is_err());

        // Non-zero reserved bytes data[13..16] must be rejected (M1).
        let mut bad_reserved = env.clone();
        bad_reserved[14] = 1;
        assert!(parse_dksv_envelope(&bad_reserved).is_err());

        let mut bad_spv = env.clone();
        bad_spv[27] = 0xFF;
        assert!(parse_dksv_envelope(&bad_spv).is_err());

        assert!(parse_dksv_envelope(&env[..env.len() - 4]).is_err());
    }

    #[test]
    fn mtlb_dksv_rejects_corrupt_hash_overlapping_slices_and_oob_offt() {
        let spv = minimal_valid_spirv_bytes();
        let mtlb = build_mtlb_with_dksv(&[
            ("fn_a", DksvStage::Compute, &spv),
            ("fn_b", DksvStage::Compute, &spv),
        ])
        .unwrap();
        assert!(try_extract_dksv_library(&mtlb).unwrap().is_some());

        // 1. Corrupt HASH tag byte -> must fail SHA-256 verification (M1).
        let mut bad_hash = mtlb.clone();
        let hash_pos = bad_hash.windows(4).position(|w| w == b"HASH").unwrap();
        bad_hash[hash_pos + 6] ^= 0xFF;
        assert!(
            try_extract_dksv_library(&bad_hash).is_err(),
            "corrupted MTLB HASH tag must fail closed"
        );

        // 2. Duplicate/overlapping OFFT slice (fn_b points to offset 0 == fn_a) -> rejected (H4).
        let mut dup_offt = mtlb.clone();
        let offt_positions: Vec<usize> = dup_offt
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == b"OFFT").then_some(i))
            .collect();
        assert_eq!(offt_positions.len(), 2);
        let second_bc_off_pos = offt_positions[1] + 6 + 16;
        dup_offt[second_bc_off_pos..second_bc_off_pos + 8].copy_from_slice(&0u64.to_le_bytes());
        assert!(
            try_extract_dksv_library(&dup_offt).is_err(),
            "overlapping OFFT slice must be rejected to prevent O(N*64MiB) DoS"
        );

        // 3. Out-of-bounds OFFT/MDSZ -> fail closed instead of silently skipping (M1).
        let mut oob_offt = mtlb.clone();
        oob_offt[second_bc_off_pos..second_bc_off_pos + 8]
            .copy_from_slice(&999_999u64.to_le_bytes());
        assert!(
            try_extract_dksv_library(&oob_offt).is_err(),
            "out-of-bounds OFFT must fail closed"
        );
    }

    #[test]
    fn mtlb_with_dksv_extracts_all_stages_and_ignores_normal_air_mtlb() {
        let spv = minimal_valid_spirv_bytes();
        let mtlb = build_mtlb_with_dksv(&[
            ("vert_main", DksvStage::Vertex, &spv),
            ("frag_main", DksvStage::Fragment, &spv),
            ("comp_main", DksvStage::Compute, &spv),
        ])
        .unwrap();
        assert_eq!(&mtlb[..4], b"MTLB");

        let lib = try_extract_dksv_library(&mtlb)
            .expect("valid MTLB+DKSV must parse")
            .expect("DKSV modules must be detected");
        assert_eq!(lib.modules.len(), 3);
        assert_eq!(lib.modules[0].entry_name, "vert_main");
        assert_eq!(lib.modules[0].stage, DksvStage::Vertex);
        assert_eq!(lib.modules[1].entry_name, "frag_main");
        assert_eq!(lib.modules[1].stage, DksvStage::Fragment);
        assert_eq!(lib.modules[2].entry_name, "comp_main");
        assert_eq!(lib.modules[2].stage, DksvStage::Compute);
        assert_eq!(lib.function("frag_main").unwrap().spirv_bytes, spv);

        // Standalone raw DKSV stream also extracts cleanly.
        let raw_dksv = encode_dksv_envelope("solo", DksvStage::Compute, &spv).unwrap();
        let solo = try_extract_dksv_library(&raw_dksv).unwrap().unwrap();
        assert_eq!(solo.modules.len(), 1);
        assert_eq!(solo.modules[0].entry_name, "solo");

        // Normal LLVM bitcode header (`BC 0xC0DE`) returns Ok(None) so AIR path runs untouched.
        assert_eq!(try_extract_dksv_library(&[b'B', b'C', 0xC0, 0xDE, 0, 0, 0, 0]).unwrap(), None);
    }

    #[test]
    fn tier1_spirv_cache_persists_across_instances_and_recovers_from_corruption() {
        let dir = std::env::temp_dir().join(format!(
            "mtlvk-spirv-cache-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let spv = minimal_valid_spirv_bytes();

        let key_a = SpirvCacheKey::new(b"metallib-v1", "frag_ui", 1, b"const0=1");
        let key_b = SpirvCacheKey::new(b"metallib-v1", "frag_ui", 1, b"const0=2");
        assert_ne!(key_a.digest(), key_b.digest(), "specialization constants must separate cache keys");

        // Instance 1 (simulating AVX2 runner / Mesa 26.2.5) stores SPIR-V.
        let c1 = SpirvCache::new(Some(dir.clone()), 16 << 20);
        assert!(c1.get(&key_a).is_none());
        let stored = c1.put_bytes(&key_a, &spv).unwrap();
        assert_eq!(c1.get(&key_a).unwrap(), stored);
        assert_eq!(c1.stats().mem_hits, 1);

        // Instance 2 (simulating AVX-512 runner / upgraded Mesa 27.0) hits disk cache identically!
        let c2 = SpirvCache::new(Some(dir.clone()), 16 << 20);
        let loaded = c2.get(&key_a).expect("Tier-1 SPIR-V cache must hit on disk across CPU SKUs");
        assert_eq!(loaded, stored);
        assert_eq!(c2.stats().disk_hits, 1);
        assert!(c2.get(&key_b).is_none());

        // Corrupt the on-disk file and verify Instance 3 detects checksum failure & evicts cleanly.
        let path = c2.entry_path(&key_a.digest()).unwrap();
        let mut corrupt = fs::read(&path).unwrap();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xAA;
        fs::write(&path, &corrupt).unwrap();

        let c3 = SpirvCache::new(Some(dir.clone()), 16 << 20);
        assert!(c3.get(&key_a).is_none(), "corrupted cache entry must be rejected");
        assert!(!path.exists(), "corrupted cache file must be deleted");
        assert_eq!(c3.stats().corrupt_evictions, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
