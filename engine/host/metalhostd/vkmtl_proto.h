// VKMTL wire protocol: metalhostd (Darling, our MTLDevice classes) <-> mtlvk (native Linux, Vulkan).
// One AF_UNIX stream connection per metalhostd process. All integers little-endian, fields naturally
// aligned, no padding beyond what is written here. linux/mtlvk/src/proto.rs mirrors this file.
//
// Every message: vkmtl_hdr + `size` payload bytes. Requests that expect a reply carry a nonzero seq;
// the reply has op | VKMTL_REPLY and the same seq. Messages without reply are processed in order, so a
// later request observes earlier ones. mtlvk also sends unsolicited events (seq 0): VKMTL_EV_*.
// File descriptors (memfds of buffer memory) travel as SCM_RIGHTS on the sendmsg of their message.
#ifndef VKMTL_PROTO_H
#define VKMTL_PROTO_H
#include <stdint.h>

#define VKMTL_SOCKET_DEFAULT "/tmp/x86sim-mtlvk.sock"
#define VKMTL_VERSION 1
#define VKMTL_CAP_ALLOC_SURFACE 1u
// Broker appends u64 logical size and u64 page-rounded mapping size. BUF_NEW can reopen the canonical buffer by fd.
#define VKMTL_CAP_BROKER_SURFACE 2u
// 48-byte broker request with pitch and mapped zero asks for driver layout.
// Success returns pitch in reply word 1. Zero logical requests pitch * height; nonzero fixes it. fd size is the mapping length.
#define VKMTL_CAP_SURFACE_PITCH 4u
// Broker queries driver layout (TEX_SURFACE_LAYOUT) and binds an unpublished caller-owned memfd (TEX_BIND_SURFACE).
#define VKMTL_CAP_BROKER_SURFACE_FD 8u
// Broker may recycle parked GPU surfaces across IOSurface lifetimes and clear cached alpha_state via TEX_RESET_SURFACE.
#define VKMTL_CAP_BROKER_SURFACE_RESET 16u
// mtlvk proactively pushes modified _copied buffer bytes via VKMTL_EV_BUF_DATA ahead of VKMTL_EV_CB_DONE,
// eliminating the synchronous VKMTL_BUF_READ round-trip per frame over cross-VM bridges.
#define VKMTL_CAP_PUSH_READBACK 32u
// mtlvk appends shader buffer write-slot bitmasks to VKMTL_CPS_NEW / VKMTL_RPS_NEW success replies so
// read-only uniform/vertex buffers skip GPU->CPU readback and never race with concurrent CPU ring writes.
#define VKMTL_CAP_SHADER_WRITE_MASKS 64u
// mtlvk accepts VKMTL_C_TOUCH records listing resources reached indirectly (argument buffers / heaps, #330).
#define VKMTL_CAP_TOUCH 128u

typedef struct { uint32_t op, size; uint64_t seq; } vkmtl_hdr;

enum {
	VKMTL_REPLY = 0x80000000u,

