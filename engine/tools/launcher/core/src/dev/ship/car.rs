//! An offline structural check of an Assets.car (compiled asset catalog). Apple's `assetutil --validate-file` is the
//! oracle; two defects of AssetKit-built cars made it fail while `assetutil --info` accepted both:
//!   - BITMAPKEYS: each asset's 52-byte descriptor must equal, per KEYFORMAT attribute, the OR of `1 << token` over
//!     the asset's renditions (the scale mask in header slot 6), else "invalid bitmapindex";
//!   - image blocks: the TVL 1007 stride must be the byte width of the rows in the MLEC/KCBC chunks, else "early EOF".
//!
//! An empty list of problems does not prove Apple accepts the car.
use anyhow::{bail, ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};

const MAX_PER_KIND: usize = 3;

fn be(d: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(d.get(o..o + 4).context("past the end")?.try_into()?))
}

fn le(d: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(d.get(o..o + 4).context("past the end")?.try_into()?))
}

/// The BOMStore container (big endian)
struct Bom<'a> {
    data: &'a [u8],
    blocks: Vec<(u32, u32)>,
    vars: BTreeMap<String, u32>,
}

impl<'a> Bom<'a> {
    fn new(data: &'a [u8]) -> Result<Self> {
        ensure!(data.starts_with(b"BOMStore"), "not a BOMStore file");
        let (index_off, vars_off, vars_len) = (be(data, 16)? as usize, be(data, 24)? as usize, be(data, 28)? as usize);
        ensure!(index_off + 4 <= data.len() && vars_off + 4 <= data.len(), "BOM header points past the end of the file");
        let n = be(data, index_off)? as usize;
        ensure!(index_off + 4 + 8 * n <= data.len(), "BOM index declares {n} entries but the file ends inside the index table");
        let blocks: Vec<(u32, u32)> = (0..n).map(|i| (be(data, index_off + 4 + 8 * i).unwrap(), be(data, index_off + 8 + 8 * i).unwrap())).collect();
        // unused slots: (0, 0) from actool, (offset, 0) from AssetKit, (0xFFFFFFFF, 0xFFFFFFFF) after assetutil -U
        for (i, &(off, len)) in blocks.iter().enumerate() {
            ensure!(len == 0 || off == u32::MAX || off as usize + len as usize <= data.len(), "BOM block {i} ends at {}, past the file end {}", off as usize + len as usize, data.len());
        }
        let (mut pos, mut vars) = (vars_off + 4, BTreeMap::new());
        for _ in 0..be(data, vars_off)? {
            ensure!(pos + 5 <= data.len(), "BOM variable table is truncated");
            let (index, len) = (be(data, pos)?, data[pos + 4] as usize);
            let name = data.get(pos + 5..pos + 5 + len).context("BOM variable table is truncated")?;
            vars.insert(name.iter().map(|&c| c as char).collect(), index);
            pos += 5 + len;
        }
        ensure!(vars_len == 0 || pos - vars_off <= vars_len, "BOM variable table is longer than its declared size");
        Ok(Bom { data, blocks, vars })
    }

    fn block(&self, i: u32) -> Result<&'a [u8]> {
        let (off, len) = *self.blocks.get(i as usize).context("no such BOM block")?;
        self.data.get(off as usize..off as usize + len as usize).context("BOM block past the end")
    }

    fn var(&self, name: &str) -> Result<&'a [u8]> {
        self.block(*self.vars.get(name).with_context(|| format!("BOM variable {name} is missing"))?)
    }

    /// (key block, value block) of every entry of the named tree, in order
    fn leaves(&self, name: &str) -> Result<Vec<(u32, u32)>> {
        let head = self.var(name)?;
        ensure!(head.starts_with(b"tree"), "{name} is not a tree");
        let (mut node, mut out, mut seen) = (be(head, 8)?, vec![], BTreeSet::new());
        loop {
            ensure!(seen.insert(node), "{name} tree loops");
            let b = self.block(node)?;
            let (is_leaf, count, forward) = (u16::from_be_bytes([b[0], b[1]]), u16::from_be_bytes([b[2], b[3]]) as usize, be(b, 4)?);
            if is_leaf == 0 {
                node = be(b, 12)?;
                continue;
            }
            for i in 0..count {
                out.push((be(b, 16 + 8 * i)?, be(b, 12 + 8 * i)?));
            }
            if forward == 0 {
                return Ok(out);
            }
            node = forward;
        }
    }
}

/// Bytes an LZFSE stream decodes to, from its block headers; None for a block kind not read here or a cut stream
fn lzfse_raw_size(s: &[u8]) -> Option<u64> {
    let (mut pos, mut total) = (0usize, 0u64);
    let u = |o: usize| s.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as u64);
    let q = |o: usize| s.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap()));
    while pos + 4 <= s.len() {
        match &s[pos..pos + 4] {
            b"bvx$" => return Some(total),
            b"bvx-" => {
                let n = u(pos + 4)?;
                total += n;
                pos += 8 + n as usize;
            }
            b"bvxn" if pos + 12 <= s.len() => {
                total += u(pos + 4)?;
                pos += 12 + u(pos + 8)? as usize;
            }
            b"bvx2" if pos + 32 <= s.len() => {
                let (p0, p1, p2) = (q(pos + 8)?, q(pos + 16)?, q(pos + 24)?);
                total += u(pos + 4)?;
                pos += (p2 & 0xffff_ffff) as usize + ((p0 >> 20) & 0xfffff) as usize + ((p1 >> 40) & 0xfffff) as usize;
            }
            _ => return None,
        }
    }
    None
}

