// x86Sim: what x86sim test needs from XCTest in the test process beyond what XCTest tells the IDE. A test's
// activities, attachments, issues and metrics come from XCTest's messages to the IDE session (host/ideagent, as Xcode
// gets them), not from here. With X86SIM_XCTEST_ATTACHMENTS=<dir> (set by x86sim test, core xctest/, for the test process):
// each test it performs is one line of <dir>/tests.jsonl (when it really ran), the tests it will run are listed in
// <dir>/planned.txt (relaunching after a crash), XCTest's debug log goes to <dir>/session.log; X86SIM_XCTEST_ENUMERATE
// lists the bundle's test classes. Also: the output of the app a UI test launches, and the iPhone Duo's button sender.
#include <dlfcn.h>
#include <fcntl.h>
#include <mach-o/dyld.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static const char* xct_dir;
static pthread_mutex_t xct_mu = PTHREAD_MUTEX_INITIALIZER;
static IMP xct_perform_orig, xct_debug_orig;
static IMP xct_suite_orig;

static const char* xct_cstr(id s)
{
	return s ? ((const char* (*)(id, SEL)) objc_msgSend)(s, sel_registerName("UTF8String")) : NULL;
}

static void xct_json_str(FILE* f, const char* s)
{
	fputc('"', f);
	for (; s && *s; s++) {
		unsigned char c = (unsigned char) *s;
		if (c == '"' || c == '\\') fprintf(f, "\\%c", c);
		else if (c < 0x20) fprintf(f, "\\u%04x", c);
		else fputc(c, f);
	}
	fputc('"', f);
}

static double xct_now(void)
{
	struct timeval tv;
	gettimeofday(&tv, NULL);
	return tv.tv_sec + tv.tv_usec / 1e6;
}

// every test XCTest performs is one line of <dir>/tests.jsonl: {"test", "start", "finish"} (Unix times), when it
// really ran (Xcode's ActionTestSummary times come from the IDE session's test-started / -finished messages)
// X86SIM_XCTEST_ENUMERATE=<file>: list the bundle's test classes instead of running tests (x86sim test's parallel
// testing splits a target by class, as Xcode's workers do): at the first test XCTest performs, every XCTestCase
// subclass outside XCTest with tests is one line of <file> ("<class name> <test count> <test> <test> ...": its
// tests' method names, for xcodebuild -enumerate-tests too), and the process exits.
static void xct_enumerate(const char* path)
{
	FILE* f = fopen(path, "w");
	if (!f)
		_exit(1);
	Class tc = objc_getClass("XCTestCase");
	id all = tc ? ((id (*)(Class, SEL)) objc_msgSend)(tc, sel_registerName("allSubclassesOutsideXCTest")) : nil;
	if (all && class_respondsToSelector(object_getClass(all), sel_registerName("allObjects")))
		all = ((id (*)(id, SEL)) objc_msgSend)(all, sel_registerName("allObjects"));   // a set
	long n = all ? ((long (*)(id, SEL)) objc_msgSend)(all, sel_registerName("count")) : 0;
	for (long i = 0; i < n; i++) {
		id c = ((id (*)(id, SEL, long)) objc_msgSend)(all, sel_registerName("objectAtIndex:"), i);
		id suite = ((id (*)(id, SEL)) objc_msgSend)(c, sel_registerName("defaultTestSuite"));
		long count = suite ? ((long (*)(id, SEL)) objc_msgSend)(suite, sel_registerName("testCaseCount")) : 0;
		if (count <= 0)
			continue;
		fprintf(f, "%s %ld", class_getName((Class) c), count);
		id tests = ((id (*)(id, SEL)) objc_msgSend)(suite, sel_registerName("tests"));
		long k = tests ? ((long (*)(id, SEL)) objc_msgSend)(tests, sel_registerName("count")) : 0;
		for (long j = 0; j < k; j++) {
			id t = ((id (*)(id, SEL, long)) objc_msgSend)(tests, sel_registerName("objectAtIndex:"), j);
			const char* nm = xct_cstr(((id (*)(id, SEL)) objc_msgSend)(t, sel_registerName("name")));
			const char* sp = nm ? strrchr(nm, ' ') : NULL;   // "-[Module.Class testName]"
			if (sp && sp[1])
				fprintf(f, " %.*s", (int) strcspn(sp + 1, "]"), sp + 1);
		}
		fputc('\n', f);
	}
	fclose(f);
	// and the Swift Testing tests (libsimswt, when x86sim test inserted it): X86SIM_SWT_LIST=<file>
	const char* sl = getenv("X86SIM_SWT_LIST");
	int (*swt_list)(const char*) = sl && *sl ? (int (*)(const char*)) dlsym(RTLD_DEFAULT, "x86sim_swt_list") : NULL;
	if (swt_list)
		swt_list(sl);
	_exit(0);
}

