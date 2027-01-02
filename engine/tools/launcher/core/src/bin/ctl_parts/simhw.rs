//! `x86sim simhw` / `x86sim ctl simhw`: Wave S Virtual Hardware Suite CLI controller
//! (`simcam`, `simble`, `simstorekit`, `simapns`, `simauth`, `simmotion`, and `simnet` HAR/Chaos).
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::str::FromStr;
use x86sim_core::devlife;
use x86sim_core::services::simhw::{
    self, ApnsPush, ApnsPushType, BiometryKind, BiometryPolicy, BleProfile, CamConfig,
    CamPixelFormat, CamSource, ChaosConfig, ChaosRule, ImuSample,
};

#[derive(Parser)]
#[command(name = "x86sim simhw", about = "Control virtual hardware & network shims on the simulator")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show virtual hardware status and Seam C required Mach services
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Virtual camera feed (simcam)
    Cam {
        #[command(subcommand)]
        cmd: CamCmd,
    },
    /// Virtual CoreBluetooth GATT profile (simble)
    Ble {
        #[command(subcommand)]
        cmd: BleCmd,
    },
    /// Local StoreKit 2 catalog & ES256 JWS transaction testing (simstorekit)
    Storekit {
        #[command(subcommand)]
        cmd: StorekitCmd,
    },
    /// Local APNs & PushKit VoIP delivery queue (simapns)
    Apns {
        #[command(subcommand)]
        cmd: ApnsCmd,
    },
    /// Biometrics++, WebAuthn Passkeys, and offline root cert staging (simauth)
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// 100 Hz IMU & GPX 1.1 route playback (simmotion)
    Motion {
        #[command(subcommand)]
        cmd: MotionCmd,
    },
    /// Network HAR 1.2 replay & Chaos Proxy rules (simnet)
    Net {
        #[command(subcommand)]
        cmd: NetCmd,
    },
}

#[derive(Subcommand)]
enum CamCmd {
    /// Configure virtual camera source
    Set {
        #[arg(long, default_value = "testpattern")]
        source: String,
        #[arg(long, default_value = "")]
        input: String,
        #[arg(long, default_value_t = 1280)]
        width: u32,
        #[arg(long, default_value_t = 720)]
        height: u32,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        #[arg(long, default_value = "BGRA")]
        format: String,
        #[arg(long)]
        mirrored: bool,
    },
    /// Clear virtual camera configuration and staged assets
    Clear,
}

#[derive(Subcommand)]
enum BleCmd {
    /// Load a virtual CoreBluetooth GATT JSON profile
    Load { file: PathBuf },
    /// Clear virtual CoreBluetooth GATT profile
    Clear,
}

#[derive(Subcommand)]
enum StorekitCmd {
    /// Load an Xcode .storekit catalog and generate local storekitd test cert
    Load {
        file: PathBuf,
        #[arg(long)]
        bundle_id: String,
    },
    /// Issue an ES256 JWS transaction for a loaded product ID
    Buy {
        product_id: String,
        #[arg(long, default_value_t = 1)]
        quantity: u32,
    },
    /// Cryptographically verify a StoreKit 2 ES256 JWS transaction
    Verify {
        jws: String,
        /// Skip pinning to this device's StoreKitTestCertificate.der
        #[arg(long)]
        no_pin: bool,
    },
}

#[derive(Subcommand)]
enum ApnsCmd {
    /// Enqueue an APNs or PushKit VoIP notification
    Push {
        bundle_id: String,
        #[arg(long, default_value = "alert")]
        push_type: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        badge: Option<u32>,
        #[arg(long)]
        sound: Option<String>,
        /// Extra custom JSON object payload
        #[arg(long)]
        data: Option<String>,
    },
    /// List queued APNs notifications
    Queue {
        #[arg(long)]
        json: bool,
    },
    /// Clear queued APNs notifications
    Clear,
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Configure Biometrics++ policy
    Set {
        #[arg(long, default_value = "faceid")]
        biometry: String,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        enrolled: bool,
        #[arg(long, default_value = "match")]
        policy: String,
    },
    /// Generate & register a P-256 WebAuthn Passkey credential
    PasskeyAdd {
        #[arg(long)]
        rp_id: String,
        #[arg(long)]
        user_id: String,
        #[arg(long)]
        user_name: String,
    },
    /// Validate and stage an X.509 PEM/DER root certificate for offline trustd ingestion
    AddRootCert {
        cert: PathBuf,
        #[arg(long, default_value = "")]
        label: String,
    },
}

