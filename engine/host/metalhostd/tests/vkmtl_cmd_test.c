// x86Sim: vkmtl_cmd.h's in-place render pass (wb_pass_*) and command-buffer keep ring (wb_recent_*), with any host C
// compiler (no Metal, no Objective-C), from the repository root:
//   cc -std=c11 -O1 -Wall -Wextra -Werror -I host/metalhostd -o "$TMPDIR/vkmtl_cmd_test" host/metalhostd/tests/vkmtl_cmd_test.c
//   "$TMPDIR/vkmtl_cmd_test"
#include "vkmtl_cmd.h"
#include "vkmtl_event_ipc.h"
#include "iosurfaced_shm.h"
#include <stddef.h>
#include <stdio.h>

static int failures;
#define CHECK(c) do { if (!(c)) { fprintf(stderr, "%s:%d: CHECK(%s) failed\n", __FILE__, __LINE__, #c); failures++; } } while (0)

// mtlvk's pass() reads MAX_COLOR + 2 attachment records of 80 bytes and 4 u64 (conn.rs summarize: rec = 80)
_Static_assert(sizeof(vkmtl_attachment) == 80 && sizeof(vkmtl_pass) == 832, "vkmtl_pass wire size");
_Static_assert(offsetof(vkmtl_attachment, loadAction) == 20, "loadAction wire offset");
_Static_assert(offsetof(vkmtl_attachment, storeAction) == 24, "storeAction wire offset");
_Static_assert(offsetof(vkmtl_attachment, resolveTexture) == 64, "resolveTexture wire offset");
_Static_assert(offsetof(vkmtl_pass, renderTargetWidth) == 800, "renderTargetWidth wire offset");
_Static_assert(offsetof(vkmtl_pass, renderTargetHeight) == 808, "renderTargetHeight wire offset");
_Static_assert(VKMTL_BUF_ADDR_EXPOSED == 24, "VKMTL_BUF_ADDR_EXPOSED wire opcode");
_Static_assert(VKMTL_CAP_PUSH_READBACK == 32u, "VKMTL_CAP_PUSH_READBACK cap bit");
_Static_assert(VKMTL_EV_BUF_DATA == 102, "VKMTL_EV_BUF_DATA wire opcode");

static vkmtl_pass pass_with(uint32_t store) {
	vkmtl_pass p;
	memset(&p, 0, sizeof(p));
	p.color[0].texture = 0x51;
	p.color[0].loadAction = 2;
	p.color[0].storeAction = store;
	p.renderTargetWidth = 1206;
	p.renderTargetHeight = 2622;
	return p;
}

// n draws as a render encoder records them: a buffer, the draw's bytes (setVertexBytes:), the draw
static void draws(wbuf* b, uint32_t* count, uint32_t first, uint32_t n) {
	for (uint32_t i = first; i < first + n; i++) {
		struct { uint64_t b, o; uint32_t st, i; } buf = { 0x100 + i, 16u * i, 0, 1 };
		CHECK(wb_cmd(b, VKMTL_C_RE_BUFFER, &buf, sizeof(buf), NULL, 0) == 0);
		uint32_t pre[4] = { 0, 1, 12, 0 };
		const char k[12] = "constants!!";
		CHECK(wb_cmd(b, VKMTL_C_RE_BYTES, pre, sizeof(pre), k, sizeof(k)) == 0);
		uint32_t d[6] = { 3, 0, 6, 1, 0, 0 };
		CHECK(wb_cmd(b, VKMTL_C_RE_DRAW, d, sizeof(d), NULL, 0) == 0);
		*count += 3;
	}
}

// a command outside the pass (a blit, an event signal or wait): 16 bytes after its header
static void other(wbuf* b, uint32_t* count, uint32_t kind) {
	uint64_t c[2] = { 0xe0, kind };
	CHECK(wb_cmd(b, kind, c, sizeof(c), NULL, 0) == 0);
	(*count)++;
}

// what the encoder with a list of its own added at endEncoding: the final pass, that list, RE_END
static void end_with_list(wbuf* b, uint32_t* count, const vkmtl_pass* p, const wbuf* list, uint32_t listed) {
	CHECK(wb_cmd(b, VKMTL_C_RENDER_PASS, p, sizeof(*p), NULL, 0) == 0);
	wb_put(b, list->p, list->n);
	CHECK(wb_cmd(b, VKMTL_C_RE_END, NULL, 0, NULL, 0) == 0);
	*count += 1 + listed + 1;
}

static int same(const wbuf* a, uint32_t na, const wbuf* b, uint32_t nb) {
	return na == nb && a->n == b->n && memcmp(a->p, b->p, a->n) == 0;
}

// In place, the command buffer's list is byte for byte what the encoder's own list made of it, and the store action set
// after the draws is in the reserved C_RENDER_PASS though the list grew (and moved) under it meanwhile.
static void test_in_place_matches_own_list(void) {
	vkmtl_pass begun = pass_with(4 /* MTLStoreActionUnknown */), ended = pass_with(1 /* MTLStoreActionStore */);
	wbuf want = { NULL, 0, 0 }, list = { NULL, 0, 0 }, got = { NULL, 0, 0 };
	uint32_t nwant = 0, nlist = 0, ngot = 0;
	other(&want, &nwant, VKMTL_C_SIGNAL);
	draws(&list, &nlist, 0, 300);
	end_with_list(&want, &nwant, &ended, &list, nlist);
	other(&want, &nwant, VKMTL_C_WAIT);

	other(&got, &ngot, VKMTL_C_SIGNAL);
	wb_pass at = wb_pass_open(&got, &ngot, &begun, (uint32_t)sizeof(begun));
	CHECK(at.at == 24 && at.count == 1 && ngot == 2);
	size_t cap = got.cap;
	draws(&got, &ngot, 0, 300);
	CHECK(got.cap > cap);
	uint32_t kind, size;
	memcpy(&kind, got.p + at.at, 4);
	memcpy(&size, got.p + at.at + 4, 4);
	CHECK(kind == VKMTL_C_RENDER_PASS && size == sizeof(vkmtl_pass));
	CHECK(memcmp(got.p + at.at + 8, &begun, sizeof(begun)) == 0);
	wb_pass_patch(&got, at, &ended, (uint32_t)sizeof(ended));
	CHECK(wb_cmd(&got, VKMTL_C_RE_END, NULL, 0, NULL, 0) == 0);
	ngot++;
	other(&got, &ngot, VKMTL_C_WAIT);
	CHECK(ngot == 1 + 1 + 900 + 1 + 1);
	CHECK(same(&got, ngot, &want, nwant));
	free(want.p); free(list.p); free(got.p);
}

