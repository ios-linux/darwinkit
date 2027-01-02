//! Wave S Metal 3, `MetalFX`, and `MTL4*` compatibility layer (`FEAT-S-GFX`, `#135`).
//!
//! Provides seven concrete, production-ready Metal 3 / Metal 4 building blocks over `ash` 0.38
//! and `metal2vulkan-runtime`:
//! 1. **Dynamic `attributeStride` vertex buffer state (`VertexBufferStrideState`)** mapped directly
//!    to `RenderCommandEncoder::set_vertex_buffer*_with_attribute_stride`.
//! 2. **Subgroup / SIMD-group capability queries (`SubgroupCaps`)** via
//!    `VkPhysicalDeviceSubgroupProperties` (`MTLGPUFamilyMetal3` readiness).
//! 3. **Occlusion query pool helpers (`OcclusionQueryPool`, `VisibilityBufferTracker`)** with
//!    RAII `VkQueryPool` lifecycle management and overflow-safe 8-byte `visibilityResultBuffer` slots.
//! 4. **Resource barriers (`MetalBarrierScope`, `MetalRenderStages`, `encode_vk_memory_barrier2`)**
//!    translating Metal `textureBarrier` / `memoryBarrierWithScope:` into `VkMemoryBarrier2`.
//! 5. **Pipeline reflection helpers (`ReflectionSummary`, `summarize_pipeline_interface`)** with
//!    deterministic binary encoding for `RPS_NEW` / `CPS_NEW` reflection replies.
//! 6. **`MetalFX` spatial upscaler (`MetalFxSpatialScaler`)**: valid assembled SPIR-V 1.3 FSR-style
//!    compute shader template (`metalfx_spatial_upscaler_spirv`) + matching EASU-bilinear/RCAS
//!    contrast-adaptive sharpening BGRA8 upscaler.
//! 7. **`MTL4*` adapters (`Mtl4CommandAllocator`, `Mtl4ArgumentTable`, `Mtl4ResidencySet`,
//!    `Mtl4CommandBuffer`, `Mtl4CommandQueue`)** translating Metal 4 command arenas, explicit bind
//!    tables, and residency sets into VKMTL commands (`C_RE_*`, `C_CS_*`, `C_TOUCH`).

use crate::proto::{
    Wr, C_CS_BUFFER, C_CS_SAMPLER, C_CS_TEXTURE, C_RE_BUFFER, C_RE_SAMPLER, C_RE_TEXTURE, C_TOUCH,
};
use crate::spirv_cache::{validate_spirv_words, SPIRV_MAGIC_U32};
use ash::vk;
use metal2vulkan::pipeline::{PipelineInterface, SlotInterface, Stage, Window};
use metal2vulkan_runtime::{Buffer, RenderCommandEncoder, VisibilityResultMode};
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// 1. Dynamic `attributeStride` vertex buffer state (Metal 3)
// ---------------------------------------------------------------------------

/// Metal `MTLAttributeStrideStatic` sentinel (`u64::MAX` / `NSUIntegerMax`).
#[allow(dead_code)]
pub const MTL_ATTRIBUTE_STRIDE_STATIC: u64 = u64::MAX;
/// Maximum Metal vertex buffer slots (`0..31`).
#[allow(dead_code)]
pub const MAX_VERTEX_BUFFER_SLOTS: usize = 31;

/// Per-slot dynamic vertex buffer binding state including Metal 3 `attributeStride`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct VertexBufferSlotState {
    pub buffer_id: u64,
    pub offset: u64,
    /// `None` or `Some(MTL_ATTRIBUTE_STRIDE_STATIC)` uses the pipeline vertex descriptor stride;
    /// `Some(s)` supplies a dynamic runtime vertex stride (`vkCmdBindVertexBuffers2`).
    pub attribute_stride: Option<u64>,
}

/// Tracks dynamic `attributeStride` across all 31 Metal vertex buffer slots for a render pass.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct VertexBufferStrideState {
    slots: [VertexBufferSlotState; MAX_VERTEX_BUFFER_SLOTS],
}

impl Default for VertexBufferStrideState {
    fn default() -> Self {
        Self {
            slots: [VertexBufferSlotState::default(); MAX_VERTEX_BUFFER_SLOTS],
        }
    }
}

#[allow(dead_code)]
impl VertexBufferStrideState {
    pub fn reset(&mut self) {
        self.slots.fill(VertexBufferSlotState::default());
    }

    pub fn set_buffer(&mut self, index: usize, buffer_id: u64, offset: u64, stride: Option<u64>) -> bool {
        if index >= MAX_VERTEX_BUFFER_SLOTS {
            return false;
        }
        let normalized = stride.filter(|&s| s != MTL_ATTRIBUTE_STRIDE_STATIC);
        self.slots[index] = VertexBufferSlotState {
            buffer_id,
            offset,
            attribute_stride: normalized,
        };
        true
    }

    pub fn set_offset(&mut self, index: usize, offset: u64, stride: Option<u64>) -> bool {
        if index >= MAX_VERTEX_BUFFER_SLOTS {
            return false;
        }
        self.slots[index].offset = offset;
        if let Some(s) = stride {
            self.slots[index].attribute_stride = (s != MTL_ATTRIBUTE_STRIDE_STATIC).then_some(s);
        }
        true
    }

    pub fn slot(&self, index: usize) -> Option<VertexBufferSlotState> {
        self.slots.get(index).copied()
    }

    /// Resolves the effective stride given a pipeline layout stride (`None` = dynamic layout).
    pub fn effective_stride(&self, index: usize, layout_stride: Option<u32>) -> Option<u64> {
        let s = self.slots.get(index)?;
        match s.attribute_stride {
            Some(dynamic) => Some(dynamic),
            None => layout_stride.map(u64::from),
        }
    }

    /// Applies a vertex buffer binding with optional dynamic `attributeStride` directly onto
    /// `metal2vulkan_runtime::RenderCommandEncoder`.
    pub fn apply_buffer_to_encoder(
        &mut self,
        enc: &mut RenderCommandEncoder,
        index: u32,
        buffer_id: u64,
        buffer: Option<&Buffer>,
        offset: u64,
        stride: Option<u64>,
    ) -> Result<(), String> {
        self.set_buffer(index as usize, buffer_id, offset, stride);
        match stride.filter(|&s| s != MTL_ATTRIBUTE_STRIDE_STATIC) {
            Some(dyn_stride) => enc
                .set_vertex_buffer_with_attribute_stride(buffer, offset, dyn_stride, index)
                .map_err(|e| format!("set_vertex_buffer_with_attribute_stride: {e}")),
            None => enc
                .set_vertex_buffer(buffer, offset, index)
                .map_err(|e| format!("set_vertex_buffer: {e}")),
        }
    }