static void xct_perform(id self, SEL sel, id run)
{
	const char* en = getenv("X86SIM_XCTEST_ENUMERATE");
	if (en && *en)
		xct_enumerate(en);
	const char* nm = xct_cstr(((id (*)(id, SEL)) objc_msgSend)(self, sel_registerName("name")));
	char name[512];
	snprintf(name, sizeof name, "%s", nm ? nm : "");
	double start = xct_now();
	((void (*)(id, SEL, id)) xct_perform_orig)(self, sel, run);
	double finish = xct_now();
	pthread_mutex_lock(&xct_mu);
	if (xct_dir && name[0]) {
		char p[1200];
		snprintf(p, sizeof p, "%s/tests.jsonl", xct_dir);
		FILE* f = fopen(p, "a");
		if (f) {
			fputs("{\"test\":", f); xct_json_str(f, name);
			fprintf(f, ",\"start\":%.6f,\"finish\":%.6f}\n", start, finish);
			fclose(f);
		}
	}
	pthread_mutex_unlock(&xct_mu);
}

// the tests this process will run, as XCTest planned them (the root suite: the selection applied), one
// "-[Module.Class test]" per line of <dir>/planned.txt: after a crash x86sim test relaunches the ones that did not run,
// as Xcode does ("Restarting after unexpected exit, crash, or test timeout")
static void xct_plan(FILE* f, id test, Class suite)
{
	if (((BOOL (*)(id, SEL, Class)) objc_msgSend)(test, sel_registerName("isKindOfClass:"), suite)) {
		id tests = ((id (*)(id, SEL)) objc_msgSend)(test, sel_registerName("tests"));
		long n = tests ? ((long (*)(id, SEL)) objc_msgSend)(tests, sel_registerName("count")) : 0;
		for (long i = 0; i < n; i++)
			xct_plan(f, ((id (*)(id, SEL, long)) objc_msgSend)(tests, sel_registerName("objectAtIndex:"), i), suite);
		return;
	}
	const char* nm = xct_cstr(((id (*)(id, SEL)) objc_msgSend)(test, sel_registerName("name")));
	if (nm && *nm)
		fprintf(f, "%s\n", nm);
}

static void xct_suite_perform(id self, SEL sel, id run)
{
	const char* en = getenv("X86SIM_XCTEST_ENUMERATE");   // (before any test: also a bundle of Swift Testing tests only)
	if (en && *en)
		xct_enumerate(en);
	static bool planned;
	if (!planned && xct_dir) {
		planned = true;
		char p[1200];
		snprintf(p, sizeof p, "%s/planned.txt", xct_dir);
		FILE* f = fopen(p, "w");
		if (f) {
			xct_plan(f, self, objc_getClass("XCTestSuite"));
			fclose(f);
		}
	}
	((void (*)(id, SEL, id)) xct_suite_orig)(self, sel, run);
}

