// tests/ipclat/xpctrace.m: where an app's time goes while it talks to daemons, the same dylib in an x86Sim phone and
// in Apple's simulator (README.md). Inserted with DYLD_INSERT_LIBRARIES into the processes XPCTRACE_PROCS names
// (comma list of program names; default Probe,InputUI,kbd). Lines go to XPCTRACE_OUT: mach_absolute_time seconds (one
// clock for every process), process[pid], thread (M = main), event:
//   out-async CONN id N            a message sent with a reply handler (CONN = service name or anon, / peer pid)
//   reply CONN id N total T req A srv S rep B srvpid P
//                                  its reply: total ms, split at the server when the server is traced too: request leg
//                                  (send -> handler), server (handler -> reply sent), reply leg (sent -> here)
//   in CONN h H q Q                a message handler ran H ms; Q = ms since a traced sender sent it
//   reply-out CONN after T         a reply left T ms after its request arrived
//   busy W ms cpu C ms oslog ...   one pass of the main run loop that took W ms of wall time (from waking to going
//                                  back to sleep, passes over 3 ms), C ms of it on the CPU, and what os_log, its
//                                  stderr mirror (writev) and its mach messages (activity stream, notifyd) cost in it
//   mm opt .. id .. n .. avg ..    every ~5 s: the kinds of mach_msg made inside os_log on the main thread
//   sample | frames                XPCTRACE_SAMPLE=MS: the main thread's stack every MS ms (frame-pointer walk while
//                                  suspended), printed when it changed ("same xN": unchanged N more times)
// Build (Linux): xcrun -sdk iphonesimulator clang -arch arm64 -mios-simulator-version-min=17.0 -O1 -dynamiclib
//   -framework Foundation -framework CoreFoundation -o xpctrace.dylib xpctrace.m
#import <Foundation/Foundation.h>
#include <xpc/xpc.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <stdatomic.h>
#include <dlfcn.h>
extern pid_t xpc_get_pid(xpc_connection_t) __asm("_xpc_connection_get_pid");

#define INTERPOSE(r, o) __attribute__((used)) static struct { const void* n; const void* o; } _i_##o \
	__attribute__((section("__DATA,__interpose"))) = { (const void*)(r), (const void*)(o) }