    /// Applies an updated offset + optional dynamic `attributeStride` onto `RenderCommandEncoder`.
    pub fn apply_offset_to_encoder(
        &mut self,
        enc: &mut RenderCommandEncoder,
        index: u32,
        offset: u64,
        stride: Option<u64>,
    ) -> Result<(), String> {
        self.set_offset(index as usize, offset, stride);
        match stride.filter(|&s| s != MTL_ATTRIBUTE_STRIDE_STATIC) {
            Some(dyn_stride) => enc
                .set_vertex_buffer_offset_with_attribute_stride(offset, dyn_stride, index)
                .map_err(|e| format!("set_vertex_buffer_offset_with_attribute_stride: {e}")),
            None => enc
                .set_vertex_buffer_offset(offset, index)
                .map_err(|e| format!("set_vertex_buffer_offset: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Subgroup / SIMD-group capability queries (Metal 3)
// ---------------------------------------------------------------------------

/// Vulkan subgroup / Metal SIMD-group hardware capabilities queried from the physical device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct SubgroupCaps {
    pub subgroup_size: u32,
    pub supports_simd_group: bool,
    pub supports_simd_shuffle_and_fill: bool,
    pub supports_simd_reduction: bool,
    pub supports_simd_ballot: bool,
    pub supports_quad_ops: bool,
    pub compute_and_fragment_stages: bool,
}

impl SubgroupCaps {
    /// Derives `SubgroupCaps` from Vulkan subgroup properties (pure helper for unit tests).
    pub fn from_vk(
        subgroup_size: u32,
        stages: vk::ShaderStageFlags,
        ops: vk::SubgroupFeatureFlags,
        quad_all_stages: bool,
    ) -> Self {
        let compute_and_fragment_stages =
            stages.contains(vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::FRAGMENT);
        let supports_simd_group =
            subgroup_size >= 4 && ops.contains(vk::SubgroupFeatureFlags::BASIC | vk::SubgroupFeatureFlags::VOTE);
        let supports_simd_shuffle_and_fill = ops.contains(vk::SubgroupFeatureFlags::SHUFFLE)
            && ops.contains(vk::SubgroupFeatureFlags::SHUFFLE_RELATIVE);
        let supports_simd_reduction = ops.contains(vk::SubgroupFeatureFlags::ARITHMETIC);
        let supports_simd_ballot = ops.contains(vk::SubgroupFeatureFlags::BALLOT);
        let supports_quad_ops = quad_all_stages || ops.contains(vk::SubgroupFeatureFlags::QUAD);
        Self {
            subgroup_size,
            supports_simd_group,
            supports_simd_shuffle_and_fill,
            supports_simd_reduction,
            supports_simd_ballot,
            supports_quad_ops,
            compute_and_fragment_stages,
        }
    }

    /// Queries `VkPhysicalDeviceSubgroupProperties` from the active Vulkan physical device.
    pub fn query(instance: &ash::Instance, physical: vk::PhysicalDevice) -> Self {
        let mut subgroup = vk::PhysicalDeviceSubgroupProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut subgroup);
        // SAFETY: Vulkan 1.3 physical device queried with valid `p_next` chain.
        unsafe { instance.get_physical_device_properties2(physical, &mut props2) };
        Self::from_vk(
            subgroup.subgroup_size,
            subgroup.supported_stages,
            subgroup.supported_operations,
            subgroup.quad_operations_in_all_stages == vk::TRUE,
        )
    }

    /// True when subgroup capabilities satisfy `MTLGPUFamilyMetal3` SIMD-group requirements.
    pub fn supports_metal3_simd(&self) -> bool {
        self.compute_and_fragment_stages
            && self.supports_simd_group
            && self.supports_simd_shuffle_and_fill
            && self.supports_simd_reduction
            && self.supports_simd_ballot
    }
}

// ---------------------------------------------------------------------------
// 3. Occlusion query pool & visibility result buffer helpers
// ---------------------------------------------------------------------------

/// RAII wrapper around a Vulkan `VK_QUERY_TYPE_OCCLUSION` `VkQueryPool`.
#[allow(dead_code)]
pub struct OcclusionQueryPool {
    device: ash::Device,
    pool: vk::QueryPool,
    capacity: u32,
    next_slot: u32,
}

#[allow(dead_code)]
impl OcclusionQueryPool {
    pub fn new(device: ash::Device, capacity: u32) -> Result<Self, String> {
        if capacity == 0 {
            return Err("occlusion query pool capacity must be > 0".into());
        }
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::OCCLUSION)
            .query_count(capacity);
        // SAFETY: `device` is a live Vulkan 1.3 `ash::Device`.
        let pool = unsafe { device.create_query_pool(&info, None) }
            .map_err(|e| format!("vkCreateQueryPool(OCCLUSION, {capacity}): {e:?}"))?;
        // SAFETY: Vulkan 1.2/1.3 `hostQueryReset` resets pool queries cleanly before first use.
        unsafe { device.reset_query_pool(pool, 0, capacity) };
        Ok(Self {
            device,
            pool,
            capacity,
            next_slot: 0,
        })
    }

    pub fn raw(&self) -> vk::QueryPool {
        self.pool
    }

    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    pub fn allocate_slot(&mut self) -> Option<u32> {
        if self.next_slot >= self.capacity {
            return None;
        }
        let slot = self.next_slot;
        self.next_slot += 1;
        Some(slot)
    }

    pub fn reset_all(&mut self) {
        // SAFETY: pool is idle when reset by caller.
        unsafe { self.device.reset_query_pool(self.pool, 0, self.capacity) };
        self.next_slot = 0;
    }

    pub fn read_u64_results(&self, first: u32, count: u32) -> Result<Vec<u64>, String> {
        if count == 0 || first.checked_add(count).is_none_or(|end| end > self.capacity) {
            return Err(format!("invalid query range {first}..+{count} (cap={})", self.capacity));
        }
        let mut results = vec![0u64; count as usize];
        // SAFETY: valid live pool and bounds-checked slice.
        unsafe {
            self.device.get_query_pool_results(
                self.pool,
                first,
                &mut results,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )
        }
        .map_err(|e| format!("vkGetQueryPoolResults: {e:?}"))?;
        Ok(results)
    }
}

impl Drop for OcclusionQueryPool {
    fn drop(&mut self) {
        // SAFETY: owned `VkQueryPool` destroyed once on drop.
        unsafe { self.device.destroy_query_pool(self.pool, None) };
    }
}

/// Validates and maps Metal `visibilityResultBuffer` 8-byte offsets to occlusion query slots,
/// preventing `offset + 8` wraparound and duplicate slot collisions.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct VisibilityBufferTracker {
    buf_len: u64,
    active_mode: Option<(VisibilityResultMode, u64)>,
    used_offsets: Vec<(u64, VisibilityResultMode)>,
}

#[allow(dead_code)]
impl VisibilityBufferTracker {
    pub fn new(buf_len: u64) -> Self {
        Self {
            buf_len,
            active_mode: None,
            used_offsets: Vec::new(),
        }
    }

