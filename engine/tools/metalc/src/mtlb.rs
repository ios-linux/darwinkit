//! Apple `MTLB` container writer/parser with `DKSV` SPIR-V payload envelope (Seam A contract).
//!
//! Binary layout:
//! - Standard 88-byte Apple `MTLB` header (`magic = b"MTLB"`, format 2.4, file size, 4 sections)
//! - Function list (`n_funcs: u32 LE` + entries with standard Apple `MTLB` tags
//!   `NAME`, `TYPE`, `HASH`, `OFFT`, `VERS`, `MDSZ`, `ENDT` + trailing `ENDT`)
//! - Public and private metadata sections (`4u32 LE` + `ENDT` per function)
//! - Bitcode/payload section containing per-function `DKSV` envelopes at `bitcode_off + OFFT.bitcode`:
//!   - `magic: [u8; 4] = *b"DKSV"`
//!   - `version: u32 LE = 1`
//!   - `entry_len: u32 LE`
//!   - `stage: u8` (`0 = vertex`, `1 = fragment`, `2 = compute`), `reserved: [u8; 3] = [0; 3]`
//!   - `spirv_byte_len: u32 LE` (non-zero multiple of 4)
//!   - `entry_name: [u8; entry_len]` (UTF-8)
//!   - `spirv_bytes: [u8; spirv_byte_len]` (starts with little-endian `0x07230203`)

use crate::sha256::sha256;

pub const MTLB_MAGIC: [u8; 4] = *b"MTLB";
pub const DKSV_MAGIC: [u8; 4] = *b"DKSV";
pub const DKSV_VERSION: u32 = 1;
pub const SPIRV_MAGIC: u32 = 0x0723_0203;
pub const SPIRV_MAGIC_LE: [u8; 4] = SPIRV_MAGIC.to_le_bytes();
pub const MTLB_HEADER_SIZE: usize = 0x58;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ShaderStage {
    Vertex = 0,
    Fragment = 1,
    Compute = 2,
}

impl ShaderStage {
    pub fn from_byte(b: u8) -> Result<Self, String> {
        match b {
            0 => Ok(Self::Vertex),
            1 => Ok(Self::Fragment),
            2 => Ok(Self::Compute),
            other => Err(format!("unsupported shader stage byte: {other}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Fragment => "fragment",
            Self::Compute => "compute",
        }
    }
}

/// Target platform header fields for the Apple `MTLB` container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MtlbOptions {
    pub platform: u16,
    pub format_major: u16,
    pub format_minor: u16,
    pub file_type: u8,
    /// Apple MTLB OS byte (bit 7 = simulator, low 7 bits = OS enum: 7 = iOS-sim, 2 = iOS, 1 = macOS).
    pub os: u8,
    pub os_major: u16,
    pub os_minor: u16,
    pub air_major: u16,
    pub air_minor: u16,
    pub lang_major: u16,
    pub lang_minor: u16,
}

impl Default for MtlbOptions {
    fn default() -> Self {
        Self {
            platform: 0x0001,
            format_major: 2,
            format_minor: 4,
            file_type: 0,
            os: 0x87, // iOS Simulator
            os_major: 17,
            os_minor: 0,
            air_major: 2,
            air_minor: 4,
            lang_major: 2,
            lang_minor: 4,
        }
    }
}

impl MtlbOptions {
    pub fn for_sdk(sdk: &str) -> Self {
        let lower = sdk.to_ascii_lowercase();
        let mut opts = Self::default();
        if lower.starts_with("macosx") || lower.starts_with("macos") {
            opts.os = 0x01;
            opts.os_major = 14;
        } else if lower.starts_with("iphoneos") || lower == "ios" {
            opts.os = 0x02;
        } else if lower.starts_with("appletvsimulator") || lower == "tvos-sim" {
            opts.os = 0x83;
        } else if lower.starts_with("appletvos") || lower == "tvos" {
            opts.os = 0x03;
        } else if lower.starts_with("watchsimulator") || lower == "watchos-sim" {
            opts.os = 0x84;
            opts.os_major = 10;
        } else if lower.starts_with("watchos") {
            opts.os = 0x04;
            opts.os_major = 10;
        } else if lower.starts_with("xrsimulator") || lower == "visionos-sim" {
            opts.os = 0x8b;
            opts.os_major = 1;
        } else if lower.starts_with("xros") || lower == "visionos" {
            opts.os = 0x0b;
            opts.os_major = 1;
        }
        opts
    }
}

/// One compiled shader function ready to pack into an `MTLB` library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtlbFunction {
    pub name: String,
    pub stage: ShaderStage,
    pub spirv_bytes: Vec<u8>,
}

