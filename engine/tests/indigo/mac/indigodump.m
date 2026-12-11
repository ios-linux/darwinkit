// indigodump: Xcode's own Indigo messages, as goldens for host/indigohid/indigo.h (tests/indigo/test_indigo.py).
// Runs on the Mac (comparison only: it calls SimulatorKit's IndigoHIDMessageFor* builders with fixed arguments and
// prints each message). One line per case: "<case> <hex of bytes 0x18..size>", every payload's timestamp (+4..+0xc)
// zeroed. Cases must match tests/indigo/cases.txt, which test_indigo.py replays through indigo.h on Linux.
//   clang -fobjc-arc -o indigodump indigodump.m -framework Foundation -framework AppKit -framework IOKit -framework GameController
#import <Foundation/Foundation.h>
#import <AppKit/AppKit.h>
#import <GameController/GameController.h>
#include <dlfcn.h>
#include <mach/mach_time.h>

typedef struct __IOHIDEvent* IOHIDEventRef;
extern IOHIDEventRef IOHIDEventCreateRelativePointerEvent(CFAllocatorRef, uint64_t, double, double, double, uint32_t, uint32_t, uint32_t);
extern IOHIDEventRef IOHIDEventCreateButtonEvent(CFAllocatorRef, uint64_t, uint32_t, CFIndex, uint32_t, uint32_t);
extern IOHIDEventRef IOHIDEventCreateScrollEvent(CFAllocatorRef, uint64_t, double, double, double, uint32_t);
extern void IOHIDEventSetPhase(IOHIDEventRef, uint16_t);
extern void IOHIDEventSetScrollMomentum(IOHIDEventRef, uint32_t);
extern void IOHIDEventAppendEvent(IOHIDEventRef, IOHIDEventRef, uint32_t);

static void* sk;
#define F(ret, name, ...) ((ret(*)(__VA_ARGS__))dlsym(sk, #name))

static void dump(const char* name, const uint8_t* m) {
	if (!m) { printf("%s null\n", name); return; }
	uint32_t psz, n = m[0x1c];
	memcpy(&psz, m + 0x18, 4);
	uint32_t size = 0x20 + psz * n;
	uint8_t* c = malloc(size);
	memcpy(c, m, size);
	for (uint32_t i = 0; i < n; i++) memset(c + 0x20 + i * psz + 4, 0, 8);
	printf("%s ", name);
	for (uint32_t i = 0x18; i < size; i++) printf("%02x", c[i]);
	printf("\n");
	free(c);
}

static void touch(const char* name, double x, double y, double* p2, int type, int edge) {
	CGPoint p = CGPointMake(x, y), q = p2 ? CGPointMake(p2[0], p2[1]) : CGPointZero;
	uint8_t* m = F(uint8_t*, IndigoHIDMessageForMouseNSEvent, CGPoint*, CGPoint*, int, NSEventType, CGSize, int)(&p, p2 ? &q : NULL, 0x32,
		(NSEventType)type, CGSizeMake(1, 1), edge);
	dump(name, m);
	usleep(20000);
}

