// x86Sim: the mouse wheel / touchpad scroll of every viewer (the launcher, the browser view, simview), one gesture
// here so they all scroll alike. host/indigohid/indigohid.c includes it (its "wheel" command and a timer thread);
// tests/cli/test_simwheel.py builds it on Linux with tests/cli/simwheel_harness.c and checks what it sends.
//
// The viewer sends what the host gave it:
//   wheel notch <dx> <dy> <nx> <ny>             a discrete wheel's notches (a mouse wheel, an X11 touchpad)
//   wheel px <dx> <dy> <nx> <ny> <pw> <ph>      smooth scroll in host pixels over the screen's picture, pw x ph
//   wheel end                                   the touchpad's fingers left it
//   wheel lift                                  let go now
// positive dy = the page scrolls down (the wheel turned towards the user; content moves up), dx > 0 right; (nx, ny) the
// pointer, 0..1 of the panel as the touches. What it becomes depends on the device:
//   - iPhone / iPad: a finger dragging the content, down at the pointer (off the edges, which would be a system
//     gesture) and moved in steps a frame (WHEEL_STEP_PT), WHEEL_SLOP_PT further at first (UIKit's pan eats its first
//     ~20 pt: a notch's 35 pt moved Settings 9-18 pt without it, a single 40 px jump 0), lifted and put down again where
//     it began near an edge, held still a few frames (~1 pt of jitter: a sample at the same place is no move) before
//     it lifts WHEEL_IDLE_MS after the scroll stopped (no fling: a finger that jumped a notch and lifted threw Settings
//     a whole screen), lifted while moving at a touchpad's end (UIKit flings, as after a real swipe).
//     An iPad whose mouse is there (pointer capture) gets the mouse's phased scroll instead, as Apple's iPad simulator
//     delivers the host's scroll (Began, a Changed per host event, Ended at the end or after the pause).
//   - Vision Pro: the system pointer's phased scroll where the pointer is (touches reach nothing there).
//   - Apple Watch: the Digital Crown, phased the same way: WHEEL_CROWN a notch, a touchpad's pixels one for one
//     (Xcode 27's DeviceHub hands the host scroll's scrollingDelta to the crown unscaled, with its phase; our crown
//     units are Apple's: delta 1 x 8 turned digitalCrownRotation 0.27 here, 0.3 in Apple's simulator).
//   - Apple TV: an arrow key a notch (the remote's swipes do not reach tvOS's focus engine from here, SIMHID.md).
// A touchpad's pixels count WHEEL_NOTCH_PX to the notch for the crown and the TV; for a finger and the pointer they are
// the screen's own (the content follows the fingers on the picture).
//
// The includer declares these before including it (and defines them anywhere):
//   static uint64_t wheel_now(void);                                     monotonic ns
//   static int wheel_kind(void);                                         WK_* for this device now
//   static void wheel_screen_pt(double* w, double* h);                   the screen in points
//   static void wheel_out_touch(const char* phase, double x, double y);  down / move / up of the finger
//   static void wheel_out_pointer_at(double x, double y);                the pointer put there (0..1)
//   static void wheel_out_scroll(int crown, int phase, double dx, double dy);  a scroll event (IOHIDEventPhase 1 2 4)
//   static void wheel_out_key(unsigned usage);                           a key pressed and released
//   static void wheel_log(const char* line);                             a malformed command
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define WHEEL_NOTCH_PT 40.0     // points a notch moves the finger / scrolls the pointer
#define WHEEL_NOTCH_PX 40.0     // touchpad pixels to the notch (the browser's DOM_DELTA_LINE, GTK's and egui's line)
#define WHEEL_CROWN 40.0        // crown delta a notch
#define WHEEL_SLOP_PT 20.0
#define WHEEL_STEP_PT 12.0      // the finger's step a frame (at least; or a third of the way left)
#define WHEEL_FRAME_MS 16
#define WHEEL_IDLE_MS 140
#define WHEEL_HOLD_FRAMES 6
#define WHEEL_JITTER_PT 1.0
#define WHEEL_MS 1000000ull

enum { WK_NONE, WK_FINGER, WK_POINTER, WK_CROWN, WK_TV };
enum { WM_NONE, WM_FINGER, WM_POINTER, WM_CROWN };
static struct {
	int mode;
	double start[2], at[2], to[2];         // normalized: where it went down, where it is, where the scroll takes it
	bool end;                              // the touchpad's scroll ended: lift once caught up
	int hold;                              // -1 moving / waiting for the pause, else the hold's frame
	uint64_t next_ns, last_ns;             // the next tick; the last scroll input
	double acc[2];                         // Apple TV: notches towards the next arrow
} wh;

