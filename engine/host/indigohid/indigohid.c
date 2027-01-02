// x86Sim: the host side of Apple's SimulatorHID. A phone's input runs through Apple's own SimulatorHID.framework, taken
// from the user's Xcode.xip (core applesim.rs, loaded by backboardd from SIMULATOR_HID_SYSTEM_MANAGER). On a Mac the
// host's SimulatorKit (Simulator / DeviceHub) holds the device's IndigoHIDRegistrationPort, SimulatorHID registers its
// receive port there at backboardd's start, and the host sends it "Indigo" Mach messages. This launchd job
// (com.x86sim.indigohid, MachServices IndigoHIDRegistrationPort, started by SimulatorHID's registration) is that host:
// it takes x86Sim's input lines from simhid.sock (the launcher, x86sim serve's page, the MCP tools, simtouch.py,
// simview.py) and sends the messages Xcode's SimulatorKit builds for them (indigo.h, byte for byte, tests/indigo).
// What Apple's simulator does outside SimulatorHID (Shake, biometrics, StandBy, the hardware keyboard's connection,
// the device orientation) this job does as the Mac's side does it. docs/protocols/SIMHID.md has the protocol.
//
// Built here for each platform (build/mac-build-arm64-shims.sh indigohid). Log: <data>/var/log/x86sim-indigohid.log.
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <strings.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <unistd.h>
#include <dlfcn.h>
#include <time.h>
#include <math.h>
#include <notify.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <CoreFoundation/CoreFoundation.h>
#include "indigo.h"

extern mach_port_t bootstrap_port;
extern kern_return_t bootstrap_check_in(mach_port_t, const char*, mach_port_t*);
// marked unavailable in the tvOS / watchOS SDKs' headers; libSystem has them (Apple's SimulatorHID calls mach_msg)
extern mach_msg_return_t ih_mach_msg(mach_msg_header_t*, mach_msg_option_t, mach_msg_size_t, mach_msg_size_t, mach_port_name_t,
	mach_msg_timeout_t, mach_port_name_t) __asm__("_mach_msg");
extern void ih_mach_msg_destroy(mach_msg_header_t*) __asm__("_mach_msg_destroy");
#define mach_msg ih_mach_msg
#define mach_msg_destroy ih_mach_msg_destroy

static FILE* logf_;
static void slog(const char* fmt, ...) {
	if (!logf_) return;
	struct timespec ts; clock_gettime(CLOCK_REALTIME, &ts);
	struct tm tm; localtime_r(&ts.tv_sec, &tm);
	fprintf(logf_, "%02d:%02d:%02d.%03ld ", tm.tm_hour, tm.tm_min, tm.tm_sec, ts.tv_nsec / 1000000);
	va_list ap; va_start(ap, fmt); vfprintf(logf_, fmt, ap); va_end(ap);
	fputc('\n', logf_); fflush(logf_);
}

enum { P_IOS, P_TV, P_WATCH, P_XR };
static int platform;
static int is_ipad;
static const char* data_dir;   // SIMULATOR_SHARED_RESOURCES_DIRECTORY

static uint64_t now_ns(void) {
	static mach_timebase_info_data_t tb;
	if (!tb.denom) mach_timebase_info(&tb);
	return (uint64_t)((double)mach_absolute_time() * tb.numer / tb.denom);
}

// ---- SimulatorHID's port

// cmd_mu: one command at a time from every client (and the wheel's thread), as simhid's handle_line was
static pthread_mutex_t cmd_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t port_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t port_cv = PTHREAD_COND_INITIALIZER;
static mach_port_t hid_port = MACH_PORT_NULL;
// x86Sim: touches wait for a new SimulatorHID to know its touchscreens. SimulatorHID files a digitizer (target 0x32,
// a display's 0x40000000 | id) only once backboardd's display is up, ~2 s after it registers here (more under load),
// and an event for a target it does not know yet is an uncaught NSInternalInconsistencyException ("Encountered HID
// event with unexpected target 50 not in known targets"): backboardd aborts. Touch clients still sending while
// backboardd restarted (a crash, the OOM killer) aborted every new backboardd that way, until launchd gave up and the
// phone was left with no input. So a touch is dropped while no SimulatorHID is registered and for touch_settle_ms
// after a registration (SIMHID_TOUCH_SETTLE_MS, default 5000); keys and buttons go through (their targets are there).
static unsigned reg_gen;            // registrations so far (port_mu)
static uint64_t touch_ok_ns;        // touches go out from then on (port_mu)
static uint64_t touch_settle_ns = 5000000000ull;

// SimDeviceLegacyHIDClient's send: COPY_SEND to SimulatorHID's port, no reply port, id 0, msgh_size from the payloads.
// A backboardd restarting registers again; until then a message waits up to 10 s for the new port.
static int send_to(mach_port_t p, uint8_t* m);
static int send_msg(uint8_t* m) {
	if (!m) return -1;
	mach_port_t p = MACH_PORT_NULL;
	pthread_mutex_lock(&port_mu);
	for (int attempt = 0; attempt < 2; attempt++) {
		if (hid_port == MACH_PORT_NULL) {
			struct timespec ts = { 10, 0 };
			pthread_cond_timedwait_relative_np(&port_cv, &port_mu, &ts);
		}
		if (hid_port == MACH_PORT_NULL) break;
		// Retain a send-right reference under port_mu so reg_thread replacing hid_port cannot deallocate or recycle `p`
		// while send_to() is in flight (released below after send_to returns; create_digitizers calls send_to directly).
		if (mach_port_mod_refs(mach_task_self(), hid_port, MACH_PORT_RIGHT_SEND, 1) == KERN_SUCCESS) {
			p = hid_port;
			break;
		}
		// Receive right died (e.g. backboardd crashed) turning hid_port into a DEAD_NAME: clear it and wait for re-registration.
		mach_port_deallocate(mach_task_self(), hid_port);
		hid_port = MACH_PORT_NULL;
	}
	pthread_mutex_unlock(&port_mu);
	if (p == MACH_PORT_NULL) { free(m); slog("no SimulatorHID registered: message dropped"); return -1; }
	int rc = send_to(p, m);
	mach_port_deallocate(mach_task_self(), p);
	return rc;
}

// one message to SimulatorHID's port `p`
static int send_to(mach_port_t p, uint8_t* m) {
	if (!m) return -1;
	mach_msg_header_t* h = (mach_msg_header_t*)m;
	h->msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
	h->msgh_size = ind_size(m);
	h->msgh_remote_port = p;
	h->msgh_local_port = MACH_PORT_NULL;
	h->msgh_voucher_port = 0;
	h->msgh_id = 0;
	kern_return_t kr = mach_msg(h, MACH_SEND_MSG | MACH_SEND_TIMEOUT, h->msgh_size, 0, MACH_PORT_NULL, 2000, MACH_PORT_NULL);
	free(m);
	if (kr) {
		slog("send to SimulatorHID: 0x%x", kr);
		if (kr == MACH_SEND_INVALID_DEST) {   // backboardd went away: wait for its next registration
			pthread_mutex_lock(&port_mu);
			if (hid_port == p) { mach_port_deallocate(mach_task_self(), p); hid_port = MACH_PORT_NULL; }
			pthread_mutex_unlock(&port_mu);
		}
		return -1;
	}
	return 0;
}

// ---- displays: the touchscreens the host creates once SimulatorHID registers

// The main display's touchscreen is Apple's built-in digitizer: SimulatorHID's service op 1 with the display's UID
// (host/simfb's SFBDisplayGetDisplayUID) and its screen ID | 0x40000000, built in, which SimulatorHID also files as
// target 0x32 (IndigoHIDMessageForMouseNSEvent's). Another integrated display (an iPhone Duo's inner LCD-1,
// $SIMULATOR_CAPABILITIES) gets its own, not built in, whose touches name its target.
struct screen { unsigned id; uint32_t target; char uid[64]; int builtin; struct ind_touch_state st; int touching, touching2, edge; };
static struct screen screens[4];
static int nscreens;
static struct screen* screen_by_id(unsigned id) {
	for (int i = 0; i < nscreens; i++) if (screens[i].id == id) return &screens[i];
	return NULL;
}