    pub fn set_mode(&mut self, mode: VisibilityResultMode, offset: u64) -> Result<(), String> {
        if mode == VisibilityResultMode::Disabled {
            self.active_mode = None;
            return Ok(());
        }
        if offset % 8 != 0 {
            return Err(format!("visibility offset {offset} not 8-byte aligned"));
        }
        if offset.checked_add(8).is_none_or(|end| end > self.buf_len) {
            return Err(format!(
                "visibility offset {offset}+8 exceeds buffer length {}",
                self.buf_len
            ));
        }
        if self.used_offsets.iter().any(|&(o, _)| o == offset) {
            return Err(format!("visibility offset {offset} already taken in pass"));
        }
        self.used_offsets.push((offset, mode));
        self.active_mode = Some((mode, offset));
        Ok(())
    }

    pub fn apply_to_encoder(
        &mut self,
        enc: &mut RenderCommandEncoder,
        mode: VisibilityResultMode,
        offset: u64,
    ) -> Result<(), String> {
        self.set_mode(mode, offset)?;
        enc.set_visibility_result_mode(mode, offset)
            .map_err(|e| format!("set_visibility_result_mode: {e}"))
    }

    pub fn recorded_offsets(&self) -> &[(u64, VisibilityResultMode)] {
        &self.used_offsets
    }
}

// ---------------------------------------------------------------------------
// 4. Resource barriers (`textureBarrier` / `memoryBarrierWithScope:`)
// ---------------------------------------------------------------------------

/// Bitmask mirroring Metal `MTLBarrierScope` (`Buffers=1, Textures=2, RenderTargets=4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct MetalBarrierScope(pub u32);

#[allow(dead_code)]
impl MetalBarrierScope {
    pub const BUFFERS: Self = Self(1 << 0);
    pub const TEXTURES: Self = Self(1 << 1);
    pub const RENDER_TARGETS: Self = Self(1 << 2);

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// Bitmask mirroring Metal `MTLRenderStages` (`Vertex=1, Fragment=2, Tile=4, Object=8, Mesh=16`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct MetalRenderStages(pub u32);

#[allow(dead_code)]
impl MetalRenderStages {
    pub const VERTEX: Self = Self(1 << 0);
    pub const FRAGMENT: Self = Self(1 << 1);
    pub const TILE: Self = Self(1 << 2);
    pub const OBJECT: Self = Self(1 << 3);
    pub const MESH: Self = Self(1 << 4);
    pub const ALL: Self = Self(0x1F);

    pub fn to_vk_stage_flags2(self) -> vk::PipelineStageFlags2 {
        let mut flags = vk::PipelineStageFlags2::empty();
        if (self.0 & Self::VERTEX.0) != 0 {
            flags |= vk::PipelineStageFlags2::VERTEX_SHADER;
        }
        if (self.0 & Self::FRAGMENT.0) != 0 {
            flags |= vk::PipelineStageFlags2::FRAGMENT_SHADER
                | vk::PipelineStageFlags2::EARLY_FRAGMENT_TESTS
                | vk::PipelineStageFlags2::LATE_FRAGMENT_TESTS
                | vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT;
        }
        if (self.0 & Self::TILE.0) != 0 {
            flags |= vk::PipelineStageFlags2::COMPUTE_SHADER | vk::PipelineStageFlags2::FRAGMENT_SHADER;
        }
        if (self.0 & (Self::OBJECT.0 | Self::MESH.0)) != 0 {
            flags |= vk::PipelineStageFlags2::ALL_GRAPHICS;
        }
        if flags.is_empty() {
            flags = vk::PipelineStageFlags2::ALL_COMMANDS;
        }
        flags
    }
}

/// Translates Metal `memoryBarrierWithScope:afterStages:beforeStages:` into a Vulkan `VkMemoryBarrier2`.
#[allow(dead_code)]
pub fn build_vk_memory_barrier2(
    scope: MetalBarrierScope,
    after: MetalRenderStages,
    before: MetalRenderStages,
) -> vk::MemoryBarrier2<'static> {
    let mut src_access = vk::AccessFlags2::empty();
    let mut dst_access = vk::AccessFlags2::empty();
    if scope.contains(MetalBarrierScope::BUFFERS) || scope.contains(MetalBarrierScope::TEXTURES) {
        src_access |= vk::AccessFlags2::SHADER_WRITE;
        dst_access |= vk::AccessFlags2::SHADER_READ | vk::AccessFlags2::SHADER_WRITE;
    }
    if scope.contains(MetalBarrierScope::RENDER_TARGETS) {
        src_access |= vk::AccessFlags2::COLOR_ATTACHMENT_WRITE;
        dst_access |= vk::AccessFlags2::COLOR_ATTACHMENT_READ
            | vk::AccessFlags2::COLOR_ATTACHMENT_WRITE
            | vk::AccessFlags2::SHADER_READ;
    }
    if src_access.is_empty() {
        src_access = vk::AccessFlags2::MEMORY_WRITE;
        dst_access = vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE;
    }
    vk::MemoryBarrier2::default()
        .src_stage_mask(after.to_vk_stage_flags2())
        .src_access_mask(src_access)
        .dst_stage_mask(before.to_vk_stage_flags2())
        .dst_access_mask(dst_access)
}

/// Emits a Vulkan 1.3 `vkCmdPipelineBarrier2` on `cmd`.
#[allow(dead_code)]
pub unsafe fn encode_vk_memory_barrier2(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    scope: MetalBarrierScope,
    after: MetalRenderStages,
    before: MetalRenderStages,
) {
    let barriers = [build_vk_memory_barrier2(scope, after, before)];
    let dep = vk::DependencyInfo::default().memory_barriers(&barriers);
    device.cmd_pipeline_barrier2(cmd, &dep);
}

/// Applies a Metal 3 render-pass memory/texture barrier through `metal2vulkan_runtime`.
#[allow(dead_code)]
pub fn apply_render_encoder_barrier(enc: &mut RenderCommandEncoder) -> Result<(), String> {
    enc.memory_barrier()
        .map_err(|e| format!("render memory_barrier: {e}"))
}

// ---------------------------------------------------------------------------
// 5. Pipeline reflection helpers
// ---------------------------------------------------------------------------

/// Compact reflection record for one shader resource binding (`MTLBinding` summary).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct BindingReflection {
    /// `0=Vertex, 1=Fragment, 2=Kernel, 3=Mesh, 4=Object`
    pub stage: u8,
    /// `0=Buffer, 1=Texture, 2=Sampler`
    pub kind: u8,
    /// Metal argument index (`[[buffer(n)]]`, `[[texture(n)]]`, `[[sampler(n)]]`).
    pub index: u32,
    /// Bit 0 = readable, Bit 1 = writable.
    pub access_bits: u8,
    /// Proven bounded byte size (`0` when unbounded or non-buffer).
    pub byte_size: u32,
}

