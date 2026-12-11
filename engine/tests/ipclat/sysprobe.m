// tests/ipclat/sysprobe.m: `ipclat sys N MS`: round trips an app makes to system services, one series each. Every
// call below was chosen because it answers from the service, not from a cache in the caller: a new preferences domain
// per sample (cfprefsd), a notify name per sample (notifyd), a missing keychain item (securityd), ... A call that
// answers in a few microseconds on both platforms never left the process; that row says so ("local?").
// Private symbols are looked up at run time (dlopen/dlsym/NSClassFromString): the probe links only public frameworks.
#import <Foundation/Foundation.h>
#import <Security/Security.h>
#include <dlfcn.h>
#include <objc/message.h>
#include <mach/mach_time.h>
#include <notify.h>
#include <stdio.h>
#include <unistd.h>
#include <string.h>

static double tb2us;
static void rep(const char* name, double* v, int n) {
	if (n <= 0) { printf("sys %-22s unavailable\n", name); fflush(stdout); return; }
	if (getenv("IPCLAT_RAW")) { printf("raw sys %s", name); for (int i = 0; i < n; i++) printf(" %.0f", v[i]); printf("\n"); }
	qsort_b(v, n, sizeof *v, ^int(const void* a, const void* b) { double x = *(const double*)a, y = *(const double*)b; return x < y ? -1 : x > y; });
	double s = 0; for (int i = 0; i < n; i++) s += v[i];
	printf("sys %-22s n=%d mean %.1f p50 %.1f p90 %.1f p99 %.1f max %.1f us%s\n", name, n, s / n, v[n / 2], v[(n * 9) / 10], v[(n * 99) / 100], v[n - 1], v[n / 2] < 5 ? " local?" : "");
	fflush(stdout);
}
typedef BOOL (^probe_t)(int i);
static void series(const char* name, int n, int ms, probe_t p) {
	const char* only = getenv("IPCLAT_SYS"); // IPCLAT_SYS="configd notifyd": only those series
	if (only) { char b[64]; snprintf(b, sizeof b, " %s ", name); char o[512]; snprintf(o, sizeof o, " %s ", only); if (!strstr(o, b)) return; }
	double* v = calloc(n, sizeof(double)); int k = 0;
	if (!p(-1)) { rep(name, v, 0); free(v); return; } // warm-up / availability
	for (int i = 0; i < n; i++) {
		if (ms) usleep(ms * 1000);
		uint64_t t0 = mach_absolute_time();
		BOOL ok = p(i);
		uint64_t t1 = mach_absolute_time();
		if (ok) v[k++] = (t1 - t0) * tb2us;
	}
	rep(name, v, k); free(v);
}
static void* fw(const char* name) {
	char b[256]; snprintf(b, sizeof b, "/System/Library/PrivateFrameworks/%s.framework/%s", name, name);
	void* h = dlopen(b, RTLD_LAZY);
	if (!h) { snprintf(b, sizeof b, "/System/Library/Frameworks/%s.framework/%s", name, name); h = dlopen(b, RTLD_LAZY); }
	return h;
}