fn bitmap_keys(bom: &Bom, problems: &mut Vec<String>) -> Result<()> {
    let kf = bom.var("KEYFORMAT")?;
    let n = le(kf, 8)? as usize;
    let fmt: Vec<u32> = (0..n).map(|i| le(kf, 12 + 4 * i)).collect::<Result<_>>()?;
    let (Some(ident_at), Some(scale_at)) = (fmt.iter().position(|&a| a == 17), fmt.iter().position(|&a| a == 12)) else {
        problems.push("KEYFORMAT has no identifier or scale attribute".into());
        return Ok(());
    };
    let (mut masks, mut has_other) = (BTreeMap::<u16, Vec<u32>>::new(), BTreeSet::new());
    for (kb, vb) in bom.leaves("RENDITIONS")? {
        let key = bom.block(kb)?;
        let tokens: Vec<u16> = key.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let ident = *tokens.get(ident_at).context("short rendition key")?;
        let row = masks.entry(ident).or_insert_with(|| vec![0; n]);
        for (i, &t) in tokens.iter().take(n).enumerate() {
            if t < 32 {
                row[i] |= 1 << t;
            }
        }
        let csi = bom.block(vb)?;
        if !csi.starts_with(b"ISTC") || !csi.get(40..168).is_some_and(|n| n.starts_with(b"ZZZZPackedAsset")) {
            has_other.insert(ident);
        }
    }
    if !bom.vars.contains_key("BITMAPKEYS") {
        if !masks.is_empty() {
            problems.push("no BITMAPKEYS tree although the car has renditions: assetutil reports invalid bitmapindex".into());
        }
        return Ok(());
    }
    let (mut bad, mut seen) = (0, BTreeSet::new());
    for (ident, vb) in bom.leaves("BITMAPKEYS")? {
        let ident = ident as u16;
        seen.insert(ident);
        let words: Vec<u32> = bom.block(vb)?.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
        let Some(row) = masks.get(&ident) else {
            bad += 1;
            if bad <= MAX_PER_KIND {
                problems.push(format!("BITMAPKEYS row for identifier {ident} has no renditions"));
            }
            continue;
        };
        let mut want = vec![1, 0, (n as u32 + 1) * 4, n as u32, u32::MAX, 1, row[scale_at]];
        want.extend(row.iter().skip(3).take(n.saturating_sub(6)));
        want.extend([u32::MAX; 3]);
        if words != want {
            bad += 1;
            if bad <= MAX_PER_KIND {
                let diff: Vec<String> = words.iter().zip(&want).enumerate().filter(|(_, (w, g))| w != g).take(4).map(|(i, (w, g))| format!("({i}, {w}, {g})")).collect();
                problems.push(format!("BITMAPKEYS row for identifier {ident} differs from its renditions (word index, stored, expected): [{}]", diff.join(", ")));
            }
        }
    }
    // an identifier whose renditions are all packed symbol atlases has no row in any Xcode actool car
    let missing: Vec<String> = has_other.difference(&seen).take(5).map(|i| i.to_string()).collect();
    if !missing.is_empty() {
        problems.push(format!("BITMAPKEYS has no row for identifier(s) [{}] although RENDITIONS holds them", missing.join(", ")));
    }
    if bad > MAX_PER_KIND {
        problems.push(format!("BITMAPKEYS: {bad} rows in all differ from their renditions"));
    }
    Ok(())
}