static double tbf;
static double secs(uint64_t t) { return t * tbf / 1e9; }
static int on;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static FILE* f;
static void L(const char* fmt, ...) {
	char b[1024]; va_list ap; va_start(ap, fmt); vsnprintf(b, sizeof b, fmt, ap); va_end(ap);
	uint64_t tid; pthread_threadid_np(NULL, &tid);
	pthread_mutex_lock(&mu);
	if (!f) { const char* o = getenv("XPCTRACE_OUT"); f = fopen(o ? o : "/tmp/xpctrace.log", "a"); }
	if (f) { fprintf(f, "%.6f %s[%d] t%llx%s %s\n", secs(mach_absolute_time()), getprogname(), getpid(), tid, pthread_main_np() ? "M" : "", b); fflush(f); }
	pthread_mutex_unlock(&mu);
}
static void cname(xpc_connection_t c, char* b, size_t n) {
	const char* nm = xpc_connection_get_name(c);
	snprintf(b, n, "%s/%d", nm ? nm : "anon", xpc_get_pid(c));
}
static atomic_long ids;
static double ms(uint64_t a, uint64_t b) { return a && b ? ((double)b - (double)a) * tbf / 1e6 : -1; }
// total, request leg (send -> server handler), server (handler -> reply sent), reply leg (sent -> here)
static void legs(xpc_object_t r, uint64_t t0, uint64_t t1, const char* c, long id) {
	uint64_t in = 0, s = 0; int sp = 0;
	if (xpc_get_type(r) == XPC_TYPE_DICTIONARY) { in = xpc_dictionary_get_uint64(r, "xpctrace.in"); s = xpc_dictionary_get_uint64(r, "xpctrace.s"); sp = (int)xpc_dictionary_get_uint64(r, "xpctrace.pid"); }
	L("reply %s id %ld total %.2f req %.2f srv %.2f rep %.2f srvpid %d", c, id, ms(t0, t1), ms(t0, in), ms(in, s), ms(s, t1), sp);
}
static void my_swr(xpc_connection_t c, xpc_object_t m, dispatch_queue_t q, xpc_handler_t h) {
	if (!on) { xpc_connection_send_message_with_reply(c, m, q, h); return; }
	long id = ++ids; char bb[160]; cname(c, bb, sizeof bb); const char* b = strdup(bb);
	uint64_t t0 = mach_absolute_time();
	xpc_dictionary_set_uint64(m, "xpctrace.t", t0);
	L("out-async %s id %ld", b, id);
	xpc_connection_send_message_with_reply(c, m, q, ^(xpc_object_t r) {
		uint64_t t1 = mach_absolute_time();
		legs(r, t0, t1, b, id); free((void*)b);
		h(r);
		uint64_t t2 = mach_absolute_time();
		if ((t2 - t1) * tbf / 1e6 > 2) L("reply-handler id %ld ran %.2f ms", id, (t2 - t1) * tbf / 1e6);
	});
}
INTERPOSE(my_swr, xpc_connection_send_message_with_reply);
static xpc_object_t my_sync(xpc_connection_t c, xpc_object_t m) {
	if (!on) return xpc_connection_send_message_with_reply_sync(c, m);
	char b[160]; cname(c, b, sizeof b);
	uint64_t t0 = mach_absolute_time();
	xpc_dictionary_set_uint64(m, "xpctrace.t", t0);
	xpc_object_t r = xpc_connection_send_message_with_reply_sync(c, m);
	uint64_t t1 = mach_absolute_time();
	legs(r, t0, t1, b, 0);
	return r;
}
INTERPOSE(my_sync, xpc_connection_send_message_with_reply_sync);
static void my_send(xpc_connection_t c, xpc_object_t m) {
	if (on && xpc_get_type(m) == XPC_TYPE_DICTIONARY) {
		// a reply: stamp how long since its request came in (set by the in-handler wrapper on this thread)
		if (xpc_dictionary_get_uint64(m, "xpctrace.in")) {
			uint64_t t = mach_absolute_time();
			xpc_dictionary_set_uint64(m, "xpctrace.s", t);
			char b[160]; cname(c, b, sizeof b);
			L("reply-out %s after %.2f ms", b, ms(xpc_dictionary_get_uint64(m, "xpctrace.in"), t));
		}
	}
	xpc_connection_send_message(c, m);
}
INTERPOSE(my_send, xpc_connection_send_message);
static void my_seh(xpc_connection_t c, xpc_handler_t h) {
	if (!on) { xpc_connection_set_event_handler(c, h); return; }
	xpc_connection_set_event_handler(c, ^(xpc_object_t m) {
		if (xpc_get_type(m) != XPC_TYPE_DICTIONARY) { h(m); return; }
		uint64_t t0 = mach_absolute_time(), ts = xpc_dictionary_get_uint64(m, "xpctrace.t");
		if (ts) xpc_dictionary_set_uint64(m, "xpctrace.in", t0);
		char b[160]; cname(c, b, sizeof b);
		h(m);
		uint64_t t1 = mach_absolute_time();
		L("in %s h %.2f ms q %.2f ms", b, (t1 - t0) * tbf / 1e6, ts ? (t0 - ts) * tbf / 1e6 : -1.0);
	});
}
INTERPOSE(my_seh, xpc_connection_set_event_handler);
static xpc_object_t my_cr(xpc_object_t m) {
	xpc_object_t r = xpc_dictionary_create_reply(m);
	if (on && r) {
		uint64_t in = xpc_dictionary_get_uint64(m, "xpctrace.in");
		if (in) { xpc_dictionary_set_uint64(r, "xpctrace.in", in); xpc_dictionary_set_uint64(r, "xpctrace.pid", getpid()); }
	}
	return r;
}
INTERPOSE(my_cr, xpc_dictionary_create_reply);

