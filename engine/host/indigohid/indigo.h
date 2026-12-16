// x86Sim: Indigo HID messages, built byte for byte as Xcode's SimulatorKit builds them (IndigoHIDMessageFor*), for
// Apple's own SimulatorHID.framework (loaded by backboardd) to turn into HID events. See docs/protocols/SIMHID.md.
//
// Read from SimulatorKit (Xcode 27.2, Contents/SharedFrameworks/SimulatorKit.framework) and Apple's SimulatorHID
// (CoreSimulator 1174.21), and checked against messages SimulatorKit built on a Mac (tests/indigo: the goldens).
// Offsets are the message's, as in SimulatorKit's code: a mach_msg_header_t (0x18), then u32 payload size (0xa0) at
// 0x18 and u8 payload count at 0x1c, then the payloads (IndigoHIDData, packed, 0xa0 each) from 0x20. A payload: u32 type
// at +0, u64 timestamp (ns of mach_absolute_time) at +4, u32 at +0xc, the event's union at +0x10, s8 parent index at
// +0x90, u8 flags at +0x91 (bit 0: has a timestamp).
//
// Portable C (no Apple headers): the guest job (indigohid.c) and the Linux test (tests/indigo) both build it.
#ifndef X86SIM_INDIGO_H
#define X86SIM_INDIGO_H
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define IND_PAYLOAD 0xa0
#define IND_HEAD 0x20

// IndigoHIDData types (payload +0)
enum { IND_T_BUTTON_LIKE_1 = 1, IND_T_BUTTON = 2, IND_T_SCROLL = 6, IND_T_DIGITIZER = 0xb, IND_T_POINTER = 0x11,
	IND_T_SERVICE = 0x7fff0001 };
// targets (IndigoHIDTarget)
enum { IND_TGT_BUTTONS = 0x33, IND_TGT_TOUCH = 0x32, IND_TGT_CROWN = 0x34, IND_TGT_POINTER = 0x35, IND_TGT_MOUSE = 0x36,
	IND_TGT_KEYBOARD = 0x64, IND_TGT_DIAL = 0xc8, IND_TGT_WATCH_GESTURE = 0x46 };
// IndigoHIDButtonOp
enum { IND_DOWN = 1, IND_UP = 2 };
// NSEventType values IndigoHIDMessageForMouseNSEvent takes
enum { IND_NS_LDOWN = 1, IND_NS_LUP = 2, IND_NS_MOVED = 5, IND_NS_LDRAGGED = 6 };

static inline void ind_u8(uint8_t* m, unsigned o, uint8_t v) { m[o] = v; }
static inline void ind_u16(uint8_t* m, unsigned o, uint16_t v) { memcpy(m + o, &v, 2); }
static inline void ind_u32(uint8_t* m, unsigned o, uint32_t v) { memcpy(m + o, &v, 4); }
static inline void ind_u64(uint8_t* m, unsigned o, uint64_t v) { memcpy(m + o, &v, 8); }
static inline void ind_f64(uint8_t* m, unsigned o, double v) { memcpy(m + o, &v, 8); }
static inline uint32_t ind_get32(const uint8_t* m, unsigned o) { uint32_t v; memcpy(&v, m + o, 4); return v; }

// the message's total size (what the sender puts in msgh_size)
static inline uint32_t ind_size(const uint8_t* m) { return ind_get32(m, 0x18) * m[0x1c] + IND_HEAD; }

// calloc(1, size) + payload size and count, as every builder starts
static inline uint8_t* ind_new(unsigned count) {
	uint8_t* m = (uint8_t*)calloc(1, IND_HEAD + count * IND_PAYLOAD);
	if (!m) return NULL;
	ind_u8(m, 0x1c, (uint8_t)count);
	ind_u32(m, 0x18, IND_PAYLOAD);
	return m;
}

// setTimestamp(payload): the time at +4, the flag at +0x91
static inline void ind_stamp(uint8_t* m, unsigned payload, uint64_t ns) {
	ind_u64(m, payload + 4, ns);
	m[payload + 0x91] |= 1;
}

// IndigoHIDMessageForButton(IndigoHIDButtonKeyCode source, IndigoHIDButtonOp op, IndigoHIDTarget target)
static inline uint8_t* ind_button(uint32_t source, uint32_t op, uint32_t target, uint64_t ns) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_BUTTON);
	ind_stamp(m, 0x20, ns);
	ind_u32(m, 0x30, source); ind_u32(m, 0x34, op); ind_u32(m, 0x38, target);
	return m;
}