	// {u32 version, u32 pid[, u32 clientCaps]} -> {u64 registryID, u64 recommendedMaxWorkingSetSize, u64 maxBufferLength,
	//  u32 hasUnifiedMemory, u32 nameLen, char name[nameLen], optional trailing u32 capabilities (absent = 0),
	//  optional trailing u32 linearAlignment (absent/0 = 256)}
	VKMTL_HELLO = 1,
	// {u64 id, u64 length, u64 options, u64 fdOffset, u32 hasFd, u32 shared} + fd -> {i32 status, u32 copied, u64 gpuAddress}
	// A recognized broker buffer appends u32 1 to the reply. A synchronized IOSurface attachment
	// over that buffer appends u32 1 to TEX_NEW_BUF. All ordinary frames keep their original size.
	// hasFd=0: mtlvk allocates. shared=0: the fd is a snapshot (contents copied from the fd once).
	// copied=1 in the reply: mtlvk could not import the pages and keeps its own copy (see BUF_WRITE/READ).
	VKMTL_BUF_NEW = 2,
	// {u64 id, ...}  (one or more object IDs; batched deletes share the same opcode)
	VKMTL_OBJ_DEL = 3,
	// {u64 id, vkmtl_texdesc} -> {i32 status, u32 pad, u64 gpuResourceID (the runtime's)}
	VKMTL_TEX_NEW = 4,
	// {u64 id, vkmtl_region, u32 level, u32 slice, u64 bytesPerRow, u64 bytesPerImage, u64 dataLen, data}
	VKMTL_TEX_REPLACE = 5,
	// {u64 id, vkmtl_region, u32 level, u32 slice, u64 bytesPerRow, u64 bytesPerImage, u64 dataLen}
	//   -> {i32 status, u32 pad, u64 dataLen, data}
	VKMTL_TEX_GETBYTES = 6,
	// {u64 id}
	VKMTL_QUEUE_NEW = 7,
	// {u64 queue, u64 cb, u32 count, u32 pad, commands...}; async VKMTL_EV_CB_DONE when it completes
	VKMTL_CB_COMMIT = 8,
	// {u64 id, u32 shared, u32 pad}
	VKMTL_EVENT_NEW = 9,
	// {u64 id, u64 value}
	VKMTL_EVENT_SET = 10,
	// {u64 id} -> {u64 value}
	VKMTL_EVENT_GET = 11,
	// copy fallback for buffers mtlvk could not import: {u64 id, u64 offset, u64 len, data}
	VKMTL_BUF_WRITE = 12,
	// {u64 id, u64 offset, u64 len} -> {i32 status, u32 pad, data[len]}
	VKMTL_BUF_READ = 13,
	// {} -> {}  (a barrier: everything sent before has been processed)
	VKMTL_SYNC = 14,
	// stage 4 (compute). Errors come back as {u32 len, char text[len]} at the end of the reply.
	// {u64 id, u64 len, metallib[len]} -> {i32 status, u32 count, count x {u32 functionType, u32 nameLen, name}, err}
	VKMTL_LIB_NEW = 15,
	// {u64 id, u64 library, u32 nameLen, u32 nconst, name, nconst x vkmtl_fconst + bytes} -> {i32 status, u32 functionType, err}
	VKMTL_FUNC_NEW = 16,
	// {u64 id, u64 function, u32 maxTotalThreadsPerThreadgroup, u32 tgSizeIsMultipleOfTEW}
	//   [x86Sim, optional: u32 hasStageInput, u32 indexType, u32 indexBufferIndex, u32 nlayouts, u32 nattrs, u32 pad,
	//    nlayouts x vkmtl_vlayout (stride ~0: MTLBufferLayoutStrideDynamic), nattrs x vkmtl_vattr (MTLAttributeFormat)]
	//   -> {i32 status, u32 threadExecutionWidth, u32 maxTotalThreadsPerThreadgroup, u32 staticThreadgroupMemoryLength,
	//       [optional when VKMTL_CAP_SHADER_WRITE_MASKS negotiated & status==0: u32 csWriteMask, u32 flags (bit0=writesUnbound)], err}
	VKMTL_CPS_NEW = 17,
	// {u64 id, vkmtl_samplerdesc} -> {i32 status, u32 pad, u64 gpuResourceID}
	VKMTL_SAMPLER_NEW = 18,
	// stage 5 (render).
	// {u64 id, vkmtl_rpsdesc, nlayouts x vkmtl_vlayout, nattrs x vkmtl_vattr}
	//   -> {i32 status, u32 pad,
	//       [optional when VKMTL_CAP_SHADER_WRITE_MASKS negotiated & status==0: u32 vtxWriteMask, u32 fragWriteMask, u32 flags (bit0=writesUnbound)], err}
	VKMTL_RPS_NEW = 19,
	// {u64 id, vkmtl_dssdesc} -> {i32 status, u32 pad}
	VKMTL_DSS_NEW = 20,
	// a texture over a buffer's bytes (IOSurface plane, or newTextureWithDescriptor:offset:bytesPerRow:):
	// {u64 id, u64 buffer, vkmtl_texdesc, u64 offset, u64 bytesPerRow, u32 iosurface, u32 planar} -> as TEX_NEW
	VKMTL_TEX_NEW_BUF = 21,
	// x86Sim: a texture view: {u64 id, u64 parent, u32 pixelFormat, u32 textureType, u64 levelStart, u64 levelCount,
	//  u64 sliceStart, u64 sliceCount, u32 hasSwizzle, u32 swizzle (r,g,b,a bytes)} -> as TEX_NEW
	VKMTL_TEX_VIEW = 22,
	// Allocate a fresh shared packed color plane (BGRA8/RGBA8/BGR10A2/RGB10A2/RGBA16F). No request fd; seq must be nonzero.
	// {u64 id, u32 width,height,pixelFormat,usage, u64 bytesPerRow} -> as TEX_NEW,
	// with one initialized memfd attached to the success reply header via SCM_RIGHTS.
	VKMTL_TEX_ALLOC_SURFACE = 23,
	// x86Sim: 1-way notification that a buffer's GPU address (or a buffer-backed texture's gpuResourceID)
	// was observed by the guest: {u64 id}. Sticky until OBJ_DEL; mtlvk conservatively syncs any mirrored
	// buffer marked exposed on every command buffer even if absent from its command stream.
	VKMTL_BUF_ADDR_EXPOSED = 24,
	// Query direct broker surface layout without allocating. No request fd; seq must be nonzero.
	// {u32 width, height, pixelFormat, usage, u64 pitch, logical} -> {i32 status, u32 pitch, u64 logical, mapped}.
	// pitch=0 negotiates the driver's linear pitch; logical=0 derives pitch * height.
	VKMTL_TEX_SURFACE_LAYOUT = 25,
	// Bind an unpublished, shrink-sealed, page-aligned memfd as a shared packed color broker plane
	// (BGRA8/RGBA8/BGR10A2/RGB10A2/RGBA16F).
	// {u64 id, u32 width, height, pixelFormat, usage, u64 pitch, logical, mapped} + 1 SCM_RIGHTS fd -> as TEX_NEW.
	// seq must be nonzero. On success the pages are zeroed after the initial layout transition and registered by (dev, ino).
	VKMTL_TEX_BIND_SURFACE = 26,
	// 1-way notification from iosurfaced when a pooled broker plane is recycled for a new IOSurface:
	// {u64 id}. Clears cached alpha_state on the underlying BrokerPlane so stale opacity never leaks.
	VKMTL_TEX_RESET_SURFACE = 27,

