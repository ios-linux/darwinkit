//! The iOS simulator's arm64 dyld shared cache: the main file plus its subcaches (`.01`, ...), each with its own
//! mappings. Images (dylibs) are listed in the main file's header (imagesOffset / imagesCount at 0x1C0).
use crate::macho::{u32le, u64le, AddrSpace, Header, LoadCommand, LoadCommands, MH_MAGIC_64};
use anyhow::{bail, ensure, Context, Result};
use memmap2::Mmap;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

pub const CACHE_NAME: &str = "dyld_sim_shared_cache_arm64";
const PAGE_ALIGN: u64 = 0x4000;
const MH_DYLIB_IN_CACHE: u32 = 0x8000_0000;
const LC_SYMTAB: u32 = 0x02;
const LC_DYSYMTAB: u32 = 0x0b;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_SEGMENT_SPLIT_INFO: u32 = 0x1e;
const LC_DYLD_INFO: u32 = 0x22;
const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
const LC_FUNCTION_STARTS: u32 = 0x26;
const LC_DATA_IN_CODE: u32 = 0x29;
const LC_DYLIB_CODE_SIGN_DRS: u32 = 0x2b;
const LC_LINKER_OPTIMIZATION_HINT: u32 = 0x2e;
const LC_ATOM_INFO: u32 = 0x36;
const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;
const LC_DYLD_CHAINED_FIXUPS: u32 = 0x8000_0034;

struct Mapping {
    addr: u64,
    size: u64,
    file: usize,
    fileoff: u64,
}

pub struct Cache {
    pub uuid: [u8; 16],
    files: Vec<Mmap>,
    maps: Vec<Mapping>,
    pub images: Vec<CacheImage>,
}

#[derive(Debug, Clone)]
pub struct CacheImage {
    pub path: String,
    pub addr: u64,
}

impl Cache {
    pub fn cache_dir(runtime_root: &Path) -> PathBuf {
        runtime_root.join("System/Library/Caches/com.apple.dyld")
    }

