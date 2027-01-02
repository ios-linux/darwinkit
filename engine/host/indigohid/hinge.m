// x86Sim: the iPhone Duo's hinge, the one input Apple's SimulatorHID has no service for. Loaded by backboardd instead
// of Apple's SimulatorHID only on a device with two integrated displays (mksimdevice: SIMULATOR_HID_SYSTEM_MANAGER =
// this bundle, X86SIM_APPLE_SIMHID = Apple's): its principal class creates Apple's SimHIDSystem with backboardd's
// event system (every other input stays Apple's) and adds two virtual services beside it:
//   - the hinge sensor (vendor page 0xff0c, usage 0x21): hinge-angle events as a device's SPU reports them, which
//     CoreMotion reads when locationd's relay is not running;
//   - CLAVPMonitor's service {0xff61, 0x5b}: vendor events whose data is an IOCFSerialize'd {source, type, value}
//     ("hinge-slider-control" / "range" / degrees, "orientation-picker-control" / "enum" / name) and a button event
//     with the standby state, which locationd's CMDeviceStateRelayManager turns into the device state SpringBoard's
//     pose uses (as Simulator's hinge controls feed it).
// No Mac runs a Duo runtime, so there is no Apple host to compare with; the values are the ones the relay and
// CoreMotion read (docs/protocols/SIMHID.md, memory of the Duo work). host/indigohid sends the reports with darwin
// notifications (state + post): com.x86sim.hinge.report = angle * 100 | phase << 16 | (velocity * 100 as int32) << 24,
// com.x86sim.hinge.pose = the device orientation 1..6 (the relay's orientation and standby inputs).
#import <Foundation/Foundation.h>
#include <IOKit/IOKitLib.h>
#include <IOKit/IOCFSerialize.h>
#include <dlfcn.h>
#include <notify.h>
#include <mach/mach_time.h>

typedef struct __IOHIDEvent* IOHIDEventRef;
typedef struct __IOHIDService* IOHIDServiceRef;
typedef struct __IOHIDEventSystem* IOHIDEventSystemRef_;
typedef double IOHIDFloat;
extern IOHIDEventRef IOHIDEventCreateVendorDefinedEvent(CFAllocatorRef, uint64_t, uint32_t, uint32_t, uint32_t, const uint8_t*, CFIndex, IOOptionBits);
extern IOHIDEventRef IOHIDEventCreateButtonEvent(CFAllocatorRef, uint64_t, uint32_t, uint32_t, uint32_t, IOOptionBits);
extern IOHIDEventRef IOHIDEventCreateHingeAngleEvent(CFAllocatorRef, uint64_t, IOOptionBits, IOHIDFloat, IOHIDFloat, IOHIDFloat);
extern void IOHIDEventSetIntegerValue(IOHIDEventRef, uint32_t, CFIndex);
extern void IOHIDEventSetPhase(IOHIDEventRef, uint16_t);
extern void IOHIDEventAppendEvent(IOHIDEventRef, IOHIDEventRef, IOOptionBits);
extern IOHIDServiceRef _IOHIDServiceCreateVirtual(CFAllocatorRef, uint64_t, const void* callbacks, void* target, void* refcon);
extern void _IOHIDEventSystemAddService(IOHIDEventSystemRef_, IOHIDServiceRef);
extern void _IOHIDServiceDispatchEvent(IOHIDServiceRef, IOHIDEventRef);
#define kFieldHingeState ((42 << 16) | 3)   // kIOHIDEventFieldHingeAngleState (hinge type 42)