// Anything else added before endEncoding (Metal forbids it) takes the pass out to the encoder's own list: the command
// buffer ends as it did when the encoder always had one, the other command first and the whole pass at endEncoding.
static void test_detach_restores_own_list(void) {
	vkmtl_pass begun = pass_with(4), ended = pass_with(1);
	wbuf want = { NULL, 0, 0 }, list = { NULL, 0, 0 }, got = { NULL, 0, 0 }, own = { NULL, 0, 0 };
	uint32_t nwant = 0, nlist = 0, ngot = 0, nown = 0;
	other(&want, &nwant, VKMTL_C_SIGNAL);
	draws(&list, &nlist, 0, 40);
	other(&want, &nwant, VKMTL_C_COPY_BB);
	draws(&list, &nlist, 40, 25);
	end_with_list(&want, &nwant, &ended, &list, nlist);

	other(&got, &ngot, VKMTL_C_SIGNAL);
	wb_pass at = wb_pass_open(&got, &ngot, &begun, (uint32_t)sizeof(begun));
	draws(&got, &ngot, 0, 40);
	wb_pass_detach(&got, &ngot, at, (uint32_t)sizeof(begun), &own, &nown);
	CHECK(got.n == at.at && ngot == at.count && nown == 120);
	other(&got, &ngot, VKMTL_C_COPY_BB);
	draws(&own, &nown, 40, 25);
	end_with_list(&got, &ngot, &ended, &own, nown);
	CHECK(same(&got, ngot, &want, nwant));
	free(want.p); free(list.p); free(got.p); free(own.p);
}

// An encoder released without endEncoding: nothing of its pass stays in the list (as its own list went nowhere).
static void test_drop_leaves_list_as_before(void) {
	vkmtl_pass begun = pass_with(4);
	wbuf got = { NULL, 0, 0 };
	uint32_t ngot = 0;
	other(&got, &ngot, VKMTL_C_SIGNAL);
	char before[24];
	memcpy(before, got.p, sizeof(before));
	wb_pass at = wb_pass_open(&got, &ngot, &begun, (uint32_t)sizeof(begun));
	draws(&got, &ngot, 0, 10);
	wb_pass_detach(&got, &ngot, at, (uint32_t)sizeof(begun), NULL, NULL);
	CHECK(got.n == sizeof(before) && ngot == 1 && memcmp(got.p, before, sizeof(before)) == 0);
	// a pass with no command, dropped at once
	at = wb_pass_open(&got, &ngot, &begun, (uint32_t)sizeof(begun));
	wb_pass_detach(&got, &ngot, at, (uint32_t)sizeof(begun), NULL, NULL);
	CHECK(got.n == sizeof(before) && ngot == 1);
	free(got.p);
}

// The keep ring: binding any of the last 8 objects again adds nothing; a 9th distinct one pushes the oldest out.
static void test_recent_keeps_each_object_once(void) {
	static char objs[10];
	wb_recent r;
	wb_recent_clear(&r);
	int added = 0;
	// a pass binding the same pipeline and buffer and one of two textures, draw after draw
	for (int draw = 0; draw < 100; draw++) {
		const void* binds[4] = { &objs[0], &objs[1], &objs[2 + draw % 2], &objs[1] };
		for (int i = 0; i < 4; i++) added += !wb_recent_note(&r, binds[i]);
	}
	CHECK(added == 4);
	for (int i = 4; i < 10; i++) CHECK(wb_recent_note(&r, &objs[i]) == 0);
	// 10 distinct: objs 0 and 1, the oldest, went
	CHECK(wb_recent_note(&r, &objs[0]) == 0);
	CHECK(wb_recent_note(&r, &objs[9]) == 1);
	CHECK(wb_recent_note(&r, &objs[2]) == 0);
	// completion empties it with _keep: everything is noted afresh
	wb_recent_clear(&r);
	CHECK(wb_recent_note(&r, &objs[9]) == 0);
}

// Reusing a pooled wbuf resets length to 0, keeps capacity, avoids realloc on subsequent passes, and writes
// byte-identical command lists.
static void test_pool_reuse_and_reset(void) {
	wb_pool pool;
	wb_pool_init(&pool);
	wbuf b = wb_pool_take(&pool);
	CHECK(b.p == NULL && b.n == 0 && b.cap == 0);

	// First frame grows the buffer.
	uint32_t count = 0;
	vkmtl_pass p = pass_with(1);
	wb_pass at = wb_pass_open(&b, &count, &p, (uint32_t)sizeof(p));
	draws(&b, &count, 0, 80);
	wb_pass_patch(&b, at, &p, (uint32_t)sizeof(p));
	CHECK(wb_cmd(&b, VKMTL_C_RE_END, NULL, 0, NULL, 0) == 0);
	count++;
	char* orig_p = b.p;
	size_t orig_cap = b.cap;
	CHECK(orig_p != NULL && orig_cap > 0 && orig_cap <= WB_POOL_MAX_CAP);

	// Returning zeroes the caller's wbuf and stores the backing allocation.
	wb_pool_put(&pool, &b);
	CHECK(b.p == NULL && b.n == 0 && b.cap == 0 && pool.count == 1);

	// Next CB reuses the exact allocation with n == 0 and no realloc for a smaller pass.
	wbuf reused = wb_pool_take(&pool);
	CHECK(reused.p == orig_p && reused.n == 0 && reused.cap == orig_cap && pool.count == 0);

	wbuf fresh = { NULL, 0, 0 };
	uint32_t nreused = 0, nfresh = 0;
	draws(&reused, &nreused, 0, 20);
	draws(&fresh, &nfresh, 0, 20);
	CHECK(reused.p == orig_p && reused.cap == orig_cap);
	CHECK(same(&reused, nreused, &fresh, nfresh));

	wb_pool_put(&pool, &reused);
	CHECK(pool.count == 1);
	wb_pool_drain(&pool);
	CHECK(pool.count == 0);
	// Draining an empty pool is a safe no-op.
	wb_pool_drain(&pool);
	CHECK(pool.count == 0);
	free(fresh.p);
}