/// Decoded `DKSV` envelope stored inside an `MTLB` function payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DksvPayload {
    pub version: u32,
    pub stage: ShaderStage,
    pub entry_name: String,
    pub spirv_bytes: Vec<u8>,
}

/// Parsed function entry from an `MTLB` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMtlbFunction {
    pub func_index: Option<u32>,
    pub name: String,
    pub stage: ShaderStage,
    pub hash: [u8; 32],
    pub public_offset: u64,
    pub private_offset: u64,
    pub bitcode_offset: u64,
    pub payload_size: u64,
    pub version_tags: Option<[u16; 4]>,
    pub raw_tags: Vec<[u8; 4]>,
    pub dksv: DksvPayload,
}

/// Parsed Apple `MTLB` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMtlb {
    pub platform: u16,
    pub format_major: u16,
    pub format_minor: u16,
    pub file_type: u8,
    pub os: u8,
    pub os_major: u16,
    pub os_minor: u16,
    pub file_size: u64,
    pub func_list_offset: u64,
    pub func_list_size: u64,
    pub public_meta_offset: u64,
    pub public_meta_size: u64,
    pub private_meta_offset: u64,
    pub private_meta_size: u64,
    pub bitcode_offset: u64,
    pub bitcode_size: u64,
    pub functions: Vec<ParsedMtlbFunction>,
}

/// Encodes a single `DKSV` SPIR-V payload envelope following the exact Seam A binary contract.
pub fn encode_dksv_envelope(
    entry_name: &str,
    stage: ShaderStage,
    spirv_bytes: &[u8],
) -> Result<Vec<u8>, String> {
    if entry_name.is_empty() {
        return Err("DKSV entry_name must not be empty".into());
    }
    if spirv_bytes.is_empty() || spirv_bytes.len() % 4 != 0 {
        return Err(format!(
            "DKSV spirv_bytes length ({}) must be a non-zero multiple of 4",
            spirv_bytes.len()
        ));
    }
    if spirv_bytes.len() < 20 || spirv_bytes[0..4] != SPIRV_MAGIC_LE {
        return Err("DKSV spirv_bytes must begin with little-endian SPIR-V magic 0x07230203".into());
    }
    let name_bytes = entry_name.as_bytes();
    let entry_len = u32::try_from(name_bytes.len())
        .map_err(|_| "DKSV entry_name exceeds u32::MAX bytes".to_string())?;
    let spirv_len = u32::try_from(spirv_bytes.len())
        .map_err(|_| "DKSV spirv_bytes exceeds u32::MAX bytes".to_string())?;

    let mut out = Vec::with_capacity(20 + name_bytes.len() + spirv_bytes.len());
    out.extend_from_slice(&DKSV_MAGIC);
    out.extend_from_slice(&DKSV_VERSION.to_le_bytes());
    out.extend_from_slice(&entry_len.to_le_bytes());
    out.push(stage as u8);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&spirv_len.to_le_bytes());
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(spirv_bytes);
    Ok(out)
}

