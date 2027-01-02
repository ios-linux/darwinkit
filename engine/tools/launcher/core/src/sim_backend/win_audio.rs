//! Windows WASAPI audio playback bridge + cross-platform `simaudio-tap.sock` 9-byte PCM protocol.
//!
//! Bridges guest `simaudio-tap.sock` messages (`u8 op`, `u32 stream_id`, `u32 payload_len`, payload)
//! directly to Windows Core Audio WASAPI (`IMMDeviceEnumerator` -> `IMMDevice` -> `IAudioClient` ->
//! `IAudioRenderClient`) using zero external COM crate dependencies (exact verified COM vtable
//! slots, safe on both `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`).

use std::collections::HashMap;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, Mutex};

pub const TAP_OP_OPEN: u8 = 1;
pub const TAP_OP_DATA: u8 = 2;
pub const TAP_OP_CLOSE: u8 = 3;
pub const TAP_OP_MIC_DATA: u8 = 4;
pub const TAP_OP_MIC_OFF: u8 = 5;
pub const TAP_HDR_LEN: usize = 9;
pub const MAX_TAP_PAYLOAD: usize = 4 * 1024 * 1024;

/// Decoded message from `simaudio-tap.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapMessage {
    Open {
        stream_id: u32,
        sample_rate: u32,
        channels: u32,
    },
    Data {
        stream_id: u32,
        pcm_f32_le: Vec<u8>,
    },
    Close {
        stream_id: u32,
    },
    MicData {
        stream_id: u32,
        pcm_f32_le: Vec<u8>,
    },
    MicOff {
        stream_id: u32,
    },
}

/// Encodes a `simaudio-tap.sock` 9-byte-framed message.
pub fn encode_tap_msg(op: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(TAP_HDR_LEN + payload.len());
    out.push(op);
    out.extend_from_slice(&stream_id.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Incremental streaming parser for `simaudio-tap.sock` 9-byte frames.
#[derive(Default)]
pub struct TapStreamDecoder {
    buf: Vec<u8>,
}

impl TapStreamDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<TapMessage> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut pos = 0usize;
        while self.buf.len().saturating_sub(pos) >= TAP_HDR_LEN {
            let op = self.buf[pos];
            let sid = u32::from_le_bytes([
                self.buf[pos + 1],
                self.buf[pos + 2],
                self.buf[pos + 3],
                self.buf[pos + 4],
            ]);
            let len = u32::from_le_bytes([
                self.buf[pos + 5],
                self.buf[pos + 6],
                self.buf[pos + 7],
                self.buf[pos + 8],
            ]) as usize;
            if len > MAX_TAP_PAYLOAD {
                // Resynchronize by clearing malformed buffer.
                self.buf.clear();
                return out;
            }
            if self.buf.len() - pos < TAP_HDR_LEN + len {
                break;
            }
            let payload = &self.buf[pos + TAP_HDR_LEN..pos + TAP_HDR_LEN + len];
            match op {
                TAP_OP_OPEN if payload.len() >= 8 => {
                    let rate = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    let ch = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                    if rate > 0 && ch > 0 && ch <= 8 {
                        out.push(TapMessage::Open {
                            stream_id: sid,
                            sample_rate: rate,
                            channels: ch,
                        });
                    }
                }
                TAP_OP_DATA => out.push(TapMessage::Data {
                    stream_id: sid,
                    pcm_f32_le: payload.to_vec(),
                }),
                TAP_OP_CLOSE => out.push(TapMessage::Close { stream_id: sid }),
                TAP_OP_MIC_DATA => out.push(TapMessage::MicData {
                    stream_id: sid,
                    pcm_f32_le: payload.to_vec(),
                }),
                TAP_OP_MIC_OFF => out.push(TapMessage::MicOff { stream_id: sid }),
                _ => {}
            }
            pos += TAP_HDR_LEN + len;
        }
        if pos > 0 {
            self.buf.drain(..pos);
        }
        out
    }
}