// the virtual service callbacks: a property table, nothing else (events are dispatched directly)
typedef struct { const char* name; uint64_t reg; CFDictionaryRef props; IOHIDServiceRef service; } VService;
typedef struct {
	int version;
	Boolean (*open)(void*, void*, IOOptionBits);
	void (*close)(void*, void*, IOOptionBits);
	CFTypeRef (*copyProperty)(void*, void*, CFStringRef);
	Boolean (*setProperty)(void*, void*, CFStringRef, CFTypeRef);
	void (*setEventCallback)(void*, void*, void*, void*, void*);
	void (*scheduleWithDispatchQueue)(void*, void*, dispatch_queue_t);
	void (*unscheduleFromDispatchQueue)(void*, void*, dispatch_queue_t);
	IOHIDEventRef (*copyEvent)(void*, void*, uint32_t, IOHIDEventRef, IOOptionBits);
	IOReturn (*setOutputEvent)(void*, void*, IOHIDEventRef);
	IOHIDEventRef (*copyMatchingEvent)(void*, void*, CFDictionaryRef);
} VirtualCallbacks;
static Boolean v_open(void* t, void* r, IOOptionBits o) { return true; }
static void v_close(void* t, void* r, IOOptionBits o) {}
static CFTypeRef v_copyProperty(void* t, void* r, CFStringRef key) {
	CFTypeRef v = t ? CFDictionaryGetValue(((VService*)t)->props, key) : NULL;
	return v ? CFRetain(v) : NULL;
}
static Boolean v_setProperty(void* t, void* r, CFStringRef key, CFTypeRef value) { return false; }
static void v_setEventCallback(void* t, void* r, void* cb, void* a, void* b) {}
static void v_schedule(void* t, void* r, dispatch_queue_t q) {}
static void v_unschedule(void* t, void* r, dispatch_queue_t q) {}
static IOHIDEventRef v_copyEvent(void* t, void* r, uint32_t type, IOHIDEventRef m, IOOptionBits o) { return NULL; }
static IOReturn v_setOutputEvent(void* t, void* r, IOHIDEventRef e) { return 0; }
static IOHIDEventRef v_copyMatchingEvent(void* t, void* r, CFDictionaryRef m) { return NULL; }
static const VirtualCallbacks callbacks = { 2, v_open, v_close, v_copyProperty, v_setProperty, v_setEventCallback,
	v_schedule, v_unschedule, v_copyEvent, v_setOutputEvent, v_copyMatchingEvent };

static CFDictionaryRef make_props(NSString* product, int page, int usage) {
	return (CFDictionaryRef)[@{ @"Product": product, @"PrimaryUsagePage": @(page), @"PrimaryUsage": @(usage),
		@"DeviceUsagePairs": @[ @{ @"DeviceUsagePage": @(page), @"DeviceUsage": @(usage) } ], @"Built-In": @YES } retain];
}
static void add_service(IOHIDEventSystemRef_ sys, VService* s) {
	s->service = _IOHIDServiceCreateVirtual(kCFAllocatorDefault, s->reg, &callbacks, s, NULL);
	if (s->service) _IOHIDEventSystemAddService(sys, s->service);
}
static void dispatch_to(VService* s, IOHIDEventRef e) {
	if (s->service && e) _IOHIDServiceDispatchEvent(s->service, e);
	if (e) CFRelease(e);
}

static VService hinge_svc = { "hinge", 0x7863000000000005ull }, avp_svc = { "avp", 0x7863000000000009ull };

