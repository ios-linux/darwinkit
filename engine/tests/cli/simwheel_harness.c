// host/indigohid/wheel.h on Linux, on a virtual clock (tests/cli/test_simwheel.py builds and drives it). stdin, a line each:
//   kind finger|pointer|crown|tv|none     what the device is (default finger)
//   screen <w> <h>                        its size in points (default 400 x 800)
//   wait <ms>                             the clock on that far, running the frames due on the way
//   run                                   on until the gesture is over (at most 10 s)
//   wheel ...                             a command, as simhid takes it
// stdout: what the gesture sends, a line each, prefixed by the clock in ms:
//   <ms> touch down|move|up <x> <y> | <ms> at <x> <y> | <ms> scroll pointer|crown <phase> <dx> <dy> | <ms> key <usage>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static uint64_t clock_ns;
static int kind = 1;
static double scr_w = 400, scr_h = 800;
static uint64_t wheel_now(void) { return clock_ns; }
static int wheel_kind(void) { return kind; }
static void wheel_screen_pt(double* w, double* h) { *w = scr_w; *h = scr_h; }
static void wheel_out_touch(const char* phase, double x, double y) { printf("%llu touch %s %.5f %.5f\n", (unsigned long long)(clock_ns / 1000000), phase, x, y); }
static void wheel_out_pointer_at(double x, double y) { printf("%llu at %.5f %.5f\n", (unsigned long long)(clock_ns / 1000000), x, y); }
static void wheel_out_scroll(int crown, int phase, double dx, double dy) {
	printf("%llu scroll %s %d %.3f %.3f\n", (unsigned long long)(clock_ns / 1000000), crown ? "crown" : "pointer", phase, dx, dy);
}
static void wheel_out_key(unsigned u) { printf("%llu key 0x%x\n", (unsigned long long)(clock_ns / 1000000), u); }
static void wheel_log(const char* line) { printf("%llu bad %s\n", (unsigned long long)(clock_ns / 1000000), line); }
#include "../../host/indigohid/wheel.h"

// the clock to `until`, the timer's ticks on the way (as simhid's wheel thread)
static void advance(uint64_t until) {
	while (wh.mode != WM_NONE && wh.next_ns <= until) {
		if (wh.next_ns > clock_ns) clock_ns = wh.next_ns;
		wheel_tick();
	}
	if (until > clock_ns) clock_ns = until;
}

int main(void) {
	char line[512];
	static const char* kinds[] = { "none", "finger", "pointer", "crown", "tv" };
	clock_ns = 1000 * WHEEL_MS;
	while (fgets(line, sizeof(line), stdin)) {
		line[strcspn(line, "\r\n")] = 0;
		char k[16];
		double a, b;
		if (sscanf(line, "kind %15s", k) == 1) {
			for (int i = 0; i < 5; i++) if (!strcmp(k, kinds[i])) kind = i;
		} else if (sscanf(line, "screen %lf %lf", &a, &b) == 2) {
			scr_w = a; scr_h = b;
		} else if (sscanf(line, "wait %lf", &a) == 1) {
			advance(clock_ns + (uint64_t)(a * WHEEL_MS));
		} else if (!strcmp(line, "run")) {
			advance(clock_ns + 10000 * WHEEL_MS);
		} else if (!strncmp(line, "wheel", 5)) {
			wheel_command(line);
		}
		fflush(stdout);
	}
	return 0;
}