// IndigoHIDMessageForKeyboardArbitrary(uint32_t usage, IndigoHIDButtonOp op); kbtype = IndigoHIDGetKeyboardType()
static inline uint8_t* ind_key(uint32_t usage, uint32_t op, uint32_t kbtype, uint64_t ns) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_BUTTON);
	ind_stamp(m, 0x20, ns);
	ind_u32(m, 0x30, 0x2710);
	ind_u32(m, 0x34, op); ind_u32(m, 0x38, IND_TGT_KEYBOARD);
	ind_u32(m, 0x3c, usage); ind_u32(m, 0x40, kbtype);
	return m;
}

// IndigoHIDMessageForHIDArbitrary(IndigoHIDTarget target, uint32_t page, uint32_t usage, IndigoHIDButtonOp op)
static inline uint8_t* ind_hid(uint32_t target, uint32_t page, uint32_t usage, uint32_t op, uint64_t ns) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_BUTTON);
	ind_stamp(m, 0x20, ns);
	ind_u32(m, 0x30, 0x2711); ind_u32(m, 0x34, op);
	ind_u32(m, 0x38, target); ind_u32(m, 0x3c, usage);
	ind_u32(m, 0x44, page);
	return m;
}

// IndigoHIDMessageForScrollEvent(uint32_t a, double x, double y, double z, IndigoHIDTarget target)
static inline uint8_t* ind_scroll(uint32_t a, double x, double y, double z, uint32_t target, uint64_t ns) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_SCROLL);
	ind_stamp(m, 0x20, ns);
	ind_u32(m, 0x30, a);
	ind_f64(m, 0x34, x); ind_f64(m, 0x3c, y); ind_f64(m, 0x44, z);
	ind_u32(m, 0x4c, target);
	return m;
}

// IndigoHIDMessageForDigitalCrownEvent(double) / IndigoHIDMessageForDigitalDialEvent(double): a scroll event on the
// crown (0x34) / dial (0xc8), with 0x10 at +0xc
static inline uint8_t* ind_crown_like(double delta, uint32_t target, uint64_t ns) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_SCROLL);
	ind_stamp(m, 0x20, ns);
	ind_u64(m, 0x34, 0); ind_f64(m, 0x3c, delta); ind_u64(m, 0x44, 0);
	ind_u32(m, 0x4c, target);
	ind_u32(m, 0x2c, 0x10);
	return m;
}

// IndigoHIDMessageForWatchGesture(uint32_t gesture)
static inline uint8_t* ind_watch_gesture(uint32_t gesture, uint64_t ns) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_BUTTON_LIKE_1);
	ind_stamp(m, 0x20, ns);
	ind_u32(m, 0x30, IND_TGT_WATCH_GESTURE); ind_u32(m, 0x34, gesture);
	return m;
}

// IndigoHIDMessageTo{Create,Remove}{Mouse,Pointer}Service: a service operation (no timestamp)
//   op 3 create / 4 remove the pointer (trackpad) service, target 0x35; op 5 create / 6 remove the mouse, target 0x36
static inline uint8_t* ind_service(uint32_t op, uint32_t target) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_SERVICE);
	ind_u32(m, 0x30, op); ind_u32(m, 0x40, target);
	return m;
}

// A display's touchscreen (SimulatorHID's createDigitizerForTargetID:withDisplayUID:isBuiltIn:): service op 1,
// target at 0x40, built in at 0x44, the display's UID (NUL-terminated, under 64 bytes) from 0x45. Sent by the host for
// each display once SimulatorHID has registered (Apple's: the main display as target 0x32, built in).
// Xcode 26's SimulatorHID (CoreSimulator 1051) has createDigitizerForTargetID:withDisplayUID: only: no built-in byte,
// the UID from 0x44 (its service handler strnlen()s 0x44 up to 64 bytes). `legacy` writes that layout; the 27 one there
// would name the display "\x01<uid>", a display SimFramebuffer does not have, and no touch would reach the screen.
static inline uint8_t* ind_create_digitizer(uint32_t target, int builtin, const char* uid, int legacy) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_SERVICE);
	ind_u32(m, 0x30, 1); ind_u32(m, 0x40, target);
	size_t at = 0x45;
	if (legacy) at = 0x44;
	else ind_u8(m, 0x44, builtin ? 1 : 0);
	size_t n = strlen(uid);
	if (n > 63) n = 63;
	memcpy(m + at, uid, n);
	return m;
}

