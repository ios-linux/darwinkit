//! WebRTC preview transport, signaling, ICE/TURN configuration, RTP H.264 packetization, and
//! 1-click "Capture Bug -> PR Comment" builder (`FEAT-S-DX` / Wave S, `actions/preview-ios@v2`).
//!
//! Designed as a zero-new-dependency `str0m`-compatible WebRTC session & media plane:
//! - RFC 5766 / coturn ephemeral HMAC-SHA1 REST TURN credentials (zero long-lived secrets in browsers)
//! - Strict SDP Offer/Answer parsing & generation (ICE ufrag/pwd, DTLS SHA-256 fingerprint,
//!   H.264 RTP payload type 96, DataChannel `darwinkit-input` SCTP m-line)
//! - Seam B (`M7` `ring_hdr` v4 / `FRM2` interoperability): ingests `FRM1` and `FRM2` (`b"FRM2"`)
//!   dirty-rect packets via [`crate::share_dvr::FrameStreamDecoder`], encodes Annex-B H.264 NALUs
//!   (via `openh264` on Unix) and packetizes into RFC 6184 Single-NAL / FU-A RTP packets (`MTU=1200`)
//! - 1-click "Capture Bug -> PR Comment" sanitized GitHub Markdown generator linking offline DVR traces

use crate::share_dvr::{DecodedFrame, DirtyRect, FrameStreamDecoder};
use anyhow::{bail, ensure, Result};
use base64::Engine as _;
use p256::ecdsa::signature::Signer;
use p256::pkcs8::EncodePublicKey;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum simultaneous WebRTC preview peers per host.
pub const MAX_WEBRTC_PEERS: usize = 16;
/// Maximum allowed SDP payload size (64 KiB, guards against signaling DoS).
pub const MAX_SDP_BYTES: usize = 64 * 1024;
/// Default RTP MTU payload budget (leaves room for IP/UDP/SRTP headers).
pub const DEFAULT_RTP_MTU: usize = 1200;
/// Canonical DataChannel label for touch/key/hinge input over SCTP.
pub const DATACHANNEL_INPUT_LABEL: &str = "darwinkit-input";
/// H.264 dynamic RTP payload type advertised in SDP.
pub const H264_PAYLOAD_TYPE: u8 = 96;

/// ICE transport policy (use `Relay` for strict corporate / Azure symmetric NAT environments).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IceTransportPolicy {
    #[default]
    All,
    Relay,
}

/// One STUN or TURN ICE server entry passed to `RTCPeerConnection` and `str0m`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl IceServerConfig {
    /// Validates every ICE URL (`stun:`, `stuns:`, `turn:`, `turns:`) and rejects control chars.
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.urls.is_empty(), "ICE server must contain at least one URL");
        for u in &self.urls {
            ensure!(
                !u.is_empty() && !u.chars().any(char::is_control) && !u.contains(char::is_whitespace),
                "invalid characters in ICE URL {u:?}"
            );
            let ok_scheme = u.starts_with("stun:")
                || u.starts_with("stuns:")
                || u.starts_with("turn:")
                || u.starts_with("turns:");
            ensure!(ok_scheme, "unsupported ICE URL scheme {u:?} (expected stun/stuns/turn/turns)");
            let rest = u.split_once(':').map(|(_, r)| r).unwrap_or("");
            ensure!(!rest.is_empty() && !rest.starts_with('/'), "ICE URL missing host: {u:?}");
        }
        Ok(())
    }
}

/// RFC 2104 HMAC-SHA1 over `message` with `key` (used for standard coturn ephemeral REST credentials).
pub fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k_pad = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut h = sha1_smol::Sha1::new();
        h.update(key);
        k_pad[..20].copy_from_slice(&h.digest().bytes());
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut i_key_pad = [0x36u8; BLOCK];
    let mut o_key_pad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        i_key_pad[i] ^= k_pad[i];
        o_key_pad[i] ^= k_pad[i];
    }
    let mut inner = sha1_smol::Sha1::new();
    inner.update(&i_key_pad);
    inner.update(message);
    let inner_digest = inner.digest().bytes();

    let mut outer = sha1_smol::Sha1::new();
    outer.update(&o_key_pad);
    outer.update(&inner_digest);
    outer.digest().bytes()
}

/// Generates time-limited coturn/TURN REST API ephemeral credentials (`username = "<expiry>:<id>"`,
/// `credential = base64(HMAC-SHA1(shared_secret, username))`).
pub fn generate_turn_credentials(
    shared_secret: &str,
    user_id: &str,
    ttl_secs: u64,
    now_unix_secs: Option<u64>,
) -> Result<(String, String)> {
    ensure!(!shared_secret.is_empty(), "TURN shared secret must not be empty");
    ensure!(
        !user_id.is_empty()
            && !user_id.contains(':')
            && !user_id.chars().any(char::is_control),
        "invalid TURN user_id {user_id:?}"
    );
    let now = now_unix_secs.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });
    let expiry = now.saturating_add(ttl_secs.clamp(60, 86_400));
    let username = format!("{expiry}:{user_id}");
    let mac = hmac_sha1(shared_secret.as_bytes(), username.as_bytes());
    let credential = base64::engine::general_purpose::STANDARD.encode(mac);
    Ok((username, credential))
}

