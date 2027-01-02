//! Minimal arm64 Mach-O reading: segments, code sections, LC_UUID, LC_FUNCTION_STARTS, LC_SYMTAB, unwind info.
//! Works on a standalone file (fat or thin) and on an image inside the dyld shared cache, where the load commands'
//! file offsets are resolved through the cache's mappings (see `dyldcache`).

pub const MH_MAGIC_64: u32 = 0xfeed_facf;
pub const MH_MAGIC: u32 = 0xfeed_face;
pub const FAT_MAGIC: u32 = 0xcafe_babe;
pub const FAT_MAGIC_64: u32 = 0xcafe_babf;
pub const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const LC_SEGMENT_64: u32 = 0x19;
const LC_SYMTAB: u32 = 0x2;
const LC_UUID: u32 = 0x1b;
const LC_FUNCTION_STARTS: u32 = 0x26;
/// Mach-O file types (mach-o/loader.h) whose code dyld maps and runs: the only ones with code to translate. Others
/// carry headers copied from an image but no code: MH_DSYM (a .dSYM's DWARF companion: its __TEXT sections keep
/// the image's code flags with no bytes in the file), MH_OBJECT (.o), MH_CORE, MH_KEXT_BUNDLE (the kernel's).
pub const MH_EXECUTE: u32 = 0x2;
pub const MH_DYLIB: u32 = 0x6;
pub const MH_DYLINKER: u32 = 0x7;
pub const MH_BUNDLE: u32 = 0x8;
pub const MH_DSYM: u32 = 0xa;
const S_ATTR_PURE_INSTRUCTIONS: u32 = 0x8000_0000;
const S_ATTR_SOME_INSTRUCTIONS: u32 = 0x0000_0400;

pub fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
pub fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
pub fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn get<const N: usize>(b: &[u8], o: usize) -> Option<[u8; N]> {
    b.get(o..o.checked_add(N)?)?.try_into().ok()
}
/// Checked reads: None past the end
pub fn le32(b: &[u8], o: usize) -> Option<u32> {
    get(b, o).map(u32::from_le_bytes)
}
pub fn le64(b: &[u8], o: usize) -> Option<u64> {
    get(b, o).map(u64::from_le_bytes)
}
pub fn be32(b: &[u8], o: usize) -> Option<u32> {
    get(b, o).map(u32::from_be_bytes)
}
pub fn be64(b: &[u8], o: usize) -> Option<u64> {
    get(b, o).map(u64::from_be_bytes)
}

/// One fat_arch (or fat_arch_64) entry
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FatArch {
    pub cputype: u32,
    pub cpusubtype: u32,
    pub offset: u64,
    pub size: u64,
    pub align: u32,
}

/// A fat file's header (FAT_MAGIC, or FAT_MAGIC_64 with 64-bit offsets and sizes), big-endian
pub struct Fat<'a> {
    b: &'a [u8],
    pub wide: bool,
    /// an entry's size: 20, or 32 for fat_arch_64
    pub entry: usize,
    /// nfat_arch; None when the header is cut before it
    pub count: Option<usize>,
}

impl<'a> Fat<'a> {
    /// None when `b` doesn't start with a fat magic
    pub fn parse(b: &'a [u8]) -> Option<Fat<'a>> {
        let wide = match be32(b, 0)? {
            FAT_MAGIC => false,
            FAT_MAGIC_64 => true,
            _ => return None,
        };
        Some(Fat { b, wide, entry: if wide { 32 } else { 20 }, count: be32(b, 4).map(|n| n as usize) })
    }

    /// Entry `i`; None when it runs past the end
    pub fn arch(&self, i: usize) -> Option<FatArch> {
        let e = self.b.get(8 + i * self.entry..8 + (i + 1) * self.entry)?;
        let (offset, size, align) = if self.wide { (be64(e, 8)?, be64(e, 16)?, be32(e, 24)?) } else { (be32(e, 8)? as u64, be32(e, 12)? as u64, be32(e, 16)?) };
        Some(FatArch { cputype: be32(e, 0)?, cpusubtype: be32(e, 4)?, offset, size, align })
    }

    /// The entries up to the first that runs past the end
    pub fn archs(&self) -> impl Iterator<Item = FatArch> + '_ {
        (0..self.count.unwrap_or(0)).map_while(|i| self.arch(i))
    }
}