// Capacity cap (WB_POOL_MAX_CAP) and slot bound (WB_POOL_MAX): oversized and overflow buffers are freed instead of
// retained (verified leak-free under ASan).
static void test_pool_cap_limit_and_bound(void) {
	wb_pool pool;
	wb_pool_init(&pool);

	// Putting an empty buffer is a no-op.
	wbuf empty = { NULL, 0, 0 };
	wb_pool_put(&pool, &empty);
	CHECK(pool.count == 0);

	// Oversized buffer (> WB_POOL_MAX_CAP) is freed immediately, not pooled.
	wbuf over = { (char*)malloc(WB_POOL_MAX_CAP + 1), 64, WB_POOL_MAX_CAP + 1 };
	CHECK(over.p != NULL);
	wb_pool_put(&pool, &over);
	CHECK(over.p == NULL && over.n == 0 && over.cap == 0 && pool.count == 0);

	// Exact WB_POOL_MAX_CAP buffer IS retained.
	wbuf exact = { (char*)malloc(WB_POOL_MAX_CAP), 64, WB_POOL_MAX_CAP };
	CHECK(exact.p != NULL);
	char* exact_p = exact.p;
	wb_pool_put(&pool, &exact);
	CHECK(exact.p == NULL && pool.count == 1);
	wbuf got = wb_pool_take(&pool);
	CHECK(got.p == exact_p && got.n == 0 && got.cap == WB_POOL_MAX_CAP && pool.count == 0);
	free(got.p);

	// Filling past WB_POOL_MAX keeps the first WB_POOL_MAX in LIFO order and frees the overflow.
	char* kept[WB_POOL_MAX];
	for (uint32_t i = 0; i < WB_POOL_MAX + 4; i++) {
		size_t cap = 128u * (i + 1u);
		wbuf item = { (char*)malloc(cap), 32, cap };
		CHECK(item.p != NULL);
		if (i < WB_POOL_MAX) kept[i] = item.p;
		wb_pool_put(&pool, &item);
		CHECK(item.p == NULL && item.n == 0 && item.cap == 0);
	}
	CHECK(pool.count == WB_POOL_MAX);
	for (uint32_t i = WB_POOL_MAX; i > 0; i--) {
		wbuf item = wb_pool_take(&pool);
		CHECK(item.p == kept[i - 1] && item.n == 0 && item.cap == 128u * i);
		free(item.p);
	}
	CHECK(pool.count == 0);
	wbuf none = wb_pool_take(&pool);
	CHECK(none.p == NULL && none.n == 0 && none.cap == 0);
}

