// Command lists of VKMTL_CB_COMMIT and request payloads, built in place (little-endian, as on the wire).
#ifndef VKMTL_CMD_H
#define VKMTL_CMD_H
#include "vkmtl_proto.h"
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct { char* p; size_t n, cap; } wbuf;

// n (> 0) more bytes at the end of b, grown as needed, for the caller to fill in place.
static inline char* wb_reserve(wbuf* b, size_t n) {
	if (b->n + n > b->cap) {
		size_t cap = (b->n + n) * 2 + 64;
		char* p = realloc(b->p, cap);
		if (!p) abort();
		b->p = p; b->cap = cap;
	}
	char* w = b->p + b->n;
	b->n += n;
	return w;
}
static inline void wb_put(wbuf* b, const void* v, size_t n) { if (n) memcpy(wb_reserve(b, n), v, n); }
static inline void wb_u32(wbuf* b, uint32_t v) { wb_put(b, &v, 4); }
static inline void wb_u64(wbuf* b, uint64_t v) { wb_put(b, &v, 8); }

// Appends one command {u32 kind, u32 size, prefix, body}: its space is reserved once and the fixed fields (prefix)
// and the caller's bytes (body) are copied straight into it, with no intermediate buffer. -1 (nothing appended) when
// prefix and body would not fit the u32 size.
static inline int wb_cmd(wbuf* b, uint32_t kind, const void* prefix, uint32_t prefix_size, const void* body, size_t body_size) {
	if (body_size > UINT32_MAX - prefix_size) return -1;
	uint32_t size = prefix_size + (uint32_t)body_size;
	char* w = wb_reserve(b, 8 + (size_t)size);
	memcpy(w, &kind, 4);
	memcpy(w + 4, &size, 4);
	if (prefix_size) memcpy(w + 8, prefix, prefix_size);
	if (body_size) memcpy(w + 8 + prefix_size, body, body_size);
	return 0;
}

// x86Sim: a render pass recorded straight into its command buffer's list. Where the encoder begins, its C_RENDER_PASS
// command is reserved (the pass as known then) and its commands follow in place; at endEncoding the final pass (the
// store actions set late) goes over the reservation, found by offset since the list moves as it grows. There is no
// list of the pass's own to grow by realloc and then copy whole into the command buffer's.
typedef struct { size_t at; uint32_t count; } wb_pass;  // the C_RENDER_PASS command's offset; the list's count before it

// Reserves the C_RENDER_PASS command (pass_size bytes of pass) at the end of b, counted in *count.
static inline wb_pass wb_pass_open(wbuf* b, uint32_t* count, const void* pass, uint32_t pass_size) {
	wb_pass at = { b->n, *count };
	(void)wb_cmd(b, VKMTL_C_RENDER_PASS, pass, pass_size, NULL, 0);  // cannot fail: no body
	(*count)++;
	return at;
}
// The final pass over the reservation.
static inline void wb_pass_patch(wbuf* b, wb_pass at, const void* pass, uint32_t pass_size) {
	memcpy(b->p + at.at + 8, pass, pass_size);
}
// Takes the pass out of b (b and *count are as before wb_pass_open). Its commands (those after its C_RENDER_PASS) go to
// the end of out and their number onto *out_count; with out NULL they are dropped.
static inline void wb_pass_detach(wbuf* b, uint32_t* count, wb_pass at, uint32_t pass_size, wbuf* out, uint32_t* out_count) {
	size_t body = at.at + 8 + pass_size;
	if (out) {
		wb_put(out, b->p + body, b->n - body);
		*out_count += *count - at.count - 1;
	}
	b->n = at.at;
	*count = at.count;
}

// x86Sim: the last few distinct objects a command buffer kept for its commands (VKMTLCommandBuffer _keep). Apps bind the
// same pipeline, buffers and textures draw after draw, and each bind put the object in _keep once more: a retain then, a
// release at completion and one more entry for -vkSend to walk. p is never NULL.
#define WB_RECENT 8
typedef struct { const void* p[WB_RECENT]; uint32_t next; } wb_recent;

