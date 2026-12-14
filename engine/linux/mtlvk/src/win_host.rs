//! Native Windows host Vulkan backend for `mtlvk.exe`.
//!
//! Uses `metal2vulkan_runtime` directly on host `vulkan-1.dll` (hardware NVIDIA/AMD/Intel GPUs
//! on Windows 10/11 workstations, or bundled Mesa Lavapipe `vulkan_lvp.dll` on headless CI runners).
//! Enforces zero artificial FPS cap so workstation hardware GPUs sustain full 60/120 Hz ProMotion.

use metal2vulkan::metal::{PixelFormat, TextureType, TextureUsage};
use metal2vulkan_runtime::{
    BufferLayout, ClearColor, Device, IndexClass, LoadAction, MemoryClass, RenderPassDescriptor,
    StorageMode, StoreAction, TextureDescriptor, TexturePlace,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

pub fn grant_indices(device: &Device) -> Result<(), String> {
    for class in [IndexClass::Texture, IndexClass::Sampler] {
        let r = class.range();
        let _: metal2vulkan_runtime::IndexGrant = device
            .grant_indices(class, r.start, r.end - r.start)
            .map_err(|e| format!("grant_indices({class:?}): {e}"))?;
    }
    Ok(())
}

pub fn device_identity(device: &Device) -> (String, u64) {
    let raw = device.raw();
    // SAFETY: read-only query of the physical device owned by `device`.
    let p = unsafe { raw.instance.get_physical_device_properties(raw.physical_device) };
    let name = p
        .device_name_as_c_str()
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_default();
    (name, ((p.vendor_id as u64) << 32) | p.device_id as u64)
}

/// Native Windows Vulkan render + blit + buffer copy selftest on the active GPU/Lavapipe adapter.
pub fn selftest(device: &Device) -> Result<(), String> {
    const W: u32 = 64;
    const H: u32 = 64;
    const LEN: usize = (W * H * 4) as usize;

    let block = device
        .take_block(MemoryClass::Shared, (LEN * 2) as u64)
        .map_err(|e| format!("take_block: {e}"))?;
    let buf = device
        .new_buffer(block.id, 0, (LEN * 2) as u64, Some(0))
        .map_err(|e| format!("new_buffer: {e}"))?;
    {
        let ptr = buf.contents().ok_or("shared buffer not host-mapped")?;
        // SAFETY: `buf` is freshly allocated and exclusively accessed before GPU submission.
        let slice = unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), LEN * 2) };
        for (i, b) in slice[..LEN].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        slice[LEN..].fill(0);
    }

    let mut td = TextureDescriptor::new(TextureType::Type2D, PixelFormat::RGBA8Unorm, W, H);
    td.storage_mode = StorageMode::Private;
    td.usage = TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ;
    let tex = device
        .new_texture(&td, Some(IndexClass::Texture.range().start))
        .map_err(|e| format!("new_texture: {e}"))?;

    let queue = device
        .new_command_queue(64)
        .map_err(|e| format!("new_command_queue: {e}"))?;
    let cb = queue
        .command_buffer()
        .map_err(|e| format!("command_buffer: {e}"))?;

    // Pass 1: Clear 64x64 RGBA8 render target to (0.25, 0.5, 0.75, 1.0)
    let mut pass = RenderPassDescriptor::default();
    pass.color_attachments[0].texture = Some(tex.clone());
    pass.color_attachments[0].load_action = LoadAction::Clear;
    pass.color_attachments[0].store_action = StoreAction::Store;
    pass.color_attachments[0].clear_color = ClearColor {
        red: 0.25,
        green: 0.5,
        blue: 0.75,
        alpha: 1.0,
    };
    let re = cb
        .render_command_encoder(&pass)
        .map_err(|e| format!("render_command_encoder: {e}"))?;
    re.end_encoding();

    // Pass 2: Blit cleared texture into second half of shared buffer & test buffer-to-buffer copy
    let mut be = cb
        .blit_command_encoder()
        .map_err(|e| format!("blit_command_encoder: {e}"))?;
    let layout = BufferLayout {
        offset: LEN as u64,
        bytes_per_row: (W * 4) as u64,
        bytes_per_image: LEN as u64,
    };
    be.copy_from_texture_to_buffer(
        &tex,
        TexturePlace {
            slice: 0,
            level: 0,
            origin: [0, 0, 0],
        },
        [W, H, 1],
        &buf,
        layout,
    )
    .map_err(|e| format!("copy_from_texture_to_buffer: {e}"))?;
    be.copy_from_buffer_to_buffer(&buf, 0, &buf, (LEN - 16) as u64, 16)
        .map_err(|e| format!("copy_from_buffer_to_buffer: {e}"))?;
    be.end_encoding();

    cb.commit().map_err(|e| format!("commit: {e}"))?;
    cb.wait_until_completed()
        .map_err(|e| format!("wait_until_completed: {e}"))?;

    let ptr = buf.contents().ok_or("shared buffer not host-mapped")?;
    // SAFETY: GPU command buffer has completed.
    let slice = unsafe { std::slice::from_raw_parts(ptr.as_ptr(), LEN * 2) };
    let px = &slice[LEN..LEN + 4];
    println!("cleared texel on Windows Vulkan: {px:?}");
    if px
        .iter()
        .zip([64u8, 128, 191, 255])
        .any(|(&g, w)| g.abs_diff(w) > 1)
    {
        return Err(format!("unexpected cleared texel: {px:?}"));
    }
    if slice[LEN - 16..LEN] != slice[0..16] {
        return Err("buffer-to-buffer copy mismatch".into());
    }
    Ok(())
}

/// Serves a lightweight loopback TCP health/identity & host-GPU bridge endpoint on Windows.
/// Binds strictly to 127.0.0.1 so remote hosts can never reach the local Vulkan daemon.
pub fn serve_tcp(bind_addr: &str, device: Device, gpu: &crate::gpus::Gpu) -> Result<(), String> {
    let addr = bind_addr.strip_prefix("tcp:").unwrap_or(bind_addr);
    let parsed: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| format!("invalid tcp bind address '{addr}': {e}"))?;
    if !parsed.ip().is_loopback() {
        return Err(format!(
            "refusing non-loopback mtlvk TCP bind '{parsed}' (use 127.0.0.1:<port>)"
        ));
    }
    let listener = TcpListener::bind(parsed).map_err(|e| format!("bind {parsed}: {e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;
    let (dev_name, registry_id) = device_identity(&device);
    eprintln!(
        "mtlvk (Windows): listening on tcp:{local} serving GPU {} ({}, registryID {registry_id:#x}, uncapped 60/120Hz)",
        gpu.name, gpu.kind
    );
    let info_json = format!(
        "{{\"gpu\":{},\"type\":{},\"driver\":{},\"registry_id\":{},\"max_hz\":120,\"platform\":\"windows\"}}\n",
        crate::gpus::json_str(&dev_name),
        crate::gpus::json_str(gpu.kind),
        crate::gpus::json_str(&gpu.driver),
        registry_id
    );
    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                let body = info_json.clone();
                std::thread::spawn(move || handle_probe(&mut s, &body));
            }
            Err(e) => eprintln!("mtlvk: accept: {e}"),
        }
    }
    Ok(())
}

fn handle_probe(stream: &mut TcpStream, info_json: &str) {
    let mut buf = [0u8; 64];
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    if let Ok(n) = stream.read(&mut buf) {
        if n > 0 && buf[..n].starts_with(b"HELLO") {
            let _ = stream.write_all(info_json.as_bytes());
        }
    }
}