/// A load command's header: its offset in the image, cmd and cmdsize
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoadCommand {
    pub off: usize,
    pub cmd: u32,
    pub size: usize,
}

/// The load commands of the thin image at the start of `b` (64- or 32-bit header, little-endian): up to ncmds, each
/// stepping by its cmdsize, ending early at one whose 8-byte header runs past `b`. cmdsize is not checked: callers
/// stop at a zero or short one as they need.
pub struct LoadCommands<'a> {
    b: &'a [u8],
    off: usize,
    /// the commands not read: non-zero after a walk cut short by the end of `b`
    pub left: u32,
}

impl<'a> LoadCommands<'a> {
    /// None when `b` starts with no Mach-O header (magic and ncmds)
    pub fn new(b: &'a [u8]) -> Option<LoadCommands<'a>> {
        let off = match le32(b, 0)? {
            MH_MAGIC_64 => 32,
            MH_MAGIC => 28,
            _ => return None,
        };
        Some(LoadCommands { b, off, left: le32(b, 16)? })
    }
}

impl Iterator for LoadCommands<'_> {
    type Item = LoadCommand;
    fn next(&mut self) -> Option<LoadCommand> {
        if self.left == 0 {
            return None;
        }
        let c = LoadCommand { off: self.off, cmd: le32(self.b, self.off)?, size: le32(self.b, self.off.saturating_add(4))? as usize };
        self.left -= 1;
        self.off = self.off.saturating_add(c.size);
        Some(c)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Segment {
    pub name: String,
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub initprot: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Section {
    pub segname: String,
    pub name: String,
    pub addr: u64,
    pub size: u64,
    pub offset: u32,
    pub flags: u32,
}

impl Section {
    pub fn is_code(&self) -> bool {
        self.flags & (S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS) != 0
    }
}

#[derive(Debug, Clone, Default)]
pub struct Header {
    /// mach_header_64.filetype (MH_EXECUTE, MH_DYLIB, MH_DSYM, ...)
    pub filetype: u32,
    pub segments: Vec<Segment>,
    pub sections: Vec<Section>,
    pub uuid: Option<[u8; 16]>,
    /// (dataoff, datasize) of LC_FUNCTION_STARTS
    pub function_starts: Option<(u32, u32)>,
    /// (symoff, nsyms, stroff, strsize)
    pub symtab: Option<(u32, u32, u32, u32)>,
    /// install names of LC_LOAD_DYLIB / weak / reexport / lazy / upward
    pub dylibs: Vec<String>,
    /// LC_BUILD_VERSION's platform (simulators: 7 iOS, 8 tvOS, 9 watchOS, 12 visionOS)
    pub platform: Option<u32>,
}

impl Header {
    /// a file type dyld loads and runs code from (executable, dylib, dyld, bundle): see MH_EXECUTE
    pub fn is_loadable(&self) -> bool {
        matches!(self.filetype, MH_EXECUTE | MH_DYLIB | MH_DYLINKER | MH_BUNDLE)
    }

    /// Parse the load commands of a thin arm64 Mach-O header at the start of `b`.
    pub fn parse(b: &[u8]) -> Option<Header> {
        if b.len() < 32 || u32le(b, 0) != MH_MAGIC_64 || u32le(b, 4) != CPU_TYPE_ARM64 {
            return None;
        }
        let mut h = Header { filetype: u32le(b, 12), ..Default::default() };
        for LoadCommand { off, cmd, size: cs } in LoadCommands::new(b)?.take_while(|c| c.size >= 8 && c.off.checked_add(c.size).is_some_and(|e| e <= b.len())) {
            match cmd {
                LC_SEGMENT_64 if cs >= 72 => {
                    h.segments.push(Segment {
                        name: cstr(&b[off + 8..off + 24]),
                        vmaddr: u64le(b, off + 24),
                        vmsize: u64le(b, off + 32),
                        fileoff: u64le(b, off + 40),
                        filesize: u64le(b, off + 48),
                        initprot: u32le(b, off + 60),
                    });
                    let nsects = (u32le(b, off + 64) as usize).min((cs - 72) / 80);
                    for i in 0..nsects {
                        let s = off + 72 + i * 80;
                        h.sections.push(Section {
                            name: cstr(&b[s..s + 16]),
                            segname: cstr(&b[s + 16..s + 32]),
                            addr: u64le(b, s + 32),
                            size: u64le(b, s + 40),
                            offset: u32le(b, s + 48),
                            flags: u32le(b, s + 64),
                        });
                    }
                }
                0xc | 0x8000_0018 | 0x8000_001f | 0x20 | 0x8000_0023 if cs >= 24 => {
                    let no = u32le(b, off + 8) as usize;
                    if no < cs {
                        h.dylibs.push(cstr(&b[off + no..off + cs]));
                    }
                }
                0x32 if cs >= 12 => h.platform = Some(u32le(b, off + 8)),
                LC_UUID if cs >= 24 => h.uuid = Some(b[off + 8..off + 24].try_into().unwrap()),
                LC_FUNCTION_STARTS if cs >= 16 => h.function_starts = Some((u32le(b, off + 8), u32le(b, off + 12))),
                LC_SYMTAB if cs >= 24 => h.symtab = Some((u32le(b, off + 8), u32le(b, off + 12), u32le(b, off + 16), u32le(b, off + 20))),
                _ => {}
            }
        }
        Some(h)
    }

    /// The span dyld reserves for the image: its segments but those that map nothing (__PAGEZERO)
    pub fn vm_span(&self) -> Option<u64> {
        let mapped = || self.segments.iter().filter(|s| s.initprot != 0 || s.filesize != 0);
        Some(mapped().map(|s| s.vmaddr.saturating_add(s.vmsize)).max()? - mapped().map(|s| s.vmaddr).min()?)
    }

    /// The image's base (lowest mapped segment, i.e. __TEXT's vmaddr).
    pub fn base(&self) -> u64 {
        self.segments.iter().filter(|s| s.filesize > 0 || s.name != "__PAGEZERO").map(|s| s.vmaddr).min().unwrap_or(0)
    }

    pub fn text_vmaddr(&self) -> u64 {
        self.segments.iter().find(|s| s.name == "__TEXT").map(|s| s.vmaddr).unwrap_or_else(|| self.base())
    }

    /// Code ranges (sections with instruction attributes), [lo, hi) in the header's own address space.
    pub fn code_ranges(&self) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = self
            .sections
            .iter()
            .filter_map(|s| {
                if s.is_code() && s.size > 0 {
                    Some((s.addr, s.addr.checked_add(s.size)?))
                } else {
                    None
                }
            })
            .collect();
        v.sort();
        v
    }

    /// Map a __LINKEDIT file offset (as stored in load commands) to a VM address.
    pub fn linkedit_addr(&self, fileoff: u64) -> Option<u64> {
        let le = self.segments.iter().find(|s| s.name == "__LINKEDIT")?;
        let end = le.fileoff.checked_add(le.filesize.max(le.vmsize))?;
        if fileoff < le.fileoff || fileoff >= end {
            return None;
        }
        le.vmaddr.checked_add(fileoff - le.fileoff)
    }
}

fn cstr(b: &[u8]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..n]).into_owned()
}