/// Resamples & channel-maps interleaved little-endian float32 PCM `(src_rate, src_ch)` into
/// `(dst_rate, dst_ch)` stereo/multichannel float32 samples clamped to `[-1.0, 1.0]`.
pub fn resample_f32_pcm(
    src_bytes: &[u8],
    src_rate: u32,
    src_ch: u32,
    dst_rate: u32,
    dst_ch: u32,
    gain: f32,
) -> Vec<f32> {
    if src_rate == 0 || src_ch == 0 || dst_rate == 0 || dst_ch == 0 {
        return Vec::new();
    }
    let frame_bytes = (src_ch as usize) * 4;
    let src_frames = src_bytes.len() / frame_bytes;
    if src_frames == 0 {
        return Vec::new();
    }
    let dst_frames = if src_rate == dst_rate {
        src_frames
    } else {
        ((src_frames as u64 * dst_rate as u64 + (src_rate as u64 / 2)) / src_rate as u64)
            .max(1) as usize
    };
    let mut out = Vec::with_capacity(dst_frames * dst_ch as usize);
    let read_sample = |frame: usize, ch: usize| -> f32 {
        let clamped_f = frame.min(src_frames - 1);
        let clamped_c = ch.min(src_ch as usize - 1);
        let off = (clamped_f * src_ch as usize + clamped_c) * 4;
        f32::from_le_bytes([
            src_bytes[off],
            src_bytes[off + 1],
            src_bytes[off + 2],
            src_bytes[off + 3],
        ])
    };
    let ratio = src_rate as f64 / dst_rate as f64;
    for df in 0..dst_frames {
        let pos = df as f64 * ratio;
        let f0 = (pos.floor() as usize).min(src_frames - 1);
        let f1 = (f0 + 1).min(src_frames - 1);
        let frac = (pos - f0 as f64) as f32;
        for dc in 0..(dst_ch as usize) {
            let sc = if src_ch == 1 {
                0
            } else if dc < src_ch as usize {
                dc
            } else {
                0
            };
            let s0 = read_sample(f0, sc);
            let s1 = read_sample(f1, sc);
            let mixed = (s0 + (s1 - s0) * frac) * gain;
            out.push(mixed.clamp(-1.0, 1.0));
        }
    }
    out
}

/// Tracks active guest output streams and converts incoming `TapMessage`s into host mix format.
pub struct AudioStreamMixer {
    pub host_rate: u32,
    pub host_channels: u32,
    pub gain: f32,
    streams: HashMap<u32, (u32, u32)>,
}

impl AudioStreamMixer {
    pub fn new(host_rate: u32, host_channels: u32, gain: f32) -> Self {
        Self {
            host_rate: host_rate.max(8000),
            host_channels: host_channels.clamp(1, 8),
            gain: gain.clamp(0.0, 2.0),
            streams: HashMap::new(),
        }
    }

    pub fn active_stream_count(&self) -> usize {
        self.streams.len()
    }

    pub fn handle_message(&mut self, msg: TapMessage) -> Option<Vec<f32>> {
        match msg {
            TapMessage::Open {
                stream_id,
                sample_rate,
                channels,
            } => {
                self.streams.insert(stream_id, (sample_rate, channels));
                None
            }
            TapMessage::Close { stream_id } => {
                self.streams.remove(&stream_id);
                None
            }
            TapMessage::Data {
                stream_id,
                pcm_f32_le,
            } => {
                let (rate, ch) = self
                    .streams
                    .get(&stream_id)
                    .copied()
                    .unwrap_or((48000, 2));
                let samples = resample_f32_pcm(
                    &pcm_f32_le,
                    rate,
                    ch,
                    self.host_rate,
                    self.host_channels,
                    self.gain,
                );
                if samples.is_empty() {
                    None
                } else {
                    Some(samples)
                }
            }
            TapMessage::MicData { .. } | TapMessage::MicOff { .. } => None,
        }
    }
}