/// Full WebRTC peer transport configuration (`str0m`-ready).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebRtcConfig {
    pub ice_servers: Vec<IceServerConfig>,
    pub ice_transport_policy: IceTransportPolicy,
    pub max_bitrate_kbps: u32,
    pub target_fps: u32,
    pub datachannel_label: String,
    pub mtu: usize,
}

impl Default for WebRtcConfig {
    fn default() -> Self {
        Self {
            ice_servers: Vec::new(),
            ice_transport_policy: IceTransportPolicy::All,
            max_bitrate_kbps: 4000,
            target_fps: 60,
            datachannel_label: DATACHANNEL_INPUT_LABEL.into(),
            mtu: DEFAULT_RTP_MTU,
        }
    }
}

impl WebRtcConfig {
    pub fn validate(&self) -> Result<()> {
        for s in &self.ice_servers {
            s.validate()?;
        }
        ensure!(
            (100..=50_000).contains(&self.max_bitrate_kbps),
            "max_bitrate_kbps must be 100..=50000"
        );
        ensure!((1..=120).contains(&self.target_fps), "target_fps must be 1..=120");
        ensure!((500..=1450).contains(&self.mtu), "RTP mtu must be 500..=1450");
        ensure!(
            !self.datachannel_label.is_empty() && !self.datachannel_label.chars().any(char::is_control),
            "invalid datachannel_label"
        );
        Ok(())
    }
}

/// Signaling messages exchanged over HTTPS/WS between browser viewer and `str0m` host peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalMessage {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    IceCandidate {
        candidate: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mline_index: Option<u16>,
    },
    CaptureBug {
        title: String,
        #[serde(default)]
        description: String,
    },
    Close,
}

/// Validated summary extracted from an incoming WebRTC SDP Offer or Answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSdp {
    pub ice_ufrag: String,
    pub ice_pwd: String,
    pub fingerprint: String,
    pub has_video: bool,
    pub has_datachannel: bool,
}

/// Strictly validates an SDP offer/answer string (preventing malformed/oversized signaling payloads).
pub fn parse_and_validate_sdp(sdp: &str) -> Result<ParsedSdp> {
    ensure!(!sdp.is_empty() && sdp.len() <= MAX_SDP_BYTES, "SDP size out of bounds");
    ensure!(!sdp.contains('\0'), "NUL byte forbidden in SDP");
    let mut has_v0 = false;
    let mut ice_ufrag = None;
    let mut ice_pwd = None;
    let mut fingerprint = None;
    let mut has_video = false;
    let mut has_datachannel = false;

    for raw_line in sdp.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line == "v=0" {
            has_v0 = true;
        } else if let Some(v) = line.strip_prefix("a=ice-ufrag:") {
            let t = v.trim();
            if !t.is_empty() {
                ice_ufrag = Some(t.to_string());
            }
        } else if let Some(v) = line.strip_prefix("a=ice-pwd:") {
            let t = v.trim();
            if !t.is_empty() {
                ice_pwd = Some(t.to_string());
            }
        } else if let Some(v) = line.strip_prefix("a=fingerprint:") {
            let t = v.trim();
            if t.starts_with("sha-256 ") || t.starts_with("sha-512 ") {
                fingerprint = Some(t.to_string());
            }
        } else if line.starts_with("m=video ") {
            has_video = true;
        } else if line.starts_with("m=application ") && line.contains("webrtc-datachannel") {
            has_datachannel = true;
        }
    }

    ensure!(has_v0, "SDP missing mandatory v=0 line");
    ensure!(has_video, "SDP missing m=video media section");
    let ice_ufrag = ice_ufrag.ok_or_else(|| anyhow::anyhow!("SDP missing a=ice-ufrag"))?;
    let ice_pwd = ice_pwd.ok_or_else(|| anyhow::anyhow!("SDP missing a=ice-pwd"))?;
    let fingerprint = fingerprint.ok_or_else(|| anyhow::anyhow!("SDP missing DTLS a=fingerprint"))?;
    Ok(ParsedSdp {
        ice_ufrag,
        ice_pwd,
        fingerprint,
        has_video,
        has_datachannel,
    })
}