// Untouched buffers get flags == 0; strictly read-only usages (index/indirect/blit-src/read-only useResource/
// sampled-only TexOverBuf) get VK_SYNC_READ only (never VK_SYNC_WRITE).
static void test_sync_scan_untouched_and_readonly(void) {
	wbuf b = { NULL, 0, 0 };
	uint32_t count = 0;

	// C_COPY_BB: src=0x101 (read), dst=0x999 (untracked)
	uint64_t bb[5] = { 0x101, 0, 0x999, 0, 64 };
	CHECK(wb_cmd(&b, VKMTL_C_COPY_BB, bb, sizeof(bb), NULL, 0) == 0); count++;

	// C_COPY_BT: src=0x102 (read), dst tex=0x990 (not backed)
	struct { uint64_t src, so, bpr, bpi, w, h, d, dst; uint32_t slice, level; uint64_t x, y, z, opt; } bt;
	memset(&bt, 0, sizeof(bt));
	bt.src = 0x102; bt.dst = 0x990;
	CHECK(wb_cmd(&b, VKMTL_C_COPY_BT, &bt, sizeof(bt), NULL, 0) == 0); count++;

	// C_COPY_TB: src tex=0x801 (backed by 0x10b), dst=0x999 (untracked)
	struct { uint64_t src; uint32_t slice, level; uint64_t x, y, z, w, h, d, dst, dof, bpr, bpi, opt; } tb;
	memset(&tb, 0, sizeof(tb));
	tb.src = 0x801; tb.dst = 0x999;
	CHECK(wb_cmd(&b, VKMTL_C_COPY_TB, &tb, sizeof(tb), NULL, 0) == 0); count++;

	// C_COPY_TT: src tex=0x802 (backed by 0x10c), dst tex=0x990 (untracked)
	struct { uint64_t src; uint32_t ss, sl; uint64_t sx, sy, sz, w, h, d, dst; uint32_t ds, dl; uint64_t dx, dy, dz; } tt;
	memset(&tt, 0, sizeof(tt));
	tt.src = 0x802; tt.dst = 0x990;
	CHECK(wb_cmd(&b, VKMTL_C_COPY_TT, &tt, sizeof(tt), NULL, 0) == 0); count++;

	// C_RE_DRAW_INDEXED: indexBuffer=0x103
	struct { uint32_t t, n, it, i; uint64_t ib, io; int32_t bv; uint32_t bi; } di = { 3, 6, 0, 1, 0x103, 0, 0, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_RE_DRAW_INDEXED, &di, sizeof(di), NULL, 0) == 0); count++;

	// C_RE_DRAW_INDIRECT: indirectBuffer=0x104
	struct { uint32_t t, pad; uint64_t ib, io; } drind = { 3, 0, 0x104, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_RE_DRAW_INDIRECT, &drind, sizeof(drind), NULL, 0) == 0); count++;

	// C_RE_DRAW_INDEXED_INDIRECT: indexBuffer=0x105, indirectBuffer=0x106
	struct { uint32_t t, it; uint64_t xb, xo, ib, io; } dxind = { 3, 0, 0x105, 0, 0x106, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_RE_DRAW_INDEXED_INDIRECT, &dxind, sizeof(dxind), NULL, 0) == 0); count++;

	// C_CS_DISPATCH_INDIRECT: indirectBuffer=0x107
	struct { uint64_t ib, io, g[3]; } csind = { 0x107, 0, { 1, 1, 1 } };
	CHECK(wb_cmd(&b, VKMTL_C_CS_DISPATCH_INDIRECT, &csind, sizeof(csind), NULL, 0) == 0); count++;

	// C_RE_USE read-only buffer (usage=1) and C_CS_USE sample-only buffer (usage=4)
	struct { uint64_t id; uint32_t usage, is_tex; } use1 = { 0x108, 1u, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_RE_USE, &use1, sizeof(use1), NULL, 0) == 0); count++;
	struct { uint64_t id; uint32_t usage, is_tex; } use2 = { 0x109, 4u, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_CS_USE, &use2, sizeof(use2), NULL, 0) == 0); count++;

	// Sampled-only TexOverBuf (shader_writable=0) in C_RE_TEXTURE (0x803 -> 0x10a) and C_CS_TEXTURE (0x804 -> 0x10d)
	struct { uint64_t t; uint32_t st, idx; } rtex = { 0x803, 1u, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_RE_TEXTURE, &rtex, sizeof(rtex), NULL, 0) == 0); count++;
	uint64_t ctex[2] = { 0x804, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_CS_TEXTURE, ctex, sizeof(ctex), NULL, 0) == 0); count++;

	vk_tex_backing texs[4] = {
		{ 0x801, 0x10b, 64u, 64u, 0u, 0u },
		{ 0x802, 0x10c, 64u, 64u, 0u, 0u },
		{ 0x803, 0x10a, 64u, 64u, 0u, 0u },
		{ 0x804, 0x10d, 64u, 64u, 0u, 0u },
	};
	vk_sync_entry entries[14] = {
		{ 0x100, 0u }, // untouched!
		{ 0x101, 0u }, { 0x102, 0u }, { 0x103, 0u }, { 0x104, 0u },
		{ 0x105, 0u }, { 0x106, 0u }, { 0x107, 0u }, { 0x108, 0u },
		{ 0x109, 0u }, { 0x10a, 0u }, { 0x10b, 0u }, { 0x10c, 0u },
		{ 0x10d, 0u },
	};
	vk_scan_cb_sync(b.p, b.n, count, entries, 14, texs, 4);
	CHECK(entries[0].flags == 0u);
	for (size_t i = 1; i < 14; i++) {
		CHECK(entries[i].flags == VK_SYNC_READ);
	}
	free(b.p);
}

// Potentially GPU-written buffers and buffer-backed textures (including render pass attachments/resolve,
// blit dst, fill, mipmaps, compute/render buffers, write useResource, writable storage textures) get VK_SYNC_WRITE.
static void test_sync_scan_writes_and_tex_backing(void) {
	wbuf b = { NULL, 0, 0 };
	uint32_t count = 0;

	uint64_t bb[5] = { 0x999, 0, 0x201, 0, 32 };
	CHECK(wb_cmd(&b, VKMTL_C_COPY_BB, bb, sizeof(bb), NULL, 0) == 0); count++;

	struct { uint64_t src; uint32_t slice, level; uint64_t x, y, z, w, h, d, dst, dof, bpr, bpi, opt; } tb;
	memset(&tb, 0, sizeof(tb));
	tb.src = 0x990; tb.dst = 0x202;
	CHECK(wb_cmd(&b, VKMTL_C_COPY_TB, &tb, sizeof(tb), NULL, 0) == 0); count++;

	uint64_t fill[4] = { 0x203, 0, 128, 0xff };
	CHECK(wb_cmd(&b, VKMTL_C_FILL, fill, sizeof(fill), NULL, 0) == 0); count++;

	uint64_t csb[3] = { 0x204, 0, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_CS_BUFFER, csb, sizeof(csb), NULL, 0) == 0); count++;

	struct { uint64_t b, o; uint32_t st, idx; } reb = { 0x205, 0, 0, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_RE_BUFFER, &reb, sizeof(reb), NULL, 0) == 0); count++;

	struct { uint64_t id; uint32_t usage, is_tex; } use_w = { 0x206, 2u, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_RE_USE, &use_w, sizeof(use_w), NULL, 0) == 0); count++;

	struct { uint64_t id; uint32_t usage, is_tex; } use_rw = { 0x207, 3u, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_CS_USE, &use_rw, sizeof(use_rw), NULL, 0) == 0); count++;

	vkmtl_pass p;
	memset(&p, 0, sizeof(p));
	p.color[0].texture = 0x901;        // -> 0x208
	p.color[0].storeAction = 3u;       // StoreAndMultisampleResolve
	p.color[0].resolveTexture = 0x902; // -> 0x209
	p.depth.texture = 0x903;           // -> 0x20a
	p.stencil.texture = 0x904;         // -> 0x20b
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p, sizeof(p), NULL, 0) == 0); count++;

	struct { uint64_t src, so, bpr, bpi, w, h, d, dst; uint32_t slice, level; uint64_t x, y, z, opt; } bt;
	memset(&bt, 0, sizeof(bt));
	bt.src = 0x999; bt.dst = 0x905; // -> 0x20c
	CHECK(wb_cmd(&b, VKMTL_C_COPY_BT, &bt, sizeof(bt), NULL, 0) == 0); count++;

	struct { uint64_t src; uint32_t ss, sl; uint64_t sx, sy, sz, w, h, d, dst; uint32_t ds, dl; uint64_t dx, dy, dz; } tt;
	memset(&tt, 0, sizeof(tt));
	tt.src = 0x990; tt.dst = 0x906; // -> 0x20d
	CHECK(wb_cmd(&b, VKMTL_C_COPY_TT, &tt, sizeof(tt), NULL, 0) == 0); count++;

	uint64_t mip = 0x907; // -> 0x20e
	CHECK(wb_cmd(&b, VKMTL_C_MIPMAPS, &mip, sizeof(mip), NULL, 0) == 0); count++;

	uint64_t ctex[2] = { 0x908, 0 }; // shader_writable=1 -> 0x20f
	CHECK(wb_cmd(&b, VKMTL_C_CS_TEXTURE, ctex, sizeof(ctex), NULL, 0) == 0); count++;

	struct { uint64_t t; uint32_t st, idx; } rtex = { 0x909, 1, 0 }; // shader_writable=1 -> 0x210
	CHECK(wb_cmd(&b, VKMTL_C_RE_TEXTURE, &rtex, sizeof(rtex), NULL, 0) == 0); count++;

	vk_tex_backing texs[9] = {
		{ 0x901, 0x208, 64u, 64u, 0u, 0u }, { 0x902, 0x209, 64u, 64u, 0u, 0u }, { 0x903, 0x20a, 64u, 64u, 0u, 0u },
		{ 0x904, 0x20b, 64u, 64u, 0u, 0u }, { 0x905, 0x20c, 64u, 64u, 0u, 0u }, { 0x906, 0x20d, 64u, 64u, 0u, 0u },
		{ 0x907, 0x20e, 64u, 64u, 0u, 0u }, { 0x908, 0x20f, 64u, 64u, 1u, 0u }, { 0x909, 0x210, 64u, 64u, 1u, 0u },
	};
	vk_sync_entry entries[16];
	for (size_t i = 0; i < 16; i++) {
		entries[i].id = 0x201u + (uint64_t)i;
		entries[i].flags = 0u;
	}
	vk_scan_cb_sync(b.p, b.n, count, entries, 16, texs, 9);
	for (size_t i = 0; i < 16; i++) {
		CHECK((entries[i].flags & VK_SYNC_WRITE) != 0u);
	}
	// Pure-write useResource (usage=2) sets WRITE only; Read|Write (usage=3) sets both READ and WRITE.
	CHECK(entries[5].flags == VK_SYNC_WRITE);
	CHECK(entries[6].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	free(b.p);
}