/// One chunked rendition's problem, if any; None for a rendition not checked here
fn image_block(csi: &[u8]) -> Result<Option<Result<(), String>>> {
    let height = le(csi, 16)?;
    let body = 184 + le(csi, 168)? as usize;
    let (mut pos, mut stride) = (184, None);
    while pos + 8 <= body {
        let (kind, size) = (le(csi, pos)?, le(csi, pos + 4)? as usize);
        if kind == 1007 && size == 4 {
            stride = Some(le(csi, pos + 8)? as u64);
        }
        pos += 8 + size;
    }
    if csi.get(body..body + 4) != Some(b"MLEC") {
        return Ok(None);
    }
    // the word at +8 is 4 for chunked KCBC bodies and 11 for Apple's dmp2 pixel record (marker at +32: not read here)
    let layout = le(csi, body + 8)?;
    if layout == 11 && csi.get(body + 32..body + 36) == Some(b"dmp2") {
        return Ok(None);
    }
    let Some(stride) = stride.filter(|_| layout == 4) else {
        return Ok(Some(Err(if layout != 4 {
            format!("MLEC layout word {layout} is neither the chunked form (4) nor Apple's dmp2 record (11)")
        } else {
            "an MLEC body with no TVL 1007 stride".into()
        })));
    };
    let (mut pos, mut rows_total) = (body + 16, 0);
    for chunk in 0..le(csi, body + 12)? {
        if csi.get(pos..pos + 4) != Some(b"KCBC") {
            return Ok(Some(Err(format!("chunk {chunk} has no KCBC magic"))));
        }
        let (rows, size) = (le(csi, pos + 12)?, le(csi, pos + 16)? as usize);
        let Some(raw) = csi.get(pos + 20..pos + 20 + size).and_then(lzfse_raw_size) else {
            return Ok(Some(Err(format!("chunk {chunk}: the LZFSE block kind or length cannot be read"))));
        };
        if raw != rows as u64 * stride {
            return Ok(Some(Err(format!("chunk {chunk}: {rows} rows decode to {raw} bytes, the TVL stride {stride} wants {}", rows as u64 * stride))));
        }
        rows_total += rows;
        pos += 20 + size;
    }
    Ok(Some(if rows_total == height { Ok(()) } else { Err(format!("chunks cover {rows_total} rows, the header says {height}")) }))
}

fn image_blocks(bom: &Bom, problems: &mut Vec<String>) -> Result<()> {
    let (mut bad, mut checked) = (0, 0);
    for (_, vb) in bom.leaves("RENDITIONS")? {
        let csi = bom.block(vb)?;
        if !csi.starts_with(b"ISTC") || csi.len() < 188 {
            continue;
        }
        let Some(r) = image_block(csi)? else { continue };
        checked += 1;
        if let Err(p) = r {
            bad += 1;
            if bad <= MAX_PER_KIND {
                let name = &csi[40..168];
                let name = String::from_utf8_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())]);
                problems.push(format!("rendition '{name}' ({}x{}): {p}", le(csi, 12)?, le(csi, 16)?));
            }
        }
    }
    if bad > MAX_PER_KIND {
        problems.push(format!("image blocks: {bad} of {checked} chunked renditions are inconsistent in all"));
    }
    Ok(())
}

/// The problems found in one Assets.car; empty when every check here passed
pub fn check_car(data: &[u8]) -> Vec<String> {
    let mut problems = vec![];
    let r = (|| -> Result<()> {
        let bom = Bom::new(data)?;
        for v in ["CARHEADER", "KEYFORMAT", "RENDITIONS", "FACETKEYS"] {
            if !bom.vars.contains_key(v) {
                bail!("BOM variable {v} is missing");
            }
        }
        if bom.leaves("RENDITIONS")?.is_empty() {
            problems.push("car has no renditions (assetutil reports invalid bitmapindex)".into());
        }
        bitmap_keys(&bom, &mut problems)?;
        image_blocks(&bom, &mut problems)
    })();
    if let Err(e) = r {
        problems.push(format!("unreadable car: {e}"));
    }
    problems
}

/// {member: problems} for every .car in an .ipa
pub fn check_ipa(ipa: &std::path::Path) -> Result<Vec<(String, Vec<String>)>> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(ipa)?)?;
    let mut out = vec![];
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        let name = f.name()?.into_owned();
        if name.ends_with(".car") {
            let mut b = vec![];
            std::io::Read::read_to_end(&mut f, &mut b)?;
            out.push((name, check_car(&b)));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tests/dev/fixtures/car (cars Apple's assetutil judged; README.md there); CAR_ORACLE: a directory of cars and
    /// the expected.json the fork's car_check.py wrote for them (its unit tests' mutants)
    #[test]
    fn cars() {
        let d = crate::aot::repo_root().join("tests/dev/fixtures/car");
        let car = |n: &str| check_car(&std::fs::read(d.join(n)).unwrap());
        for n in ["colors-xcode-actool.car", "action-assetkit.car", "colors-assetkit-old-assetutil-U.car"] {
            assert_eq!(car(n), Vec::<String>::new(), "{n}");
        }
        assert!(car("colors-assetkit-old.car").iter().all(|p| p.contains("BITMAPKEYS")));
        assert_eq!(car("empty-assetkit-old.car"), vec!["car has no renditions (assetutil reports invalid bitmapindex)"]);
        assert!(check_car(b"BOMStore\0\0\0\0\0\0\0\0")[0].starts_with("unreadable car"));
        let Some(o) = std::env::var_os("CAR_ORACLE").map(std::path::PathBuf::from) else { return };
        let want: std::collections::BTreeMap<String, Vec<String>> = serde_json::from_slice(&std::fs::read(o.join("expected.json")).unwrap()).unwrap();
        for (k, w) in want {
            let got = check_car(&std::fs::read(o.join(format!("{k}.car"))).unwrap());
            let norm = |v: &[String]| v.iter().map(|p| if p.starts_with("unreadable car") { "unreadable car".to_string() } else { p.clone() }).collect::<Vec<_>>();
            assert_eq!(norm(&got), norm(&w), "{k}");
        }
    }
}