static void read_display_caps(void) {
	nscreens = 1;
	screens[0] = (struct screen){ .id = 1, .target = IND_TGT_TOUCH, .builtin = 1 };
	// iOS 26.x backboardd rejects built-in digitizer events with non-nil displayUUID unless displayUID is "PurpleMain".
	const char* rv = getenv("SIMULATOR_RUNTIME_VERSION");
	int major = rv ? atoi(rv) : 0;
	snprintf(screens[0].uid, sizeof screens[0].uid,
		(major > 0 && major < 27) ? "PurpleMain" : "x86Sim-main-display");
	const char* cp = getenv("SIMULATOR_CAPABILITIES");
	CFDictionaryRef caps = NULL;
	if (cp) {
		CFURLRef u = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8*)cp, strlen(cp), false);
		CFReadStreamRef s = u ? CFReadStreamCreateWithFile(NULL, u) : NULL;
		if (s && CFReadStreamOpen(s)) {
			CFPropertyListRef pl = CFPropertyListCreateWithStream(NULL, s, 0, kCFPropertyListImmutable, NULL, NULL);
			if (pl && CFGetTypeID(pl) == CFDictionaryGetTypeID()) caps = pl; else if (pl) CFRelease(pl);
			CFReadStreamClose(s);
		}
		if (s) CFRelease(s);
		if (u) CFRelease(u);
	}
	if (!caps) return;
	CFTypeRef inner = CFDictionaryGetValue(caps, CFSTR("capabilities"));
	CFDictionaryRef d = inner && CFGetTypeID(inner) == CFDictionaryGetTypeID() ? inner : caps;
	CFTypeRef disps = CFDictionaryGetValue(d, CFSTR("displays"));
	if (disps && CFGetTypeID(disps) == CFArrayGetTypeID()) {
		int n = 0;
		for (CFIndex i = 0; i < CFArrayGetCount(disps); i++) {
			CFTypeRef e = CFArrayGetValueAtIndex(disps, i);
			if (!e || CFGetTypeID(e) != CFDictionaryGetTypeID()) continue;
			CFTypeRef t = CFDictionaryGetValue(e, CFSTR("displayType")), sid = CFDictionaryGetValue(e, CFSTR("screenID"));
			if (!t || CFGetTypeID(t) != CFStringGetTypeID() || CFStringCompare(t, CFSTR("integrated"), 0) != kCFCompareEqualTo) continue;
			if (n++ == 0 || !sid || CFGetTypeID(sid) != CFNumberGetTypeID() || nscreens >= 4) continue;
			int id = 0;
			CFNumberGetValue(sid, kCFNumberIntType, &id);
			struct screen* s = &screens[nscreens++];
			*s = (struct screen){ .id = (unsigned)id, .target = 0x40000000u | (unsigned)id, .builtin = 0 };
			snprintf(s->uid, sizeof s->uid, "x86Sim-display-%d", id);
		}
	}
	CFRelease(caps);
}

// Which createDigitizer message this SimulatorHID takes: Xcode 27's has ...withDisplayUID:isBuiltIn: (the built-in byte
// at 0x44, the UID after it), Xcode 26's only ...withDisplayUID: (the UID at 0x44). Read once, at start, from the
// framework backboardd runs (X86SIM_APPLE_SIMHID under the hinge bundle, else SIMULATOR_HID_SYSTEM_MANAGER);
// unreadable: 27's.
static int simhid_legacy = 0;
static int simhid_legacy_digitizer(void) {
	int legacy = 0;
	const char* fw = getenv("X86SIM_APPLE_SIMHID");
	if (!fw || !*fw) fw = getenv("SIMULATOR_HID_SYSTEM_MANAGER");
	if (!fw || !*fw) return legacy;
	char dir[1024];
	size_t fl = strlen(fw);
	if (fl >= sizeof dir) { slog("SimulatorHID path too long (digitizers as Xcode 27's)"); return legacy; }
	memcpy(dir, fw, fl + 1);
	while (fl > 1 && dir[fl - 1] == '/') dir[--fl] = 0;
	char path[1100];
	if (fl > 10 && !strcmp(dir + fl - 10, ".framework")) snprintf(path, sizeof path, "%s/SimulatorHID", dir);
	else snprintf(path, sizeof path, "%s", dir);
	int fd = open(path, O_RDONLY);
	if (fd < 0) { slog("SimulatorHID %s: errno %d (digitizers as Xcode 27's)", path, errno); return legacy; }
	off_t size = lseek(fd, 0, SEEK_END);
	if (size <= 0 || size >= (64 << 20)) {
		slog("SimulatorHID %s: size %lld not read (digitizers as Xcode 27's)", path, (long long)size);
		close(fd);
		return legacy;
	}
	char* buf = malloc((size_t)size);
	size_t got = 0;
	while (buf && got < (size_t)size) {
		ssize_t n = pread(fd, buf + got, (size_t)size - got, (off_t)got);
		if (n < 0 && errno == EINTR) continue;
		if (n <= 0) break;
		got += (size_t)n;
	}
	close(fd);
	if (!buf || got != (size_t)size) {
		slog("SimulatorHID %s: read %zu of %lld bytes (digitizers as Xcode 27's)", path, got, (long long)size);
		free(buf);
		return legacy;
	}
	static const char k27[] = "withDisplayUID:isBuiltIn:", k26[] = "createDigitizerForTargetID:withDisplayUID:";
	int has27 = memmem(buf, got, k27, sizeof k27 - 1) != NULL;
	int has26 = memmem(buf, got, k26, sizeof k26 - 1) != NULL;
	legacy = has26 && !has27;
	slog("SimulatorHID takes %s digitizers", legacy ? "Xcode 26's (UID at 0x44)" : "Xcode 27's (built in at 0x44)");
	free(buf);
	return legacy;
}

// The displays, their touch targets resolved before any thread starts (a restart that takes the parked port creates
// no digitizers, so the targets must not depend on create_digitizers). Xcode 26's SimulatorHID files a digitizer
// only under its own target (no built-in alias 0x32: its 0x32 is a main-screen service of its own, not tied to this
// display), and SimulatorKit 26's IndigoHIDTargetForScreen names a screen 0x40000000 | id: the main display's
// touches go there too.
static void read_displays(void) {
	read_display_caps();
	simhid_legacy = simhid_legacy_digitizer();
	if (simhid_legacy)
		for (int i = 0; i < nscreens; i++) screens[i].target = 0x40000000u | screens[i].id;
}

static void create_digitizers(mach_port_t p) {
	// an Apple TV has no touchscreen: Apple's host creates none there (checked in Xcode 27.2's tvOS simulator; its
	// watchOS and visionOS simulators get the main display's, an iPhone's also a second, external one)
	if (platform == P_TV) return;
	for (int i = 0; i < nscreens; i++) {
		struct screen* s = &screens[i];
		send_to(p, ind_create_digitizer(0x40000000u | s->id, s->builtin, s->uid, simhid_legacy));
		slog("touchscreen of display %u (%s): target 0x%x%s", s->id, s->uid, s->target, s->builtin ? ", built in" : "");
	}
}

// SimulatorHID registers once, when backboardd starts. So that a restart of this job (a crash, an update) does not
// leave the phone without input until backboardd's next start, its port is also parked in a message on this job's
// second Mach service, com.x86sim.indigohid.port: launchd keeps a job's service ports, queued messages and all, while
// the job is not running, and starts the job again for a message there. At start the parked port is taken (the
// newest one) and parked again.
static mach_port_t stash_port = MACH_PORT_NULL;
static void stash_put(mach_port_t p) {
	if (stash_port == MACH_PORT_NULL) return;
	mach_msg_header_t h = { 0 };
	h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_MAKE_SEND, MACH_MSG_TYPE_COPY_SEND);
	h.msgh_size = sizeof h;
	h.msgh_remote_port = stash_port;
	h.msgh_local_port = p;
	h.msgh_id = 0x78636869;
	kern_return_t kr = mach_msg(&h, MACH_SEND_MSG | MACH_SEND_TIMEOUT, sizeof h, 0, MACH_PORT_NULL, 100, MACH_PORT_NULL);
	if (kr) slog("parking the port: 0x%x", kr);
}
// the newest parked port (the older ones dropped), or MACH_PORT_NULL
static mach_port_t stash_take(void) {
	mach_port_t got = MACH_PORT_NULL;
	for (;;) {
		struct { mach_msg_header_t h; mach_msg_trailer_t t; uint8_t pad[64]; } m;
		memset(&m, 0, sizeof m);
		if (mach_msg(&m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof m, stash_port, 0, MACH_PORT_NULL)) break;
		if (m.h.msgh_id != 0x78636869 || m.h.msgh_remote_port == MACH_PORT_NULL) { mach_msg_destroy(&m.h); continue; }
		if (got != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), got);
		got = m.h.msgh_remote_port;
	}
	return got;
}

static void* reg_thread(void* arg) {
	mach_port_t rp = (mach_port_t)(uintptr_t)arg;
	for (;;) {
		struct { mach_msg_header_t h; uint8_t body[256]; mach_msg_trailer_t t; } msg;
		memset(&msg, 0, sizeof msg);
		kern_return_t kr = mach_msg(&msg.h, MACH_RCV_MSG | MACH_RCV_LARGE, 0, sizeof msg, rp, 0, MACH_PORT_NULL);
		if (kr) { slog("registration receive: 0x%x", kr); usleep(100000); continue; }
		if (MACH_MSGH_BITS_LOCAL(msg.h.msgh_bits) == 0 || msg.h.msgh_remote_port == MACH_PORT_NULL) {
			mach_msg_destroy(&msg.h);
			continue;
		}
		mach_port_t np = msg.h.msgh_remote_port;
		slog("SimulatorHID registered (port 0x%x)", np);
		// its digitizers first, on its own port, before any client's message can reach it (touches from before are
		// dropped, see touch_gate; the touch state is reset by the next touch, which sees the new reg_gen). Not under
		// cmd_mu: a client may hold it while it waits for this port.
		create_digitizers(np);
		pthread_mutex_lock(&port_mu);
		if (hid_port != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), hid_port);
		hid_port = np;
		mach_port_t old_stashed = stash_take();
		if (old_stashed != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), old_stashed);
		stash_put(hid_port);
		reg_gen++;
		touch_ok_ns = now_ns() + touch_settle_ns;
		pthread_cond_broadcast(&port_cv);
		pthread_mutex_unlock(&port_mu);
	}
	return NULL;
}