// Pre-marked addr_exposed entries stay READ|WRITE even on an empty or unrelated command stream;
// truncated command headers/bodies stop cleanly without out-of-bounds reads (ASan + UBSan checked).
static void test_sync_scan_exposed_and_truncated_stream(void) {
	vk_sync_entry entries[2] = {
		{ 0x301, (uint8_t)(VK_SYNC_READ | VK_SYNC_WRITE) },
		{ 0x302, 0u },
	};
	vk_scan_cb_sync(NULL, 0, 0, entries, 2, NULL, 0);
	CHECK(entries[0].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[1].flags == 0u);

	// Truncated header (4 bytes) and truncated payload (declared size 40, only 4 bytes present).
	char short_hdr[4] = { 1, 0, 0, 0 };
	vk_scan_cb_sync(short_hdr, sizeof(short_hdr), 1, entries, 2, NULL, 0);
	CHECK(entries[0].flags == (VK_SYNC_READ | VK_SYNC_WRITE) && entries[1].flags == 0u);

	char short_body[12];
	uint32_t kind = VKMTL_C_COPY_BB, size = 40u;
	memcpy(short_body, &kind, 4);
	memcpy(short_body + 4, &size, 4);
	memset(short_body + 8, 0, 4);
	vk_scan_cb_sync(short_body, sizeof(short_body), 1, entries, 2, NULL, 0);
	CHECK(entries[0].flags == (VK_SYNC_READ | VK_SYNC_WRITE) && entries[1].flags == 0u);
}

