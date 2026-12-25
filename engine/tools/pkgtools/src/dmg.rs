//! UDIF v4 (`UDZO`, Zlib-compressed) `.dmg` container builder backed by `udif` 0.5.0 (MIT).

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result};
use udif::{CompressionMethod, DmgBuilder};

use crate::hfsplus::build_hfsplus_volume;

/// Build a genuine Apple UDIF (`UDZO`) HFS+ `.dmg` (and optionally dump the raw HFS+ image).
pub fn create_udif_dmg(
    app_or_stage_dir: &Path,
    out_dmg: &Path,
    volume_name: &str,
    wrap_top_dir: bool,
    include_applications_symlink: bool,
    raw_hfs_out: Option<&Path>,
) -> Result<()> {
    let hfs_bytes = build_hfsplus_volume(
        app_or_stage_dir,
        volume_name,
        wrap_top_dir,
        include_applications_symlink,
    )?;

    if let Some(raw_path) = raw_hfs_out {
        if let Some(parent) = raw_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(raw_path, &hfs_bytes)
            .with_context(|| format!("writing raw HFS+ image to {}", raw_path.display()))?;
    }

    if let Some(parent) = out_dmg.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let total_sectors = (hfs_bytes.len() as u64) / 512;

    DmgBuilder::new()
        .compression(CompressionMethod::Zlib)
        .add_partition("Apple_HFS", hfs_bytes)
        .build(out_dmg)
        .with_context(|| format!("building UDIF UDZO DMG at {}", out_dmg.display()))?;

    // Ensure koly.sector_count (offset 492..500 of the 512-byte koly trailer) is populated in-place for macOS hdiutil.
    if total_sectors > 0 {
        let mut f = OpenOptions::new().read(true).write(true).open(out_dmg)?;
        let len = f.metadata()?.len();
        if len >= 512 {
            let mut magic = [0u8; 4];
            f.seek(SeekFrom::End(-512))?;
            f.read_exact(&mut magic)?;
            if &magic == b"koly" {
                let mut cur = [0u8; 8];
                f.seek(SeekFrom::End(-20))?;
                f.read_exact(&mut cur)?;
                if u64::from_be_bytes(cur) == 0 {
                    f.seek(SeekFrom::End(-20))?;
                    f.write_all(&total_sectors.to_be_bytes())?;
                }
            }
        }
    }

    Ok(())
}
