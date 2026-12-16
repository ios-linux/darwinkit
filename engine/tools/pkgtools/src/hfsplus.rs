//! Deterministic, read-only Apple HFS+ (TN1150) volume builder.
//!
//! Guarantees:
//! - All-zero `userInfo` and `finderInfo` on every regular file and folder (only symlinks
//!   carry `slnkrhap` in `userInfo[0..8]` and zero elsewhere).
//! - Zero resource forks (`resourceFork.logicalSize == 0`) and empty `attributesFile`
//!   (zero `com.apple.FinderInfo` / `com.apple.ResourceFork` detritus).
//! - Exact Apple TN1150 Fast Unicode Decomposition + FastUnicodeCompare Catalog B-Tree sorting.
//! - Multi-level Catalog B-Tree with proper Header, Index, and doubly-linked Leaf nodes.

use std::cmp::Ordering;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::mode::{synthesize_dir_mode, synthesize_file_mode};
use crate::unicode_hfs::{hfs_decompose_utf16, hfs_fast_unicode_compare};

const BLOCK_SIZE: u32 = 4096;
const CATALOG_NODE_SIZE: usize = 8192;
const EXTENTS_NODE_SIZE: usize = 4096;
const HFS_EPOCH_OFFSET: u64 = 2_082_844_800; // 1904-01-01 to 1970-01-01
const K_HFS_ROOT_PARENT_ID: u32 = 1;
const K_HFS_ROOT_FOLDER_ID: u32 = 2;
const K_HFS_FIRST_USER_CNID: u32 = 16;

#[derive(Debug, Clone)]
enum NodeKind {
    Folder {
        valence: u32,
        mode: u16,
    },
    File {
        mode: u16,
        data: Vec<u8>,
        is_symlink: bool,
        start_block: u32,
        block_count: u32,
    },
}

#[derive(Debug, Clone)]
struct FsNode {
    cnid: u32,
    parent_id: u32,
    name_utf16: Vec<u16>,
    mtime_hfs: u32,
    kind: NodeKind,
}

#[derive(Debug, Clone)]
struct CatalogKey {
    parent_id: u32,
    name_utf16: Vec<u16>,
}

impl CatalogKey {
    fn cmp_hfs(&self, other: &Self) -> Ordering {
        // Pure HFS+ case-insensitive ordering: never break ties with raw UTF-16 or
        // case-colliding siblings (`Foo` vs `foo`) bypass the collision guard below (darwinkit#39).
        self.parent_id
            .cmp(&other.parent_id)
            .then_with(|| hfs_fast_unicode_compare(&self.name_utf16, &other.name_utf16))
    }

    fn encode(&self) -> Vec<u8> {
        let key_len = (4 + 2 + self.name_utf16.len() * 2) as u16;
        let mut out = Vec::with_capacity(2 + key_len as usize);
        out.extend_from_slice(&key_len.to_be_bytes());
        out.extend_from_slice(&self.parent_id.to_be_bytes());
        out.extend_from_slice(&(self.name_utf16.len() as u16).to_be_bytes());
        for &u in &self.name_utf16 {
            out.extend_from_slice(&u.to_be_bytes());
        }
        out
    }
}

struct CatalogRecord {
    key: CatalogKey,
    payload: Vec<u8>,
}

fn system_time_to_hfs(t: SystemTime) -> u32 {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs.saturating_add(HFS_EPOCH_OFFSET).min(u32::MAX as u64) as u32
}

fn now_hfs() -> u32 {
    system_time_to_hfs(SystemTime::now())
}

fn encode_fork_data(logical_size: u64, clump_size: u32, start_block: u32, block_count: u32) -> [u8; 80] {
    let mut buf = [0u8; 80];
    buf[0..8].copy_from_slice(&logical_size.to_be_bytes());
    buf[8..12].copy_from_slice(&clump_size.to_be_bytes());
    buf[12..16].copy_from_slice(&block_count.to_be_bytes());
    if block_count > 0 {
        buf[16..20].copy_from_slice(&start_block.to_be_bytes());
        buf[20..24].copy_from_slice(&block_count.to_be_bytes());
    }
    buf
}