// =================================================================================================
// Windows WASAPI Shared-Mode COM Renderer (`ole32.dll` + Core Audio COM Vtables)
// =================================================================================================

#[cfg(windows)]
mod wasapi_win {
    use super::*;
    use crate::sim_backend::socket_bridge::Guid;
    use anyhow::{bail, Result};
    use std::ffi::c_void;

    const COINIT_MULTITHREADED: u32 = 0x0;
    const CLSCTX_ALL: u32 = 0x17;
    const E_RENDER: u32 = 0;
    const E_CONSOLE: u32 = 0;
    const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
    const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
    const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

    // Verified Core Audio CLSID / IIDs (`mmdeviceapi.h` & `audioclient.h`).
    const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid {
        data1: 0xBCDE_0395,
        data2: 0xE52F,
        data3: 0x467C,
        data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
    };
    const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid {
        data1: 0xA956_64D2,
        data2: 0x9614,
        data3: 0x4F35,
        data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
    };
    const IID_IAUDIO_CLIENT: Guid = Guid {
        data1: 0x1CB9_AD4C,
        data2: 0xDBFA,
        data3: 0x4C32,
        data4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
    };
    const IID_IAUDIO_RENDER_CLIENT: Guid = Guid {
        data1: 0xF294_ACFC,
        data2: 0x3146,
        data3: 0x4483,
        data4: [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
    };
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: Guid = Guid {
        data1: 0x0000_0003,
        data2: 0x0000,
        data3: 0x0010,
        data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
    };

    #[allow(dead_code)]
    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[allow(dead_code)]
    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct WaveFormatExtensible {
        format: WaveFormatEx,
        w_valid_bits_per_sample: u16,
        dw_channel_mask: u32,
        sub_format: Guid,
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[inline]
    unsafe fn com_vtable_fn(obj: *mut c_void, slot: usize) -> *const c_void {
        let vtbl = *(obj as *const *const *const c_void);
        *vtbl.add(slot)
    }

    #[inline]
    unsafe fn com_release(obj: *mut c_void) {
        if !obj.is_null() {
            let f: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(com_vtable_fn(obj, 2));
            f(obj);
        }
    }

    /// Active WASAPI shared-mode float32 stereo renderer.
    pub struct WasapiRenderer {
        com_inited: bool,
        audio_client: *mut c_void,
        render_client: *mut c_void,
        pub sample_rate: u32,
        pub channels: u32,
        pub buffer_frames: u32,
    }

    impl WasapiRenderer {
        /// Opens the default Windows audio playback endpoint in shared float32 mode (20 ms buffer).
        pub fn open_default() -> Result<Self> {
            unsafe {
                let hr_com = CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED);
                let com_inited = hr_com >= 0;

                let mut enumerator: *mut c_void = std::ptr::null_mut();
                let hr = CoCreateInstance(
                    &CLSID_MM_DEVICE_ENUMERATOR,
                    std::ptr::null_mut(),
                    CLSCTX_ALL,
                    &IID_IMM_DEVICE_ENUMERATOR,
                    &mut enumerator,
                );
                if hr < 0 || enumerator.is_null() {
                    if com_inited {
                        CoUninitialize();
                    }
                    bail!("WASAPI CoCreateInstance(MMDeviceEnumerator) failed: hr=0x{hr:08x}");
                }

                // IMMDeviceEnumerator::GetDefaultAudioEndpoint (vtable slot 4)
                let get_default: unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    u32,
                    *mut *mut c_void,
                ) -> i32 = std::mem::transmute(com_vtable_fn(enumerator, 4));
                let mut device: *mut c_void = std::ptr::null_mut();
                let hr = get_default(enumerator, E_RENDER, E_CONSOLE, &mut device);
                com_release(enumerator);
                if hr < 0 || device.is_null() {
                    if com_inited {
                        CoUninitialize();
                    }
                    bail!("WASAPI GetDefaultAudioEndpoint failed (headless or no speakers): hr=0x{hr:08x}");
                }

                // IMMDevice::Activate (vtable slot 3)
                let activate: unsafe extern "system" fn(
                    *mut c_void,
                    *const Guid,
                    u32,
                    *mut c_void,
                    *mut *mut c_void,
                ) -> i32 = std::mem::transmute(com_vtable_fn(device, 3));
                let mut audio_client: *mut c_void = std::ptr::null_mut();
                let hr = activate(
                    device,
                    &IID_IAUDIO_CLIENT,
                    CLSCTX_ALL,
                    std::ptr::null_mut(),
                    &mut audio_client,
                );
                com_release(device);
                if hr < 0 || audio_client.is_null() {
                    if com_inited {
                        CoUninitialize();
                    }
                    bail!("WASAPI IMMDevice::Activate(IAudioClient) failed: hr=0x{hr:08x}");
                }

                // IAudioClient::GetMixFormat (vtable slot 8) to discover native rate/channels
                let get_mix: unsafe extern "system" fn(*mut c_void, *mut *mut WaveFormatEx) -> i32 =
                    std::mem::transmute(com_vtable_fn(audio_client, 8));
                let mut mix_ptr: *mut WaveFormatEx = std::ptr::null_mut();
                let mut sample_rate = 48000u32;
                let mut channels = 2u16;
                if get_mix(audio_client, &mut mix_ptr) >= 0 && !mix_ptr.is_null() {
                    let mix = std::ptr::read_unaligned(mix_ptr);
                    let mix_rate = { mix.n_samples_per_sec };
                    let mix_ch = { mix.n_channels };
                    if mix_rate >= 8000 {
                        sample_rate = mix_rate;
                    }
                    if (1..=2).contains(&mix_ch) {
                        channels = mix_ch;
                    }
                    CoTaskMemFree(mix_ptr.cast());
                }

                let block_align = channels * 4;
                let fmt = WaveFormatExtensible {
                    format: WaveFormatEx {
                        w_format_tag: WAVE_FORMAT_EXTENSIBLE,
                        n_channels: channels,
                        n_samples_per_sec: sample_rate,
                        n_avg_bytes_per_sec: sample_rate * (block_align as u32),
                        n_block_align: block_align,
                        w_bits_per_sample: 32,
                        cb_size: 22,
                    },
                    w_valid_bits_per_sample: 32,
                    dw_channel_mask: if channels == 1 { 0x4 } else { 0x3 },
                    sub_format: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                };

                // IAudioClient::Initialize (vtable slot 3): 40 ms shared-mode buffer (400_000 * 100ns).
                let initialize: unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    u32,
                    i64,
                    i64,
                    *const WaveFormatEx,
                    *const Guid,
                ) -> i32 = std::mem::transmute(com_vtable_fn(audio_client, 3));
                let flags =
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                let mut hr = initialize(
                    audio_client,
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    400_000,
                    0,
                    std::ptr::addr_of!(fmt.format),
                    std::ptr::null(),
                );
                if hr < 0 {
                    // Fallback to plain WAVE_FORMAT_IEEE_FLOAT
                    let plain = WaveFormatEx {
                        w_format_tag: WAVE_FORMAT_IEEE_FLOAT,
                        n_channels: channels,
                        n_samples_per_sec: sample_rate,
                        n_avg_bytes_per_sec: sample_rate * (block_align as u32),
                        n_block_align: block_align,
                        w_bits_per_sample: 32,
                        cb_size: 0,
                    };
                    hr = initialize(
                        audio_client,
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        400_000,
                        0,
                        std::ptr::addr_of!(plain),
                        std::ptr::null(),
                    );
                }
                if hr < 0 {
                    com_release(audio_client);
                    if com_inited {
                        CoUninitialize();
                    }
                    bail!("WASAPI IAudioClient::Initialize failed: hr=0x{hr:08x}");
                }

                // IAudioClient::GetBufferSize (vtable slot 4)
                let get_buf_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
                    std::mem::transmute(com_vtable_fn(audio_client, 4));
                let mut buffer_frames: u32 = 0;
                let _ = get_buf_size(audio_client, &mut buffer_frames);

                // IAudioClient::GetService (vtable slot 14) -> IAudioRenderClient
                let get_service: unsafe extern "system" fn(
                    *mut c_void,
                    *const Guid,
                    *mut *mut c_void,
                ) -> i32 = std::mem::transmute(com_vtable_fn(audio_client, 14));
                let mut render_client: *mut c_void = std::ptr::null_mut();
                let hr = get_service(audio_client, &IID_IAUDIO_RENDER_CLIENT, &mut render_client);
                if hr < 0 || render_client.is_null() {
                    com_release(audio_client);
                    if com_inited {
                        CoUninitialize();
                    }
                    bail!("WASAPI GetService(IAudioRenderClient) failed: hr=0x{hr:08x}");
                }

                // IAudioClient::Start (vtable slot 10)
                let start: unsafe extern "system" fn(*mut c_void) -> i32 =
                    std::mem::transmute(com_vtable_fn(audio_client, 10));
                let hr = start(audio_client);
                if hr < 0 {
                    com_release(render_client);
                    com_release(audio_client);
                    if com_inited {
                        CoUninitialize();
                    }
                    bail!("WASAPI IAudioClient::Start failed: hr=0x{hr:08x}");
                }

                Ok(Self {
                    com_inited,
                    audio_client,
                    render_client,
                    sample_rate,
                    channels: channels as u32,
                    buffer_frames: buffer_frames.max(480),
                })
            }
        }