// 1 when p is among the last noted (nothing changes); otherwise p is noted over the oldest and the answer is 0.
static inline int wb_recent_note(wb_recent* r, const void* p) {
	for (uint32_t i = 0; i < WB_RECENT; i++)
		if (r->p[i] == p) return 1;
	r->p[r->next] = p;
	r->next = (r->next + 1) % WB_RECENT;
	return 0;
}
static inline void wb_recent_clear(wb_recent* r) { memset(r, 0, sizeof(*r)); }

// x86Sim: bounded per-queue LIFO pool of wbuf allocations for VKMTLCommandBuffer _cmds.
// Reuses command-list backing storage across frames instead of realloc-chaining from zero and freeing on every CB.
// Buffers larger than WB_POOL_MAX_CAP are freed rather than retained so a one-off huge CB cannot pin memory.
#define WB_POOL_MAX     8u
#define WB_POOL_MAX_CAP ((size_t)256 * 1024)

typedef struct {
	wbuf slots[WB_POOL_MAX];
	uint32_t count;
} wb_pool;

static inline void wb_pool_init(wb_pool* pool) { memset(pool, 0, sizeof(*pool)); }

// Pops a reusable buffer (length reset to 0, capacity preserved), or returns an empty wbuf {NULL, 0, 0}.
static inline wbuf wb_pool_take(wb_pool* pool) {
	if (pool->count == 0) {
		wbuf empty = { NULL, 0, 0 };
		return empty;
	}
	wbuf b = pool->slots[--pool->count];
	pool->slots[pool->count] = (wbuf){ NULL, 0, 0 };
	b.n = 0;
	return b;
}

// Returns b's backing buffer to the pool if non-NULL, within WB_POOL_MAX_CAP, and space remains; otherwise frees it.
// Always zeroes *b so the caller cannot double-free or alias pooled storage.
static inline void wb_pool_put(wb_pool* pool, wbuf* b) {
	if (b->p) {
		if (b->cap > 0 && b->cap <= WB_POOL_MAX_CAP && pool->count < WB_POOL_MAX) {
			wbuf kept = { b->p, 0, b->cap };
			pool->slots[pool->count++] = kept;
		} else {
			free(b->p);
		}
	}
	*b = (wbuf){ NULL, 0, 0 };
}

// Frees all pooled buffers (called from VKMTLCommandQueue -dealloc).
static inline void wb_pool_drain(wb_pool* pool) {
	for (uint32_t i = 0; i < pool->count; i++) {
		free(pool->slots[i].p);
		pool->slots[i] = (wbuf){ NULL, 0, 0 };
	}
	pool->count = 0;
}

// x86Sim: closed command-stream buffer reachability for selective _copied buffer sync on metalhostd.
// Mirrors mtlvk's BufferSyncTracker::record_command() so untouched _copied buffers skip both pushToGPU
// and pullFromGPU, read-only _copied buffers skip synchronous VKMTL_BUF_READ (pullFromGPU) stalls, and
// full-buffer Clear/DontCare render targets skip redundant pre-CB VKMTL_BUF_WRITE uploads.
enum {
	VK_SYNC_READ           = 1u,
	VK_SYNC_WRITE          = 2u,
	VK_SYNC_FULL_OVERWRITE = 4u,
};

// Mapping from a texture (buffer-backed or private) vkid to its dimensions and optional backing buffer vkid.
// Private/non-copied textures use buf_id == 0 so vk_scan_cb_sync can still verify co-attached pass dimensions.
typedef struct {
	uint64_t tex_id;
	uint64_t buf_id;
	uint32_t width;
	uint32_t height;
	uint8_t  shader_writable; // 1 when usage == 0 (unknown/all) or (usage & MTLTextureUsageShaderWrite)
	uint8_t  full_buf;        // 1 when single-plane non-view IOSurface texture covers the entire backing buffer
} vk_tex_backing;

// One tracked buffer for vk_scan_cb_sync(): caller initializes `id` and optional pre-existing `flags`
// (e.g. VK_SYNC_READ | VK_SYNC_WRITE for addr_exposed buffers); the scanner ORs VK_SYNC_READ / VK_SYNC_WRITE.
typedef struct {
	uint64_t id;
	uint8_t  flags;
} vk_sync_entry;

// Per-pipeline shader buffer write masks returned by mtlvk when VKMTL_CAP_SHADER_WRITE_MASKS is negotiated.
// Each bit `1u << slot` marks a buffer slot (0..31) that the shader may write.
typedef struct {
	uint64_t pipe_id;
	uint32_t vtx_write_mask;
	uint32_t frag_write_mask;
	uint32_t cs_write_mask;
	uint8_t  writes_unbound;
} vk_pipe_write_mask;

