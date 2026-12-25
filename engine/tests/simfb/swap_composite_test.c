// x86Sim: host C11 regression tests for simfb multi-surface swapchain compositing (darwinkit#97).
// Compile & run under ASan/UBSan:
//   cc -std=c11 -O1 -Wall -Wextra -Werror -fsanitize=address,undefined \
//     -o "$TMPDIR/swap_composite_test" engine/tests/simfb/swap_composite_test.c -lm && "$TMPDIR/swap_composite_test"
#include "../../host/simfb/swap_composite.h"
#include <assert.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>

static void fill_solid_bgra(uint8_t* buf, uint32_t w, uint32_t h, uint32_t stride, uint8_t b, uint8_t g, uint8_t r, uint8_t a) {
	for (uint32_t y = 0; y < h; y++) {
		uint8_t* row = buf + (size_t)y * stride;
		for (uint32_t x = 0; x < w; x++) {
			row[x * 4 + 0] = b;
			row[x * 4 + 1] = g;
			row[x * 4 + 2] = r;
			row[x * 4 + 3] = a;
		}
	}
}

static void check_px(const uint8_t* buf, uint32_t stride, uint32_t x, uint32_t y,
                     uint8_t b, uint8_t g, uint8_t r, uint8_t a, int tol) {
	const uint8_t* p = buf + (size_t)y * stride + (size_t)x * 4u;
	assert(abs((int)p[0] - (int)b) <= tol);
	assert(abs((int)p[1] - (int)g) <= tol);
	assert(abs((int)p[2] - (int)r) <= tol);
	assert(abs((int)p[3] - (int)a) <= tol);
}

static void test_single_fast_path_invariants(void) {
	struct simfb_rect zero = { 0, 0, 0, 0 };
	struct simfb_rect full = { 0, 0, 1206, 2622 };
	struct simfb_rect dirty = { 100, 200, 300, 400 };
	struct simfb_rect shifted = { 120, 200, 300, 400 };
	struct simfb_rect scaled = { 0, 0, 603, 1311 };

	// Normal QuartzCore single-surface frames (full, partial dirty-rect, or zero rects): MUST take fast path!
	assert(simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_BGRA8_PREMUL, full, full));
	assert(simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_BGRA8_PREMUL, dirty, dirty));
	assert(simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_BGRA8_PREMUL, zero, zero));
	assert(simfb_is_single_fast_path(1206, 2622, 0, 0, SIMFB_FMT_BGRA8_PREMUL, dirty, dirty));

	// Translated, scaled, mismatched-size, or non-BGRA surfaces MUST route through compositor.
	assert(!simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_BGRA8_PREMUL, dirty, shifted));
	assert(!simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_BGRA8_PREMUL, full, scaled));
	assert(!simfb_is_single_fast_path(600, 800, 1206, 2622, SIMFB_FMT_BGRA8_PREMUL, zero, zero));
	assert(!simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_RGBA8_PREMUL, full, full));
	assert(!simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_BGRX8_OPAQUE, full, full));
	assert(!simfb_is_single_fast_path(1206, 2622, 1206, 2622, SIMFB_FMT_BGRA8_PREMUL, (struct simfb_rect){ NAN, 0, 10, 10 }, full));
}

static void test_stride_and_dim_sanitization(void) {
	assert(simfb_align_stride_256(1206) == 4864u); // 1206*4=4824 -> 4864 (19 * 256)
	assert(simfb_align_stride_256(64) == 256u);
	assert(simfb_align_stride_256(0) == 0u);
	assert(simfb_align_stride_256(SIMFB_MAX_FB_DIM + 1u) == 0u);

	// Matches existing active ring stride when width matches.
	assert(simfb_composite_stride(1206, 1206, 5120u) == 5120u);
	// Falls back to 256-byte aligned stride when ring is unopened or different width.
	assert(simfb_composite_stride(1206, 0, 0) == 4864u);
	assert(simfb_composite_stride(1206, 800, 3328u) == 4864u);

	assert(simfb_sanitize_dim(1206.0, 100) == 1206u);
	assert(simfb_sanitize_dim(-5.0, 100) == 100u);
	assert(simfb_sanitize_dim(NAN, 100) == 100u);
	assert(simfb_sanitize_dim(INFINITY, 100) == 100u);
	assert(simfb_sanitize_dim(1e20, 100) == SIMFB_MAX_FB_DIM);
	assert(simfb_sanitize_dim(0.0, 100) == 100u);
}

static void test_div255_exactness(void) {
	for (uint32_t a = 0; a <= 255u; a++) {
		for (uint32_t b = 0; b <= 255u; b++) {
			uint32_t prod = a * b;
			uint32_t expected = (prod + 127u) / 255u;
			assert(simfb_div255_round(prod) == expected);
		}
	}
}

