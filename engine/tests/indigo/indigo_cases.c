// tests/indigo: host/indigohid/indigo.h on Linux, the same cases as tests/indigo/mac/indigodump.m (Xcode's
// SimulatorKit on a Mac), printed the same way: "<case> <hex of bytes 0x18..size>", timestamps zeroed. test_indigo.py
// builds this with the host compiler and compares its output with goldens.txt (indigodump's).
#include <stdio.h>
#include "../../host/indigohid/indigo.h"

static void dump(const char* name, uint8_t* m) {
	if (!m) { printf("%s null\n", name); return; }
	uint32_t n = m[0x1c], size = ind_size(m);
	for (uint32_t i = 0; i < n; i++) memset(m + 0x20 + i * IND_PAYLOAD + 4, 0, 8);
	printf("%s ", name);
	for (uint32_t i = 0x18; i < size; i++) printf("%02x", m[i]);
	printf("\n");
	free(m);
}

static struct ind_touch_state st;
static uint64_t clk = 1000000000ull;
static void touch(const char* name, double x, double y, const double* p2, int type, int edge) {
	double p[2] = { x, y };
	dump(name, ind_touch(&st, p, p2, IND_TGT_TOUCH, type, 1, 1, edge, clk));
	clk += 20000000ull;
}

int main(void) {
	const uint64_t t = 123;
	const uint32_t kbtype = 3;   // IndigoHIDGetKeyboardType() on the reference Mac
	dump("button_home_down", ind_button(0, 1, 0x33, t));
	dump("button_home_up", ind_button(0, 2, 0x33, t));
	dump("button_lock_down", ind_button(1, 1, 0x33, t));
	dump("button_side_down", ind_button(3000, 1, 0x33, t));
	dump("button_volup_up", ind_button(0x195, 2, 0x33, t));
	dump("key_a_down", ind_key(4, 1, kbtype, t));
	dump("key_a_up", ind_key(4, 2, kbtype, t));
	dump("key_lshift_down", ind_key(0xe1, 1, kbtype, t));
	dump("hid_siri_down", ind_hid(0x33, 0xc, 0xcf, 1, t));
	dump("hid_siri_up", ind_hid(0x33, 0xc, 0xcf, 2, t));
	dump("scroll_mouse", ind_scroll(1, 1.5, -2.5, 0.25, 0x36, t));
	dump("crown", ind_crown_like(3.5, IND_TGT_CROWN, t));
	dump("dial", ind_crown_like(-1, IND_TGT_DIAL, t));
	dump("gesture_0", ind_watch_gesture(0, t));
	dump("gesture_1", ind_watch_gesture(1, t));
	dump("mouse_create", ind_service(5, IND_TGT_MOUSE));
	dump("mouse_remove", ind_service(6, IND_TGT_MOUSE));
	dump("pointer_create", ind_service(3, IND_TGT_POINTER));
	dump("pointer_remove", ind_service(4, IND_TGT_POINTER));
	dump("trackpad_move", ind_trackpad_move(0.3, 0.4, IND_TGT_POINTER, t));
	touch("touch_down", 0.25, 0.75, NULL, 1, 0);
	touch("touch_drag", 0.3, 0.7, NULL, 6, 0);
	touch("touch_up", 0.3, 0.7, NULL, 2, 0);
	for (int e = 1; e <= 5; e++) {
		char n[32];
		snprintf(n, sizeof n, "touch_down_edge%d", e);
		touch(n, 0.5, 0.99, NULL, 1, e);
		snprintf(n, sizeof n, "touch_up_edge%d", e);
		touch(n, 0.5, 0.5, NULL, 2, e);
	}
	{
		const double a[2] = { 0.6, 0.4 }, b[2] = { 0.65, 0.35 };
		touch("touch2_down", 0.4, 0.6, a, 1, 0);
		touch("touch2_drag", 0.35, 0.65, b, 6, 0);
		touch("touch2_drag_lift2", 0.35, 0.65, NULL, 6, 0);
		touch("touch2_up", 0.35, 0.65, NULL, 2, 0);
		touch("touch2b_down", 0.4, 0.6, a, 1, 0);
		touch("touch2b_up", 0.4, 0.6, a, 2, 0);
	}
	{
		double p[2] = { 0.5, 0.5 };
		free(ind_touch(&st, p, NULL, IND_TGT_TOUCH, 1, 1, 1, 0, clk));
		clk += 1000000ull;
		dump("touch_fast_drag", ind_touch(&st, p, NULL, IND_TGT_TOUCH, 6, 1, 1, 0, clk));
		clk += 20000000ull;
		touch("touch_fast_up", 0.5, 0.5, NULL, 2, 0);
		touch("touch_moved", 0.5, 0.5, NULL, 5, 0);
	}
	{
		const double v[16] = { 0, -0.0, -0.0, 0, 1, 0, 1, 0.25, 0, 1, 0.75, 0.5, -0.5, 0.25, 1, -1 };
		dump("gamepad", ind_gamepad(v, t));
	}
	{
		const struct ind_child ch[3] = { { 'b', 0, 0, 0, 1, 1, 1 }, { 'b', 0, 0, 0, 0xff00, 0, 0 }, { 'p', 3, -4, 0, 1, 0, 0 } };
		dump("pointer_event", ind_pointer_event(3, -4, 0, 1, ch, 3, 0x36, t));
		dump("scroll_event", ind_scroll_event(0.5, -6, 0, 0x2000000, 2, 0, 0x36, t));
	}
	printf("keyboard_type %u\n", kbtype);
	return 0;
}