// a hinge report: the angle, its velocity and phase (IOHIDEventPhase), and CLAngleNotifier's fold progress: a vendor
// child {0xff0c, 0x80} of 21 bytes (u64 gesture-began and message-sent continuous times, float progress, u8 flags)
static uint64_t hinge_gesture_began;
static void hinge_report(double deg, double vel, uint16_t phase) {
	IOHIDEventRef e = IOHIDEventCreateHingeAngleEvent(kCFAllocatorDefault, mach_absolute_time(), 0, deg, deg, vel);
	if (!e) return;
	IOHIDEventSetIntegerValue(e, kFieldHingeState, deg <= 5 ? 1 : 2);
	IOHIDEventSetPhase(e, phase);
	uint64_t now_ct = mach_continuous_time();
	if (phase == 1 /* Began */ || hinge_gesture_began == 0) hinge_gesture_began = now_ct;
	struct __attribute__((packed)) { uint64_t began, sent; float progress; uint8_t flags; } d = {
		hinge_gesture_began, now_ct, (float)(deg / 180.0), 0 };
	if (phase == 4 /* Ended */ || phase == 8 /* Cancelled */) hinge_gesture_began = 0;
	IOHIDEventRef c = IOHIDEventCreateVendorDefinedEvent(kCFAllocatorDefault, mach_absolute_time(), 0xff0c, 0x80, 0,
		(const uint8_t*)&d, sizeof(d), 0);
	if (c) { IOHIDEventAppendEvent(e, c, 0); CFRelease(c); }
	dispatch_to(&hinge_svc, e);
}
static void avp_send(NSDictionary* d) {
	CFDataRef data = IOCFSerialize((CFTypeRef)d, 0);
	if (!data) return;
	dispatch_to(&avp_svc, IOHIDEventCreateVendorDefinedEvent(kCFAllocatorDefault, mach_absolute_time(), 0xff61, 0x5b, 0,
		CFDataGetBytePtr(data), CFDataGetLength(data), 0));
	CFRelease(data);
}
static void avp_pose(int orientation) {
	IOHIDEventRef b = IOHIDEventCreateButtonEvent(kCFAllocatorDefault, mach_absolute_time(), 0, 0, 0, 0);
	if (b) { IOHIDEventSetIntegerValue(b, (3 << 16) | 2, 0); dispatch_to(&avp_svc, b); }
	NSString* n = orientation == 2 ? @"portrait-upside-down" : orientation == 3 ? @"landscape-left" : orientation == 4 ? @"landscape-right"
		: orientation == 5 ? @"faceup" : orientation == 6 ? @"facedown" : @"portrait";
	avp_send(@{ @"source": @"orientation-picker-control", @"type": @"enum", @"value": n });
}

@protocol SimulatorClientHIDSystemManager <NSObject>
- (instancetype)initUsingHIDService:(IOHIDEventSystemRef_)system error:(NSError**)error;
@end

@interface X86SimHingeHIDSystem : NSObject <SimulatorClientHIDSystemManager>
@end

@implementation X86SimHingeHIDSystem {
	id apple;
}
- (instancetype)initUsingHIDService:(IOHIDEventSystemRef_)system error:(NSError**)error {
	if (!(self = [super init])) return nil;
	const char* p = getenv("X86SIM_APPLE_SIMHID");
	NSBundle* b = p ? [NSBundle bundleWithPath:@(p)] : nil;
	Class c = [b principalClass];
	NSError* appleErr = nil;
	apple = c ? [[c alloc] initUsingHIDService:system error:&appleErr] : nil;
	if (!apple) {
		NSLog(@"x86Sim hinge: Apple's SimulatorHID did not load from %s (%@)", p ? p : "(X86SIM_APPLE_SIMHID unset)", appleErr);
		// Keep error clear since we still provide the hinge + AVP virtual services.
		if (error) *error = nil;
	}
	hinge_svc.props = make_props(@"x86Sim hinge", 0xff0c, 0x21);
	avp_svc.props = make_props(@"x86Sim AVP", 0xff61, 0x5b);
	add_service(system, &hinge_svc);
	add_service(system, &avp_svc);
	dispatch_queue_t q = dispatch_queue_create("com.x86sim.hinge", DISPATCH_QUEUE_SERIAL);
	int tok;
	notify_register_dispatch("com.x86sim.hinge.report", &tok, q, ^(int t) {
		uint64_t st = 0;
		notify_get_state(t, &st);
		const double deg = (st & 0xffff) / 100.0, vel = (int32_t)(st >> 24) / 100.0;
		hinge_report(deg, vel, (uint16_t)((st >> 16) & 0xff));
		avp_send(@{ @"source": @"hinge-slider-control", @"type": @"range", @"value": @((long)lround(deg)) });
	});
	notify_register_dispatch("com.x86sim.hinge.pose", &tok, q, ^(int t) {
		uint64_t st = 0;
		notify_get_state(t, &st);
		avp_pose((int)st);
	});
	NSLog(@"x86Sim hinge: Apple's SimulatorHID %@, hinge and relay services added", apple ? @"loaded" : @"MISSING");
	return self;
}
@end