// ---- files the launcher and the CLI read, the last input's time

static void write_shared_file(const char* name, const char* text) {
	if (!data_dir) return;
	char p[1100], t[1110];
	snprintf(p, sizeof p, "%s/%s", data_dir, name);
	snprintf(t, sizeof t, "%s.tmp", p);
	FILE* f = fopen(t, "w");
	if (!f) return;
	fprintf(f, "%s\n", text);
	fclose(f);
	rename(t, p);
}

// RAM 2: the time of the last user input for x86sim-ctl jetsam (an app being used is never reclaimed):
// <data>/tmp/x86sim-input, touched at a touch, key or button (at most once a second)
static void note_input(void) {
	static uint64_t last;
	uint64_t t = now_ns();
	if (last && t - last < 1000000000ull) return;
	last = t;
	char p[1100];
	snprintf(p, sizeof p, "%s/tmp/x86sim-input", data_dir ? data_dir : "/tmp");
	int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
	if (fd >= 0) { (void)!write(fd, "1\n", 2); close(fd); }
}

// lets the lock go for a pause between the messages of one command (other clients go on meanwhile)
static void pause_ms(int ms) {
	pthread_mutex_unlock(&cmd_mu);
	usleep((useconds_t)ms * 1000);
	pthread_mutex_lock(&cmd_mu);
}

// ---- touches: IndigoHIDMessageForMouseNSEvent, as Simulator's digitizer view sends a mouse's down / drag / up (a
// second point: Option-drag's pinch). A display's touches in its pixels normalized (0..1, origin top left).


// May a touch go out now (see touch_ok_ns)? A new registration also resets every screen's touch state: the new
// SimulatorHID knows no touch. Called under cmd_mu.
static int touch_gate(void) {
	static unsigned seen_gen;
	static uint64_t last_note;
	pthread_mutex_lock(&port_mu);
	unsigned gen = reg_gen;
	uint64_t ok = touch_ok_ns;
	int up = hid_port != MACH_PORT_NULL;
	pthread_mutex_unlock(&port_mu);
	if (gen != seen_gen) {
		for (int i = 0; i < nscreens; i++) { memset(&screens[i].st, 0, sizeof screens[i].st); screens[i].touching = screens[i].touching2 = 0; }
		seen_gen = gen;
	}
	uint64_t t = now_ns();
	if (up && t >= ok) return 1;
	if (t - last_note > 2000000000ull) {
		last_note = t;
		slog(up ? "touch dropped: SimulatorHID registered %.1f s ago, its touchscreens may not be there yet" : "touch dropped: no SimulatorHID registered",
			up ? (double)(t + touch_settle_ns - ok) / 1e9 : 0.0);
	}
	return 0;
}

static void send_touch(struct screen* s, const char* phase, double x, double y, int edge) {
	unsigned type = !strcmp(phase, "down") ? IND_NS_LDOWN : !strcmp(phase, "up") ? IND_NS_LUP : !strcmp(phase, "move") ? IND_NS_LDRAGGED : 0;
	if (!type || !touch_gate()) return;
	if (type == IND_NS_LDRAGGED && !s->touching) return;
	if (type == IND_NS_LDOWN && (s->touching || s->touching2)) {
		double p[2] = { x, y };
		send_msg(ind_touch(&s->st, p, NULL, s->target, IND_NS_LUP, 1, 1, 0, now_ns()));
		s->touching2 = 0;
	}
	if (type == IND_NS_LUP && !s->touching) return;
	s->touching = type != IND_NS_LUP;
	// the edge a touch began on stays on all its messages (Simulator's TouchEvent.edge is the touch's)
	if (type == IND_NS_LDOWN) s->edge = edge;
	double p[2] = { x, y };
	uint8_t* m = ind_touch(&s->st, p, NULL, s->target, type, 1, 1, (unsigned)s->edge, now_ns());
	if (m) send_msg(m);   // NULL: a move within 16 ms of the last message, dropped as SimulatorKit drops it
}

static void send_touch2(struct screen* s, const char* phase, double x1, double y1, double x2, double y2) {
	unsigned type = !strcmp(phase, "down") ? IND_NS_LDOWN : !strcmp(phase, "up") ? IND_NS_LUP : !strcmp(phase, "move") ? IND_NS_LDRAGGED : 0;
	if (!type || !touch_gate()) return;
	if (type == IND_NS_LDRAGGED && !s->touching2) return;
	if (type == IND_NS_LUP && !s->touching2) return;
	if (type == IND_NS_LDOWN && (s->touching || s->touching2)) {
		double p[2] = { x1, y1 };
		send_msg(ind_touch(&s->st, p, NULL, s->target, IND_NS_LUP, 1, 1, 0, now_ns()));
	}
	s->touching2 = type != IND_NS_LUP;
	s->touching = 0;
	double p[2] = { x1, y1 }, q[2] = { x2, y2 };
	uint8_t* m = ind_touch(&s->st, p, q, s->target, type, 1, 1, 0, now_ns());
	if (m) send_msg(m);
}

// ---- keys

static const uint32_t kKeyboardType = 3;   // IndigoHIDGetKeyboardType() on the reference Mac (tests/indigo/goldens.txt)

// ---- buttons: IndigoHIDMessageForButton with SimulatorKit's button codes where SimulatorHID has one (its table, read
// from SimulatorHID's __IOHIDEventFromIndigoHIDData), else IndigoHIDMessageForHIDArbitrary(buttons, page, usage)
struct button { const char* name; int code[4]; uint32_t usage[4]; };   // per P_IOS, P_TV, P_WATCH, P_XR; code -1: arbitrary
static const struct button buttons[] = {
	{ "home", { 0, 0, 0, 0 }, { 0 } },                                     // 0x0c/0x40
	{ "lock", { 1, 1, 1, 1 }, { 0 } },                                     // 0x0c/0x30
	{ "power", { 1, 1, 1, 1 }, { 0 } },
	{ "side", { 1, 1, 3000, 1 }, { 0 } },                                  // Watch: 0x0c/0x95
	{ "volup", { 0x195, 0x195, 0x195, 0x195 }, { 0 } },                    // 0x0c/0xe9
	{ "voldown", { 0x196, 0x196, 0x196, 0x196 }, { 0 } },                  // 0x0c/0xea
	{ "siri", { 0x3f2, 0x193, 0x3f2, 0x3f2 }, { 0 } },                     // 0x0c/0xcf; the Siri Remote's 0x0c/0x04
	{ "action", { 3002, -2, -1, 3002 }, { 0, 0, 0xff010200, 0 } },         // 0x0b/0x2d; Watch Ultra Apple vendor
	{ "wallet", { 500, -2, 500, 500 }, { 0 } },                            // 0x0c/0x1ba
	{ "playpause", { 0x194, 0x194, 0x194, 0x194 }, { 0 } },                // 0x0c/0xcd
	{ "tv", { 0x192, 0x192, 0x192, 0x192 }, { 0 } },                       // 0x0c/0x60
	{ "select", { 0x190, 0x190, 0x190, 0x190 }, { 0 } },                   // 0x0c/0x80
	{ "mute", { -1, -1, -1, -1 }, { 0xc00e2, 0xc00e2, 0xc00e2, 0xc00e2 } },
	{ "back", { 2001, 2001, 2001, 2001 }, { 0 } },                         // 0x0c/0x224
	{ "menu", { -1, 0x191, -1, -1 }, { 0xc0046, 0, 0xc0046, 0xc0046 } },   // the Siri Remote's Menu: 0x01/0x86
};

// the buttons' target: the device's buttons (0x33), on an Apple TV the first Siri Remote's buttons (21; Apple's tvOS
// SimulatorHID files each of its four remotes' buttons as 21, 24, 27 and 30, and has no 0x33)
static uint32_t buttons_target(void) { return platform == P_TV ? 21 : IND_TGT_BUTTONS; }

static int press_button(const char* name, int down) {
	for (size_t i = 0; i < sizeof buttons / sizeof buttons[0]; i++) {
		if (strcmp(name, buttons[i].name)) continue;
		int code = buttons[i].code[platform];
		if (code == -2) return 0;
		uint32_t op = down ? IND_DOWN : IND_UP;
		if (code >= 0) send_msg(ind_button((uint32_t)code, op, buttons_target(), now_ns()));
		else { uint32_t u = buttons[i].usage[platform]; send_msg(ind_hid(buttons_target(), u >> 16, u & 0xffff, op, now_ns())); }
		return 1;
	}
	return 0;
}