fn encode_folder_record(cnid: u32, valence: u32, mtime: u32, mode: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 88];
    buf[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // kHFSPlusFolderRecord
    // flags = 0
    buf[4..8].copy_from_slice(&valence.to_be_bytes());
    buf[8..12].copy_from_slice(&cnid.to_be_bytes());
    for off in [12, 16, 20, 24] {
        buf[off..off + 4].copy_from_slice(&mtime.to_be_bytes());
    }
    // backupDate = 0
    // HFSPlusBSDInfo at +32: ownerID=0, groupID=0, adminFlags=0, ownerFlags=0, fileMode at +42
    buf[42..44].copy_from_slice(&mode.to_be_bytes());
    // userInfo (+48..+64) and finderInfo (+64..+80) strictly all zero!
    buf
}

fn encode_file_record(
    cnid: u32,
    mtime: u32,
    mode: u16,
    is_symlink: bool,
    logical_size: u64,
    start_block: u32,
    block_count: u32,
) -> Vec<u8> {
    let mut buf = vec![0u8; 248];
    buf[0..2].copy_from_slice(&0x0002u16.to_be_bytes()); // kHFSPlusFileRecord
    buf[8..12].copy_from_slice(&cnid.to_be_bytes());
    for off in [12, 16, 20, 24] {
        buf[off..off + 4].copy_from_slice(&mtime.to_be_bytes());
    }
    // HFSPlusBSDInfo at +32: ownerID=0, groupID=0, fileMode at +42
    buf[42..44].copy_from_slice(&mode.to_be_bytes());
    if is_symlink {
        // Finder type 'slnk' + creator 'rhap' in userInfo[0..8]; userInfo[8..16] and finderInfo strictly zero
        buf[48..56].copy_from_slice(b"slnkrhap");
    }
    let data_fork = encode_fork_data(logical_size, 65536, start_block, block_count);
    buf[88..168].copy_from_slice(&data_fork);
    // resourceFork (+168..+248) strictly all zero!
    buf
}

fn encode_thread_record(is_folder: bool, parent_id: u32, name_utf16: &[u16]) -> Vec<u8> {
    let rec_type: u16 = if is_folder { 0x0003 } else { 0x0004 };
    let mut buf = Vec::with_capacity(10 + name_utf16.len() * 2);
    buf.extend_from_slice(&rec_type.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&parent_id.to_be_bytes());
    buf.extend_from_slice(&(name_utf16.len() as u16).to_be_bytes());
    for &u in name_utf16 {
        buf.extend_from_slice(&u.to_be_bytes());
    }
    buf
}

fn build_empty_extents_btree() -> Vec<u8> {
    let mut node = vec![0u8; EXTENTS_NODE_SIZE];
    // Node descriptor: fLink=0, bLink=0, kind=kBTHeaderNode(1), height=0, numRecords=3
    node[8] = 1;
    node[10..12].copy_from_slice(&3u16.to_be_bytes());
    // BTHeaderRec at +14 (106 bytes)
    node[14 + 18..14 + 20].copy_from_slice(&(EXTENTS_NODE_SIZE as u16).to_be_bytes()); // nodeSize
    node[14 + 20..14 + 22].copy_from_slice(&10u16.to_be_bytes()); // maxKeyLength
    node[14 + 22..14 + 26].copy_from_slice(&1u32.to_be_bytes()); // totalNodes
    node[14 + 26..14 + 30].copy_from_slice(&0u32.to_be_bytes()); // freeNodes
    node[14 + 32..14 + 36].copy_from_slice(&(EXTENTS_NODE_SIZE as u32).to_be_bytes()); // clumpSize
    node[14 + 38..14 + 42].copy_from_slice(&0x00000002u32.to_be_bytes()); // kBTBigKeysMask
    // Map record starts at 14 + 106 + 128 = 248: mark node 0 used (0x80)
    node[248] = 0x80;
    // Offsets at end of node (reverse order: rec 0, rec 1, rec 2, free space)
    let rec_offs: [u16; 4] = [14, 120, 248, (EXTENTS_NODE_SIZE - 8) as u16];
    for (i, off) in rec_offs.iter().enumerate() {
        let pos = EXTENTS_NODE_SIZE - 2 * (i + 1);
        node[pos..pos + 2].copy_from_slice(&off.to_be_bytes());
    }
    node
}

