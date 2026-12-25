#pragma once

// x86Sim: pure C11 multi-surface swapchain compositing and rect/stride policy shared by
// engine/host/simfb/simfb.c and host unit tests (darwinkit#97).
// No CoreFoundation/IOSurface dependency so it compiles and runs under host ASan/UBSan.

#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

enum {
	SIMFB_MAX_SURFACES          = 32u,
	SIMFB_ERR_TOO_MANY_SURFACES = 10,
	SIMFB_MAX_FB_DIM            = 16384u,
};

struct simfb_rect {
	double x;
	double y;
	double w;
	double h;
};

enum simfb_pixfmt {
	SIMFB_FMT_BGRA8_PREMUL = 0,
	SIMFB_FMT_BGRX8_OPAQUE = 1,
	SIMFB_FMT_RGBA8_PREMUL = 2,
	SIMFB_FMT_RGBX8_OPAQUE = 3,
};

struct simfb_layer_pixels {
	const uint8_t* pixels;
	uint32_t width;
	uint32_t height;
	uint32_t stride;
	enum simfb_pixfmt fmt;
	struct simfb_rect src;
	struct simfb_rect dst;
};

static inline enum simfb_pixfmt simfb_pixfmt_from_fourcc(uint32_t fourcc) {
	switch (fourcc) {
	case 0x42475241u: /* 'BGRA' */
		return SIMFB_FMT_BGRA8_PREMUL;
	case 0x42475258u: /* 'BGRX' */
	case 0x42475230u: /* 'BGR0' */
		return SIMFB_FMT_BGRX8_OPAQUE;
	case 0x52474241u: /* 'RGBA' */
		return SIMFB_FMT_RGBA8_PREMUL;
	case 0x52474258u: /* 'RGBX' */
	case 0x52474230u: /* 'RGB0' */
		return SIMFB_FMT_RGBX8_OPAQUE;
	default:
		return SIMFB_FMT_BGRA8_PREMUL;
	}
}

// Sanitizes a floating-point CGSize dimension into a valid uint32_t without float-to-int UB.
static inline uint32_t simfb_sanitize_dim(double v, uint32_t fallback) {
	if (!isfinite(v) || v <= 0.0) return fallback;
	if (v >= (double)SIMFB_MAX_FB_DIM) return SIMFB_MAX_FB_DIM;
	long long r = llround(v);
	if (r <= 0) return fallback;
	if (r > (long long)SIMFB_MAX_FB_DIM) return SIMFB_MAX_FB_DIM;
	return (uint32_t)r;
}

// 256-byte row alignment matching iosurfaced.m so a ring opened by a composited multi-surface
// swap stays stride-compatible with subsequent single-surface QuartzCore IOSurface presents.
static inline uint32_t simfb_align_stride_256(uint32_t fb_w) {
	if (fb_w == 0u || fb_w > SIMFB_MAX_FB_DIM) return 0u;
	uint32_t min_bytes = fb_w * 4u;
	return (min_bytes + 255u) & ~255u;
}

// Chooses the composited scratch stride: matches an already-open ring for the same width so
// same_frame() and ring slot reuse continue seamlessly; otherwise uses 256-byte alignment.
static inline uint32_t simfb_composite_stride(uint32_t fb_w, uint32_t ring_w, uint32_t ring_stride) {
	if (fb_w == 0u || fb_w > SIMFB_MAX_FB_DIM) return 0u;
	uint32_t min_bytes = fb_w * 4u;
	if (ring_w == fb_w && ring_stride >= min_bytes && ring_stride <= min_bytes + 4096u) {
		return ring_stride;
	}
	return simfb_align_stride_256(fb_w);
}

static inline bool simfb_rect_is_zero(struct simfb_rect r) {
	return r.x == 0.0 && r.y == 0.0 && r.w == 0.0 && r.h == 0.0;
}

static inline bool simfb_rect_is_empty(struct simfb_rect r) {
	return !isfinite(r.x) || !isfinite(r.y) || !isfinite(r.w) || !isfinite(r.h) || r.w <= 0.0 || r.h <= 0.0;
}