/// The arm64 slice of a fat file (offset, size), or the whole file if thin arm64.
pub fn arm64_slice(b: &[u8]) -> Option<(usize, usize)> {
    if let Some(fat) = Fat::parse(b).filter(|f| !f.wide) {
        let a = fat.archs().find(|a| a.cputype == CPU_TYPE_ARM64)?;
        let (o, s) = (usize::try_from(a.offset).ok()?, usize::try_from(a.size).ok()?);
        return o.checked_add(s).is_some_and(|e| e <= b.len()).then_some((o, s));
    }
    (b.len() >= 32 && u32le(b, 0) == MH_MAGIC_64 && u32le(b, 4) == CPU_TYPE_ARM64).then_some((0, b.len()))
}

/// Read bytes at a VM address of the image (a closure resolves addresses: cache mappings or file segments).
pub trait AddrSpace {
    fn read(&self, addr: u64, len: usize) -> Option<&[u8]>;
}

fn uleb(b: &[u8], p: &mut usize) -> Option<u64> {
    let (mut v, mut s) = (0u64, 0u32);
    loop {
        let c = *b.get(*p)?;
        *p += 1;
        v |= ((c & 0x7f) as u64) << s;
        if c & 0x80 == 0 {
            return Some(v);
        }
        s += 7;
        if s > 63 {
            return None;
        }
    }
}