/// Generates a deterministic, RFC 8829 / JSEP-compliant SDP Answer for a `str0m` host peer.
pub fn build_sdp_answer(
    session_id: &str,
    offer: &ParsedSdp,
    local_ufrag: &str,
    local_pwd: &str,
    dtls_sha256_colon_hex: &str,
) -> String {
    let mut s = format!(
        "v=0\r\n\
         o=darwinkit {sid} 2 IN IP4 127.0.0.1\r\n\
         s=DarwinKit iOS Preview\r\n\
         t=0 0\r\n\
         a=group:BUNDLE 0{dc_bundle}\r\n\
         a=msid-semantic: WMS darwinkit\r\n\
         m=video 9 UDP/TLS/RTP/SAVPF {pt}\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:0\r\n\
         a=sendonly\r\n\
         a=rtcp-mux\r\n\
         a=ice-ufrag:{local_ufrag}\r\n\
         a=ice-pwd:{local_pwd}\r\n\
         a=fingerprint:sha-256 {dtls_sha256_colon_hex}\r\n\
         a=setup:active\r\n\
         a=rtpmap:{pt} H264/90000\r\n\
         a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
         a=rtcp-fb:{pt} nack\r\n\
         a=rtcp-fb:{pt} nack pli\r\n",
        sid = session_id
            .bytes()
            .fold(1u64, |acc, b| acc.wrapping_mul(31).wrapping_add(u64::from(b))),
        dc_bundle = if offer.has_datachannel { " 1" } else { "" },
        pt = H264_PAYLOAD_TYPE,
    );
    if offer.has_datachannel {
        s.push_str(&format!(
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=mid:1\r\n\
             a=ice-ufrag:{local_ufrag}\r\n\
             a=ice-pwd:{local_pwd}\r\n\
             a=fingerprint:sha-256 {dtls_sha256_colon_hex}\r\n\
             a=setup:active\r\n\
             a=sctp-port:5000\r\n\
             a=max-message-size:262144\r\n"
        ));
    }
    s
}

/// One RTP packet carrying an H.264 Single-NAL or FU-A fragment (RFC 6184).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpPacket {
    pub sequence_number: u16,
    pub timestamp_90khz: u32,
    pub marker: bool,
    pub payload_type: u8,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

impl RtpPacket {
    /// Serializes the 12-byte RFC 3550 RTP header + H.264 payload.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.payload.len());
        out.push(0x80); // V=2, P=0, X=0, CC=0
        out.push(((self.marker as u8) << 7) | (self.payload_type & 0x7f));
        out.extend_from_slice(&self.sequence_number.to_be_bytes());
        out.extend_from_slice(&self.timestamp_90khz.to_be_bytes());
        out.extend_from_slice(&self.ssrc.to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}

/// Splits an Annex-B H.264 byte stream (`00 00 01` or `00 00 00 01` start codes) into raw NAL units.
pub fn split_annex_b_nals(annex_b: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 {
            if i + 4 <= annex_b.len() && annex_b[i + 2] == 0 && annex_b[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            } else if annex_b[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let nal_start = starts[idx].1;
        let nal_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            annex_b.len()
        };
        if nal_start < nal_end {
            nals.push(&annex_b[nal_start..nal_end]);
        }
    }
    nals
}

/// RFC 6184 H.264 RTP packetizer (Single-NAL & FU-A fragmentation) for `str0m` media tracks.
#[derive(Clone, Debug)]
pub struct H264RtpPacketizer {
    ssrc: u32,
    seq: u16,
    mtu: usize,
}

impl H264RtpPacketizer {
    pub fn new(ssrc: u32, mtu: usize) -> Self {
        Self {
            ssrc,
            seq: 1,
            mtu: mtu.clamp(500, 1450),
        }
    }

    /// Packetizes all NAL units of one H.264 access unit (frame) at `timestamp_90khz`.
    pub fn packetize_access_unit(&mut self, annex_b: &[u8], timestamp_90khz: u32) -> Vec<RtpPacket> {
        let nals = split_annex_b_nals(annex_b);
        let mut packets = Vec::new();
        for (nal_idx, nal) in nals.iter().enumerate() {
            let is_last_nal = nal_idx + 1 == nals.len();
            if nal.len() <= self.mtu {
                let seq = self.seq;
                self.seq = self.seq.wrapping_add(1);
                packets.push(RtpPacket {
                    sequence_number: seq,
                    timestamp_90khz,
                    marker: is_last_nal,
                    payload_type: H264_PAYLOAD_TYPE,
                    ssrc: self.ssrc,
                    payload: nal.to_vec(),
                });
            } else {
                // RFC 6184 §5.8 FU-A fragmentation
                let nal_hdr = nal[0];
                let fu_indicator = (nal_hdr & 0xe0) | 28; // NRI + type 28 (FU-A)
                let nal_type = nal_hdr & 0x1f;
                let body = &nal[1..];
                let chunk_cap = self.mtu.saturating_sub(2).max(1);
                let total_chunks = body.len().div_ceil(chunk_cap);
                for (ci, chunk) in body.chunks(chunk_cap).enumerate() {
                    let start_bit = if ci == 0 { 0x80 } else { 0 };
                    let end_bit = if ci + 1 == total_chunks { 0x40 } else { 0 };
                    let fu_header = start_bit | end_bit | nal_type;
                    let mut payload = Vec::with_capacity(2 + chunk.len());
                    payload.push(fu_indicator);
                    payload.push(fu_header);
                    payload.extend_from_slice(chunk);
                    let seq = self.seq;
                    self.seq = self.seq.wrapping_add(1);
                    packets.push(RtpPacket {
                        sequence_number: seq,
                        timestamp_90khz,
                        marker: is_last_nal && ci + 1 == total_chunks,
                        payload_type: H264_PAYLOAD_TYPE,
                        ssrc: self.ssrc,
                        payload,
                    });
                }
            }
        }
        packets
    }
}

/// Output produced by [`WebRtcVideoPipeline::ingest_packet`] from a `FRM1` or `FRM2` frame packet.
#[derive(Clone, Debug)]
pub struct EncodedVideoFrame {
    pub seq: u64,
    pub w: u32,
    pub h: u32,
    pub is_keyframe: bool,
    pub dirty_rects: Vec<DirtyRect>,
    /// RFC 6184 RTP packets on Unix (OpenH264 Annex-B) or JPEG fallback packets when H.264 is unavailable.
    pub rtp_packets: Vec<RtpPacket>,
    /// Codec label (`"h264"` or `"jpeg"`).
    pub codec: &'static str,
}

/// Seam B video pipeline bridging `FRM1`/`FRM2` (`ring_hdr` v4) frames directly into RTP packets.
pub struct WebRtcVideoPipeline {
    decoder: FrameStreamDecoder,
    packetizer: H264RtpPacketizer,
    #[cfg(unix)]
    h264_enc: Option<(openh264::encoder::Encoder, (u32, u32))>,
    #[cfg(unix)]
    yuv_scratch: (Vec<u8>, Vec<u8>, Vec<u8>),
    frame_count: u64,
    last_t_ns: u64,
}

impl WebRtcVideoPipeline {
    pub fn new(ssrc: u32, mtu: usize) -> Self {
        Self {
            decoder: FrameStreamDecoder::new(),
            packetizer: H264RtpPacketizer::new(ssrc, mtu),
            #[cfg(unix)]
            h264_enc: None,
            #[cfg(unix)]
            yuv_scratch: (Vec::new(), Vec::new(), Vec::new()),
            frame_count: 0,
            last_t_ns: 0,
        }
    }

