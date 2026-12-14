//! UDIF v4 (`UDZO`, Zlib-compressed) `.dmg` container builder backed by `udif` 0.5.0 (MIT).

use std::fs;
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

    // Ensure koly.sector_count (offset 492..500 of the 512-byte koly trailer) is populated for macOS hdiutil.
    let mut dmg_bytes = fs::read(out_dmg)?;
    if dmg_bytes.len() >= 512 {
        let koly_start = dmg_bytes.len() - 512;
        if &dmg_bytes[koly_start..koly_start + 4] == b"koly" {
            let cur_sectors = u64::from_be_bytes(
                dmg_bytes[koly_start + 492..koly_start + 500]
                    .try_into()
                    .unwrap(),
            );
            if cur_sectors == 0 && total_sectors > 0 {
                dmg_bytes[koly_start + 492..koly_start + 500]
                    .copy_from_slice(&total_sectors.to_be_bytes());
                fs::write(out_dmg, dmg_bytes)?;
            }
        }
    }

    Ok(())
}