// main-thread busy intervals (run loop AfterWaiting -> BeforeWaiting) and what part of them went to os_log and
// friends (interposed, main thread only)
#include <os/log.h>
#include <notify.h>
#include <time.h>
enum { C_LOG, C_NOTIFY, C_LOCALTIME, C_WRITEV, C_MACHMSG, C_N };
static const char* cname_[C_N] = { "oslog", "notify_check", "localtime_r", "log-writev", "log-mach_msg" };
static uint64_t acc[C_N], cnt[C_N]; static int depth;
#define TIMED(c, call) do { if (!on || !pthread_main_np() || depth) { call; break; } depth++; uint64_t _t = mach_absolute_time(); call; acc[c] += mach_absolute_time() - _t; cnt[c]++; depth--; } while (0)
extern void _os_log_impl(void* dso, os_log_t log, os_log_type_t type, const char* fmt, uint8_t* buf, uint32_t size);
extern void _os_log_error_impl(void* dso, os_log_t log, os_log_type_t type, const char* fmt, uint8_t* buf, uint32_t size);
extern void _os_log_debug_impl(void* dso, os_log_t log, os_log_type_t type, const char* fmt, uint8_t* buf, uint32_t size);
extern void _os_log_fault_impl(void* dso, os_log_t log, os_log_type_t type, const char* fmt, uint8_t* buf, uint32_t size);
static void my_li(void* d, os_log_t l, os_log_type_t t, const char* f, uint8_t* b, uint32_t s) { TIMED(C_LOG, _os_log_impl(d, l, t, f, b, s)); }
static void my_le(void* d, os_log_t l, os_log_type_t t, const char* f, uint8_t* b, uint32_t s) { TIMED(C_LOG, _os_log_error_impl(d, l, t, f, b, s)); }
static void my_ld(void* d, os_log_t l, os_log_type_t t, const char* f, uint8_t* b, uint32_t s) { TIMED(C_LOG, _os_log_debug_impl(d, l, t, f, b, s)); }
static void my_lf(void* d, os_log_t l, os_log_type_t t, const char* f, uint8_t* b, uint32_t s) { TIMED(C_LOG, _os_log_fault_impl(d, l, t, f, b, s)); }
INTERPOSE(my_li, _os_log_impl); INTERPOSE(my_le, _os_log_error_impl); INTERPOSE(my_ld, _os_log_debug_impl); INTERPOSE(my_lf, _os_log_fault_impl);
static uint32_t my_nc(int tok, int* ch) { uint32_t r; TIMED(C_NOTIFY, r = notify_check(tok, ch)); return r; }
INTERPOSE(my_nc, notify_check);
static struct tm* my_lt(const time_t* t, struct tm* tm) { struct tm* r; TIMED(C_LOCALTIME, r = localtime_r(t, tm)); return r; }
INTERPOSE(my_lt, localtime_r);
// inside os_log on the main thread: its writes (stderr mirror) and mach messages (activity stream reflect)
#define INLOG(c, call) do { if (!on || !pthread_main_np() || depth != 1) { call; break; } uint64_t _t = mach_absolute_time(); call; acc[c] += mach_absolute_time() - _t; cnt[c]++; } while (0)
#include <sys/uio.h>
static ssize_t my_writev(int fd, const struct iovec* v, int n) { ssize_t r; INLOG(C_WRITEV, r = writev(fd, v, n)); return r; }
INTERPOSE(my_writev, writev);
// distinct (options, timeout, id, remote port, result) of the mach_msg calls inside os_log: count and time
typedef struct { mach_msg_option_t o; mach_msg_timeout_t t; int id; mach_port_t rp; mach_msg_return_t r; uint64_t n, tm, mx; } mmkey;
static mmkey mmk[32]; static int nmmk; static uint64_t mmlast;
static mach_msg_return_t my_mm(mach_msg_header_t* m, mach_msg_option_t o, mach_msg_size_t s, mach_msg_size_t rs, mach_port_name_t rn, mach_msg_timeout_t t, mach_port_name_t nf) {
	if (!on || !pthread_main_np() || depth != 1) return mach_msg(m, o, s, rs, rn, t, nf);
	int id = m->msgh_id; mach_port_t rp = m->msgh_remote_port;
	uint64_t t0 = mach_absolute_time();
	mach_msg_return_t r = mach_msg(m, o, s, rs, rn, t, nf);
	uint64_t d = mach_absolute_time() - t0;
	acc[C_MACHMSG] += d; cnt[C_MACHMSG]++;
	int i = 0; for (; i < nmmk; i++) if (mmk[i].o == o && mmk[i].t == t && mmk[i].id == id && mmk[i].rp == rp && mmk[i].r == r) break;
	if (i == nmmk && nmmk < 32) { mmk[nmmk] = (mmkey){ o, t, id, rp, r }; nmmk++; }
	if (i < 32) { mmk[i].n++; mmk[i].tm += d; if (d > mmk[i].mx) mmk[i].mx = d; }
	if (t0 - mmlast > 5ull * 1000000000ull / tbf * 1) { // every ~5 s: the table
		mmlast = t0;
		for (int j = 0; j < nmmk; j++) L("mm opt 0x%x timeout %u id %d port 0x%x ret 0x%x n %llu avg %.1f us max %.1f us", mmk[j].o, mmk[j].t, mmk[j].id, mmk[j].rp, mmk[j].r, mmk[j].n, mmk[j].tm * tbf / 1e3 / mmk[j].n, mmk[j].mx * tbf / 1e3);
	}
	return r;
}
INTERPOSE(my_mm, mach_msg);
static uint64_t woke, wokecpu;
static uint64_t tcpu(void) { struct timespec ts; clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts); return ts.tv_sec * 1000000000ull + ts.tv_nsec; }
static void rlobs(CFRunLoopObserverRef o, CFRunLoopActivity a, void* info) {
	uint64_t t = mach_absolute_time();
	if (a == kCFRunLoopAfterWaiting) { woke = t; wokecpu = tcpu(); memset(acc, 0, sizeof acc); memset(cnt, 0, sizeof cnt); return; }
	if (!woke) return;
	double busy = (t - woke) * tbf / 1e6; woke = 0;
	if (busy < 3) return;
	char b[512]; int o2 = snprintf(b, sizeof b, "busy %.1f ms cpu %.1f ms", busy, (tcpu() - wokecpu) / 1e6);
	for (int i = 0; i < C_N; i++) if (cnt[i]) o2 += snprintf(b + o2, sizeof b - o2, " %s %.1f ms n=%llu", cname_[i], acc[i] * tbf / 1e6, cnt[i]);
	L("%s", b);
}
static void add_obs(void) {
	CFRunLoopObserverRef o = CFRunLoopObserverCreate(NULL, kCFRunLoopAfterWaiting | kCFRunLoopBeforeWaiting, true, 0, rlobs, NULL);
	CFRunLoopAddObserver(CFRunLoopGetMain(), o, kCFRunLoopCommonModes);
}