    /// Total frames encoded by this pipeline.
    pub fn frame_count(&self) -> u64 {
        self.frame_count
    }

    /// Ingests one `FRM1` or canonical 28-byte-header `FRM2` (`b"FRM2"`) packet and emits RTP
    /// packets with dirty-rect ROI info.
    pub fn ingest_packet(&mut self, packet: &[u8]) -> Result<EncodedVideoFrame> {
        let decoded = self.decoder.decode_packet(packet)?;
        self.encode_decoded(&decoded)
    }

    /// Encodes a [`DecodedFrame`] (from `Ring` or `FrameStreamDecoder`) into RTP packets.
    /// Supplies a strictly monotonic 60 Hz fallback timestamp (`16.667 ms`/frame) for `FRM2`
    /// frames whose 28-byte wire header omits `t_ns`.
    pub fn encode_decoded(&mut self, frame: &DecodedFrame) -> Result<EncodedVideoFrame> {
        let effective_t_ns = if frame.t_ns > self.last_t_ns {
            frame.t_ns
        } else {
            self.last_t_ns.saturating_add(16_666_667)
        };
        self.last_t_ns = effective_t_ns;
        let ts_90khz = ((effective_t_ns / 1_000_000).wrapping_mul(90)) as u32;
        self.frame_count += 1;

        #[cfg(unix)]
        if frame.w >= 2 && frame.h >= 2 {
            let ew = frame.w & !1;
            let eh = frame.h & !1;
            let need_init = self.h264_enc.as_ref().is_none_or(|(_, dim)| *dim != (ew, eh));
            if need_init {
                use openh264::encoder::*;
                let cfg = EncoderConfig::new()
                    .usage_type(UsageType::ScreenContentRealTime)
                    .bitrate(BitRate::from_bps(2_500_000))
                    .max_frame_rate(FrameRate::from_hz(60.0))
                    .rate_control_mode(RateControlMode::Bitrate)
                    .skip_frames(false)
                    .intra_frame_period(IntraFramePeriod::from_num_frames(60));
                self.h264_enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg)
                    .ok()
                    .map(|e| (e, (ew, eh)));
            }
            if let Some((enc, _)) = self.h264_enc.as_mut() {
                if frame.is_keyframe {
                    enc.force_intra_frame();
                }
                let src = crate::ring::Frame {
                    w: ew,
                    h: eh,
                    stride: frame.w * 4,
                    seq: frame.seq,
                    t_ns: frame.t_ns,
                    bgra: Vec::new(),
                };
                let (ref mut y, ref mut u, ref mut v) = self.yuv_scratch;
                crate::share::video::bgra_to_i420_into(&src, &frame.bgra, y, u, v);
                let yuv = openh264::formats::YUVSlices::new(
                    (y, u, v),
                    (ew as usize, eh as usize),
                    (ew as usize, ew as usize / 2, ew as usize / 2),
                );
                if let Ok(bs) = enc.encode_at(&yuv, openh264::Timestamp::from_millis(effective_t_ns / 1_000_000)) {
                    let is_key = matches!(
                        bs.frame_type(),
                        openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I
                    );
                    let mut annex_b = Vec::with_capacity(65536);
                    bs.write_vec(&mut annex_b);
                    let rtp_packets = self.packetizer.packetize_access_unit(&annex_b, ts_90khz);
                    return Ok(EncodedVideoFrame {
                        seq: frame.seq,
                        w: ew,
                        h: eh,
                        is_keyframe: is_key,
                        dirty_rects: frame.dirty_rects.clone(),
                        rtp_packets,
                        codec: "h264",
                    });
                }
            }
        }

