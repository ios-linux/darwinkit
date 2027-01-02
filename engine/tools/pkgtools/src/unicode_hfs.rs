//! Apple TN1150 HFS+ Fast Unicode Decomposition & Case-Insensitive Comparison.
//!
//! Reference: Apple Technical Note TN1150 ("HFS Plus Volume Format"), sections
//! "Unicode Subtleties" and "Case-Insensitive String Comparison" (FastUnicodeCompare).
//!
//! Implements the exact frozen Unicode 3.2 HFS+ decomposition exclusions and the frozen
//! TN1150 BMP case-folding / ignorable code-unit table so HFS+ catalog B-trees match XNU
//! and `fsck_hfs` key ordering exactly.

use std::cmp::Ordering;
use unicode_normalization::UnicodeNormalization;

/// Characters that MUST NOT be decomposed in HFS+ (Apple TN1150 + Unicode 3.2 freeze).
///
/// Per TN1150:
/// - `0x2000..=0x2FFF`, `0xF900..=0xFAFF`, and `0x2F800..=0x2FAFF` are excluded from canonical
///   decomposition. Note that `0x20D0..=0x20FF` (Combining Diacritical Marks for Symbols) has no
///   canonical decompositions of its own and is kept inside combining-mark reordering spans so
///   adjacent combining marks reorder identically to XNU.
/// - The 24 starters listed explicitly below gained canonical decompositions only after
///   Unicode 3.2 (Balinese, Kaithi, Chakma, Grantha, Tirhuta, Siddham, Dives Akuru) and remain
///   composed under HFS+ Unicode 3.2 NFD.
#[inline]
fn is_hfs_decomposition_excluded(cp: u32) -> bool {
    matches!(
        cp,
        0x2000..=0x20CF
            | 0x2100..=0x2FFF
            | 0xF900..=0xFAFF
            | 0x2F800..=0x2FAFF
            | 0x1B06
            | 0x1B08
            | 0x1B0A
            | 0x1B0C
            | 0x1B0E
            | 0x1B12
            | 0x1B3B
            | 0x1B3D
            | 0x1B40
            | 0x1B41
            | 0x1B43
            | 0x1109A
            | 0x1109C
            | 0x110AB
            | 0x1112E
            | 0x1112F
            | 0x1134B
            | 0x1134C
            | 0x114BB
            | 0x114BC
            | 0x114BE
            | 0x115BA
            | 0x115BB
            | 0x11938
    )
}

/// Decompose a UTF-8 string into Apple HFS+ Unicode 3.2 NFD UTF-16 code units.
/// Runs `.nfd()` over contiguous non-excluded spans so adjacent combining marks are canonically
/// reordered per Apple TN1150, while leaving excluded ranges and post-Unicode-3.2 starters
/// verbatim.
pub fn hfs_decompose_utf16(input: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(input.len());
    let mut buf = [0u16; 2];
    let mut span_start: Option<usize> = None;

    let flush_span = |s: &str, out: &mut Vec<u16>, buf: &mut [u16; 2]| {
        for d in s.nfd() {
            out.extend_from_slice(d.encode_utf16(buf));
        }
    };

    for (byte_idx, ch) in input.char_indices() {
        if is_hfs_decomposition_excluded(ch as u32) {
            if let Some(start) = span_start.take() {
                flush_span(&input[start..byte_idx], &mut out, &mut buf);
            }
            out.extend_from_slice(ch.encode_utf16(&mut buf));
        } else if span_start.is_none() {
            span_start = Some(byte_idx);
        }
    }
    if let Some(start) = span_start {
        flush_span(&input[start..], &mut out, &mut buf);
    }
    out
}

/// Apple TN1150 FastUnicodeCompare ignorable code units (the exact 16 entries mapped to `0x0000`
/// in XNU's `gLowerCaseTable`).
#[inline]
fn is_ignorable(u: u16) -> bool {
    matches!(u, 0x200C..=0x200F | 0x202A..=0x202E | 0x206A..=0x206F | 0xFEFF)
}