    pub fn open(runtime_root: &Path) -> Result<Cache> {
        let dir = Self::cache_dir(runtime_root);
        let main = dir.join(CACHE_NAME);
        let mut paths = vec![main.clone()];
        let mut subs: Vec<PathBuf> = std::fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.strip_prefix(CACHE_NAME).and_then(|s| s.strip_prefix('.')).is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())))
            })
            .collect();
        subs.sort();
        paths.extend(subs);
        let mut files = Vec::new();
        let mut maps = Vec::new();
        for (i, p) in paths.iter().enumerate() {
            let f = File::open(p).with_context(|| format!("opening {}", p.display()))?;
            // SAFETY: read-only mapping of an immutable runtime file
            let m = unsafe { Mmap::map(&f)? };
            if m.len() < 0x200 || &m[..7] != b"dyld_v1" {
                bail!("{} is not a dyld cache", p.display());
            }
            let mo = u32le(&m, 0x10) as usize;
            let mc = u32le(&m, 0x14) as usize;
            for k in 0..mc {
                let e = mo + k * 32;
                maps.push(Mapping { addr: u64le(&m, e), size: u64le(&m, e + 8), fileoff: u64le(&m, e + 16), file: i });
            }
            files.push(m);
        }
        let m0 = &files[0];
        let uuid: [u8; 16] = m0[0x58..0x68].try_into().unwrap();
        let io = u32le(m0, 0x1c0) as usize;
        let ic = u32le(m0, 0x1c4) as usize;
        let images = (0..ic)
            .map(|k| {
                let e = io + k * 32;
                let po = u32le(m0, e + 24) as usize;
                let end = m0[po..].iter().position(|&c| c == 0).unwrap_or(0);
                CacheImage { path: String::from_utf8_lossy(&m0[po..po + end]).into_owned(), addr: u64le(m0, e) }
            })
            .collect();
        Ok(Cache { uuid, files, maps, images })
    }

    pub fn uuid_hex(&self) -> String {
        crate::hex(&self.uuid)
    }

    pub fn header(&self, img: &CacheImage) -> Option<Header> {
        Header::parse(self.read(img.addr, 0x8000).or_else(|| self.read(img.addr, 0x1000))?)
    }

    /// Reads a NUL-terminated byte slice from the cache's mapped address space without allocating.
    pub fn read_cstr(&self, addr: u64, max_len: usize) -> Option<&[u8]> {
        let m = self.maps.iter().find(|m| addr >= m.addr && addr < m.addr.saturating_add(m.size))?;
        let o = usize::try_from(m.fileoff.checked_add(addr - m.addr)?).ok()?;
        let avail = usize::try_from((m.addr + m.size - addr).min(max_len as u64)).ok()?;
        let file = &self.files[m.file];
        let end_bound = o.checked_add(avail)?.min(file.len());
        let slice = file.get(o..end_bound)?;
        let end = slice.iter().position(|&b| b == 0)?;
        Some(&slice[..end])
    }

    /// Extracts a single arm64 Mach-O image from the memory-mapped shared cache to `dst` without
    /// spawning `ipsw` or loading the whole shared cache into anonymous heap memory.
    ///
    /// Segments are streamed directly from the read-only cache mappings and only the target
    /// image's own `__LINKEDIT` slices (symbol table + compact string table, indirect symbols,
    /// export trie, function starts, data-in-code) are copied into a compact `__LINKEDIT`.
    pub fn extract_image(&self, image_path: &str, dst: &Path) -> Result<u64> {
        let file = File::create(dst).with_context(|| format!("creating {}", dst.display()))?;
        let mut out = BufWriter::new(file);
        let written = self.extract_image_to(image_path, &mut out)?;
        out.flush().with_context(|| format!("flushing {}", dst.display()))?;
        Ok(written)
    }

    pub fn extract_image_to(&self, image_path: &str, out: &mut impl Write) -> Result<u64> {
        let img = self.images.iter().find(|i| i.path == image_path).with_context(|| format!("{image_path} not found in dyld shared cache"))?;
        let raw_mh = self.read(img.addr, 32).with_context(|| format!("cannot read mach_header_64 for {image_path}"))?;
        ensure!(u32le(raw_mh, 0) == MH_MAGIC_64, "{image_path}: expected 64-bit Mach-O");
        let sizeofcmds = u32le(raw_mh, 20) as usize;
        let hdr_len = 32usize.checked_add(sizeofcmds).context("Mach-O header size overflow")?;
        let hdr_bytes = self.read(img.addr, hdr_len).with_context(|| format!("cannot read {hdr_len}-byte header for {image_path}"))?;
        let orig_header = Header::parse(hdr_bytes).with_context(|| format!("failed to parse Mach-O header for {image_path}"))?;

        let mut header_buf = hdr_bytes.to_vec();
        let flags = u32le(&header_buf, 24) & !MH_DYLIB_IN_CACHE;
        write_u32le(&mut header_buf, 24, flags);

        struct PlannedSeg<'a> {
            new_fileoff: u64,
            is_text: bool,
            bytes: &'a [u8],
        }

        let cmds: Vec<LoadCommand> = LoadCommands::new(&header_buf)
            .context("invalid Mach-O load commands")?
            .take_while(|c| c.size >= 8 && c.off + c.size <= header_buf.len())
            .collect();

        // First pass: plan non-__LINKEDIT segments (__TEXT at file offset 0, others page-aligned).
        let mut linkedit_lc_off: Option<usize> = None;
        let mut seg_lcs: Vec<(usize, bool)> = Vec::new();
        for c in &cmds {
            if c.cmd == LC_SEGMENT_64 && c.size >= 72 {
                let name = seg_name(&header_buf[c.off + 8..c.off + 24]);
                if name == "__LINKEDIT" {
                    linkedit_lc_off = Some(c.off);
                } else {
                    let vmaddr = u64le(&header_buf, c.off + 24);
                    let is_text = name == "__TEXT" || vmaddr == img.addr;
                    seg_lcs.push((c.off, is_text));
                }
            }
        }
        // Place __TEXT first at offset 0 so header_buf always sits at the start of the output file.
        seg_lcs.sort_by_key(|&(_, is_text)| !is_text);

        let mut planned: Vec<PlannedSeg<'_>> = Vec::with_capacity(seg_lcs.len());
        let mut cursor: u64 = 0;
        let mut saw_text = false;
        for (lc_off, is_text) in seg_lcs {
            let vmaddr = u64le(&header_buf, lc_off + 24);
            let filesize = u64le(&header_buf, lc_off + 48);
            let nsects = u32le(&header_buf, lc_off + 64) as usize;
            let lc_size = u32le(&header_buf, lc_off + 4) as usize;
            if filesize == 0 {
                write_u64le(&mut header_buf, lc_off + 40, 0);
                continue;
            }
            let len = usize::try_from(filesize).context("segment filesize overflow")?;
            let bytes = self.read(vmaddr, len).with_context(|| format!("{image_path}: segment at {vmaddr:#x} ({filesize:#x} bytes) not contiguous in cache"))?;
            let new_fileoff = if is_text && !saw_text {
                ensure!(len >= hdr_len, "{image_path}: __TEXT ({len}) smaller than header ({hdr_len})");
                saw_text = true;
                0
            } else {
                align_up(cursor, PAGE_ALIGN)
            };
            cursor = new_fileoff.checked_add(filesize).context("output file offset overflow")?;
            write_u64le(&mut header_buf, lc_off + 40, new_fileoff);
            for i in 0..nsects {
                let s = lc_off + 72 + i * 80;
                if s + 80 > lc_off + lc_size {
                    break;
                }
                let sec_addr = u64le(&header_buf, s + 32);
                let sec_off = u32le(&header_buf, s + 48);
                if sec_off != 0 {
                    let rel = sec_addr.checked_sub(vmaddr).with_context(|| format!("{image_path}: section {sec_addr:#x} below segment {vmaddr:#x}"))?;
                    let new_sec_off = u32::try_from(new_fileoff.checked_add(rel).context("section offset overflow")?).context("section offset exceeds u32")?;
                    write_u32le(&mut header_buf, s + 48, new_sec_off);
                }
                write_u32le(&mut header_buf, s + 56, 0);
                write_u32le(&mut header_buf, s + 60, 0);
            }
            planned.push(PlannedSeg { new_fileoff, is_text, bytes });
        }
        ensure!(saw_text, "{image_path}: missing __TEXT segment");

        // Second pass: rebuild a compact __LINKEDIT containing only this image's metadata.
        let linkedit_fileoff = align_up(cursor, PAGE_ALIGN);
        let mut linkedit: Vec<u8> = Vec::new();
        let read_orig_le = |off: u64, len: usize| -> Option<&[u8]> {
            let addr = orig_header.linkedit_addr(off)?;
            self.read(addr, len)
        };
        let append_le = |le: &mut Vec<u8>, data: &[u8]| -> Result<u32> {
            let pad = (8 - (le.len() & 7)) & 7;
            le.resize(le.len() + pad, 0);
            let off = linkedit_fileoff.checked_add(le.len() as u64).context("linkedit offset overflow")?;
            let off32 = u32::try_from(off).context("linkedit offset exceeds u32")?;
            le.extend_from_slice(data);
            Ok(off32)
        };

        for c in &cmds {
            match c.cmd {
                LC_DYLD_EXPORTS_TRIE
                | LC_FUNCTION_STARTS
                | LC_DATA_IN_CODE
                | LC_CODE_SIGNATURE
                | LC_DYLD_CHAINED_FIXUPS
                | LC_ATOM_INFO
                | LC_DYLIB_CODE_SIGN_DRS
                | LC_LINKER_OPTIMIZATION_HINT
                    if c.size >= 16 =>
                {
                    let dataoff = u32le(&header_buf, c.off + 8);
                    let datasize = u32le(&header_buf, c.off + 12);
                    if datasize > 0 {
                        if let Some(slice) = read_orig_le(dataoff as u64, datasize as usize) {
                            let new_off = append_le(&mut linkedit, slice)?;
                            write_u32le(&mut header_buf, c.off + 8, new_off);
                        } else {
                            write_u32le(&mut header_buf, c.off + 8, 0);
                            write_u32le(&mut header_buf, c.off + 12, 0);
                        }
                    } else {
                        write_u32le(&mut header_buf, c.off + 8, 0);
                    }
                }
                LC_SEGMENT_SPLIT_INFO if c.size >= 16 => {
                    write_u32le(&mut header_buf, c.off + 8, 0);
                    write_u32le(&mut header_buf, c.off + 12, 0);
                }
                LC_DYLD_INFO | LC_DYLD_INFO_ONLY if c.size >= 48 => {
                    for delta in [8usize, 16, 24, 32, 40] {
                        let off = u32le(&header_buf, c.off + delta);
                        let sz = u32le(&header_buf, c.off + delta + 4);
                        if sz > 0 {
                            if let Some(slice) = read_orig_le(off as u64, sz as usize) {
                                let new_off = append_le(&mut linkedit, slice)?;
                                write_u32le(&mut header_buf, c.off + delta, new_off);
                            } else {
                                write_u32le(&mut header_buf, c.off + delta, 0);
                                write_u32le(&mut header_buf, c.off + delta + 4, 0);
                            }
                        } else {
                            write_u32le(&mut header_buf, c.off + delta, 0);
                        }
                    }
                }
                LC_SYMTAB if c.size >= 24 => {
                    let symoff = u32le(&header_buf, c.off + 8);
                    let nsyms = u32le(&header_buf, c.off + 12);
                    let stroff = u32le(&header_buf, c.off + 16);
                    if nsyms > 0 {
                        let syms_bytes = nsyms.checked_mul(16).context("symtab size overflow")? as usize;
                        if let Some(raw_syms) = read_orig_le(symoff as u64, syms_bytes) {
                            let mut new_syms = Vec::with_capacity(syms_bytes);
                            let mut new_strtab: Vec<u8> = vec![0];
                            let mut seen: HashMap<&[u8], u32> = HashMap::new();
                            for i in 0..nsyms as usize {
                                let e = i * 16;
                                let mut entry = [0u8; 16];
                                entry.copy_from_slice(&raw_syms[e..e + 16]);
                                let n_strx = u32le(&entry, 0);
                                let new_strx = if n_strx == 0 {
                                    0
                                } else if let Some(s) = orig_header
                                    .linkedit_addr((stroff as u64).saturating_add(n_strx as u64))
                                    .and_then(|a| self.read_cstr(a, 65536))
                                {
                                    if let Some(&idx) = seen.get(s) {
                                        idx
                                    } else {
                                        let idx = u32::try_from(new_strtab.len()).context("strtab exceeds u32")?;
                                        new_strtab.extend_from_slice(s);
                                        new_strtab.push(0);
                                        seen.insert(s, idx);
                                        idx
                                    }
                                } else {
                                    0
                                };
                                entry[..4].copy_from_slice(&new_strx.to_le_bytes());
                                new_syms.extend_from_slice(&entry);
                            }
                            let pad = (8 - (new_strtab.len() & 7)) & 7;
                            new_strtab.resize(new_strtab.len() + pad, 0);
                            let new_symoff = append_le(&mut linkedit, &new_syms)?;
                            let new_stroff = append_le(&mut linkedit, &new_strtab)?;
                            let new_strsize = u32::try_from(new_strtab.len()).context("strtab size exceeds u32")?;
                            write_u32le(&mut header_buf, c.off + 8, new_symoff);
                            write_u32le(&mut header_buf, c.off + 12, nsyms);
                            write_u32le(&mut header_buf, c.off + 16, new_stroff);
                            write_u32le(&mut header_buf, c.off + 20, new_strsize);
                        } else {
                            for delta in [8usize, 12, 16, 20] {
                                write_u32le(&mut header_buf, c.off + delta, 0);
                            }
                        }
                    } else {
                        for delta in [8usize, 12, 16, 20] {
                            write_u32le(&mut header_buf, c.off + delta, 0);
                        }
                    }
                }
                LC_DYSYMTAB if c.size >= 80 => {
                    for (delta, elem_sz) in [(32usize, 8usize), (40, 56), (48, 4), (56, 4)] {
                        let off = u32le(&header_buf, c.off + delta);
                        let cnt = u32le(&header_buf, c.off + delta + 4) as usize;
                        if cnt > 0 {
                            if let Some(len) = cnt.checked_mul(elem_sz) {
                                if let Some(slice) = read_orig_le(off as u64, len) {
                                    let new_off = append_le(&mut linkedit, slice)?;
                                    write_u32le(&mut header_buf, c.off + delta, new_off);
                                    continue;
                                }
                            }
                        }
                        write_u32le(&mut header_buf, c.off + delta, 0);
                        write_u32le(&mut header_buf, c.off + delta + 4, 0);
                    }
                    // No external/local relocations in extracted shared-cache dylibs.
                    for delta in [64usize, 68, 72, 76] {
                        write_u32le(&mut header_buf, c.off + delta, 0);
                    }
                }
                _ => {}
            }
        }

        if let Some(le_off) = linkedit_lc_off {
            let le_size = linkedit.len() as u64;
            let le_vmsize = align_up(le_size, PAGE_ALIGN).max(PAGE_ALIGN);
            write_u64le(&mut header_buf, le_off + 32, le_vmsize);
            write_u64le(&mut header_buf, le_off + 40, linkedit_fileoff);
            write_u64le(&mut header_buf, le_off + 48, le_size);
        }

        // Stream segments directly from the read-only mmap into the output file.
        let mut pos: u64 = 0;
        let zeros = [0u8; 4096];
        let write_pad = |w: &mut dyn Write, cur: &mut u64, target: u64| -> Result<()> {
            ensure!(target >= *cur, "non-monotonic segment layout ({target:#x} < {:#x})", *cur);
            let mut rem = target - *cur;
            while rem > 0 {
                let n = (rem as usize).min(zeros.len());
                w.write_all(&zeros[..n])?;
                rem -= n as u64;
                *cur += n as u64;
            }
            Ok(())
        };

        for seg in &planned {
            write_pad(out, &mut pos, seg.new_fileoff)?;
            if seg.is_text && seg.new_fileoff == 0 {
                out.write_all(&header_buf)?;
                out.write_all(&seg.bytes[hdr_len..])?;
            } else {
                out.write_all(seg.bytes)?;
            }
            pos += seg.bytes.len() as u64;
        }
        if linkedit_lc_off.is_some() || !linkedit.is_empty() {
            write_pad(out, &mut pos, linkedit_fileoff)?;
            out.write_all(&linkedit)?;
            pos += linkedit.len() as u64;
        }
        Ok(pos)
    }
}