	// async from mtlvk: {u64 cb, u32 status (MTLCommandBufferStatus), u32 error (MTLCommandBufferError),
	//  double gpuStart, double gpuEnd}
	VKMTL_EV_CB_DONE = 100,
	// async from mtlvk: {u64 event, u64 value}  (a shared event's value changed on the GPU)
	VKMTL_EV_EVENT = 101,
	// async from mtlvk (when VKMTL_CAP_PUSH_READBACK negotiated):
	// {u64 cb, u64 buf, u64 offset, u64 len, u8 data[len]} delivered ahead of VKMTL_EV_CB_DONE
	VKMTL_EV_BUF_DATA = 102,
};

typedef struct {
	uint32_t textureType, pixelFormat;   // MTLTextureType, MTLPixelFormat
	uint64_t width, height, depth;
	uint32_t mipmapLevelCount, sampleCount;
	uint64_t arrayLength;
	uint64_t resourceOptions;            // MTLResourceOptions (cpu cache | storage | hazard)
	uint64_t usage;                      // MTLTextureUsage
	uint32_t swizzle;                    // MTLTextureSwizzleChannels packed r,g,b,a bytes
	uint32_t allowGPUOptimizedContents;
} vkmtl_texdesc;

typedef struct { uint64_t x, y, z, w, h, d; } vkmtl_region;

// Fixed fields preceding the borrowed body of an upload.
typedef struct { uint64_t id, offset, length; } vkmtl_buf_write;
typedef struct {
	uint64_t id;
	vkmtl_region region;
	uint32_t level, slice;
	uint64_t bytesPerRow, bytesPerImage, length;
} vkmtl_tex_replace;