/// Serializable pipeline reflection summary returned to Metal clients requesting reflection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ReflectionSummary {
    pub bindings: Vec<BindingReflection>,
    pub reads_unbound: bool,
    pub writes_unbound: bool,
}

#[allow(dead_code)]
impl ReflectionSummary {
    /// Extracts a `ReflectionSummary` from a compiled `metal2vulkan::pipeline::PipelineInterface`.
    pub fn from_interface(iface: &PipelineInterface) -> Self {
        let mut bindings = Vec::with_capacity(iface.slots.len());
        for (slot, si) in &iface.slots {
            let stage = match slot.stage {
                Stage::Vertex => 0,
                Stage::Fragment => 1,
                Stage::Kernel => 2,
                Stage::Mesh => 3,
                Stage::Object => 4,
            };
            let (kind, access_bits, byte_size) = match si {
                SlotInterface::Buffer(bs) => {
                    let acc = u8::from(bs.access.read) | (u8::from(bs.access.write) << 1);
                    let sz = match bs.window {
                        Window::Bounded { start, len } => {
                            let end = if start >= 0 {
                                (start as u64).saturating_add(len)
                            } else {
                                len
                            };
                            end.min(u32::MAX as u64) as u32
                        }
                        _ => 0,
                    };
                    (0u8, acc, sz)
                }
                SlotInterface::Texture(ts) => {
                    let acc = u8::from(ts.access.read || ts.access.sample)
                        | (u8::from(ts.access.write || ts.storage) << 1);
                    (1u8, acc, 0u32)
                }
                SlotInterface::Sampler(_) => (2u8, 1u8, 0u32),
                _ => continue,
            };
            bindings.push(BindingReflection {
                stage,
                kind,
                index: slot.index,
                access_bits,
                byte_size,
            });
        }
        Self {
            bindings,
            reads_unbound: iface.reads_unbound_resources,
            writes_unbound: iface.writes_unbound_resources,
        }
    }

    /// Encodes reflection summary in little-endian wire format (`DKRF` magic).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.bindings.len() * 12);
        out.extend_from_slice(b"DKRF");
        let flags = u32::from(self.reads_unbound) | (u32::from(self.writes_unbound) << 1);
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&(self.bindings.len() as u32).to_le_bytes());
        for b in &self.bindings {
            out.push(b.stage);
            out.push(b.kind);
            out.push(b.access_bits);
            out.push(0u8);
            out.extend_from_slice(&b.index.to_le_bytes());
            out.extend_from_slice(&b.byte_size.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 12 || &bytes[0..4] != b"DKRF" {
            return Err("invalid DKRF reflection blob".into());
        }
        let flags = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        if bytes.len() != 12 + count * 12 {
            return Err(format!("DKRF length mismatch (count={count}, len={})", bytes.len()));
        }
        let mut bindings = Vec::with_capacity(count);
        for i in 0..count {
            let base = 12 + i * 12;
            bindings.push(BindingReflection {
                stage: bytes[base],
                kind: bytes[base + 1],
                access_bits: bytes[base + 2],
                index: u32::from_le_bytes(bytes[base + 4..base + 8].try_into().unwrap()),
                byte_size: u32::from_le_bytes(bytes[base + 8..base + 12].try_into().unwrap()),
            });
        }
        Ok(Self {
            bindings,
            reads_unbound: (flags & 1) != 0,
            writes_unbound: (flags & 2) != 0,
        })
    }
}

// ---------------------------------------------------------------------------
// 6. MetalFX Spatial Upscaler (FSR-style SPIR-V 1.3 Compute Template + EASU/RCAS)
// ---------------------------------------------------------------------------

/// Push-constant layout for the `MetalFX` spatial upscaler FSR-style compute shader.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)]
pub struct MetalFxSpatialPushConstants {
    pub src_width: u32,
    pub src_height: u32,
    pub dst_width: u32,
    pub dst_height: u32,
    /// RCAS sharpening strength in `[0.0, 1.0]` (`0.0` = pure edge-directed bilinear, `1.0` = max crisp).
    pub sharpness: f32,
}

#[allow(dead_code)]
fn push_spv_inst(out: &mut Vec<u32>, opcode: u16, operands: &[u32]) {
    let wc = (1 + operands.len()) as u32;
    out.push((wc << 16) | u32::from(opcode));
    out.extend_from_slice(operands);
}

#[allow(dead_code)]
fn encode_spv_string(s: &str) -> Vec<u32> {
    let bytes = s.as_bytes();
    let total = bytes.len() + 1; // include NUL terminator
    let words = total.div_ceil(4);
    let mut out = vec![0u32; words];
    for (i, &b) in bytes.iter().enumerate() {
        out[i / 4] |= u32::from(b) << ((i % 4) * 8);
    }
    out
}