/// Function entry points from LC_FUNCTION_STARTS, the symbol table (defined section symbols) and __unwind_info,
/// in the header's address space, restricted to its code ranges.
pub fn function_entries(h: &Header, mem: &dyn AddrSpace) -> Vec<u64> {
    let ranges = h.code_ranges();
    let in_code = |a: u64| a & 3 == 0 && ranges.iter().any(|&(lo, hi)| a >= lo && a + 4 <= hi);
    let mut out = Vec::new();
    let text = h.text_vmaddr();
    if let Some((off, size)) = h.function_starts {
        if let Some(b) = h.linkedit_addr(off as u64).and_then(|a| mem.read(a, size as usize)) {
            let (mut p, mut addr) = (0usize, text);
            while p < b.len() {
                match uleb(b, &mut p) {
                    Some(0) | None => break,
                    Some(d) => {
                        addr = addr.wrapping_add(d);
                        out.push(addr);
                    }
                }
            }
        }
    }
    if let Some((symoff, nsyms, _, _)) = h.symtab {
        if let Some(bytes) = (nsyms as usize).checked_mul(16) {
            if let Some(b) = h.linkedit_addr(symoff as u64).and_then(|a| mem.read(a, bytes)) {
                for i in 0..nsyms as usize {
                    let e = i * 16;
                    let ty = b[e + 4];
                    if ty & 0xe0 == 0 && ty & 0x0e == 0x0e {
                        out.push(u64le(b, e + 8));
                    }
                }
            }
        }
    }
    if let Some(s) = h.sections.iter().find(|s| s.segname == "__TEXT" && s.name == "__unwind_info") {
        if let Ok(len) = usize::try_from(s.size) {
            if let Some(b) = mem.read(s.addr, len) {
                unwind_entries(b, text, &mut out);
            }
        }
    }
    out.retain(|&a| in_code(a));
    out.sort_unstable();
    out.dedup();
    out
}

fn unwind_entries(b: &[u8], base: u64, out: &mut Vec<u64>) {
    if b.len() < 28 || u32le(b, 0) != 1 {
        return;
    }
    let idx_off = u32le(b, 20) as usize;
    let idx_n = u32le(b, 24) as usize;
    for i in 0..idx_n {
        let Some(e) = i.checked_mul(12).and_then(|d| idx_off.checked_add(d)) else {
            return;
        };
        if e.checked_add(12).is_none_or(|end| end > b.len()) {
            return;
        }
        let func = u32le(b, e) as u64;
        let page = u32le(b, e + 4) as usize;
        if page == 0 || page.checked_add(8).is_none_or(|end| end > b.len()) {
            continue;
        }
        out.push(base.wrapping_add(func));
        match u32le(b, page) {
            2 => {
                let eo = u16le(b, page + 4) as usize;
                let n = u16le(b, page + 6) as usize;
                for k in 0..n {
                    let Some(q) = k.checked_mul(8).and_then(|d| page.checked_add(eo)?.checked_add(d)) else {
                        break;
                    };
                    if q.checked_add(8).is_none_or(|end| end > b.len()) {
                        break;
                    }
                    out.push(base.wrapping_add(u32le(b, q) as u64));
                }
            }
            3 => {
                let eo = u16le(b, page + 4) as usize;
                let n = u16le(b, page + 6) as usize;
                for k in 0..n {
                    let Some(q) = k.checked_mul(4).and_then(|d| page.checked_add(eo)?.checked_add(d)) else {
                        break;
                    };
                    if q.checked_add(4).is_none_or(|end| end > b.len()) {
                        break;
                    }
                    out.push(base.wrapping_add(func).wrapping_add((u32le(b, q) & 0x00ff_ffff) as u64));
                }
            }
            _ => {}
        }
    }
}