static inline const vk_pipe_write_mask* vk_sync_find_pipe(
	const vk_pipe_write_mask* pipes, size_t npipes, uint64_t pipe_id) {
	if (!pipe_id || !pipes) return NULL;
	for (size_t i = 0; i < npipes; i++) {
		if (pipes[i].pipe_id == pipe_id) return &pipes[i];
	}
	return NULL;
}

static inline uint32_t vk_rd_u32(const char* p) {
	uint32_t v;
	memcpy(&v, p, 4);
	return v;
}

static inline uint64_t vk_rd_u64(const char* p) {
	uint64_t v;
	memcpy(&v, p, 8);
	return v;
}

static inline void vk_sync_mark_buf(vk_sync_entry* bufs, size_t nbufs, uint64_t id, uint8_t flags) {
	if (!id) return;
	for (size_t i = 0; i < nbufs; i++) {
		if (bufs[i].id == id) {
			if (bufs[i].flags & VK_SYNC_FULL_OVERWRITE) {
				flags &= (uint8_t)~VK_SYNC_READ;
			}
			bufs[i].flags |= flags;
			return;
		}
	}
}

static inline void vk_sync_mark_bound_writes(vk_sync_entry* bufs, size_t nbufs,
	const uint64_t slots[32], uint32_t write_mask, int all_slots) {
	for (uint32_t s = 0; s < 32u; s++) {
		if (!slots[s]) continue;
		if (all_slots || (write_mask & (1u << s)) != 0u) {
			vk_sync_mark_buf(bufs, nbufs, slots[s], VK_SYNC_WRITE);
		}
	}
}

static inline void vk_sync_mark_full_overwrite(vk_sync_entry* bufs, size_t nbufs, uint64_t id, uint8_t write_flag) {
	if (!id) return;
	for (size_t i = 0; i < nbufs; i++) {
		if (bufs[i].id == id) {
			if ((bufs[i].flags & (VK_SYNC_READ | VK_SYNC_WRITE)) == 0u) {
				bufs[i].flags |= VK_SYNC_FULL_OVERWRITE;
			}
			bufs[i].flags |= write_flag;
			return;
		}
	}
}

static inline const vk_tex_backing* vk_sync_find_tex(const vk_tex_backing* texs, size_t ntexs, uint64_t tex_id) {
	if (!tex_id) return NULL;
	for (size_t i = 0; i < ntexs; i++) {
		if (texs[i].tex_id == tex_id) return &texs[i];
	}
	return NULL;
}

static inline void vk_sync_mark_tex(vk_sync_entry* bufs, size_t nbufs,
	const vk_tex_backing* texs, size_t ntexs, uint64_t tex_id, uint8_t flags) {
	const vk_tex_backing* tb = vk_sync_find_tex(texs, ntexs, tex_id);
	if (tb) vk_sync_mark_buf(bufs, nbufs, tb->buf_id, flags);
}

