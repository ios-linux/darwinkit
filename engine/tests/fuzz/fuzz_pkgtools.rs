//! Wave R (E16, M6): libFuzzer + CI-safe smoke harness exercising the REAL `darwinkit-pkgtools` library parsers:
//!   1. `darwinkit_pkgtools::unicode_hfs::{hfs_decompose_utf16, hfs_fast_unicode_compare}` (strict weak ordering!)
//!   2. `darwinkit_pkgtools::lipo::parse_macho_or_archive_for_fuzz` (real Fat32/Fat64/Mach-O/BSD-archive parser!)
//!   3. `darwinkit_pkgtools::libtool::decode_response_bytes` (real UTF-16LE/BE/UTF-8 quote/escape tokenizer!)

use darwinkit_pkgtools::{libtool, lipo, unicode_hfs};
use std::cmp::Ordering;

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
    lipo::parse_macho_or_archive_for_fuzz(data);
    let _ = libtool::decode_response_bytes(data);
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
        // BSD archive seed (exercising lipo::parse_archive_cpu)
        b"!<arch>\n#1/12           0           0     0     100644  16        `\nfoo.o\0\0\0\0\0\0\0\xcf\xfa\xed\xfe".to_vec(),
        // Fat32 header with overflowing slice
        {
            let mut v = vec![0u8; 40];
            v[0..4].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            v[4..8].copy_from_slice(&1u32.to_be_bytes());
            v[16..20].copy_from_slice(&0xFFFF_FFF0u32.to_be_bytes());
            v[20..24].copy_from_slice(&0x100u32.to_be_bytes());
            v
        },
        // UTF-16LE response file with quotes & escapes (exercising libtool::decode_response_bytes)
        {
            let mut v = vec![0xFFu8, 0xFE];
            for ch in "\"C:\\Users\\O'Brien\\a b.o\" 'libfoo.a' -arch_only arm64".encode_utf16() {
                v.extend_from_slice(&ch.to_le_bytes());
            }
            v
        },
        // UTF-16BE response file
        {
            let mut v = vec![0xFEu8, 0xFF];
            for ch in "foo.o bar.o".encode_utf16() {
                v.extend_from_slice(&ch.to_be_bytes());
            }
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
        let len = 4 + (next() as usize % 160);
        let mut v = vec![0u8; len];
        for b in &mut v {
            *b = (next() & 0xff) as u8;
        }
        if i % 5 == 0 && len >= 8 {
            v[0..8].copy_from_slice(b"!<arch>\n");
        } else if i % 5 == 1 && len >= 8 {
            v[0..4].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        } else if i % 5 == 2 && len >= 8 {
            v[0..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
        } else if i % 5 == 3 && len >= 4 {
            v[0..2].copy_from_slice(&[0xFF, 0xFE]);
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
    println!("fuzz_pkgtools: PASS ({} smoke inputs via real darwinkit-pkgtools parsers, 0 panics)", corpus.len());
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