// Commands of VKMTL_CB_COMMIT: {u32 kind, u32 size} + size bytes.
enum {
	// {u64 src, u64 srcOffset, u64 dst, u64 dstOffset, u64 size}
	VKMTL_C_COPY_BB = 1,
	// {u64 src, u64 srcOffset, u64 bytesPerRow, u64 bytesPerImage, u64 w, h, d, u64 dst, u32 slice, u32 level,
	//  u64 x, y, z, u64 options}
	VKMTL_C_COPY_BT = 2,
	// {u64 src, u32 slice, u32 level, u64 x, y, z, u64 w, h, d, u64 dst, u64 dstOffset, u64 bytesPerRow,
	//  u64 bytesPerImage, u64 options}
	VKMTL_C_COPY_TB = 3,
	// {u64 src, u32 slice, u32 level, u64 x, y, z, u64 w, h, d, u64 dst, u32 slice, u32 level, u64 x, y, z}
	VKMTL_C_COPY_TT = 4,
	// {u64 buffer, u64 start, u64 length, u32 value, u32 pad}
	VKMTL_C_FILL = 5,
	// {u64 texture}
	VKMTL_C_MIPMAPS = 6,
	// vkmtl_pass: begins a render encoder (ended by VKMTL_C_RE_END or any non-render command)
	VKMTL_C_RENDER_PASS = 7,
	// {u64 event, u64 value}
	VKMTL_C_SIGNAL = 8,
	// {u64 event, u64 value} (16 B, unbounded) or {u64 event, u64 value, u64 timeout_ms} (24 B, bounded;
	// 0 or UINT64_MAX = unbounded; timeout completes CB with status=5 Error, error=2 Timeout, darwinkit#98)
	VKMTL_C_WAIT = 9,
	// compute encoder: BEGIN, state and dispatches, END (stage 4)
	VKMTL_C_CS_BEGIN = 10,      // {u32 dispatchType, u32 pad}
	VKMTL_C_CS_PIPELINE = 11,   // {u64 pipelineState}
	VKMTL_C_CS_BUFFER = 12,     // {u64 buffer (0: unbind), u64 offset, u32 index, u32 pad}
	VKMTL_C_CS_BYTES = 13,      // {u32 index, u32 len, bytes[len]}
	VKMTL_C_CS_TEXTURE = 14,    // {u64 texture (0: unbind), u32 index, u32 pad}
	VKMTL_C_CS_SAMPLER = 15,    // {u64 sampler (0: unbind), u32 index, u32 hasLod, f32 lodMin, f32 lodMax}
	VKMTL_C_CS_TGMEM = 16,      // {u32 length, u32 index}
	VKMTL_C_CS_DISPATCH = 17,   // {u32 kind (0 dispatchThreads, 1 dispatchThreadgroups), u32 pad, u64 grid[3], u64 group[3]}
	VKMTL_C_CS_BARRIER = 18,    // {u64 scope (MTLBarrierScope)}
	VKMTL_C_CS_USE = 19,        // {u64 resource, u32 usage (MTLResourceUsage), u32 isTexture}
	VKMTL_C_CS_END = 20,        // {}
	VKMTL_C_CS_BUFFER_OFFSET = 21, // {u64 offset, u32 index, u32 pad}
	VKMTL_C_CS_DISPATCH_INDIRECT = 22, // {u64 indirectBuffer, u64 indirectOffset, u64 group[3]}  (MTLDispatchThreadgroupsIndirectArguments)
	VKMTL_C_CS_STAGE_IN_REGION = 23, // {u64 origin[3], u64 size[3]}  (setStageInRegion:; mtlvk starts each encoder at 0/0)
	// render encoder (stage 5): VKMTL_C_RENDER_PASS begins it, then state and draws, then RE_END
	// (stage: 0 vertex, 1 fragment)
	VKMTL_C_RE_PIPELINE = 30,   // {u64 renderPipelineState}
	VKMTL_C_RE_BUFFER = 31,     // {u64 buffer (0: unbind), u64 offset, u32 stage, u32 index}
	VKMTL_C_RE_BYTES = 32,      // {u32 stage, u32 index, u32 len, u32 pad, bytes[len]}
	VKMTL_C_RE_TEXTURE = 33,    // {u64 texture (0: unbind), u32 stage, u32 index}
	VKMTL_C_RE_SAMPLER = 34,    // {u64 sampler (0: unbind), u32 stage, u32 index, u32 hasLod, f32 lodMin, f32 lodMax, u32 pad}
	VKMTL_C_RE_BUFFER_OFFSET = 35, // {u64 offset, u32 stage, u32 index}
	VKMTL_C_RE_VIEWPORT = 36,   // {f64 x, y, w, h, znear, zfar}
	VKMTL_C_RE_SCISSOR = 37,    // {u64 x, y, w, h}
	VKMTL_C_RE_CULL = 38,       // {u32 MTLCullMode, u32 pad}
	VKMTL_C_RE_WINDING = 39,    // {u32 MTLWinding, u32 pad}
	VKMTL_C_RE_FILL = 40,       // {u32 MTLTriangleFillMode, u32 pad}
	VKMTL_C_RE_DEPTH_BIAS = 41, // {f32 bias, f32 slope, f32 clamp, u32 pad}
	VKMTL_C_RE_STENCIL_REF = 42, // {u32 front, u32 back}
	VKMTL_C_RE_BLEND_COLOR = 43, // {f32 r, g, b, a}
	VKMTL_C_RE_DSS = 44,        // {u64 depthStencilState (0: default)}
	VKMTL_C_RE_DEPTH_CLIP = 45, // {u32 MTLDepthClipMode, u32 pad}
	VKMTL_C_RE_DRAW = 46,       // {u32 primitive, u32 vertexStart, u32 vertexCount, u32 instanceCount, u32 baseInstance, u32 pad}
	VKMTL_C_RE_DRAW_INDEXED = 47, // {u32 primitive, u32 indexCount, u32 indexType, u32 instanceCount, u64 indexBuffer,
	                              //  u64 indexOffset, i32 baseVertex, u32 baseInstance}
	VKMTL_C_RE_END = 48,        // {}  (store actions set late are already in the pass: it is sent at endEncoding)
	VKMTL_C_RE_USE = 49,        // {u64 resource, u32 usage, u32 isTexture}
	// Platforms 1 (watchOS faces): draws whose arguments a buffer holds (MTLDraw[Indexed]PrimitivesIndirectArguments)
	VKMTL_C_RE_DRAW_INDIRECT = 50, // {u32 primitive, u32 pad, u64 indirectBuffer, u64 indirectOffset}
	VKMTL_C_RE_DRAW_INDEXED_INDIRECT = 51, // {u32 primitive, u32 indexType, u64 indexBuffer, u64 indexOffset,
	                                       //  u64 indirectBuffer, u64 indirectOffset}
	VKMTL_C_RE_VIEWPORTS = 52,  // {u32 count, u32 pad, f64 viewport[count][6]}  (x, y, w, h, znear, zfar each; [[viewport_array_index]])
	VKMTL_C_RE_SCISSORS = 53,   // {u32 count, u32 pad, u64 rect[count][4]}
	// #330: {u32 count, u32 pad, u64 ids[count]} resources reached indirectly (argument buffers, heaps)
	VKMTL_C_TOUCH = 60,
};