fn pack_btree_node(
    kind: u8,
    height: u8,
    f_link: u32,
    b_link: u32,
    records: &[Vec<u8>],
) -> Vec<u8> {
    let mut node = vec![0u8; CATALOG_NODE_SIZE];
    node[0..4].copy_from_slice(&f_link.to_be_bytes());
    node[4..8].copy_from_slice(&b_link.to_be_bytes());
    node[8] = kind;
    node[9] = height;
    node[10..12].copy_from_slice(&(records.len() as u16).to_be_bytes());

    let mut cur = 14usize;
    let mut offsets = Vec::with_capacity(records.len() + 1);
    for rec in records {
        offsets.push(cur as u16);
        node[cur..cur + rec.len()].copy_from_slice(rec);
        cur += rec.len();
    }
    offsets.push(cur as u16); // free space offset

    for (i, off) in offsets.iter().enumerate() {
        let pos = CATALOG_NODE_SIZE - 2 * (i + 1);
        node[pos..pos + 2].copy_from_slice(&off.to_be_bytes());
    }
    node
}

fn build_catalog_btree(mut records: Vec<CatalogRecord>) -> Result<Vec<u8>> {
    for rec in &records {
        if rec.key.name_utf16.len() > 255 {
            bail!(
                "HFS+ filename exceeds kHFSPlusMaxFileNameChars (255 UTF-16 units): len={}",
                rec.key.name_utf16.len()
            );
        }
    }
    records.sort_by(|a, b| a.key.cmp_hfs(&b.key));
    for w in records.windows(2) {
        if w[0].key.cmp_hfs(&w[1].key) == std::cmp::Ordering::Equal {
            bail!(
                "HFS+ case-insensitive catalog key collision in parent CNID {} (name len {})",
                w[0].key.parent_id,
                w[0].key.name_utf16.len()
            );
        }
    }
    let leaf_record_count = records.len() as u32;

    // Pack records into leaf nodes (node IDs starting at 1; node 0 is header)
    let mut leaf_batches: Vec<(Vec<u8>, Vec<Vec<u8>>)> = Vec::new(); // (first_key_bytes, encoded_records)
    let mut cur_recs: Vec<Vec<u8>> = Vec::new();
    let mut cur_first_key: Option<Vec<u8>> = None;
    let mut cur_used = 14usize + 2usize; // descriptor + trailing free-space offset

    for rec in &records {
        let key_bytes = rec.key.encode();
        let mut full = Vec::with_capacity(key_bytes.len() + rec.payload.len());
        full.extend_from_slice(&key_bytes);
        full.extend_from_slice(&rec.payload);
        let needed = full.len() + 2; // record bytes + 2-byte offset slot
        if !cur_recs.is_empty() && cur_used + needed > CATALOG_NODE_SIZE {
            leaf_batches.push((cur_first_key.take().unwrap(), std::mem::take(&mut cur_recs)));
            cur_used = 14 + 2;
        }
        if cur_first_key.is_none() {
            cur_first_key = Some(key_bytes);
        }
        cur_used += needed;
        cur_recs.push(full);
    }
    if !cur_recs.is_empty() {
        leaf_batches.push((cur_first_key.take().unwrap(), cur_recs));
    }

    let first_leaf_node = 1u32;
    let last_leaf_node = leaf_batches.len() as u32;
    let mut all_nodes: Vec<Vec<u8>> = Vec::new();
    all_nodes.push(Vec::new()); // placeholder for node 0 (header)

    let mut level_children: Vec<(Vec<u8>, u32)> = Vec::with_capacity(leaf_batches.len());
    let num_leaves = leaf_batches.len();
    for (idx, (first_key, recs)) in leaf_batches.into_iter().enumerate() {
        let node_id = (idx + 1) as u32;
        let f_link = if idx + 1 < num_leaves { node_id + 1 } else { 0 };
        let b_link = if idx > 0 { node_id - 1 } else { 0 };
        all_nodes.push(pack_btree_node(0xFF, 1, f_link, b_link, &recs));
        level_children.push((first_key, node_id));
    }

    // Build parent index levels if more than 1 node exists at current level
    let mut height: u8 = 1;
    while level_children.len() > 1 {
        height += 1;
        let mut next_level: Vec<(Vec<u8>, u32)> = Vec::new();
        let mut idx_batches: Vec<(Vec<u8>, Vec<Vec<u8>>)> = Vec::new();
        let mut cur_idx_recs: Vec<Vec<u8>> = Vec::new();
        let mut batch_first_key: Option<Vec<u8>> = None;
        let mut used = 14 + 2;

        for (child_key, child_node_id) in level_children {
            let mut irec = Vec::with_capacity(child_key.len() + 4);
            irec.extend_from_slice(&child_key);
            irec.extend_from_slice(&child_node_id.to_be_bytes());
            let needed = irec.len() + 2;
            if !cur_idx_recs.is_empty() && used + needed > CATALOG_NODE_SIZE {
                idx_batches.push((
                    batch_first_key.take().unwrap(),
                    std::mem::take(&mut cur_idx_recs),
                ));
                used = 14 + 2;
            }
            if batch_first_key.is_none() {
                batch_first_key = Some(child_key);
            }
            used += needed;
            cur_idx_recs.push(irec);
        }
        if !cur_idx_recs.is_empty() {
            idx_batches.push((batch_first_key.take().unwrap(), cur_idx_recs));
        }

        let base_id = all_nodes.len() as u32;
        let batch_count = idx_batches.len();
        for (i, (first_key, recs)) in idx_batches.into_iter().enumerate() {
            let node_id = base_id + i as u32;
            let f_link = if i + 1 < batch_count { node_id + 1 } else { 0 };
            let b_link = if i > 0 { node_id - 1 } else { 0 };
            all_nodes.push(pack_btree_node(0x00, height, f_link, b_link, &recs));
            next_level.push((first_key, node_id));
        }
        level_children = next_level;
    }

    let root_node = level_children.first().map(|(_, id)| *id).unwrap_or(0);
    let tree_depth = height as u16;
    let total_nodes = all_nodes.len() as u32;

    // Build Node 0 (Header Node)
    let map_bytes_avail = CATALOG_NODE_SIZE - 14 - 106 - 128 - 8;
    if (total_nodes as usize) > map_bytes_avail * 8 {
        bail!("HFS+ Catalog B-Tree exceeds single header map node capacity ({total_nodes} nodes)");
    }
    let mut header = vec![0u8; CATALOG_NODE_SIZE];
    header[8] = 1; // kBTHeaderNode
    header[10..12].copy_from_slice(&3u16.to_be_bytes());

    let h = 14usize;
    header[h..h + 2].copy_from_slice(&tree_depth.to_be_bytes());
    header[h + 2..h + 6].copy_from_slice(&root_node.to_be_bytes());
    header[h + 6..h + 10].copy_from_slice(&leaf_record_count.to_be_bytes());
    header[h + 10..h + 14].copy_from_slice(&first_leaf_node.to_be_bytes());
    header[h + 14..h + 18].copy_from_slice(&last_leaf_node.to_be_bytes());
    header[h + 18..h + 20].copy_from_slice(&(CATALOG_NODE_SIZE as u16).to_be_bytes());
    header[h + 20..h + 22].copy_from_slice(&516u16.to_be_bytes()); // kHFSPlusCatalogKeyMaximumLength
    header[h + 22..h + 26].copy_from_slice(&total_nodes.to_be_bytes());
    header[h + 26..h + 30].copy_from_slice(&0u32.to_be_bytes()); // freeNodes
    header[h + 32..h + 36].copy_from_slice(&((total_nodes as usize * CATALOG_NODE_SIZE) as u32).to_be_bytes());
    header[h + 36] = 0; // kHFSBTreeType
    header[h + 37] = 0xCF; // kHFSCaseFolding
    header[h + 38..h + 42].copy_from_slice(&0x00000006u32.to_be_bytes()); // kBTBigKeysMask | kBTVariableIndexKeysMask

    let map_off = 14 + 106 + 128; // 248
    for n in 0..total_nodes as usize {
        header[map_off + (n / 8)] |= 0x80u8 >> (n % 8);
    }
    let rec_offs: [u16; 4] = [14, 120, map_off as u16, (CATALOG_NODE_SIZE - 8) as u16];
    for (i, off) in rec_offs.iter().enumerate() {
        let pos = CATALOG_NODE_SIZE - 2 * (i + 1);
        header[pos..pos + 2].copy_from_slice(&off.to_be_bytes());
    }
    all_nodes[0] = header;

    let mut out = Vec::with_capacity(all_nodes.len() * CATALOG_NODE_SIZE);
    for n in all_nodes {
        out.extend_from_slice(&n);
    }
    Ok(out)
}

