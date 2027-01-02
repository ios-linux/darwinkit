//! Wave S Virtual Hardware Suite (`simhw`, FEAT-S-HW, #135): host-side controller for all 7
//! virtual hardware & network testing subsystems backed by `<device>/data/tmp/x86sim-simhw/`
//! and `<device>/data/x86sim-net/`:
//!
//! 1. `simcam`      — Virtual camera feed (`testpattern`, `png`, `mp4`, `qrcode`, `webcam`)
//! 2. `simble`      — Virtual CoreBluetooth GATT peripheral/service/characteristic profiles
//! 3. `simstorekit` — `.storekit` JSON catalog parser + local P-256 ES256 JWS transaction signer
//!                    targeting `storekitd`'s private local-testing certificate hook (NEVER
//!                    touching `TrustStore.sqlite3`!)
//! 4. `simapns`     — Local APNs + PushKit VoIP JSONL delivery queue
//! 5. `simauth`     — Biometrics++ policy, P-256 WebAuthn Passkeys assertion signer, and offline
//!                    X.509 root certificate staging
//! 6. `simmotion`   — 100 Hz IMU & GPX 1.1 route parser / Haversine trajectory interpolator
//! 7. `simnet`      — HAR 1.2 replay archive & Chaos Proxy rules controller for `libsimnet.dylib`
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use x509_cert::der::asn1::{BitString, OctetString, UtcTime};
use x509_cert::der::oid::db::rfc5280;
use x509_cert::der::oid::ObjectIdentifier;
use x509_cert::der::{Decode, Encode};
use x509_cert::ext::pkix::{ExtendedKeyUsage, KeyUsage, KeyUsages};
use x509_cert::ext::Extension;
use x509_cert::name::Name;
use x509_cert::serial_number::SerialNumber;
use x509_cert::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
use x509_cert::time::{Time, Validity};
use x509_cert::{Certificate, TbsCertificate, Version};

/// Seam C contract (`simhw` <-> `simstubd`): real iOS Simulator Mach services that MUST remain
/// live (never parked by `simstubd`) when `<device>/simhw.json` is present so the Wave S virtual
/// hardware shims and Apple frameworks they hook remain functional.
pub const SIMHW_REQUIRED_MACH_SERVICES: &[&str] = &[
    // Real iOS Simulator daemons hooked or fronted by simhw shims
    "com.apple.storekitd",
    "com.apple.bluetoothd",
    "com.apple.apsd",
    "com.apple.locationd",
    "com.apple.usernotificationsd",
    "com.apple.CoreAuthentication.daemon",
    "com.apple.LocalAuthenticationUIService",
    "com.apple.cameracaptured",
    "com.apple.cmio.registerassistantservice",
    // simhw guest shim endpoints
    "com.x86sim.simhw.cam",
    "com.x86sim.simhw.ble",
    "com.x86sim.simhw.storekit",
    "com.x86sim.simhw.apns",
    "com.x86sim.simhw.auth",
    "com.x86sim.simhw.motion",
];

/// OID `1.2.840.10045.4.3.2` (`ecdsa-with-SHA256`, RFC 5912).
const OID_ECDSA_WITH_SHA256: &str = "1.2.840.10045.4.3.2";

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Device-local control directory read by guest `simhw` shims (`<device>/data/tmp/x86sim-simhw`).
pub fn simhw_dir(device: &Path) -> PathBuf {
    device.join("data/tmp/x86sim-simhw")
}

/// Device-local `simnet` directory read by `libsimnet.dylib` (`<device>/data/x86sim-net`).
pub fn simnet_dir(device: &Path) -> PathBuf {
    device.join("data/x86sim-net")
}

/// Seam C activation marker read by `simstubd` / boot (`<device>/simhw.json`).
pub fn simhw_marker_path(device: &Path) -> PathBuf {
    device.join("simhw.json")
}

/// Private local-testing certificate & StoreKit catalog directory (explicitly separate from
/// `TrustStore.sqlite3`).
pub fn storekit_dir(device: &Path) -> PathBuf {
    simhw_dir(device).join("storekit")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn b64url_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

fn b64url_decode(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .context("invalid base64url encoding")
}

fn b64std_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn b64std_decode(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .context("invalid standard base64 encoding")
}

fn sha256_hex(data: &[u8]) -> String {
    crate::hex(&Sha256::digest(data))
}

#[cfg(windows)]
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(lp_existing: *const u16, lp_new: *const u16, dw_flags: u32) -> i32;
    }
    let mut from: Vec<u16> = src.as_os_str().encode_wide().collect();
    from.push(0);
    let mut to: Vec<u16> = dst.as_os_str().encode_wide().collect();
    to.push(0);
    // SAFETY: NUL-terminated UTF-16 buffers live across the synchronous MoveFileExW call.
    let ok = unsafe {
        MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::rename(src, dst)
}

/// Atomically writes `bytes` to `path` via a unique sibling temp file and atomic replace.
/// When `private_mode` is true, restricts permissions to `0600` on Unix before persisting.
fn write_atomic(path: &Path, bytes: &[u8], private_mode: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("simhw");
    let tmp = path.with_file_name(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> Result<()> {
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            if private_mode {
                opts.mode(0o600);
            }
            opts.open(&tmp).with_context(|| format!("create {}", tmp.display()))?
        };
        #[cfg(not(unix))]
        let mut f = {
            let _ = private_mode;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .with_context(|| format!("create {}", tmp.display()))?
        };
        f.write_all(bytes).with_context(|| format!("write {}", tmp.display()))?;
        f.sync_all().ok();
        #[cfg(unix)]
        if private_mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("chmod 0600 {}", tmp.display()))?;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replace {} -> {}", tmp.display(), path.display()));
    }
    Ok(())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T, private_mode: bool) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).context("serialize simhw JSON")?;
    write_atomic(path, &bytes, private_mode)
}

fn read_json_opt<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let val = serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(val))
}

fn remove_if_exists(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// Encodes a 64-byte IEEE P1363 ECDSA `(r || s)` signature into canonical ASN.1 DER
/// (`SEQUENCE { INTEGER r, INTEGER s }`).
pub fn ecdsa_p1363_to_der(raw: &[u8]) -> Result<Vec<u8>> {
    anyhow::ensure!(raw.len() == 64, "ECDSA P-256 signature must be 64 bytes, got {}", raw.len());
    fn encode_int(bytes: &[u8]) -> Vec<u8> {
        let mut s = bytes;
        while s.len() > 1 && s[0] == 0 {
            s = &s[1..];
        }
        let pad = (s[0] & 0x80) != 0;
        let len = s.len() + usize::from(pad);
        let mut out = Vec::with_capacity(2 + len);
        out.push(0x02);
        out.push(len as u8);
        if pad {
            out.push(0x00);
        }
        out.extend_from_slice(s);
        out
    }
    let r = encode_int(&raw[..32]);
    let s = encode_int(&raw[32..64]);
    let mut seq = Vec::with_capacity(2 + r.len() + s.len());
    seq.push(0x30);
    seq.push((r.len() + s.len()) as u8);
    seq.extend_from_slice(&r);
    seq.extend_from_slice(&s);
    Ok(seq)
}

/// Decodes a canonical ASN.1 DER ECDSA P-256 signature into 64-byte IEEE P1363 `(r || s)`.
pub fn ecdsa_der_to_p1363(der: &[u8]) -> Result<[u8; 64]> {
    anyhow::ensure!(der.len() >= 8 && der[0] == 0x30, "invalid DER ECDSA sequence");
    let seq_len = der[1] as usize;
    anyhow::ensure!(seq_len + 2 == der.len(), "DER ECDSA length mismatch");
    fn read_int<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
        anyhow::ensure!(*pos + 2 <= buf.len() && buf[*pos] == 0x02, "expected DER INTEGER");
        let len = buf[*pos + 1] as usize;
        *pos += 2;
        anyhow::ensure!(len > 0 && *pos + len <= buf.len(), "truncated DER INTEGER");
        let mut s = &buf[*pos..*pos + len];
        *pos += len;
        if s.len() == 33 && s[0] == 0x00 {
            s = &s[1..];
        }
        anyhow::ensure!(s.len() <= 32, "DER INTEGER exceeds 32 bytes for P-256");
        Ok(s)
    }
    let mut pos = 2usize;
    let r = read_int(der, &mut pos)?;
    let s = read_int(der, &mut pos)?;
    anyhow::ensure!(pos == der.len(), "trailing bytes after DER ECDSA signature");
    let mut out = [0u8; 64];
    out[32 - r.len()..32].copy_from_slice(r);
    out[64 - s.len()..64].copy_from_slice(s);
    Ok(out)
}

// ============================================================================
// 1. simcam — Virtual Camera Feed
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CamSource {
    TestPattern,
    Png,
    Mp4,
    QrCode,
    Webcam,
}

impl FromStr for CamSource {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "testpattern" | "test" | "bars" => Ok(Self::TestPattern),
            "png" | "image" => Ok(Self::Png),
            "mp4" | "video" => Ok(Self::Mp4),
            "qrcode" | "qr" => Ok(Self::QrCode),
            "webcam" | "v4l2" => Ok(Self::Webcam),
            other => bail!("unsupported camera source {other:?} (expected testpattern|png|mp4|qrcode|webcam)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CamPixelFormat {
    #[serde(rename = "BGRA")]
    Bgra,
    #[serde(rename = "NV12")]
    Nv12,
}

impl FromStr for CamPixelFormat {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "BGRA" | "BGRA8" => Ok(Self::Bgra),
            "NV12" | "YUV420" => Ok(Self::Nv12),
            other => bail!("unsupported pixel format {other:?} (expected BGRA|NV12)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamConfig {
    pub enabled: bool,
    pub source: CamSource,
    /// Host file path (for `png`/`mp4`/`webcam`) or QR payload string (for `qrcode`).
    pub path_or_payload: String,
    /// Guest-accessible staged asset path relative to `simhw_dir` (e.g. `cam-qrcode.png`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_asset: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pixel_format: CamPixelFormat,
    #[serde(default)]
    pub mirrored: bool,
}

impl Default for CamConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            source: CamSource::TestPattern,
            path_or_payload: String::new(),
            staged_asset: None,
            width: 1280,
            height: 720,
            fps: 30,
            pixel_format: CamPixelFormat::Bgra,
            mirrored: false,
        }
    }
}

