//! Apple Archive ("AA01", what a decrypted simulator-runtime or Metal-toolchain AEA holds) read on Linux: regular
//! files and directories, enough for the disk image inside. A decrypted AEA is metadata entries around one pbzx stream
//! that holds the real archive; that stream is walked in place.
//!
//! An entry is "AA01", a u16 header size, then fields: a 3-char key and a type char. '1' '2' '4' '8': unsigned ints of
//! that size; '*': a flag; 'P': u16 length + string; 'T' 'S': 12 bytes; 'A' 'B' 'C': the size (u16/u32/u64) of a blob
//! that follows the header, in field order; 'F'..'J': hashes. TYP is the entry type: 'F' file, 'D' dir, 'L' link,
//! 'M' metadata.
use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::Path;

pub struct Entry {
    pub typ: u8,
    pub path: String,
    /// (field key, size) of the blobs after the header
    pub blobs: Vec<(String, u64)>,
}

fn le(b: &[u8]) -> u64 {
    b.iter().rev().fold(0, |a, x| (a << 8) | *x as u64)
}

fn entry(r: &mut dyn Read) -> Result<Option<Entry>> {
    let mut hd = [0u8; 6];
    let mut got = 0;
    while got < 6 {
        match r.read(&mut hd[got..])? {
            0 => return Ok(None), // the end (a partial header there too: nothing more to read)
            n => got += n,
        }
    }
    if &hd[..4] != b"AA01" {
        bail!("bad header magic {:?}", String::from_utf8_lossy(&hd[..4]));
    }
    let mut h = vec![0u8; (le(&hd[4..]) as usize).saturating_sub(6)];
    r.read_exact(&mut h)?;
    let mut e = Entry { typ: 0, path: String::new(), blobs: vec![] };
    let mut o = 0;
    while o + 4 <= h.len() {
        let key = String::from_utf8_lossy(&h[o..o + 3]).into_owned();
        let t = h[o + 3];
        o += 4;
        let field = |o: usize, n: usize| h.get(o..o + n).context("truncated header");
        match t {
            b'1' | b'2' | b'4' | b'8' => {
                let n = (t - b'0') as usize;
                if key == "TYP" {
                    e.typ = le(field(o, n)?) as u8;
                }
                o += n;
            }
            b'*' => {}
            b'P' => {
                let n = le(field(o, 2)?) as usize;
                o += 2;
                if key == "PAT" {
                    e.path = String::from_utf8_lossy(field(o, n)?).into_owned();
                }
                o += n;
            }
            b'T' | b'S' => o += 12,
            b'A' | b'B' | b'C' => {
                let n = [2, 4, 8][(t - b'A') as usize];
                e.blobs.push((key, le(field(o, n)?)));
                o += n;
            }
            b'F' => o += 4,
            b'G' => o += 20,
            b'H' => o += 32,
            b'I' => o += 48,
            b'J' => o += 64,
            _ => bail!("unknown field type {key}{}", t as char),
        }
    }
    Ok(Some(e))
}

/// The largest pbzx chunk taken, stored or unpacked (Apple's are 16 MiB)
const MAX_PBZX_CHUNK: u64 = 64 << 20;

/// A pbzx stream (magic, u64 BE chunk size, then chunks: u64 BE size, u64 BE stored size, xz data or the raw bytes
/// when it is not xz) read forward
pub(crate) struct Pbzx<R: Read> {
    r: R,
    buf: Vec<u8>,
    pos: usize,
}

impl<R: Read> Pbzx<R> {
    pub(crate) fn new(mut r: R) -> Result<Self> {
        let mut hd = [0u8; 12];
        r.read_exact(&mut hd)?;
        if &hd[..4] != b"pbzx" {
            bail!("not pbzx");
        }
        Ok(Pbzx { r, buf: vec![], pos: 0 })
    }
}

impl<R: Read> Read for Pbzx<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos == self.buf.len() {
            let mut hd = [0u8; 16];
            if self.r.read(&mut hd[..1])? == 0 {
                return Ok(0);
            }
            self.r.read_exact(&mut hd[1..])?;
            let (size, stored) = (u64::from_be_bytes(hd[..8].try_into().unwrap_or_default()), u64::from_be_bytes(hd[8..].try_into().unwrap_or_default()));
            if size > MAX_PBZX_CHUNK || stored > MAX_PBZX_CHUNK {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("pbzx chunk of {size} / {stored} bytes is too large")));
            }
            let mut chunk = vec![0u8; stored as usize];
            self.r.read_exact(&mut chunk)?;
            self.buf = if chunk.starts_with(b"\xfd7zXZ\0") {
                let mut d = Vec::with_capacity(size as usize);
                liblzma::read::XzDecoder::new(&chunk[..]).take(size + 1).read_to_end(&mut d)?;
                if d.len() as u64 != size {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("pbzx chunk unpacks to {} bytes, not {size}", d.len())));
                }
                d
            } else {
                chunk
            };
            self.pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

pub(crate) fn skip(r: &mut dyn Read, n: u64) -> Result<()> {
    let got = std::io::copy(&mut r.take(n), &mut std::io::sink())?;
    if got != n {
        bail!("truncated archive");
    }
    Ok(())
}

/// Walks the archive: `seen` gets each entry; with `out`, files and directories are written under it (`wrote` gets
/// each file and its size)
pub fn walk(r: &mut dyn Read, out: Option<&Path>, seen: &mut dyn FnMut(&Entry), wrote: &mut dyn FnMut(&Path, u64)) -> Result<()> {
    while let Some(e) = entry(r)? {
        seen(&e);
        for (key, size) in &e.blobs {
            let mut blob = (&mut *r).take(*size);
            if e.typ == b'M' && key == "DAT" && *size > 1 << 20 {
                walk(&mut Pbzx::new(&mut blob)?, out, seen, wrote)?;
                std::io::copy(&mut blob, &mut std::io::sink())?;
            } else if let (Some(out), b'F', "DAT") = (out, e.typ, key.as_str()) {
                let dst = crate::safepath::join(out, &e.path)?;
                if dst == out {
                    bail!("a file entry without a path");
                }
                crate::safepath::create_parent(&dst)?;
                let n = std::io::copy(&mut blob, &mut crate::safepath::create_file(&dst)?)?;
                if n != *size {
                    bail!("truncated archive");
                }
                wrote(&dst, n);
            } else {
                skip(&mut blob, *size)?;
            }
        }
        if let (Some(out), b'D', false) = (out, e.typ, e.path.is_empty()) {
            std::fs::create_dir_all(crate::safepath::join(out, &e.path)?)?;
        }
    }
    Ok(())
}

/// Unpacks an archive file into `out`
pub fn extract(archive: &Path, out: &Path) -> Result<()> {
    let mut f = std::io::BufReader::new(std::fs::File::open(archive).with_context(|| archive.display().to_string())?);
    walk(&mut f, Some(out), &mut |_| {}, &mut |_, _| {})
}