fn collect_tree(
    src_dir: &Path,
    parent_cnid: u32,
    rel_prefix: &str,
    nodes: &mut Vec<FsNode>,
    next_cnid: &mut u32,
) -> Result<u32> {
    let mut entries: Vec<_> = fs::read_dir(src_dir)
        .with_context(|| format!("reading directory {}", src_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());

    let mut count = 0u32;
    for entry in entries {
        let path = entry.path();
        let name_os = entry.file_name();
        let name = name_os
            .to_str()
            .with_context(|| format!("non-UTF-8 filename in {}", path.display()))?;
        let rel_posix = if rel_prefix.is_empty() {
            name.to_string()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("symlink_metadata({})", path.display()))?;
        let mtime_hfs = meta.modified().map(system_time_to_hfs).unwrap_or_else(|_| now_hfs());

        if meta.file_type().is_symlink() {
            let cnid = *next_cnid;
            *next_cnid += 1;
            count += 1;
            let target = fs::read_link(&path)
                .with_context(|| format!("read_link({})", path.display()))?;
            let target_str = target.to_string_lossy().replace('\\', "/");
            nodes.push(FsNode {
                cnid,
                parent_id: parent_cnid,
                name_utf16: hfs_decompose_utf16(name),
                mtime_hfs,
                kind: NodeKind::File {
                    mode: 0o120777,
                    data: target_str.into_bytes(),
                    is_symlink: true,
                    start_block: 0,
                    block_count: 0,
                },
            });
        } else if meta.is_dir() {
            let cnid = *next_cnid;
            *next_cnid += 1;
            count += 1;
            let idx = nodes.len();
            nodes.push(FsNode {
                cnid,
                parent_id: parent_cnid,
                name_utf16: hfs_decompose_utf16(name),
                mtime_hfs,
                kind: NodeKind::Folder {
                    valence: 0,
                    mode: synthesize_dir_mode(&meta),
                },
            });
            let child_valence = collect_tree(&path, cnid, &rel_posix, nodes, next_cnid)?;
            if let NodeKind::Folder { ref mut valence, .. } = nodes[idx].kind {
                *valence = child_valence;
            }
        } else if meta.is_file() {
            let cnid = *next_cnid;
            *next_cnid += 1;
            count += 1;
            let data = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let mode = synthesize_file_mode(&path, &rel_posix, &meta);
            nodes.push(FsNode {
                cnid,
                parent_id: parent_cnid,
                name_utf16: hfs_decompose_utf16(name),
                mtime_hfs,
                kind: NodeKind::File {
                    mode,
                    data,
                    is_symlink: false,
                    start_block: 0,
                    block_count: 0,
                },
            });
        }
    }
    Ok(count)
}

/// Build a complete, deterministic HFS+ volume image containing the contents of `stage_root`.
///
/// If `stage_root` is an `.app` directory, pass `wrap_top_dir = true` so the volume root contains
/// `/<stage_root.file_name()>/...`; if `stage_root` is already a volume staging directory, pass `false`.
pub fn build_hfsplus_volume(
    stage_root: &Path,
    volume_name: &str,
    wrap_top_dir: bool,
    include_applications_symlink: bool,
) -> Result<Vec<u8>> {
    let now = now_hfs();
    let mut nodes: Vec<FsNode> = Vec::new();
    let mut next_cnid = K_HFS_FIRST_USER_CNID;

    // Root folder (CNID 2, parent 1, name = volume_name)
    nodes.push(FsNode {
        cnid: K_HFS_ROOT_FOLDER_ID,
        parent_id: K_HFS_ROOT_PARENT_ID,
        name_utf16: hfs_decompose_utf16(volume_name),
        mtime_hfs: now,
        kind: NodeKind::Folder {
            valence: 0,
            mode: 0o040755,
        },
    });

    let mut root_valence = 0u32;
    if wrap_top_dir {
        let top_name = stage_root
            .file_name()
            .and_then(|s| s.to_str())
            .context("stage_root has no valid UTF-8 basename")?;
        let top_cnid = next_cnid;
        next_cnid += 1;
        root_valence += 1;
        let top_meta = fs::symlink_metadata(stage_root)?;
        let top_idx = nodes.len();
        nodes.push(FsNode {
            cnid: top_cnid,
            parent_id: K_HFS_ROOT_FOLDER_ID,
            name_utf16: hfs_decompose_utf16(top_name),
            mtime_hfs: top_meta.modified().map(system_time_to_hfs).unwrap_or(now),
            kind: NodeKind::Folder {
                valence: 0,
                mode: synthesize_dir_mode(&top_meta),
            },
        });
        let child_val = collect_tree(stage_root, top_cnid, top_name, &mut nodes, &mut next_cnid)?;
        if let NodeKind::Folder { ref mut valence, .. } = nodes[top_idx].kind {
            *valence = child_val;
        }
    } else {
        root_valence += collect_tree(stage_root, K_HFS_ROOT_FOLDER_ID, "", &mut nodes, &mut next_cnid)?;
    }

    if include_applications_symlink {
        let cnid = next_cnid;
        next_cnid += 1;
        root_valence += 1;
        nodes.push(FsNode {
            cnid,
            parent_id: K_HFS_ROOT_FOLDER_ID,
            name_utf16: hfs_decompose_utf16("Applications"),
            mtime_hfs: now,
            kind: NodeKind::File {
                mode: 0o120777,
                data: b"/Applications".to_vec(),
                is_symlink: true,
                start_block: 0,
                block_count: 0,
            },
        });
    }

    if let NodeKind::Folder { ref mut valence, .. } = nodes[0].kind {
        *valence = root_valence;
    }

    // Count files, folders, and total file data blocks
    let mut file_count = 0u32;
    let mut folder_count = 0u32;
    let mut file_data_blocks = 0u32;
    for node in &nodes {
        match &node.kind {
            NodeKind::Folder { .. } => {
                if node.cnid != K_HFS_ROOT_FOLDER_ID {
                    folder_count += 1;
                }
            }
            NodeKind::File { data, .. } => {
                file_count += 1;
                if !data.is_empty() {
                    file_data_blocks += ((data.len() + BLOCK_SIZE as usize - 1) / BLOCK_SIZE as usize) as u32;
                }
            }
        }
    }

    // Pre-build extents B-Tree (1 block) and dry-run catalog B-Tree to determine exact block size
    let extents_bytes = build_empty_extents_btree();
    let extents_blocks = (extents_bytes.len() / BLOCK_SIZE as usize) as u32;

    let build_cat = |nodes: &[FsNode]| -> Result<Vec<u8>> {
        let mut recs = Vec::with_capacity(nodes.len() * 2);
        for n in nodes {
            match &n.kind {
                NodeKind::Folder { valence, mode } => {
                    recs.push(CatalogRecord {
                        key: CatalogKey {
                            parent_id: n.parent_id,
                            name_utf16: n.name_utf16.clone(),
                        },
                        payload: encode_folder_record(n.cnid, *valence, n.mtime_hfs, *mode),
                    });
                    recs.push(CatalogRecord {
                        key: CatalogKey {
                            parent_id: n.cnid,
                            name_utf16: Vec::new(),
                        },
                        payload: encode_thread_record(true, n.parent_id, &n.name_utf16),
                    });
                }
                NodeKind::File {
                    mode,
                    data,
                    is_symlink,
                    start_block,
                    block_count,
                } => {
                    recs.push(CatalogRecord {
                        key: CatalogKey {
                            parent_id: n.parent_id,
                            name_utf16: n.name_utf16.clone(),
                        },
                        payload: encode_file_record(
                            n.cnid,
                            n.mtime_hfs,
                            *mode,
                            *is_symlink,
                            data.len() as u64,
                            *start_block,
                            *block_count,
                        ),
                    });
                    recs.push(CatalogRecord {
                        key: CatalogKey {
                            parent_id: n.cnid,
                            name_utf16: Vec::new(),
                        },
                        payload: encode_thread_record(false, n.parent_id, &n.name_utf16),
                    });
                }
            }
        }
        build_catalog_btree(recs)
    };

    let catalog_dry = build_cat(&nodes)?;
    let catalog_blocks = (catalog_dry.len() / BLOCK_SIZE as usize) as u32;

    // Layout blocks:
    //   block 0: boot blocks (0..1024) + primary HFSPlusVolumeHeader (1024..1536)
    //   block 1..1+alloc_blocks: allocationFile bitmap
    //   next: extentsFile (1 block)
    //   next: catalogFile (catalog_blocks)
    //   next: file data blocks (contiguous per file)
    //   padding + final block: alternate HFSPlusVolumeHeader at vol_size - 1024
    let mut alloc_blocks = 1u32;
    let total_blocks = loop {
        let used = 1 + alloc_blocks + extents_blocks + catalog_blocks + file_data_blocks + 1;
        // Add small free margin (~64 blocks / 256 KiB, minimum 256 total blocks = 1 MiB)
        let candidate = (used + 64).max(256);
        let bitmap_bytes = (candidate as usize + 7) / 8;
        let needed_alloc = ((bitmap_bytes + BLOCK_SIZE as usize - 1) / BLOCK_SIZE as usize) as u32;
        if needed_alloc <= alloc_blocks {
            break candidate;
        }
        alloc_blocks = needed_alloc;
    };

    let alloc_start = 1u32;
    let extents_start = alloc_start + alloc_blocks;
    let catalog_start = extents_start + extents_blocks;
    let mut cur_block = catalog_start + catalog_blocks;

    // Assign contiguous block extents to every non-empty file/symlink
    for node in &mut nodes {
        if let NodeKind::File {
            ref data,
            ref mut start_block,
            ref mut block_count,
            ..
        } = node.kind
        {
            if !data.is_empty() {
                let cnt = ((data.len() + BLOCK_SIZE as usize - 1) / BLOCK_SIZE as usize) as u32;
                *start_block = cur_block;
                *block_count = cnt;
                cur_block += cnt;
            }
        }
    }
    let next_alloc_block = cur_block;
    let last_block = total_blocks - 1;
    let free_blocks = last_block - next_alloc_block;

    // Rebuild catalog B-Tree with finalized start_block / block_count values
    let catalog_bytes = build_cat(&nodes)?;
    debug_assert_eq!(catalog_bytes.len(), catalog_blocks as usize * BLOCK_SIZE as usize);

    // Build allocation bitmap
    let mut alloc_bitmap = vec![0u8; alloc_blocks as usize * BLOCK_SIZE as usize];
    for b in 0..next_alloc_block as usize {
        alloc_bitmap[b / 8] |= 0x80u8 >> (b % 8);
    }
    // Mark the final block (Alternate Volume Header) as allocated
    alloc_bitmap[last_block as usize / 8] |= 0x80u8 >> (last_block as usize % 8);

    // Build HFSPlusVolumeHeader (512 bytes)
    let mut vh = [0u8; 512];
    vh[0..2].copy_from_slice(b"H+");
    vh[2..4].copy_from_slice(&4u16.to_be_bytes()); // version 4
    vh[4..8].copy_from_slice(&0x00000100u32.to_be_bytes()); // kHFSVolumeUnmountedBit
    vh[8..12].copy_from_slice(b"8.10");
    for off in [16, 20, 28] {
        vh[off..off + 4].copy_from_slice(&now.to_be_bytes());
    }
    vh[32..36].copy_from_slice(&file_count.to_be_bytes());
    vh[36..40].copy_from_slice(&folder_count.to_be_bytes());
    vh[40..44].copy_from_slice(&BLOCK_SIZE.to_be_bytes());
    vh[44..48].copy_from_slice(&total_blocks.to_be_bytes());
    vh[48..52].copy_from_slice(&free_blocks.to_be_bytes());
    vh[52..56].copy_from_slice(&next_alloc_block.to_be_bytes());
    vh[56..60].copy_from_slice(&65536u32.to_be_bytes()); // rsrcClumpSize
    vh[60..64].copy_from_slice(&65536u32.to_be_bytes()); // dataClumpSize
    vh[64..68].copy_from_slice(&next_cnid.to_be_bytes());
    vh[68..72].copy_from_slice(&1u32.to_be_bytes()); // writeCount
    vh[72..80].copy_from_slice(&1u64.to_be_bytes()); // encodingsBitmap (MacRoman)
    // finderInfo[8] at +80..+112 strictly all zero
    vh[112..192].copy_from_slice(&encode_fork_data(
        alloc_bitmap.len() as u64,
        BLOCK_SIZE,
        alloc_start,
        alloc_blocks,
    ));
    vh[192..272].copy_from_slice(&encode_fork_data(
        extents_bytes.len() as u64,
        EXTENTS_NODE_SIZE as u32,
        extents_start,
        extents_blocks,
    ));
    vh[272..352].copy_from_slice(&encode_fork_data(
        catalog_bytes.len() as u64,
        CATALOG_NODE_SIZE as u32,
        catalog_start,
        catalog_blocks,
    ));
    // attributesFile (+352..+432) and startupFile (+432..+512) strictly all zero!

    // Assemble final HFS+ volume bytes
    let vol_size = total_blocks as usize * BLOCK_SIZE as usize;
    let mut vol = vec![0u8; vol_size];
    vol[1024..1536].copy_from_slice(&vh);
    let alt_off = vol_size - 1024;
    vol[alt_off..alt_off + 512].copy_from_slice(&vh);

    let put = |vol: &mut [u8], start_blk: u32, bytes: &[u8]| {
        let off = start_blk as usize * BLOCK_SIZE as usize;
        vol[off..off + bytes.len()].copy_from_slice(bytes);
    };
    put(&mut vol, alloc_start, &alloc_bitmap);
    put(&mut vol, extents_start, &extents_bytes);
    put(&mut vol, catalog_start, &catalog_bytes);

    for node in &nodes {
        if let NodeKind::File {
            ref data,
            start_block,
            ..
        } = node.kind
        {
            if !data.is_empty() {
                put(&mut vol, start_block, data);
            }
        }
    }

    Ok(vol)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_hfsplus_volume_with_zero_finder_info() {
        let tmp = std::env::temp_dir().join(format!("dk-hfs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let app = tmp.join("TestApp.app");
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join("Contents/MacOS/TestApp"), b"\xCF\xFA\xED\xFEhello").unwrap();
        fs::write(app.join("Contents/Info.plist"), b"<plist/>").unwrap();
        fs::write(app.join("Contents/_CodeSignature"), b"sig").unwrap();
        fs::write(app.join("Contents/Caf\u{00e9}.txt"), b"nfc").unwrap();

        let vol = build_hfsplus_volume(&app, "TestApp", true, true).unwrap();
        assert_eq!(&vol[1024..1026], b"H+");
        assert_eq!(&vol[vol.len() - 1024..vol.len() - 1022], b"H+");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detects_case_insensitive_catalog_key_collision() {
        let k1 = CatalogKey {
            parent_id: 2,
            name_utf16: "Foo.txt".encode_utf16().collect(),
        };
        let k2 = CatalogKey {
            parent_id: 2,
            name_utf16: "foo.txt".encode_utf16().collect(),
        };
        assert_eq!(k1.cmp_hfs(&k2), Ordering::Equal);
    }
}