// ---- notifications the Mac's side posts into the device (CoreSimulator through CoreSimulatorBridge)

static void notify_state(const char* name, uint64_t state) {
	int tok;
	if (notify_register_check(name, &tok) == NOTIFY_STATUS_OK) {
		notify_set_state(tok, state);
		notify_cancel(tok);
	}
	notify_post(name);
}

// Face ID / Touch ID / Optic ID as SimulatorCoreDevicePlugin: enrollment = the state of
// com.apple.BiometricKit.enrollmentChanged; a face / finger / eyes presented = com.apple.BiometricKit_Sim.<kind>.<match|nomatch>
static void biometric(const char* what, const char* kind) {
	if (!strcmp(what, "enroll") || !strcmp(what, "unenroll")) {
		notify_state("com.apple.BiometricKit.enrollmentChanged", !strcmp(what, "enroll"));
		slog("biometric %s", what);
		return;
	}
	int match = !strcmp(what, "match");
	if (!match && strcmp(what, "nomatch")) { slog("biometric: enroll|unenroll|match|nomatch, not %s", what); return; }
	const char* kinds[2] = { NULL, NULL };
	if (kind && !strcmp(kind, "face")) kinds[0] = "pearl";
	else if (kind && !strcmp(kind, "touch")) kinds[0] = "fingerTouch";
	else if (kind && !strcmp(kind, "optic")) kinds[0] = "oyster";
	else if (platform == P_XR) kinds[0] = "oyster";
	else { kinds[0] = "pearl"; kinds[1] = "fingerTouch"; }
	for (int i = 0; i < 2 && kinds[i]; i++) {
		char n[96];
		snprintf(n, sizeof n, "com.apple.BiometricKit_Sim.%s.%s", kinds[i], match ? "match" : "nomatch");
		notify_post(n);
		slog("biometric: posted %s", n);
	}
}

// Connect Hardware Keyboard, as -[SimDevice setHardwareKeyboardEnabled:keyboardType:error:]: CoreSimulatorBridge's
// GSEventSetHardwareKeyboardAttachedWithCountryCodeAndType, i.e. the state of GSEventHardwareKeyboardAttached (bit 0
// attached, country << 8, type << 16) + a post. Kept in <data>/hwkeyboard for the next boot.
static void hwkb_set(int on) {
	notify_state("GSEventHardwareKeyboardAttached", on ? 1 : 0);
	write_shared_file("hwkeyboard", on ? "connected" : "disconnected");
	slog("hardware keyboard %s", on ? "connected" : "disconnected");
}
static int hwkb_saved(void);
static void* hwkb_later(void* arg) {
	(void)arg;
	for (int i = 0; i < 2; i++) {
		sleep(20);
		if (hwkb_saved() == 0) hwkb_set(0);
	}
	return NULL;
}
static int hwkb_saved(void) {
	char p[1100], t[32] = "";
	if (!data_dir) return -1;
	snprintf(p, sizeof p, "%s/hwkeyboard", data_dir);
	FILE* f = fopen(p, "r");
	if (!f) return -1;
	if (!fgets(t, sizeof t, f)) *t = 0;
	fclose(f);
	return !strncmp(t, "disconnected", 12) ? 0 : !strncmp(t, "connected", 9) ? 1 : -1;
}

// ---- the device orientation, as Xcode's in-device dthidd sets it (BackBoardServices' automation call, with dthidd's
// entitlement com.apple.backboardd.setDeviceOrientation, in this binary's __TEXT,__entitlements). iPhone and iPad.
static int hinge_on;
static double hinge_deg;
static void hinge_pose(void);
static void post_device_state(double deg);
static const char* const orient_names[7] = { "unknown", "portrait", "portraitUpsideDown", "landscapeLeft", "landscapeRight",
	"faceUp", "faceDown" };
static void (*bks_set_orientation)(int);
static int (*bk_get_orientation)(void), (*bk_get_nonflat_orientation)(void);
static int load_bks(void) {
	if (bks_set_orientation) return 1;
	void* h = dlopen("/System/Library/PrivateFrameworks/BackBoardServices.framework/BackBoardServices", RTLD_NOW);
	bks_set_orientation = h ? dlsym(h, "BKSHIDServicesSetDeviceOrientationForAutomation") : NULL;
	bk_get_orientation = h ? dlsym(h, "BKHIDServicesGetCurrentDeviceOrientation") : NULL;
	bk_get_nonflat_orientation = h ? dlsym(h, "BKHIDServicesGetNonFlatDeviceOrientation") : NULL;
	return bks_set_orientation && bk_get_orientation;
}
static void note_orientation(void) {
	int o = bk_get_orientation ? bk_get_orientation() : 0;
	write_shared_file("orientation", orient_names[o >= 0 && o < 7 ? o : 0]);
	slog("orientation now %d (%s)", o, orient_names[o >= 0 && o < 7 ? o : 0]);
}
static void set_orientation(const char* arg, int rotate) {
	if (platform != P_IOS) { slog("no orientation on this device"); return; }
	if (!load_bks()) { slog("orientation: BackBoardServices calls not found"); return; }
	int o = -1;
	if (rotate) {
		static const int left_of[7] = { 3, 3, 4, 2, 1, 3, 3 }, right_of[7] = { 4, 4, 3, 1, 2, 4, 4 };
		int cur = bk_get_nonflat_orientation ? bk_get_nonflat_orientation() : bk_get_orientation();
		if (cur < 0 || cur > 6) cur = 1;
		o = rotate < 0 ? left_of[cur] : right_of[cur];
	} else if (arg && *arg) {
		for (int i = 1; i < 7; i++) if (!strcasecmp(arg, orient_names[i])) o = i;
		if (o < 0 && arg[0] >= '1' && arg[0] <= '6' && !arg[1]) o = arg[0] - '0';
		if (o < 0) { slog("unknown orientation %s", arg); return; }
	}
	if (o > 0) { bks_set_orientation(o); slog("orientation -> %d (%s)", o, orient_names[o]); usleep(50000); }
	note_orientation();
	// a two-screen phone's relay and device state take the orientation too (a half open landscape pose)
	if (o > 0 && hinge_on) { hinge_pose(); post_device_state(hinge_deg); }
}

