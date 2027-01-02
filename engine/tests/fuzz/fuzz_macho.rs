//! Wave R (E16): libFuzzer + CI-safe smoke harness for Mach-O (thin/fat/load commands/function_entries).
//! Exercises `x86sim_core::macho::{Fat, LoadCommands, Header, FileImage, arm64_slice, function_entries}`
//! across malformed fat/thin headers, truncated LC_SEGMENT_64/LC_SYMTAB/LC_FUNCTION_STARTS, huge nsects,
//! and corrupt `__unwind_info` tables to guarantee zero panics, zero OOMs, and zero integer overflows.

use x86sim_core::macho::{
    arm64_slice, function_entries, Fat, FileImage, Header, LoadCommands, CPU_TYPE_ARM64, FAT_MAGIC,
    FAT_MAGIC_64, MH_EXECUTE, MH_MAGIC, MH_MAGIC_64,
};

pub fn fuzz_one(data: &[u8]) {
    if let Some(fat) = Fat::parse(data) {
        for _arch in fat.archs().take(64) {}
    }
    if let Some(cmds) = LoadCommands::new(data) {
        for _cmd in cmds.take(256) {}
    }
    let _ = arm64_slice(data);
    if let Some(hdr) = Header::parse(data) {
        let _ = hdr.is_loadable();
        let _ = hdr.vm_span();
        let _ = hdr.base();
        let _ = hdr.text_vmaddr();
        let _ = hdr.code_ranges();
        let _ = hdr.linkedit_addr(0);
    }
    if let Some(img) = FileImage::parse(data) {
        let _ = function_entries(&img.header, &img);
    }
}

#[cfg(feature = "libfuzzer")]
#[no_mangle]
pub extern "C" fn LLVMFuzzerTestOneInput(data: *const u8, size: usize) -> i32 {
    if !data.is_null() {
        let slice = unsafe { std::slice::from_raw_parts(data, size) };
        fuzz_one(slice);
    }
    0
}

fn build_thin_arm64(cmds: &[(u32, &[u8])]) -> Vec<u8> {
    let sizeofcmds: u32 = cmds.iter().map(|(_, p)| (8 + p.len()) as u32).sum();
    let mut b = Vec::new();
    for w in [
        MH_MAGIC_64,
        CPU_TYPE_ARM64,
        0,
        MH_EXECUTE,
        cmds.len() as u32,
        sizeofcmds,
        0,
        0,
    ] {
        b.extend_from_slice(&w.to_le_bytes());
    }
    for (cmd, payload) in cmds {
        b.extend_from_slice(&cmd.to_le_bytes());
        b.extend_from_slice(&((8 + payload.len()) as u32).to_le_bytes());
        b.extend_from_slice(payload);
    }
    b
}