// Full-buffer Clear/DontCare render targets set VK_SYNC_FULL_OVERWRITE without VK_SYNC_READ (even if a
// later pass in the same CB does Load), eliding redundant pre-CB BUF_WRITE uploads. Load-first, read-first,
// and partial/sub-buffer targets keep VK_SYNC_READ so host pixels are uploaded before GPU execution.
static void test_sync_scan_clear_upload_elision(void) {
	wbuf b = { NULL, 0, 0 };
	uint32_t count = 0;

	// 1) Full-buffer Clear + Store on 0x910 -> 0x401, followed by Load + Store in same CB
	vkmtl_pass p1;
	memset(&p1, 0, sizeof(p1));
	p1.color[0].texture = 0x910;
	p1.color[0].loadAction = 2;  // Clear
	p1.color[0].storeAction = 1; // Store
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p1, sizeof(p1), NULL, 0) == 0); count++;

	vkmtl_pass p2;
	memset(&p2, 0, sizeof(p2));
	p2.color[0].texture = 0x910;
	p2.color[0].loadAction = 1;  // Load (after Clear in same CB!)
	p2.color[0].storeAction = 1; // Store
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p2, sizeof(p2), NULL, 0) == 0); count++;

	// 2) Full-buffer Load-first + Store on 0x911 -> 0x402 (must upload!)
	vkmtl_pass p3;
	memset(&p3, 0, sizeof(p3));
	p3.color[0].texture = 0x911;
	p3.color[0].loadAction = 1;  // Load
	p3.color[0].storeAction = 1; // Store
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p3, sizeof(p3), NULL, 0) == 0); count++;

	// 3) Read-first then Clear on 0x912 -> 0x403 (must upload!)
	struct { uint64_t t; uint32_t st, idx; } rtex = { 0x912, 1u, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_RE_TEXTURE, &rtex, sizeof(rtex), NULL, 0) == 0); count++;
	vkmtl_pass p4;
	memset(&p4, 0, sizeof(p4));
	p4.color[0].texture = 0x912;
	p4.color[0].loadAction = 2;  // Clear
	p4.color[0].storeAction = 1; // Store
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p4, sizeof(p4), NULL, 0) == 0); count++;

	// 4) Non-full-buffer Clear + Store on 0x913 -> 0x404 (full_buf=0, must conservatively upload!)
	vkmtl_pass p5;
	memset(&p5, 0, sizeof(p5));
	p5.color[0].texture = 0x913;
	p5.color[0].loadAction = 2;  // Clear
	p5.color[0].storeAction = 1; // Store
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p5, sizeof(p5), NULL, 0) == 0); count++;

	// 5) Full-buffer DontCare + DontCare on 0x914 -> 0x405 (neither upload nor pull!)
	vkmtl_pass p6;
	memset(&p6, 0, sizeof(p6));
	p6.color[0].texture = 0x914;
	p6.color[0].loadAction = 0;  // DontCare
	p6.color[0].storeAction = 0; // DontCare
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p6, sizeof(p6), NULL, 0) == 0); count++;

	// 6) Partial renderTargetWidth < tex->width on 0x915 -> 0x406 (must NOT elide upload!)
	vkmtl_pass p7;
	memset(&p7, 0, sizeof(p7));
	p7.color[0].texture = 0x915;
	p7.color[0].loadAction = 2;  // Clear
	p7.color[0].storeAction = 1; // Store
	p7.renderTargetWidth = 200;
	p7.renderTargetHeight = 874;
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p7, sizeof(p7), NULL, 0) == 0); count++;

	// 7) Smaller co-attached private depth texture (0x99a, 200x200) on 0x916 -> 0x407 (must NOT elide upload!)
	vkmtl_pass p8;
	memset(&p8, 0, sizeof(p8));
	p8.color[0].texture = 0x916;
	p8.color[0].loadAction = 2;  // Clear
	p8.color[0].storeAction = 1; // Store
	p8.depth.texture = 0x99a;
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p8, sizeof(p8), NULL, 0) == 0); count++;

	// 8) Equal-size co-attached private depth texture (0x99b, 402x874) on 0x917 -> 0x408 (DOES elide upload!)
	vkmtl_pass p9;
	memset(&p9, 0, sizeof(p9));
	p9.color[0].texture = 0x917;
	p9.color[0].loadAction = 2;  // Clear
	p9.color[0].storeAction = 1; // Store
	p9.depth.texture = 0x99b;
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p9, sizeof(p9), NULL, 0) == 0); count++;

	// 9) resolveTexture with non-resolving storeAction=1 (Store) on 0x918 -> 0x409 (untouched!),
	//    vs resolving storeAction=2 (MultisampleResolve) on 0x919 -> 0x40a (VK_SYNC_WRITE | VK_SYNC_FULL_OVERWRITE).
	vkmtl_pass p10;
	memset(&p10, 0, sizeof(p10));
	p10.color[0].texture = 0x99b;
	p10.color[0].loadAction = 2;
	p10.color[0].storeAction = 1; // Store only (does NOT write resolveTexture)
	p10.color[0].resolveTexture = 0x918;
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p10, sizeof(p10), NULL, 0) == 0); count++;

	vkmtl_pass p11;
	memset(&p11, 0, sizeof(p11));
	p11.color[0].texture = 0x99b;
	p11.color[0].loadAction = 2;
	p11.color[0].storeAction = 2; // MultisampleResolve (writes resolveTexture)
	p11.color[0].resolveTexture = 0x919;
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &p11, sizeof(p11), NULL, 0) == 0); count++;

	vk_tex_backing texs[12] = {
		{ 0x910, 0x401, 402u, 874u, 0u, 1u },
		{ 0x911, 0x402, 402u, 874u, 0u, 1u },
		{ 0x912, 0x403, 402u, 874u, 0u, 1u },
		{ 0x913, 0x404, 402u, 874u, 0u, 0u },
		{ 0x914, 0x405, 402u, 874u, 0u, 1u },
		{ 0x915, 0x406, 402u, 874u, 0u, 1u },
		{ 0x916, 0x407, 402u, 874u, 0u, 1u },
		{ 0x917, 0x408, 402u, 874u, 0u, 1u },
		{ 0x918, 0x409, 402u, 874u, 0u, 1u },
		{ 0x919, 0x40a, 402u, 874u, 0u, 1u },
		{ 0x99a, 0u,    200u, 200u, 0u, 0u },
		{ 0x99b, 0u,    402u, 874u, 0u, 0u },
	};
	vk_sync_entry entries[10] = {
		{ 0x401, 0u },
		{ 0x402, 0u },
		{ 0x403, 0u },
		{ 0x404, 0u },
		{ 0x405, 0u },
		{ 0x406, 0u },
		{ 0x407, 0u },
		{ 0x408, 0u },
		{ 0x409, 0u },
		{ 0x40a, 0u },
	};
	vk_scan_cb_sync(b.p, b.n, count, entries, 10, texs, 12);
	CHECK(entries[0].flags == (VK_SYNC_WRITE | VK_SYNC_FULL_OVERWRITE));
	CHECK(entries[1].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[2].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[3].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[4].flags == VK_SYNC_FULL_OVERWRITE);
	CHECK(entries[5].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[6].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[7].flags == (VK_SYNC_WRITE | VK_SYNC_FULL_OVERWRITE));
	CHECK(entries[8].flags == 0u);
	CHECK(entries[9].flags == (VK_SYNC_WRITE | VK_SYNC_FULL_OVERWRITE));
	free(b.p);
}