// IndigoHIDMessageForMouseNSEvent(CGPoint* p, CGPoint* p2, IndigoHIDTarget target, NSEventType type, NSSize size,
// IndigoHIDEdge edge): the touchscreen. One finger = 2 payloads (the hand, then the finger), a second finger (Simulator's
// Option-drag pinch) a third. Its state lives in this struct (SimulatorKit keeps it in statics): the last message's time
// (moves within 16 ms of it are dropped: NULL), and the second finger's.
struct ind_touch_state { uint64_t last_ns; int had_second; double second[2]; };

static inline uint8_t* ind_touch(struct ind_touch_state* st, const double* p, const double* p2, uint32_t target,
	unsigned type, double w, double h, unsigned edge, uint64_t ns) {
	static const uint32_t edges[5] = { 0, 0x02040000, 0x08040000, 0x01040000, 0x04040000 };
	int second = p2 != NULL || st->had_second;
	uint8_t* m = ind_new(second ? 3 : 2);
	if (!m) return NULL;
	uint32_t mask = edge <= 4 ? edges[edge] : 0x40000, touching = 0;
	if (type <= 7) {
		if ((1u << type) & 0xa) { mask |= 3; touching = 1; }            // mouse down
		else if ((1u << type) & 0x14) { mask |= 3; touching = 0; }      // mouse up
		else if ((1u << type) & 0xc0) { mask |= 4; touching = 1; }      // dragged
	}
	// Drop only sub-4ms duplicate drag bursts rather than 16ms (which silently dropped up to 50% of
	// 60-120 Hz swipe/pinch/Web Hub moves; darwinkit#34).
	if (!(mask & 0x802) && ns - st->last_ns <= 3999999) { free(m); return NULL; }
	// payload 0, the hand
	ind_u32(m, 0x20, IND_T_DIGITIZER);
	ind_u64(m, 0x24, ns);
	ind_u32(m, 0x30, 0x00400002); ind_u32(m, 0x34, 1);
	ind_u32(m, 0x38, mask);
	ind_f64(m, 0x3c, p[0] / w); ind_f64(m, 0x44, p[1] / h);
	ind_u32(m, 0x64, touching); ind_u32(m, 0x68, touching);
	ind_u32(m, 0x6c, target);
	ind_u32(m, 0x70, 1); ind_u32(m, 0x74, 2);
	ind_u16(m, 0xb0, 0x1ff);
	// payload 1, the first finger: payload 0 and these
	memcpy(m + 0xc0, m + 0x20, IND_PAYLOAD);
	ind_u32(m, 0xd0, 1); ind_u32(m, 0xd4, 2);
	ind_f64(m, 0xfc, 90.0);
	ind_f64(m, 0x118, 1.5);
	ind_f64(m, 0x120, 1.5); ind_f64(m, 0x128, 0.0);
	ind_f64(m, 0x130, 4.6); ind_f64(m, 0x138, 3.8);
	if (second) {
		memcpy(m + 0x160, m + 0xc0, IND_PAYLOAD);
		uint32_t mask2 = 3, now_second = 0;
		if (type == IND_NS_LUP || type == 4) {
			mask2 = 3; now_second = 0;
		} else if (p2 && st->had_second) {
			mask2 = 4; now_second = 1;
		} else if (p2) {
			mask2 = 3; now_second = 1;
		} else {            // the second finger left (Option let go): lifted
			mask2 = 3; now_second = 0;
		}
		if (p2) { st->second[0] = p2[0]; st->second[1] = p2[1]; }
		st->had_second = now_second;
		const double* q = p2 ? p2 : st->second;
		ind_u32(m, 0x170, 2); ind_u32(m, 0x174, 3);
		ind_u32(m, 0x178, mask2);
		ind_f64(m, 0x17c, q[0] / w); ind_f64(m, 0x184, q[1] / h);
		ind_u32(m, 0x1a4, now_second); ind_u32(m, 0x1a8, now_second);
		ind_u32(m, 0x1ac, target);
	}
	st->last_ns = ns;
	return m;
}

// IndigoHIDMessageForGameControllerEvent(GCExtendedGamepad*): type 0x23, 1 at +0xc, then the controller's values as
// doubles from 0x30: up down left right A B X Y L1 R1 L2 R2 LX LY RX RY (buttons 0..1, sticks -1..1, y up)
static inline uint8_t* ind_gamepad(const double v[16], uint64_t ns) {
	uint8_t* m = ind_new(1);
	if (!m) return NULL;
	ind_u32(m, 0x20, 0x23);
	ind_stamp(m, 0x20, ns);
	ind_u32(m, 0x2c, 1);
	for (int i = 0; i < 16; i++) ind_f64(m, 0x30 + 8 * i, v[i]);
	return m;
}

