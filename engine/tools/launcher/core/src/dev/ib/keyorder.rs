//! The KEY table order of Apple's ibtool 27.0 NIBArchive files: the iteration order of the __NSSetM the encoder interns
//! keys into, in the order it first uses them.
//!
//! First use is an inline depth-first walk over object references (a referenced object's keys are interned the moment
//! the reference is written; unreferenced objects follow in table order). The set: CFStringHash % size, linear probe,
//! the CFBasicHash prime ladder with capacities one above CFDictionary's for sizes >= 7; growth rebuilds the table,
//! reinserting the old slots in order with the new key spliced in where probing the old table put it (appended when
//! the old table was full). Sources: CF's CFString.c __CFStrHashEightBit, CFBasicHash.c __CFBasicHashTableSizes /
//! Capacities / __CFBasicHashRehash, CFBasicHashFindBucket.m.
use super::nib::{Archive, Val};

const SIZES: [usize; 13] = [3, 7, 13, 23, 41, 71, 127, 191, 251, 383, 631, 1087, 1723];
const CAPS: [usize; 13] = [3, 7, 12, 20, 33, 53, 86, 119, 156, 238, 390, 672, 1065];

/// CFString.c __CFStrHashEightBit (64-bit CFHashCode): strings over 96 characters hash their first, middle and last 32
pub fn cf_str_hash(s: &str) -> u64 {
    let c: Vec<u64> = s.chars().map(|ch| ch as u64).collect();
    let n = c.len();
    let mut r = n as u64;
    let seg: Vec<u64> = if n <= 96 { c } else { [&c[..32], &c[n / 2 - 16..n / 2 + 16], &c[n - 32..]].concat() };
    let mut i = 0;
    while i + 4 <= seg.len() {
        r = r.wrapping_mul(67503105).wrapping_add(seg[i].wrapping_mul(16974593)).wrapping_add(seg[i + 1].wrapping_mul(66049)).wrapping_add(seg[i + 2].wrapping_mul(257)).wrapping_add(seg[i + 3]);
        i += 4;
    }
    for &ch in &seg[i..] {
        r = r.wrapping_mul(257).wrapping_add(ch);
    }
    r.wrapping_add(r << (n & 31))
}

/// The set's iteration order for keys interned in this order (duplicates ignored)
pub fn key_order(first_use: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let keys: Vec<&String> = first_use.iter().filter(|k| seen.insert(*k)).collect();
    let hashes: Vec<u64> = keys.iter().map(|k| cf_str_hash(k)).collect();
    let cap = |size: usize| CAPS[SIZES.iter().position(|&s| s == size).unwrap()];
    let probe = |t: &[Option<usize>], h: u64| {
        let n = t.len();
        let mut p = (h % n as u64) as usize;
        for _ in 0..n {
            if t[p].is_none() {
                return Some(p);
            }
            p = (p + 1) % n;
        }
        None
    };
    let mut table: Vec<Option<usize>> = vec![None; 3];
    for i in 0..keys.len() {
        let count = i + 1;
        let pos = probe(&table, hashes[i]);
        if let (Some(p), true) = (pos, count <= cap(table.len())) {
            table[p] = Some(i);
        } else {
            let items: Vec<usize> = match pos {
                Some(pos) => table.iter().enumerate().flat_map(|(j, s)| (j == pos).then_some(i).into_iter().chain(*s)).collect(),
                None => table.iter().flatten().copied().chain([i]).collect(),
            };
            let size = SIZES.iter().copied().find(|&s| count <= cap(s)).unwrap();
            table = vec![None; size];
            for idx in items {
                let p = probe(&table, hashes[idx]).unwrap();
                table[p] = Some(idx);
            }
        }
    }
    table.into_iter().flatten().map(|i| keys[i].clone()).collect()
}

/// The encoder's intern order: an inline depth-first walk over object references. A UINavigationItem's reference to
/// its navigation bar is not followed: the controller encodes that bar later, from its own value (probes nav-bar /
/// nav-push: following it pushes UIViewControllers past the 41 -> 71 rebuild).
pub fn first_use_order(a: &Archive) -> Vec<String> {
    let mut order = vec![];
    let mut visited = vec![false; a.objects.len()];
    fn visit(a: &Archive, i: usize, visited: &mut [bool], order: &mut Vec<String>) {
        visited[i] = true;
        let cls = a.class_of(i);
        let o = &a.objects[i];
        for v in &a.values[o.values.clone()] {
            order.push(a.keys[v.key].clone());
            if let Val::Ref(t) = v.val {
                if visited[t] || (cls == "UINavigationItem" && a.class_of(t) == "UINavigationBar") {
                    continue;
                }
                visit(a, t, visited, order);
            }
        }
    }
    for i in 0..a.objects.len() {
        if !visited[i] {
            visit(a, i, &mut visited, &mut order);
        }
    }
    order
}