// Shader write masks keep read-only vertex/fragment/compute uniform ring buffers out of VK_SYNC_WRITE,
// handle setBuffer-before-setPipelineState ordering, unbind on setBytes, and fail closed on unknown/unbound pipelines.
static void test_sync_scan_shader_write_masks(void) {
	wbuf b = { NULL, 0, 0 };
	uint32_t count = 0;

	// Render pass: bind uniform buf 0x501 BEFORE setting read-only RPS 0x701, then draw.
	vkmtl_pass pass;
	memset(&pass, 0, sizeof(pass));
	CHECK(wb_cmd(&b, VKMTL_C_RENDER_PASS, &pass, sizeof(pass), NULL, 0) == 0); count++;
	struct { uint64_t b, o; uint32_t st, idx; } rb1 = { 0x501, 0, 1u, 1u };
	CHECK(wb_cmd(&b, VKMTL_C_RE_BUFFER, &rb1, sizeof(rb1), NULL, 0) == 0); count++;
	uint64_t rps_ro = 0x701;
	CHECK(wb_cmd(&b, VKMTL_C_RE_PIPELINE, &rps_ro, sizeof(rps_ro), NULL, 0) == 0); count++;
	uint32_t draw[6] = { 3, 0, 6, 1, 0, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_RE_DRAW, draw, sizeof(draw), NULL, 0) == 0); count++;

	// Bind buf 0x502 at frag slot 2, overwrite slot 2 with setFragmentBytes (unbinding 0x502),
	// bind buf 0x503 at frag slot 3, switch to RPS 0x702 (frag_write_mask = (1<<2)|(1<<3)), and draw.
	// Only 0x503 must get VK_SYNC_WRITE; 0x502 was unbound before draw!
	struct { uint64_t b, o; uint32_t st, idx; } rb2 = { 0x502, 0, 1u, 2u };
	CHECK(wb_cmd(&b, VKMTL_C_RE_BUFFER, &rb2, sizeof(rb2), NULL, 0) == 0); count++;
	uint32_t rbytes[4] = { 1u, 2u, 4u, 0u };
	uint32_t dummy = 0;
	CHECK(wb_cmd(&b, VKMTL_C_RE_BYTES, rbytes, sizeof(rbytes), &dummy, sizeof(dummy)) == 0); count++;
	struct { uint64_t b, o; uint32_t st, idx; } rb3 = { 0x503, 0, 1u, 3u };
	CHECK(wb_cmd(&b, VKMTL_C_RE_BUFFER, &rb3, sizeof(rb3), NULL, 0) == 0); count++;
	uint64_t rps_rw = 0x702;
	CHECK(wb_cmd(&b, VKMTL_C_RE_PIPELINE, &rps_rw, sizeof(rps_rw), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_RE_DRAW, draw, sizeof(draw), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_RE_END, NULL, 0, NULL, 0) == 0); count++;

	// Compute encoder: CPS 0x703 writes slot 2 only. Bind 0x504 at slot 0 (RO) and 0x505 at slot 2 (RW).
	uint32_t cs_begin[2] = { 0u, 0u };
	CHECK(wb_cmd(&b, VKMTL_C_CS_BEGIN, cs_begin, sizeof(cs_begin), NULL, 0) == 0); count++;
	uint64_t cps_sel = 0x703;
	CHECK(wb_cmd(&b, VKMTL_C_CS_PIPELINE, &cps_sel, sizeof(cps_sel), NULL, 0) == 0); count++;
	uint64_t csb0[3] = { 0x504, 0, 0 };
	uint64_t csb2[3] = { 0x505, 0, 2 };
	CHECK(wb_cmd(&b, VKMTL_C_CS_BUFFER, csb0, sizeof(csb0), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_CS_BUFFER, csb2, sizeof(csb2), NULL, 0) == 0); count++;
	uint64_t disp[7] = { 1, 1, 1, 1, 1, 1, 1 };
	CHECK(wb_cmd(&b, VKMTL_C_CS_DISPATCH, disp, sizeof(disp), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_CS_END, NULL, 0, NULL, 0) == 0); count++;

	// Unknown pipeline fail-closed: bind 0x506 at compute slot 0 with unknown CPS 0x799 -> VK_SYNC_WRITE.
	CHECK(wb_cmd(&b, VKMTL_C_CS_BEGIN, cs_begin, sizeof(cs_begin), NULL, 0) == 0); count++;
	uint64_t cps_unk = 0x799;
	CHECK(wb_cmd(&b, VKMTL_C_CS_PIPELINE, &cps_unk, sizeof(cps_unk), NULL, 0) == 0); count++;
	uint64_t csb_unk[3] = { 0x506, 0, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_CS_BUFFER, csb_unk, sizeof(csb_unk), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_CS_DISPATCH, disp, sizeof(disp), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_CS_END, NULL, 0, NULL, 0) == 0); count++;

	// writes_unbound fail-closed: bind 0x507 at compute slot 0 with CPS 0x704 (writes_unbound=1) -> VK_SYNC_WRITE.
	CHECK(wb_cmd(&b, VKMTL_C_CS_BEGIN, cs_begin, sizeof(cs_begin), NULL, 0) == 0); count++;
	uint64_t cps_unb = 0x704;
	CHECK(wb_cmd(&b, VKMTL_C_CS_PIPELINE, &cps_unb, sizeof(cps_unb), NULL, 0) == 0); count++;
	uint64_t csb_unb[3] = { 0x507, 0, 0 };
	CHECK(wb_cmd(&b, VKMTL_C_CS_BUFFER, csb_unb, sizeof(csb_unb), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_CS_DISPATCH, disp, sizeof(disp), NULL, 0) == 0); count++;
	CHECK(wb_cmd(&b, VKMTL_C_CS_END, NULL, 0, NULL, 0) == 0); count++;

	vk_pipe_write_mask pipes[4] = {
		{ 0x701, 0u, 0u, 0u, 0u },
		{ 0x702, 0u, (1u << 2) | (1u << 3), 0u, 0u },
		{ 0x703, 0u, 0u, (1u << 2), 0u },
		{ 0x704, 0u, 0u, 0u, 1u },
	};
	vk_sync_entry entries[7] = {
		{ 0x501, 0u },
		{ 0x502, 0u },
		{ 0x503, 0u },
		{ 0x504, 0u },
		{ 0x505, 0u },
		{ 0x506, 0u },
		{ 0x507, 0u },
	};
	vk_scan_cb_sync_with_pipelines(b.p, b.n, count, entries, 7, NULL, 0, pipes, 4, 1);
	CHECK(entries[0].flags == VK_SYNC_READ);
	CHECK(entries[1].flags == VK_SYNC_READ);
	CHECK(entries[2].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[3].flags == VK_SYNC_READ);
	CHECK(entries[4].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[5].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	CHECK(entries[6].flags == (VK_SYNC_READ | VK_SYNC_WRITE));
	free(b.p);
}