static void test_two_layer_alpha_and_padding_zero(void) {
	const uint32_t W = 16, H = 16;
	const uint32_t stride = simfb_align_stride_256(W); // 256 (padding bytes 64..255!)
	assert(stride == 256u);
	uint8_t* base = (uint8_t*)calloc(1, (size_t)stride * H);
	uint8_t* overlay = (uint8_t*)calloc(1, (size_t)stride * H);
	uint8_t* out = (uint8_t*)malloc((size_t)stride * H);
	memset(out, 0xCC, (size_t)stride * H); // poison output & padding!

	// Base: opaque blue (B=200, G=40, R=20, A=255)
	fill_solid_bgra(base, W, H, stride, 200, 40, 20, 255);
	// Overlay: 50% premultiplied red (B=0, G=0, R=128, A=128) in [4..12) x [4..12)
	fill_solid_bgra(overlay, 8, 8, 8 * 4, 0, 0, 128, 128);

	struct simfb_layer_pixels layers[2] = {
		{ base, W, H, stride, SIMFB_FMT_BGRA8_PREMUL, { 0, 0, W, H }, { 0, 0, W, H } },
		{ overlay, 8, 8, 8 * 4, SIMFB_FMT_BGRA8_PREMUL, { 0, 0, 8, 8 }, { 4, 4, 8, 8 } },
	};
	assert(simfb_composite_layers(out, W, H, stride, layers, 2));

	// Outside overlay: unchanged base blue.
	check_px(out, stride, 0, 0, 200, 40, 20, 255, 0);
	check_px(out, stride, 15, 15, 200, 40, 20, 255, 0);

	// Inside overlay: premul src-over: inv = 255 - 128 = 127.
	// B = 0 + round(200*127/255) = 100; G = 0 + round(40*127/255) = 20; R = 128 + round(20*127/255) = 138; A = 128 + 127 = 255.
	check_px(out, stride, 4, 4, 100, 20, 138, 255, 0);
	check_px(out, stride, 11, 11, 100, 20, 138, 255, 0);

	// Row-end padding bytes [W*4 .. stride) MUST be deterministically 0 (no 0xCC poison!).
	for (uint32_t y = 0; y < H; y++) {
		const uint8_t* pad = out + (size_t)y * stride + (size_t)W * 4u;
		for (uint32_t i = 0; i < stride - W * 4u; i++) {
			assert(pad[i] == 0u);
		}
	}

	free(base);
	free(overlay);
	free(out);
}

static void test_32_layers_stack_and_formats(void) {
	const uint32_t W = 64, H = 4;
	const uint32_t stride = W * 4u;
	uint8_t* out = (uint8_t*)malloc((size_t)stride * H);
	uint8_t tiles[SIMFB_MAX_SURFACES][2 * 4 * 4]; // 2x4 tile per layer
	struct simfb_layer_pixels layers[SIMFB_MAX_SURFACES];

	for (uint32_t i = 0; i < SIMFB_MAX_SURFACES; i++) {
		uint8_t* t = tiles[i];
		enum simfb_pixfmt fmt = (enum simfb_pixfmt)(i % 4u);
		uint8_t c = (uint8_t)(i * 7u + 10u);
		for (uint32_t p = 0; p < 8; p++) {
			if (fmt == SIMFB_FMT_BGRA8_PREMUL) {
				t[p * 4 + 0] = c; t[p * 4 + 1] = 20; t[p * 4 + 2] = 30; t[p * 4 + 3] = 255;
			} else if (fmt == SIMFB_FMT_BGRX8_OPAQUE) {
				t[p * 4 + 0] = c; t[p * 4 + 1] = 20; t[p * 4 + 2] = 30; t[p * 4 + 3] = 0; // X ignored -> alpha 255
			} else if (fmt == SIMFB_FMT_RGBA8_PREMUL) {
				t[p * 4 + 0] = 30; t[p * 4 + 1] = 20; t[p * 4 + 2] = c; t[p * 4 + 3] = 255;
			} else {
				t[p * 4 + 0] = 30; t[p * 4 + 1] = 20; t[p * 4 + 2] = c; t[p * 4 + 3] = 0; // X ignored -> alpha 255
			}
		}
		layers[i] = (struct simfb_layer_pixels){
			.pixels = t, .width = 2, .height = 4, .stride = 8, .fmt = fmt,
			.src = { 0, 0, 2, 4 },
			.dst = { (double)(i * 2u), 0, 2, 4 },
		};
	}

	assert(simfb_composite_layers(out, W, H, stride, layers, SIMFB_MAX_SURFACES));
	for (uint32_t i = 0; i < SIMFB_MAX_SURFACES; i++) {
		uint8_t c = (uint8_t)(i * 7u + 10u);
		check_px(out, stride, i * 2u, 0, c, 20, 30, 255, 0);
		check_px(out, stride, i * 2u + 1u, 3, c, 20, 30, 255, 0);
	}
	free(out);
}

