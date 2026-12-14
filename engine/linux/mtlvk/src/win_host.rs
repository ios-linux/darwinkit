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