fn align_up(v: u64, align: u64) -> u64 {
    let rem = v % align;
    if rem == 0 { v } else { v + (align - rem) }
}

fn seg_name(b: &[u8]) -> &str {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    std::str::from_utf8(&b[..end]).unwrap_or("")
}

fn write_u32le(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64le(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

impl AddrSpace for Cache {
    fn read(&self, addr: u64, len: usize) -> Option<&[u8]> {
        let end = addr.checked_add(len as u64)?;
        let m = self.maps.iter().find(|m| addr >= m.addr && end <= m.addr.saturating_add(m.size))?;
        let o = usize::try_from(m.fileoff.checked_add(addr - m.addr)?).ok()?;
        self.files[m.file].get(o..o.checked_add(len)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macho::{function_entries, FileImage, CPU_TYPE_ARM64, MH_DYLIB};

    fn push_u32(b: &mut Vec<u8>, v: u32) {
        b.extend_from_slice(&v.to_le_bytes());
    }
    fn push_u64(b: &mut Vec<u8>, v: u64) {
        b.extend_from_slice(&v.to_le_bytes());
    }
    fn fixed16(s: &str) -> [u8; 16] {
        let mut a = [0u8; 16];
        let n = s.len().min(16);
        a[..n].copy_from_slice(&s.as_bytes()[..n]);
        a
    }

    /// Builds a minimal synthetic multi-mapping dyld shared cache on disk containing one dylib
    /// with __TEXT, __DATA, and shared __LINKEDIT (LC_SYMTAB, LC_DYSYMTAB, LC_FUNCTION_STARTS,
    /// LC_DYLD_EXPORTS_TRIE, LC_SEGMENT_SPLIT_INFO), extracts it natively, and verifies the
    /// standalone Mach-O parses cleanly with every section, symbol, and linkedit slice intact.
    #[test]
    fn extracts_standalone_macho_from_shared_cache() {
        let root = std::env::temp_dir().join(format!("x86sim-dsc-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache_dir = Cache::cache_dir(&root);
        std::fs::create_dir_all(&cache_dir).unwrap();

        let text_vm: u64 = 0x1_8000_0000;
        let data_vm: u64 = 0x1_9000_0000;
        let le_vm: u64 = 0x1_a000_0000;

        // Cache file layout:
        // 0x0000..0x4000: dyld_cache_header + mappings + image table + image path
        // 0x4000..0x8000: __TEXT (16 KB)
        // 0x8000..0xc000: __DATA (16 KB)
        // 0xc000..0x10000: shared __LINKEDIT (16 KB)
        let mut dsc = vec![0u8; 0x1_0000];
        dsc[..16].copy_from_slice(b"dyld_v1   arm64\0");
        write_u32le(&mut dsc, 0x10, 0x200); // mappingOffset
        write_u32le(&mut dsc, 0x14, 3); // mappingCount
        dsc[0x58..0x68].copy_from_slice(&[0x11; 16]); // uuid
        write_u32le(&mut dsc, 0x1c0, 0x300); // imagesOffset
        write_u32le(&mut dsc, 0x1c4, 1); // imagesCount

        // 3 mappings at 0x200 (each 32 bytes)
        let mappings = [(text_vm, 0x4000u64, 0x4000u64), (data_vm, 0x4000u64, 0x8000u64), (le_vm, 0x4000u64, 0xc000u64)];
        for (i, (addr, size, off)) in mappings.into_iter().enumerate() {
            let e = 0x200 + i * 32;
            write_u64le(&mut dsc, e, addr);
            write_u64le(&mut dsc, e + 8, size);
            write_u64le(&mut dsc, e + 16, off);
        }

        // Image entry at 0x300; path string at 0x340
        let img_path = "/System/Library/Frameworks/Metal.framework/Metal";
        write_u64le(&mut dsc, 0x300, text_vm);
        write_u32le(&mut dsc, 0x300 + 24, 0x340);
        dsc[0x340..0x340 + img_path.len()].copy_from_slice(img_path.as_bytes());

        // Populate shared __LINKEDIT at file offset 0xc000:
        // +0x000: function_starts = [0x1000 (ULEB128: 0x80, 0x20), 0x00]
        dsc[0xc000..0xc003].copy_from_slice(&[0x80, 0x20, 0x00]);
        // +0x020: export trie = [0xde, 0xad, 0xbe, 0xef]
        dsc[0xc020..0xc024].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        // +0x040: indirect symbols (2 * u32)
        write_u32le(&mut dsc, 0xc040, 1);
        write_u32le(&mut dsc, 0xc044, 0);
        // +0x100: shared string pool (other framework noise before our symbols!)
        let noise = b"\0_OtherFrameworkNoise\0_MTLCreateSystemDefaultDevice\0_MTLUnused\0";
        dsc[0xc100..0xc100 + noise.len()].copy_from_slice(noise);
        let sym_strx = noise.windows(b"_MTLCreateSystemDefaultDevice".len()).position(|w| w == b"_MTLCreateSystemDefaultDevice").unwrap() as u32;
        // +0x200: 1 nlist_64 entry for _MTLCreateSystemDefaultDevice at text_vm + 0x1000
        write_u32le(&mut dsc, 0xc200, sym_strx);
        dsc[0xc200 + 4] = 0x0f; // N_SECT | N_EXT
        dsc[0xc200 + 5] = 1; // n_sect
        write_u64le(&mut dsc, 0xc200 + 8, text_vm + 0x1000);

        // Build Mach-O load commands for our dylib:
        let mut lcs = Vec::new();
        // 1. LC_SEGMENT_64 __TEXT with 1 section __text at text_vm + 0x1000 (size 0x100)
        push_u32(&mut lcs, LC_SEGMENT_64);
        push_u32(&mut lcs, 72 + 80);
        lcs.extend_from_slice(&fixed16("__TEXT"));
        push_u64(&mut lcs, text_vm);
        push_u64(&mut lcs, 0x4000);
        push_u64(&mut lcs, 0x4000); // cache fileoff
        push_u64(&mut lcs, 0x4000);
        push_u32(&mut lcs, 5);
        push_u32(&mut lcs, 5);
        push_u32(&mut lcs, 1); // nsects
        push_u32(&mut lcs, 0);
        lcs.extend_from_slice(&fixed16("__text"));
        lcs.extend_from_slice(&fixed16("__TEXT"));
        push_u64(&mut lcs, text_vm + 0x1000);
        push_u64(&mut lcs, 0x100);
        push_u32(&mut lcs, 0x5000); // cache fileoff of section
        push_u32(&mut lcs, 2);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0x8000_0400); // S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);

        // 2. LC_SEGMENT_64 __DATA with 1 section __data at data_vm + 0x200
        push_u32(&mut lcs, LC_SEGMENT_64);
        push_u32(&mut lcs, 72 + 80);
        lcs.extend_from_slice(&fixed16("__DATA"));
        push_u64(&mut lcs, data_vm);
        push_u64(&mut lcs, 0x4000);
        push_u64(&mut lcs, 0x8000);
        push_u64(&mut lcs, 0x4000);
        push_u32(&mut lcs, 3);
        push_u32(&mut lcs, 3);
        push_u32(&mut lcs, 1);
        push_u32(&mut lcs, 0);
        lcs.extend_from_slice(&fixed16("__data"));
        lcs.extend_from_slice(&fixed16("__DATA"));
        push_u64(&mut lcs, data_vm + 0x200);
        push_u64(&mut lcs, 16);
        push_u32(&mut lcs, 0x8200);
        push_u32(&mut lcs, 3);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);

        // 3. LC_SEGMENT_64 __LINKEDIT
        push_u32(&mut lcs, LC_SEGMENT_64);
        push_u32(&mut lcs, 72);
        lcs.extend_from_slice(&fixed16("__LINKEDIT"));
        push_u64(&mut lcs, le_vm);
        push_u64(&mut lcs, 0x4000);
        push_u64(&mut lcs, 0xc000);
        push_u64(&mut lcs, 0x4000);
        push_u32(&mut lcs, 1);
        push_u32(&mut lcs, 1);
        push_u32(&mut lcs, 0);
        push_u32(&mut lcs, 0);

        // 4. LC_SYMTAB
        push_u32(&mut lcs, LC_SYMTAB);
        push_u32(&mut lcs, 24);
        push_u32(&mut lcs, 0xc200);
        push_u32(&mut lcs, 1);
        push_u32(&mut lcs, 0xc100);
        push_u32(&mut lcs, noise.len() as u32);

        // 5. LC_DYSYMTAB
        push_u32(&mut lcs, LC_DYSYMTAB);
        push_u32(&mut lcs, 80);
        for v in [0u32, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0xc040, 2, 0, 0, 0, 0] {
            push_u32(&mut lcs, v);
        }

        // 6. LC_FUNCTION_STARTS
        push_u32(&mut lcs, LC_FUNCTION_STARTS);
        push_u32(&mut lcs, 16);
        push_u32(&mut lcs, 0xc000);
        push_u32(&mut lcs, 3);

        // 7. LC_DYLD_EXPORTS_TRIE
        push_u32(&mut lcs, LC_DYLD_EXPORTS_TRIE);
        push_u32(&mut lcs, 16);
        push_u32(&mut lcs, 0xc020);
        push_u32(&mut lcs, 4);

        // 8. LC_SEGMENT_SPLIT_INFO (must be zeroed on extraction)
        push_u32(&mut lcs, LC_SEGMENT_SPLIT_INFO);
        push_u32(&mut lcs, 16);
        push_u32(&mut lcs, 0xc000);
        push_u32(&mut lcs, 4);

        // Write mach_header_64 + load commands at 0x4000 (__TEXT)
        let mut mh = Vec::new();
        push_u32(&mut mh, MH_MAGIC_64);
        push_u32(&mut mh, CPU_TYPE_ARM64);
        push_u32(&mut mh, 0);
        push_u32(&mut mh, MH_DYLIB);
        push_u32(&mut mh, 8); // ncmds
        push_u32(&mut mh, lcs.len() as u32);
        push_u32(&mut mh, MH_DYLIB_IN_CACHE | 0x85);
        push_u32(&mut mh, 0);
        dsc[0x4000..0x4020].copy_from_slice(&mh);
        dsc[0x4020..0x4020 + lcs.len()].copy_from_slice(&lcs);
        // Marker bytes inside __text and __data
        dsc[0x5000..0x5004].copy_from_slice(&[0xc0, 0x03, 0x5f, 0xd6]); // arm64 `ret`
        dsc[0x8200..0x8208].copy_from_slice(b"METALDAT");

        std::fs::write(cache_dir.join(CACHE_NAME), &dsc).unwrap();
        let cache = Cache::open(&root).unwrap();
        let out_path = root.join("Metal");
        cache.extract_image(img_path, &out_path).unwrap();

        let extracted = std::fs::read(&out_path).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(u32le(&extracted, 24) & MH_DYLIB_IN_CACHE, 0, "MH_DYLIB_IN_CACHE must be cleared");
        let img = FileImage::parse(&extracted).expect("extracted Mach-O parses cleanly");
        assert_eq!(img.header.filetype, MH_DYLIB);
        let text_seg = img.header.segments.iter().find(|s| s.name == "__TEXT").unwrap();
        let data_seg = img.header.segments.iter().find(|s| s.name == "__DATA").unwrap();
        let le_seg = img.header.segments.iter().find(|s| s.name == "__LINKEDIT").unwrap();
        assert_eq!(text_seg.fileoff, 0);
        assert_eq!(data_seg.fileoff, 0x4000);
        assert_eq!(le_seg.fileoff, 0x8000);
        assert_eq!(&extracted[0x1000..0x1004], &[0xc0, 0x03, 0x5f, 0xd6]);
        assert_eq!(&extracted[0x4200..0x4208], b"METALDAT");

        // Function starts & symtab resolve inside the standalone extracted Mach-O
        assert_eq!(function_entries(&img.header, &img), vec![text_vm + 0x1000]);
        let (symoff, nsyms, stroff, strsize) = img.header.symtab.unwrap();
        assert_eq!(nsyms, 1);
        let new_strx = u32le(&extracted, symoff as usize) as usize;
        let s_start = stroff as usize + new_strx;
        let s_end = s_start + extracted[s_start..stroff as usize + strsize as usize].iter().position(|&c| c == 0).unwrap();
        assert_eq!(&extracted[s_start..s_end], b"_MTLCreateSystemDefaultDevice");
        // Compact string table excludes unrelated shared-cache strings
        assert!(!extracted[stroff as usize..stroff as usize + strsize as usize].windows(b"_OtherFrameworkNoise".len()).any(|w| w == b"_OtherFrameworkNoise"));
    }
}