#[derive(Subcommand)]
enum MotionCmd {
    /// Set static 100 Hz IMU sensor vector
    Imu {
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        ax: f64,
        #[arg(long, default_value_t = -1.0, allow_hyphen_values = true)]
        ay: f64,
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        az: f64,
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        gx: f64,
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        gy: f64,
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        gz: f64,
        #[arg(long, default_value_t = 100)]
        rate_hz: u32,
    },
    /// Load a GPX 1.1 route for 100 Hz playback
    Gpx {
        file: PathBuf,
        #[arg(long = "loop")]
        loop_route: bool,
    },
    /// Clear motion / GPX playback
    Clear,
}

#[derive(Subcommand)]
enum NetCmd {
    /// Load a HAR 1.2 archive into libsimnet replay
    Har { file: PathBuf },
    /// Clear HAR 1.2 replay archive
    HarClear,
    /// Configure Chaos Proxy rules (inline flags or --file CHAOS.json)
    Chaos {
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, default_value = "*")]
        url: String,
        #[arg(long)]
        method: Option<String>,
        #[arg(long)]
        latency_ms: Option<u64>,
        #[arg(long)]
        jitter_ms: Option<u64>,
        #[arg(long)]
        drop_rate: Option<f64>,
        #[arg(long)]
        fail: Option<String>,
        #[arg(long)]
        status: Option<u16>,
        #[arg(long)]
        bandwidth_bps: Option<u64>,
    },
    /// Clear Chaos Proxy rules
    ChaosClear,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let cli: Cli = super::parse("x86sim simhw", a);
    let dev = devlife::configured_device();
    let mut stdout = std::io::stdout();
    let res = run(&dev, cli.cmd, &mut stdout);
    res.map(|_| 0)
        .map_err(|e| x86sim_core::exit::fail(x86sim_core::exit::code(&e), format!("x86sim simhw: {e:#}")))
}