// ---- the iPhone Duo's hinge (host/indigohid/hinge.m adds its services beside Apple's SimulatorHID): a hinge moving as a
// hand opens it, 100 Hz reports over the move with the velocity, phase Began / Changed / Ended, at least a report per
// degree; while part open the angle is reported again every 100 ms ("hingestream <ms>", 0 off: SpringBoard drops a
// part-open fold state about a second after the last report). <data>/hinge has the angle for the launcher.
static volatile int hinge_moving, hinge_stream_ms = 100;
static unsigned hinge_gen;
static void hinge_report(double deg, double vel, int phase) {
	uint64_t st = (uint64_t)(lround(deg * 100) & 0xffff) | (uint64_t)(phase & 0xff) << 16 | (uint64_t)(uint32_t)(int32_t)lround(vel * 100) << 24;
	notify_state("com.x86sim.hinge.report", st);
}
static void hinge_pose(void) {
	int o = load_bks() ? bk_get_orientation() : 1;
	notify_state("com.x86sim.hinge.pose", (uint64_t)(o >= 1 && o <= 6 ? o : 1));
}
static void hinge_file(double deg) {
	char t[32];
	snprintf(t, sizeof t, "%.1f", deg);
	write_shared_file("hinge", t);
}
// CoreMotion's device state as the simulator build of CMDeviceStateManager also takes it: the distributed notification
// CMDeviceStateEventSendNotification (A orientation, B the hinge angle, C tabletop pose, D stable orientation)
static void post_device_state(double deg) {
	hinge_file(deg);
	CFNotificationCenterRef (*dc)(void) = (CFNotificationCenterRef (*)(void))dlsym(RTLD_DEFAULT, "CFNotificationCenterGetDistributedCenter");
	if (!dc || !dc()) return;
	int o = load_bks() ? bk_get_orientation() : 1;
	if (o < 1 || o > 6) o = 1;
	float b = (float)deg;
	int zero = 0, two = 2;
	CFNumberRef no = CFNumberCreate(NULL, kCFNumberIntType, &o), nb = CFNumberCreate(NULL, kCFNumberFloatType, &b),
		nz = CFNumberCreate(NULL, kCFNumberIntType, &zero), n2 = CFNumberCreate(NULL, kCFNumberIntType, &two);
	const void* k[6] = { CFSTR("CMDeviceStateEventPropertyAKey"), CFSTR("CMDeviceStateEventPropertyA0Key"), CFSTR("CMDeviceStateEventPropertyA1Key"),
		CFSTR("CMDeviceStateEventPropertyBKey"), CFSTR("CMDeviceStateEventPropertyCKey"), CFSTR("CMDeviceStateEventPropertyDKey") };
	const void* v[6] = { no, no, no, nb, nz, n2 };
	CFDictionaryRef info = CFDictionaryCreate(NULL, k, v, 6, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
	CFNotificationCenterPostNotification(dc(), CFSTR("CMDeviceStateEventSendNotification"), NULL, info, true);
	CFRelease(info); CFRelease(no); CFRelease(nb); CFRelease(nz); CFRelease(n2);
}
static void hinge_move(double to, int ms) {
	double from = hinge_deg;
	if (ms < 0) ms = 0;
	int steps = ms > 0 ? (ms + 9) / 10 : 0;
	int per_deg = (int)ceil(fabs(to - from));
	if (ms > 0 && per_deg > steps) steps = per_deg;
	useconds_t step_us = steps > 0 ? (useconds_t)(ms * 1000 / steps) : 0;
	slog("hinge %.1f -> %.1f in %d ms", from, to, ms);
	hinge_pose();
	hinge_moving = 1;
	unsigned my = ++hinge_gen;
	const double vel = ms > 0 ? (to - from) * 1000.0 / ms : 0;
	for (int i = 1; i <= steps; i++) {
		hinge_deg = from + (to - from) * i / steps;
		hinge_report(hinge_deg, vel, i == 1 ? 1 : 2);
		if (i == 1) post_device_state(hinge_deg);
		pthread_mutex_unlock(&cmd_mu);
		usleep(step_us);
		pthread_mutex_lock(&cmd_mu);
		if (my != hinge_gen) return;   // a newer hinge command took over: this move stops where it is
	}
	hinge_moving = 0;
	hinge_deg = to;
	hinge_report(to, 0, 4);
	post_device_state(to);
}
static void* hinge_thread(void* arg) {
	(void)arg;
	for (int n = 0;; n++) {
		int ms = hinge_stream_ms;
		usleep((ms > 0 ? ms : 250) * 1000);
		pthread_mutex_lock(&cmd_mu);
		if (ms > 0 && !hinge_moving && hinge_deg > 0.5 && hinge_deg < 179.5) hinge_report(hinge_deg, 0, 2);
		// the relay has no state until it has all three inputs and locationd starts after this job: the pose and the
		// angle a few times over the first two minutes
		const int t = n * (ms > 0 ? ms : 250);
		if (t / 1000 >= 5 && t / 1000 <= 105 && t % 20000 < (ms > 0 ? ms : 250) && (t / 1000 - 5) % 20 == 0) {
			hinge_pose();
			hinge_report(hinge_deg, 0, 2);
		}
		pthread_mutex_unlock(&cmd_mu);
	}
	return NULL;
}

// ---- the game controller (IndigoHIDMessageForGameControllerEvent): up down left right A B X Y L1 R1 L2 R2 LX LY RX RY
static double pad[16];
static const char* const pad_names[12] = { "up", "down", "left", "right", "a", "b", "x", "y", "l1", "r1", "l2", "r2" };
static void gamepad_line(const char* line) {
	if (platform == P_WATCH) { slog("no game controller on this device"); return; }
	char a[16] = "", b[16] = "";
	double x, y;
	if (sscanf(line, "gamepad stick %15s %lf %lf", a, &x, &y) == 3) {
		int i = !strcmp(a, "right") ? 14 : 12;
		pad[i] = x; pad[i + 1] = y;
	} else if (!strncmp(line, "gamepad state", 13)) {
		const char* p = line + 13;
		for (int i = 0; i < 16; i++) {
			int used = 0;
			if (sscanf(p, " %lf%n", &pad[i], &used) != 1) break;
			p += used;
		}
	} else if (sscanf(line, "gamepad %15s %15s", a, b) == 2) {
		int press = !strcmp(a, "press");
		const char* name = press ? b : a;
		int i = -1;
		for (int k = 0; k < 12; k++) if (!strcasecmp(name, pad_names[k])) i = k;
		if (i < 0) { slog("unknown gamepad button %s", name); return; }
		if (press) {
			pad[i] = 1; send_msg(ind_gamepad(pad, now_ns()));
			pause_ms(100);
			pad[i] = 0;
		} else pad[i] = !strcmp(b, "down") ? 1 : 0;
	} else { slog("bad gamepad command: %s", line); return; }
	send_msg(ind_gamepad(pad, now_ns()));
	note_input();
}

// ---- the pointer: Apple's simulator adds a mouse (IndigoHIDMessageToCreateMouseService, target 0x36) when the host
// captures its pointer, and sends the host's pointer and scroll events (IndigoHIDMessageForPointerEventFromHIDEventRef
// / ...ScrollEventFromHIDEventRef). Here the iPad's and the Vision Pro's.
static int mouse_on, trackpad_on;
static uint32_t pointer_buttons;
static int pointer_capable(void) { return (platform == P_IOS && is_ipad) || platform == P_XR; }
static int ensure_mouse(void) {
	if (mouse_on) return 1;
	if (!pointer_capable()) return 0;
	send_msg(ind_service(5, IND_TGT_MOUSE));
	mouse_on = 1;
	slog("mouse created");
	return 1;
}
// a relative move (dx, dy points) with the buttons now and before: the parent pointer event and a pointer child, and a
// button child when the buttons changed; absolute (0..1 of the screen) when abs (kIOHIDEventOptionIsAbsolute at +0xc)
static void pointer_send(double dx, double dy, uint32_t buttons, uint32_t old, int abs) {
	struct ind_child ch[2];
	unsigned n = 0;
	if (buttons != old) ch[n++] = (struct ind_child){ 'b', 0, 0, 0, buttons, 1, buttons ? 1 : 0 };
	ch[n++] = (struct ind_child){ 'p', dx, dy, 0, buttons, 0, 0 };
	uint8_t* m = ind_pointer_event(dx, dy, 0, buttons, ch, n, IND_TGT_MOUSE, now_ns());
	if (m && abs) { ind_u32(m, 0x2c, 1); for (unsigned i = 0; i < n; i++) ind_u32(m, 0x20 + (i + 1) * IND_PAYLOAD + 0xc, 1); }
	send_msg(m);
}
static void pointer_scroll(int phase, double dx, double dy) {
	send_msg(ind_scroll_event(dx, dy, 0, (uint32_t)phase << 24, (uint32_t)phase, 0, IND_TGT_MOUSE, now_ns()));
}

// ---- visionOS: look and pinch, as Xcode's VisionDeviceKitExtension sends it (IndigoHIDMessageForPalomaCollection,
// read from Apple's visionOS SimulatorHID __IOHIDEventFromIndigoHIDData): type 1 to the Manipulator service (target
// 302): the hands' data (pinching, chirality 2 left / 1 right, touching) and phases, the gaze's origin and direction,
// each hand's position and orientation. RealitySimulation's RSVirtualHMDInput turns it into the eyes and the hands.
// tan of the half field of view: the simulator's view is 90 degrees wide at the display's aspect (RealitySimulation's
// projection for the shown eye, read in backboardd: [0] 1.0, [5] width / height)
static double xr_fov[2] = { 1.0, 0.5625 };
static void paloma_send(const float o[3], const float d[3], int hands, int pinchL, int pinchR, uint16_t phL, uint16_t phR,
	float dxR, float dyR) {
	uint8_t* m = ind_new(1);
	if (!m) return;
	unsigned p = 0x20;
	ind_u32(m, p, 1); ind_stamp(m, p, now_ns());
	ind_u32(m, p + 0xc, 2);   // the events' options (SimulatorHID gives the left hand 2 itself)
	ind_u32(m, p + 0x10, 302);
	ind_u32(m, p + 0x14, 3); ind_u8(m, p + 0x18, pinchL ? 1 : 0); ind_u8(m, p + 0x19, 2); ind_u8(m, p + 0x1a, 0);
	ind_u32(m, p + 0x1b, 3); ind_u8(m, p + 0x1f, pinchR ? 1 : 0); ind_u8(m, p + 0x20, 1); ind_u8(m, p + 0x21, 0);
	ind_u8(m, p + 0x22, hands ? 0 : 1);
	ind_u16(m, p + 0x23, phL); ind_u16(m, p + 0x25, phR);
	float f[3];
	memcpy(f, o, sizeof f); memcpy(m + p + 0x27, f, 12);
	memcpy(m + p + 0x37, d, 12);
	const float tl[3] = { -0.15f, -0.35f, -0.35f }, tr[3] = { 0.15f + dxR, -0.35f + dyR, -0.35f }, qi[4] = { 0, 0, 0, 1 };
	memcpy(m + p + 0x47, tl, 12); memcpy(m + p + 0x57, qi, 16);
	memcpy(m + p + 0x67, tr, 12); memcpy(m + p + 0x77, qi, 16);
	send_msg(m);
}
static void display_dir(double x, double y, float d[3]) {
	d[0] = (float)((2 * x - 1) * xr_fov[0]);
	d[1] = (float)((1 - 2 * y) * xr_fov[1]);
	d[2] = -1;
}

// ---- the wheel / touchpad scroll every viewer shares (wheel.h)
static struct screen* wheel_screen;
static uint64_t wheel_now(void);
static int wheel_kind(void);
static void wheel_screen_pt(double* w, double* h);
static void wheel_out_touch(const char* phase, double x, double y);
static void wheel_out_pointer_at(double x, double y);
static void wheel_out_scroll(int crown, int phase, double dx, double dy);
static void wheel_out_key(unsigned usage);
static void wheel_log(const char* line);
#include "wheel.h"
static uint64_t wheel_now(void) { return now_ns(); }
static int wheel_kind(void) {
	if (platform == P_TV) return WK_TV;
	if (platform == P_WATCH) return WK_CROWN;
	if (mouse_on && pointer_capable()) return WK_POINTER;
	return platform == P_IOS ? WK_FINGER : WK_NONE;
}
static void wheel_screen_pt(double* w, double* h) {
	static double sw, sh;
	if (!sw) {
		const char *ew = getenv("SIMULATOR_MAINSCREEN_WIDTH"), *eh = getenv("SIMULATOR_MAINSCREEN_HEIGHT"),
			*es = getenv("SIMULATOR_MAINSCREEN_SCALE");
		const double s = es && atof(es) > 0 ? atof(es) : 2;
		sw = ew && atof(ew) > 0 ? atof(ew) / s : 390;
		sh = eh && atof(eh) > 0 ? atof(eh) / s : 844;
	}
	*w = sw; *h = sh;
}
static void wheel_out_touch(const char* phase, double x, double y) {
	send_touch(wheel_screen ? wheel_screen : &screens[0], phase, x, y, 0);
}
static void wheel_out_pointer_at(double x, double y) { pointer_send(x, y, pointer_buttons, pointer_buttons, 1); }
static void wheel_out_scroll(int crown, int phase, double dx, double dy) {
	if (crown) {
		// the crown takes the scroll's delta (SimulatorKit's crown message has no phase)
		if (phase == 2 && dy) send_msg(ind_crown_like(dy, platform == P_XR ? IND_TGT_DIAL : IND_TGT_CROWN, now_ns()));
	} else pointer_scroll(phase, dx, dy);
}
static void wheel_out_key(unsigned u) {
	send_msg(ind_key(u, IND_DOWN, kKeyboardType, now_ns()));
	send_msg(ind_key(u, IND_UP, kKeyboardType, now_ns()));
}
static void wheel_log(const char* line) { slog("bad wheel command: %s", line); }
static pthread_cond_t wheel_cv = PTHREAD_COND_INITIALIZER;
static void* wheel_thread(void* arg) {
	(void)arg;
	pthread_mutex_lock(&cmd_mu);
	for (;;) {
		if (wh.mode == WM_NONE) { pthread_cond_wait(&wheel_cv, &cmd_mu); continue; }
		const uint64_t t = now_ns();
		if (t < wh.next_ns) {
			const uint64_t d = wh.next_ns - t;
			struct timespec ts = { (time_t)(d / 1000000000ull), (long)(d % 1000000000ull) };
			pthread_cond_timedwait_relative_np(&wheel_cv, &cmd_mu, &ts);
			continue;
		}
		wheel_tick();
	}
	return NULL;
}

// ---- commands

typedef struct { int fd; } Client;

static void handle_line(char* line, Client* cl) {
	char a[32] = "", b[32] = "";
	double x = 0, y = 0, x2 = 0, y2 = 0;
	unsigned usage = 0, page = 7, scr = 0;
	int skip = 0, n;
	// Resolve @<screen_id> prefix iteratively (no stack recursion and no shared global cur_screen race across pause_ms).
	struct screen* s = &screens[0];
	while (line[0] == '@' && sscanf(line, "@%u %n", &scr, &skip) == 1 && skip > 0) {
		struct screen* found = screen_by_id(scr);
		if (!found) { slog("no touchscreen for display %u", scr); return; }
		s = found;
		line += skip;
	}
	if (platform == P_TV && (!strncmp(line, "touch", 5))) { slog("no touchscreen on this device: %s", line); return; }
	if (!strncmp(line, "raw ", 4)) {   // a message's bytes from 0x18 (debugging: tests/indigo)
		size_t len = strlen(line + 4) / 2;
		if (len < 8 || len > 4096) return;
		size_t alloc_sz = 0x18 + len + 0xa0;
		uint8_t* m = calloc(1, alloc_sz);
		if (!m) return;
		for (size_t i = 0; i < len; i++) sscanf(line + 4 + 2 * i, "%2hhx", &m[0x18 + i]);
		uint32_t msz = ind_size(m);
		if (msz < 0x18 || msz > alloc_sz) {
			slog("raw: payload size %u exceeds allocated %zu bytes", msz, alloc_sz);
			free(m);
			return;
		}
		send_msg(m);
		return;
	}
	if (!strncmp(line, "wheel ", 6)) {
		static int started;
		if (!started) { started = 1; pthread_t th; pthread_create(&th, NULL, wheel_thread, NULL); pthread_detach(th); }
		note_input();
		if (wheel_screen && wheel_screen != s && wh.mode == WM_FINGER) wheel_lift();
		wheel_screen = s;
		if (wheel_command(line)) pthread_cond_signal(&wheel_cv);
		return;
	}
	// a touch of the viewer's own ends a wheel's finger first
	if (wh.mode == WM_FINGER && (!strncmp(line, "touch ", 6) || !strncmp(line, "touch2 ", 7))) wheel_lift();
	if (!strncmp(line, "touch", 5) || !strncmp(line, "key ", 4) || !strncmp(line, "button ", 7)) note_input();
	if (platform == P_XR && !strncmp(line, "touch ", 6) && !touch_gate()) return;
	if (platform == P_XR && !strncmp(line, "touch ", 6)) {
		// visionOS: a touch is look and pinch (down looks at the point and pinches, moves drag the pinching hand by the
		// touch's travel, up lets go)
		static float d0[3];
		static double x0, y0;
		static const float o0[3] = { 0, 0, 0 };
		if (sscanf(line, "touch %15s %lf %lf", a, &x, &y) != 3) return;
		if (!strcmp(a, "down")) {
			display_dir(x, y, d0); x0 = x; y0 = y;
			for (int i = 0; i < 3; i++) { paloma_send(o0, d0, 1, 0, 0, 0, 0, 0, 0); pause_ms(16); }
			paloma_send(o0, d0, 1, 0, 1, 0, 0, 0, 0);
		} else if (!strcmp(a, "move")) {
			paloma_send(o0, d0, 1, 0, 1, 0, 0, (float)((x - x0) * 0.5), (float)((y0 - y) * 0.3));
		} else {
			paloma_send(o0, d0, 1, 0, 0, 0, 0, (float)((x - x0) * 0.5), (float)((y0 - y) * 0.3));
			pause_ms(16);
			paloma_send(o0, d0, 1, 0, 0, 0, 0, 0, 0);
		}
		return;
	}
	if (sscanf(line, "touch2 %15s %lf %lf %lf %lf", a, &x, &y, &x2, &y2) == 5) { send_touch2(s, a, x, y, x2, y2); return; }
	if (sscanf(line, "touch %15s %lf %lf %15s", a, &x, &y, b) >= 3) {
		static const char* edges[5] = { "none", "top", "left", "bottom", "right" };
		int edge = 0;
		for (int i = 1; i < 5; i++) if (!strcmp(b, edges[i])) edge = i;
		send_touch(s, a, x, y, edge);
		return;
	}
	if ((n = sscanf(line, "key %15s %i %i", a, &usage, &page)) >= 2) {
		// a key goes out at once, also right after a tap: keys typed while the tapped field takes the focus arrive in
		// order (Settings' search and a SwiftUI field, typed 0-300 ms after the tap, idle and at 16 busy loops)
		uint32_t op = !strcmp(a, "down") ? IND_DOWN : IND_UP;
		// another page's key goes to the keyboard as an arbitrary usage (12 0x1ae: the on-screen keyboard's key)
		if (n == 3 && page != 7) send_msg(ind_hid(IND_TGT_KEYBOARD, page, usage, op, now_ns()));
		else send_msg(ind_key(usage, op, kKeyboardType, now_ns()));
		return;
	}
	int secs;
	if (sscanf(line, "kbsettle %d", &secs) == 1 || sscanf(line, "kbidle %d", &secs) == 1) return;   // Apple's keyboard stays attached
	if (sscanf(line, "button %15s %15s", a, b) == 2) {
		if (!press_button(a, !strcmp(b, "down"))) slog("unknown button on this device: %s", a);
		return;
	}
	if (sscanf(line, "usage %i %i %15s", &page, &usage, a) == 3) {
		note_input();
		send_msg(ind_hid(buttons_target(), page, usage, !strcmp(a, "down") ? IND_DOWN : IND_UP, now_ns()));
		return;
	}
	double delta;
	if ((n = sscanf(line, "crown %lf %15s", &delta, a)) >= 1) {
		if (platform != P_WATCH && platform != P_XR) { slog("no digital crown on this device: %s", line); return; }
		if (n == 2 && a[0] != 'y') slog("crown: only the y axis (SimulatorKit's), not %s", a);
		note_input();
		send_msg(ind_crown_like(delta, platform == P_XR ? IND_TGT_DIAL : IND_TGT_CROWN, now_ns()));
		return;
	}
	if (!strcmp(line, "appswitcher")) {
		// DeviceHub's App Switcher: the home button pressed twice in quick succession
		for (int i = 0; i < 2; i++) {
			press_button("home", 1); pause_ms(60); press_button("home", 0);
			if (!i) pause_ms(80);
		}
		note_input();
		return;
	}
	if (sscanf(line, "gesture %31s", a) == 1) {
		if (platform != P_WATCH) { slog("no hand gestures on this device"); return; }
		send_msg(ind_watch_gesture(!strcmp(a, "doubletap") ? 0 : !strcmp(a, "wristflick") ? 1 : (uint32_t)atoi(a), now_ns()));
		note_input();
		return;
	}
	if (!strcmp(line, "trackpad on") || !strcmp(line, "trackpad off")) {
		const int on = !strcmp(line, "trackpad on");
		if (!(platform == P_IOS && is_ipad)) { slog("no trackpad on this device"); return; }
		if (on != trackpad_on) send_msg(ind_service(on ? 3 : 4, IND_TGT_POINTER));
		trackpad_on = on;
		return;
	}
	if (!strncmp(line, "pointer ", 8)) {
		if (!strcmp(line, "pointer remove")) {
			if (mouse_on) { send_msg(ind_service(6, IND_TGT_MOUSE)); mouse_on = 0; slog("mouse removed"); }
			return;
		}
		if (!ensure_mouse()) { slog("no pointer on this device: %s", line); return; }
		double dx = 0, dy = 0;
		uint32_t old = pointer_buttons;
		note_input();
		if (sscanf(line, "pointer at %lf %lf", &dx, &dy) == 2) { pointer_send(dx, dy, pointer_buttons, pointer_buttons, 1); return; }
		if (sscanf(line, "pointer scroll %lf %lf", &dx, &dy) == 2) {
			static const int ph[5] = { 1, 2, 2, 2, 4 };
			for (int i = 0; i < 5; i++) {
				const double f = ph[i] == 2 ? 1.0 / 3 : 0;
				pointer_scroll(ph[i], dx * f, dy * f);
				pause_ms(16);
			}
			return;
		}
		if (sscanf(line, "pointer move %lf %lf", &dx, &dy) == 2) {
		} else if (sscanf(line, "pointer button %15s", a) == 1) {
			pointer_buttons = !strcmp(a, "down") ? 1 : 0;
		} else if (!strcmp(line, "pointer click")) {
			pointer_send(0, 0, 1, 0, 0);
			pause_ms(60);
			pointer_send(0, 0, 0, 1, 0);
			pointer_buttons = 0;
			return;
		} else { slog("bad pointer command: %s", line); return; }
		pointer_send(dx, dy, pointer_buttons, old, 0);
		return;
	}
	if (!strcmp(line, "shake")) {   // Device > Shake: SimFeatureUIKitShakeDarwinNotification
		notify_post("com.apple.UIKit.SimulatorShake");
		note_input();
		return;
	}
	if (sscanf(line, "standby %31s", a) == 1) {   // StandBy, as SimulatorCoreDevicePlugin
		if (platform != P_IOS) { slog("no StandBy on this device"); return; }
		notify_state("com.apple.springboard.ambient.presentation", !strcmp(a, "show"));
		return;
	}
	if (sscanf(line, "hwkb %31s", a) == 1) {
		if (!strcmp(a, "connect") || !strcmp(a, "on")) hwkb_set(1);
		else if (!strcmp(a, "disconnect") || !strcmp(a, "off")) hwkb_set(0);
		else slog("hwkb: connect|disconnect, not %s", a);
		return;
	}
	if (sscanf(line, "rotate %31s", a) == 1) { set_orientation(NULL, !strcmp(a, "left") ? -1 : 1); note_input(); return; }
	if (!strncmp(line, "orientation", 11) && (line[11] == 0 || line[11] == ' ')) {
		sscanf(line + 11, " %31s", a);
		set_orientation(a, 0);
		return;
	}
	if (sscanf(line, "biometric %31s %31s", a, b) >= 1) { biometric(a, *b ? b : NULL); return; }
	if (!strncmp(line, "gamepad ", 8)) { gamepad_line(line); return; }
	{   // tap x y | hover x y | pinch down|up x y | gaze ...: visionOS look and pinch at a display point
		char ph[8] = "";
		int t = sscanf(line, "tap %lf %lf", &x, &y) == 2 ? 1 : sscanf(line, "hover %lf %lf", &x, &y) == 2 ? 2
			: sscanf(line, "pinch %7s %lf %lf", ph, &x, &y) == 3 ? 3 : 0;
		if (t) {
			if (platform != P_XR) { slog("no natural input on this device: %s", line); return; }
			static const float o0[3] = { 0, 0, 0 };
			float d[3];
			display_dir(x, y, d);
			if (t == 1) {
				for (int i = 0; i < 4; i++) { paloma_send(o0, d, 1, 0, 0, 0, 0, 0, 0); pause_ms(16); }
				for (int i = 0; i < 5; i++) { paloma_send(o0, d, 1, 0, 1, 0, 0, 0, 0); pause_ms(16); }
				for (int i = 0; i < 4; i++) { paloma_send(o0, d, 1, 0, 0, 0, 0, 0, 0); pause_ms(16); }
			} else if (t == 2) paloma_send(o0, d, 1, 0, 0, 0, 0, 0, 0);
			else paloma_send(o0, d, 1, 0, !strcmp(ph, "down") || !strcmp(ph, "move"), 0, 0, 0, 0);
			note_input();
			return;
		}
	}
	if (!strncmp(line, "gaze ", 5)) {   // gaze ox oy oz dx dy dz [hands pinchL pinchR phaseL phaseR]
		if (platform != P_XR) { slog("no natural input on this device: %s", line); return; }
		float o3[3], d3[3]; int hands = 0, pl = 0, pr = 0, phl = 0, phr = 0;
		if (sscanf(line, "gaze %f %f %f %f %f %f %d %d %d %d %d", &o3[0], &o3[1], &o3[2], &d3[0], &d3[1], &d3[2], &hands, &pl, &pr, &phl, &phr) < 6) {
			slog("bad gaze command: %s", line); return;
		}
		paloma_send(o3, d3, hands, pl, pr, (uint16_t)phl, (uint16_t)phr, 0, 0);
		note_input();
		return;
	}
	int hs;
	if (sscanf(line, "hingestream %d", &hs) == 1) { hinge_stream_ms = hs < 0 ? 0 : hs; return; }
	double deg;
	int ms = 600;
	if (!strcmp(line, "fold") || !strcmp(line, "unfold") || sscanf(line, "hinge %lf %d", &deg, &ms) >= 1) {
		if (!hinge_on) { slog("no hinge on this device: %s", line); return; }
		hinge_move(!strcmp(line, "fold") ? 0 : !strcmp(line, "unfold") ? 180 : deg < 0 ? 0 : deg > 180 ? 180 : deg, ms);
		return;
	}
	if (*line) slog("unknown command: %s", line);
}

static int write_all_poll(int fd, const void* data, size_t len) {
	const uint8_t* p = (const uint8_t*)data;
	while (len > 0) {
		ssize_t w = write(fd, p, len);
		if (w > 0) { p += (size_t)w; len -= (size_t)w; continue; }
		if (w < 0 && errno == EINTR) continue;
		if (w < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
			struct pollfd pfd = { .fd = fd, .events = POLLOUT, .revents = 0 };
			int pr = poll(&pfd, 1, 200);
			if (pr > 0 && (pfd.revents & POLLOUT)) continue;
			if (pr < 0 && errno == EINTR) continue;
		}
		return -1;
	}
	return 0;
}

static int handle_client_bytes(int fd, char* buf, size_t* n_io) {
	size_t n = *n_io;
	ssize_t r = read(fd, buf + n, 4095 - n);
	if (r < 0) {
		if (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK) return 1;
		return 0;
	}
	if (r == 0) return 0;
	n += (size_t)r;
	Client cl = { fd };
	char* start = buf;
	char* end = buf + n;
	char* nl;
	while ((nl = memchr(start, '\n', (size_t)(end - start)))) {
		*nl = 0;
		if (nl > start && nl[-1] == '\r') nl[-1] = 0;
		if (!strcmp(start, "ping")) {
			pthread_mutex_lock(&port_mu);
			int hid = hid_port != MACH_PORT_NULL && now_ns() >= touch_ok_ns;
			pthread_mutex_unlock(&port_mu);
			char reply[32];
			int len = snprintf(reply, sizeof reply, "pong hid=%d\n", hid);
			if (len > 0 && write_all_poll(fd, reply, (size_t)len) != 0) slog("ping: reply not written: errno %d", errno);
			start = nl + 1;
			continue;
		}
		pthread_mutex_lock(&cmd_mu);
		handle_line(start, &cl);
		pthread_mutex_unlock(&cmd_mu);
		start = nl + 1;
	}
	n = (size_t)(end - start);
	if (n > 0) memmove(buf, start, n);
	if (n >= 4095) n = 0;
	*n_io = n;
	return 1;
}

static void* client_thread(void* arg) {
	int fd = (int)(intptr_t)arg;
	char buf[4096];
	size_t n = 0;
	while (handle_client_bytes(fd, buf, &n)) {}
	close(fd);
	return NULL;
}

// ---- simhid.sock
// A path too long for sun_path (104 bytes on Darwin with Darling's /Volumes/SystemRoot) lives next to the phone's frame
// ring (/run/user/<uid>), named after the phone; the expected path becomes a symlink to its Linux path (the clients
// are on Linux). Reported with a fix by Prathamesh913 (x86sim/x86sim#1).
static const char kSystemRoot[] = "/Volumes/SystemRoot";
static int short_socket(const char* path, char* out, size_t n) {
	char dir[256];
	const char* ring = getenv("SIMFB_RING");
	const char* slash = ring ? strrchr(ring, '/') : NULL;
	if (slash && strncmp(ring, kSystemRoot, sizeof(kSystemRoot) - 1) == 0)
		snprintf(dir, sizeof(dir), "%.*s", (int)(slash - ring), ring);
	else
		snprintf(dir, sizeof(dir), "%s/run/user/%u", kSystemRoot, (unsigned)getuid());
	const char* udid = getenv("SIMULATOR_UDID");
	uint64_t h = 1469598103934665603ull;
	for (const char* p = path; *p; p++) h = (h ^ (uint8_t)*p) * 1099511628211ull;
	int w = udid && *udid ? snprintf(out, n, "%s/x86sim-simhid-%s.sock", dir, udid)
	                      : snprintf(out, n, "%s/x86sim-simhid-%016llx.sock", dir, (unsigned long long)h);
	return w > 0 && (size_t)w < n;
}

static int listen_socket(void) {
	char path[512], bound[256];
	struct sockaddr_un a = { 0 };
	const char* env = getenv("SIMHID_SOCKET");
	if (env) snprintf(path, sizeof(path), "%s", env); else snprintf(path, sizeof(path), "%s/simhid.sock", data_dir ? data_dir : "/tmp");
	int linked = strlen(path) >= sizeof(a.sun_path);
	if (linked && !short_socket(path, bound, sizeof(a.sun_path))) {
		slog("cannot listen on %s: path too long (%zu bytes) and no short path fits", path, strlen(path));
		return -1;
	}
	if (!linked) snprintf(bound, sizeof(bound), "%s", path);
	int s = socket(AF_UNIX, SOCK_STREAM, 0);
	if (s < 0) { slog("cannot create socket: errno %d", errno); return -1; }
	a.sun_family = AF_UNIX;
	strlcpy(a.sun_path, bound, sizeof(a.sun_path));
	unlink(bound);
	if (bind(s, (struct sockaddr*)&a, sizeof(a)) != 0 || listen(s, 8) != 0) {
		slog("cannot listen on %s: errno %d", bound, errno);
		close(s);
		return -1;
	}
	if (linked) {
		const char* target = strncmp(bound, kSystemRoot, sizeof(kSystemRoot) - 1) == 0 ? bound + sizeof(kSystemRoot) - 1 : bound;
		unlink(path);
		if (symlink(target, path) != 0) slog("cannot link %s -> %s: errno %d", path, target, errno);
		slog("listening on %s (%s is too long for sun_path)", target, path);
	} else slog("listening on %s", path);
	return s;
}

int main(void) {
	signal(SIGPIPE, SIG_IGN);
	data_dir = getenv("SIMULATOR_SHARED_RESOURCES_DIRECTORY");
	char lp[1100];
	snprintf(lp, sizeof lp, "%s/var/log/x86sim-indigohid.log", data_dir ? data_dir : "/tmp");
	logf_ = fopen(lp, "a");
	const char* model = getenv("SIMULATOR_MODEL_IDENTIFIER");
	platform = !model ? P_IOS : !strncmp(model, "AppleTV", 7) ? P_TV : !strncmp(model, "Watch", 5) ? P_WATCH
		: !strncmp(model, "RealityDevice", 13) ? P_XR : P_IOS;
	is_ipad = model && !strncmp(model, "iPad", 4);
	{
		const char *ew = getenv("SIMULATOR_MAINSCREEN_WIDTH"), *eh = getenv("SIMULATOR_MAINSCREEN_HEIGHT");
		if (ew && eh && atof(ew) > 0 && atof(eh) > 0) xr_fov[1] = atof(eh) / atof(ew);
	}
	read_displays();
	{
		const char* e = getenv("SIMHID_TOUCH_SETTLE_MS");
		if (e && *e) touch_settle_ns = (uint64_t)atoll(e) * 1000000ull;
	}
	mach_port_t rp;
	kern_return_t kr = bootstrap_check_in(bootstrap_port, "IndigoHIDRegistrationPort", &rp);
	if (kr) { slog("check in IndigoHIDRegistrationPort: 0x%x", kr); return 1; }
	slog("indigohid: %s (%s), %d display(s)", model ? model : "?", platform == P_TV ? "tvOS" : platform == P_WATCH ? "watchOS"
		: platform == P_XR ? "visionOS" : "iOS", nscreens);
	if (hwkb_saved() == 0) {
		// a hardware keyboard disconnected before stays so, as a device's setting in Simulator: now, and again once
		// the system is up (backboardd attaches it when the keyboard service arrives; UIKit's readers start later)
		hwkb_set(0);
		pthread_t kt;
		pthread_create(&kt, NULL, hwkb_later, NULL);
		pthread_detach(kt);
	}
	if (bootstrap_check_in(bootstrap_port, "com.x86sim.indigohid.port", &stash_port)) stash_port = MACH_PORT_NULL;
	mach_port_t parked = stash_take();
	if (parked != MACH_PORT_NULL) {
		// this job started again while backboardd's SimulatorHID lives on: its port from before (touch state: none)
		hid_port = parked;
		stash_put(parked);
		slog("SimulatorHID's port from the last run (0x%x)", parked);
	}
	// the Duo: host/indigohid/hinge.m runs in backboardd (mksimdevice sets it for two integrated displays)
	hinge_on = nscreens > 1;
	if (hinge_on) {
		const char* h = getenv("SIMHID_HINGE");
		hinge_deg = h && *h ? atof(h) : 0;
		hinge_file(hinge_deg);
		pthread_t ht;
		pthread_create(&ht, NULL, hinge_thread, NULL);
		pthread_detach(ht);
	}
	pthread_t t;
	pthread_create(&t, NULL, reg_thread, (void*)(uintptr_t)rp);
	int s = listen_socket();
	if (s < 0) { pause(); return 1; }
	// Single poll() event loop for up to 64 concurrent simhid.sock clients: avoids spawning a full
	// arm64jit GuestThread + 9 MB guest stack + TLS cache on every tap/swipe/ping (darwinkit#34).
	enum { MAX_CLIENTS = 64 };
	struct { int fd; size_t n; char buf[4096]; } clients[MAX_CLIENTS];
	int nclients = 0;
	for (;;) {
		struct pollfd pfds[MAX_CLIENTS + 1];
		pfds[0].fd = s;
		pfds[0].events = POLLIN;
		pfds[0].revents = 0;
		for (int i = 0; i < nclients; i++) {
			pfds[i + 1].fd = clients[i].fd;
			pfds[i + 1].events = POLLIN;
			pfds[i + 1].revents = 0;
		}
		int pr = poll(pfds, (nfds_t)(nclients + 1), -1);
		if (pr < 0) {
			if (errno == EINTR) continue;
			usleep(10000);
			continue;
		}
		for (int i = 0; i < nclients; ) {
			if (pfds[i + 1].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) {
				if ((pfds[i + 1].revents & POLLNVAL) || !handle_client_bytes(clients[i].fd, clients[i].buf, &clients[i].n)) {
					close(clients[i].fd);
					if (i < nclients - 1) {
						clients[i] = clients[nclients - 1];
						pfds[i + 1] = pfds[nclients];
					}
					nclients--;
					continue;
				}
			}
			i++;
		}
		if (pfds[0].revents & POLLIN) {
			// x86Sim: Darling's accept() crashes with a NULL address
			struct sockaddr_un peer; socklen_t plen = sizeof(peer);
			int c = accept(s, (struct sockaddr*)&peer, &plen);
			if (c >= 0) {
				int one = 1;
				setsockopt(c, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
				if (nclients < MAX_CLIENTS) {
					int fl = fcntl(c, F_GETFL, 0);
					if (fl >= 0) fcntl(c, F_SETFL, fl | O_NONBLOCK);
					clients[nclients].fd = c;
					clients[nclients].n = 0;
					nclients++;
				} else {
					pthread_t ct;
					if (pthread_create(&ct, NULL, client_thread, (void*)(intptr_t)c) == 0) pthread_detach(ct);
					else close(c);
				}
			}
		}
	}
}