// wall-clock sampler of the main thread: every XPCTRACE_SAMPLE ms, its stack (frame-pointer walk while suspended);
// a line only when the stack changed since the last sample ("same xN" lines count repeats)
#include <mach/mach.h>
#include <execinfo.h>
static mach_port_t mainth;
static void* sampler(void* a) {
	int ms = atoi(getenv("XPCTRACE_SAMPLE"));
	uintptr_t prev[48]; int pn = 0, same = 0; uint64_t since = 0;
	for (;;) {
		usleep(ms * 1000);
		uintptr_t pcs[48]; int n = 0;
		if (thread_suspend(mainth)) continue;
		arm_thread_state64_t st; mach_msg_type_number_t cnt = ARM_THREAD_STATE64_COUNT;
		if (thread_get_state(mainth, ARM_THREAD_STATE64, (thread_state_t)&st, &cnt) == KERN_SUCCESS) {
			pcs[n++] = (uintptr_t)arm_thread_state64_get_pc(st);
			pcs[n++] = (uintptr_t)arm_thread_state64_get_lr(st);
			uintptr_t fp = (uintptr_t)arm_thread_state64_get_fp(st);
			while (fp && !(fp & 7) && n < 48) {
				uintptr_t* f = (uintptr_t*)fp;
				uintptr_t ret = f[1], nfp = f[0];
				if (!ret) break;
				pcs[n++] = ret;
				if (nfp <= fp) break;
				fp = nfp;
			}
		}
		thread_resume(mainth);
		if (n == pn && !memcmp(pcs, prev, n * sizeof *pcs)) { same++; continue; }
		uint64_t t = mach_absolute_time();
		if (same) L("sample same x%d", same);
		same = 0; memcpy(prev, pcs, n * sizeof *pcs); pn = n; since = t;
		char line[4000]; int o = 0;
		for (int i = 0; i < n && o < 3800; i++) {
			Dl_info d; const char* sym = "?"; uintptr_t off = 0;
			if (dladdr((void*)pcs[i], &d) && d.dli_sname) { sym = d.dli_sname; off = pcs[i] - (uintptr_t)d.dli_saddr; }
			else if (d.dli_fname) { sym = strrchr(d.dli_fname, '/') ? strrchr(d.dli_fname, '/') + 1 : d.dli_fname; off = pcs[i] - (uintptr_t)d.dli_fbase; }
			o += snprintf(line + o, sizeof line - o, " | %s+%lu", sym, (unsigned long)off);
		}
		L("sample%s", line);
	}
	return NULL;
}

__attribute__((constructor)) static void init(void) {
	mach_timebase_info_data_t tb; mach_timebase_info(&tb); tbf = (double)tb.numer / tb.denom;
	const char* p = getprogname();
	const char* want = getenv("XPCTRACE_PROCS");
	if (!want) want = "Probe,InputUI,kbd";
	char w[256]; snprintf(w, sizeof w, ",%s,", want);
	char me[128]; snprintf(me, sizeof me, ",%s,", p);
	on = strstr(w, me) != NULL;
	if (on) L("xpctrace on");
	if (on) add_obs();
	if (on && getenv("XPCTRACE_SAMPLE")) { mainth = mach_thread_self(); pthread_t t; pthread_create(&t, NULL, sampler, NULL); }
}
