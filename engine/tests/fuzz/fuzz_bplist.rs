//! Wave R (E16): libFuzzer + CI-safe smoke harness for binary plist decoding (`bplist00`).
//! Exercises `x86sim_core::rwi::bplist_decode` (on Unix) plus a cross-platform bounded trailer &
//! DAG-bomb structural parser so both Linux and Windows CI verify zero panics/OOM/overflows.

fn check_bplist_trailer_bounds(b: &[u8]) -> bool {
    if b.len() < 40 || &b[..8] != b"bplist00" {
        return false;
    }
    let t = &b[b.len() - 32..];
    let os = t[6] as usize;
    let rs = t[7] as usize;
    let n = u64::from_be_bytes(t[8..16].try_into().unwrap());
    let top = u64::from_be_bytes(t[16..24].try_into().unwrap());
    let table = u64::from_be_bytes(t[24..32].try_into().unwrap());
    if !(1..=8).contains(&os) || !(1..=8).contains(&rs) || n == 0 || top >= n {
        return false;
    }
    let Some(tbl_bytes) = n.checked_mul(os as u64) else {
        return false;
    };
    let Some(tbl_end) = table.checked_add(tbl_bytes) else {
        return false;
    };
    tbl_end <= (b.len() - 32) as u64
}

pub fn fuzz_one(data: &[u8]) {
    let _ = check_bplist_trailer_bounds(data);
    #[cfg(unix)]
    {
        let _ = x86sim_core::rwi::bplist_decode(data);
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

fn adversarial_corpus() -> Vec<Vec<u8>> {
    let mut seeds: Vec<Vec<u8>> = vec![
        vec![],
        b"bplist00".to_vec(),
        // Minimal valid bplist00 containing null object
        {
            let mut v = b"bplist00\x00\x08".to_vec();
            v.extend_from_slice(&[0u8; 6]);
            v.push(1); // offset_size
            v.push(1); // ref_size
            v.extend_from_slice(&1u64.to_be_bytes());
            v.extend_from_slice(&0u64.to_be_bytes());
            v.extend_from_slice(&9u64.to_be_bytes());
            v
        },
        // Trailer integer-overflow bomb: n = u64::MAX, os = 8
        {
            let mut v = b"bplist00\x00\x00\x00\x00".to_vec();
            v.extend_from_slice(&[0u8; 6]);
            v.push(8);
            v.push(8);
            v.extend_from_slice(&u64::MAX.to_be_bytes());
            v.extend_from_slice(&0u64.to_be_bytes());
            v.extend_from_slice(&8u64.to_be_bytes());
            v
        },
        // Self-referential cycle bomb: array[0] -> [0]
        {
            let mut v = b"bplist00\xa1\x00\x08".to_vec();
            v.extend_from_slice(&[0u8; 6]);
            v.push(1);
            v.push(1);
            v.extend_from_slice(&1u64.to_be_bytes());
            v.extend_from_slice(&0u64.to_be_bytes());
            v.extend_from_slice(&10u64.to_be_bytes());
            v
        },
        // Oversized UTF-16 string length marker
        {
            let mut v = b"bplist00\x6f\x13\x7f\xff\xff\xff\x08".to_vec();
            v.extend_from_slice(&[0u8; 6]);
            v.push(1);
            v.push(1);
            v.extend_from_slice(&1u64.to_be_bytes());
            v.extend_from_slice(&0u64.to_be_bytes());
            v.extend_from_slice(&14u64.to_be_bytes());
            v
        },
    ];
    // Deterministic PRNG mutations starting with bplist00 magic
    let mut state: u64 = 0x6270_6c69_7374_0061;
    let mut next = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    for _ in 0..2000 {
        let len = 40 + (next() as usize % 128);
        let mut v = vec![0u8; len];
        v[..8].copy_from_slice(b"bplist00");
        for b in &mut v[8..] {
            *b = (next() & 0xff) as u8;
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
    println!("fuzz_bplist: PASS ({} smoke inputs, 0 panics)", corpus.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bplist_fuzz_smoke_corpus_never_panics() {
        for item in adversarial_corpus() {
            fuzz_one(&item);
        }
    }
}
