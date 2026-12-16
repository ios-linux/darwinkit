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
use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc};

#[allow(dead_code)]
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

/// Native Windows direct-Vulkan (`ash`) buffer fill + copy selftest.
/// Exercises real host `vulkan-1.dll` + active ICD (including headless CI Windows Mesa Lavapipe
/// whose software feature floor may omit optional workstation extensions required by
/// `metal2vulkan-runtime`).
pub fn selftest_vulkan_ash() -> Result<(), String> {
    use ash::vk;
    crate::gpus::prepare_loader(true);
    let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("load vulkan-1.dll: {e}"))?;
    let app_info = vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 1, 0));
    let inst_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&inst_ci, None) }
        .map_err(|e| format!("vkCreateInstance: {e}"))?;

    let phys_list = unsafe { instance.enumerate_physical_devices() }
        .map_err(|e| format!("vkEnumeratePhysicalDevices: {e}"))?;
    let phys = *phys_list
        .first()
        .ok_or_else(|| "no Vulkan physical device found".to_string())?;
    let props = unsafe { instance.get_physical_device_properties(phys) };
    let dev_name = props
        .device_name_as_c_str()
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_default();

    let q_families = unsafe { instance.get_physical_device_queue_family_properties(phys) };
    let q_idx = q_families
        .iter()
        .position(|q| q.queue_flags.contains(vk::QueueFlags::TRANSFER) || q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
        .ok_or_else(|| "no transfer/graphics Vulkan queue family".to_string())? as u32;

    let priorities = [1.0f32];
    let q_ci = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(q_idx)
        .queue_priorities(&priorities)];
    let dev_ci = vk::DeviceCreateInfo::default().queue_create_infos(&q_ci);
    let device = unsafe { instance.create_device(phys, &dev_ci, None) }
        .map_err(|e| format!("vkCreateDevice: {e}"))?;
    let queue = unsafe { device.get_device_queue(q_idx, 0) };

    const BUF_SIZE: u64 = 4096;
    let buf_ci = vk::BufferCreateInfo::default()
        .size(BUF_SIZE)
        .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let buf = unsafe { device.create_buffer(&buf_ci, None) }
        .map_err(|e| format!("vkCreateBuffer: {e}"))?;
    let mem_req = unsafe { device.get_buffer_memory_requirements(buf) };
    let mem_props = unsafe { instance.get_physical_device_memory_properties(phys) };
    let want_flags = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    let mem_type = (0..mem_props.memory_type_count)
        .find(|&i| {
            (mem_req.memory_type_bits & (1 << i)) != 0
                && mem_props.memory_types[i as usize]
                    .property_flags
                    .contains(want_flags)
        })
        .ok_or_else(|| "no HOST_VISIBLE|HOST_COHERENT memory type".to_string())?;

    let alloc_ai = vk::MemoryAllocateInfo::default()
        .allocation_size(mem_req.size)
        .memory_type_index(mem_type);
    let mem = unsafe { device.allocate_memory(&alloc_ai, None) }
        .map_err(|e| format!("vkAllocateMemory: {e}"))?;
    unsafe { device.bind_buffer_memory(buf, mem, 0) }
        .map_err(|e| format!("vkBindBufferMemory: {e}"))?;

    let pool_ci = vk::CommandPoolCreateInfo::default().queue_family_index(q_idx);
    let pool = unsafe { device.create_command_pool(&pool_ci, None) }
        .map_err(|e| format!("vkCreateCommandPool: {e}"))?;
    let cb_ai = vk::CommandBufferAllocateInfo::default()
        .command_pool(pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    let cb = unsafe { device.allocate_command_buffers(&cb_ai) }
        .map_err(|e| format!("vkAllocateCommandBuffers: {e}"))?[0];

    let begin = vk::CommandBufferBeginInfo::default()
        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    unsafe {
        device
            .begin_command_buffer(cb, &begin)
            .map_err(|e| format!("vkBeginCommandBuffer: {e}"))?;
        // Fill first half with 0xFFBF8040 (RGBA8: [64, 128, 191, 255]), then GPU-copy into second half.
        device.cmd_fill_buffer(cb, buf, 0, 2048, 0xFFBF_8040);
        let barrier = [vk::BufferMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .buffer(buf)
            .offset(0)
            .size(2048)];
        device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &barrier,
            &[],
        );
        let region = [vk::BufferCopy {
            src_offset: 0,
            dst_offset: 2048,
            size: 2048,
        }];
        device.cmd_copy_buffer(cb, buf, buf, &region);
        device
            .end_command_buffer(cb)
            .map_err(|e| format!("vkEndCommandBuffer: {e}"))?;
    }

    let cbs = [cb];
    let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
    unsafe {
        device
            .queue_submit(queue, &submit, vk::Fence::null())
            .map_err(|e| format!("vkQueueSubmit: {e}"))?;
        device
            .queue_wait_idle(queue)
            .map_err(|e| format!("vkQueueWaitIdle: {e}"))?;
    }

    let ptr = unsafe { device.map_memory(mem, 0, BUF_SIZE, vk::MemoryMapFlags::empty()) }
        .map_err(|e| format!("vkMapMemory: {e}"))? as *const u8;
    let slice = unsafe { std::slice::from_raw_parts(ptr, BUF_SIZE as usize) };
    let px = [slice[2048], slice[2049], slice[2050], slice[2051]];
    println!("ash Vulkan fill+copy verified on Windows adapter '{dev_name}': {px:?}");
    let ok = px == [64, 128, 191, 255] && slice[2048..2064] == slice[0..16];

    unsafe {
        device.unmap_memory(mem);
        device.destroy_command_pool(pool, None);
        device.destroy_buffer(buf, None);
        device.free_memory(mem, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
    }
    if !ok {
        return Err(format!("unexpected Vulkan fill/copy bytes: {px:?}"));
    }
    Ok(())
}