/// For callers that only need load commands, e.g. AOT planning on every boot (#417).
/// Don't copy the executable's code and data into memory to get its metadata.
pub(crate) fn read_header(mut input: impl std::io::Read) -> std::io::Result<Option<Header>> {
    use std::io::Read;
    let mut data = Vec::with_capacity(4096);
    if input.by_ref().take(32).read_to_end(&mut data)? == 32 && u32le(&data, 0) == MH_MAGIC_64 {
        let size = u32le(&data, 20);
        input.by_ref().take(size as u64).read_to_end(&mut data)?;
        // Header::parse walks ncmds. Only rely on sizeofcmds if the walk agrees.
        if let Some(mut cmds) = LoadCommands::new(&data) {
            let complete = cmds.all(|c| c.size >= 8 && c.off.saturating_add(c.size) <= data.len());
            if complete && cmds.left == 0 && cmds.off == data.len() {
                return Ok(Header::parse(&data));
            }
        }
    }
    // Keep the existing slice selection for fat files and the full reader for
    // unusual headers, including files with an understated sizeofcmds.
    input.read_to_end(&mut data)?;
    Ok(FileImage::parse(&data).map(|img| img.header))
}

/// A standalone Mach-O file's arm64 slice, addressed by its own vmaddrs.
pub struct FileImage<'a> {
    pub slice: &'a [u8],
    pub header: Header,
}