static void test_scaled_bilinear_and_clipping(void) {
	const uint32_t W = 8, H = 8, stride = W * 4u;
	uint8_t out[8 * 8 * 4];
	// 2x2 source: left column black opaque (0,0,0,255), right column white opaque (255,255,255,255)
	uint8_t src[2 * 2 * 4] = {
		0, 0, 0, 255,     255, 255, 255, 255,
		0, 0, 0, 255,     255, 255, 255, 255,
	};
	// Scale 2x2 -> 4x4 placed at (2, 2); plus partially out-of-bounds, extreme-ratio, and NaN layers.
	struct simfb_layer_pixels layers[5] = {
		{ src, 2, 2, 8, SIMFB_FMT_BGRA8_PREMUL, { 0, 0, 2, 2 }, { 2, 2, 4, 4 } },
		// Negative / out-of-bounds dst rect clipped cleanly without OOB access.
		{ src, 2, 2, 8, SIMFB_FMT_BGRA8_PREMUL, { 0, 0, 2, 2 }, { -1, -1, 2, 2 } },
		// Extreme huge coords must not trigger float-to-int UB.
		{ src, 2, 2, 8, SIMFB_FMT_BGRA8_PREMUL, { 0, 0, 2, 2 }, { 1e30, -1e30, 10, 10 } },
		// Extreme scale ratio (src.w / dst.w overflows to +INF) must not produce NaN OOB access.
		{ src, 2, 2, 8, SIMFB_FMT_BGRA8_PREMUL, { 0, 0, 1e308, 1e308 }, { 0, 0, 1e-308, 1e-308 } },
		// Empty / NaN rect skipped cleanly.
		{ src, 2, 2, 8, SIMFB_FMT_BGRA8_PREMUL, { NAN, 0, 2, 2 }, { 0, 0, 2, 2 } },
	};
	assert(simfb_composite_layers(out, W, H, stride, layers, 5));
	assert(simfb_clamp_d(NAN, 0.0, 1.0) == 0.0);
	// Top-left pixel (0,0) gets bottom-right of layer 1 (white).
	check_px(out, stride, 0, 0, 255, 255, 255, 255, 0);
	// Scaled 2x2 -> 4x4 at [2..6): x=2 is clamped black (0), x=3 is 25% (64), x=4 is 75% (191), x=5 is white (255).
	check_px(out, stride, 2, 3, 0, 0, 0, 255, 0);
	check_px(out, stride, 3, 3, 64, 64, 64, 255, 1);
	check_px(out, stride, 4, 3, 191, 191, 191, 255, 1);
	check_px(out, stride, 5, 3, 255, 255, 255, 255, 0);
	// Uncovered pixel (7,7) remains cleared transparent black.
	check_px(out, stride, 7, 7, 0, 0, 0, 0, 0);
}

static void test_fourcc_mapping(void) {
	assert(simfb_pixfmt_from_fourcc(0x42475241u /* BGRA */) == SIMFB_FMT_BGRA8_PREMUL);
	assert(simfb_pixfmt_from_fourcc(0x42475258u /* BGRX */) == SIMFB_FMT_BGRX8_OPAQUE);
	assert(simfb_pixfmt_from_fourcc(0x42475230u /* BGR0 */) == SIMFB_FMT_BGRX8_OPAQUE);
	assert(simfb_pixfmt_from_fourcc(0x52474241u /* RGBA */) == SIMFB_FMT_RGBA8_PREMUL);
	assert(simfb_pixfmt_from_fourcc(0x52474258u /* RGBX */) == SIMFB_FMT_RGBX8_OPAQUE);
	assert(simfb_pixfmt_from_fourcc(0x52474230u /* RGB0 */) == SIMFB_FMT_RGBX8_OPAQUE);
	assert(simfb_pixfmt_from_fourcc(0u) == SIMFB_FMT_BGRA8_PREMUL);
}

int main(void) {
	test_single_fast_path_invariants();
	test_stride_and_dim_sanitization();
	test_div255_exactness();
	test_two_layer_alpha_and_padding_zero();
	test_32_layers_stack_and_formats();
	test_scaled_bilinear_and_clipping();
	test_fourcc_mapping();
	printf("swap_composite_test: all assertions passed\n");
	return 0;
}