/// Decodes and validates a `DKSV` SPIR-V payload envelope.
pub fn decode_dksv_envelope(data: &[u8]) -> Result<DksvPayload, String> {
    if data.len() < 20 {
        return Err(format!("DKSV envelope truncated ({} < 20 bytes)", data.len()));
    }
    if data[0..4] != DKSV_MAGIC {
        return Err(format!("invalid DKSV magic: {:?}", &data[0..4]));
    }
    let version = read_u32(data, 4)?;
    if version != DKSV_VERSION {
        return Err(format!("unsupported DKSV version {version} (expected {DKSV_VERSION})"));
    }
    let entry_len = read_u32(data, 8)? as usize;
    let stage = ShaderStage::from_byte(data[12])?;
    if data[13..16] != [0, 0, 0] {
        return Err(format!("non-zero DKSV reserved bytes: {:?}", &data[13..16]));
    }
    let spirv_byte_len = read_u32(data, 16)? as usize;
    if entry_len == 0 {
        return Err("DKSV entry_len is 0".into());
    }
    if spirv_byte_len == 0 || spirv_byte_len % 4 != 0 {
        return Err(format!(
            "DKSV spirv_byte_len ({spirv_byte_len}) must be a non-zero multiple of 4"
        ));
    }
    let name_end = 20usize
        .checked_add(entry_len)
        .ok_or_else(|| "DKSV entry_len overflow".to_string())?;
    let total_end = name_end
        .checked_add(spirv_byte_len)
        .ok_or_else(|| "DKSV spirv_byte_len overflow".to_string())?;
    if total_end > data.len() {
        return Err(format!(
            "DKSV payload out of bounds: need {total_end} bytes, have {}",
            data.len()
        ));
    }
    let entry_name = std::str::from_utf8(&data[20..name_end])
        .map_err(|e| format!("invalid UTF-8 in DKSV entry_name: {e}"))?
        .to_string();
    let spirv_bytes = data[name_end..total_end].to_vec();
    if spirv_bytes.len() < 20 || spirv_bytes[0..4] != SPIRV_MAGIC_LE {
        return Err("DKSV SPIR-V payload missing magic 0x07230203".into());
    }
    Ok(DksvPayload {
        version,
        stage,
        entry_name,
        spirv_bytes,
    })
}

fn push_tag(buf: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) -> Result<(), String> {
    let sz = u16::try_from(payload.len())
        .map_err(|_| format!("MTLB tag {:?} payload too large ({} bytes)", tag, payload.len()))?;
    buf.extend_from_slice(tag);
    buf.extend_from_slice(&sz.to_le_bytes());
    buf.extend_from_slice(payload);
    Ok(())
}