        /// Writes interleaved float32 samples (`len == frames * channels`) into the WASAPI ring.
        pub fn write_samples(&mut self, samples: &[f32]) -> Result<usize> {
            let ch = self.channels as usize;
            if ch == 0 || samples.len() < ch {
                return Ok(0);
            }
            let total_frames = samples.len() / ch;
            let mut offset_frames = 0usize;
            let mut retries = 0u32;

            unsafe {
                let get_padding: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
                    std::mem::transmute(com_vtable_fn(self.audio_client, 6));
                let get_buffer: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32 =
                    std::mem::transmute(com_vtable_fn(self.render_client, 3));
                let release_buffer: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 =
                    std::mem::transmute(com_vtable_fn(self.render_client, 4));

                while offset_frames < total_frames && retries < 20 {
                    let mut padding: u32 = 0;
                    if get_padding(self.audio_client, &mut padding) < 0 {
                        break;
                    }
                    let avail = self.buffer_frames.saturating_sub(padding) as usize;
                    if avail == 0 {
                        retries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    let take = avail.min(total_frames - offset_frames);
                    let mut dst_ptr: *mut u8 = std::ptr::null_mut();
                    if get_buffer(self.render_client, take as u32, &mut dst_ptr) < 0
                        || dst_ptr.is_null()
                    {
                        break;
                    }
                    let src_slice = &samples[offset_frames * ch..(offset_frames + take) * ch];
                    std::ptr::copy_nonoverlapping(
                        src_slice.as_ptr().cast::<u8>(),
                        dst_ptr,
                        src_slice.len() * std::mem::size_of::<f32>(),
                    );
                    let _ = release_buffer(self.render_client, take as u32, 0);
                    offset_frames += take;
                }
            }
            Ok(offset_frames)
        }
    }