// IndigoHIDMessageForTrackpadMoveEvent(CGPoint p, IndigoHIDTarget target): a hand and a finger hovering (range, no
// touch) at p on the trackpad
static inline uint8_t* ind_trackpad_move(double x, double y, uint32_t target, uint64_t ns) {
	uint8_t* m = ind_new(2);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_DIGITIZER);
	ind_stamp(m, 0x20, ns);
	ind_u32(m, 0x2c, 1); ind_u32(m, 0x30, 0x00400002); ind_u32(m, 0x34, 1); ind_u32(m, 0x38, 4);
	ind_f64(m, 0x3c, x); ind_f64(m, 0x44, y);
	ind_u32(m, 0x64, 1); ind_u32(m, 0x68, 1); ind_u32(m, 0x6c, target); ind_u32(m, 0x74, 3);
	ind_u8(m, 0xb0, 0xff);
	memcpy(m + 0xc0, m + 0x20, IND_PAYLOAD);
	ind_u32(m, 0xd0, 2); ind_u32(m, 0xd4, 2); ind_u32(m, 0x114, 2);
	ind_f64(m, 0xfc, 90.0);
	return m;
}

// IndigoHIDMessageForScrollEventFromHIDEventRef(scroll event, target): an empty pointer parent (type 0x11) and the
// scroll (type 6) as its child: deltas at +0x14, flags at +0xc, phase and momentum at +0x34 / +0x38. Both payloads say
// parent 0 with the timestamp flag (+0x90 = 0, +0x91 = 1).
static inline uint8_t* ind_scroll_event(double dx, double dy, double dz, uint32_t flags, uint32_t phase, uint32_t momentum,
	uint32_t target, uint64_t ns) {
	uint8_t* m = ind_new(2);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_POINTER); ind_u64(m, 0x24, ns); ind_u8(m, 0xb1, 1); ind_u32(m, 0x4c, target);
	ind_u32(m, 0xc0, IND_T_SCROLL); ind_u64(m, 0xc4, ns); ind_u8(m, 0x151, 1);
	ind_u32(m, 0xcc, flags);
	ind_f64(m, 0xd4, dx); ind_f64(m, 0xdc, dy); ind_f64(m, 0xe4, dz);
	ind_u32(m, 0xec, target);
	ind_u32(m, 0xf4, phase); ind_u32(m, 0xf8, momentum);
	return m;
}

// IndigoHIDMessageForPointerEventFromHIDEventRef(pointer event, target), for a relative pointer event (dx, dy, button
// mask) whose children are given: type 0x11 the parent's deltas and mask at +0x10..+0x28, target at +0x2c; each child a
// payload with the parent's timestamp: a pointer child (0x11) like the parent, a button child (0x7a41) with its mask at
// +0x10, button number at +0x14, state at +0x18, target at +0x1c. Children here: kinds[i] 'p' pointer, 'b' button
// (mask, number, state from cvals).
struct ind_child { char kind; double dx, dy, dz; uint32_t a, b, c; };
static inline uint8_t* ind_pointer_event(double dx, double dy, double dz, uint32_t mask, const struct ind_child* ch, unsigned n,
	uint32_t target, uint64_t ns) {
	uint8_t* m = ind_new(n + 1);
	if (!m) return NULL;
	ind_u32(m, 0x20, IND_T_POINTER);
	ind_stamp(m, 0x20, ns);
	for (unsigned i = 0; i < n; i++) {
		unsigned o = 0x20 + (i + 1) * IND_PAYLOAD;
		ind_u64(m, o + 4, ns); m[o + 0x91] |= 1;
		if (ch[i].kind == 'p') {
			ind_u32(m, o, IND_T_POINTER);
			ind_u32(m, o + 0x28, ch[i].a);
			ind_f64(m, o + 0x10, ch[i].dx); ind_f64(m, o + 0x18, ch[i].dy); ind_f64(m, o + 0x20, ch[i].dz);
			ind_u32(m, o + 0x2c, target);
		} else if (ch[i].kind == 'b') {
			ind_u32(m, o, 0x7a41);
			ind_u32(m, o + 0x14, ch[i].b); ind_u32(m, o + 0x18, ch[i].c); ind_u32(m, o + 0x10, ch[i].a);
			ind_u32(m, o + 0x1c, target);
		}
	}
	ind_f64(m, 0x30, dx); ind_f64(m, 0x38, dy); ind_f64(m, 0x40, dz);
	ind_u32(m, 0x48, mask); ind_u32(m, 0x4c, target);
	return m;
}

#endif