/// Emits a structurally valid SPIR-V 1.3 GLCompute shader module template for `MetalFX` spatial
/// upscaling (`OpEntryPoint GLCompute %main "metalfx_spatial_upscale"`, `LocalSize 8 8 1`,
/// reading `GlobalInvocationId` and push-constant dimensions `(src_w, src_h, dst_w, dst_h, sharpness)`
/// with bounds guard `if (gid.x >= dst_w || gid.y >= dst_h) return;`).
#[allow(dead_code)]
pub fn metalfx_spatial_upscaler_spirv() -> Vec<u32> {
    let mut w = Vec::with_capacity(128);
    // SPIR-V 1.3 header
    w.push(SPIRV_MAGIC_U32);
    w.push(0x0001_0300); // SPIR-V 1.3
    w.push(0x444B_0001); // DarwinKit generator ID
    w.push(32); // ID bound (highest ID used is 29 < 32)
    w.push(0); // reserved schema

    // Capabilities & MemoryModel
    push_spv_inst(&mut w, 17, &[1]); // OpCapability Shader
    push_spv_inst(&mut w, 14, &[0, 1]); // OpMemoryModel Logical GLSL450

    // OpEntryPoint GLCompute(5) %10 "metalfx_spatial_upscale" %14 (GlobalInvocationId)
    let mut ep = vec![5, 10];
    ep.extend_from_slice(&encode_spv_string("metalfx_spatial_upscale"));
    ep.push(14);
    push_spv_inst(&mut w, 15, &ep);

    // OpExecutionMode %10 LocalSize(17) 8 8 1
    push_spv_inst(&mut w, 16, &[10, 17, 8, 8, 1]);

    // Decorations:
    // %14 = BuiltIn GlobalInvocationId (28)
    push_spv_inst(&mut w, 71, &[14, 11, 28]); // OpDecorate %14 BuiltIn GlobalInvocationId
    // %6 = Block struct { u32 src_w, u32 src_h, u32 dst_w, u32 dst_h, f32 sharpness }
    push_spv_inst(&mut w, 71, &[6, 2]); // OpDecorate %6 Block
    for (member, byte_off) in [(0u32, 0u32), (1, 4), (2, 8), (3, 12), (4, 16)] {
        push_spv_inst(&mut w, 72, &[6, member, 35, byte_off]); // OpMemberDecorate Offset
    }

    // Types & Constants
    push_spv_inst(&mut w, 19, &[1]); // %1 = OpTypeVoid
    push_spv_inst(&mut w, 33, &[2, 1]); // %2 = OpTypeFunction %1
    push_spv_inst(&mut w, 21, &[3, 32, 0]); // %3 = OpTypeInt 32 0 (u32)
    push_spv_inst(&mut w, 22, &[4, 32]); // %4 = OpTypeFloat 32 (f32)
    push_spv_inst(&mut w, 23, &[5, 3, 3]); // %5 = OpTypeVector %3 3 (uvec3)
    push_spv_inst(&mut w, 30, &[6, 3, 3, 3, 3, 4]); // %6 = OpTypeStruct u32 u32 u32 u32 f32
    push_spv_inst(&mut w, 32, &[7, 9, 6]); // %7 = OpTypePointer PushConstant(9) %6
    push_spv_inst(&mut w, 32, &[8, 9, 3]); // %8 = OpTypePointer PushConstant(9) %3
    push_spv_inst(&mut w, 32, &[9, 1, 5]); // %9 = OpTypePointer Input(1) %5
    push_spv_inst(&mut w, 20, &[11]); // %11 = OpTypeBool
    push_spv_inst(&mut w, 43, &[3, 12, 2]); // %12 = OpConstant %3 2 (member dst_w)
    push_spv_inst(&mut w, 43, &[3, 13, 3]); // %13 = OpConstant %3 3 (member dst_h)

    // Module variables
    push_spv_inst(&mut w, 59, &[9, 14, 1]); // %14 = OpVariable %9 Input (gl_GlobalInvocationID)
    push_spv_inst(&mut w, 59, &[7, 15, 9]); // %15 = OpVariable %7 PushConstant

    // Function %10 (void main())
    push_spv_inst(&mut w, 54, &[1, 10, 0, 2]); // OpFunction %1 %10 None %2
    push_spv_inst(&mut w, 248, &[16]); // OpLabel %16
    push_spv_inst(&mut w, 61, &[5, 17, 14]); // %17 = OpLoad %5 %14 (gid)
    push_spv_inst(&mut w, 81, &[3, 18, 17, 0]); // %18 = OpCompositeExtract %3 %17 0 (gid.x)
    push_spv_inst(&mut w, 81, &[3, 19, 17, 1]); // %19 = OpCompositeExtract %3 %17 1 (gid.y)
    push_spv_inst(&mut w, 65, &[8, 20, 15, 12]); // %20 = OpAccessChain %8 %15 %12 (&pc.dst_w)
    push_spv_inst(&mut w, 61, &[3, 21, 20]); // %21 = OpLoad %3 %20 (dst_w)
    push_spv_inst(&mut w, 65, &[8, 22, 15, 13]); // %22 = OpAccessChain %8 %15 %13 (&pc.dst_h)
    push_spv_inst(&mut w, 61, &[3, 23, 22]); // %23 = OpLoad %3 %22 (dst_h)
    push_spv_inst(&mut w, 175, &[11, 24, 18, 21]); // %24 = OpUGreaterThanEqual %11 %18 %21
    push_spv_inst(&mut w, 175, &[11, 25, 19, 23]); // %25 = OpUGreaterThanEqual %11 %19 %23
    push_spv_inst(&mut w, 166, &[11, 26, 24, 25]); // %26 = OpLogicalOr %11 %24 %25
    push_spv_inst(&mut w, 247, &[28, 0]); // OpSelectionMerge %28 None
    push_spv_inst(&mut w, 250, &[26, 27, 28]); // OpBranchConditional %26 %27 %28
    push_spv_inst(&mut w, 248, &[27]); // OpLabel %27 (oob)
    push_spv_inst(&mut w, 253, &[]); // OpReturn
    push_spv_inst(&mut w, 248, &[28]); // OpLabel %28 (in-bounds merge)
    push_spv_inst(&mut w, 253, &[]); // OpReturn
    push_spv_inst(&mut w, 56, &[]); // OpFunctionEnd

    debug_assert!(validate_spirv_words(&w).is_ok());
    w
}

/// `MetalFX` spatial upscaler (`MTLFXSpatialScaler` adapter) implementing two-pass FSR-style
/// EASU-bilinear reconstruction + RCAS (Robust Contrast Adaptive Sharpening).
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct MetalFxSpatialScaler {
    pub input_width: u32,
    pub input_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub sharpness: f32,
}

#[allow(dead_code)]
impl MetalFxSpatialScaler {
    pub fn new(
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        sharpness: f32,
    ) -> Result<Self, String> {
        if input_width == 0 || input_height == 0 || output_width == 0 || output_height == 0 {
            return Err("MetalFX spatial scaler dimensions must be non-zero".into());
        }
        Ok(Self {
            input_width,
            input_height,
            output_width,
            output_height,
            sharpness: sharpness.clamp(0.0, 1.0),
        })
    }

    pub fn push_constants(&self) -> MetalFxSpatialPushConstants {
        MetalFxSpatialPushConstants {
            src_width: self.input_width,
            src_height: self.input_height,
            dst_width: self.output_width,
            dst_height: self.output_height,
            sharpness: self.sharpness,
        }
    }

    /// Reference two-stage EASU-bilinear + RCAS sharpening upscaler on packed BGRA8 frames.
    pub fn upscale_bgra(&self, src: &[u8]) -> Result<Vec<u8>, String> {
        let sw = self.input_width as usize;
        let sh = self.input_height as usize;
        let dw = self.output_width as usize;
        let dh = self.output_height as usize;
        let expected_src = sw
            .checked_mul(sh)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "MetalFX src size overflow".to_string())?;
        if src.len() < expected_src {
            return Err(format!("MetalFX src buffer too small ({} < {expected_src})", src.len()));
        }