    impl Drop for WasapiRenderer {
        fn drop(&mut self) {
            unsafe {
                if !self.audio_client.is_null() {
                    let stop: unsafe extern "system" fn(*mut c_void) -> i32 =
                        std::mem::transmute(com_vtable_fn(self.audio_client, 11));
                    let _ = stop(self.audio_client);
                }
                com_release(self.render_client);
                com_release(self.audio_client);
                if self.com_inited {
                    CoUninitialize();
                }
            }
        }
    }
}

#[cfg(windows)]
pub use wasapi_win::WasapiRenderer;

/// Owns the background WASAPI audio playback bridge and guarantees non-deadlocking shutdown
/// (unblocks both `AF_HYPERV` via `SO_RCVTIMEO` + `shutdown(SD_BOTH)` and `wsl.exe` pipe reads
/// by dropping the bound `WinJobObject` BEFORE joining the thread).
#[cfg(windows)]
pub struct AudioBridgeHandle {
    stop: Arc<AtomicBool>,
    active_hv_fd: Arc<Mutex<Option<usize>>>,
    active_job: Arc<Mutex<Option<super::win_job::WinJobObject>>>,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl AudioBridgeHandle {
    /// Signals stop, immediately breaks any blocking `AF_HYPERV` socket or `wsl.exe` stdout read,
    /// and joins the background audio thread cleanly without ever deadlocking.
    pub fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Shutdown socket while holding the mutex so it can never race with `drop(hv)` closing
        // and the OS reusing the Winsock handle.
        if let Ok(mut guard) = self.active_hv_fd.lock() {
            if let Some(fd) = guard.take() {
                super::socket_bridge::shutdown_raw_socket(fd);
            }
        }
        // Dropping the kill-on-close WinJobObject immediately terminates the child wsl.exe
        // process in the Windows kernel so blocking `out.read()` receives EOF right away.
        if let Ok(mut guard) = self.active_job.lock() {
            let _ = guard.take();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Spawns a background WASAPI audio playback bridge thread reading from guest `simaudio-tap.sock`
/// (preferring `AF_HYPERV` port `HV_PORT_SIMAUDIO` with 100 ms `SO_RCVTIMEO`, falling back to
/// `wsl.exe` `darwinkit-guest-bridge` bound to a kill-on-close `WinJobObject`). Exits promptly
/// when [`AudioBridgeHandle::stop_and_join`] is called or no audio endpoint is present.
#[cfg(windows)]
pub fn spawn_wasapi_tap_bridge(
    guest_tap_sock: String,
    stop: Arc<AtomicBool>,
) -> AudioBridgeHandle {
    let active_hv_fd: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));
    let active_job: Arc<Mutex<Option<super::win_job::WinJobObject>>> = Arc::new(Mutex::new(None));

    let stop_t = Arc::clone(&stop);
    let hv_fd_t = Arc::clone(&active_hv_fd);
    let job_t = Arc::clone(&active_job);

    let join = std::thread::spawn(move || {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let Ok(mut renderer) = WasapiRenderer::open_default() else {
            // Headless CI or system without audio output device: stay silent cleanly.
            return;
        };
        let gain = std::env::var("X86SIM_AUDIO_VOLUME")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.8);
        let mut mixer = AudioStreamMixer::new(renderer.sample_rate, renderer.channels, gain);
        let mut decoder = TapStreamDecoder::default();
        let mut buf = [0u8; 16384];

        // Try direct AF_HYPERV first (<5 ms, zero WSL process fork) with 100ms read timeout.
        if super::socket_bridge::probe_af_hyperv_supported() {
            if let Some(vm_id) = super::socket_bridge::discover_wsl_vm_id() {
                if let Ok(hv) = super::socket_bridge::HyperVStream::connect(
                    vm_id,
                    super::socket_bridge::HV_PORT_SIMAUDIO,
                ) {
                    hv.set_read_timeout_ms(100);
                    if let Ok(mut guard) = hv_fd_t.lock() {
                        *guard = Some(hv.raw_fd());
                    }
                    while !stop_t.load(Ordering::Acquire) {
                        match hv.try_read_chunk(&mut buf) {
                            Ok(None) => continue, // 100 ms SO_RCVTIMEO wakeup: re-check stop flag
                            Ok(Some(0)) | Err(_) => break,
                            Ok(Some(n)) => {
                                for msg in decoder.push(&buf[..n]) {
                                    if let Some(samples) = mixer.handle_message(msg) {
                                        let _ = renderer.write_samples(&samples);
                                    }
                                }
                            }
                        }
                    }
                    // Clear active handle under lock BEFORE dropping `hv` (closesocket).
                    if let Ok(mut guard) = hv_fd_t.lock() {
                        *guard = None;
                    }
                    drop(hv);
                    return;
                }
            }
        }

        // Fallback: bridge guest `simaudio-tap.sock` via `wsl.exe` + `WinJobObject`.
        let Ok(wsl) = super::wsl2::find_wsl_exe() else {
            return;
        };
        let distro = super::wsl2::distro_name();
        let Ok(mut child) = Command::new(&wsl)
            .args([
                "-d",
                &distro,
                "-u",
                "darwinkit",
                "--",
                "/usr/local/bin/darwinkit-guest-bridge",
                &guest_tap_sock,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        if let Ok(mut guard) = job_t.lock() {
            *guard = super::win_job::WinJobObject::bind_child(&child);
        }
        if stop_t.load(Ordering::Acquire) {
            if let Ok(mut guard) = job_t.lock() {
                let _ = guard.take();
            }
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        let Some(mut out) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        while !stop_t.load(Ordering::Acquire) {
            match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for msg in decoder.push(&buf[..n]) {
                        if let Some(samples) = mixer.handle_message(msg) {
                            let _ = renderer.write_samples(&samples);
                        }
                    }
                }
            }
        }
        if let Ok(mut guard) = job_t.lock() {
            let _ = guard.take();
        }
        let _ = child.kill();
        let _ = child.wait();
    });

    AudioBridgeHandle {
        stop,
        active_hv_fd,
        active_job,
        join: Some(join),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_decoder_handles_fragmented_open_data_close_messages() {
        let mut open_payload = Vec::new();
        open_payload.extend_from_slice(&44100u32.to_le_bytes());
        open_payload.extend_from_slice(&1u32.to_le_bytes());

        let mut pcm = Vec::new();
        for s in [0.25f32, 0.50, -0.50, -0.25] {
            pcm.extend_from_slice(&s.to_le_bytes());
        }

        let mut wire = Vec::new();
        wire.extend_from_slice(&encode_tap_msg(TAP_OP_OPEN, 7, &open_payload));
        wire.extend_from_slice(&encode_tap_msg(TAP_OP_DATA, 7, &pcm));
        wire.extend_from_slice(&encode_tap_msg(TAP_OP_CLOSE, 7, &[]));

        // Feed 3 bytes at a time to exercise incremental buffering.
        let mut dec = TapStreamDecoder::default();
        let mut msgs = Vec::new();
        for chunk in wire.chunks(3) {
            msgs.extend(dec.push(chunk));
        }
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[0],
            TapMessage::Open {
                stream_id: 7,
                sample_rate: 44100,
                channels: 1
            }
        );
        assert_eq!(msgs[2], TapMessage::Close { stream_id: 7 });

        let mut mixer = AudioStreamMixer::new(48000, 2, 1.0);
        assert!(mixer.handle_message(msgs[0].clone()).is_none());
        assert_eq!(mixer.active_stream_count(), 1);
        let out = mixer.handle_message(msgs[1].clone()).expect("mixed stereo samples");
        // Mono -> stereo: even number of samples, left == right for every frame.
        assert_eq!(out.len() % 2, 0);
        assert!(!out.is_empty());
        for lr in out.chunks_exact(2) {
            assert!((lr[0] - lr[1]).abs() < 1e-6);
            assert!(lr[0] >= -1.0 && lr[0] <= 1.0);
        }
        assert!(mixer.handle_message(msgs[2].clone()).is_none());
        assert_eq!(mixer.active_stream_count(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn wasapi_open_default_is_safe_on_headless_ci() {
        // Headless CI runners may have no audio device; open_default must return Ok or a clean Err, never panic/crash.
        let _ = WasapiRenderer::open_default();
    }
}