impl CamConfig {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!((16..=7680).contains(&self.width), "camera width {} out of range 16..=7680", self.width);
        anyhow::ensure!((16..=4320).contains(&self.height), "camera height {} out of range 16..=4320", self.height);
        if self.pixel_format == CamPixelFormat::Nv12 {
            anyhow::ensure!(
                self.width % 2 == 0 && self.height % 2 == 0,
                "NV12 camera dimensions must be even, got {}x{}",
                self.width,
                self.height
            );
        }
        anyhow::ensure!((1..=120).contains(&self.fps), "camera fps {} out of range 1..=120", self.fps);
        match self.source {
            CamSource::Png | CamSource::Mp4 | CamSource::QrCode | CamSource::Webcam => {
                anyhow::ensure!(
                    !self.path_or_payload.trim().is_empty(),
                    "camera source {:?} requires non-empty path_or_payload",
                    self.source
                );
            }
            CamSource::TestPattern => {}
        }
        Ok(())
    }
}

/// Renders a high-contrast scannable QR code PNG (`width x height`) centered on a white quiet zone.
pub fn render_qr_png(payload: &str, width: u32, height: u32) -> Result<Vec<u8>> {
    anyhow::ensure!(!payload.is_empty(), "QR code payload must not be empty");
    let qr = qrcode::QrCode::new(payload.as_bytes()).context("encode QR code")?;
    let modules = qr.width();
    let colors = qr.to_colors();
    let quiet = 4usize;
    let grid = modules + quiet * 2;
    let side = width.min(height) as usize;
    let scale = (side / grid).max(1);
    let draw = grid * scale;
    let off_x = ((width as usize).saturating_sub(draw)) / 2;
    let off_y = ((height as usize).saturating_sub(draw)) / 2;

    let mut rgb = vec![255u8; (width as usize) * (height as usize) * 3];
    for my in 0..modules {
        for mx in 0..modules {
            if colors[my * modules + mx] != qrcode::Color::Dark {
                continue;
            }
            let x0 = off_x + (mx + quiet) * scale;
            let y0 = off_y + (my + quiet) * scale;
            for py in y0..(y0 + scale).min(height as usize) {
                for px in x0..(x0 + scale).min(width as usize) {
                    let idx = (py * (width as usize) + px) * 3;
                    rgb[idx] = 0;
                    rgb[idx + 1] = 0;
                    rgb[idx + 2] = 0;
                }
            }
        }
    }
    let mut out = Vec::with_capacity(8192);
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&rgb)?;
    }
    Ok(out)
}

pub fn set_camera(device: &Path, mut cfg: CamConfig) -> Result<CamConfig> {
    cfg.validate()?;
    let root = simhw_dir(device);
    fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
    match cfg.source {
        CamSource::QrCode => {
            let png = render_qr_png(&cfg.path_or_payload, cfg.width, cfg.height)?;
            let name = "cam-qrcode.png";
            write_atomic(&root.join(name), &png, false)?;
            cfg.staged_asset = Some(name.to_string());
        }
        CamSource::Png | CamSource::Mp4 => {
            let src = Path::new(&cfg.path_or_payload);
            anyhow::ensure!(src.is_file(), "camera asset not found: {}", src.display());
            let ext = if cfg.source == CamSource::Png { "png" } else { "mp4" };
            let name = format!("cam-asset.{ext}");
            let bytes = fs::read(src).with_context(|| format!("read {}", src.display()))?;
            anyhow::ensure!(!bytes.is_empty(), "camera asset is empty: {}", src.display());
            write_atomic(&root.join(&name), &bytes, false)?;
            cfg.staged_asset = Some(name);
        }
        CamSource::TestPattern | CamSource::Webcam => {
            cfg.staged_asset = None;
        }
    }
    write_json_atomic(&root.join("cam.json"), &cfg, false)?;
    sync_simhw_marker(device)?;
    Ok(cfg)
}

pub fn get_camera(device: &Path) -> Result<Option<CamConfig>> {
    read_json_opt(&simhw_dir(device).join("cam.json"))
}

pub fn clear_camera(device: &Path) -> Result<()> {
    let root = simhw_dir(device);
    remove_if_exists(&root.join("cam.json"))?;
    remove_if_exists(&root.join("cam-qrcode.png"))?;
    remove_if_exists(&root.join("cam-asset.png"))?;
    remove_if_exists(&root.join("cam-asset.mp4"))?;
    sync_simhw_marker(device)?;
    Ok(())
}

