//! Apple BOMStore v1 (`mkbom`) writer verified against `scripts/verify-macos-artifacts.py`
//! and Linux `bomutils` `dumpbom`/`lsbom`.

use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};

use crate::mode::{synthesize_dir_mode, synthesize_file_mode};

#[derive(Debug, Clone)]
enum BomKind {
    Dir,
    File { size: u32, crc32: u32 },
    Symlink { target: Vec<u8>, crc32: u32 },
}

#[derive(Debug, Clone)]
struct BomEntry {
    node_id: u32,
    parent_id: u32,
    name: Vec<u8>,
    mode: u16,
    mtime: u32,
    kind: BomKind,
}

struct BomStore {
    blocks: Vec<Vec<u8>>, // index 0 is dummy empty block (address 0, len 0)
    vars: Vec<(String, u32)>,
}

impl BomStore {
    fn new() -> Self {
        Self {
            blocks: vec![Vec::new()],
            vars: Vec::new(),
        }
    }

    fn add_block(&mut self, data: Vec<u8>) -> u32 {
        let idx = self.blocks.len() as u32;
        self.blocks.push(data);
        idx
    }

    fn add_var(&mut self, name: &str, block_idx: u32) {
        self.vars.push((name.to_string(), block_idx));
    }

    fn serialize(&self) -> Vec<u8> {
        // Header is 512 bytes; blocks start immediately at offset 512
        let mut out = vec![0u8; 512];
        let mut ptrs: Vec<(u32, u32)> = Vec::with_capacity(self.blocks.len());
        ptrs.push((0, 0)); // block 0 is always null

        for blk in &self.blocks[1..] {
            let addr = out.len() as u32;
            let len = blk.len() as u32;
            out.extend_from_slice(blk);
            ptrs.push((addr, len));
        }

        // Block index table + free list (0 entries)
        let index_offset = out.len() as u32;
        out.extend_from_slice(&(ptrs.len() as u32).to_be_bytes());
        for (addr, len) in &ptrs {
            out.extend_from_slice(&addr.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
        }
        // BOMFreeList: 0 free entries + 2 reserved zero BOMPointer slots (matches bomutils/Apple mkbom)
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&[0u8; 16]);
        let index_length = (out.len() as u32) - index_offset;

        // Vars table
        let vars_offset = out.len() as u32;
        out.extend_from_slice(&(self.vars.len() as u32).to_be_bytes());
        for (name, idx) in &self.vars {
            out.extend_from_slice(&idx.to_be_bytes());
            out.push(name.len() as u8);
            out.extend_from_slice(name.as_bytes());
        }
        let vars_length = (out.len() as u32) - vars_offset;

        let num_blocks = (self.blocks.len() - 1) as u32;
        out[0..8].copy_from_slice(b"BOMStore");
        out[8..12].copy_from_slice(&1u32.to_be_bytes()); // version 1
        out[12..16].copy_from_slice(&num_blocks.to_be_bytes());
        out[16..20].copy_from_slice(&index_offset.to_be_bytes());
        out[20..24].copy_from_slice(&index_length.to_be_bytes());
        out[24..28].copy_from_slice(&vars_offset.to_be_bytes());
        out[28..32].copy_from_slice(&vars_length.to_be_bytes());
        out
    }
}

/// POSIX `cksum` CRC-32 (non-reflected polynomial 0x04C11DB7, init 0, length octets appended LSB-first, XOR 0xFFFFFFFF),
/// matching Apple `mkbom` / `lsbom` / `bomutils` `BOMPathInfo2.checksum`.
fn cksum_crc(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    let feed = |crc: &mut u32, byte: u8| {
        *crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            if (*crc & 0x8000_0000) != 0 {
                *crc = (*crc << 1) ^ 0x04C1_1DB7;
            } else {
                *crc <<= 1;
            }
        }
    };
    for &b in data {
        feed(&mut crc, b);
    }
    let mut len = data.len() as u64;
    while len > 0 {
        feed(&mut crc, (len & 0xFF) as u8);
        len >>= 8;
    }
    !crc
}