int main(void) { @autoreleasepool {
	sk = dlopen("/Applications/Xcode.app/Contents/SharedFrameworks/SimulatorKit.framework/SimulatorKit", RTLD_NOW);
	if (!sk) { fprintf(stderr, "%s\n", dlerror()); return 1; }
	dump("button_home_down", F(uint8_t*, IndigoHIDMessageForButton, int, int, int)(0, 1, 0x33));
	dump("button_home_up", F(uint8_t*, IndigoHIDMessageForButton, int, int, int)(0, 2, 0x33));
	dump("button_lock_down", F(uint8_t*, IndigoHIDMessageForButton, int, int, int)(1, 1, 0x33));
	dump("button_side_down", F(uint8_t*, IndigoHIDMessageForButton, int, int, int)(3000, 1, 0x33));
	dump("button_volup_up", F(uint8_t*, IndigoHIDMessageForButton, int, int, int)(0x195, 2, 0x33));
	dump("key_a_down", F(uint8_t*, IndigoHIDMessageForKeyboardArbitrary, uint32_t, int)(4, 1));
	dump("key_a_up", F(uint8_t*, IndigoHIDMessageForKeyboardArbitrary, uint32_t, int)(4, 2));
	dump("key_lshift_down", F(uint8_t*, IndigoHIDMessageForKeyboardArbitrary, uint32_t, int)(0xe1, 1));
	dump("hid_siri_down", F(uint8_t*, IndigoHIDMessageForHIDArbitrary, int, uint32_t, uint32_t, int)(0x33, 0xc, 0xcf, 1));
	dump("hid_siri_up", F(uint8_t*, IndigoHIDMessageForHIDArbitrary, int, uint32_t, uint32_t, int)(0x33, 0xc, 0xcf, 2));
	dump("scroll_mouse", F(uint8_t*, IndigoHIDMessageForScrollEvent, uint32_t, double, double, double, int)(1, 1.5, -2.5, 0.25, 0x36));
	dump("crown", F(uint8_t*, IndigoHIDMessageForDigitalCrownEvent, double)(3.5));
	dump("dial", F(uint8_t*, IndigoHIDMessageForDigitalDialEvent, double)(-1));
	dump("gesture_0", F(uint8_t*, IndigoHIDMessageForWatchGesture, uint32_t)(0));
	dump("gesture_1", F(uint8_t*, IndigoHIDMessageForWatchGesture, uint32_t)(1));
	dump("mouse_create", F(uint8_t*, IndigoHIDMessageToCreateMouseService, void)());
	dump("mouse_remove", F(uint8_t*, IndigoHIDMessageToRemoveMouseService, void)());
	dump("pointer_create", F(uint8_t*, IndigoHIDMessageToCreatePointerService, void)());
	dump("pointer_remove", F(uint8_t*, IndigoHIDMessageToRemovePointerService, void)());
	{
		CGPoint p = CGPointMake(0.3, 0.4);
		dump("trackpad_move", F(uint8_t*, IndigoHIDMessageForTrackpadMoveEvent, CGPoint, int)(p, 0x35));
	}
	// the touchscreen: each case 20 ms after the last (SimulatorKit drops moves within 16 ms)
	touch("touch_down", 0.25, 0.75, NULL, 1, 0);
	touch("touch_drag", 0.3, 0.7, NULL, 6, 0);
	touch("touch_up", 0.3, 0.7, NULL, 2, 0);
	for (int e = 1; e <= 5; e++) {
		char n[32]; snprintf(n, sizeof n, "touch_down_edge%d", e);
		touch(n, 0.5, 0.99, NULL, 1, e);
		snprintf(n, sizeof n, "touch_up_edge%d", e);
		touch(n, 0.5, 0.5, NULL, 2, e);
	}
	{
		double a[2] = { 0.6, 0.4 }, b[2] = { 0.65, 0.35 };
		touch("touch2_down", 0.4, 0.6, a, 1, 0);
		touch("touch2_drag", 0.35, 0.65, b, 6, 0);
		touch("touch2_drag_lift2", 0.35, 0.65, NULL, 6, 0);
		touch("touch2_up", 0.35, 0.65, NULL, 2, 0);
		touch("touch2b_down", 0.4, 0.6, a, 1, 0);
		touch("touch2b_up", 0.4, 0.6, a, 2, 0);
	}
	{   // a move 1 ms after a message is dropped
		CGPoint p = CGPointMake(0.5, 0.5);
		F(uint8_t*, IndigoHIDMessageForMouseNSEvent, CGPoint*, CGPoint*, int, NSEventType, CGSize, int)(&p, NULL, 0x32, 1, CGSizeMake(1, 1), 0);
		usleep(1000);
		dump("touch_fast_drag", F(uint8_t*, IndigoHIDMessageForMouseNSEvent, CGPoint*, CGPoint*, int, NSEventType, CGSize, int)(&p, NULL, 0x32,
			6, CGSizeMake(1, 1), 0));
		usleep(20000);
		touch("touch_fast_up", 0.5, 0.5, NULL, 2, 0);
		touch("touch_moved", 0.5, 0.5, NULL, 5, 0);
	}
	{   // the game controller: every value distinct (up down left right A B X Y L1 R1 L2 R2 LX LY RX RY)
		GCController* c = [GCController controllerWithExtendedGamepad];
		GCExtendedGamepad* g = c.extendedGamepad;
		float v[16] = { 1, 0, 0.5f, 0, 1, 0, 1, 0.25f, 0, 1, 0.75f, 0.5f, -0.5f, 0.25f, 1, -1 };
		[g.dpad.up setValue:v[0]]; [g.dpad.down setValue:v[1]]; [g.dpad.left setValue:v[2]]; [g.dpad.right setValue:v[3]];
		[g.buttonA setValue:v[4]]; [g.buttonB setValue:v[5]]; [g.buttonX setValue:v[6]]; [g.buttonY setValue:v[7]];
		[g.leftShoulder setValue:v[8]]; [g.rightShoulder setValue:v[9]]; [g.leftTrigger setValue:v[10]]; [g.rightTrigger setValue:v[11]];
		[g.leftThumbstick setValueForXAxis:v[12] yAxis:v[13]]; [g.rightThumbstick setValueForXAxis:v[14] yAxis:v[15]];
		dump("gamepad", F(uint8_t*, IndigoHIDMessageForGameControllerEvent, GCExtendedGamepad*)(g));
	}
	{   // the pointer from the host's events: a relative move with a button child, a scroll with phase and momentum
		uint64_t t = mach_absolute_time();
		IOHIDEventRef e = IOHIDEventCreateRelativePointerEvent(NULL, t, 3, -4, 0, 1, 0, 0);
		IOHIDEventAppendEvent(e, IOHIDEventCreateButtonEvent(NULL, t, 0xff00, 1, 1, 0), 0);
		IOHIDEventAppendEvent(e, IOHIDEventCreateRelativePointerEvent(NULL, t, 3, -4, 0, 1, 0, 0), 0);
		dump("pointer_event", F(uint8_t*, IndigoHIDMessageForPointerEventFromHIDEventRef, IOHIDEventRef, int)(e, 0x36));
		IOHIDEventRef s = IOHIDEventCreateScrollEvent(NULL, t, 0.5, -6, 0, 0);
		IOHIDEventSetPhase(s, 2);
		IOHIDEventSetScrollMomentum(s, 0);
		dump("scroll_event", F(uint8_t*, IndigoHIDMessageForScrollEventFromHIDEventRef, IOHIDEventRef, int)(s, 0x36));
	}
	printf("keyboard_type %d\n", F(int, IndigoHIDGetKeyboardType, void)());
	return 0;
} }