/// Packs one or more compiled shader functions into a spec-valid Apple `MTLB` container carrying
/// `DKSV` SPIR-V payloads.
pub fn pack_mtlb(functions: &[MtlbFunction], opts: &MtlbOptions) -> Result<Vec<u8>, String> {
    if functions.is_empty() {
        return Err("cannot pack empty MTLB library (0 functions)".into());
    }

    let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(functions.len());
    let mut bitcode_section = Vec::new();
    let mut bitcode_offsets = Vec::with_capacity(functions.len());

    for func in functions {
        let dksv = encode_dksv_envelope(&func.name, func.stage, &func.spirv_bytes)?;
        bitcode_offsets.push(bitcode_section.len() as u64);
        bitcode_section.extend_from_slice(&dksv);
        payloads.push(dksv);
    }

    // Build public and private metadata sections (8 bytes per function: u32 LE payload len=4 + "ENDT").
    let mut public_meta = Vec::with_capacity(functions.len() * 8);
    let mut private_meta = Vec::with_capacity(functions.len() * 8);
    for _ in functions {
        public_meta.extend_from_slice(&4u32.to_le_bytes());
        public_meta.extend_from_slice(b"ENDT");
        private_meta.extend_from_slice(&4u32.to_le_bytes());
        private_meta.extend_from_slice(b"ENDT");
    }

    // Build function list entries matching Apple's standard `MTLB` tags (`NAME`, `TYPE`, `HASH`,
    // `OFFT`, `VERS`, `MDSZ`, `ENDT`) and M7's `LIB_NEW` parser cleanly.
    let mut func_entries = Vec::new();
    for (idx, func) in functions.iter().enumerate() {
        let mut body = Vec::new();
        let mut name_z = func.name.as_bytes().to_vec();
        name_z.push(0);
        push_tag(&mut body, b"NAME", &name_z)?;
        push_tag(&mut body, b"TYPE", &[func.stage as u8])?;
        let digest = sha256(&payloads[idx]);
        push_tag(&mut body, b"HASH", &digest)?;
        let pub_off = (idx as u64) * 8;
        let priv_off = (idx as u64) * 8;
        let bc_off = bitcode_offsets[idx];
        let mut offt = [0u8; 24];
        offt[0..8].copy_from_slice(&pub_off.to_le_bytes());
        offt[8..16].copy_from_slice(&priv_off.to_le_bytes());
        offt[16..24].copy_from_slice(&bc_off.to_le_bytes());
        push_tag(&mut body, b"OFFT", &offt)?;
        let mut vers = [0u8; 8];
        vers[0..2].copy_from_slice(&opts.air_major.to_le_bytes());
        vers[2..4].copy_from_slice(&opts.air_minor.to_le_bytes());
        vers[4..6].copy_from_slice(&opts.lang_major.to_le_bytes());
        vers[6..8].copy_from_slice(&opts.lang_minor.to_le_bytes());
        push_tag(&mut body, b"VERS", &vers)?;
        push_tag(&mut body, b"MDSZ", &(payloads[idx].len() as u64).to_le_bytes())?;
        body.extend_from_slice(b"ENDT");

        let entry_len = u32::try_from(4 + body.len())
            .map_err(|_| "MTLB function entry exceeds u32::MAX".to_string())?;
        func_entries.extend_from_slice(&entry_len.to_le_bytes());
        func_entries.extend_from_slice(&body);
    }

    let func_list_offset = MTLB_HEADER_SIZE as u64;
    let func_list_size = func_entries.len() as u64;
    // Matches real Apple MTLB layout: count (4B) + func_entries + trailing extended-header ENDT (4B).
    let public_meta_offset = func_list_offset + 4 + func_list_size + 4;
    let public_meta_size = public_meta.len() as u64;
    let private_meta_offset = public_meta_offset + public_meta_size;
    let private_meta_size = private_meta.len() as u64;
    let bitcode_offset = private_meta_offset + private_meta_size;
    let bitcode_size = bitcode_section.len() as u64;
    let file_size = bitcode_offset + bitcode_size;

    let mut out = Vec::with_capacity(file_size as usize);
    out.extend_from_slice(&MTLB_MAGIC);
    out.extend_from_slice(&opts.platform.to_le_bytes());
    out.extend_from_slice(&opts.format_major.to_le_bytes());
    out.extend_from_slice(&opts.format_minor.to_le_bytes());
    out.push(opts.file_type);
    out.push(opts.os);
    out.extend_from_slice(&opts.os_major.to_le_bytes());
    out.extend_from_slice(&opts.os_minor.to_le_bytes());
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&func_list_offset.to_le_bytes());
    out.extend_from_slice(&func_list_size.to_le_bytes());
    out.extend_from_slice(&public_meta_offset.to_le_bytes());
    out.extend_from_slice(&public_meta_size.to_le_bytes());
    out.extend_from_slice(&private_meta_offset.to_le_bytes());
    out.extend_from_slice(&private_meta_size.to_le_bytes());
    out.extend_from_slice(&bitcode_offset.to_le_bytes());
    out.extend_from_slice(&bitcode_size.to_le_bytes());
    debug_assert_eq!(out.len(), MTLB_HEADER_SIZE);

    out.extend_from_slice(&(functions.len() as u32).to_le_bytes());
    out.extend_from_slice(&func_entries);
    out.extend_from_slice(b"ENDT");
    out.extend_from_slice(&public_meta);
    out.extend_from_slice(&private_meta);
    out.extend_from_slice(&bitcode_section);
    debug_assert_eq!(out.len() as u64, file_size);
    Ok(out)
}

