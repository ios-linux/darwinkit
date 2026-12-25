#include "../../host/simfb/present_policy.h"
#include <assert.h>
#include <stdio.h>

static void test_watchdog_parsing(void) {
	assert(simfb_parse_watchdog_ns(NULL) == 2000ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("") == 2000ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("bogus") == 2000ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("0") == 2000ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("-50") == 2000ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("100") == 250ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("1500") == 1500ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("99999") == 30000ull * 1000000ull);
	assert(simfb_parse_watchdog_ns("2500ms") == 2000ull * 1000000ull);
}

static void test_defer_max_parsing(void) {
	assert(simfb_parse_defer_max_ns(NULL) == 15000ull * 1000000ull);
	assert(simfb_parse_defer_max_ns("") == 15000ull * 1000000ull);
	assert(simfb_parse_defer_max_ns("0") == 0);
	assert(simfb_parse_defer_max_ns("-1") == 0);
	assert(simfb_parse_defer_max_ns("500") == 1000ull * 1000000ull);
	assert(simfb_parse_defer_max_ns("8000") == 8000ull * 1000000ull);
	assert(simfb_parse_defer_max_ns("120000") == 60000ull * 1000000ull);
	assert(simfb_parse_defer_max_ns("bad") == 15000ull * 1000000ull);
}

static void test_held_state_precedence(void) {
	assert(simfb_held_state(false, false) == SIMFB_HELD_NONE);
	assert(simfb_held_state(true, false) == SIMFB_HELD_LAZY);
	assert(simfb_held_state(false, true) == SIMFB_HELD_GPU_DEFER);
	assert(simfb_held_state(true, true) == SIMFB_HELD_GPU_DEFER);
}

static void test_cold_lavapipe_uimenu_compile_never_drops(void) {
	const uint64_t defer_max = simfb_parse_defer_max_ns(NULL); // 15 s
	const uint64_t t0 = 100ull * 1000000000ull;

	// At t = 2.0 s watchdog fires while cold 4.9 s UIMenu blur CB still holds gPending[sid] == 1.
	assert(simfb_should_defer(1, false, defer_max));
	assert(!simfb_should_defer(0, false, defer_max));
	assert(!simfb_should_defer(1, true, defer_max));
	assert(!simfb_should_defer(1, false, 0));

	// At t = 2.0 s .. 4.8 s: still waiting, never dropped!
	assert(simfb_defer_action(1, t0 + 2000ull * 1000000ull, t0, defer_max) == SIMFB_DEFER_WAIT);
	assert(simfb_defer_action(2, t0 + 4800ull * 1000000ull, t0, defer_max) == SIMFB_DEFER_WAIT);

	// At t = 4.9 s: Lavapipe CB completes and vkmtl decrements gPending[sid] -> 0.
	// simfb immediately publishes synchronously with complete pixels!
	assert(simfb_defer_action(0, t0 + 4900ull * 1000000ull, t0, defer_max) == SIMFB_DEFER_PUBLISH_SYNC);

	// Even if clock is at or past deadline, gpu_pending == 0 prefers clean sync publish.
	assert(simfb_defer_action(0, t0 + defer_max + 1000ull, t0, defer_max) == SIMFB_DEFER_PUBLISH_SYNC);

	// Truly wedged GPU (metalhostd died mid-CB without clearing gPending): falls back to best-effort avoid-sync
	// once defer_max elapses, so display never hangs indefinitely.
	assert(simfb_defer_action(1, t0 + defer_max - 1ull, t0, defer_max) == SIMFB_DEFER_WAIT);
	assert(simfb_defer_action(1, t0 + defer_max, t0, defer_max) == SIMFB_DEFER_PUBLISH_BEST_EFFORT);
	assert(simfb_defer_action(1, t0 + 500ull, t0, 0) == SIMFB_DEFER_PUBLISH_BEST_EFFORT);
	// Clock skew / now_ns < defer_since_ns: never wraps into unsigned underflow; waits safely when defer_max > 0.
	assert(simfb_defer_action(1, t0 - 100ull, t0, defer_max) == SIMFB_DEFER_WAIT);
}

static void test_aggregate_gpu_pending(void) {
	assert(simfb_aggregate_gpu_pending(NULL, 0) == 0u);
	assert(simfb_aggregate_gpu_pending(NULL, 4) == 0u);
	uint32_t all_idle[3] = { 0u, 0u, 0u };
	assert(simfb_aggregate_gpu_pending(all_idle, 3) == 0u);
	uint32_t mixed[4] = { 0u, 2u, 0u, 3u };
	assert(simfb_aggregate_gpu_pending(mixed, 4) == 5u);
	// Saturates instead of wrapping around UINT32_MAX.
	uint32_t sat[2] = { UINT32_MAX - 1u, 5u };
	assert(simfb_aggregate_gpu_pending(sat, 2) == UINT32_MAX);
}

int main(void) {
	test_watchdog_parsing();
	test_defer_max_parsing();
	test_held_state_precedence();
	test_cold_lavapipe_uimenu_compile_never_drops();
	test_aggregate_gpu_pending();
	printf("present_defer_test: all assertions passed\n");
	return 0;
}