// the gesture over: the finger up where it is, the pointer's / crown's scroll Ended
static void wheel_lift(void) {
	if (wh.mode == WM_FINGER) wheel_out_touch("up", wh.at[0], wh.at[1]);
	else if (wh.mode == WM_POINTER || wh.mode == WM_CROWN) wheel_out_scroll(wh.mode == WM_CROWN, 4, 0, 0);
	wh.mode = WM_NONE;
	wh.end = false;
}

// a new finger's travel grows by the pan's slop in the way it moves (dx, dy: the scroll's sign)
static void wheel_slop(double dx, double dy) {
	double sw, sh;
	wheel_screen_pt(&sw, &sh);
	if (!dx && !dy) return;
	if (fabs(dy) >= fabs(dx)) wh.to[1] -= (dy > 0 ? 1 : -1) * WHEEL_SLOP_PT / sh;
	else wh.to[0] -= (dx > 0 ? 1 : -1) * WHEEL_SLOP_PT / sw;
}

// due when wheel_now() >= wh.next_ns (and wh.mode): a frame of the finger, a step towards where the scroll has taken
// it; caught up: the pause, the hold, the lift. The pointer's and the crown's scroll end after the pause.
static void wheel_tick(void) {
	const uint64_t t = wheel_now(), idle = wh.last_ns + WHEEL_IDLE_MS * WHEEL_MS;
	if (wh.mode == WM_POINTER || wh.mode == WM_CROWN) {
		if (wh.end || t >= idle) wheel_lift();
		else wh.next_ns = idle;
		return;
	}
	if (wh.mode != WM_FINGER) return;
	double sw, sh;
	wheel_screen_pt(&sw, &sh);
	const double rx = (wh.to[0] - wh.at[0]) * sw, ry = (wh.to[1] - wh.at[1]) * sh, dist = sqrt(rx * rx + ry * ry);
	if (!isfinite(dist) || !isfinite(wh.at[0]) || !isfinite(wh.at[1]) || !isfinite(wh.to[0]) || !isfinite(wh.to[1])) {
		wheel_lift();
		return;
	}
	if (dist < 0.5) {
		if (wh.end) { wheel_lift(); return; }   // the touchpad's fingers left: up at the speed it had (UIKit flings)
		if (wh.hold < 0) {
			if (t < idle) { wh.next_ns = idle; return; }
			wh.hold = 0;
		}
		// the hold: still (but for the jitter) a few frames, so UIKit's last samples have no speed
		if (wh.hold >= WHEEL_HOLD_FRAMES) { wheel_lift(); return; }
		wheel_out_touch("move", wh.at[0], wh.at[1] + (wh.hold % 2 == 0 ? WHEEL_JITTER_PT / sh : 0));
		wh.hold++;
		wh.next_ns = t + WHEEL_FRAME_MS * WHEEL_MS;
		return;
	}
	wh.hold = -1;
	const double k = fmin(1.0, fmax(WHEEL_STEP_PT, dist / 3) / dist);
	wh.at[0] += rx * k / sw;
	wh.at[1] += ry * k / sh;
	const double x = fmin(0.95, fmax(0.05, wh.at[0])), y = fmin(0.92, fmax(0.08, wh.at[1]));
	wheel_out_touch("move", x, y);
	if (x != wh.at[0] || y != wh.at[1]) {
		// ran out of screen: lift and grab again where the scroll began, the rest of the travel still to go
		wheel_out_touch("up", x, y);
		wh.to[0] = wh.start[0] + wh.to[0] - x;
		wh.to[1] = wh.start[1] + wh.to[1] - y;
		wh.at[0] = wh.start[0]; wh.at[1] = wh.start[1];
		wheel_out_touch("down", wh.at[0], wh.at[1]);
		wheel_slop(-rx, -ry);
	}
	wh.next_ns = t + WHEEL_FRAME_MS * WHEEL_MS;
}