impl<'a> FileImage<'a> {
    pub fn parse(file: &'a [u8]) -> Option<FileImage<'a>> {
        let (o, s) = arm64_slice(file)?;
        let slice = &file[o..o + s];
        let header = Header::parse(slice)?;
        Some(FileImage { slice, header })
    }
}

impl AddrSpace for FileImage<'_> {
    fn read(&self, addr: u64, len: usize) -> Option<&[u8]> {
        let req_end = addr.checked_add(len as u64)?;
        for s in &self.header.segments {
            let seg_end = s.vmaddr.checked_add(s.filesize)?;
            if addr >= s.vmaddr && req_end <= seg_end {
                let o = usize::try_from(s.fileoff.checked_add(addr - s.vmaddr)?).ok()?;
                let end = o.checked_add(len)?;
                return self.slice.get(o..end);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a thin arm64 image: header, then `cmds` (cmd, cmdsize, padded to cmdsize)
    fn thin(cmds: &[(u32, u32)]) -> Vec<u8> {
        let mut b: Vec<u8> = [MH_MAGIC_64, CPU_TYPE_ARM64, 0, MH_EXECUTE, cmds.len() as u32, 0, 0, 0].iter().flat_map(|w| w.to_le_bytes()).collect();
        for &(cmd, size) in cmds {
            let at = b.len();
            b.extend(cmd.to_le_bytes());
            b.extend(size.to_le_bytes());
            b.resize(at + size.max(8) as usize, 0);
        }
        b
    }

    fn fat(wide: bool, archs: &[(u32, u64, u64)]) -> Vec<u8> {
        let mut b = [if wide { FAT_MAGIC_64 } else { FAT_MAGIC }, archs.len() as u32].map(u32::to_be_bytes).concat();
        for &(cpu, off, size) in archs {
            b.extend(cpu.to_be_bytes());
            b.extend(7u32.to_be_bytes());
            if wide {
                b.extend([off.to_be_bytes(), size.to_be_bytes()].concat());
                b.extend([14u32, 0].map(u32::to_be_bytes).concat());
            } else {
                b.extend([off as u32, size as u32, 14].map(u32::to_be_bytes).concat());
            }
        }
        b
    }

    #[test]
    fn load_commands_thin() {
        let b = thin(&[(0x19, 72), (0x2, 24), (0x1b, 24)]);
        let cmds: Vec<LoadCommand> = LoadCommands::new(&b).unwrap().collect();
        assert_eq!(cmds, [LoadCommand { off: 32, cmd: 0x19, size: 72 }, LoadCommand { off: 104, cmd: 0x2, size: 24 }, LoadCommand { off: 128, cmd: 0x1b, size: 24 }]);
        // 32-bit header: the commands start at 28
        let mut b32 = b.clone();
        b32[..4].copy_from_slice(&MH_MAGIC.to_le_bytes());
        assert_eq!(LoadCommands::new(&b32).unwrap().next().unwrap().off, 28);
        assert!(LoadCommands::new(&fat(false, &[])).is_none());
        assert!(LoadCommands::new(&b[..19]).is_none(), "no ncmds");
        let h = Header::parse(&b).unwrap();
        assert_eq!((h.filetype, h.segments.len(), h.symtab.is_some(), h.uuid), (MH_EXECUTE, 1, true, Some([0; 16])));
        assert_eq!(arm64_slice(&b), Some((0, b.len())));
    }

    #[test]
    fn load_commands_truncated() {
        let b = thin(&[(0x19, 72), (0x2, 24)]);
        // cut inside the second command's header: one read, one left
        let mut it = LoadCommands::new(&b[..108]).unwrap();
        assert_eq!(it.by_ref().count(), 1);
        assert_eq!(it.left, 1);
        // a whole header but a body past the end is still read (callers check sizes)
        let mut it = LoadCommands::new(&b[..112]).unwrap();
        assert_eq!((it.by_ref().count(), it.left), (2, 0));
        assert_eq!(Header::parse(&b[..112]).unwrap().symtab, None);
        // a zero cmdsize steps nowhere; the walk still ends after ncmds
        let z = thin(&[(0x2, 0), (0x2, 24)]);
        assert_eq!(LoadCommands::new(&z).unwrap().map(|c| c.off).collect::<Vec<_>>(), [32, 32]);
        assert!(Header::parse(&z).unwrap().symtab.is_none());
        assert_eq!((le32(&b, b.len() - 3), be32(&[], 0), le64(&b, usize::MAX)), (None, None, None));
    }

    #[test]
    fn fat_entries() {
        let mut f = fat(false, &[(0x0100_0007, 0x1000, 0x10), (CPU_TYPE_ARM64, 0x2000, 0x20)]);
        let fat32 = Fat::parse(&f).unwrap();
        assert_eq!((fat32.wide, fat32.count, fat32.entry), (false, Some(2), 20));
        assert_eq!(fat32.arch(1), Some(FatArch { cputype: CPU_TYPE_ARM64, cpusubtype: 7, offset: 0x2000, size: 0x20, align: 14 }));
        assert_eq!(fat32.archs().count(), 2);
        assert_eq!(arm64_slice(&f), None, "the slice runs past the end");
        f.resize(0x2020, 0);
        assert_eq!(arm64_slice(&f), Some((0x2000, 0x20)));

        let f = fat(true, &[(CPU_TYPE_ARM64, 0x1_0000_0000, 8)]);
        let fat64 = Fat::parse(&f).unwrap();
        assert_eq!((fat64.wide, fat64.entry), (true, 32));
        assert_eq!(fat64.archs().map(|a| (a.offset, a.size, a.align)).collect::<Vec<_>>(), [(0x1_0000_0000, 8, 14)]);
        assert_eq!(arm64_slice(&f), None, "arm64_slice reads 32-bit fat files only");
        assert!(Fat::parse(&thin(&[])).is_none());
    }

    #[test]
    fn fat_truncated() {
        let f = fat(false, &[(CPU_TYPE_ARM64, 0x40, 0), (CPU_TYPE_ARM64, 0x40, 0)]);
        // cut inside the second entry: the walk ends at the first
        let cut = Fat::parse(&f[..40]).unwrap();
        assert_eq!((cut.count, cut.archs().count(), cut.arch(1)), (Some(2), 1, None));
        // a magic but no count
        let bare = Fat::parse(&f[..6]).unwrap();
        assert_eq!((bare.count, bare.archs().count()), (None, 0));
        assert!(Fat::parse(&f[..3]).is_none());
        assert_eq!(arm64_slice(&f[..6]), None);
    }
}
