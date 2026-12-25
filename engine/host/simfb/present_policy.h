#pragma once

// x86Sim: pure C11 present-watchdog and GPU-pending deferral policy shared by simfb.c and host unit tests.
// Prevents slow Lavapipe shader-compile command buffers (e.g. cold iOS 27.2 UIMenu / Liquid Glass blurs taking
// 2-7 s) from being permanently dropped when the watchdog or IOSurfaceLock timeout fires (darwinkit#94).

#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>

#ifndef IOSURF_PENDING_PATH
#define IOSURF_PENDING_PATH "/private/tmp/x86sim-iosurface-pending"
#endif
#ifndef IOSURF_PENDING_N
#define IOSURF_PENDING_N 65536u
#endif

enum {
	SIMFB_WATCHDOG_MS_DEFAULT = 2000u,
	SIMFB_WATCHDOG_MS_MIN     = 250u,
	SIMFB_WATCHDOG_MS_MAX     = 30000u,

	SIMFB_DEFER_MS_DEFAULT    = 15000u,
	SIMFB_DEFER_MS_MIN        = 1000u,
	SIMFB_DEFER_MS_MAX        = 60000u,

	SIMFB_HELD_NONE           = 0u,
	SIMFB_HELD_LAZY           = 1u,
	SIMFB_HELD_GPU_DEFER      = 2u,
};

enum simfb_defer_decision {
	SIMFB_DEFER_WAIT                = 0,
	SIMFB_DEFER_PUBLISH_SYNC        = 1,
	SIMFB_DEFER_PUBLISH_BEST_EFFORT = 2,
};

static inline uint64_t simfb_parse_watchdog_ns(const char* env) {
	uint64_t ms = SIMFB_WATCHDOG_MS_DEFAULT;
	if (env && *env) {
		char* end = NULL;
		long v = strtol(env, &end, 10);
		if (end != env && *end == '\0' && v > 0) {
			if (v < (long)SIMFB_WATCHDOG_MS_MIN) v = (long)SIMFB_WATCHDOG_MS_MIN;
			if (v > (long)SIMFB_WATCHDOG_MS_MAX) v = (long)SIMFB_WATCHDOG_MS_MAX;
			ms = (uint64_t)v;
		}
	}
	return ms * 1000000ull;
}

static inline uint64_t simfb_parse_defer_max_ns(const char* env) {
	uint64_t ms = SIMFB_DEFER_MS_DEFAULT;
	if (env && *env) {
		char* end = NULL;
		long v = strtol(env, &end, 10);
		if (end != env && *end == '\0') {
			if (v <= 0) return 0;
			if (v < (long)SIMFB_DEFER_MS_MIN) v = (long)SIMFB_DEFER_MS_MIN;
			if (v > (long)SIMFB_DEFER_MS_MAX) v = (long)SIMFB_DEFER_MS_MAX;
			ms = (uint64_t)v;
		}
	}
	return ms * 1000000ull;
}

static inline uint64_t simfb_held_state(bool has_lazy, bool has_defer) {
	if (has_defer) return SIMFB_HELD_GPU_DEFER;
	if (has_lazy) return SIMFB_HELD_LAZY;
	return SIMFB_HELD_NONE;
}

static inline bool simfb_should_defer(uint32_t gpu_pending, bool force_avoid_sync, uint64_t defer_max_ns) {
	return defer_max_ns > 0 && !force_avoid_sync && gpu_pending > 0;
}

static inline enum simfb_defer_decision simfb_defer_action(
	uint32_t gpu_pending,
	uint64_t now_ns,
	uint64_t defer_since_ns,
	uint64_t defer_max_ns
) {
	if (gpu_pending == 0) return SIMFB_DEFER_PUBLISH_SYNC;
	if (defer_max_ns == 0 || (now_ns >= defer_since_ns && (now_ns - defer_since_ns) >= defer_max_ns)) {
		return SIMFB_DEFER_PUBLISH_BEST_EFFORT;
	}
	return SIMFB_DEFER_WAIT;
}

// Saturating aggregation of per-surface GPU-pending counters for multi-surface swap operations
// (darwinkit#97): returns 0 iff every surface in the batch is GPU-idle, otherwise saturating sum.
static inline uint32_t simfb_aggregate_gpu_pending(const uint32_t* counts, size_t n) {
	if (!counts || n == 0u) return 0u;
	uint32_t total = 0u;
	for (size_t i = 0u; i < n; i++) {
		if (counts[i] > UINT32_MAX - total) return UINT32_MAX;
		total += counts[i];
	}
	return total;
}