// VKMTL_RPS_NEW
typedef struct {
	uint32_t pixelFormat, blendingEnabled, srcRGB, dstRGB, rgbOp, srcAlpha, dstAlpha, alphaOp, writeMask, pad;
} vkmtl_colorattachment;
typedef struct {
	uint64_t vertexFunction, fragmentFunction;   // VKMTLFunction ids (fragment 0: none)
	vkmtl_colorattachment color[8];
	uint32_t depthFormat, stencilFormat, rasterSampleCount, alphaToCoverage, alphaToOne, rasterizationEnabled;
	uint32_t inputPrimitiveTopology, hasVertexDescriptor, nlayouts, nattrs;
} vkmtl_rpsdesc;
typedef struct { uint32_t index, stride, stepFunction, stepRate; } vkmtl_vlayout;
typedef struct { uint32_t index, format, offset, bufferIndex; } vkmtl_vattr;

// VKMTL_DSS_NEW (MTLStencilDescriptor fields; enabled=0: that face's descriptor is nil)
typedef struct { uint32_t enabled, compare, stencilFail, depthFail, depthStencilPass, readMask, writeMask, pad; } vkmtl_stencil;
typedef struct { uint32_t depthCompare, depthWrite; vkmtl_stencil front, back; } vkmtl_dssdesc;

// function constant value of VKMTL_FUNC_NEW: index (or ~0 with a name), MTLDataType, value size, name length;
// followed by the name and the value bytes.
typedef struct { uint32_t index, type, size, nameLen; } vkmtl_fconst;

typedef struct {
	uint32_t minFilter, magFilter, mipFilter, sAddress, tAddress, rAddress, borderColor, normalized;
	float lodMinClamp, lodMaxClamp;
	uint32_t lodAverage, maxAnisotropy, compareFunction, supportArgumentBuffers;
} vkmtl_samplerdesc;

#define VKMTL_MAX_COLOR 8
typedef struct {
	uint64_t texture;          // 0: none
	uint32_t level, slice, depthPlane, loadAction, storeAction, pad;
	double clear[4];           // colour; depth uses clear[0], stencil (uint) clear[1]
	uint64_t resolveTexture;   // 0: none
	uint32_t resolveLevel, resolveSlice;
} vkmtl_attachment;

typedef struct {
	vkmtl_attachment color[VKMTL_MAX_COLOR], depth, stencil;
	uint64_t renderTargetWidth, renderTargetHeight, renderTargetArrayLength, defaultRasterSampleCount;
} vkmtl_pass;

#endif