fn run(dev: &std::path::Path, cmd: Cmd, out: &mut dyn Write) -> Result<()> {
    match cmd {
        Cmd::Status { json } => {
            let st = simhw::status(dev)?.redacted();
            if json {
                writeln!(out, "{}", serde_json::to_string_pretty(&st)?)?;
            } else {
                writeln!(out, "simhw_dir: {}", st.simhw_dir.display())?;
                writeln!(out, "camera: {}", if st.camera.is_some() { "configured" } else { "off" })?;
                writeln!(out, "ble: {}", st.ble.as_ref().map(|b| b.peripherals.len()).unwrap_or(0))?;
                writeln!(
                    out,
                    "storekit: {}",
                    st.storekit
                        .as_ref()
                        .map(|s| format!("{} ({} products, {} tx)", s.catalog.bundle_id, s.catalog.products.len(), s.transactions.len()))
                        .unwrap_or_else(|| "off".to_string())
                )?;
                writeln!(out, "apns_queued: {}", st.apns_queued)?;
                writeln!(
                    out,
                    "auth: {:?} enrolled={} policy={:?} passkeys={} root_certs={}",
                    st.auth.biometry,
                    st.auth.enrolled,
                    st.auth.policy,
                    st.auth.passkeys.len(),
                    st.auth.staged_root_certs.len()
                )?;
                writeln!(out, "motion: {}", if st.motion.is_some() { "configured" } else { "off" })?;
                writeln!(
                    out,
                    "net: har={} chaos_rules={}",
                    st.net_har_loaded,
                    st.net_chaos.as_ref().map(|c| c.rules.len()).unwrap_or(0)
                )?;
            }
        }
        Cmd::Cam { cmd } => match cmd {
            CamCmd::Set { source, input, width, height, fps, format, mirrored } => {
                let cfg = CamConfig {
                    enabled: true,
                    source: CamSource::from_str(&source)?,
                    path_or_payload: input,
                    staged_asset: None,
                    width,
                    height,
                    fps,
                    pixel_format: CamPixelFormat::from_str(&format)?,
                    mirrored,
                };
                let saved = simhw::set_camera(dev, cfg)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&saved)?)?;
            }
            CamCmd::Clear => {
                simhw::clear_camera(dev)?;
                writeln!(out, "camera cleared")?;
            }
        },
        Cmd::Ble { cmd } => match cmd {
            BleCmd::Load { file } => {
                let raw = fs::read(&file).with_context(|| format!("read {}", file.display()))?;
                let profile: BleProfile = serde_json::from_slice(&raw)
                    .with_context(|| format!("parse BLE profile {}", file.display()))?;
                let saved = simhw::set_ble_profile(dev, profile)?;
                writeln!(out, "loaded {} BLE peripheral(s)", saved.peripherals.len())?;
            }
            BleCmd::Clear => {
                simhw::clear_ble_profile(dev)?;
                writeln!(out, "ble profile cleared")?;
            }
        },
        Cmd::Storekit { cmd } => match cmd {
            StorekitCmd::Load { file, bundle_id } => {
                let st = simhw::configure_storekit(dev, &file, &bundle_id)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&st)?)?;
            }
            StorekitCmd::Buy { product_id, quantity } => {
                let tx = simhw::issue_storekit_transaction(dev, &product_id, quantity)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&tx)?)?;
            }
            StorekitCmd::Verify { jws, no_pin } => {
                let expected = if no_pin {
                    None
                } else {
                    let cert = simhw::storekit_dir(dev).join("StoreKitTestCertificate.der");
                    if cert.is_file() {
                        Some(fs::read(&cert).with_context(|| format!("read {}", cert.display()))?)
                    } else {
                        None
                    }
                };
                let verified = simhw::verify_storekit_jws(&jws, expected.as_deref())?;
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "valid": true,
                        "alg": verified.alg,
                        "cert_sha256": verified.cert_sha256,
                        "payload": verified.payload,
                    }))?
                )?;
            }
        },
        Cmd::Apns { cmd } => match cmd {
            ApnsCmd::Push { bundle_id, push_type, title, body, badge, sound, data } => {
                let custom: Map<String, Value> = match data {
                    Some(raw) => match serde_json::from_str::<Value>(&raw).context("parse --data JSON")? {
                        Value::Object(m) => m,
                        _ => bail!("--data must be a JSON object"),
                    },
                    None => Map::new(),
                };
                let push = ApnsPush::new(
                    &bundle_id,
                    ApnsPushType::from_str(&push_type)?,
                    title.as_deref(),
                    body.as_deref(),
                    badge,
                    sound.as_deref(),
                    custom,
                )?;
                let queued = simhw::enqueue_apns(dev, push)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&queued)?)?;
            }
            ApnsCmd::Queue { json } => {
                let q = simhw::list_apns_queue(dev)?;
                if json {
                    writeln!(out, "{}", serde_json::to_string_pretty(&q)?)?;
                } else {
                    for p in &q {
                        writeln!(out, "{} {:?} topic={} priority={}", p.id, p.push_type, p.topic, p.priority)?;
                    }
                }
            }
            ApnsCmd::Clear => {
                simhw::clear_apns_queue(dev)?;
                writeln!(out, "apns queue cleared")?;
            }
        },
        Cmd::Auth { cmd } => match cmd {
            AuthCmd::Set { biometry, enrolled, policy } => {
                let cfg = simhw::set_auth_policy(
                    dev,
                    BiometryKind::from_str(&biometry)?,
                    enrolled,
                    BiometryPolicy::from_str(&policy)?,
                )?
                .redacted();
                writeln!(out, "{}", serde_json::to_string_pretty(&cfg)?)?;
            }
            AuthCmd::PasskeyAdd { rp_id, user_id, user_name } => {
                let cred = simhw::add_passkey(dev, &rp_id, &user_id, &user_name)?;
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "rp_id": cred.rp_id,
                        "user_id": cred.user_id,
                        "user_name": cred.user_name,
                        "credential_id": cred.credential_id,
                        "public_key_spki_b64": cred.public_key_spki_b64,
                    }))?
                )?;
            }
            AuthCmd::AddRootCert { cert, label } => {
                let raw = fs::read(&cert).with_context(|| format!("read {}", cert.display()))?;
                let staged = simhw::stage_root_cert(dev, &raw, &label)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&staged)?)?;
            }
        },
        Cmd::Motion { cmd } => match cmd {
            MotionCmd::Imu { ax, ay, az, gx, gy, gz, rate_hz } => {
                let imu = ImuSample {
                    accel: [ax, ay, az],
                    gyro: [gx, gy, gz],
                    ..ImuSample::default()
                };
                let cfg = simhw::set_motion_imu(dev, imu, rate_hz)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&cfg)?)?;
            }
            MotionCmd::Gpx { file, loop_route } => {
                let cfg = simhw::load_gpx_route(dev, &file, loop_route)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&cfg)?)?;
            }
            MotionCmd::Clear => {
                simhw::clear_motion(dev)?;
                writeln!(out, "motion cleared")?;
            }
        },
        Cmd::Net { cmd } => match cmd {
            NetCmd::Har { file } => {
                let n = simhw::load_har_replay_file(dev, &file)?;
                writeln!(out, "loaded {n} HAR 1.2 replay entries")?;
            }
            NetCmd::HarClear => {
                simhw::clear_har_replay(dev)?;
                writeln!(out, "har replay cleared")?;
            }
            NetCmd::Chaos { file, url, method, latency_ms, jitter_ms, drop_rate, fail, status, bandwidth_bps } => {
                let cfg = if let Some(p) = file {
                    let raw = fs::read(&p).with_context(|| format!("read {}", p.display()))?;
                    serde_json::from_slice::<ChaosConfig>(&raw)
                        .with_context(|| format!("parse chaos config {}", p.display()))?
                } else {
                    ChaosConfig {
                        enabled: true,
                        rules: vec![ChaosRule {
                            url,
                            method,
                            latency_ms,
                            jitter_ms,
                            drop_rate,
                            fail,
                            status,
                            headers: BTreeMap::new(),
                            body: None,
                            bandwidth_bps,
                        }],
                    }
                };
                let saved = simhw::set_chaos(dev, cfg)?;
                writeln!(out, "{}", serde_json::to_string_pretty(&saved)?)?;
            }
            NetCmd::ChaosClear => {
                simhw::clear_chaos(dev)?;
                writeln!(out, "chaos proxy cleared")?;
            }
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_stdout_never_emits_passkey_private_key_pem() {
        let dev = std::env::temp_dir().join(format!("x86sim-ctl-simhw-redact-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dev);
        fs::create_dir_all(&dev).unwrap();

        let mut add_buf = Vec::new();
        run(
            &dev,
            Cmd::Auth {
                cmd: AuthCmd::PasskeyAdd {
                    rp_id: "example.com".into(),
                    user_id: "u-1".into(),
                    user_name: "alice".into(),
                },
            },
            &mut add_buf,
        )
        .unwrap();
        let add_out = String::from_utf8(add_buf).unwrap();
        assert!(!add_out.contains("BEGIN PRIVATE KEY"), "passkey-add leaked private key");

        let mut set_buf = Vec::new();
        run(
            &dev,
            Cmd::Auth {
                cmd: AuthCmd::Set {
                    biometry: "faceid".into(),
                    enrolled: true,
                    policy: "match".into(),
                },
            },
            &mut set_buf,
        )
        .unwrap();
        let set_out = String::from_utf8(set_buf).unwrap();
        assert!(!set_out.contains("BEGIN PRIVATE KEY"), "auth set leaked private key");
        assert!(set_out.contains("\"[REDACTED]\""), "expected [REDACTED] marker in auth set output");

        let mut st_buf = Vec::new();
        run(&dev, Cmd::Status { json: true }, &mut st_buf).unwrap();
        let st_out = String::from_utf8(st_buf).unwrap();
        assert!(!st_out.contains("BEGIN PRIVATE KEY"), "status --json leaked private key");
        assert!(st_out.contains("\"[REDACTED]\""), "expected [REDACTED] marker in status --json output");

        let _ = fs::remove_dir_all(&dev);
    }
}