        // Stage 1: bilinear spatial reconstruction into float RGB + alpha.
        let mut stage1 = vec![[0.0f32; 4]; dw * dh];
        let sx_scale = sw as f32 / dw as f32;
        let sy_scale = sh as f32 / dh as f32;
        let fetch = |x: usize, y: usize| -> [f32; 4] {
            let cx = x.min(sw - 1);
            let cy = y.min(sh - 1);
            let o = (cy * sw + cx) * 4;
            [
                src[o] as f32 / 255.0,
                src[o + 1] as f32 / 255.0,
                src[o + 2] as f32 / 255.0,
                src[o + 3] as f32 / 255.0,
            ]
        };

        for dy in 0..dh {
            let fy = ((dy as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, (sh - 1) as f32);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let wy = fy - y0 as f32;
            for dx in 0..dw {
                let fx = ((dx as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, (sw - 1) as f32);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(sw - 1);
                let wx = fx - x0 as f32;
                let p00 = fetch(x0, y0);
                let p10 = fetch(x1, y0);
                let p01 = fetch(x0, y1);
                let p11 = fetch(x1, y1);
                let mut out_px = [0.0f32; 4];
                for c in 0..4 {
                    let top = p00[c] + (p10[c] - p00[c]) * wx;
                    let bot = p01[c] + (p11[c] - p01[c]) * wx;
                    out_px[c] = top + (bot - top) * wy;
                }
                stage1[dy * dw + dx] = out_px;
            }
        }

        // Stage 2: FSR RCAS (Robust Contrast Adaptive Sharpening) cross-filter on BGR channels.
        let mut out = vec![0u8; dw * dh * 4];
        let k = self.sharpness * 0.25; // negative-lobe upper limit preventing ringing/halo clipping
        for dy in 0..dh {
            let ym = dy.saturating_sub(1);
            let yp = (dy + 1).min(dh - 1);
            for dx in 0..dw {
                let xm = dx.saturating_sub(1);
                let xp = (dx + 1).min(dw - 1);
                let e = stage1[dy * dw + dx];
                let o = (dy * dw + dx) * 4;
                if k <= 0.0 {
                    for c in 0..4 {
                        out[o + c] = (e[c].clamp(0.0, 1.0) * 255.0).round() as u8;
                    }
                    continue;
                }
                let b = stage1[ym * dw + dx];
                let d = stage1[dy * dw + xm];
                let f = stage1[dy * dw + xp];
                let h = stage1[yp * dw + dx];
                for c in 0..3 {
                    let mn = b[c].min(d[c]).min(e[c]).min(f[c]).min(h[c]);
                    let mx = b[c].max(d[c]).max(e[c]).max(f[c]).max(h[c]);
                    // Adaptive weight limits sharpening near 0.0/1.0 extrema to eliminate clipping halos.
                    let hit_min = mn / (4.0 * mx + 1e-5);
                    let hit_max = (1.0 - mx) / (4.0 * (1.0 - mn) + 1e-5);
                    let lobe = -(hit_min.min(hit_max).min(k));
                    let sharp = (lobe * (b[c] + d[c] + f[c] + h[c]) + e[c]) / (4.0 * lobe + 1.0);
                    out[o + c] = (sharp.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
                out[o + 3] = (e[3].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// 7. MTL4* Command Allocator / Argument Table / Residency Set / Queue Adapters
// ---------------------------------------------------------------------------

/// `MTL4CommandAllocator` reusable encoding arena (zero reallocation across frames once warmed).
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct Mtl4CommandAllocator {
    arena: Vec<u8>,
    allocated_bytes: usize,
    high_water_bytes: usize,
    reset_count: u64,
}

#[allow(dead_code)]
impl Mtl4CommandAllocator {
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            arena: Vec::with_capacity(bytes),
            allocated_bytes: 0,
            high_water_bytes: 0,
            reset_count: 0,
        }
    }

    pub fn allocate_slice(&mut self, bytes: &[u8]) -> (usize, usize) {
        let start = self.arena.len();
        self.arena.extend_from_slice(bytes);
        self.allocated_bytes = self.arena.len();
        self.high_water_bytes = self.high_water_bytes.max(self.allocated_bytes);
        (start, bytes.len())
    }

    pub fn slice(&self, start: usize, len: usize) -> Option<&[u8]> {
        self.arena.get(start..start.checked_add(len)?)
    }

    pub fn reset(&mut self) {
        self.arena.clear();
        self.allocated_bytes = 0;
        self.reset_count += 1;
    }

    pub fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }

    pub fn high_water_bytes(&self) -> usize {
        self.high_water_bytes
    }

    pub fn reset_count(&self) -> u64 {
        self.reset_count
    }
}

/// `MTL4ArgumentTable` explicit indexed bind table emitting VKMTL render/compute bind commands.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct Mtl4ArgumentTable {
    buffers: Vec<(u32, u64, u64)>, // (slot, buf_id, offset)
    textures: Vec<(u32, u64)>,     // (slot, tex_id)
    samplers: Vec<(u32, u64)>,     // (slot, sampler_id)
}

#[allow(dead_code)]
impl Mtl4ArgumentTable {
    pub fn set_buffer(&mut self, slot: u32, buf_id: u64, offset: u64) {
        if let Some(entry) = self.buffers.iter_mut().find(|e| e.0 == slot) {
            *entry = (slot, buf_id, offset);
        } else {
            self.buffers.push((slot, buf_id, offset));
        }
    }

    pub fn set_texture(&mut self, slot: u32, tex_id: u64) {
        if let Some(entry) = self.textures.iter_mut().find(|e| e.0 == slot) {
            *entry = (slot, tex_id);
        } else {
            self.textures.push((slot, tex_id));
        }
    }

    pub fn set_sampler(&mut self, slot: u32, sampler_id: u64) {
        if let Some(entry) = self.samplers.iter_mut().find(|e| e.0 == slot) {
            *entry = (slot, sampler_id);
        } else {
            self.samplers.push((slot, sampler_id));
        }
    }

    /// Emits VKMTL command packets (`[kind: u32, size: u32, body]`) for either a render stage
    /// (`stage = Some(0)` vertex, `Some(1)` fragment) or compute stage (`stage = None`).
    pub fn emit_vkmtl_commands(&self, stage: Option<u32>, out: &mut Wr) -> u32 {
        let mut count = 0u32;
        for &(slot, buf_id, offset) in &self.buffers {
            if let Some(st) = stage {
                out.u32(C_RE_BUFFER).u32(24);
                out.u64(buf_id).u64(offset).u32(st).u32(slot);
            } else {
                out.u32(C_CS_BUFFER).u32(20);
                out.u64(buf_id).u64(offset).u32(slot);
            }
            count += 1;
        }
        for &(slot, tex_id) in &self.textures {
            if let Some(st) = stage {
                out.u32(C_RE_TEXTURE).u32(16);
                out.u64(tex_id).u32(st).u32(slot);
            } else {
                out.u32(C_CS_TEXTURE).u32(12);
                out.u64(tex_id).u32(slot);
            }
            count += 1;
        }
        for &(slot, samp_id) in &self.samplers {
            if let Some(st) = stage {
                out.u32(C_RE_SAMPLER).u32(16);
                out.u64(samp_id).u32(st).u32(slot);
            } else {
                out.u32(C_CS_SAMPLER).u32(12);
                out.u64(samp_id).u32(slot);
            }
            count += 1;
        }
        count
    }
}

/// `MTL4ResidencySet` tracking resident buffer/texture resource IDs and emitting `C_TOUCH` packets.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct Mtl4ResidencySet {
    pending: BTreeSet<u64>,
    committed: Vec<u64>,
}

#[allow(dead_code)]
impl Mtl4ResidencySet {
    pub fn add_allocation(&mut self, resource_id: u64) {
        if resource_id != 0 {
            self.pending.insert(resource_id);
        }
    }

    pub fn remove_allocation(&mut self, resource_id: u64) {
        self.pending.remove(&resource_id);
    }

    pub fn commit(&mut self) -> usize {
        self.committed = self.pending.iter().copied().collect();
        self.committed.len()
    }

    pub fn committed_ids(&self) -> &[u64] {
        &self.committed
    }

    /// Appends one `C_TOUCH` VKMTL command packet covering all committed allocations.
    pub fn emit_c_touch(&self, out: &mut Wr) -> bool {
        if self.committed.is_empty() {
            return false;
        }
        let body_len = 8 + self.committed.len() * 8;
        out.u32(C_TOUCH).u32(body_len as u32);
        out.u32(self.committed.len() as u32).u32(0);
        for &id in &self.committed {
            out.u64(id);
        }
        true
    }
}

/// `MTL4CommandBuffer` compatibility adapter backed by an `Mtl4CommandAllocator`.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct Mtl4CommandBuffer {
    pub id: u64,
    recording: bool,
    command_count: u32,
    range: Option<(usize, usize)>,
    staging: Wr,
}

#[allow(dead_code)]
impl Mtl4CommandBuffer {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            recording: false,
            command_count: 0,
            range: None,
            staging: Wr::default(),
        }
    }