fn adversarial_corpus() -> Vec<Vec<u8>> {
    let mut seeds: Vec<Vec<u8>> = vec![
        vec![],
        MH_MAGIC.to_le_bytes().to_vec(),
        MH_MAGIC_64.to_le_bytes().to_vec(),
        FAT_MAGIC.to_be_bytes().to_vec(),
        FAT_MAGIC_64.to_be_bytes().to_vec(),
        // Truncated LC_SEGMENT_64 (cmdsize = 16 < 72): regression test for checked bounds!
        build_thin_arm64(&[(0x19, &[0u8; 8])]),
        // Truncated LC_FUNCTION_STARTS (cmdsize = 8 < 16) and LC_SYMTAB (cmdsize = 12 < 24)
        build_thin_arm64(&[(0x26, &[]), (0x2, &[0u8; 4])]),
        // LC_SEGMENT_64 claiming nsects = u32::MAX inside a 72-byte command
        {
            let mut seg = vec![0u8; 64];
            seg[0..6].copy_from_slice(b"__TEXT");
            seg[56..60].copy_from_slice(&u32::MAX.to_le_bytes()); // nsects at off+64 (payload+56)
            build_thin_arm64(&[(0x19, &seg)])
        },
        // Fat32 header with overflowing offset + size
        {
            let mut f = Vec::new();
            f.extend_from_slice(&FAT_MAGIC.to_be_bytes());
            f.extend_from_slice(&1u32.to_be_bytes());
            f.extend_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
            f.extend_from_slice(&0u32.to_be_bytes());
            f.extend_from_slice(&0xffff_fff0u32.to_be_bytes());
            f.extend_from_slice(&0x100u32.to_be_bytes());
            f.extend_from_slice(&14u32.to_be_bytes());
            f
        },
        // Valid arm64 thin Mach-O with __TEXT + __LINKEDIT + LC_FUNCTION_STARTS + LC_SYMTAB
        {
            let mut seg_text = vec![0u8; 64 + 80];
            seg_text[0..6].copy_from_slice(b"__TEXT");
            seg_text[16..24].copy_from_slice(&0x1_0000_0000u64.to_le_bytes()); // vmaddr
            seg_text[24..32].copy_from_slice(&0x4000u64.to_le_bytes()); // vmsize
            seg_text[32..40].copy_from_slice(&0u64.to_le_bytes()); // fileoff
            seg_text[40..48].copy_from_slice(&0x400u64.to_le_bytes()); // filesize
            seg_text[52..56].copy_from_slice(&5u32.to_le_bytes()); // initprot = r-x
            seg_text[56..60].copy_from_slice(&1u32.to_le_bytes()); // nsects = 1
            // Section __text
            seg_text[64..70].copy_from_slice(b"__text");
            seg_text[80..86].copy_from_slice(b"__TEXT");
            seg_text[96..104].copy_from_slice(&0x1_0000_0100u64.to_le_bytes()); // addr
            seg_text[104..112].copy_from_slice(&0x100u64.to_le_bytes()); // size
            seg_text[112..116].copy_from_slice(&0x100u32.to_le_bytes()); // offset
            seg_text[128..132].copy_from_slice(&0x8000_0400u32.to_le_bytes()); // pure+some insns

            let mut seg_le = vec![0u8; 64];
            seg_le[0..10].copy_from_slice(b"__LINKEDIT");
            seg_le[16..24].copy_from_slice(&0x1_0000_4000u64.to_le_bytes());
            seg_le[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
            seg_le[32..40].copy_from_slice(&0x200u64.to_le_bytes());
            seg_le[40..48].copy_from_slice(&0x100u64.to_le_bytes());
            seg_le[52..56].copy_from_slice(&1u32.to_le_bytes());

            let mut fs = vec![0u8; 8];
            fs[0..4].copy_from_slice(&0x200u32.to_le_bytes());
            fs[4..8].copy_from_slice(&8u32.to_le_bytes());

            let mut b = build_thin_arm64(&[(0x19, &seg_text), (0x19, &seg_le), (0x26, &fs)]);
            b.resize(0x400, 0);
            // ULEB128 delta 0x100 (0x80, 0x02), delta 0x10 (0x10), terminator 0x00
            b[0x200] = 0x80;
            b[0x201] = 0x02;
            b[0x202] = 0x10;
            b[0x203] = 0x00;
            b
        },
    ];

    let mut state: u64 = 0x6d61_6368_6f5f_0061;
    let mut next = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    for i in 0..2000 {
        let len = 32 + (next() as usize % 384);
        let mut v = vec![0u8; len];
        for b in &mut v {
            *b = (next() & 0xff) as u8;
        }
        match i % 4 {
            0 => {
                v[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
                v[4..8].copy_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
            }
            1 => {
                v[0..4].copy_from_slice(&FAT_MAGIC.to_be_bytes());
            }
            2 => {
                v[0..4].copy_from_slice(&FAT_MAGIC_64.to_be_bytes());
            }
            _ => {
                v[0..4].copy_from_slice(&MH_MAGIC.to_le_bytes());
            }
        }
        seeds.push(v);
    }
    seeds
}

#[cfg(not(feature = "libfuzzer"))]
fn main() {
    let corpus = adversarial_corpus();
    for item in &corpus {
        fuzz_one(item);
    }
    println!("fuzz_macho: PASS ({} smoke inputs, 0 panics)", corpus.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macho_fuzz_smoke_corpus_never_panics() {
        let corpus = adversarial_corpus();
        for item in &corpus {
            fuzz_one(item);
        }
        // Verify our valid arm64 thin Mach-O seed actually extracts the 2 function entries!
        let valid = &corpus[9];
        let img = FileImage::parse(valid).expect("valid arm64 thin Mach-O seed must parse");
        let entries = function_entries(&img.header, &img);
        assert_eq!(entries, vec![0x1_0000_0100, 0x1_0000_0110]);
    }
}