// Walks `count` commands in `cmds[0..cmds_len]` (the VKMTL_CB_COMMIT command stream) and sets
// VK_SYNC_READ / VK_SYNC_WRITE in `bufs[0..nbufs]` for every referenced buffer (directly or via `texs`).
// When `use_pipe_masks` is non-zero, shader buffer bindings (`C_RE_BUFFER` / `C_CS_BUFFER`) are tracked per
// encoder slot and marked `VK_SYNC_WRITE` at draws/dispatches only when the bound pipeline's write mask
// covers that slot (or fail-closed when the pipeline is unknown or `writes_unbound != 0`).
// Safe on truncated streams (stops cleanly at bounds without out-of-bounds reads).
static inline void vk_scan_cb_sync_with_pipelines(const char* cmds, size_t cmds_len, uint32_t count,
	vk_sync_entry* bufs, size_t nbufs, const vk_tex_backing* texs, size_t ntexs,
	const vk_pipe_write_mask* pipes, size_t npipes, int use_pipe_masks) {
	if (!nbufs || !cmds) return;
	uint64_t vtx_bufs[32];
	uint64_t frag_bufs[32];
	uint64_t cs_bufs[32];
	memset(vtx_bufs, 0, sizeof(vtx_bufs));
	memset(frag_bufs, 0, sizeof(frag_bufs));
	memset(cs_bufs, 0, sizeof(cs_bufs));
	uint64_t cur_rps = 0u;
	uint64_t cur_cps = 0u;
	size_t off = 0;
	for (uint32_t ci = 0; ci < count; ci++) {
		if (cmds_len - off < 8u) break;
		uint32_t kind = vk_rd_u32(cmds + off);
		uint32_t size = vk_rd_u32(cmds + off + 4u);
		off += 8u;
		if ((size_t)size > cmds_len - off) break;
		const char* body = cmds + off;
		off += (size_t)size;
		switch (kind) {
		case VKMTL_C_COPY_BB:
			if (size >= 24u) {
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 0u), VK_SYNC_READ);
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 16u), VK_SYNC_WRITE);
			}
			break;
		case VKMTL_C_COPY_BT:
			if (size >= 64u) {
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 0u), VK_SYNC_READ);
				vk_sync_mark_tex(bufs, nbufs, texs, ntexs, vk_rd_u64(body + 56u), VK_SYNC_WRITE);
			}
			break;
		case VKMTL_C_COPY_TB:
			if (size >= 72u) {
				vk_sync_mark_tex(bufs, nbufs, texs, ntexs, vk_rd_u64(body + 0u), VK_SYNC_READ);
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 64u), VK_SYNC_WRITE);
			}
			break;
		case VKMTL_C_COPY_TT:
			if (size >= 72u) {
				vk_sync_mark_tex(bufs, nbufs, texs, ntexs, vk_rd_u64(body + 0u), VK_SYNC_READ);
				vk_sync_mark_tex(bufs, nbufs, texs, ntexs, vk_rd_u64(body + 64u), VK_SYNC_WRITE);
			}
			break;
		case VKMTL_C_FILL:
			if (size >= 8u) {
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 0u), VK_SYNC_WRITE);
			}
			break;
		case VKMTL_C_MIPMAPS:
			if (size >= 8u) {
				vk_sync_mark_tex(bufs, nbufs, texs, ntexs, vk_rd_u64(body + 0u), VK_SYNC_READ | VK_SYNC_WRITE);
			}
			break;
		case VKMTL_C_RENDER_PASS:
			memset(vtx_bufs, 0, sizeof(vtx_bufs));
			memset(frag_bufs, 0, sizeof(frag_bufs));
			cur_rps = 0u;
			if (size >= (VKMTL_MAX_COLOR + 2u) * 80u) {
				int pass_dims_ok = (size >= sizeof(vkmtl_pass));
				uint64_t rt_w = pass_dims_ok ? vk_rd_u64(body + 800u) : 0u;
				uint64_t rt_h = pass_dims_ok ? vk_rd_u64(body + 808u) : 0u;
				uint32_t min_w = UINT32_MAX, min_h = UINT32_MAX;
				for (uint32_t a = 0; a < VKMTL_MAX_COLOR + 2u && pass_dims_ok; a++) {
					const char* rec = body + (size_t)a * 80u;
					uint64_t tex = vk_rd_u64(rec + 0u);
					uint32_t store_action = vk_rd_u32(rec + 24u);
					uint64_t rtex = vk_rd_u64(rec + 64u);
					int writes_res = (store_action == 2u || store_action == 3u || store_action == 4u);
					uint64_t att_ids[2] = { tex, writes_res ? rtex : 0u };
					for (int k = 0; k < 2; k++) {
						if (!att_ids[k]) continue;
						const vk_tex_backing* ab = vk_sync_find_tex(texs, ntexs, att_ids[k]);
						if (!ab || ab->width == 0u || ab->height == 0u) {
							pass_dims_ok = 0;
							break;
						}
						if (ab->width < min_w) min_w = ab->width;
						if (ab->height < min_h) min_h = ab->height;
					}
				}
				for (uint32_t a = 0; a < VKMTL_MAX_COLOR + 2u; a++) {
					const char* rec = body + (size_t)a * 80u;
					uint64_t tex = vk_rd_u64(rec + 0u);
					uint32_t load_action = vk_rd_u32(rec + 20u);
					uint32_t store_action = vk_rd_u32(rec + 24u);
					uint64_t rtex = vk_rd_u64(rec + 64u);
					int writes_att = (store_action != 0u && store_action != 2u);
					int writes_res = (store_action == 2u || store_action == 3u || store_action == 4u);
					if (tex) {
						const vk_tex_backing* tb = vk_sync_find_tex(texs, ntexs, tex);
						if (tb && tb->buf_id) {
							int full_area = pass_dims_ok && tb->full_buf
								&& tb->width > 0u && tb->height > 0u
								&& min_w >= tb->width && min_h >= tb->height
								&& (rt_w == 0u || rt_w >= (uint64_t)tb->width)
								&& (rt_h == 0u || rt_h >= (uint64_t)tb->height);
							if (full_area && (load_action == 0u || load_action == 2u)) {
								uint8_t wf = writes_att ? (uint8_t)VK_SYNC_WRITE : 0u;
								vk_sync_mark_full_overwrite(bufs, nbufs, tb->buf_id, wf);
							} else {
								uint8_t wf = (!tb->full_buf || writes_att) ? (uint8_t)VK_SYNC_WRITE : 0u;
								vk_sync_mark_buf(bufs, nbufs, tb->buf_id, (uint8_t)(VK_SYNC_READ | wf));
							}
						}
					}
					if (rtex && writes_res) {
						const vk_tex_backing* rtb = vk_sync_find_tex(texs, ntexs, rtex);
						if (rtb && rtb->buf_id) {
							int full_area = pass_dims_ok && rtb->full_buf
								&& rtb->width > 0u && rtb->height > 0u
								&& min_w >= rtb->width && min_h >= rtb->height
								&& (rt_w == 0u || rt_w >= (uint64_t)rtb->width)
								&& (rt_h == 0u || rt_h >= (uint64_t)rtb->height);
							if (full_area) {
								vk_sync_mark_full_overwrite(bufs, nbufs, rtb->buf_id, VK_SYNC_WRITE);
							} else {
								vk_sync_mark_buf(bufs, nbufs, rtb->buf_id, VK_SYNC_WRITE);
							}
						}
					}
				}
			}
			break;
		case VKMTL_C_CS_BEGIN:
		case VKMTL_C_CS_END:
			memset(cs_bufs, 0, sizeof(cs_bufs));
			cur_cps = 0u;
			break;
		case VKMTL_C_CS_PIPELINE:
			if (size >= 8u) cur_cps = vk_rd_u64(body + 0u);
			break;
		case VKMTL_C_CS_BYTES:
			if (size >= 4u) {
				uint32_t idx = vk_rd_u32(body + 0u);
				if (idx < 32u) cs_bufs[idx] = 0u;
			}
			break;
		case VKMTL_C_CS_BUFFER:
			if (size >= 8u) {
				uint64_t bid = vk_rd_u64(body + 0u);
				if (!use_pipe_masks || size < 20u) {
					vk_sync_mark_buf(bufs, nbufs, bid, VK_SYNC_READ | VK_SYNC_WRITE);
				} else {
					uint32_t idx = vk_rd_u32(body + 16u);
					if (bid) vk_sync_mark_buf(bufs, nbufs, bid, VK_SYNC_READ);
					if (idx < 32u) cs_bufs[idx] = bid;
					else if (bid) vk_sync_mark_buf(bufs, nbufs, bid, VK_SYNC_WRITE);
				}
			}
			break;
		case VKMTL_C_CS_DISPATCH:
			if (use_pipe_masks) {
				const vk_pipe_write_mask* pm = vk_sync_find_pipe(pipes, npipes, cur_cps);
				int all = (!pm || pm->writes_unbound);
				vk_sync_mark_bound_writes(bufs, nbufs, cs_bufs, pm ? pm->cs_write_mask : 0u, all);
			}
			break;
		case VKMTL_C_RE_END:
			memset(vtx_bufs, 0, sizeof(vtx_bufs));
			memset(frag_bufs, 0, sizeof(frag_bufs));
			cur_rps = 0u;
			break;
		case VKMTL_C_RE_PIPELINE:
			if (size >= 8u) cur_rps = vk_rd_u64(body + 0u);
			break;
		case VKMTL_C_RE_BYTES:
			if (size >= 8u) {
				uint32_t stage = vk_rd_u32(body + 0u);
				uint32_t idx = vk_rd_u32(body + 4u);
				if (idx < 32u) {
					if (stage == 0u) vtx_bufs[idx] = 0u;
					else if (stage == 1u) frag_bufs[idx] = 0u;
				}
			}
			break;
		case VKMTL_C_RE_BUFFER:
			if (size >= 8u) {
				uint64_t bid = vk_rd_u64(body + 0u);
				if (!use_pipe_masks || size < 24u) {
					vk_sync_mark_buf(bufs, nbufs, bid, VK_SYNC_READ | VK_SYNC_WRITE);
				} else {
					uint32_t stage = vk_rd_u32(body + 16u);
					uint32_t idx = vk_rd_u32(body + 20u);
					if (bid) vk_sync_mark_buf(bufs, nbufs, bid, VK_SYNC_READ);
					if (idx < 32u && stage == 0u) vtx_bufs[idx] = bid;
					else if (idx < 32u && stage == 1u) frag_bufs[idx] = bid;
					else if (bid) vk_sync_mark_buf(bufs, nbufs, bid, VK_SYNC_WRITE);
				}
			}
			break;
		case VKMTL_C_CS_TEXTURE:
		case VKMTL_C_RE_TEXTURE:
			if (size >= 8u) {
				const vk_tex_backing* tb = vk_sync_find_tex(texs, ntexs, vk_rd_u64(body + 0u));
				if (tb) {
					uint8_t f = (uint8_t)(VK_SYNC_READ | (tb->shader_writable ? VK_SYNC_WRITE : 0u));
					vk_sync_mark_buf(bufs, nbufs, tb->buf_id, f);
				}
			}
			break;
		case VKMTL_C_CS_USE:
		case VKMTL_C_RE_USE:
			if (size >= 16u) {
				uint64_t res = vk_rd_u64(body + 0u);
				uint32_t usage = vk_rd_u32(body + 8u);
				uint32_t is_tex = vk_rd_u32(body + 12u);
				uint8_t f = (usage & 2u)
					? (uint8_t)(VK_SYNC_WRITE | ((usage & 5u) ? VK_SYNC_READ : 0u))
					: (uint8_t)VK_SYNC_READ;
				if (is_tex) vk_sync_mark_tex(bufs, nbufs, texs, ntexs, res, f);
				else vk_sync_mark_buf(bufs, nbufs, res, f);
			}
			break;
		case VKMTL_C_CS_DISPATCH_INDIRECT:
			if (size >= 8u) {
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 0u), VK_SYNC_READ);
			}
			if (use_pipe_masks) {
				const vk_pipe_write_mask* pm = vk_sync_find_pipe(pipes, npipes, cur_cps);
				int all = (!pm || pm->writes_unbound);
				vk_sync_mark_bound_writes(bufs, nbufs, cs_bufs, pm ? pm->cs_write_mask : 0u, all);
			}
			break;
		case VKMTL_C_RE_DRAW:
			if (use_pipe_masks) {
				const vk_pipe_write_mask* pm = vk_sync_find_pipe(pipes, npipes, cur_rps);
				int all = (!pm || pm->writes_unbound);
				vk_sync_mark_bound_writes(bufs, nbufs, vtx_bufs, pm ? pm->vtx_write_mask : 0u, all);
				vk_sync_mark_bound_writes(bufs, nbufs, frag_bufs, pm ? pm->frag_write_mask : 0u, all);
			}
			break;
		case VKMTL_C_RE_DRAW_INDEXED:
			if (size >= 24u) {
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 16u), VK_SYNC_READ);
			}
			if (use_pipe_masks) {
				const vk_pipe_write_mask* pm = vk_sync_find_pipe(pipes, npipes, cur_rps);
				int all = (!pm || pm->writes_unbound);
				vk_sync_mark_bound_writes(bufs, nbufs, vtx_bufs, pm ? pm->vtx_write_mask : 0u, all);
				vk_sync_mark_bound_writes(bufs, nbufs, frag_bufs, pm ? pm->frag_write_mask : 0u, all);
			}
			break;
		case VKMTL_C_RE_DRAW_INDIRECT:
			if (size >= 16u) {
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 8u), VK_SYNC_READ);
			}
			if (use_pipe_masks) {
				const vk_pipe_write_mask* pm = vk_sync_find_pipe(pipes, npipes, cur_rps);
				int all = (!pm || pm->writes_unbound);
				vk_sync_mark_bound_writes(bufs, nbufs, vtx_bufs, pm ? pm->vtx_write_mask : 0u, all);
				vk_sync_mark_bound_writes(bufs, nbufs, frag_bufs, pm ? pm->frag_write_mask : 0u, all);
			}
			break;
		case VKMTL_C_RE_DRAW_INDEXED_INDIRECT:
			if (size >= 32u) {
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 8u), VK_SYNC_READ);
				vk_sync_mark_buf(bufs, nbufs, vk_rd_u64(body + 24u), VK_SYNC_READ);
			}
			if (use_pipe_masks) {
				const vk_pipe_write_mask* pm = vk_sync_find_pipe(pipes, npipes, cur_rps);
				int all = (!pm || pm->writes_unbound);
				vk_sync_mark_bound_writes(bufs, nbufs, vtx_bufs, pm ? pm->vtx_write_mask : 0u, all);
				vk_sync_mark_bound_writes(bufs, nbufs, frag_bufs, pm ? pm->frag_write_mask : 0u, all);
			}
			break;
		default:
			break;
		}
	}
}