static inline bool simfb_rect_equal(struct simfb_rect a, struct simfb_rect b) {
	if (!isfinite(a.x) || !isfinite(a.y) || !isfinite(a.w) || !isfinite(a.h) ||
	    !isfinite(b.x) || !isfinite(b.y) || !isfinite(b.w) || !isfinite(b.h)) {
		return false;
	}
	return fabs(a.x - b.x) < 1e-3 && fabs(a.y - b.y) < 1e-3 &&
	       fabs(a.w - b.w) < 1e-3 && fabs(a.h - b.h) < 1e-3;
}

// Preserves the zero-copy, zero-malloc fast path for QuartzCore's SimDisplay::finish_update
// (which submits a single full-size persistent BGRA IOSurface with src == dst == dirty_rect)
// and SimFlipBook::swap_frame (src == dst == full bounds or both zero). Any single-surface swap
// that translates, scales, mismatches framebuffer dimensions, or uses non-BGRA pixel format
// routes through the compositor instead.
static inline bool simfb_is_single_fast_path(
	uint32_t surf_w,
	uint32_t surf_h,
	uint32_t fb_w,
	uint32_t fb_h,
	enum simfb_pixfmt fmt,
	struct simfb_rect src,
	struct simfb_rect dst
) {
	if (fmt != SIMFB_FMT_BGRA8_PREMUL) return false;
	if (surf_w == 0u || surf_h == 0u) return false;
	if (fb_w != 0u && fb_h != 0u && (surf_w != fb_w || surf_h != fb_h)) return false;
	if (simfb_rect_is_zero(src) && simfb_rect_is_zero(dst)) return true;
	return simfb_rect_equal(src, dst);
}

// Exact rounded division by 255 for all 0 <= x <= 65025 (255 * 255).
static inline uint32_t simfb_div255_round(uint32_t x) {
	uint32_t t = x + 128u;
	return (t + (t >> 8)) >> 8;
}

static inline void simfb_load_bgra_premul(const uint8_t* p, enum simfb_pixfmt fmt, uint8_t out[4]) {
	switch (fmt) {
	case SIMFB_FMT_BGRA8_PREMUL:
		out[0] = p[0]; out[1] = p[1]; out[2] = p[2]; out[3] = p[3];
		break;
	case SIMFB_FMT_BGRX8_OPAQUE:
		out[0] = p[0]; out[1] = p[1]; out[2] = p[2]; out[3] = 255u;
		break;
	case SIMFB_FMT_RGBA8_PREMUL:
		out[0] = p[2]; out[1] = p[1]; out[2] = p[0]; out[3] = p[3];
		break;
	case SIMFB_FMT_RGBX8_OPAQUE:
		out[0] = p[2]; out[1] = p[1]; out[2] = p[0]; out[3] = 255u;
		break;
	}
}

// Porter-Duff Src-Over for premultiplied BGRA8888, clamping super-luminous inputs safely.
static inline void simfb_blend_over_bgra(uint8_t* dst, const uint8_t src[4]) {
	uint8_t sa = src[3];
	if (sa == 0u) return;
	if (sa == 255u) {
		dst[0] = src[0];
		dst[1] = src[1];
		dst[2] = src[2];
		dst[3] = 255u;
		return;
	}
	uint32_t inv = 255u - (uint32_t)sa;
	for (int c = 0; c < 4; c++) {
		uint32_t v = (uint32_t)src[c] + simfb_div255_round((uint32_t)dst[c] * inv);
		dst[c] = v > 255u ? 255u : (uint8_t)v;
	}
}

static inline bool simfb_is_near_int(double v) {
	return isfinite(v) && fabs(v) < 1e9 && fabs(v - round(v)) < 1e-3;
}

static inline int64_t simfb_clip_floor_coord(double v, int64_t hi) {
	if (v <= 0.0) return 0;
	if (v >= (double)hi) return hi;
	return (int64_t)floor(v);
}

static inline int64_t simfb_clip_ceil_coord(double v, int64_t hi) {
	if (v <= 0.0) return 0;
	if (v >= (double)hi) return hi;
	return (int64_t)ceil(v);
}