        // Cross-platform JPEG RTP fallback (used on Windows or when OpenH264 isn't initialized).
        let (jpg, ow, oh) = crate::share_dvr::encode_bgra_thumbnail_jpeg(
            &frame.bgra,
            frame.w,
            frame.h,
            frame.w * 4,
            75,
            frame.w.max(frame.h),
        )?;
        let seq = self.packetizer.seq;
        self.packetizer.seq = self.packetizer.seq.wrapping_add(1);
        Ok(EncodedVideoFrame {
            seq: frame.seq,
            w: ow,
            h: oh,
            is_keyframe: true,
            dirty_rects: frame.dirty_rects.clone(),
            rtp_packets: vec![RtpPacket {
                sequence_number: seq,
                timestamp_90khz: ts_90khz,
                marker: true,
                payload_type: 26, // RFC 2435 JPEG
                ssrc: self.packetizer.ssrc,
                payload: jpg,
            }],
            codec: "jpeg",
        })
    }
}

/// Lifecycle state of a WebRTC preview peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerState {
    New,
    Connecting,
    Connected,
    Failed,
    Closed,
}

/// Ephemeral ECDSA P-256 self-signed X.509 v3 DTLS identity (DER cert + SHA-256 fingerprint).
#[derive(Clone, Debug)]
pub struct EphemeralDtlsIdentity {
    pub cert_der: Vec<u8>,
    pub fingerprint_sha256: String,
}

fn der_encode_uint(bytes: &[u8]) -> Vec<u8> {
    let trimmed = bytes.iter().position(|&b| b != 0).map_or(&bytes[bytes.len() - 1..], |i| &bytes[i..]);
    let need_pad = (trimmed[0] & 0x80) != 0;
    let mut out = Vec::with_capacity(2 + trimmed.len() + usize::from(need_pad));
    out.push(0x02); // ASN.1 INTEGER
    out.push((trimmed.len() + usize::from(need_pad)) as u8);
    if need_pad {
        out.push(0x00);
    }
    out.extend_from_slice(trimmed);
    out
}

/// Encodes a 64-byte raw P-256 ECDSA `(r || s)` signature into ASN.1 DER `Ecdsa-Sig-Value`.
fn ecdsa_raw_to_der(raw: &[u8]) -> Result<Vec<u8>> {
    ensure!(raw.len() == 64, "expected 64-byte P-256 ECDSA signature");
    let r = der_encode_uint(&raw[..32]);
    let s = der_encode_uint(&raw[32..]);
    let seq_len = r.len() + s.len();
    let mut der = Vec::with_capacity(2 + seq_len);
    der.push(0x30); // ASN.1 SEQUENCE
    der.push(seq_len as u8);
    der.extend_from_slice(&r);
    der.extend_from_slice(&s);
    Ok(der)
}

/// Generates a genuine ephemeral ECDSA P-256 keypair and self-signed X.509 v3 DER certificate
/// backed by OS CSPRNG (`OsRng`), returning the DER bytes and exact `SHA-256(cert_der)` DTLS
/// fingerprint (`AA:BB:...`) required by WebRTC SDP `a=fingerprint:sha-256`.
pub fn generate_ephemeral_dtls_identity() -> Result<EphemeralDtlsIdentity> {
    use x509_cert::der::asn1::{BitString, UtcTime};
    use x509_cert::der::oid::ObjectIdentifier;
    use x509_cert::der::{Decode, Encode};
    use x509_cert::name::Name;
    use x509_cert::serial_number::SerialNumber;
    use x509_cert::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
    use x509_cert::time::{Time, Validity};
    use x509_cert::{Certificate, TbsCertificate, Version};

    let secret = p256::SecretKey::random(&mut OsRng);
    let signing = p256::ecdsa::SigningKey::from(&secret);
    let spki_doc = secret
        .public_key()
        .to_public_key_der()
        .map_err(|e| anyhow::anyhow!("encoding P-256 SPKI: {e}"))?;
    let spki = SubjectPublicKeyInfoOwned::from_der(spki_doc.as_bytes())
        .map_err(|e| anyhow::anyhow!("parsing P-256 SPKI: {e}"))?;
    let alg = AlgorithmIdentifierOwned {
        oid: ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2"), // ecdsa-with-SHA256
        parameters: None,
    };
    let mut serial = [0u8; 16];
    OsRng.fill_bytes(&mut serial);
    serial[0] = (serial[0] & 0x7f) | 0x01;
    let name = Name::from_str("CN=DarwinKit WebRTC DTLS")
        .map_err(|e| anyhow::anyhow!("building X.509 subject: {e}"))?;
    let now = SystemTime::now();
    let not_before = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
    let not_after = now + Duration::from_secs(86_400);
    let tbs = TbsCertificate {
        version: Version::V3,
        serial_number: SerialNumber::new(&serial)
            .map_err(|e| anyhow::anyhow!("X.509 serial: {e}"))?,
        signature: alg.clone(),
        issuer: name.clone(),
        validity: Validity {
            not_before: Time::UtcTime(
                UtcTime::from_system_time(not_before)
                    .map_err(|e| anyhow::anyhow!("not_before: {e}"))?,
            ),
            not_after: Time::UtcTime(
                UtcTime::from_system_time(not_after)
                    .map_err(|e| anyhow::anyhow!("not_after: {e}"))?,
            ),
        },
        subject: name,
        subject_public_key_info: spki,
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: None,
    };
    let tbs_der = tbs
        .to_der()
        .map_err(|e| anyhow::anyhow!("encoding TBS cert: {e}"))?;
    let raw_sig: p256::ecdsa::Signature = signing.sign(&tbs_der);
    let der_sig = ecdsa_raw_to_der(&raw_sig.to_bytes())?;
    let cert = Certificate {
        tbs_certificate: tbs,
        signature_algorithm: alg,
        signature: BitString::from_bytes(&der_sig)
            .map_err(|e| anyhow::anyhow!("cert signature BitString: {e}"))?,
    };
    let cert_der = cert
        .to_der()
        .map_err(|e| anyhow::anyhow!("encoding X.509 DER cert: {e}"))?;
    let fp_bytes = Sha256::digest(&cert_der);
    let fingerprint_sha256 = fp_bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    Ok(EphemeralDtlsIdentity {
        cert_der,
        fingerprint_sha256,
    })
}