// darwinkit#98: bounded C_WAIT (16 B when unbounded, 24 B when bounded), HOL watchdog policy,
// cross-process Mach SignalEvent wire layout, and saturating gPending decrement.
static void test_bounded_wait_and_hol_policy(void) {
	wbuf b = { NULL, 0, 0 };
	// 0 and UINT32_MAX -> 16-byte unbounded payload (backward-compatible with legacy mtlvk).
	CHECK(wb_cmd_wait(&b, 0x11, 0x22, 0u) == 0);
	CHECK(b.n == 24u); // 8B hdr + 16B body
	CHECK(vk_rd_u32(b.p + 0) == VKMTL_C_WAIT && vk_rd_u32(b.p + 4) == 16u);
	CHECK(vk_rd_u64(b.p + 8) == 0x11 && vk_rd_u64(b.p + 16) == 0x22);

	b.n = 0;
	CHECK(wb_cmd_wait(&b, 0x11, 0x22, UINT32_MAX) == 0);
	CHECK(b.n == 24u && vk_rd_u32(b.p + 4) == 16u);

	// Positive finite timeout -> 24-byte bounded payload {event, value, timeout_ms}.
	b.n = 0;
	CHECK(wb_cmd_wait(&b, 0x33, 0x44, 250u) == 0);
	CHECK(b.n == 32u); // 8B hdr + 24B body
	CHECK(vk_rd_u32(b.p + 0) == VKMTL_C_WAIT && vk_rd_u32(b.p + 4) == 24u);
	CHECK(vk_rd_u64(b.p + 8) == 0x33 && vk_rd_u64(b.p + 16) == 0x44 && vk_rd_u64(b.p + 24) == 250u);
	free(b.p);

	// HOL timeout parsing & clamping.
	CHECK(vk_parse_hol_timeout_ns(NULL) == 1000ull * 1000000ull);
	CHECK(vk_parse_hol_timeout_ns("") == 1000ull * 1000000ull);
	CHECK(vk_parse_hol_timeout_ns("0") == 0ull);
	CHECK(vk_parse_hol_timeout_ns("-5") == 0ull);
	CHECK(vk_parse_hol_timeout_ns("50") == 100ull * 1000000ull);
	CHECK(vk_parse_hol_timeout_ns("2500") == 2500ull * 1000000ull);
	CHECK(vk_parse_hol_timeout_ns("99999") == 10000ull * 1000000ull);
	CHECK(vk_parse_hol_timeout_ns("bad") == 1000ull * 1000000ull);

	// HOL eviction predicate.
	const uint64_t t0 = 50ull * 1000000000ull;
	const uint64_t hol = vk_parse_hol_timeout_ns(NULL); // 1000 ms
	// Legitimate short enqueue gap (< 1000 ms): must NOT evict.
	CHECK(vk_hol_should_evict(0, 1, t0 + 999ull * 1000000ull, t0, hol) == 0);
	// Stalled uncommitted head blocking ready CB behind it for >= 1000 ms: MUST evict.
	CHECK(vk_hol_should_evict(0, 1, t0 + 1000ull * 1000000ull, t0, hol) == 1);
	// Head already ready, or nothing ready behind it, or disabled (0), or clock skew: never evict.
	CHECK(vk_hol_should_evict(1, 1, t0 + 5000ull * 1000000ull, t0, hol) == 0);
	CHECK(vk_hol_should_evict(0, 0, t0 + 5000ull * 1000000ull, t0, hol) == 0);
	CHECK(vk_hol_should_evict(0, 1, t0 + 5000ull * 1000000ull, t0, 0ull) == 0);
	CHECK(vk_hol_should_evict(0, 1, t0 - 10ull, t0, hol) == 0);

	// Event IPC header constants & saturating gPending decrement (no 0 -> UINT32_MAX underflow).
	CHECK(VKMTL_MACH_SIGNAL_EVENT_ID == 0x564B4556u);
	CHECK(VKMTL_MACH_SIGNAL_EVENT_REPLY == 0x564B4557u);
	CHECK(VKMTL_MACH_SIGNAL_MAGIC == 0x58384556u);
	CHECK(sizeof(vkmtl_mach_signal_body) == 16u);
	_Atomic uint32_t pend = 0u;
	CHECK(!iosurf_shm_dec_sat(&pend));
	CHECK(atomic_load(&pend) == 0u);
	atomic_store(&pend, 2u);
	CHECK(iosurf_shm_dec_sat(&pend) && atomic_load(&pend) == 1u);
	CHECK(iosurf_shm_dec_sat(&pend) && atomic_load(&pend) == 0u);
	CHECK(!iosurf_shm_dec_sat(&pend) && atomic_load(&pend) == 0u);
}

int main(void) {
	test_in_place_matches_own_list();
	test_detach_restores_own_list();
	test_drop_leaves_list_as_before();
	test_recent_keeps_each_object_once();
	test_pool_reuse_and_reset();
	test_pool_cap_limit_and_bound();
	test_sync_scan_untouched_and_readonly();
	test_sync_scan_writes_and_tex_backing();
	test_sync_scan_exposed_and_truncated_stream();
	test_sync_scan_clear_upload_elision();
	test_sync_scan_shader_write_masks();
	test_bounded_wait_and_hol_policy();
	if (failures) {
		fprintf(stderr, "vkmtl_cmd_test: %d failure(s)\n", failures);
		return 1;
	}
	printf("vkmtl_cmd_test: ok\n");
	return 0;
}