/// Queries the first enumerated Windows Vulkan adapter metadata via `ash` directly.
pub fn fallback_adapter_info() -> Result<(String, &'static str, String, u64), String> {
    use ash::vk;
    crate::gpus::prepare_loader(true);
    let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("load vulkan-1.dll: {e}"))?;
    let app_info = vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 1, 0));
    let inst_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&inst_ci, None) }
        .map_err(|e| format!("vkCreateInstance: {e}"))?;
    let phys_list = unsafe { instance.enumerate_physical_devices() }
        .map_err(|e| format!("vkEnumeratePhysicalDevices: {e}"))?;
    let phys = *phys_list
        .first()
        .ok_or_else(|| "no Vulkan physical device found".to_string())?;
    let p = unsafe { instance.get_physical_device_properties(phys) };
    let name = p
        .device_name_as_c_str()
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_default();
    let kind = match p.device_type {
        vk::PhysicalDeviceType::DISCRETE_GPU => "discrete",
        vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated",
        vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual",
        vk::PhysicalDeviceType::CPU => "cpu",
        _ => "other",
    };
    let registry_id = ((p.vendor_id as u64) << 32) | p.device_id as u64;
    unsafe { instance.destroy_instance(None) };
    Ok((name, kind, format!("vulkan-api-{}.{}", vk::api_version_major(p.api_version), vk::api_version_minor(p.api_version)), registry_id))
}

/// Serves a lightweight loopback TCP health/identity & host-GPU bridge endpoint on Windows.
/// Binds strictly to 127.0.0.1 so remote hosts can never reach the local Vulkan daemon.
pub fn serve_tcp(bind_addr: &str, device: Device, gpu: &crate::gpus::Gpu) -> Result<(), String> {
    let (dev_name, registry_id) = device_identity(&device);
    let _keep_alive = device;
    serve_tcp_meta(bind_addr, &dev_name, gpu.kind, &gpu.driver, registry_id, true)
}