// a "wheel ..." command; true: the timer may have something to do sooner (wake it)
static bool wheel_command(const char* line) {
	if (!strcmp(line, "wheel lift")) { if (wh.mode) wheel_lift(); return false; }
	if (!strcmp(line, "wheel end")) {
		if (!wh.mode) return false;
		wh.end = true;
		wh.next_ns = wheel_now();
		return true;
	}
	char unit[8] = "";
	double dx = 0, dy = 0, nx = 0.5, ny = 0.5, pw = 0, ph = 0;
	const int n = sscanf(line, "wheel %7s %lf %lf %lf %lf %lf %lf", unit, &dx, &dy, &nx, &ny, &pw, &ph);
	const bool px = !strcmp(unit, "px");
	if (n < 3 || (!px && strcmp(unit, "notch")) || (px && (n < 7 || !isfinite(pw) || !isfinite(ph) || pw <= 0 || ph <= 0)) ||
	    !isfinite(dx) || !isfinite(dy) || !isfinite(nx) || !isfinite(ny)) {
		wheel_log(line);
		return false;
	}
	// Clamp huge deltas so pdx/pdy never overflow to inf/NaN and WK_TV never spins indefinitely.
	const double max_delta = px ? 100000.0 : 10000.0;
	if (dx > max_delta) dx = max_delta;
	else if (dx < -max_delta) dx = -max_delta;
	if (dy > max_delta) dy = max_delta;
	else if (dy < -max_delta) dy = -max_delta;
	if (!dx && !dy) return false;
	double sw, sh;
	wheel_screen_pt(&sw, &sh);
	if (!isfinite(sw) || !isfinite(sh) || sw <= 0 || sh <= 0) return false;
	// notches (the crown, the TV) and points (a finger, the pointer)
	const double ndx = px ? dx / WHEEL_NOTCH_PX : dx, ndy = px ? dy / WHEEL_NOTCH_PX : dy;
	const double pdx = px ? dx / pw * sw : dx * WHEEL_NOTCH_PT, pdy = px ? dy / ph * sh : dy * WHEEL_NOTCH_PT;
	if (!isfinite(pdx) || !isfinite(pdy)) return false;
	nx = fmin(1, fmax(0, nx)); ny = fmin(1, fmax(0, ny));
	const uint64_t t = wheel_now();
	switch (wheel_kind()) {
	case WK_TV: {
		wh.acc[0] += ndx; wh.acc[1] += ndy;
		if (!isfinite(wh.acc[0])) wh.acc[0] = 0;
		if (!isfinite(wh.acc[1])) wh.acc[1] = 0;
		int emitted = 0;
		while ((fabs(wh.acc[0]) >= 1 || fabs(wh.acc[1]) >= 1) && emitted < 32) {
			unsigned u;
			if (wh.acc[1] >= 1) { wh.acc[1] -= 1; u = 0x51; }          // down arrow
			else if (wh.acc[1] <= -1) { wh.acc[1] += 1; u = 0x52; }    // up
			else if (wh.acc[0] >= 1) { wh.acc[0] -= 1; u = 0x4f; }     // right
			else { wh.acc[0] += 1; u = 0x50; }                         // left
			wheel_out_key(u);
			emitted++;
		}
		// Discard excess backlog if clamped so subsequent scrolls stay responsive.
		if (emitted >= 32) { wh.acc[0] = 0; wh.acc[1] = 0; }
		return false;
	}
	case WK_CROWN:
		if (!ndy) return false;
		if (wh.mode != WM_CROWN) { if (wh.mode) wheel_lift(); wh.mode = WM_CROWN; wheel_out_scroll(1, 1, 0, 0); }
		wheel_out_scroll(1, 2, 0, ndy * WHEEL_CROWN);
		break;
	case WK_POINTER:
		if (wh.mode != WM_POINTER) {
			if (wh.mode) wheel_lift();
			wh.mode = WM_POINTER;
			wheel_out_pointer_at(nx, ny);
			wheel_out_scroll(0, 1, 0, 0);
		} else if (fabs(nx - wh.at[0]) > 1e-4 || fabs(ny - wh.at[1]) > 1e-4) {
			wheel_out_pointer_at(nx, ny);
		}
		wh.at[0] = nx; wh.at[1] = ny;
		wheel_out_scroll(0, 2, pdx, pdy);
		break;
	case WK_FINGER:
		if (wh.mode != WM_FINGER) {
			if (wh.mode) wheel_lift();
			wh.mode = WM_FINGER;
			wh.start[0] = fmin(0.9, fmax(0.1, nx)); wh.start[1] = fmin(0.85, fmax(0.15, ny));
			wh.at[0] = wh.to[0] = wh.start[0]; wh.at[1] = wh.to[1] = wh.start[1];
			wheel_out_touch("down", wh.at[0], wh.at[1]);
			wheel_slop(pdx, pdy);
			wh.next_ns = t + WHEEL_FRAME_MS * WHEEL_MS;
		} else if (wh.hold >= 0 || wh.next_ns > t + WHEEL_FRAME_MS * WHEEL_MS) {
			wh.next_ns = t + WHEEL_FRAME_MS * WHEEL_MS;   // moving again (from the pause or the hold)
		}
		wh.hold = -1;
		// content follows the scroll: scrolling down moves the finger up
		wh.to[0] -= pdx / sw;
		wh.to[1] -= pdy / sh;
		break;
	default:
		return false;
	}
	wh.end = false;
	wh.last_ns = t;
	return true;
}
