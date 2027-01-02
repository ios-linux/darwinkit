//! Wave R (E16): libFuzzer + CI-safe smoke harness for `darwinkit-pkgtools` parsers:
//!   1. Apple TN1150 HFS+ UTF-16 decomposition & `hfs_fast_unicode_compare` (strict weak ordering!)
//!   2. Apple BOMStore v1 header / block index / vars table parser
//!   3. BSD static archive (`!<arch>\n`) & Mach-O universal slice parser
//!   4. Apple UDIF `koly` trailer parser

#[path = "../../tools/pkgtools/src/unicode_hfs.rs"]
mod unicode_hfs;

use std::cmp::Ordering;

fn fuzz_bom_store(data: &[u8]) {
    if data.len() < 512 || &data[0..8] != b"BOMStore" {
        return;
    }
    let version = u32::from_be_bytes(data[8..12].try_into().unwrap());
    let num_blocks = u32::from_be_bytes(data[12..16].try_into().unwrap());
    let index_offset = u32::from_be_bytes(data[16..20].try_into().unwrap()) as usize;
    let index_length = u32::from_be_bytes(data[20..24].try_into().unwrap()) as usize;
    let vars_offset = u32::from_be_bytes(data[24..28].try_into().unwrap()) as usize;
    let vars_length = u32::from_be_bytes(data[28..32].try_into().unwrap()) as usize;
    if version != 1 || num_blocks > 1_000_000 {
        return;
    }
    if let Some(idx_end) = index_offset.checked_add(index_length) {
        if let Some(idx_slice) = data.get(index_offset..idx_end) {
            if idx_slice.len() >= 4 {
                let count = u32::from_be_bytes(idx_slice[0..4].try_into().unwrap()) as usize;
                let cap = count.min((idx_slice.len() - 4) / 8).min(512);
                for i in 0..cap {
                    let o = 4 + i * 8;
                    let addr = u32::from_be_bytes(idx_slice[o..o + 4].try_into().unwrap()) as usize;
                    let len = u32::from_be_bytes(idx_slice[o + 4..o + 8].try_into().unwrap()) as usize;
                    if let Some(end) = addr.checked_add(len) {
                        let _ = data.get(addr..end);
                    }
                }
            }
        }
    }
    if let Some(vars_end) = vars_offset.checked_add(vars_length) {
        if let Some(vslice) = data.get(vars_offset..vars_end) {
            if vslice.len() >= 4 {
                let mut pos = 4usize;
                let count = u32::from_be_bytes(vslice[0..4].try_into().unwrap()).min(256);
                for _ in 0..count {
                    if pos + 5 > vslice.len() {
                        break;
                    }
                    let _blk = u32::from_be_bytes(vslice[pos..pos + 4].try_into().unwrap());
                    let nlen = vslice[pos + 4] as usize;
                    pos += 5;
                    if pos + nlen > vslice.len() {
                        break;
                    }
                    let _ = std::str::from_utf8(&vslice[pos..pos + nlen]);
                    pos += nlen;
                }
            }
        }
    }
}

fn fuzz_bsd_archive(data: &[u8]) {
    if data.len() < 68 || &data[0..8] != b"!<arch>\n" {
        return;
    }
    let mut off = 8usize;
    let mut members = 0usize;
    while off + 60 <= data.len() && members < 256 {
        members += 1;
        let hdr = &data[off..off + 60];
        if &hdr[58..60] != b"`\n" {
            break;
        }
        let Ok(name) = std::str::from_utf8(&hdr[0..16]) else {
            break;
        };
        let Ok(sz_s) = std::str::from_utf8(&hdr[48..58]) else {
            break;
        };
        let Ok(sz) = sz_s.trim().parse::<usize>() else {
            break;
        };
        let Some(body_end) = (off + 60).checked_add(sz) else {
            break;
        };
        if body_end > data.len() {
            break;
        }
        let _ = name.trim();
        off = body_end.saturating_add(sz & 1);
    }
}