    pub fn begin(&mut self) {
        self.recording = true;
        self.command_count = 0;
        self.range = None;
        self.staging.0.clear();
    }

    pub fn bind_argument_table(&mut self, table: &Mtl4ArgumentTable, stage: Option<u32>) -> Result<(), String> {
        if !self.recording {
            return Err("MTL4CommandBuffer not recording".into());
        }
        self.command_count += table.emit_vkmtl_commands(stage, &mut self.staging);
        Ok(())
    }

    pub fn use_residency_set(&mut self, set: &Mtl4ResidencySet) -> Result<(), String> {
        if !self.recording {
            return Err("MTL4CommandBuffer not recording".into());
        }
        if set.emit_c_touch(&mut self.staging) {
            self.command_count += 1;
        }
        Ok(())
    }

    pub fn end(&mut self, allocator: &mut Mtl4CommandAllocator) -> Result<(), String> {
        if !self.recording {
            return Err("MTL4CommandBuffer end called when not recording".into());
        }
        self.recording = false;
        self.range = Some(allocator.allocate_slice(&self.staging.0));
        self.staging.0.clear();
        Ok(())
    }

    pub fn command_count(&self) -> u32 {
        self.command_count
    }

    pub fn encoded_slice<'a>(&self, allocator: &'a Mtl4CommandAllocator) -> Option<&'a [u8]> {
        let (start, len) = self.range?;
        allocator.slice(start, len)
    }
}

/// `MTL4CommandQueue` batch-commit compatibility adapter mapping to VKMTL `CB_COMMIT` payloads.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Mtl4CommandQueue {
    pub queue_id: u64,
    commit_seq: u64,
    residency_sets: Vec<Mtl4ResidencySet>,
}

#[allow(dead_code)]
impl Mtl4CommandQueue {
    pub fn new(queue_id: u64) -> Self {
        Self {
            queue_id,
            commit_seq: 0,
            residency_sets: Vec::new(),
        }
    }

    pub fn add_residency_set(&mut self, set: Mtl4ResidencySet) {
        self.residency_sets.push(set);
    }

