//! Apple TN1150 HFS+ Fast Unicode Decomposition & Case-Insensitive Comparison.
//!
//! Reference: Apple Technical Note TN1150 ("HFS Plus Volume Format"), sections
//! "Unicode Subtleties" and "Case-Insensitive String Comparison" (FastUnicodeCompare).

use std::cmp::Ordering;
use unicode_normalization::UnicodeNormalization;

/// Characters in these ranges MUST NOT be canonically decomposed in HFS+ (TN1150).
#[inline]
fn is_hfs_decomposition_excluded(cp: u32) -> bool {
    matches!(
        cp,
        0x2000..=0x2FFF | 0xF900..=0xFAFF | 0x2F800..=0x2FAFF
    )
}

/// Decompose a UTF-8 string into Apple HFS+ NFD UTF-16 code units.
/// Runs `.nfd()` over contiguous non-excluded spans so adjacent combining marks are canonically
/// reordered per Apple TN1150, while leaving excluded ranges verbatim.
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

/// Apple TN1150 FastUnicodeCompare ignorable code units (mapped to 0x0000 in gLowerCaseTable).
#[inline]
fn is_ignorable(u: u16) -> bool {
    matches!(
        u,
        0x0000..=0x0008
            | 0x000E..=0x001F
            | 0x007F..=0x009F
            | 0x200C..=0x200F
            | 0x202A..=0x202E
            | 0x206A..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFC
    )
}

/// 1-to-1 BMP lowercase folding matching Apple TN1150 `gLowerCaseTable`.
///
/// Note: Because input is already HFS+-decomposed, precomposed characters like
/// `É` (`U+00C9`) have already been split into `E` (`0x0045`) + combining acute
/// (`0x0301`), so folding `0x0045 -> 0x0065` aligns `É` with `é` identically to
/// `mkfs.hfsplus` / XNU `FastUnicodeCompare`.
#[inline]
fn hfs_fold_unit(u: u16) -> u16 {
    // Fast path for ASCII
    if (0x0041..=0x005A).contains(&u) {
        return u + 0x20;
    }
    if u < 0x0080 {
        return u;
    }
    // Special TN1150 BMP exceptions (e.g., U+0130 already decomposed, U+0178 -> U+00FF,
    // U+0390.. Greek, U+0400.. Cyrillic, U+FF21..=U+FF3A fullwidth Latin).
    if let Some(ch) = char::from_u32(u as u32) {
        let mut iter = ch.to_lowercase();
        if let (Some(first), None) = (iter.next(), iter.next()) {
            let cp = first as u32;
            if cp <= 0xFFFF {
                return cp as u16;
            }
        }
    }
    u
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
}