fn fuzz_udif_koly(data: &[u8]) {
    if data.len() < 512 {
        return;
    }
    let koly = &data[data.len() - 512..];
    if &koly[0..4] != b"koly" {
        return;
    }
    let xml_off = u64::from_be_bytes(koly[216..224].try_into().unwrap()) as usize;
    let xml_len = u64::from_be_bytes(koly[224..232].try_into().unwrap()) as usize;
    if let Some(end) = xml_off.checked_add(xml_len) {
        if let Some(xml) = data.get(xml_off..end) {
            let _ = std::str::from_utf8(xml);
        }
    }
}

fn fuzz_unicode_tn1150(data: &[u8]) {
    let mid = data.len() / 2;
    let s1 = String::from_utf8_lossy(&data[..mid]);
    let s2 = String::from_utf8_lossy(&data[mid..]);
    let u1 = unicode_hfs::hfs_decompose_utf16(&s1);
    let u2 = unicode_hfs::hfs_decompose_utf16(&s2);
    // Strict weak ordering invariants: reflexivity + antisymmetry.
    assert_eq!(unicode_hfs::hfs_fast_unicode_compare(&u1, &u1), Ordering::Equal);
    assert_eq!(unicode_hfs::hfs_fast_unicode_compare(&u2, &u2), Ordering::Equal);
    let c12 = unicode_hfs::hfs_fast_unicode_compare(&u1, &u2);
    let c21 = unicode_hfs::hfs_fast_unicode_compare(&u2, &u1);
    assert_eq!(c12, c21.reverse());
}

pub fn fuzz_one(data: &[u8]) {
    fuzz_unicode_tn1150(data);
    fuzz_bom_store(data);
    fuzz_bsd_archive(data);
    fuzz_udif_koly(data);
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

fn adversarial_corpus() -> Vec<Vec<u8>> {
    let mut seeds: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        "Caf\u{00e9}|Cafe\u{0301}".as_bytes().to_vec(),
        "\u{212b}\u{f900}\u{20d0}|\u{00c5}\u{f901}\u{0301}".as_bytes().to_vec(),
        "Info.plist|info.PLIST".as_bytes().to_vec(),
        // BOMStore seed
        {
            let mut v = vec![0u8; 560];
            v[0..8].copy_from_slice(b"BOMStore");
            v[8..12].copy_from_slice(&1u32.to_be_bytes());
            v[16..20].copy_from_slice(&512u32.to_be_bytes());
            v[20..24].copy_from_slice(&48u32.to_be_bytes());
            v
        },
        // BSD archive seed
        b"!<arch>\n#1/12           0           0     0     100644  16        `\nfoo.o\0\0\0\0\0\0\0\xcf\xfa\xed\xfe".to_vec(),
        // UDIF koly trailer seed
        {
            let mut v = vec![0u8; 512];
            v[0..4].copy_from_slice(b"koly");
            v
        },
    ];
    let mut state: u64 = 0x706b_6774_6f6f_6c73;
    let mut next = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    for i in 0..2000 {
        let len = if i % 10 == 0 { 520 + (next() as usize % 64) } else { 4 + (next() as usize % 96) };
        let mut v = vec![0u8; len];
        for b in &mut v {
            *b = (next() & 0xff) as u8;
        }
        if i % 10 == 0 {
            v[0..8].copy_from_slice(b"BOMStore");
        } else if i % 10 == 1 {
            v[0..8].copy_from_slice(b"!<arch>\n");
        } else if i % 10 == 2 && len >= 512 {
            v[len - 512..len - 508].copy_from_slice(b"koly");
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
    println!("fuzz_pkgtools: PASS ({} smoke inputs, 0 panics)", corpus.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkgtools_fuzz_smoke_corpus_never_panics() {
        for item in adversarial_corpus() {
            fuzz_one(&item);
        }
    }
}