// ============================================================================
// 2. simble — Virtual CoreBluetooth GATT Profiles
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BleCharacteristic {
    pub uuid: String,
    #[serde(default)]
    pub properties: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_utf8: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_interval_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BleService {
    pub uuid: String,
    #[serde(default = "default_true")]
    pub primary: bool,
    #[serde(default)]
    pub characteristics: Vec<BleCharacteristic>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlePeripheral {
    pub id: String,
    pub name: String,
    #[serde(default = "default_rssi")]
    pub rssi: i32,
    #[serde(default = "default_true")]
    pub connectable: bool,
    #[serde(default)]
    pub advertised_services: Vec<String>,
    #[serde(default)]
    pub services: Vec<BleService>,
}

fn default_rssi() -> i32 {
    -55
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BleProfile {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub peripherals: Vec<BlePeripheral>,
}

pub fn validate_ble_uuid(uuid: &str) -> Result<()> {
    let u = uuid.trim();
    let is_hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    if (u.len() == 4 || u.len() == 8) && is_hex(u) {
        return Ok(());
    }
    if u.len() == 36 {
        let parts: Vec<&str> = u.split('-').collect();
        if parts.len() == 5
            && parts[0].len() == 8
            && parts[1].len() == 4
            && parts[2].len() == 4
            && parts[3].len() == 4
            && parts[4].len() == 12
            && parts.iter().all(|p| is_hex(p))
        {
            return Ok(());
        }
    }
    bail!("invalid BLE UUID {uuid:?} (expected 16-bit, 32-bit, or 128-bit UUID)")
}

impl BleProfile {
    pub fn validate(&self) -> Result<()> {
        const VALID_PROPS: &[&str] = &[
            "read",
            "write",
            "writeWithoutResponse",
            "notify",
            "indicate",
            "broadcast",
            "authenticatedSignedWrites",
        ];
        for p in &self.peripherals {
            anyhow::ensure!(!p.id.trim().is_empty(), "BLE peripheral id must not be empty");
            anyhow::ensure!(!p.name.trim().is_empty(), "BLE peripheral name must not be empty");
            anyhow::ensure!((-127..=20).contains(&p.rssi), "BLE peripheral RSSI {} out of range -127..=20", p.rssi);
            for u in &p.advertised_services {
                validate_ble_uuid(u)?;
            }
            for s in &p.services {
                validate_ble_uuid(&s.uuid)?;
                for c in &s.characteristics {
                    validate_ble_uuid(&c.uuid)?;
                    for prop in &c.properties {
                        anyhow::ensure!(
                            VALID_PROPS.contains(&prop.as_str()),
                            "unsupported BLE characteristic property {prop:?}"
                        );
                    }
                    if let Some(hex) = &c.value_hex {
                        anyhow::ensure!(
                            hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
                            "invalid value_hex {hex:?} for characteristic {}",
                            c.uuid
                        );
                    }
                    if let Some(ms) = c.notify_interval_ms {
                        anyhow::ensure!(ms >= 10, "notify_interval_ms must be >= 10 ms, got {ms}");
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn set_ble_profile(device: &Path, profile: BleProfile) -> Result<BleProfile> {
    profile.validate()?;
    write_json_atomic(&simhw_dir(device).join("ble.json"), &profile, false)?;
    sync_simhw_marker(device)?;
    Ok(profile)
}

pub fn get_ble_profile(device: &Path) -> Result<Option<BleProfile>> {
    read_json_opt(&simhw_dir(device).join("ble.json"))
}

pub fn clear_ble_profile(device: &Path) -> Result<()> {
    remove_if_exists(&simhw_dir(device).join("ble.json"))?;
    sync_simhw_marker(device)?;
    Ok(())
}

// ============================================================================
// 3. simstorekit — .storekit Parser + Local ES256 JWS + storekitd Private Cert Hook
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreKitProduct {
    pub product_id: String,
    pub product_type: String,
    pub display_price: String,
    #[serde(default)]
    pub reference_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurring_subscription_period: Option<String>,
    #[serde(default)]
    pub family_shareable: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreKitCatalog {
    pub bundle_id: String,
    pub storefront: String,
    pub currency: String,
    pub products: Vec<StoreKitProduct>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreKitIdentity {
    pub cert_der_path: PathBuf,
    pub cert_pem_path: PathBuf,
    pub key_pem_path: PathBuf,
    pub cert_sha256: String,
    pub cert_der: Vec<u8>,
    pub key_pem: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreKitTransactionRecord {
    pub transaction_id: String,
    pub original_transaction_id: String,
    pub bundle_id: String,
    pub product_id: String,
    pub product_type: String,
    pub quantity: u32,
    pub purchase_date_ms: u64,
    pub expires_date_ms: Option<u64>,
    pub jws: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreKitLocalState {
    pub hook_target: String,
    pub trust_store_modified: bool,
    pub cert_file: String,
    pub cert_sha256: String,
    pub catalog: StoreKitCatalog,
    #[serde(default)]
    pub transactions: Vec<StoreKitTransactionRecord>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoreKitVerifiedJws {
    pub alg: String,
    pub cert_sha256: String,
    pub payload: Value,
}

fn parse_product_obj(obj: &Map<String, Value>, sub_group: Option<&str>) -> Option<StoreKitProduct> {
    let product_id = obj.get("productID").and_then(Value::as_str)?.trim().to_string();
    if product_id.is_empty() {
        return None;
    }
    let product_type = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or(if sub_group.is_some() { "AutoRenewable" } else { "NonConsumable" })
        .to_string();
    let display_price = obj
        .get("displayPrice")
        .and_then(Value::as_str)
        .unwrap_or("0.99")
        .to_string();
    let reference_name = obj
        .get("referenceName")
        .and_then(Value::as_str)
        .unwrap_or(&product_id)
        .to_string();
    let subscription_group_id = obj
        .get("subscriptionGroupID")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| sub_group.map(String::from));
    let recurring_subscription_period = obj
        .get("recurringSubscriptionPeriod")
        .and_then(Value::as_str)
        .map(String::from);
    let family_shareable = obj.get("familyShareable").and_then(Value::as_bool).unwrap_or(false);
    let loc0 = obj
        .get("localizations")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object);
    let display_name = loc0.and_then(|l| l.get("displayName")).and_then(Value::as_str).map(String::from);
    let description = loc0.and_then(|l| l.get("description")).and_then(Value::as_str).map(String::from);
    Some(StoreKitProduct {
        product_id,
        product_type,
        display_price,
        reference_name,
        subscription_group_id,
        recurring_subscription_period,
        family_shareable,
        display_name,
        description,
    })
}

/// Parses an Xcode `.storekit` JSON document (`products` + `subscriptionGroups[].subscriptions`).
pub fn parse_storekit_str(raw: &str, bundle_id: &str) -> Result<StoreKitCatalog> {
    anyhow::ensure!(!bundle_id.trim().is_empty(), "bundle_id must not be empty");
    let root: Value = serde_json::from_str(raw).context("parse .storekit JSON")?;
    let obj = root.as_object().context(".storekit root must be a JSON object")?;
    let settings = obj.get("settings").and_then(Value::as_object);
    let storefront = settings
        .and_then(|s| s.get("_storefront"))
        .and_then(Value::as_str)
        .unwrap_or("USA")
        .to_string();
    let mut products = Vec::new();
    if let Some(arr) = obj.get("products").and_then(Value::as_array) {
        for item in arr {
            if let Some(m) = item.as_object() {
                if let Some(p) = parse_product_obj(m, None) {
                    products.push(p);
                }
            }
        }
    }
    if let Some(groups) = obj.get("subscriptionGroups").and_then(Value::as_array) {
        for g in groups {
            let Some(gm) = g.as_object() else { continue };
            let gid = gm.get("id").and_then(Value::as_str);
            if let Some(subs) = gm.get("subscriptions").and_then(Value::as_array) {
                for item in subs {
                    if let Some(m) = item.as_object() {
                        if let Some(p) = parse_product_obj(m, gid) {
                            products.push(p);
                        }
                    }
                }
            }
        }
    }
    anyhow::ensure!(!products.is_empty(), ".storekit file contains zero products or subscriptions");
    Ok(StoreKitCatalog {
        bundle_id: bundle_id.to_string(),
        storefront,
        currency: "USD".to_string(),
        products,
    })
}

pub fn parse_storekit_file(path: &Path, bundle_id: &str) -> Result<StoreKitCatalog> {
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    parse_storekit_str(&raw, bundle_id)
}

fn self_signed_p256_cert(
    secret: &p256::SecretKey,
    key_pem: &str,
    common_name: &str,
    org_unit: &str,
) -> Result<Vec<u8>> {
    let subject = Name::from_str(&format!("OU={org_unit},CN={common_name}"))?;
    let mut serial = [0u8; 20];
    OsRng.fill_bytes(&mut serial);
    serial[0] = (serial[0] & 0x7f) | 0x01;
    let now = SystemTime::now();
    let ecdsa_alg = AlgorithmIdentifierOwned {
        oid: ObjectIdentifier::from_str(OID_ECDSA_WITH_SHA256)
            .map_err(|e| anyhow!("invalid ECDSA OID: {e}"))?,
        parameters: None,
    };
    let spki_der = secret.public_key().to_public_key_der()?;
    let spki = SubjectPublicKeyInfoOwned::from_der(spki_der.as_bytes())?;
    let tbs = TbsCertificate {
        version: Version::V3,
        serial_number: SerialNumber::new(&serial)?,
        signature: ecdsa_alg.clone(),
        issuer: subject.clone(),
        validity: Validity {
            not_before: Time::UtcTime(UtcTime::from_system_time(now)?),
            not_after: Time::UtcTime(UtcTime::from_system_time(now + Duration::from_secs(365 * 5 * 86400))?),
        },
        subject,
        subject_public_key_info: spki,
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: Some(vec![
            Extension {
                extn_id: rfc5280::ID_CE_EXT_KEY_USAGE,
                critical: true,
                extn_value: OctetString::new(ExtendedKeyUsage(vec![rfc5280::ID_KP_CODE_SIGNING]).to_der()?)?,
            },
            Extension {
                extn_id: rfc5280::ID_CE_KEY_USAGE,
                critical: true,
                extn_value: OctetString::new(KeyUsage(KeyUsages::DigitalSignature.into()).to_der()?)?,
            },
        ]),
    };
    let signing_key = p256::ecdsa::SigningKey::from_pkcs8_pem(key_pem)?;
    let sig: p256::ecdsa::Signature = signing_key.sign(&tbs.to_der()?);
    let sig_der = ecdsa_p1363_to_der(&sig.to_bytes())?;
    let cert = Certificate {
        tbs_certificate: tbs,
        signature_algorithm: ecdsa_alg,
        signature: BitString::from_bytes(&sig_der)?,
    };
    Ok(cert.to_der()?)
}

/// Ensures the device-local `storekitd` private local-testing P-256 certificate & key exist
/// under `<device>/data/tmp/x86sim-simhw/storekit/`. Explicitly NEVER modifies `TrustStore.sqlite3`.
pub fn ensure_storekit_identity(device: &Path) -> Result<StoreKitIdentity> {
    let dir = storekit_dir(device);
    let cert_der_path = dir.join("StoreKitTestCertificate.der");
    let cert_pem_path = dir.join("StoreKitTestCertificate.pem");
    let key_pem_path = dir.join("storekit-signing-key.pem");

    if cert_der_path.is_file() && key_pem_path.is_file() {
        let cert_der = fs::read(&cert_der_path).with_context(|| format!("read {}", cert_der_path.display()))?;
        let key_pem = fs::read_to_string(&key_pem_path).with_context(|| format!("read {}", key_pem_path.display()))?;
        let _ = Certificate::from_der(&cert_der).context("existing StoreKitTestCertificate.der invalid")?;
        let _ = p256::ecdsa::SigningKey::from_pkcs8_pem(&key_pem).context("existing storekit-signing-key.pem invalid")?;
        return Ok(StoreKitIdentity {
            cert_sha256: sha256_hex(&cert_der),
            cert_der,
            key_pem,
            cert_der_path,
            cert_pem_path,
            key_pem_path,
        });
    }

    let secret = p256::SecretKey::random(&mut OsRng);
    let key_pem = secret.to_pkcs8_pem(LineEnding::LF)?.to_string();
    let cert_der = self_signed_p256_cert(&secret, &key_pem, "x86Sim StoreKit Local Testing", "X86SIMSK")?;
    let cert_pem = x509_cert::der::pem::encode_string("CERTIFICATE", LineEnding::LF, &cert_der)
        .map_err(|e| anyhow!("encode PEM certificate: {e}"))?;
    write_atomic(&key_pem_path, key_pem.as_bytes(), true)?;
    write_atomic(&cert_der_path, &cert_der, false)?;
    write_atomic(&cert_pem_path, cert_pem.as_bytes(), false)?;

    Ok(StoreKitIdentity {
        cert_sha256: sha256_hex(&cert_der),
        cert_der,
        key_pem,
        cert_der_path,
        cert_pem_path,
        key_pem_path,
    })
}

fn price_to_milliunits(display_price: &str) -> i64 {
    let cleaned: String = display_price
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    cleaned
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * 1000.0).round() as i64)
        .unwrap_or(0)
}

fn period_to_ms(period: &str) -> u64 {
    const DAY: u64 = 86_400_000;
    match period {
        "P3D" => 3 * DAY,
        "P1W" => 7 * DAY,
        "P2W" => 14 * DAY,
        "P1M" => 30 * DAY,
        "P2M" => 60 * DAY,
        "P3M" => 90 * DAY,
        "P6M" => 180 * DAY,
        "P1Y" => 365 * DAY,
        _ => 30 * DAY,
    }
}

/// Signs a StoreKit 2 `JWSTransaction` compact JWS (`ES256`, `x5c` carrying the local testing cert).
pub fn sign_storekit_transaction(
    identity: &StoreKitIdentity,
    catalog: &StoreKitCatalog,
    product: &StoreKitProduct,
    transaction_id: &str,
    quantity: u32,
) -> Result<StoreKitTransactionRecord> {
    anyhow::ensure!(quantity >= 1, "quantity must be >= 1");
    let signing_key = p256::ecdsa::SigningKey::from_pkcs8_pem(&identity.key_pem)
        .context("load StoreKit P-256 signing key")?;
    let now = now_ms();
    let expires_date_ms = product
        .recurring_subscription_period
        .as_deref()
        .map(|p| now.saturating_add(period_to_ms(p)));

    let header = json!({
        "alg": "ES256",
        "typ": "JWT",
        "x5c": [b64std_encode(&identity.cert_der)],
    });
    let mut payload = json!({
        "transactionId": transaction_id,
        "originalTransactionId": transaction_id,
        "bundleId": catalog.bundle_id,
        "productId": product.product_id,
        "type": product.product_type,
        "purchaseDate": now,
        "originalPurchaseDate": now,
        "signedDate": now,
        "quantity": quantity,
        "environment": "Xcode",
        "storefront": catalog.storefront,
        "storefrontId": "143441",
        "currency": catalog.currency,
        "price": price_to_milliunits(&product.display_price),
        "inAppOwnershipType": "PURCHASED",
    });
    if let Some(map) = payload.as_object_mut() {
        if let Some(gid) = &product.subscription_group_id {
            map.insert("subscriptionGroupIdentifier".into(), json!(gid));
        }
        if let Some(exp) = expires_date_ms {
            map.insert("expiresDate".into(), json!(exp));
        }
    }

    let head_b64 = b64url_encode(header.to_string().as_bytes());
    let body_b64 = b64url_encode(payload.to_string().as_bytes());
    let signing_input = format!("{head_b64}.{body_b64}");
    let sig: p256::ecdsa::Signature = signing_key.sign(signing_input.as_bytes());
    let jws = format!("{signing_input}.{}", b64url_encode(&sig.to_bytes()));

    Ok(StoreKitTransactionRecord {
        transaction_id: transaction_id.to_string(),
        original_transaction_id: transaction_id.to_string(),
        bundle_id: catalog.bundle_id.clone(),
        product_id: product.product_id.clone(),
        product_type: product.product_type.clone(),
        quantity,
        purchase_date_ms: now,
        expires_date_ms,
        jws,
    })
}

/// Cryptographically verifies a StoreKit 2 ES256 JWS against its embedded `x5c[0]` certificate
/// (and pins it to `expected_cert_der` when supplied).
pub fn verify_storekit_jws(jws: &str, expected_cert_der: Option<&[u8]>) -> Result<StoreKitVerifiedJws> {
    let parts: Vec<&str> = jws.split('.').collect();
    anyhow::ensure!(parts.len() == 3, "JWS must have 3 dot-separated parts, got {}", parts.len());
    let header_bytes = b64url_decode(parts[0]).context("decode JWS header")?;
    let payload_bytes = b64url_decode(parts[1]).context("decode JWS payload")?;
    let sig_bytes = b64url_decode(parts[2]).context("decode JWS signature")?;
    anyhow::ensure!(sig_bytes.len() == 64, "ES256 JWS signature must be 64 bytes, got {}", sig_bytes.len());

    let header: Value = serde_json::from_slice(&header_bytes).context("parse JWS header JSON")?;
    let alg = header.get("alg").and_then(Value::as_str).unwrap_or("");
    anyhow::ensure!(alg == "ES256", "unsupported JWS alg {alg:?} (expected ES256)");

    let x5c0 = header
        .get("x5c")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .context("JWS header missing x5c[0] certificate")?;
    let cert_der = b64std_decode(x5c0).context("decode x5c[0] certificate")?;
    let cert_sha256 = sha256_hex(&cert_der);
    if let Some(expected) = expected_cert_der {
        anyhow::ensure!(
            cert_der == expected,
            "JWS x5c certificate does not match pinned StoreKitTestCertificate.der"
        );
    }

    let cert = Certificate::from_der(&cert_der).context("parse x5c[0] X.509 certificate")?;
    let spki_der = cert.tbs_certificate.subject_public_key_info.to_der()?;
    let pub_key = p256::PublicKey::from_public_key_der(&spki_der)
        .map_err(|e| anyhow!("extract P-256 public key from x5c[0]: {e}"))?;
    let vk = p256::ecdsa::VerifyingKey::from(pub_key);
    let sig = p256::ecdsa::Signature::from_slice(&sig_bytes)
        .map_err(|e| anyhow!("parse ES256 signature: {e}"))?;
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    vk.verify(signing_input.as_bytes(), &sig)
        .map_err(|_| anyhow!("ES256 JWS signature verification failed"))?;

    let payload: Value = serde_json::from_slice(&payload_bytes).context("parse JWS payload JSON")?;
    Ok(StoreKitVerifiedJws {
        alg: alg.to_string(),
        cert_sha256,
        payload,
    })
}

pub fn configure_storekit(device: &Path, storekit_path: &Path, bundle_id: &str) -> Result<StoreKitLocalState> {
    let catalog = parse_storekit_file(storekit_path, bundle_id)?;
    let identity = ensure_storekit_identity(device)?;
    let state = StoreKitLocalState {
        hook_target: "storekitd_local_testing_certificate".to_string(),
        trust_store_modified: false,
        cert_file: "StoreKitTestCertificate.der".to_string(),
        cert_sha256: identity.cert_sha256,
        catalog,
        transactions: Vec::new(),
    };
    write_json_atomic(&storekit_dir(device).join("storekit-local.json"), &state, false)?;
    sync_simhw_marker(device)?;
    Ok(state)
}

pub fn get_storekit_state(device: &Path) -> Result<Option<StoreKitLocalState>> {
    read_json_opt(&storekit_dir(device).join("storekit-local.json"))
}

pub fn issue_storekit_transaction(
    device: &Path,
    product_id: &str,
    quantity: u32,
) -> Result<StoreKitTransactionRecord> {
    let path = storekit_dir(device).join("storekit-local.json");
    let mut state: StoreKitLocalState = read_json_opt(&path)?
        .context("StoreKit catalog not loaded (run `x86sim simhw storekit load` first)")?;
    let product = state
        .catalog
        .products
        .iter()
        .find(|p| p.product_id == product_id)
        .cloned()
        .ok_or_else(|| anyhow!("product {product_id:?} not found in loaded .storekit catalog"))?;
    let identity = ensure_storekit_identity(device)?;
    let tx_id = format!("{}", 2000000000u64 + (state.transactions.len() as u64) + 1);
    let rec = sign_storekit_transaction(&identity, &state.catalog, &product, &tx_id, quantity)?;
    state.transactions.push(rec.clone());
    write_json_atomic(&path, &state, false)?;
    Ok(rec)
}

// ============================================================================
// 4. simapns — Local HTTP/2 APNs + PushKit VoIP Queue
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApnsPushType {
    Alert,
    Background,
    Voip,
    LiveActivity,
    Complication,
}

impl FromStr for ApnsPushType {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "alert" => Ok(Self::Alert),
            "background" | "silent" => Ok(Self::Background),
            "voip" | "pushkit" => Ok(Self::Voip),
            "liveactivity" | "live-activity" => Ok(Self::LiveActivity),
            "complication" => Ok(Self::Complication),
            other => bail!("unsupported apns push_type {other:?} (expected alert|background|voip|liveactivity|complication)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApnsPush {
    pub id: String,
    pub bundle_id: String,
    pub topic: String,
    pub push_type: ApnsPushType,
    pub priority: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration: Option<u64>,
    pub aps: Value,
    #[serde(default)]
    pub custom: Map<String, Value>,
    pub queued_at_ms: u64,
}

impl ApnsPush {
    pub fn new(
        bundle_id: &str,
        push_type: ApnsPushType,
        title: Option<&str>,
        body: Option<&str>,
        badge: Option<u32>,
        sound: Option<&str>,
        custom: Map<String, Value>,
    ) -> Result<Self> {
        anyhow::ensure!(!bundle_id.trim().is_empty(), "bundle_id must not be empty");
        let topic = match push_type {
            ApnsPushType::Voip if !bundle_id.ends_with(".voip") => format!("{bundle_id}.voip"),
            ApnsPushType::LiveActivity if !bundle_id.ends_with(".push-type.liveactivity") => {
                format!("{bundle_id}.push-type.liveactivity")
            }
            _ => bundle_id.to_string(),
        };
        let priority = match push_type {
            ApnsPushType::Background => 5,
            _ => 10,
        };
        let mut aps = Map::new();
        if title.is_some() || body.is_some() {
            let mut alert = Map::new();
            if let Some(t) = title {
                alert.insert("title".into(), json!(t));
            }
            if let Some(b) = body {
                alert.insert("body".into(), json!(b));
            }
            aps.insert("alert".into(), Value::Object(alert));
        }
        if let Some(n) = badge {
            aps.insert("badge".into(), json!(n));
        }
        if let Some(s) = sound {
            aps.insert("sound".into(), json!(s));
        }
        if push_type == ApnsPushType::Background {
            aps.insert("content-available".into(), json!(1));
        }
        let mut rand_id = [0u8; 8];
        OsRng.fill_bytes(&mut rand_id);
        Ok(Self {
            id: crate::hex(&rand_id),
            bundle_id: bundle_id.to_string(),
            topic,
            push_type,
            priority,
            collapse_id: None,
            expiration: None,
            aps: Value::Object(aps),
            custom,
            queued_at_ms: now_ms(),
        })
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(!self.bundle_id.trim().is_empty(), "APNs bundle_id must not be empty");
        anyhow::ensure!(!self.topic.trim().is_empty(), "APNs topic must not be empty");
        anyhow::ensure!(
            matches!(self.priority, 1 | 5 | 10),
            "APNs priority must be 1, 5, or 10 (got {})",
            self.priority
        );
        anyhow::ensure!(self.aps.is_object(), "APNs `aps` field must be a JSON object");
        Ok(())
    }
}

pub fn enqueue_apns(device: &Path, push: ApnsPush) -> Result<ApnsPush> {
    push.validate()?;
    let dir = simhw_dir(device);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join("apns-queue.jsonl");
    let mut line = serde_json::to_string(&push).context("serialize APNs push")?;
    line.push('\n');
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    f.write_all(line.as_bytes()).with_context(|| format!("append {}", path.display()))?;
    sync_simhw_marker(device)?;
    Ok(push)
}

pub fn list_apns_queue(device: &Path) -> Result<Vec<ApnsPush>> {
    let path = simhw_dir(device).join("apns-queue.jsonl");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: ApnsPush = serde_json::from_str(trimmed)
            .with_context(|| format!("parse apns-queue.jsonl line {}", idx + 1))?;
        out.push(item);
    }
    Ok(out)
}

pub fn clear_apns_queue(device: &Path) -> Result<()> {
    remove_if_exists(&simhw_dir(device).join("apns-queue.jsonl"))?;
    sync_simhw_marker(device)?;
    Ok(())
}

// ============================================================================
// 5. simauth — Biometrics++, WebAuthn Passkeys, & Offline Root Cert Staging
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BiometryKind {
    FaceId,
    TouchId,
    OpticId,
    None,
}

impl FromStr for BiometryKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "faceid" | "face" => Ok(Self::FaceId),
            "touchid" | "touch" => Ok(Self::TouchId),
            "opticid" | "optic" => Ok(Self::OpticId),
            "none" | "off" => Ok(Self::None),
            other => bail!("unsupported biometry {other:?} (expected faceid|touchid|opticid|none)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BiometryPolicy {
    Match,
    NonMatch,
    Lockout,
    Cancel,
    NotEnrolled,
}

impl FromStr for BiometryPolicy {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "match" | "allow" | "success" => Ok(Self::Match),
            "nonmatch" | "fail" | "deny" => Ok(Self::NonMatch),
            "lockout" => Ok(Self::Lockout),
            "cancel" => Ok(Self::Cancel),
            "notenrolled" | "unenrolled" => Ok(Self::NotEnrolled),
            other => bail!("unsupported biometry policy {other:?} (expected match|nonmatch|lockout|cancel|notenrolled)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyCredential {
    pub rp_id: String,
    pub user_id: String,
    pub user_name: String,
    pub credential_id: String,
    pub public_key_spki_b64: String,
    pub private_key_pem: String,
    pub sign_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyAssertion {
    pub credential_id: String,
    pub client_data_json_b64: String,
    pub authenticator_data_b64: String,
    pub signature_der_b64: String,
    pub sign_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedRootCert {
    pub label: String,
    pub sha256: String,
    pub staged_file: String,
    pub requires_trustd_reload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthConfig {
    pub biometry: BiometryKind,
    pub enrolled: bool,
    pub policy: BiometryPolicy,
    #[serde(default)]
    pub passkeys: Vec<PasskeyCredential>,
    #[serde(default)]
    pub staged_root_certs: Vec<StagedRootCert>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            biometry: BiometryKind::FaceId,
            enrolled: true,
            policy: BiometryPolicy::Match,
            passkeys: Vec::new(),
            staged_root_certs: Vec::new(),
        }
    }
}

impl AuthConfig {
    /// Returns a clone with all passkey `private_key_pem` material replaced with `"[REDACTED]"`
    /// so CLI JSON output never leaks private signing keys to stdout/logs.
    pub fn redacted(&self) -> Self {
        let mut out = self.clone();
        for p in &mut out.passkeys {
            p.private_key_pem = "[REDACTED]".to_string();
        }
        out
    }
}

pub fn get_auth_config(device: &Path) -> Result<AuthConfig> {
    Ok(read_json_opt(&simhw_dir(device).join("auth.json"))?.unwrap_or_default())
}

pub fn set_auth_policy(
    device: &Path,
    biometry: BiometryKind,
    enrolled: bool,
    policy: BiometryPolicy,
) -> Result<AuthConfig> {
    let mut cfg = get_auth_config(device)?;
    cfg.biometry = biometry;
    cfg.enrolled = enrolled;
    cfg.policy = if enrolled { policy } else { BiometryPolicy::NotEnrolled };
    write_json_atomic(&simhw_dir(device).join("auth.json"), &cfg, true)?;
    sync_simhw_marker(device)?;
    Ok(cfg)
}

pub fn add_passkey(
    device: &Path,
    rp_id: &str,
    user_id: &str,
    user_name: &str,
) -> Result<PasskeyCredential> {
    anyhow::ensure!(!rp_id.trim().is_empty(), "rp_id must not be empty");
    anyhow::ensure!(!user_id.trim().is_empty(), "user_id must not be empty");
    anyhow::ensure!(!user_name.trim().is_empty(), "user_name must not be empty");
    let secret = p256::SecretKey::random(&mut OsRng);
    let private_key_pem = secret.to_pkcs8_pem(LineEnding::LF)?.to_string();
    let spki_der = secret.public_key().to_public_key_der()?;
    let mut raw_id = [0u8; 32];
    OsRng.fill_bytes(&mut raw_id);
    let cred = PasskeyCredential {
        rp_id: rp_id.to_string(),
        user_id: user_id.to_string(),
        user_name: user_name.to_string(),
        credential_id: b64url_encode(&raw_id),
        public_key_spki_b64: b64std_encode(spki_der.as_bytes()),
        private_key_pem,
        sign_count: 0,
    };
    let mut cfg = get_auth_config(device)?;
    cfg.passkeys.retain(|p| !(p.rp_id == cred.rp_id && p.user_id == cred.user_id));
    cfg.passkeys.push(cred.clone());
    write_json_atomic(&simhw_dir(device).join("auth.json"), &cfg, true)?;
    sync_simhw_marker(device)?;
    Ok(cred)
}

/// Produces a real WebAuthn P-256 assertion (`clientDataJSON`, `authenticatorData`, ASN.1 DER
/// ECDSA signature over `authenticatorData || SHA-256(clientDataJSON)`).
pub fn sign_passkey_assertion(
    cred: &mut PasskeyCredential,
    challenge: &[u8],
    origin: &str,
) -> Result<PasskeyAssertion> {
    anyhow::ensure!(!challenge.is_empty(), "WebAuthn challenge must not be empty");
    anyhow::ensure!(!origin.trim().is_empty(), "WebAuthn origin must not be empty");
    let signing_key = p256::ecdsa::SigningKey::from_pkcs8_pem(&cred.private_key_pem)
        .context("parse passkey P-256 private key")?;
    cred.sign_count = cred.sign_count.saturating_add(1);

    let client_data_json = json!({
        "type": "webauthn.get",
        "challenge": b64url_encode(challenge),
        "origin": origin,
        "crossOrigin": false,
    })
    .to_string();
    let client_data_hash = Sha256::digest(client_data_json.as_bytes());

    let mut auth_data = Vec::with_capacity(37);
    auth_data.extend_from_slice(&Sha256::digest(cred.rp_id.as_bytes()));
    auth_data.push(0x05); // UP (0x01) | UV (0x04)
    auth_data.extend_from_slice(&cred.sign_count.to_be_bytes());

    let mut msg = Vec::with_capacity(auth_data.len() + client_data_hash.len());
    msg.extend_from_slice(&auth_data);
    msg.extend_from_slice(&client_data_hash);

    let sig: p256::ecdsa::Signature = signing_key.sign(&msg);
    let sig_der = ecdsa_p1363_to_der(&sig.to_bytes())?;
    Ok(PasskeyAssertion {
        credential_id: cred.credential_id.clone(),
        client_data_json_b64: b64url_encode(client_data_json.as_bytes()),
        authenticator_data_b64: b64url_encode(&auth_data),
        signature_der_b64: b64url_encode(&sig_der),
        sign_count: cred.sign_count,
    })
}

/// Verifies a WebAuthn Passkey assertion against the credential's stored P-256 SPKI public key.
pub fn verify_passkey_assertion(
    cred: &PasskeyCredential,
    assertion: &PasskeyAssertion,
) -> Result<()> {
    let spki_der = b64std_decode(&cred.public_key_spki_b64)?;
    let pub_key = p256::PublicKey::from_public_key_der(&spki_der)
        .map_err(|e| anyhow!("decode passkey SPKI: {e}"))?;
    let vk = p256::ecdsa::VerifyingKey::from(pub_key);
    let client_data = b64url_decode(&assertion.client_data_json_b64)?;
    let auth_data = b64url_decode(&assertion.authenticator_data_b64)?;
    let sig_der = b64url_decode(&assertion.signature_der_b64)?;
    let raw_sig = ecdsa_der_to_p1363(&sig_der)?;
    let sig = p256::ecdsa::Signature::from_slice(&raw_sig)
        .map_err(|e| anyhow!("parse passkey ECDSA signature: {e}"))?;

    let mut msg = Vec::with_capacity(auth_data.len() + 32);
    msg.extend_from_slice(&auth_data);
    msg.extend_from_slice(&Sha256::digest(&client_data));
    vk.verify(&msg, &sig)
        .map_err(|_| anyhow!("passkey WebAuthn signature verification failed"))
}

/// Validates a PEM or DER X.509 certificate and stages it under `<simhw>/auth-certs/` for
/// offline/restart `trustd` ingestion (never hot-editing a live `TrustStore.sqlite3`).
pub fn stage_root_cert(device: &Path, raw_cert: &[u8], label: &str) -> Result<StagedRootCert> {
    anyhow::ensure!(!raw_cert.is_empty(), "certificate input is empty");
    let der = if raw_cert.starts_with(b"-----BEGIN ") {
        let (pem_label, bytes) = x509_cert::der::pem::decode_vec(raw_cert)
            .map_err(|e| anyhow!("invalid PEM certificate: {e}"))?;
        anyhow::ensure!(
            pem_label == "CERTIFICATE" || pem_label == "X509 CERTIFICATE",
            "expected CERTIFICATE PEM block, got {pem_label:?}"
        );
        bytes
    } else {
        raw_cert.to_vec()
    };
    let _parsed = Certificate::from_der(&der).context("invalid X.509 DER certificate")?;
    let fp = sha256_hex(&der);
    let file_name = format!("{}.der", &fp[..16]);
    let certs_dir = simhw_dir(device).join("auth-certs");
    write_atomic(&certs_dir.join(&file_name), &der, false)?;

    let staged = StagedRootCert {
        label: if label.trim().is_empty() { fp[..16].to_string() } else { label.trim().to_string() },
        sha256: fp.clone(),
        staged_file: format!("auth-certs/{file_name}"),
        requires_trustd_reload: true,
    };
    let mut cfg = get_auth_config(device)?;
    cfg.staged_root_certs.retain(|c| c.sha256 != fp);
    cfg.staged_root_certs.push(staged.clone());
    write_json_atomic(&simhw_dir(device).join("auth.json"), &cfg, true)?;
    sync_simhw_marker(device)?;
    Ok(staged)
}

// ============================================================================
// 6. simmotion — 100 Hz IMU & GPX 1.1 Route Playback
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MotionMode {
    Imu,
    Gpx,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ImuSample {
    pub t_s: f64,
    /// Accelerometer in G (`[x, y, z]`, resting portrait is `[0.0, -1.0, 0.0]`).
    pub accel: [f64; 3],
    /// Gyroscope in rad/s (`[x, y, z]`).
    pub gyro: [f64; 3],
    /// Magnetometer in microtesla (`[x, y, z]`).
    pub mag: [f64; 3],
    /// Attitude quaternion (`[x, y, z, w]`).
    pub attitude_quat: [f64; 4],
}

impl Default for ImuSample {
    fn default() -> Self {
        Self {
            t_s: 0.0,
            accel: [0.0, -1.0, 0.0],
            gyro: [0.0, 0.0, 0.0],
            mag: [0.0, 25.0, -40.0],
            attitude_quat: [0.0, 0.0, 0.0, 1.0],
        }
    }
}

impl ImuSample {
    pub fn validate(&self) -> Result<()> {
        let all = [
            self.t_s,
            self.accel[0],
            self.accel[1],
            self.accel[2],
            self.gyro[0],
            self.gyro[1],
            self.gyro[2],
            self.mag[0],
            self.mag[1],
            self.mag[2],
            self.attitude_quat[0],
            self.attitude_quat[1],
            self.attitude_quat[2],
            self.attitude_quat[3],
        ];
        anyhow::ensure!(all.iter().all(|v| v.is_finite()), "IMU sample contains NaN or infinite values");
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GpxWaypoint {
    pub lat: f64,
    pub lon: f64,
    pub ele: f64,
    pub t_s: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GpxSample {
    pub t_s: f64,
    pub lat: f64,
    pub lon: f64,
    pub ele: f64,
    pub speed_mps: f64,
    pub bearing_deg: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MotionConfig {
    pub enabled: bool,
    pub rate_hz: u32,
    pub mode: MotionMode,
    pub imu: ImuSample,
    pub loop_route: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_file: Option<String>,
    pub waypoint_count: usize,
}

/// Converts a civil date `(y, m, d)` into days since Unix epoch (`1970-01-01`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + (doe as i64) - 719468
}

/// Parses an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS(.fff)Z`) into epoch seconds.
fn parse_iso8601_utc(s: &str) -> Option<f64> {
    let t = s.trim().strip_suffix('Z').unwrap_or(s.trim());
    let (date, time) = t.split_once('T')?;
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut tp = time.split(':');
    let hh: f64 = tp.next()?.parse().ok()?;
    let mm: f64 = tp.next()?.parse().ok()?;
    let ss: f64 = tp.next()?.parse().ok()?;
    let days = days_from_civil(y, m, d) as f64;
    Some(days * 86400.0 + hh * 3600.0 + mm * 60.0 + ss)
}

/// Great-circle Haversine distance in meters between two WGS-84 coordinates.
pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const R: f64 = 6_371_000.0;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon / 2.0).sin().powi(2);
    2.0 * R * a.clamp(0.0, 1.0).sqrt().asin()
}

/// Initial forward bearing in degrees (`0.0..360.0`) from `(lat1, lon1)` to `(lat2, lon2)`.
pub fn bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dlam = (lon2 - lon1).to_radians();
    let y = dlam.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * dlam.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Parses a GPX 1.1 document (`<trkpt>`, `<rtept>`, or `<wpt>`) into time-ordered waypoints.
pub fn parse_gpx(xml: &[u8]) -> Result<Vec<GpxWaypoint>> {
    let root = crate::dev::xmltree::parse(xml).map_err(|e| anyhow!("invalid GPX XML: {e:?}"))?;
    let mut nodes = root.iter_tag("trkpt");
    if nodes.is_empty() {
        nodes = root.iter_tag("rtept");
    }
    if nodes.is_empty() {
        nodes = root.iter_tag("wpt");
    }
    anyhow::ensure!(!nodes.is_empty(), "GPX document contains no <trkpt>, <rtept>, or <wpt> elements");

    let mut raw: Vec<(f64, f64, f64, Option<f64>)> = Vec::with_capacity(nodes.len());
    for pt in nodes {
        let lat: f64 = pt
            .get("lat")
            .context("GPX waypoint missing lat attribute")?
            .parse()
            .context("invalid GPX lat")?;
        let lon: f64 = pt
            .get("lon")
            .context("GPX waypoint missing lon attribute")?
            .parse()
            .context("invalid GPX lon")?;
        anyhow::ensure!(lat.is_finite() && (-90.0..=90.0).contains(&lat), "GPX lat {lat} out of range");
        anyhow::ensure!(lon.is_finite() && (-180.0..=180.0).contains(&lon), "GPX lon {lon} out of range");
        let ele = pt
            .find("ele")
            .and_then(|e| e.text.as_deref())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let ts = pt
            .find("time")
            .and_then(|e| e.text.as_deref())
            .and_then(parse_iso8601_utc);
        raw.push((lat, lon, ele, ts));
    }

    let base_t = raw.iter().filter_map(|r| r.3).next();
    let mut out = Vec::with_capacity(raw.len());
    for (idx, (lat, lon, ele, ts)) in raw.into_iter().enumerate() {
        let t_s = match (base_t, ts) {
            (Some(t0), Some(t)) => (t - t0).max(0.0),
            _ if idx == 0 => 0.0,
            _ => {
                let prev = out[idx - 1];
                let dist = haversine_m(prev.lat, prev.lon, lat, lon);
                prev.t_s + (dist / 5.0).max(1.0)
            }
        };
        if let Some(prev) = out.last() {
            anyhow::ensure!(t_s >= prev.t_s, "GPX waypoint timestamps must be non-decreasing");
        }
        out.push(GpxWaypoint { lat, lon, ele, t_s });
    }
    Ok(out)
}

/// Evaluates an interpolated GPX position, speed, and bearing at time `t_s`.
pub fn sample_gpx_at(waypoints: &[GpxWaypoint], t_s: f64, loop_route: bool) -> Result<GpxSample> {
    anyhow::ensure!(!waypoints.is_empty(), "GPX route is empty");
    anyhow::ensure!(t_s.is_finite() && t_s >= 0.0, "sample time t_s must be finite and >= 0");
    if waypoints.len() == 1 {
        let w = waypoints[0];
        return Ok(GpxSample { t_s, lat: w.lat, lon: w.lon, ele: w.ele, speed_mps: 0.0, bearing_deg: 0.0 });
    }
    let total = waypoints.last().unwrap().t_s;
    let q = if total <= 0.0 {
        0.0
    } else if loop_route {
        t_s % total
    } else {
        t_s.min(total)
    };
    let mut idx = 0usize;
    while idx + 1 < waypoints.len() && waypoints[idx + 1].t_s < q {
        idx += 1;
    }
    let a = waypoints[idx];
    let b = waypoints[(idx + 1).min(waypoints.len() - 1)];
    let dt = b.t_s - a.t_s;
    let frac = if dt > 0.0 { ((q - a.t_s) / dt).clamp(0.0, 1.0) } else { 0.0 };
    let dist = haversine_m(a.lat, a.lon, b.lat, b.lon);
    let speed = if dt > 0.0 { dist / dt } else { 0.0 };
    Ok(GpxSample {
        t_s,
        lat: a.lat + (b.lat - a.lat) * frac,
        lon: a.lon + (b.lon - a.lon) * frac,
        ele: a.ele + (b.ele - a.ele) * frac,
        speed_mps: speed,
        bearing_deg: bearing_deg(a.lat, a.lon, b.lat, b.lon),
    })
}

/// Samples a GPX route at 100 Hz (10 ms step) up to `max_samples` points.
pub fn sample_gpx_100hz(waypoints: &[GpxWaypoint], max_samples: usize) -> Result<Vec<GpxSample>> {
    anyhow::ensure!(!waypoints.is_empty(), "GPX route is empty");
    let total = waypoints.last().unwrap().t_s;
    let count = (((total * 100.0).floor() as usize) + 1).min(max_samples.max(1));
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        samples.push(sample_gpx_at(waypoints, (i as f64) * 0.01, false)?);
    }
    Ok(samples)
}

pub fn set_motion_imu(device: &Path, imu: ImuSample, rate_hz: u32) -> Result<MotionConfig> {
    imu.validate()?;
    anyhow::ensure!((1..=1000).contains(&rate_hz), "motion rate_hz {} out of range 1..=1000", rate_hz);
    let cfg = MotionConfig {
        enabled: true,
        rate_hz,
        mode: MotionMode::Imu,
        imu,
        loop_route: false,
        route_file: None,
        waypoint_count: 0,
    };
    write_json_atomic(&simhw_dir(device).join("motion.json"), &cfg, false)?;
    sync_simhw_marker(device)?;
    Ok(cfg)
}

pub fn load_gpx_route(device: &Path, gpx_path: &Path, loop_route: bool) -> Result<MotionConfig> {
    let xml = fs::read(gpx_path).with_context(|| format!("read {}", gpx_path.display()))?;
    let waypoints = parse_gpx(&xml)?;
    let root = simhw_dir(device);
    write_json_atomic(&root.join("motion-track.json"), &waypoints, false)?;
    let cfg = MotionConfig {
        enabled: true,
        rate_hz: 100,
        mode: MotionMode::Gpx,
        imu: ImuSample::default(),
        loop_route,
        route_file: Some("motion-track.json".to_string()),
        waypoint_count: waypoints.len(),
    };
    write_json_atomic(&root.join("motion.json"), &cfg, false)?;
    sync_simhw_marker(device)?;
    Ok(cfg)
}

pub fn get_motion_config(device: &Path) -> Result<Option<MotionConfig>> {
    read_json_opt(&simhw_dir(device).join("motion.json"))
}

pub fn clear_motion(device: &Path) -> Result<()> {
    let root = simhw_dir(device);
    remove_if_exists(&root.join("motion.json"))?;
    remove_if_exists(&root.join("motion-track.json"))?;
    sync_simhw_marker(device)?;
    Ok(())
}

// ============================================================================
// 7. simnet — HAR 1.2 Replay & Chaos Proxy Controller
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChaosRule {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_bps: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChaosConfig {
    pub enabled: bool,
    pub rules: Vec<ChaosRule>,
}

impl ChaosConfig {
    pub fn validate(&self) -> Result<()> {
        const VALID_FAILS: &[&str] = &["offline", "timeout", "dns", "refused", "reset"];
        for r in &self.rules {
            if let Some(rate) = r.drop_rate {
                anyhow::ensure!(
                    rate.is_finite() && (0.0..=1.0).contains(&rate),
                    "chaos drop_rate {rate} must be finite in 0.0..=1.0"
                );
            }
            if let Some(fail) = &r.fail {
                anyhow::ensure!(
                    VALID_FAILS.contains(&fail.as_str()),
                    "invalid chaos fail mode {fail:?} (expected offline|timeout|dns|refused|reset)"
                );
            }
            if let Some(st) = r.status {
                anyhow::ensure!((100..=599).contains(&st), "invalid HTTP status {st}");
            }
        }
        Ok(())
    }
}

pub fn set_chaos(device: &Path, cfg: ChaosConfig) -> Result<ChaosConfig> {
    cfg.validate()?;
    write_json_atomic(&simnet_dir(device).join("chaos.json"), &cfg, false)?;
    sync_simhw_marker(device)?;
    Ok(cfg)
}

pub fn get_chaos(device: &Path) -> Result<Option<ChaosConfig>> {
    read_json_opt(&simnet_dir(device).join("chaos.json"))
}

pub fn clear_chaos(device: &Path) -> Result<()> {
    remove_if_exists(&simnet_dir(device).join("chaos.json"))?;
    sync_simhw_marker(device)?;
    Ok(())
}

/// Validates a HAR 1.2 JSON payload and writes `<device>/data/x86sim-net/har.json` for `libsimnet.dylib`.
/// Returns the number of validated HTTP replay entries.
pub fn load_har_replay_str(device: &Path, raw: &str) -> Result<usize> {
    let val: Value = serde_json::from_str(raw).context("parse HAR 1.2 JSON")?;
    let entries = val
        .get("log")
        .and_then(|l| l.get("entries"))
        .and_then(Value::as_array)
        .context("HAR 1.2 archive must contain `log.entries` array")?;
    anyhow::ensure!(!entries.is_empty(), "HAR 1.2 archive has zero entries");
    for (idx, e) in entries.iter().enumerate() {
        let req_url = e
            .get("request")
            .and_then(|r| r.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        anyhow::ensure!(!req_url.is_empty(), "HAR entry {idx} missing request.url");
        let status = e.get("response").and_then(|r| r.get("status")).and_then(Value::as_u64);
        anyhow::ensure!(status.is_some(), "HAR entry {idx} missing response.status");
    }
    write_json_atomic(&simnet_dir(device).join("har.json"), &val, false)?;
    sync_simhw_marker(device)?;
    Ok(entries.len())
}

pub fn load_har_replay_file(device: &Path, har_path: &Path) -> Result<usize> {
    let raw = fs::read_to_string(har_path).with_context(|| format!("read {}", har_path.display()))?;
    load_har_replay_str(device, &raw)
}

pub fn clear_har_replay(device: &Path) -> Result<()> {
    remove_if_exists(&simnet_dir(device).join("har.json"))?;
    sync_simhw_marker(device)?;
    Ok(())
}

/// Keeps `<device>/simhw.json` synchronized with active virtual hardware configuration so
/// `simstubd` / boot (Seam C) knows whether to keep `SIMHW_REQUIRED_MACH_SERVICES` live.
pub fn sync_simhw_marker(device: &Path) -> Result<()> {
    let active = simhw_dir(device).join("cam.json").is_file()
        || simhw_dir(device).join("ble.json").is_file()
        || storekit_dir(device).join("storekit-local.json").is_file()
        || !list_apns_queue(device)?.is_empty()
        || simhw_dir(device).join("auth.json").is_file()
        || simhw_dir(device).join("motion.json").is_file()
        || simnet_dir(device).join("har.json").is_file()
        || get_chaos(device)?.is_some_and(|c| c.enabled && !c.rules.is_empty());
    let marker = simhw_marker_path(device);
    if active {
        write_json_atomic(
            &marker,
            &json!({
                "enabled": true,
                "simhw_dir": "data/tmp/x86sim-simhw",
                "required_mach_services": SIMHW_REQUIRED_MACH_SERVICES,
            }),
            false,
        )?;
    } else {
        remove_if_exists(&marker)?;
    }
    Ok(())
}

// ============================================================================
// Aggregate Device Status
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimHwStatus {
    pub simhw_dir: PathBuf,
    pub required_mach_services: Vec<String>,
    pub camera: Option<CamConfig>,
    pub ble: Option<BleProfile>,
    pub storekit: Option<StoreKitLocalState>,
    pub apns_queued: usize,
    pub auth: AuthConfig,
    pub motion: Option<MotionConfig>,
    pub net_chaos: Option<ChaosConfig>,
    pub net_har_loaded: bool,
}

impl SimHwStatus {
    /// Returns a clone with all private key material redacted for safe CLI/JSON output.
    pub fn redacted(&self) -> Self {
        let mut out = self.clone();
        out.auth = self.auth.redacted();
        out
    }
}

pub fn status(device: &Path) -> Result<SimHwStatus> {
    Ok(SimHwStatus {
        simhw_dir: simhw_dir(device),
        required_mach_services: SIMHW_REQUIRED_MACH_SERVICES.iter().map(|s| (*s).to_string()).collect(),
        camera: get_camera(device)?,
        ble: get_ble_profile(device)?,
        storekit: get_storekit_state(device)?,
        apns_queued: list_apns_queue(device)?.len(),
        auth: get_auth_config(device)?,
        motion: get_motion_config(device)?,
        net_chaos: get_chaos(device)?,
        net_har_loaded: simnet_dir(device).join("har.json").is_file(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_device(label: &str) -> PathBuf {
        let mut r = [0u8; 6];
        OsRng.fill_bytes(&mut r);
        let dir = std::env::temp_dir().join(format!("x86sim-simhw-test-{label}-{}", crate::hex(&r)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn seam_c_required_mach_services_are_declared_and_unique() {
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.storekitd"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.bluetoothd"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.apsd"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.locationd"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.usernotificationsd"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.CoreAuthentication.daemon"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.LocalAuthenticationUIService"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.cameracaptured"));
        assert!(SIMHW_REQUIRED_MACH_SERVICES.contains(&"com.apple.cmio.registerassistantservice"));
        let mut uniq: Vec<&str> = SIMHW_REQUIRED_MACH_SERVICES.to_vec();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), SIMHW_REQUIRED_MACH_SERVICES.len());
    }

    #[test]
    fn simhw_marker_syncs_and_cli_redacts_private_keys() {
        let dev = temp_device("marker-redact");
        assert!(!simhw_marker_path(&dev).exists());

        set_camera(&dev, CamConfig::default()).unwrap();
        assert!(simhw_marker_path(&dev).is_file());
        let marker_val: Value = serde_json::from_slice(&fs::read(simhw_marker_path(&dev)).unwrap()).unwrap();
        assert_eq!(marker_val["enabled"], true);
        clear_camera(&dev).unwrap();
        assert!(!simhw_marker_path(&dev).exists());

        let cred = add_passkey(&dev, "example.com", "u1", "alice").unwrap();
        assert!(simhw_marker_path(&dev).is_file());
        assert!(cred.private_key_pem.contains("BEGIN PRIVATE KEY"));

        let st_json = serde_json::to_string_pretty(&status(&dev).unwrap().redacted()).unwrap();
        assert!(!st_json.contains("BEGIN PRIVATE KEY"), "private_key_pem leaked into status JSON");
        assert!(st_json.contains("\"[REDACTED]\""));

        let auth_json = serde_json::to_string_pretty(&get_auth_config(&dev).unwrap().redacted()).unwrap();
        assert!(!auth_json.contains("BEGIN PRIVATE KEY"), "private_key_pem leaked into auth JSON");
        assert!(auth_json.contains("\"[REDACTED]\""));

        let _ = fs::remove_dir_all(&dev);
    }

    #[test]
    fn storekit_parse_sign_verify_and_never_touches_trust_store() {
        let dev = temp_device("storekit");
        let sk_json = r#"{
            "products": [
                {
                    "productID": "com.example.coins.100",
                    "type": "Consumable",
                    "displayPrice": "1.99",
                    "referenceName": "100 Coins",
                    "localizations": [{"displayName": "100 Gold Coins", "description": "Pack of 100"}]
                }
            ],
            "subscriptionGroups": [
                {
                    "id": "group_pro",
                    "name": "Pro",
                    "subscriptions": [
                        {
                            "productID": "com.example.pro.monthly",
                            "type": "AutoRenewable",
                            "displayPrice": "9.99",
                            "recurringSubscriptionPeriod": "P1M"
                        }
                    ]
                }
            ],
            "settings": {"_storefront": "USA"}
        }"#;
        let sk_file = dev.join("Shop.storekit");
        fs::write(&sk_file, sk_json).unwrap();

        let state = configure_storekit(&dev, &sk_file, "com.example.app").unwrap();
        assert_eq!(state.hook_target, "storekitd_local_testing_certificate");
        assert!(!state.trust_store_modified);
        assert_eq!(state.catalog.products.len(), 2);
        // TrustStore.sqlite3 MUST NOT be created or touched!
        assert!(!dev.join("data/Library/Keychains/TrustStore.sqlite3").exists());

        let tx = issue_storekit_transaction(&dev, "com.example.pro.monthly", 1).unwrap();
        assert!(tx.expires_date_ms.is_some());

        let cert_der = fs::read(storekit_dir(&dev).join("StoreKitTestCertificate.der")).unwrap();
        let verified = verify_storekit_jws(&tx.jws, Some(&cert_der)).unwrap();
        assert_eq!(verified.alg, "ES256");
        assert_eq!(verified.payload["productId"], "com.example.pro.monthly");
        assert_eq!(verified.payload["bundleId"], "com.example.app");
        assert_eq!(verified.payload["price"], 9990);

        // Tampering with payload MUST fail cryptographic verification.
        let mut parts: Vec<&str> = tx.jws.split('.').collect();
        let tampered_body = b64url_encode(b"{\"productId\":\"com.example.free\"}");
        parts[1] = &tampered_body;
        let tampered = parts.join(".");
        assert!(verify_storekit_jws(&tampered, Some(&cert_der)).is_err());

        let _ = fs::remove_dir_all(&dev);
    }

    #[test]
    fn simcam_qrcode_renders_valid_png_and_validates_nv12() {
        let dev = temp_device("cam");
        let cfg = CamConfig {
            enabled: true,
            source: CamSource::QrCode,
            path_or_payload: "https://example.test/pair?code=123456".into(),
            staged_asset: None,
            width: 320,
            height: 240,
            fps: 30,
            pixel_format: CamPixelFormat::Bgra,
            mirrored: false,
        };
        let saved = set_camera(&dev, cfg).unwrap();
        assert_eq!(saved.staged_asset.as_deref(), Some("cam-qrcode.png"));
        let png_bytes = fs::read(simhw_dir(&dev).join("cam-qrcode.png")).unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        // Odd NV12 dimensions must be rejected.
        let bad_nv12 = CamConfig {
            width: 321,
            height: 240,
            pixel_format: CamPixelFormat::Nv12,
            ..CamConfig::default()
        };
        assert!(set_camera(&dev, bad_nv12).is_err());
        let _ = fs::remove_dir_all(&dev);
    }

    #[test]
    fn simble_validates_uuids_and_persists_profile() {
        let dev = temp_device("ble");
        let profile = BleProfile {
            enabled: true,
            peripherals: vec![BlePeripheral {
                id: "AA:BB:CC:DD:EE:FF".into(),
                name: "HeartRateSim".into(),
                rssi: -48,
                connectable: true,
                advertised_services: vec!["180D".into()],
                services: vec![BleService {
                    uuid: "0000180D-0000-1000-8000-00805F9B34FB".into(),
                    primary: true,
                    characteristics: vec![BleCharacteristic {
                        uuid: "2A37".into(),
                        properties: vec!["read".into(), "notify".into()],
                        value_hex: Some("0648".into()),
                        value_utf8: None,
                        notify_interval_ms: Some(1000),
                    }],
                }],
            }],
        };
        set_ble_profile(&dev, profile.clone()).unwrap();
        assert_eq!(get_ble_profile(&dev).unwrap(), Some(profile));

        let bad = BleProfile {
            enabled: true,
            peripherals: vec![BlePeripheral {
                id: "1".into(),
                name: "Bad".into(),
                rssi: -50,
                connectable: true,
                advertised_services: vec!["NOT-A-UUID".into()],
                services: vec![],
            }],
        };
        assert!(set_ble_profile(&dev, bad).is_err());
        let _ = fs::remove_dir_all(&dev);
    }

    #[test]
    fn simapns_enqueues_alert_and_voip_pushes() {
        let dev = temp_device("apns");
        let alert = ApnsPush::new(
            "com.example.chat",
            ApnsPushType::Alert,
            Some("Hi"),
            Some("Message"),
            Some(3),
            Some("default"),
            Map::new(),
        )
        .unwrap();
        let voip = ApnsPush::new(
            "com.example.chat",
            ApnsPushType::Voip,
            None,
            None,
            None,
            None,
            Map::new(),
        )
        .unwrap();
        assert_eq!(voip.topic, "com.example.chat.voip");
        assert_eq!(voip.priority, 10);

        enqueue_apns(&dev, alert).unwrap();
        enqueue_apns(&dev, voip).unwrap();
        let q = list_apns_queue(&dev).unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].push_type, ApnsPushType::Alert);
        assert_eq!(q[1].push_type, ApnsPushType::Voip);

        clear_apns_queue(&dev).unwrap();
        assert!(list_apns_queue(&dev).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dev);
    }

    #[test]
    fn simauth_passkey_sign_verify_and_root_cert_staging() {
        let dev = temp_device("auth");
        set_auth_policy(&dev, BiometryKind::FaceId, true, BiometryPolicy::Match).unwrap();
        let mut cred = add_passkey(&dev, "example.com", "user-42", "alice@example.com").unwrap();
        let assertion = sign_passkey_assertion(&mut cred, b"random-challenge-bytes", "https://example.com").unwrap();
        assert_eq!(assertion.sign_count, 1);
        verify_passkey_assertion(&cred, &assertion).unwrap();

        // Stage a valid self-signed PEM X.509 cert (reusing our StoreKit identity cert as test input).
        let id = ensure_storekit_identity(&dev).unwrap();
        let pem = fs::read(&id.cert_pem_path).unwrap();
        let staged = stage_root_cert(&dev, &pem, "CorporateProxyCA").unwrap();
        assert!(staged.requires_trustd_reload);
        assert!(simhw_dir(&dev).join(&staged.staged_file).is_file());
        assert!(stage_root_cert(&dev, b"not-a-cert", "Bad").is_err());
        let _ = fs::remove_dir_all(&dev);
    }

    #[test]
    fn simmotion_parses_gpx_and_interpolates_100hz() {
        let gpx = br#"<?xml version="1.0" encoding="UTF-8"?>
<gpx version="1.1">
  <trk><trkseg>
    <trkpt lat="37.7749" lon="-122.4194"><ele>10.0</ele><time>2026-01-01T00:00:00Z</time></trkpt>
    <trkpt lat="37.7759" lon="-122.4194"><ele>20.0</ele><time>2026-01-01T00:00:10Z</time></trkpt>
  </trkseg></trk>
</gpx>"#;
        let wps = parse_gpx(gpx).unwrap();
        assert_eq!(wps.len(), 2);
        assert!((wps[1].t_s - 10.0).abs() < 1e-6);

        let mid = sample_gpx_at(&wps, 5.0, false).unwrap();
        assert!((mid.lat - 37.7754).abs() < 1e-6);
        assert!((mid.ele - 15.0).abs() < 1e-6);
        assert!(mid.speed_mps > 10.0 && mid.speed_mps < 12.0);
        assert!(mid.bearing_deg < 1.0 || mid.bearing_deg > 359.0);

        let track = sample_gpx_100hz(&wps, 1200).unwrap();
        assert_eq!(track.len(), 1001); // 0.00s..=10.00s at 100 Hz
    }

    #[test]
    fn simnet_har_and_chaos_validation_and_persistence() {
        let dev = temp_device("net");
        let har = r#"{
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "request": {"method": "GET", "url": "https://api.example.test/v1/health"},
                        "response": {
                            "status": 200,
                            "headers": [{"name": "Content-Type", "value": "application/json"}],
                            "content": {"mimeType": "application/json", "text": "{\"ok\":true}"}
                        }
                    }
                ]
            }
        }"#;
        assert_eq!(load_har_replay_str(&dev, har).unwrap(), 1);
        assert!(simnet_dir(&dev).join("har.json").is_file());

        let chaos = ChaosConfig {
            enabled: true,
            rules: vec![ChaosRule {
                url: "*api.example.test*".into(),
                method: Some("GET".into()),
                latency_ms: Some(120),
                jitter_ms: Some(30),
                drop_rate: Some(0.25),
                fail: Some("timeout".into()),
                status: None,
                headers: BTreeMap::new(),
                body: None,
                bandwidth_bps: Some(64_000),
            }],
        };
        set_chaos(&dev, chaos.clone()).unwrap();
        assert_eq!(get_chaos(&dev).unwrap(), Some(chaos));

        // Out-of-range drop_rate must fail.
        let bad_chaos = ChaosConfig {
            enabled: true,
            rules: vec![ChaosRule {
                url: "*".into(),
                method: None,
                latency_ms: None,
                jitter_ms: None,
                drop_rate: Some(1.5),
                fail: None,
                status: None,
                headers: BTreeMap::new(),
                body: None,
                bandwidth_bps: None,
            }],
        };
        assert!(set_chaos(&dev, bad_chaos).is_err());
        let st = status(&dev).unwrap();
        assert!(st.net_har_loaded);
        assert!(st.net_chaos.is_some());
        let _ = fs::remove_dir_all(&dev);
    }
}