/// Parses and validates an Apple `MTLB` library containing `DKSV` SPIR-V payloads, checking header
/// section bounds, tag framing, SHA-256 `HASH` integrity, and `DKSV` SPIR-V magic.
pub fn parse_mtlb(data: &[u8]) -> Result<ParsedMtlb, String> {
    if data.len() < MTLB_HEADER_SIZE {
        return Err(format!("MTLB file too small ({} < {MTLB_HEADER_SIZE} bytes)", data.len()));
    }
    if data[0..4] != MTLB_MAGIC {
        return Err(format!("invalid MTLB magic: {:?}", &data[0..4]));
    }
    let platform = read_u16(data, 4)?;
    let format_major = read_u16(data, 6)?;
    let format_minor = read_u16(data, 8)?;
    let file_type = data[10];
    let os = data[11];
    let os_major = read_u16(data, 12)?;
    let os_minor = read_u16(data, 14)?;
    let file_size = read_u64(data, 16)?;
    if file_size as usize != data.len() {
        return Err(format!(
            "MTLB file_size header mismatch: header={file_size}, actual={}",
            data.len()
        ));
    }
    let func_list_offset = read_u64(data, 0x18)?;
    let func_list_size = read_u64(data, 0x20)?;
    let public_meta_offset = read_u64(data, 0x28)?;
    let public_meta_size = read_u64(data, 0x30)?;
    let private_meta_offset = read_u64(data, 0x38)?;
    let private_meta_size = read_u64(data, 0x40)?;
    let bitcode_offset = read_u64(data, 0x48)?;
    let bitcode_size = read_u64(data, 0x50)?;

    for (label, off, sz) in [
        ("funclist", func_list_offset, func_list_size),
        ("public_meta", public_meta_offset, public_meta_size),
        ("private_meta", private_meta_offset, private_meta_size),
        ("bitcode", bitcode_offset, bitcode_size),
    ] {
        let end = off
            .checked_add(sz)
            .ok_or_else(|| format!("MTLB {label} section overflow"))?;
        if end > file_size {
            return Err(format!("MTLB {label} section exceeds file_size ({end} > {file_size})"));
        }
    }

    let fo = func_list_offset as usize;
    let n_funcs = read_u32(data, fo)? as usize;
    let mut cursor = fo + 4;
    let list_end = cursor
        .checked_add(func_list_size as usize)
        .ok_or_else(|| "MTLB function list end overflow".to_string())?;
    if list_end > data.len() {
        return Err("MTLB function list exceeds file bounds".into());
    }

    let mut functions = Vec::with_capacity(n_funcs);
    for idx in 0..n_funcs {
        if cursor + 4 > list_end {
            return Err(format!("MTLB function entry {idx} truncated"));
        }
        let entry_len = read_u32(data, cursor)? as usize;
        if entry_len < 8 || cursor + entry_len > list_end {
            return Err(format!(
                "MTLB function entry {idx} invalid length {entry_len}"
            ));
        }
        let entry_end = cursor + entry_len;
        let mut q = cursor + 4;

        let mut func_index = None;
        let mut name: Option<String> = None;
        let mut stage: Option<ShaderStage> = None;
        let mut hash: Option<[u8; 32]> = None;
        let mut offt: Option<(u64, u64, u64)> = None;
        let mut mdsz: Option<u64> = None;
        let mut vers: Option<[u16; 4]> = None;
        let mut raw_tags = Vec::new();
        let mut saw_endt = false;

        while q < entry_end {
            if q + 4 > entry_end {
                return Err(format!("MTLB function {idx} tag header truncated"));
            }
            let tag: [u8; 4] = data[q..q + 4].try_into().unwrap();
            q += 4;
            raw_tags.push(tag);
            if &tag == b"ENDT" {
                saw_endt = true;
                break;
            }
            if q + 2 > entry_end {
                return Err(format!("MTLB function {idx} tag {:?} length truncated", tag));
            }
            let sz = read_u16(data, q)? as usize;
            q += 2;
            if q + sz > entry_end {
                return Err(format!("MTLB function {idx} tag {:?} payload truncated", tag));
            }
            let val = &data[q..q + sz];
            q += sz;
            match &tag {
                b"FUNC" if sz == 4 => {
                    func_index = Some(u32::from_le_bytes(val.try_into().unwrap()));
                }
                b"NAME" => {
                    let trimmed = val.strip_suffix(&[0]).unwrap_or(val);
                    name = Some(
                        std::str::from_utf8(trimmed)
                            .map_err(|e| format!("invalid UTF-8 NAME tag: {e}"))?
                            .to_string(),
                    );
                }
                b"TYPE" if sz == 1 => {
                    stage = Some(ShaderStage::from_byte(val[0])?);
                }
                b"HASH" if sz == 32 => {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(val);
                    hash = Some(arr);
                }
                b"OFFT" if sz == 24 => {
                    offt = Some((
                        u64::from_le_bytes(val[0..8].try_into().unwrap()),
                        u64::from_le_bytes(val[8..16].try_into().unwrap()),
                        u64::from_le_bytes(val[16..24].try_into().unwrap()),
                    ));
                }
                b"MDSZ" if sz == 8 => {
                    mdsz = Some(u64::from_le_bytes(val.try_into().unwrap()));
                }
                b"VERS" if sz == 8 => {
                    vers = Some([
                        u16::from_le_bytes(val[0..2].try_into().unwrap()),
                        u16::from_le_bytes(val[2..4].try_into().unwrap()),
                        u16::from_le_bytes(val[4..6].try_into().unwrap()),
                        u16::from_le_bytes(val[6..8].try_into().unwrap()),
                    ]);
                }
                _ => {}
            }
        }
        if !saw_endt {
            return Err(format!("MTLB function {idx} missing ENDT terminator"));
        }

        let name = name.ok_or_else(|| format!("MTLB function {idx} missing NAME tag"))?;
        let stage = stage.ok_or_else(|| format!("MTLB function {idx} missing TYPE tag"))?;
        let hash = hash.ok_or_else(|| format!("MTLB function {idx} missing HASH tag"))?;
        let (pub_off, priv_off, bc_rel) =
            offt.ok_or_else(|| format!("MTLB function {idx} missing OFFT tag"))?;
        let payload_size = mdsz.ok_or_else(|| format!("MTLB function {idx} missing MDSZ tag"))?;

        let abs_start = bitcode_offset
            .checked_add(bc_rel)
            .ok_or_else(|| "MTLB bitcode offset overflow".to_string())?;
        let abs_end = abs_start
            .checked_add(payload_size)
            .ok_or_else(|| "MTLB payload size overflow".to_string())?;
        if abs_end > bitcode_offset + bitcode_size {
            return Err(format!(
                "MTLB function '{name}' payload out of bitcode section bounds"
            ));
        }
        let payload_slice = &data[abs_start as usize..abs_end as usize];
        let actual_hash = sha256(payload_slice);
        if actual_hash != hash {
            return Err(format!("MTLB function '{name}' SHA-256 HASH mismatch"));
        }
        let dksv = decode_dksv_envelope(payload_slice)?;
        if dksv.entry_name != name {
            return Err(format!(
                "MTLB NAME '{}' disagrees with DKSV entry_name '{}'",
                name, dksv.entry_name
            ));
        }
        if dksv.stage != stage {
            return Err(format!(
                "MTLB TYPE {:?} disagrees with DKSV stage {:?}",
                stage, dksv.stage
            ));
        }

        functions.push(ParsedMtlbFunction {
            func_index,
            name,
            stage,
            hash,
            public_offset: pub_off,
            private_offset: priv_off,
            bitcode_offset: bc_rel,
            payload_size,
            version_tags: vers,
            raw_tags,
            dksv,
        });
        cursor = entry_end;
    }

    Ok(ParsedMtlb {
        platform,
        format_major,
        format_minor,
        file_type,
        os,
        os_major,
        os_minor,
        file_size,
        func_list_offset,
        func_list_size,
        public_meta_offset,
        public_meta_size,
        private_meta_offset,
        private_meta_size,
        bitcode_offset,
        bitcode_size,
        functions,
    })
}

fn read_u16(data: &[u8], off: usize) -> Result<u16, String> {
    data.get(off..off + 2)
        .map(|s| u16::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| format!("out of bounds u16 at offset {off}"))
}

fn read_u32(data: &[u8], off: usize) -> Result<u32, String> {
    data.get(off..off + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| format!("out of bounds u32 at offset {off}"))
}

fn read_u64(data: &[u8], off: usize) -> Result<u64, String> {
    data.get(off..off + 8)
        .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| format!("out of bounds u64 at offset {off}"))
}