fn csprng_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    OsRng.fill_bytes(&mut buf);
    crate::hex(&buf)
}

/// Tracked signaling & ICE state for one preview peer.
#[derive(Clone, Debug)]
pub struct PeerSession {
    pub id: String,
    pub device: String,
    pub state: PeerState,
    pub created_at: Instant,
    pub expires_at: Instant,
    pub remote_candidates: VecDeque<String>,
    pub local_ufrag: String,
    pub local_pwd: String,
    pub dtls_cert_der: Vec<u8>,
    pub dtls_fingerprint: String,
}

/// Bounded WebRTC peer signaling manager.
pub struct WebRtcSessionManager {
    config: WebRtcConfig,
    max_peers: usize,
    peers: Mutex<HashMap<String, PeerSession>>,
}

impl WebRtcSessionManager {
    pub fn new(config: WebRtcConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            max_peers: MAX_WEBRTC_PEERS,
            peers: Mutex::new(HashMap::new()),
        })
    }

    pub fn config(&self) -> &WebRtcConfig {
        &self.config
    }

    /// Creates a new peer session from an incoming SDP Offer using OS CSPRNG credentials and a
    /// real ephemeral ECDSA P-256 self-signed DTLS certificate, returning `(session_id, sdp_answer)`.
    pub fn accept_offer(&self, device: &str, offer_sdp: &str, ttl: Duration) -> Result<(String, String)> {
        ensure!(!device.is_empty(), "device id required");
        let parsed = parse_and_validate_sdp(offer_sdp)?;
        let now = Instant::now();
        let mut guard = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, s| s.expires_at > now && s.state != PeerState::Closed);
        ensure!(
            guard.len() < self.max_peers,
            "maximum WebRTC preview peers ({}) reached",
            self.max_peers
        );

        let hex_id = csprng_hex(16);
        let local_ufrag = format!("dk{}", csprng_hex(6));
        let local_pwd = csprng_hex(16);
        let dtls = generate_ephemeral_dtls_identity()?;

        let answer = build_sdp_answer(
            &hex_id,
            &parsed,
            &local_ufrag,
            &local_pwd,
            &dtls.fingerprint_sha256,
        );
        guard.insert(
            hex_id.clone(),
            PeerSession {
                id: hex_id.clone(),
                device: device.to_string(),
                state: PeerState::Connecting,
                created_at: now,
                expires_at: now + ttl.clamp(Duration::from_secs(30), Duration::from_secs(3600)),
                remote_candidates: VecDeque::new(),
                local_ufrag,
                local_pwd,
                dtls_cert_der: dtls.cert_der,
                dtls_fingerprint: dtls.fingerprint_sha256,
            },
        );
        Ok((hex_id, answer))
    }

    /// Returns a cloned snapshot of an active session (for inspecting DTLS cert / ICE credentials).
    pub fn get_session(&self, session_id: &str) -> Option<PeerSession> {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    pub fn add_ice_candidate(&self, session_id: &str, candidate: &str) -> Result<()> {
        ensure!(
            !candidate.is_empty() && candidate.len() <= 1024 && !candidate.chars().any(char::is_control),
            "invalid ICE candidate"
        );
        let mut guard = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = guard.get_mut(session_id) else {
            bail!("unknown WebRTC session {session_id:?}");
        };
        if sess.remote_candidates.len() >= 128 {
            sess.remote_candidates.pop_front();
        }
        sess.remote_candidates.push_back(candidate.to_string());
        Ok(())
    }

    pub fn set_state(&self, session_id: &str, state: PeerState) -> Result<()> {
        let mut guard = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = guard.get_mut(session_id) else {
            bail!("unknown WebRTC session {session_id:?}");
        };
        sess.state = state;
        if state == PeerState::Closed {
            guard.remove(session_id);
        }
        Ok(())
    }

    pub fn active_count(&self) -> usize {
        self.peers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Payload for the 1-click "Capture Bug -> PR Comment" workflow in `actions/preview-ios@v2`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BugCapturePayload {
    pub title: String,
    pub description: String,
    pub device: String,
    pub platform: String,
    pub app_bundle_id: String,
    pub preview_url: Option<String>,
    pub dvr_artifact_url: Option<String>,
    pub screenshot_markdown_url: Option<String>,
    pub ax_excerpt: Vec<String>,
    pub recent_errors: Vec<String>,
    pub commit_sha: Option<String>,
}

fn sanitize_md_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            if c == ' ' {
                out.push(' ');
            }
            continue;
        }
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '|' => out.push_str("\\|"),
            '`' => out.push('\''),
            '[' => out.push_str("\\["),
            ']' => out.push_str("\\]"),
            _ => out.push(c),
        }
    }
    out.trim().to_string()
}