pub fn serve_tcp_meta(
    bind_addr: &str,
    dev_name: &str,
    kind: &str,
    driver: &str,
    registry_id: u64,
    floor_passed: bool,
) -> Result<(), String> {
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
    eprintln!(
        "mtlvk (Windows): listening on tcp:{local} serving GPU {dev_name} ({kind}, registryID {registry_id:#x}, floor_passed={floor_passed}, uncapped 60/120Hz)"
    );
    let info_json = format!(
        "{{\"gpu\":{},\"type\":{},\"driver\":{},\"registry_id\":{},\"max_hz\":120,\"floor_passed\":{},\"platform\":\"windows\"}}\n",
        crate::gpus::json_str(dev_name),
        crate::gpus::json_str(kind),
        crate::gpus::json_str(driver),
        registry_id,
        floor_passed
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

const MUX_OPEN: u32 = 1;
const MUX_DATA: u32 = 2;
const MUX_CLOSE: u32 = 3;
const MAX_MUX_FRAME: usize = 256 * 1024 * 1024;
const PIPE_BUF_CAP: usize = 256 * 1024;
const OUT_QUEUE_CAP: usize = 512;

struct MuxOut {
    conn_id: u32,
    kind: u32,
    payload: Vec<u8>,
}

fn write_mux_out(w: &mut impl Write, msg: &MuxOut) -> io::Result<()> {
    if msg.payload.len() > MAX_MUX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("mux reply exceeds limit ({} > {MAX_MUX_FRAME})", msg.payload.len()),
        ));
    }
    let mut hdr = [0u8; 12];
    hdr[0..4].copy_from_slice(&msg.conn_id.to_le_bytes());
    hdr[4..8].copy_from_slice(&msg.kind.to_le_bytes());
    hdr[8..12].copy_from_slice(&(msg.payload.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    if !msg.payload.is_empty() {
        w.write_all(&msg.payload)?;
    }
    Ok(())
}

fn encode_vkmtl_frame(op: u32, seq: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Serves multiplexed VKMTL connections over stdin/stdout (`mtlvk.exe stdio-mux`).
pub fn serve_stdio_mux(
    device: Device,
    gpu: &crate::gpus::Gpu,
    #[cfg(feature = "surface-diag")] surface_diag: bool,
) -> Result<(), String> {
    serve_mux_io(
        device,
        gpu,
        io::stdin(),
        io::stdout(),
        #[cfg(feature = "surface-diag")]
        surface_diag,
    )
}

/// Detached Windows host GPU daemon for WSL2 (`mtlvk.exe wsl-serve <wsl_exe> <distro> <guest_sock>`).
///
/// Because Windows `mtlvk.exe` owns its child `wsl.exe` bridge process directly, the Hyper-V vmbus
/// stdin/stdout pipe survives indefinitely after `x86sim.exe start` exits (no `WSL_INTEROP` teardown
/// or Windows Firewall popups). Exits cleanly when the Linux `mtlvk stdio-bridge` ends on idle-exit,
/// `x86sim stop`, or `wsl --terminate`.
pub fn serve_wsl_bridge(
    device: Device,
    gpu: &crate::gpus::Gpu,
    wsl_exe: &str,
    distro: &str,
    guest_sock: &str,
    #[cfg(feature = "surface-diag")] surface_diag: bool,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // Invoke the extracted AppImage's Linux `mtlvk stdio-bridge` directly with zero `sh -c`
    // quoting (Windows `wsl.exe` strips escaped double-quotes inside `sh -c` strings).
    let guest_mtlvk = "/opt/darwinkit/usr/share/x86sim/payload/linux/mtlvk/target/release/mtlvk";
    let mut child = Command::new(wsl_exe)
        .args([
            "-d",
            distro,
            "-u",
            "darwinkit",
            "--",
            guest_mtlvk,
            "stdio-bridge",
            guest_sock,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("spawn wsl bridge ({wsl_exe} -d {distro}): {e}"))?;

    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing stdin pipe on wsl bridge child".to_string())?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing stdout pipe on wsl bridge child".to_string())?;

    let res = serve_mux_io(
        device,
        gpu,
        child_stdout,
        child_stdin,
        #[cfg(feature = "surface-diag")]
        surface_diag,
    );
    let _ = child.kill();
    let _ = child.wait();
    res
}

fn serve_mux_io<R: Read, W: Write + Send + 'static>(
    device: Device,
    gpu: &crate::gpus::Gpu,
    input: R,
    mut output: W,
    #[cfg(feature = "surface-diag")] surface_diag: bool,
) -> Result<(), String> {
    let (dev_name, registry_id) = device_identity(&device);
    let banner = format!(
        "{{\"name\":{},\"type\":{},\"driver\":{},\"id\":{},\"uuid\":{},\"pci\":{},\"registry_id\":{}}}\n",
        crate::gpus::json_str(&dev_name),
        crate::gpus::json_str(gpu.kind),
        crate::gpus::json_str(&gpu.driver),
        crate::gpus::json_str(&gpu.id()),
        crate::gpus::json_str(&gpu.uuid),
        crate::gpus::json_str(&gpu.pci()),
        registry_id
    );
    output
        .write_all(banner.as_bytes())
        .map_err(|e| format!("write GPU banner: {e}"))?;
    output
        .flush()
        .map_err(|e| format!("flush GPU banner: {e}"))?;
    eprintln!(
        "mtlvk (Windows stdio-mux): serving GPU {} ({}, {}, registryID {registry_id:#x})",
        dev_name, gpu.kind, gpu.driver
    );

    let (out_tx, out_rx) = mpsc::sync_channel::<MuxOut>(OUT_QUEUE_CAP);
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let _writer_thread = std::thread::Builder::new()
        .name("win-mux-tx".into())
        .spawn(move || {
            let mut w = BufWriter::with_capacity(PIPE_BUF_CAP, output);
            while let Ok(first) = out_rx.recv() {
                if write_mux_out(&mut w, &first).is_err() {
                    break;
                }
                let mut batched = 0usize;
                while batched < 64 {
                    match out_rx.try_recv() {
                        Ok(msg) => {
                            if write_mux_out(&mut w, &msg).is_err() {
                                let _ = done_tx.send(());
                                return;
                            }
                            batched += 1;
                        }
                        Err(_) => break,
                    }
                }
                if w.flush().is_err() {
                    break;
                }
            }
            let _ = w.flush();
            let _ = done_tx.send(());
        })
        .map_err(|e| format!("spawn win-mux-tx: {e}"))?;

    let is_cpu = gpu.kind == "cpu";
    // Per-connection unbounded channel + monotonic generation so a single slow client (e.g. cold
    // shader compile) can never block the shared vmbus reader (`serve_mux_io`) and freeze other
    // connections (darwinkit#30), and a displaced duplicate MUX_OPEN cannot tear down the new conn.
    let conns: Arc<std::sync::Mutex<HashMap<u32, (u64, mpsc::Sender<Vec<u8>>)>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let mut next_gen: u64 = 1;
    let mut r = BufReader::with_capacity(PIPE_BUF_CAP, input);
    let mut hdr = [0u8; 12];
    loop {
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let conn_id = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let kind = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        if len > MAX_MUX_FRAME {
            return Err(format!("oversized stdio-mux frame ({len} bytes)"));
        }
        let mut payload = vec![0u8; len];
        if len > 0 && r.read_exact(&mut payload).is_err() {
            break;
        }
        match kind {
            MUX_OPEN => {
                let peer = String::from_utf8_lossy(&payload).into_owned();
                let (c_tx, c_rx) = mpsc::channel::<Vec<u8>>();
                let gen = next_gen;
                next_gen = next_gen.wrapping_add(1);
                let tx_out = out_tx.clone();
                let sink: crate::conn::Sink = Arc::new(move |op, seq, body: &[u8]| {
                    let frame = if body.len() > MAX_MUX_FRAME - 16 {
                        eprintln!("mtlvk: conn{conn_id}: reply op {op:#x} ({} bytes) exceeds mux limit; returning error status", body.len());
                        encode_vkmtl_frame(op, seq, &(-1i32).to_le_bytes())
                    } else {
                        encode_vkmtl_frame(op, seq, body)
                    };
                    let _ = tx_out.send(MuxOut {
                        conn_id,
                        kind: MUX_DATA,
                        payload: frame,
                    });
                });
                let dev = device.clone();
                let tx_close = out_tx.clone();
                let conns_t = conns.clone();
                conns.lock().unwrap().insert(conn_id, (gen, c_tx));
                if std::thread::Builder::new()
                    .name(format!("conn{conn_id}"))
                    .spawn(move || {
                        crate::conn::serve_channel(
                            conn_id as usize,
                            dev,
                            is_cpu,
                            if peer.is_empty() { "wsl2".into() } else { peer },
                            c_rx,
                            sink,
                            #[cfg(feature = "surface-diag")]
                            surface_diag,
                        );
                        let mut guard = conns_t.lock().unwrap();
                        let still_mine = guard.get(&conn_id).is_some_and(|(g, _)| *g == gen);
                        if still_mine {
                            guard.remove(&conn_id);
                        }
                        drop(guard);
                        if still_mine {
                            let _ = tx_close.send(MuxOut {
                                conn_id,
                                kind: MUX_CLOSE,
                                payload: Vec::new(),
                            });
                        }
                    })
                    .is_err()
                {
                    let mut guard = conns.lock().unwrap();
                    if guard.get(&conn_id).is_some_and(|(g, _)| *g == gen) {
                        guard.remove(&conn_id);
                    }
                }
            }
            MUX_DATA => {
                let mut guard = conns.lock().unwrap();
                if let Some((_, tx)) = guard.get(&conn_id) {
                    if tx.send(payload).is_err() {
                        guard.remove(&conn_id);
                    }
                }
            }
            MUX_CLOSE => {
                conns.lock().unwrap().remove(&conn_id);
            }
            _ => {}
        }
    }
    conns.lock().unwrap().clear();
    drop(out_tx);
    // Give the stdout writer a brief grace window to flush, then return cleanly so callers
    // (serve_wsl_bridge child cleanup & Device::drop VkPipelineCache flush) execute (darwinkit#30).
    let _ = done_rx.recv_timeout(std::time::Duration::from_secs(1));
    crate::conn::shutdown_pipeline_precompile();
    drop(device);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::*;

    #[test]
    fn mux_frame_roundtrip_encoding() {
        let vk = encode_vkmtl_frame(HELLO, 7, &[1, 2, 3, 4]);
        assert_eq!(vk.len(), 20);
        assert_eq!(u32::from_le_bytes(vk[0..4].try_into().unwrap()), HELLO);
        assert_eq!(u32::from_le_bytes(vk[4..8].try_into().unwrap()), 4);
        assert_eq!(u64::from_le_bytes(vk[8..16].try_into().unwrap()), 7);
        assert_eq!(&vk[16..], &[1, 2, 3, 4]);

        let mut wire = Vec::new();
        write_mux_out(
            &mut wire,
            &MuxOut {
                conn_id: 42,
                kind: MUX_DATA,
                payload: vk.clone(),
            },
        )
        .unwrap();
        assert_eq!(u32::from_le_bytes(wire[0..4].try_into().unwrap()), 42);
        assert_eq!(u32::from_le_bytes(wire[4..8].try_into().unwrap()), MUX_DATA);
        assert_eq!(u32::from_le_bytes(wire[8..12].try_into().unwrap()), 20);
        assert_eq!(&wire[12..], vk.as_slice());
    }

    #[test]
    fn serve_channel_vkmtl_copied_buffer_roundtrip_when_device_available() {
        let Ok((device, gpu)) = crate::open_device() else {
            // Headless runner without a Vulkan 1.3 floor device: framing test above still verified.
            return;
        };
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let (rep_tx, rep_rx) = mpsc::channel::<(u32, u64, Vec<u8>)>();
        let sink: crate::conn::Sink = Arc::new(move |op, seq, body: &[u8]| {
            let _ = rep_tx.send((op, seq, body.to_vec()));
        });
        let is_cpu = gpu.kind == "cpu";
        let handle = std::thread::spawn(move || {
            crate::conn::serve_channel(
                1,
                device,
                is_cpu,
                "win-test".into(),
                in_rx,
                sink,
                #[cfg(feature = "surface-diag")]
                false,
            );
        });

        // 1) HELLO (with CAP_PUSH_READBACK) -> verify Windows advertises CAP_PUSH_READBACK only
        let mut hello = Wr::default();
        hello.u32(1).u32(1234).u32(CAP_PUSH_READBACK);
        in_tx.send(encode_vkmtl_frame(HELLO, 1, &hello.0)).unwrap();
        let (op, seq, body) = rep_rx.recv().unwrap();
        assert_eq!(op, HELLO | REPLY);
        assert_eq!(seq, 1);
        let mut r = Rd::new(&body);
        let (_reg, _vram, _max_buf, _unified, nl) = (r.u64(), r.u64(), r.u64(), r.u32(), r.u32());
        let _name = r.bytes(nl as usize);
        let caps = r.u32();
        assert_eq!(caps, CAP_PUSH_READBACK, "Windows stdio-mux must advertise CAP_PUSH_READBACK only");

        // 2) BUF_NEW (shared, has_fd=0) -> status=0, copied=1
        let mut w = Wr::default();
        w.u64(100).u64(64).u64(0).u64(0).u32(0).u32(1);
        in_tx.send(encode_vkmtl_frame(BUF_NEW, 2, &w.0)).unwrap();
        let (op, seq, body) = rep_rx.recv().unwrap();
        assert_eq!(op, BUF_NEW | REPLY);
        assert_eq!(seq, 2);
        let mut r = Rd::new(&body);
        assert_eq!(r.i32(), 0);
        assert_eq!(r.u32(), 1, "Windows non-private buffer must report copied=1");

        // 3) BUF_WRITE + BUF_READ byte-exact roundtrip
        let sample: Vec<u8> = (0u8..64).map(|i| i.wrapping_mul(3) ^ 0x5A).collect();
        let mut w = Wr::default();
        w.u64(100).u64(0).u64(64).bytes(&sample);
        in_tx.send(encode_vkmtl_frame(BUF_WRITE, 0, &w.0)).unwrap();

        let mut w = Wr::default();
        w.u64(100).u64(0).u64(64);
        in_tx.send(encode_vkmtl_frame(BUF_READ, 3, &w.0)).unwrap();
        let (op, seq, body) = rep_rx.recv().unwrap();
        assert_eq!(op, BUF_READ | REPLY);
        assert_eq!(seq, 3);
        assert_eq!(i32::from_le_bytes(body[0..4].try_into().unwrap()), 0);
        assert_eq!(&body[8..72], sample.as_slice());

        // 4) CB_COMMIT with C_FILL -> proactive EV_BUF_DATA arrives BEFORE EV_CB_DONE with filled bytes
        let mut q = Wr::default();
        q.u64(200);
        in_tx.send(encode_vkmtl_frame(QUEUE_NEW, 0, &q.0)).unwrap();

        let mut cb = Wr::default();
        cb.u64(200).u64(300).u32(1).u32(0); // queue=200, cb=300, count=1
        cb.u32(C_FILL).u32(32); // kind=C_FILL, size=32
        cb.u64(100).u64(0).u64(64).u32(0xAB).u32(0);
        in_tx.send(encode_vkmtl_frame(CB_COMMIT, 0, &cb.0)).unwrap();

        let (op1, seq1, body1) = rep_rx.recv().unwrap();
        assert_eq!(op1, EV_BUF_DATA, "proactive EV_BUF_DATA must precede EV_CB_DONE");
        assert_eq!(seq1, 0);
        let mut r1 = Rd::new(&body1);
        assert_eq!(r1.u64(), 300); // cb_id
        assert_eq!(r1.u64(), 100); // buf_id
        assert_eq!(r1.u64(), 0);   // offset
        assert_eq!(r1.u64(), 64);  // len
        assert_eq!(r1.bytes(64), vec![0xABu8; 64].as_slice());

        let (op2, seq2, body2) = rep_rx.recv().unwrap();
        assert_eq!(op2, EV_CB_DONE);
        assert_eq!(seq2, 0);
        assert_eq!(u64::from_le_bytes(body2[0..8].try_into().unwrap()), 300);
        assert_eq!(u32::from_le_bytes(body2[8..12].try_into().unwrap()), 4); // Completed

        drop(in_tx);
        handle.join().unwrap();
    }
}