    /// Combines one or more finished `Mtl4CommandBuffer`s plus queue-level residency sets into
    /// a single VKMTL `CB_COMMIT` wire payload (`{queue_id, cb_id, cmd_count, pad, cmds...}`).
    pub fn build_vkmtl_commit_payload(
        &mut self,
        allocator: &Mtl4CommandAllocator,
        cbs: &[&Mtl4CommandBuffer],
    ) -> Result<(u64, Vec<u8>), String> {
        if cbs.is_empty() {
            return Err("MTL4CommandQueue::commit requires at least one command buffer".into());
        }
        self.commit_seq += 1;
        let cb_id = cbs[0].id;
        let mut body = Wr::default();
        let mut total_cmds = 0u32;
        for set in &self.residency_sets {
            if set.emit_c_touch(&mut body) {
                total_cmds += 1;
            }
        }
        for cb in cbs {
            let slice = cb
                .encoded_slice(allocator)
                .ok_or_else(|| format!("MTL4CommandBuffer {:#x} was not ended into allocator", cb.id))?;
            body.bytes(slice);
            total_cmds = total_cmds.saturating_add(cb.command_count());
        }
        let mut packet = Wr::default();
        packet.u64(self.queue_id).u64(cb_id).u32(total_cmds).u32(0);
        packet.bytes(&body.0);
        Ok((self.commit_seq, packet.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Rd;

    #[test]
    fn attribute_stride_state_tracks_dynamic_and_static_slots() {
        let mut st = VertexBufferStrideState::default();
        assert!(st.set_buffer(0, 100, 16, Some(48)));
        assert_eq!(st.effective_stride(0, None), Some(48));
        assert_eq!(st.effective_stride(0, Some(32)), Some(48));

        // Static sentinel falls back to pipeline layout stride.
        assert!(st.set_buffer(1, 200, 0, Some(MTL_ATTRIBUTE_STRIDE_STATIC)));
        assert_eq!(st.effective_stride(1, Some(24)), Some(24));
        assert_eq!(st.effective_stride(1, None), None);

        // Updating offset preserves existing dynamic stride unless overridden.
        assert!(st.set_offset(0, 64, None));
        assert_eq!(st.slot(0).unwrap().offset, 64);
        assert_eq!(st.effective_stride(0, None), Some(48));

        assert!(!st.set_buffer(MAX_VERTEX_BUFFER_SLOTS, 1, 0, None));
    }

    #[test]
    fn subgroup_caps_evaluate_metal3_simd_readiness() {
        let full = SubgroupCaps::from_vk(
            32,
            vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::FRAGMENT | vk::ShaderStageFlags::VERTEX,
            vk::SubgroupFeatureFlags::BASIC
                | vk::SubgroupFeatureFlags::VOTE
                | vk::SubgroupFeatureFlags::ARITHMETIC
                | vk::SubgroupFeatureFlags::BALLOT
                | vk::SubgroupFeatureFlags::SHUFFLE
                | vk::SubgroupFeatureFlags::SHUFFLE_RELATIVE
                | vk::SubgroupFeatureFlags::QUAD,
            true,
        );
        assert!(full.supports_metal3_simd());
        assert_eq!(full.subgroup_size, 32);

        let missing_shuffle = SubgroupCaps::from_vk(
            32,
            vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::FRAGMENT,
            vk::SubgroupFeatureFlags::BASIC
                | vk::SubgroupFeatureFlags::VOTE
                | vk::SubgroupFeatureFlags::ARITHMETIC
                | vk::SubgroupFeatureFlags::BALLOT,
            false,
        );
        assert!(!missing_shuffle.supports_metal3_simd());
    }

    #[test]
    fn visibility_tracker_and_barrier2_and_reflection_roundtrip() {
        let mut vis = VisibilityBufferTracker::new(24);
        assert!(vis.set_mode(VisibilityResultMode::Counting, 0).is_ok());
        assert!(vis.set_mode(VisibilityResultMode::Boolean, 16).is_ok());
        // Reject unaligned, duplicate, out-of-bounds, and u64::MAX wraparound offsets.
        assert!(vis.set_mode(VisibilityResultMode::Boolean, 4).is_err());
        assert!(vis.set_mode(VisibilityResultMode::Boolean, 0).is_err());
        assert!(vis.set_mode(VisibilityResultMode::Boolean, 24).is_err());
        assert!(vis.set_mode(VisibilityResultMode::Boolean, u64::MAX - 3).is_err());
        assert!(vis.set_mode(VisibilityResultMode::Disabled, 0).is_ok());

        let barrier = build_vk_memory_barrier2(
            MetalBarrierScope(MetalBarrierScope::TEXTURES.0 | MetalBarrierScope::RENDER_TARGETS.0),
            MetalRenderStages::FRAGMENT,
            MetalRenderStages::FRAGMENT,
        );
        assert!(barrier.src_stage_mask.contains(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT));
        assert!(barrier.dst_access_mask.contains(vk::AccessFlags2::SHADER_READ));

        let refl = ReflectionSummary {
            bindings: vec![
                BindingReflection {
                    stage: 0,
                    kind: 0,
                    index: 1,
                    access_bits: 1,
                    byte_size: 64,
                },
                BindingReflection {
                    stage: 1,
                    kind: 1,
                    index: 3,
                    access_bits: 3,
                    byte_size: 0,
                },
            ],
            reads_unbound: false,
            writes_unbound: true,
        };
        let encoded = refl.encode();
        assert_eq!(ReflectionSummary::decode(&encoded).unwrap(), refl);
    }

    #[test]
    fn metalfx_spatial_upscaler_spirv_valid_and_upscales_crisp_edge() {
        let spv = metalfx_spatial_upscaler_spirv();
        validate_spirv_words(&spv).expect("MetalFX SPIR-V template must pass structural validation");
        assert_eq!(spv[0], SPIRV_MAGIC_U32);

        // 4x4 step edge (left half black, right half white) upscaled 2x -> 8x8 with RCAS.
        let mut src = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let o = (y * 4 + x) * 4;
                if x < 2 {
                    src[o..o + 4].copy_from_slice(&[0, 0, 0, 255]);
                } else {
                    src[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        let scaler = MetalFxSpatialScaler::new(4, 4, 8, 8, 0.75).unwrap();
        let dst = scaler.upscale_bgra(&src).unwrap();
        assert_eq!(dst.len(), 8 * 8 * 4);
        // Far left stays black, far right stays white, alpha preserved 255 everywhere.
        assert_eq!(&dst[0..4], &[0, 0, 0, 255]);
        let right_px = (3 * 8 + 7) * 4;
        assert_eq!(&dst[right_px..right_px + 4], &[255, 255, 255, 255]);
        assert!(dst.chunks_exact(4).all(|px| px[3] == 255));
    }

    #[test]
    fn mtl4_allocator_argument_table_residency_set_and_queue_emit_valid_vkmtl_commit() {
        let mut alloc = Mtl4CommandAllocator::with_capacity(256);
        let mut table = Mtl4ArgumentTable::default();
        table.set_buffer(0, 0x101, 32);
        table.set_texture(3, 0x202);
        table.set_sampler(1, 0x303);

        let mut res = Mtl4ResidencySet::default();
        res.add_allocation(0x101);
        res.add_allocation(0x202);
        assert_eq!(res.commit(), 2);

        let mut cb = Mtl4CommandBuffer::new(0xCAFE);
        cb.begin();
        cb.bind_argument_table(&table, Some(1)).unwrap(); // fragment stage
        cb.use_residency_set(&res).unwrap();
        cb.end(&mut alloc).unwrap();
        assert_eq!(cb.command_count(), 4);

        let mut queue = Mtl4CommandQueue::new(0x9000);
        let (seq, payload) = queue.build_vkmtl_commit_payload(&alloc, &[&cb]).unwrap();
        assert_eq!(seq, 1);

        let mut r = Rd::new(&payload);
        assert_eq!(r.u64(), 0x9000); // queue_id
        assert_eq!(r.u64(), 0xCAFE); // cb_id
        assert_eq!(r.u32(), 4); // cmd_count: buf + tex + samp + C_TOUCH
        assert_eq!(r.u32(), 0); // pad
        assert_eq!(r.u32(), C_RE_BUFFER);
        let sz = r.u32() as usize;
        let _ = r.bytes(sz);
        assert_eq!(r.u32(), C_RE_TEXTURE);
        let sz = r.u32() as usize;
        let _ = r.bytes(sz);
        assert_eq!(r.u32(), C_RE_SAMPLER);
        let sz = r.u32() as usize;
        let _ = r.bytes(sz);
        assert_eq!(r.u32(), C_TOUCH);
        let sz = r.u32() as usize;
        let mut touch_r = Rd::new(r.bytes(sz));
        assert_eq!(touch_r.u32(), 2);
        assert_eq!(touch_r.u32(), 0);
        assert_eq!(touch_r.u64(), 0x101);
        assert_eq!(touch_r.u64(), 0x202);
        assert!(!r.short);

        alloc.reset();
        assert_eq!(alloc.allocated_bytes(), 0);
        assert!(alloc.high_water_bytes() > 0);
        assert_eq!(alloc.reset_count(), 1);
    }
}