fn sanitize_https_url(raw: &str) -> Option<String> {
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = clean.trim();
    if !trimmed.starts_with("https://") || trimmed.len() <= "https://".len() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        match c {
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '[' => out.push_str("%5B"),
            ']' => out.push_str("%5D"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '"' => out.push_str("%22"),
            '\'' => out.push_str("%27"),
            '|' => out.push_str("%7C"),
            '`' => out.push_str("%60"),
            _ => out.push(c),
        }
    }
    Some(out)
}

fn sanitize_code_block(s: &str) -> String {
    s.replace("```", "'''")
}

/// Formats a sanitized GitHub PR comment for 1-click bug capture from a live iOS preview.
pub fn format_pr_bug_comment(p: &BugCapturePayload) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "### DarwinKit Preview Bug Report: {}\n\n",
        sanitize_md_inline(&p.title)
    ));
    if !p.description.trim().is_empty() {
        out.push_str(&format!("{}\n\n", sanitize_md_inline(&p.description)));
    }
    out.push_str("| Field | Value |\n|---|---|\n");
    out.push_str(&format!("| Device | `{}` ({}) |\n", sanitize_md_inline(&p.device), sanitize_md_inline(&p.platform)));
    out.push_str(&format!("| App | `{}` |\n", sanitize_md_inline(&p.app_bundle_id)));
    if let Some(sha) = p.commit_sha.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("| Commit | `{}` |\n", sanitize_md_inline(sha)));
    }
    if let Some(url) = p.preview_url.as_deref().and_then(sanitize_https_url) {
        out.push_str(&format!("| Live Preview | [Open Preview]({url}) |\n"));
    }
    if let Some(dvr) = p.dvr_artifact_url.as_deref().and_then(sanitize_https_url) {
        out.push_str(&format!("| Offline DVR Trace | [Download `darwinkit-trace.html`]({dvr}) |\n"));
    }
    out.push('\n');

    if let Some(img) = p.screenshot_markdown_url.as_deref().and_then(sanitize_https_url) {
        out.push_str(&format!("![Captured iOS Simulator Frame]({img})\n\n"));
    }

    if !p.ax_excerpt.is_empty() {
        out.push_str("<details>\n<summary>Accessibility Tree Snapshot</summary>\n\n```text\n");
        for line in p.ax_excerpt.iter().take(40) {
            out.push_str(&sanitize_code_block(line));
            out.push('\n');
        }
        out.push_str("```\n</details>\n\n");
    }

    if !p.recent_errors.is_empty() {
        out.push_str("<details>\n<summary>Recent Logs &amp; Errors</summary>\n\n```text\n");
        for line in p.recent_errors.iter().take(50) {
            out.push_str(&sanitize_code_block(line));
            out.push('\n');
        }
        out.push_str("```\n</details>\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share_dvr::encode_frm2_delta;

    #[test]
    fn turn_ephemeral_credentials_and_ice_validation() {
        // RFC 2202 test vector #1 for HMAC-SHA1: key = 20x0x0b, data = "Hi There"
        let mac = hmac_sha1(&[0x0bu8; 20], b"Hi There");
        assert_eq!(crate::hex(&mac), "b617318655057264e28bc0b6fb378c8ef146be00");

        let (user, cred) = generate_turn_credentials("s3cr3t", "pr-42", 600, Some(1_700_000_000)).unwrap();
        assert_eq!(user, "1700000600:pr-42");
        assert!(!cred.is_empty());

        let ok = IceServerConfig {
            urls: vec!["turns:turn.example.com:5349?transport=tcp".into()],
            username: Some(user),
            credential: Some(cred),
        };
        assert!(ok.validate().is_ok());
        assert!(IceServerConfig {
            urls: vec!["http://evil.example.com".into()],
            username: None,
            credential: None,
        }
        .validate()
        .is_err());
    }

    #[test]
    fn sdp_offer_answer_session_lifecycle_and_cap() {
        let offer = "v=0\r\n\
            o=- 1 2 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
            a=ice-ufrag:u1234\r\n\
            a=ice-pwd:p1234567890123456789012\r\n\
            a=fingerprint:sha-256 AA:BB:CC:DD\r\n\
            m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n";
        let mgr = WebRtcSessionManager::new(WebRtcConfig::default()).unwrap();
        let (sid, answer) = mgr.accept_offer("iphone-ci", offer, Duration::from_secs(300)).unwrap();
        assert!(answer.contains("a=rtpmap:96 H264/90000"));
        assert!(answer.contains("webrtc-datachannel"));
        assert!(parse_and_validate_sdp(&answer).is_ok());

        // Verify genuine X.509 v3 DER DTLS certificate & exact SHA-256 fingerprint match
        let sess = mgr.get_session(&sid).unwrap();
        let parsed_cert = <x509_cert::Certificate as x509_cert::der::Decode>::from_der(&sess.dtls_cert_der).unwrap();
        assert_eq!(parsed_cert.tbs_certificate.version, x509_cert::Version::V3);
        let expected_fp = Sha256::digest(&sess.dtls_cert_der)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(sess.dtls_fingerprint, expected_fp);
        assert!(answer.contains(&format!("a=fingerprint:sha-256 {expected_fp}")));

        // Second session receives distinct OS CSPRNG credentials
        let (sid2, _) = mgr.accept_offer("iphone-ci", offer, Duration::from_secs(300)).unwrap();
        assert_ne!(sid, sid2);
        mgr.set_state(&sid2, PeerState::Closed).unwrap();

        mgr.add_ice_candidate(&sid, "candidate:1 1 UDP 2122252543 192.0.2.1 54400 typ host")
            .unwrap();
        mgr.set_state(&sid, PeerState::Connected).unwrap();
        assert_eq!(mgr.active_count(), 1);
        mgr.set_state(&sid, PeerState::Closed).unwrap();
        assert_eq!(mgr.active_count(), 0);

        // Malformed SDP rejected
        assert!(mgr.accept_offer("iphone-ci", "v=0\r\n", Duration::from_secs(60)).is_err());
    }

    #[test]
    fn rtp_h264_packetizer_handles_single_nal_and_fua_fragmentation() {
        let mut annex_b = Vec::new();
        // Small SPS NAL (type 7)
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f]);
        // Large IDR slice NAL (type 5, 2500 bytes -> 3 FU-A fragments at MTU 1200)
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        annex_b.extend_from_slice(&vec![0xab; 2500]);

        let mut pktzr = H264RtpPacketizer::new(0x1122_3344, 1200);
        let pkts = pktzr.packetize_access_unit(&annex_b, 90_000);
        assert_eq!(pkts.len(), 4); // 1 single NAL + 3 FU-A
        assert!(!pkts[0].marker);
        assert_eq!(pkts[0].payload[0], 0x67);
        // FU-A start, middle, end flags
        assert_eq!(pkts[1].payload[0] & 0x1f, 28);
        assert_eq!(pkts[1].payload[1], 0x80 | 5);
        assert_eq!(pkts[2].payload[1], 5);
        assert_eq!(pkts[3].payload[1], 0x40 | 5);
        assert!(pkts[3].marker);
        let wire = pkts[3].to_bytes();
        assert_eq!(wire[0], 0x80);
        assert_eq!(wire[1], 0x80 | H264_PAYLOAD_TYPE);
    }

    #[test]
    fn webrtc_pipeline_consumes_frm2_dirty_rects_and_formats_pr_bug_comment() {
        let (w, h) = (64u32, 64u32);
        let bgra1 = vec![0x30u8; (w * h * 4) as usize];
        let mut bgra2 = bgra1.clone();
        for y in 8..16usize {
            for x in 8..16usize {
                let o = (y * w as usize + x) * 4;
                bgra2[o..o + 4].copy_from_slice(&[0x10, 0xe0, 0x40, 0xff]);
            }
        }
        let p1 = encode_frm2_delta(None, &bgra1, w, h, 1, 10_000_000).unwrap();
        let p2 = encode_frm2_delta(Some(&bgra1), &bgra2, w, h, 2, 26_000_000).unwrap();

        let mut pipe = WebRtcVideoPipeline::new(0xdead_beef, DEFAULT_RTP_MTU);
        let f1 = pipe.ingest_packet(&p1).unwrap();
        assert!(f1.is_keyframe);
        assert!(!f1.rtp_packets.is_empty());
        let f2 = pipe.ingest_packet(&p2).unwrap();
        assert_eq!(f2.dirty_rects, vec![DirtyRect { x: 8, y: 8, w: 8, h: 8 }]);
        assert!(!f2.rtp_packets.is_empty());
        // Monotonic RTP 90 kHz timestamp must advance across timestamp-less 28-byte FRM2 frames
        assert!(
            f2.rtp_packets[0].timestamp_90khz > f1.rtp_packets[0].timestamp_90khz,
            "expected monotonic 90kHz timestamp advance on FRM2 frames"
        );

        let md = format_pr_bug_comment(&BugCapturePayload {
            title: "Button overlaps <script>alert(1)</script>".into(),
            description: "Tapped Checkout and spinner froze".into(),
            device: "iPhone 16 Pro".into(),
            platform: "ios".into(),
            app_bundle_id: "com.example.Shop".into(),
            preview_url: Some("https://preview.example.com/s/abc".into()),
            dvr_artifact_url: Some("https://github.com/ios-linux/darwinkit/actions/runs/1".into()),
            screenshot_markdown_url: None,
            ax_excerpt: vec!["@e1 button \"Checkout\" ```break```".into()],
            recent_errors: vec!["HTTP 500 /api/checkout".into()],
            commit_sha: Some("abcdef1".into()),
        });
        assert!(md.contains("DarwinKit Preview Bug Report"));
        assert!(!md.contains("<script>"));
        assert!(md.contains("'''break'''"));
        assert!(md.contains("darwinkit-trace.html"));
    }
}