int sysprobe(int n, int ms) {
	mach_timebase_info_data_t tb; mach_timebase_info(&tb); tb2us = (double)tb.numer / tb.denom / 1e3;
	if (!ms) ms = 20;
	int pid = getpid();
	// cfprefsd: a domain nobody has read yet in this process -> a request to cfprefsd
	series("cfprefsd", n, ms, ^BOOL(int i) {
		NSString* d = [NSString stringWithFormat:@"com.x86sim.ipclat.p%d.%d", pid, i + 1];
		CFPropertyListRef v = CFPreferencesCopyValue(CFSTR("k"), (__bridge CFStringRef)d, kCFPreferencesCurrentUser, kCFPreferencesAnyHost);
		if (v) CFRelease(v);
		return YES;
	});
	// notifyd: register + read the state of a new name (two MIG calls before 2 = one each for check/get when cached)
	series("notifyd", n, ms, ^BOOL(int i) {
		char nm[96]; snprintf(nm, sizeof nm, "com.x86sim.ipclat.n%d.%d", pid, i + 1);
		int tok; if (notify_register_check(nm, &tok) != NOTIFY_STATUS_OK) return NO;
		uint64_t st; notify_get_state(tok, &st); notify_cancel(tok);
		return YES;
	});
	// securityd (keychain): a lookup that finds nothing
	series("securityd", n, ms, ^BOOL(int i) {
		NSDictionary* q = @{ (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
			(__bridge id)kSecAttrService: [NSString stringWithFormat:@"com.x86sim.ipclat.%d", i + 1],
			(__bridge id)kSecReturnData: @YES };
		CFTypeRef r = NULL; SecItemCopyMatching((__bridge CFDictionaryRef)q, &r); if (r) CFRelease(r);
		return YES;
	});
	// configd: a dynamic store read
	CFPropertyListRef (*scget)(void*, CFStringRef) = dlsym(RTLD_DEFAULT, "SCDynamicStoreCopyValue"); // macOS-only in the SDK
	series("configd", n, ms, ^BOOL(int i) {
		if (!scget) return NO;
		CFPropertyListRef v = scget(NULL, CFSTR("State:/Network/Global/IPv4"));
		if (v) CFRelease(v);
		return YES;
	});
	// tccd: preflight of a service (no prompt)
	{
		void* h = fw("TCC");
		int (*pre)(CFStringRef, CFDictionaryRef) = h ? dlsym(h, "TCCAccessPreflight") : NULL;
		series("tccd", n, ms, ^BOOL(int i) { if (!pre) return NO; pre(CFSTR("kTCCServicePhotos"), NULL); return YES; });
	}
	// SpringBoard (FrontBoard's system service): the pid of an app
	{
		fw("FrontBoardServices");
		Class c = NSClassFromString(@"FBSSystemService");
		id s = c ? [c performSelector:@selector(sharedService)] : nil;
		series("springboard-fbs", n, ms, ^BOOL(int i) {
			if (!s || ![s respondsToSelector:@selector(pidForApplication:)]) return NO;
			((int (*)(id, SEL, id))objc_msgSend)(s, @selector(pidForApplication:), @"com.apple.Preferences");
			return YES;
		});
	}
	// backboardd: display brightness (BackBoardServices MIG)
	{
		void* h = fw("BackBoardServices");
		float (*bri)(void) = h ? dlsym(h, "BKSDisplayBrightnessGetCurrent") : NULL;
		series("backboardd", n, ms, ^BOOL(int i) { if (!bri) return NO; bri(); return YES; });
	}
	// lsd: an application record by bundle id (CoreServices, lsd's database)
	{
		Class c = NSClassFromString(@"LSApplicationRecord");
		series("lsd-record", n, ms, ^BOOL(int i) {
			if (!c) return NO;
			NSError* e = nil;
			id r = ((id (*)(id, SEL, id, BOOL, NSError**))objc_msgSend)([c alloc], @selector(initWithBundleIdentifier:allowPlaceholder:error:), @"com.apple.Preferences", NO, &e);
			return r != nil;
		});
	}
	// pasteboard (pasted): the general pasteboard's change count
	{
		fw("UIKitCore");
		Class c = NSClassFromString(@"UIPasteboard");
		id pb = c ? [c performSelector:@selector(generalPasteboard)] : nil;
		series("pasteboard", n, ms, ^BOOL(int i) {
			if (!pb) return NO;
			((long (*)(id, SEL))objc_msgSend)(pb, @selector(changeCount));
			return YES;
		});
	}
	// runningboardd: this process's handle (state from runningboardd)
	{
		fw("RunningBoardServices");
		Class c = NSClassFromString(@"RBSProcessHandle");
		series("runningboardd", n, ms, ^BOOL(int i) {
			if (!c) return NO;
			id ident = ((id (*)(id, SEL, int))objc_msgSend)(NSClassFromString(@"RBSProcessIdentifier"), @selector(identifierWithPid:), pid);
			NSError* e = nil;
			id h = ((id (*)(id, SEL, id, NSError**))objc_msgSend)(c, @selector(handleForIdentifier:error:), ident, &e);
			// the handle's state is what an app asks runningboardd for
			return h && [h respondsToSelector:@selector(currentState)] && [h performSelector:@selector(currentState)];
		});
	}
	return 0;
}