static inline double simfb_clamp_d(double v, double lo, double hi) {
	if (isnan(v) || v < lo) return lo;
	if (v > hi) return hi;
	return v;
}

// Composites `layers[0..nlayers-1]` in submission order (back-to-front) into `dst_buf`
// (premultiplied BGRA8888, `fb_w x fb_h`, row pitch `dst_stride`).
// Trailing padding bytes `[fb_w * 4 .. dst_stride)` on every row are deterministically zeroed
// so `same_frame()` never observes uninitialized padding bytes.
static inline bool simfb_composite_layers(
	uint8_t* dst_buf,
	uint32_t fb_w,
	uint32_t fb_h,
	uint32_t dst_stride,
	const struct simfb_layer_pixels* layers,
	size_t nlayers
) {
	if (!dst_buf || fb_w == 0u || fb_h == 0u || fb_w > SIMFB_MAX_FB_DIM || fb_h > SIMFB_MAX_FB_DIM) {
		return false;
	}
	uint32_t row_bytes = fb_w * 4u;
	if (dst_stride < row_bytes) return false;
	if (nlayers > 0u && !layers) return false;
	if (nlayers > SIMFB_MAX_SURFACES) nlayers = SIMFB_MAX_SURFACES;

	size_t start_layer = 0u;
	// Fast path: if layer 0 is a valid full-frame 1:1 BGRA8 surface covering the entire
	// framebuffer, copy it row-by-row directly without first zeroing the whole buffer.
	if (nlayers > 0u) {
		const struct simfb_layer_pixels* L0 = &layers[0];
		struct simfb_rect s0 = L0->src;
		struct simfb_rect d0 = L0->dst;
		if (simfb_rect_is_zero(s0) && simfb_rect_is_zero(d0)) {
			s0 = (struct simfb_rect){ 0.0, 0.0, (double)L0->width, (double)L0->height };
			d0 = (struct simfb_rect){ 0.0, 0.0, (double)fb_w, (double)fb_h };
		}
		if (L0->pixels && L0->fmt == SIMFB_FMT_BGRA8_PREMUL &&
		    L0->width >= fb_w && L0->height >= fb_h &&
		    L0->width <= SIMFB_MAX_FB_DIM && L0->height <= SIMFB_MAX_FB_DIM &&
		    L0->stride >= L0->width * 4u &&
		    simfb_rect_equal(s0, (struct simfb_rect){ 0.0, 0.0, (double)fb_w, (double)fb_h }) &&
		    simfb_rect_equal(d0, (struct simfb_rect){ 0.0, 0.0, (double)fb_w, (double)fb_h })) {
			uint32_t pad = dst_stride - row_bytes;
			for (uint32_t y = 0u; y < fb_h; y++) {
				uint8_t* dst_row = dst_buf + (size_t)y * dst_stride;
				const uint8_t* src_row = L0->pixels + (size_t)y * L0->stride;
				memcpy(dst_row, src_row, row_bytes);
				if (pad) memset(dst_row + row_bytes, 0, pad);
			}
			start_layer = 1u;
		}
	}
	if (start_layer == 0u) {
		memset(dst_buf, 0, (size_t)dst_stride * fb_h);
	}

	for (size_t li = start_layer; li < nlayers; li++) {
		const struct simfb_layer_pixels* L = &layers[li];
		if (!L->pixels || L->width == 0u || L->height == 0u ||
		    L->width > SIMFB_MAX_FB_DIM || L->height > SIMFB_MAX_FB_DIM ||
		    L->stride < L->width * 4u) continue;
		struct simfb_rect src = L->src;
		struct simfb_rect dst = L->dst;
		if (simfb_rect_is_zero(src) && simfb_rect_is_zero(dst)) {
			src = (struct simfb_rect){ 0.0, 0.0, (double)L->width, (double)L->height };
			dst = (struct simfb_rect){ 0.0, 0.0, (double)fb_w, (double)fb_h };
		}
		if (simfb_rect_is_empty(src) || simfb_rect_is_empty(dst)) continue;

		int64_t dx0 = simfb_clip_floor_coord(dst.x, (int64_t)fb_w);
		int64_t dy0 = simfb_clip_floor_coord(dst.y, (int64_t)fb_h);
		int64_t dx1 = simfb_clip_ceil_coord(dst.x + dst.w, (int64_t)fb_w);
		int64_t dy1 = simfb_clip_ceil_coord(dst.y + dst.h, (int64_t)fb_h);
		if (dx0 >= dx1 || dy0 >= dy1) continue;

		bool unscaled_int =
			fabs(src.w - dst.w) < 1e-3 && fabs(src.h - dst.h) < 1e-3 &&
			simfb_is_near_int(src.x) && simfb_is_near_int(src.y) &&
			simfb_is_near_int(dst.x) && simfb_is_near_int(dst.y);

		if (unscaled_int) {
			int64_t off_x = (int64_t)llround(src.x) - (int64_t)llround(dst.x);
			int64_t off_y = (int64_t)llround(src.y) - (int64_t)llround(dst.y);
			if (dx0 + off_x < 0) dx0 = -off_x;
			if (dy0 + off_y < 0) dy0 = -off_y;
			if (dx1 + off_x > (int64_t)L->width) dx1 = (int64_t)L->width - off_x;
			if (dy1 + off_y > (int64_t)L->height) dy1 = (int64_t)L->height - off_y;
			if (dx0 >= dx1 || dy0 >= dy1) continue;

			size_t span_px = (size_t)(dx1 - dx0);
			if (li == 0u && L->fmt == SIMFB_FMT_BGRA8_PREMUL) {
				size_t span_bytes = span_px * 4u;
				for (int64_t dy = dy0; dy < dy1; dy++) {
					uint8_t* dp = dst_buf + (size_t)dy * dst_stride + (size_t)dx0 * 4u;
					const uint8_t* sp = L->pixels + (size_t)(dy + off_y) * L->stride + (size_t)(dx0 + off_x) * 4u;
					memcpy(dp, sp, span_bytes);
				}
			} else if (L->fmt == SIMFB_FMT_BGRX8_OPAQUE) {
				for (int64_t dy = dy0; dy < dy1; dy++) {
					uint8_t* dp = dst_buf + (size_t)dy * dst_stride + (size_t)dx0 * 4u;
					const uint8_t* sp = L->pixels + (size_t)(dy + off_y) * L->stride + (size_t)(dx0 + off_x) * 4u;
					for (size_t i = 0u; i < span_px; i++, dp += 4u, sp += 4u) {
						dp[0] = sp[0]; dp[1] = sp[1]; dp[2] = sp[2]; dp[3] = 255u;
					}
				}
			} else if (L->fmt == SIMFB_FMT_RGBX8_OPAQUE) {
				for (int64_t dy = dy0; dy < dy1; dy++) {
					uint8_t* dp = dst_buf + (size_t)dy * dst_stride + (size_t)dx0 * 4u;
					const uint8_t* sp = L->pixels + (size_t)(dy + off_y) * L->stride + (size_t)(dx0 + off_x) * 4u;
					for (size_t i = 0u; i < span_px; i++, dp += 4u, sp += 4u) {
						dp[0] = sp[2]; dp[1] = sp[1]; dp[2] = sp[0]; dp[3] = 255u;
					}
				}
			} else if (L->fmt == SIMFB_FMT_BGRA8_PREMUL) {
				for (int64_t dy = dy0; dy < dy1; dy++) {
					uint8_t* dp = dst_buf + (size_t)dy * dst_stride + (size_t)dx0 * 4u;
					const uint8_t* sp = L->pixels + (size_t)(dy + off_y) * L->stride + (size_t)(dx0 + off_x) * 4u;
					for (size_t i = 0u; i < span_px; i++, dp += 4u, sp += 4u) {
						simfb_blend_over_bgra(dp, sp);
					}
				}
			} else {
				for (int64_t dy = dy0; dy < dy1; dy++) {
					uint8_t* dp = dst_buf + (size_t)dy * dst_stride + (size_t)dx0 * 4u;
					const uint8_t* sp = L->pixels + (size_t)(dy + off_y) * L->stride + (size_t)(dx0 + off_x) * 4u;
					for (size_t i = 0u; i < span_px; i++, dp += 4u, sp += 4u) {
						uint8_t px[4];
						simfb_load_bgra_premul(sp, L->fmt, px);
						simfb_blend_over_bgra(dp, px);
					}
				}
			}
			continue;
		}

		// Scaled or subpixel-translated path: clamped bilinear sampling within src rect & surface bounds.
		double max_sx = (double)(L->width - 1u);
		double max_sy = (double)(L->height - 1u);
		double sx_lo = simfb_clamp_d(src.x, 0.0, max_sx);
		double sx_hi = simfb_clamp_d(src.x + src.w - 1.0, sx_lo, max_sx);
		double sy_lo = simfb_clamp_d(src.y, 0.0, max_sy);
		double sy_hi = simfb_clamp_d(src.y + src.h - 1.0, sy_lo, max_sy);
		double scale_x = src.w / dst.w;
		double scale_y = src.h / dst.h;
		if (!isfinite(scale_x) || !isfinite(scale_y) || scale_x <= 0.0 || scale_y <= 0.0) continue;

		for (int64_t dy = dy0; dy < dy1; dy++) {
			double v = src.y + ((double)dy + 0.5 - dst.y) * scale_y - 0.5;
			v = simfb_clamp_d(v, sy_lo, sy_hi);
			uint32_t y0 = (uint32_t)floor(v);
			uint32_t y1 = (y0 + 1u < L->height) ? (y0 + 1u) : y0;
			double frac_y = v - (double)y0;
			uint32_t fy = frac_y <= 0.0 ? 0u : (frac_y >= 1.0 ? 256u : (uint32_t)llround(frac_y * 256.0));
			uint32_t ify = 256u - fy;

			const uint8_t* row0 = L->pixels + (size_t)y0 * L->stride;
			const uint8_t* row1 = L->pixels + (size_t)y1 * L->stride;
			uint8_t* dp = dst_buf + (size_t)dy * dst_stride + (size_t)dx0 * 4u;

			for (int64_t dx = dx0; dx < dx1; dx++, dp += 4u) {
				double u = src.x + ((double)dx + 0.5 - dst.x) * scale_x - 0.5;
				u = simfb_clamp_d(u, sx_lo, sx_hi);
				uint32_t x0 = (uint32_t)floor(u);
				uint32_t x1 = (x0 + 1u < L->width) ? (x0 + 1u) : x0;
				double frac_x = u - (double)x0;
				uint32_t fx = frac_x <= 0.0 ? 0u : (frac_x >= 1.0 ? 256u : (uint32_t)llround(frac_x * 256.0));
				uint32_t ifx = 256u - fx;

				uint8_t c00[4], c10[4], c01[4], c11[4], sampled[4];
				simfb_load_bgra_premul(row0 + (size_t)x0 * 4u, L->fmt, c00);
				simfb_load_bgra_premul(row0 + (size_t)x1 * 4u, L->fmt, c10);
				simfb_load_bgra_premul(row1 + (size_t)x0 * 4u, L->fmt, c01);
				simfb_load_bgra_premul(row1 + (size_t)x1 * 4u, L->fmt, c11);

				uint32_t w00 = ifx * ify;
				uint32_t w10 = fx * ify;
				uint32_t w01 = ifx * fy;
				uint32_t w11 = fx * fy;
				for (int c = 0; c < 4; c++) {
					uint32_t sum = (uint32_t)c00[c] * w00 + (uint32_t)c10[c] * w10 +
					               (uint32_t)c01[c] * w01 + (uint32_t)c11[c] * w11 + 32768u;
					uint32_t val = sum >> 16;
					sampled[c] = val > 255u ? 255u : (uint8_t)val;
				}
				simfb_blend_over_bgra(dp, sampled);
			}
		}
	}
	return true;
}