/// Exact frozen 1-to-1 BMP case-folding matching Apple TN1150 / XNU `FastUnicodeCompare`.
///
/// Only the frozen TN1150 BMP code points (pages `0x00`, `0x01`, `0x03`, `0x04`, `0x05`,
/// `0x10`, `0x21`, and `0xFF`) are folded; `0x0000` sorts as `0xFFFF`. Post-TN1150 Unicode
/// additions (e.g. `U+1E9E` sharp S, Cherokee, Georgian Mtavruli) and excluded symbols
/// (`U+2126` Ohm, `U+212A` Kelvin, `U+212B` Angstrom) are intentionally left unchanged.
///
/// Because catalog keys are already HFS+-decomposed, precomposed characters like `É` (`U+00C9`)
/// are decomposed to `[0x0045, 0x0301]` before comparison, so folding `0x0045 -> 0x0065` matches
/// `é` (`[0x0065, 0x0301]`).
#[inline]
fn hfs_fold_unit(u: u16) -> u16 {
    match u {
        // Page 0x00 (gLatinCaseFold)
        0x0000 => 0xFFFF,
        0x0041..=0x005A => u + 0x20,
        0x00C6 | 0x00D0 | 0x00D8 | 0x00DE => u + 0x20,

        // Page 0x01 (Latin Extended-A / Extended-B non-decomposable capitals)
        0x0110 => 0x0111,
        0x0126 => 0x0127,
        0x0132 => 0x0133,
        0x013F => 0x0140,
        0x0141 => 0x0142,
        0x014A => 0x014B,
        0x0152 => 0x0153,
        0x0166 => 0x0167,
        0x0181 => 0x0253,
        0x0182 => 0x0183,
        0x0184 => 0x0185,
        0x0186 => 0x0254,
        0x0187 => 0x0188,
        0x0189 => 0x0256,
        0x018A => 0x0257,
        0x018B => 0x018C,
        0x018E => 0x01DD,
        0x018F => 0x0259,
        0x0190 => 0x025B,
        0x0191 => 0x0192,
        0x0193 => 0x0260,
        0x0194 => 0x0263,
        0x0196 => 0x0269,
        0x0197 => 0x0268,
        0x0198 => 0x0199,
        0x019C => 0x026F,
        0x019D => 0x0272,
        0x019F => 0x0275,
        0x01A2 => 0x01A3,
        0x01A4 => 0x01A5,
        0x01A7 => 0x01A8,
        0x01A9 => 0x0283,
        0x01AC => 0x01AD,
        0x01AE => 0x0288,
        0x01B1 => 0x028A,
        0x01B2 => 0x028B,
        0x01B3 => 0x01B4,
        0x01B5 => 0x01B6,
        0x01B7 => 0x0292,
        0x01B8 => 0x01B9,
        0x01BC => 0x01BD,
        0x01C4 | 0x01C5 => 0x01C6,
        0x01C7 | 0x01C8 => 0x01C9,
        0x01CA | 0x01CB => 0x01CC,
        0x01E4 => 0x01E5,
        0x01F1 | 0x01F2 => 0x01F3,

        // Page 0x03 (Greek and Coptic)
        0x0391..=0x03A1 | 0x03A3..=0x03A9 => u + 0x20,
        0x03E2..=0x03EE if u % 2 == 0 => u + 1,

        // Page 0x04 (Cyrillic)
        0x0402 | 0x0404..=0x0406 | 0x0408..=0x040B | 0x040F => u + 0x50,
        0x0410..=0x0418 | 0x041A..=0x042F => u + 0x20,
        0x0460..=0x0474 | 0x0478..=0x0480 | 0x0490..=0x04BE if u % 2 == 0 => u + 1,
        0x04C3 | 0x04C7 | 0x04CB => u + 1,

        // Page 0x05 (Armenian)
        0x0531..=0x0556 => u + 0x30,

        // Page 0x10 (Georgian Asomtavruli -> Mkhedruli per TN1150 / Unicode 2.1)
        0x10A0..=0x10C5 => u + 0x30,

        // Page 0x21 (Roman numerals I..XVI -> i..xvi)
        0x2160..=0x216F => u + 0x10,

        // Page 0xFF (Fullwidth Latin A..Z -> a..z)
        0xFF21..=0xFF3A => u + 0x20,

        _ => u,
    }
}