// -[XCTDefaultDebugLogHandler logDebugMessage:]: XCTest's debug log ("Evaluating query:", "... faulted in ..."). With
// Xcode's IDE session it goes to the session log (the result bundle's Diagnostics/.../Session-<Target>-<time>.log);
// without one XCTest prints it to stderr, among the test output. As Xcode keeps it: <dir>/session.log (XCTest's own
// "HH:MM:SS.mmm <process>[<pid>:<thread>] <message>" lines), and not on stderr.
static void xct_debug_write(const char* m)
{
	// XCTest hands the line formatted ("HH:MM:SS.mmm <process>[<pid>:<thread>] <message>\n"), as the session log has it
	if (!m || !*m)
		return;
	char p[1200];
	snprintf(p, sizeof p, "%s/session.log", xct_dir);
	pthread_mutex_lock(&xct_mu);
	FILE* f = fopen(p, "a");
	if (f) {
		fputs(m, f);
		if (m[strlen(m) - 1] != '\n')
			fputc('\n', f);
		fclose(f);
	}
	pthread_mutex_unlock(&xct_mu);
}

static void xct_debug(id self, SEL sel, id msg)
{
	if (!xct_dir) {
		if (xct_debug_orig)
			((void (*)(id, SEL, id)) xct_debug_orig)(self, sel, msg);
		return;
	}
	xct_debug_write(xct_cstr(msg));
}

// XCTAutomationSupport's debug log (_XCTASLog: "Evaluating query:", "... faulted in ..."): to the logger XCTest sets
// with XCTASSetDebugLogger (an XCTASDebugLogDelegate: -logDebugMessage:), which on a Mac is the IDE session; without
// one it goes to os_log, so onto stderr. x86Sim sets one that writes the session log.
static void xct_set_as_logger(void)
{
	static bool done;
	void (*set)(id) = (void (*)(id)) dlsym(RTLD_DEFAULT, "XCTASSetDebugLogger");
	if (done || !set || !xct_dir)
		return;
	done = true;
	Class c = objc_allocateClassPair(objc_getClass("NSObject"), "X86SimXCTDebugLog", 0);
	if (!c)
		return;
	class_addMethod(c, sel_registerName("logDebugMessage:"), (IMP) xct_debug, "v@:@");
	objc_registerClassPair(c);
	id o = ((id (*)(id, SEL)) objc_msgSend)(((id (*)(Class, SEL)) objc_msgSend)(c, sel_registerName("alloc")),
	                                        sel_registerName("init"));
	set(o);
}

static IMP xct_hook(const char* cls, const char* sel, IMP imp)
{
	Class c = objc_getClass(cls);
	Method m = c ? class_getInstanceMethod(c, sel_registerName(sel)) : NULL;
	return m ? method_setImplementation(m, imp) : NULL;
}

static void xct_added(const struct mach_header* mh, intptr_t slide)
{
	if (!xct_perform_orig) xct_perform_orig = xct_hook("XCTestCase", "performTest:", (IMP) xct_perform);
	// (XCTestSuite's own -performTest:, not XCTest's: only when the class defines it)
	if (!xct_suite_orig && objc_getClass("XCTestSuite")) {
		unsigned n = 0;
		Method* ms = class_copyMethodList(objc_getClass("XCTestSuite"), &n);
		for (unsigned i = 0; i < n; i++)
			if (method_getName(ms[i]) == sel_registerName("performTest:"))
				xct_suite_orig = method_setImplementation(ms[i], (IMP) xct_suite_perform);
		free(ms);
	}
	if (!xct_debug_orig) xct_debug_orig = xct_hook("XCTDefaultDebugLogHandler", "logDebugMessage:", (IMP) xct_debug);
	xct_set_as_logger();
	static bool said;
	if (!said && xct_perform_orig) {
		said = true;
		char b[200];
		int k = snprintf(b, sizeof b, "simshim: XCTest records to %s\n", xct_dir);
		write(2, b, k);
	}
}

// x86Sim (issue #54): XCTest's button presses on an iPhone Duo. testmanagerd presses a button on the main display
// (XCUIDevice press(.home), and the home press that backgrounds the UI test runner before the first test) from Recap's
// touch screen digitizer sender (+[XCTouchGesturePerformer _buttonSenderForDisplayId:]), which carries the main
// display's UUID. SpringBoard routes buttons to itself by sender: with two or more always-connected displays (the
// Duo's cover and inner screens) its "SB-Default" rule takes only senders with no display (-[SBHIDEventDispatchController
// init]: nullDisplay alone, elsewhere builtinDisplay + nullDisplay), so backboardd found no destination ("destinations
// for Keyboard event: ()"), the press was lost and UI tests never started ("Failed to background test runner"). There,
// the press goes from Recap's phone button sender instead: the built-in buttons service, which has no display, as the
// device's own buttons (simhid's buttons service) do. Other devices keep Apple's choice. X86SIM_XCTEST_BUTTON_SENDER=0: off.
static IMP tm_btn_orig;
static int tm_multi = -1;   // the device has two or more always-connected displays (FBSDisplayMonitor, as SpringBoard)