fn collect_bom_entries(
    dir: &Path,
    parent_id: u32,
    rel_prefix: &str,
    entries: &mut Vec<BomEntry>,
    next_id: &mut u32,
) -> Result<()> {
    let mut items: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    items.sort_by_key(|e| e.file_name());

    let mut subdirs: Vec<(std::path::PathBuf, u32, String)> = Vec::new();
    for item in items {
        let path = item.path();
        let name_os = item.file_name();
        let name = name_os.to_string_lossy().into_owned();
        let rel_posix = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("symlink_metadata({})", path.display()))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let id = *next_id;
        *next_id += 1;

        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            let target_bytes = target.to_string_lossy().replace('\\', "/").into_bytes();
            let crc = cksum_crc(&target_bytes);
            entries.push(BomEntry {
                node_id: id,
                parent_id,
                name: name.into_bytes(),
                mode: 0o120777,
                mtime,
                kind: BomKind::Symlink {
                    target: target_bytes,
                    crc32: crc,
                },
            });
        } else if meta.is_dir() {
            entries.push(BomEntry {
                node_id: id,
                parent_id,
                name: name.into_bytes(),
                mode: synthesize_dir_mode(&meta),
                mtime,
                kind: BomKind::Dir,
            });
            subdirs.push((path, id, rel_posix));
        } else if meta.is_file() {
            let raw = fs::read(&path)?;
            let mode = synthesize_file_mode(&path, &rel_posix, &meta);
            let crc = cksum_crc(&raw);
            entries.push(BomEntry {
                node_id: id,
                parent_id,
                name: name.into_bytes(),
                mode,
                mtime,
                kind: BomKind::File {
                    size: raw.len().min(u32::MAX as usize) as u32,
                    crc32: crc,
                },
            });
        }
    }

    for (sub_path, sub_id, sub_rel) in subdirs {
        collect_bom_entries(&sub_path, sub_id, &sub_rel, entries, next_id)?;
    }
    Ok(())
}

fn encode_bom_paths_node(is_leaf: bool, fwd: u32, bwd: u32, pairs: &[(u32, u32)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12 + pairs.len() * 8);
    buf.extend_from_slice(&(if is_leaf { 1u16 } else { 0u16 }).to_be_bytes());
    buf.extend_from_slice(&(pairs.len() as u16).to_be_bytes());
    buf.extend_from_slice(&fwd.to_be_bytes());
    buf.extend_from_slice(&bwd.to_be_bytes());
    for &(val_idx, key_idx) in pairs {
        buf.extend_from_slice(&val_idx.to_be_bytes());
        buf.extend_from_slice(&key_idx.to_be_bytes());
    }
    buf
}

fn add_empty_tree_block(store: &mut BomStore) -> u32 {
    let leaf = store.add_block(encode_bom_paths_node(true, 0, 0, &[]));
    let mut tree = Vec::with_capacity(21);
    tree.extend_from_slice(b"tree");
    tree.extend_from_slice(&1u32.to_be_bytes());
    tree.extend_from_slice(&leaf.to_be_bytes());
    tree.extend_from_slice(&4096u32.to_be_bytes());
    tree.extend_from_slice(&0u32.to_be_bytes());
    tree.push(0u8);
    store.add_block(tree)
}

fn add_empty_tree(store: &mut BomStore, var_name: &str) {
    let tid = add_empty_tree_block(store);
    store.add_var(var_name, tid);
}

fn add_empty_vindex(store: &mut BomStore) {
    let tree_idx = add_empty_tree_block(store);
    // BOMVIndex: unknown0(u32=1), indexToVTree(u32), unknown2(u32=0), unknown3(u8=0)
    let mut vindex = Vec::with_capacity(13);
    vindex.extend_from_slice(&1u32.to_be_bytes());
    vindex.extend_from_slice(&tree_idx.to_be_bytes());
    vindex.extend_from_slice(&0u32.to_be_bytes());
    vindex.push(0u8);
    let vid = store.add_block(vindex);
    store.add_var("VIndex", vid);
}