/// Compare two HFS+-decomposed UTF-16 slices using Apple TN1150 FastUnicodeCompare.
pub fn hfs_fast_unicode_compare(a: &[u16], b: &[u16]) -> Ordering {
    let mut ia = 0usize;
    let mut ib = 0usize;
    loop {
        while ia < a.len() && is_ignorable(a[ia]) {
            ia += 1;
        }
        while ib < b.len() && is_ignorable(b[ib]) {
            ib += 1;
        }
        match (ia < a.len(), ib < b.len()) {
            (false, false) => return Ordering::Equal,
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            (true, true) => {
                let ca = hfs_fold_unit(a[ia]);
                let cb = hfs_fold_unit(b[ib]);
                if ca != cb {
                    return ca.cmp(&cb);
                }
                ia += 1;
                ib += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underscore_sorts_before_uppercase_and_lowercase_ascii() {
        // In HFS+ FastUnicodeCompare, 'A'..'Z' folds to 'a'..'z' (0x61..0x7A),
        // so '_' (0x5F) MUST sort before both 'A' and 'a'.
        let under = hfs_decompose_utf16("_CodeSignature");
        let upper = hfs_decompose_utf16("AppKit");
        let lower = hfs_decompose_utf16("alpha");
        assert_eq!(hfs_fast_unicode_compare(&under, &upper), Ordering::Less);
        assert_eq!(hfs_fast_unicode_compare(&under, &lower), Ordering::Less);
        assert_eq!(hfs_fast_unicode_compare(&lower, &upper), Ordering::Less);
    }

    #[test]
    fn accented_nfc_and_nfd_compare_equal_case_insensitively() {
        let nfc_upper = hfs_decompose_utf16("CAF\u{00C9}");
        let nfd_lower = hfs_decompose_utf16("cafe\u{0301}");
        assert_eq!(hfs_fast_unicode_compare(&nfc_upper, &nfd_lower), Ordering::Equal);

        let umlaut_upper = hfs_decompose_utf16("\u{00DC}ber");
        let umlaut_lower = hfs_decompose_utf16("u\u{0308}ber");
        assert_eq!(
            hfs_fast_unicode_compare(&umlaut_upper, &umlaut_lower),
            Ordering::Equal
        );
    }

    #[test]
    fn excluded_ranges_not_decomposed() {
        // U+212B (ANGSTROM SIGN) is in 0x2000..=0x2FFF and must NOT be decomposed by HFS+
        let ang = hfs_decompose_utf16("\u{212B}");
        assert_eq!(ang, vec![0x212B]);
        // Whereas U+00C5 (LATIN CAPITAL LETTER A WITH RING ABOVE) DOES decompose to A + U+030A
        let aring = hfs_decompose_utf16("\u{00C5}");
        assert_eq!(aring, vec![0x0041, 0x030A]);
    }

    #[test]
    fn tn1150_frozen_folding_and_ignorables_match_xnu() {
        // Post-Unicode-3.2 uppercase letters must NOT fold under TN1150:
        assert_eq!(hfs_fold_unit(0x1E9E), 0x1E9E); // Latin capital sharp S (not 0x00DF)
        assert_eq!(hfs_fold_unit(0x1C90), 0x1C90); // Georgian Mtavruli
        assert_eq!(hfs_fold_unit(0x13A0), 0x13A0); // Cherokee
        // Excluded symbols in 0x2000..=0x2FFF must NOT fold to precomposed/Latin code units:
        assert_eq!(hfs_fold_unit(0x212B), 0x212B); // Angstrom (not 0x00E5)
        assert_eq!(hfs_fold_unit(0x212A), 0x212A); // Kelvin (not 'k')
        assert_eq!(hfs_fold_unit(0x2126), 0x2126); // Ohm (not omega)
        // TN1150 Georgian Asomtavruli folds +0x30 to Mkhedruli (not Unicode 4.1 Nuskhuri 0x2D00):
        assert_eq!(hfs_fold_unit(0x10A0), 0x10D0);
        // Greek, Cyrillic, Armenian, Roman numerals, Fullwidth Latin fold per TN1150:
        assert_eq!(hfs_fold_unit(0x0391), 0x03B1);
        assert_eq!(hfs_fold_unit(0x0410), 0x0430);
        assert_eq!(hfs_fold_unit(0x0531), 0x0561);
        assert_eq!(hfs_fold_unit(0x2160), 0x2170);
        assert_eq!(hfs_fold_unit(0xFF21), 0xFF41);
        // NUL sorts highest (0xFFFF) and is NOT ignored:
        assert_eq!(hfs_fold_unit(0x0000), 0xFFFF);
        assert!(!is_ignorable(0x0000));
        // Control chars and interlinear annotations are NOT ignored in XNU:
        assert!(!is_ignorable(0x0001));
        assert!(!is_ignorable(0x007F));
        assert!(!is_ignorable(0xFFF9));
        assert!(!is_ignorable(0xFFFC));
        // Exact 16 TN1150 ignorable code units ARE ignored:
        for u in [0x200Cu16, 0x200F, 0x202A, 0x202E, 0x206A, 0x206F, 0xFEFF] {
            assert!(is_ignorable(u), "expected 0x{u:04X} to be ignorable");
        }
        // Angstrom (0x212B) sorts AFTER 'a' + combining ring (0x0061, 0x030A), matching XNU:
        let ang = hfs_decompose_utf16("\u{212B}");
        let aring = hfs_decompose_utf16("\u{00C5}");
        assert_eq!(hfs_fast_unicode_compare(&aring, &ang), Ordering::Less);
        // Sharp S U+1E9E sorts AFTER 'ß' (0x00DF), not equal to it:
        assert_eq!(
            hfs_fast_unicode_compare(&hfs_decompose_utf16("\u{00DF}"), &hfs_decompose_utf16("\u{1E9E}")),
            Ordering::Less
        );
        // Post-Unicode-3.2 Balinese starter U+1B06 stays composed under HFS+ Unicode 3.2 NFD:
        assert_eq!(hfs_decompose_utf16("\u{1B06}"), vec![0x1B06]);
        // Combining marks across 0x20D0..=0x20FF reorder canonically without span splitting:
        // U+20D0 (ccc=230) followed by U+0323 (ccc=220) must reorder to [U+0323, U+20D0].
        assert_eq!(
            hfs_decompose_utf16("a\u{20D0}\u{0323}"),
            vec![0x0061, 0x0323, 0x20D0]
        );
    }
}