static int tm_multi_display(void)
{
	if (tm_multi >= 0)
		return tm_multi;
	int n = 0;
	Class mc = objc_getClass("FBSDisplayMonitor");
	id m = mc ? ((id (*)(id, SEL)) objc_msgSend)(((id (*)(Class, SEL)) objc_msgSend)(mc, sel_registerName("alloc")), sel_registerName("init")) : nil;
	if (m) {
		id ids = ((id (*)(id, SEL)) objc_msgSend)(m, sel_registerName("alwaysConnectedIdentities"));
		n = ids ? (int) ((unsigned long (*)(id, SEL)) objc_msgSend)(ids, sel_registerName("count")) : 0;
		((void (*)(id, SEL)) objc_msgSend)(m, sel_registerName("invalidate"));
		((void (*)(id, SEL)) objc_msgSend)(m, sel_registerName("release"));
	}
	tm_multi = n >= 2;
	char b[120];
	int k = snprintf(b, sizeof b, "simshim: %d always-connected displays: XCTest buttons from the %s sender\n", n,
	                 tm_multi ? "phone button" : "default");
	write(2, b, k);
	return tm_multi;
}

static id tm_btn(id self, SEL sel, id display_id)
{
	id s = ((id (*)(id, SEL, id)) tm_btn_orig)(self, sel, display_id);
	Class rc = objc_getClass("RCPEventSenderProperties");
	if (!s || !rc || !tm_multi_display())
		return s;
	id touch = ((id (*)(Class, SEL)) objc_msgSend)(rc, sel_registerName("touchScreenDigitizerSender"));
	if (!touch || !((bool (*)(id, SEL, id)) objc_msgSend)(s, sel_registerName("isEqual:"), touch))
		return s;   // a button on another display: Apple's keyboard sender for that display
	id pb = ((id (*)(Class, SEL)) objc_msgSend)(rc, sel_registerName("phoneButtonSender"));
	return pb ? pb : s;
}

static void tm_added(const struct mach_header* mh, intptr_t slide)
{
	if (tm_btn_orig)
		return;
	Class c = objc_getClass("XCTouchGesturePerformer");
	Method m = c ? class_getClassMethod(c, sel_registerName("_buttonSenderForDisplayId:")) : NULL;
	if (m)
		tm_btn_orig = method_setImplementation(m, (IMP) tm_btn);
}

__attribute__((constructor)) static void tm_init(void)
{
	const char* e = getenv("X86SIM_XCTEST_BUTTON_SENDER");
	if (strcmp(getprogname(), "testmanagerd") || (e && *e == '0'))
		return;
	_dyld_register_func_for_add_image(tm_added);
}