/// Write a BOMStore v1 archive for `root_dir` to `out_bom` with normalized `uid`/`gid`.
pub fn create_bom(root_dir: &Path, out_bom: &Path, uid: u32, gid: u32) -> Result<()> {
    let root_meta = fs::symlink_metadata(root_dir)
        .with_context(|| format!("stat root_dir {}", root_dir.display()))?;
    let root_mtime = root_meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);

    let mut entries = vec![BomEntry {
        node_id: 1,
        parent_id: 0,
        name: b".".to_vec(),
        mode: synthesize_dir_mode(&root_meta),
        mtime: root_mtime,
        kind: BomKind::Dir,
    }];
    let mut next_id = 2u32;
    collect_bom_entries(root_dir, 1, "", &mut entries, &mut next_id)?;

    // Sort strictly by (parent_id, name) as expected by Apple BOMPaths B-Tree
    entries.sort_by(|a, b| a.parent_id.cmp(&b.parent_id).then_with(|| a.name.cmp(&b.name)));

    let mut store = BomStore::new();
    let mut total_size: u64 = 0;

    // Emit leaf key/value blocks
    let mut kv_pairs: Vec<(u32, u32)> = Vec::with_capacity(entries.len());
    for e in &entries {
        let mut info2 = Vec::with_capacity(48);
        let (ftype, size, crc, link_bytes): (u8, u32, u32, Option<&[u8]>) = match &e.kind {
            BomKind::File { size, crc32 } => {
                total_size += *size as u64;
                (1, *size, *crc32, None)
            }
            BomKind::Dir => (2, 0, 0, None),
            BomKind::Symlink { target, crc32 } => (3, target.len() as u32, *crc32, Some(target)),
        };
        info2.push(ftype);
        info2.push(1u8); // unknown0
        info2.extend_from_slice(&3u16.to_be_bytes()); // architecture
        info2.extend_from_slice(&e.mode.to_be_bytes());
        info2.extend_from_slice(&uid.to_be_bytes());
        info2.extend_from_slice(&gid.to_be_bytes());
        info2.extend_from_slice(&e.mtime.to_be_bytes());
        info2.extend_from_slice(&size.to_be_bytes());
        info2.push(1u8); // unknown1
        info2.extend_from_slice(&crc.to_be_bytes());
        if let Some(target) = link_bytes {
            let link_len = (target.len() + 1) as u32;
            info2.extend_from_slice(&link_len.to_be_bytes());
            info2.extend_from_slice(target);
            info2.push(0u8);
        } else {
            // Fixed 31-byte BOMPathInfo2 header always includes linkNameLength (0 for non-symlinks)
            info2.extend_from_slice(&0u32.to_be_bytes());
        }
        let info2_idx = store.add_block(info2);

        let mut info1 = Vec::with_capacity(8);
        info1.extend_from_slice(&e.node_id.to_be_bytes());
        info1.extend_from_slice(&info2_idx.to_be_bytes());
        let info1_idx = store.add_block(info1);

        let mut file_key = Vec::with_capacity(4 + e.name.len() + 1);
        file_key.extend_from_slice(&e.parent_id.to_be_bytes());
        file_key.extend_from_slice(&e.name);
        file_key.push(0u8);
        let file_idx = store.add_block(file_key);

        kv_pairs.push((info1_idx, file_idx));
    }

    // Build leaf nodes (up to 256 entries per leaf, doubly linked via forward/backward)
    const MAX_PER_LEAF: usize = 256;
    let chunks: Vec<&[(u32, u32)]> = kv_pairs.chunks(MAX_PER_LEAF).collect();
    let base_leaf_block = store.blocks.len() as u32;
    let num_leaves = chunks.len();
    let mut leaf_refs: Vec<(u32, u32)> = Vec::with_capacity(num_leaves); // (node_block_idx, first_key_idx)

    for (i, chunk) in chunks.iter().enumerate() {
        let this_id = base_leaf_block + i as u32;
        let fwd = if i + 1 < num_leaves { this_id + 1 } else { 0 };
        let bwd = if i > 0 { this_id - 1 } else { 0 };
        let actual = store.add_block(encode_bom_paths_node(true, fwd, bwd, chunk));
        debug_assert_eq!(actual, this_id);
        leaf_refs.push((this_id, chunk[0].1));
    }

    // Build branch levels if more than 1 leaf
    let mut cur_level = leaf_refs;
    while cur_level.len() > 1 {
        let mut next_level: Vec<(u32, u32)> = Vec::new();
        let branch_chunks: Vec<&[(u32, u32)]> = cur_level.chunks(MAX_PER_LEAF).collect();
        let base_branch = store.blocks.len() as u32;
        let n_branches = branch_chunks.len();
        for (i, bchunk) in branch_chunks.iter().enumerate() {
            let this_id = base_branch + i as u32;
            let fwd = if i + 1 < n_branches { this_id + 1 } else { 0 };
            let bwd = if i > 0 { this_id - 1 } else { 0 };
            let actual = store.add_block(encode_bom_paths_node(false, fwd, bwd, bchunk));
            debug_assert_eq!(actual, this_id);
            next_level.push((this_id, bchunk[0].1));
        }
        cur_level = next_level;
    }
    let root_node_idx = cur_level[0].0;

    // Paths BOMTree
    let mut paths_tree = Vec::with_capacity(21);
    paths_tree.extend_from_slice(b"tree");
    paths_tree.extend_from_slice(&1u32.to_be_bytes());
    paths_tree.extend_from_slice(&root_node_idx.to_be_bytes());
    paths_tree.extend_from_slice(&4096u32.to_be_bytes());
    paths_tree.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    paths_tree.push(0u8);
    let paths_tree_idx = store.add_block(paths_tree);
    store.add_var("Paths", paths_tree_idx);

    add_empty_tree(&mut store, "HLIndex");
    add_empty_vindex(&mut store);
    add_empty_tree(&mut store, "Size64");

    // BomInfo block
    let mut bom_info = Vec::with_capacity(28);
    bom_info.extend_from_slice(&1u32.to_be_bytes()); // version
    bom_info.extend_from_slice(&(entries.len() as u32).to_be_bytes()); // numberOfPaths
    bom_info.extend_from_slice(&1u32.to_be_bytes()); // numberOfInfoEntries
    bom_info.extend_from_slice(&0u32.to_be_bytes());
    bom_info.extend_from_slice(&0u32.to_be_bytes());
    bom_info.extend_from_slice(&(total_size.min(u32::MAX as u64) as u32).to_be_bytes());
    bom_info.extend_from_slice(&0u32.to_be_bytes());
    let info_idx = store.add_block(bom_info);
    store.add_var("BomInfo", info_idx);

    if let Some(parent) = out_bom.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(out_bom, store.serialize())
        .with_context(|| format!("writing BOM to {}", out_bom.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_valid_bomstore_magic_and_paths() {
        let tmp = std::env::temp_dir().join(format!("dk-bom-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("root/Applications/Demo.app/Contents/MacOS")).unwrap();
        fs::write(
            tmp.join("root/Applications/Demo.app/Contents/MacOS/Demo"),
            b"\xCF\xFA\xED\xFE",
        )
        .unwrap();
        let bom_path = tmp.join("Bom");
        create_bom(&tmp.join("root"), &bom_path, 0, 0).unwrap();
        let raw = fs::read(&bom_path).unwrap();
        assert_eq!(&raw[0..8], b"BOMStore");
        assert!(raw.windows(5).any(|w| w == b"Paths"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