static inline void vk_scan_cb_sync(const char* cmds, size_t cmds_len, uint32_t count,
	vk_sync_entry* bufs, size_t nbufs, const vk_tex_backing* texs, size_t ntexs) {
	vk_scan_cb_sync_with_pipelines(cmds, cmds_len, count, bufs, nbufs, texs, ntexs, NULL, 0u, 0);
}

// x86Sim (darwinkit#98): appends VKMTL_C_WAIT as 16 bytes {event, value} when unbounded
// (timeout_ms == 0 or UINT32_MAX) or 24 bytes {event, value, (u64)timeout_ms} when bounded.
static inline int wb_cmd_wait(wbuf* b, uint64_t event_id, uint64_t value, uint32_t timeout_ms) {
	if (timeout_ms == 0u || timeout_ms == UINT32_MAX) {
		uint64_t c[2] = { event_id, value };
		return wb_cmd(b, VKMTL_C_WAIT, c, (uint32_t)sizeof(c), NULL, 0u);
	}
	uint64_t c[3] = { event_id, value, (uint64_t)timeout_ms };
	return wb_cmd(b, VKMTL_C_WAIT, c, (uint32_t)sizeof(c), NULL, 0u);
}

// x86Sim (darwinkit#98): head-of-line (HOL) watchdog policy for VKMTLCommandQueue.
// If an enqueued-but-uncommitted command buffer stalls committed buffers behind it longer than
// X86SIM_VKMTL_HOL_TIMEOUT_MS (default 1000 ms, clamped [100..10000] ms, 0 disables), evict the
// uncommitted head from the FIFO so ready command buffers flush and release gPending[sid].
enum {
	VK_HOL_TIMEOUT_MS_DEFAULT = 1000u,
	VK_HOL_TIMEOUT_MS_MIN     = 100u,
	VK_HOL_TIMEOUT_MS_MAX     = 10000u,
};

static inline uint64_t vk_parse_hol_timeout_ns(const char* env) {
	uint64_t ms = VK_HOL_TIMEOUT_MS_DEFAULT;
	if (env && *env) {
		char* end = NULL;
		long v = strtol(env, &end, 10);
		if (end != env && *end == '\0') {
			if (v <= 0) return 0u;
			if (v < (long)VK_HOL_TIMEOUT_MS_MIN) v = (long)VK_HOL_TIMEOUT_MS_MIN;
			if (v > (long)VK_HOL_TIMEOUT_MS_MAX) v = (long)VK_HOL_TIMEOUT_MS_MAX;
			ms = (uint64_t)v;
		}
	}
	return ms * 1000000ull;
}

static inline int vk_hol_should_evict(
	int head_ready,
	int has_ready_behind,
	uint64_t now_ns,
	uint64_t head_enqueued_ns,
	uint64_t hol_timeout_ns
) {
	if (hol_timeout_ns == 0u || head_ready || !has_ready_behind) return 0;
	if (now_ns < head_enqueued_ns) return 0;
	return (now_ns - head_enqueued_ns) >= hol_timeout_ns ? 1 : 0;
}
#endif