// The app a UI test launches (XCUIApplication: XCTestConfiguration.targetApplicationEnvironment, from x86sim test):
// X86SIM_XCTEST_APP_OUTPUT=<dir> sends its standard output and error to <dir>/<pid>.txt, as Xcode keeps them
// (Diagnostics/.../StandardOutputAndStandardError-<bundle id>.txt), with Xcode's first line.
static void xct_app_output(void)
{
	const char* d = getenv("X86SIM_XCTEST_APP_OUTPUT");
	if (!d || !*d)
		return;
	char p[1200];
	snprintf(p, sizeof p, "%s/%d.txt", d, getpid());
	int fd = open(p, O_WRONLY | O_CREAT | O_APPEND, 0644);
	if (fd < 0)
		return;
	time_t now = time(NULL);
	struct tm tm;
	gmtime_r(&now, &tm);
	char when[64];
	strftime(when, sizeof when, "%Y-%m-%d %H:%M:%S +0000", &tm);
	id bundle = ((id (*)(Class, SEL)) objc_msgSend)(objc_getClass("NSBundle"), sel_registerName("mainBundle"));
	const char* bid = bundle ? xct_cstr(((id (*)(id, SEL)) objc_msgSend)(bundle, sel_registerName("bundleIdentifier"))) : NULL;
	dprintf(fd, "Standard output and standard error from %s with process ID %d beginning at %s\n\n",
	        bid ? bid : getprogname(), getpid(), when);
	dup2(fd, 1);
	dup2(fd, 2);
	close(fd);
	unsetenv("X86SIM_XCTEST_APP_OUTPUT");   // not for the processes it starts
	// its os_log on stderr too, as an app Xcode launches has it: x86sim test passes OS_ACTIVITY_DT_MODE in its
	// environment (libtrace may have read it before this constructor)
	const char* mode = getenv("OS_ACTIVITY_MODE");
	if (mode && !strcmp(mode, "disable"))   // a launchd job's default here (mksimdevice): it also silences DT mode
		unsetenv("OS_ACTIVITY_MODE");
}

// A test process that ends with exit() or _exit(): its status in <dir>/exit-<pid>. Xcode learns a test runner's
// exit status from its launch ("The test runner exited with code 3 before establishing connection."); an app launched
// through the phone's launchd ends unseen here otherwise (a crash: the host sees the process gone, with no status).
#define XCT_INTERPOSE(_replacement, _replacee) \
	__attribute__((used)) static struct { const void* replacement; const void* replacee; } _interpose_##_replacee \
	__attribute__((section("__DATA,__interpose"))) = { (const void*) (unsigned long) &_replacement, (const void*) (unsigned long) &_replacee };

static size_t xct_fmt_i64(char* dst, size_t cap, long long v)
{
	char rev[32];
	size_t n = 0, out = 0;
	unsigned long long u;
	if (v < 0) {
		if (out < cap)
			dst[out++] = '-';
		u = (unsigned long long)(-(v + 1)) + 1ULL;
	} else {
		u = (unsigned long long)v;
	}
	do {
		rev[n++] = (char)('0' + (u % 10ULL));
		u /= 10ULL;
	} while (u && n < sizeof(rev));
	while (n > 0 && out < cap)
		dst[out++] = rev[--n];
	return out;
}

// Async-signal-safe writer (no stdio/malloc) so both exit() and _exit() can record exit-<pid> safely (darwinkit#111).
static void xct_record_exit(int code)
{
	const char* dir = xct_dir;
	if (!dir || !*dir)
		return;
	char p[1200];
	size_t dlen = strlen(dir);
	if (dlen + 32 >= sizeof(p))
		return;
	memcpy(p, dir, dlen);
	memcpy(p + dlen, "/exit-", 6);
	size_t plen = dlen + 6;
	plen += xct_fmt_i64(p + plen, sizeof(p) - plen - 1, (long long)getpid());
	p[plen] = '\0';
	int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
	if (fd >= 0) {
		char cbuf[32];
		size_t clen = xct_fmt_i64(cbuf, sizeof(cbuf) - 1, (long long)code);
		cbuf[clen++] = '\n';
		ssize_t ignored = write(fd, cbuf, clen);
		(void)ignored;
		close(fd);
	}
}

static void xct_exit(int code) __attribute__((noreturn));
static void xct_exit(int code)
{
	xct_record_exit(code);
	exit(code);   // (the real one: an image's own calls are not interposed)
}
XCT_INTERPOSE(xct_exit, exit)

static void xct__exit(int code) __attribute__((noreturn));
static void xct__exit(int code)
{
	xct_record_exit(code);
	_exit(code);  // (the real one: an image's own calls are not interposed)
}
XCT_INTERPOSE(xct__exit, _exit)

__attribute__((constructor)) static void xct_init(void)
{
	xct_app_output();
	const char* d = getenv("X86SIM_XCTEST_ATTACHMENTS");
	if (!d || !*d)
		return;
	xct_dir = strdup(d);
	_dyld_register_func_for_add_image(xct_added);
}
