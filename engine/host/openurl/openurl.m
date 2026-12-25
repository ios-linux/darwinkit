// x86Sim: opens URLs in the simulator for tests (as `xcrun simctl openurl`). Run as a job:
//   openurl=host/openurl/openurl
// then write a URL (one per line) to <device>/data/tmp/x86sim-openurl (the file is taken and removed);
// cli/libexec/simtouch.py openurl <url> does that. Log: <device>/data/var/log/x86sim-openurl.log. (Not the prefix's
// /private/var/tmp: a file written there from Linux, into the overlay's upper directory, is not seen inside.)
//
// The app is asked to open the URL through FrontBoard (FBSOpenApplicationService, SpringBoard's open-application
// service, with the URL as the payload), which is what lsd itself does once it has picked the app. Going through
// lsd (LSApplicationWorkspace openURL:) made lsd abort: for a request from another process lsd passes the caller's
// RBSProcessHandle as clientHandle, and it had none for a launchd job. A line starting with
// "ls " still takes that route. "app <bundle id>" opens an app without a URL (apps the home screen doesn't show). The app for a URL is the first LaunchServices claims for its scheme (http/https:
// Safari). SpringBoard checks com.apple.frontboard.launchapplications: the binary carries it in
// __TEXT,__entitlements (openurl.entitlements), which the simulator reads instead of a code signature.
#import <Foundation/Foundation.h>
#include <objc/message.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <dlfcn.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <objc/runtime.h>
#include <xpc/xpc.h>

#define MSG(ret, ...) ((ret(*)(__VA_ARGS__))objc_msgSend)

static FILE* logf_;

static void openViaLS(NSURL* url, NSString* u) {
	id w = MSG(id, id, SEL)(NSClassFromString(@"LSApplicationWorkspace"), sel_getUid("defaultWorkspace"));
	NSError* err = nil;
	BOOL ok = MSG(BOOL, id, SEL, id, id, NSError**)(w, sel_getUid("openURL:withOptions:error:"), url, @{}, &err);
	fprintf(logf_, "openurl (ls) %s: %d %s\n", u.UTF8String, ok, err.description.UTF8String ?: ""); fflush(logf_);
}

// x86Sim: simctl's other app commands, as CoreSimulatorBridge does them inside a Mac's device. A request is one line
// "req <id> <json>" with "cmd"; the answer is one log line "result <id> <json>" (core openurl.rs waits for it).
//   launch     {bundle, args, env, stdout, stderr, waitForDebugger, terminate}: FBSOpenApplicationService with the
//              Bridge's debug options (__DebugOptions: __Arguments, __Environment, __StandardOutPath/__StandardErrorPath
//              for --console, __WaitForDebugger); terminate = terminate_running_process first. Answer: pid.
//   terminate  {bundle}: -[FBSSystemService terminateApplication:forReason:andReport:withDescription:completion:]
//   container  {bundle}: LSApplicationProxy bundleURL / dataContainerURL / groupContainerURLs (get_app_container)
//   listapps   {}: every installed app (LSApplicationWorkspace allInstalledApplications), as simctl listapps
//   push       {bundle, payload}: +[UNNotificationRequest requestWithIdentifier:pushPayload:bundleIdentifier:] added
//              through a UNUserNotificationCenter for that bundle (entitlement ...usernotifications.notification-simulator)
//   location   {lat, lon} or {clear}: CLSimulationManager (locationd's simulation interface)
//   privacy    {action: grant|revoke|reset, service, bundle}: simctl privacy (location: CLLocationManager's
//              authorization SPI to locationd; other services: TCC)
//   addmedia   {paths}: PHPhotoLibrary performChangesAndWait: creationRequestForAssetFrom{Image,Video}AtFileURL:
//   addcontact {given, family?, phone?, email?}: CNContactStore executeSaveRequest: (CNSaveRequest addContact:)
//   spawn      {path, args, env, stdout, stderr}: run a program in the device (simctl spawn), see spawnProgram
//   kill       {pid, signal}: signal a process in the device (default SIGKILL)
static NSString* home_;

static NSString* exceptionDesc(id ex) {
	if ([ex isKindOfClass:NSException.class]) {
		NSException* e = (NSException*)ex;
		return [NSString stringWithFormat:@"%@: %@", e.name ?: @"NSException", e.reason ?: @""];
	}
	return [ex description] ?: @"unknown exception";
}

static void answer(NSString* rid, NSDictionary* r) {
	NSData* j = nil;
	@try {
		j = [NSJSONSerialization dataWithJSONObject:r options:0 error:nil];
	} @catch (id ex) {
		NSDictionary* fb = @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"openurl JSON encode exception: %@", exceptionDesc(ex)] };
		j = [NSJSONSerialization dataWithJSONObject:fb options:0 error:nil];
	}
	fprintf(logf_, "result %s %s\n", rid.UTF8String, j ? (const char*)[[NSString alloc] initWithData:j encoding:NSUTF8StringEncoding].UTF8String : "{}");
	fflush(logf_);
}

static NSString* devPath(NSString* p) { return [p hasPrefix:@"/"] ? p : [home_ stringByAppendingPathComponent:p]; }

// x86Sim: CoreSimulator's side of Apple's CoreSimulatorBridge (host_support MIG): simctl's app commands, location
#include "bridge.m"

// Inputs 2: simctl spawn. {path, args, env, stdout, stderr}: posix_spawn in the device (this job's bootstrap, so the
// program reaches the device's services), stdout / stderr to those files (device paths, relative to the data
// directory); when it ends, "<stdout>.exit" gets its wait status. Answer: pid (at once: requests are handled one at a
// time). The program's entitlements come from its own __TEXT,__entitlements, as for any simulator binary.
// (tvOS / watchOS headers mark posix_spawn unavailable; libsystem has it in every simulator runtime)
#undef __API_UNAVAILABLE
#define __API_UNAVAILABLE(...)
#include <spawn.h>
#include <sys/wait.h>
extern char** environ;
static NSDictionary* spawnProgram(NSDictionary* q) {
	NSString* path = q[@"path"];
	if (![path isKindOfClass:NSString.class]) return @{ @"ok": @NO, @"error": @"no path" };
	path = devPath(path);
	NSMutableArray* argv = [NSMutableArray arrayWithObject:path];
	for (id a in q[@"args"]) [argv addObject:[a description]];
	NSMutableDictionary* env = [NSMutableDictionary new];
	for (char** e = environ; *e; e++) {
		NSString* s = @(*e); NSRange r = [s rangeOfString:@"="];
		if (r.location != NSNotFound) env[[s substringToIndex:r.location]] = [s substringFromIndex:r.location + 1];
	}
	// x86Sim: this job's OS_ACTIVITY_MODE=disable (every launchd job's here, mksimdevice) is not the program's: it
	// silences os_log's DT mode too, so a spawned xctest's NSLog / os_log / Logger lines went nowhere (Apple's
	// simctl spawn and Xcode's xctest launch have none)
	if ([env[@"OS_ACTIVITY_MODE"] isEqual:@"disable"]) [env removeObjectForKey:@"OS_ACTIVITY_MODE"];
	[env addEntriesFromDictionary:q[@"env"] ?: @{}];
	NSString* out = devPath(q[@"stdout"] ?: @"tmp/x86sim-spawn.out"), *err = devPath(q[@"stderr"] ?: q[@"stdout"] ?: @"tmp/x86sim-spawn.out");
	unlink([out stringByAppendingString:@".exit"].UTF8String);
	posix_spawn_file_actions_t fa;
	posix_spawn_file_actions_init(&fa);
	posix_spawn_file_actions_addopen(&fa, 0, "/dev/null", O_RDONLY, 0);
	posix_spawn_file_actions_addopen(&fa, 1, out.UTF8String, O_WRONLY | O_CREAT | O_TRUNC, 0644);
	if ([err isEqual:out]) posix_spawn_file_actions_adddup2(&fa, 1, 2);
	else posix_spawn_file_actions_addopen(&fa, 2, err.UTF8String, O_WRONLY | O_CREAT | O_TRUNC, 0644);
	size_t n = argv.count, m = env.count, i = 0;
	char** av = calloc(n + 1, sizeof(char*)); char** ev = calloc(m + 1, sizeof(char*));
	for (i = 0; i < n; i++) av[i] = strdup([argv[i] UTF8String]);
	i = 0;
	for (NSString* k in env) ev[i++] = strdup([NSString stringWithFormat:@"%@=%@", k, env[k]].UTF8String);
	pid_t pid = 0;
	int rc = posix_spawn(&pid, path.UTF8String, &fa, NULL, av, ev);
	posix_spawn_file_actions_destroy(&fa);
	for (i = 0; i < n; i++) free(av[i]);
	for (i = 0; i < m; i++) free(ev[i]);
	free(av); free(ev);
	if (rc) return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"posix_spawn %@: %s", path, strerror(rc)] };
	NSString* exitFile = [out stringByAppendingString:@".exit"];
	dispatch_async(dispatch_get_global_queue(0, 0), ^{
		int st = 0;
		while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
		[[NSString stringWithFormat:@"%d\n", st] writeToFile:exitFile atomically:YES encoding:NSUTF8StringEncoding error:nil];
	});
	return @{ @"ok": @YES, @"pid": @(pid) };
}

// x86Sim: simctl location, as CoreSimulatorBridge does it: CLSimulationManager (CoreLocation SPI) talks to locationd's
// com.apple.locationd.simulation service. q: {clear} | {lat, lon} | {points: [[lat, lon]...], speed, distance,
// interval} (simctl location start: interpolated between waypoints) | {scenario: name} (simctl location run) | {list}.
static NSArray* scenarioURLs(id m) {
	id a = MSG(id, id, SEL)(m, sel_getUid("availableScenarios"));
	return [a isKindOfClass:NSArray.class] ? a : @[];
}

static NSString* scenarioName(id m, id u) {
	NSString* n = [m respondsToSelector:sel_getUid("localizedNameForScenario:")] ? MSG(id, id, SEL, id)(m, sel_getUid("localizedNameForScenario:"), u) : nil;
	if (![n isKindOfClass:NSString.class] || !n.length) n = [[([u isKindOfClass:NSURL.class] ? [u path] : [u description]) lastPathComponent] stringByDeletingPathExtension];
	return n;
}

static id clSimMgr_;

static NSDictionary* location(NSDictionary* q) {
	// set / clear / list / run go to Apple's CoreSimulatorBridge as simctl location does (set_location_lat_lon,
	// clear_location, get_available_location_scenarios, set_location_scenario); a route of waypoints (start) is
	// still CLSimulationManager here
	if (!q[@"points"]) {
		NSDictionary* r = nil;
		if ([q[@"list"] boolValue]) {
			r = bridgeCall(@{ @"routine": @"get_available_location_scenarios", @"timeout": @25 });
			if (bridgeError(r)) return bridgeFail(r);
			NSMutableArray* names = [NSMutableArray array];
			for (id d in [r[@"objects"] firstObject]) if ([d isKindOfClass:NSDictionary.class] && d[@"name"]) [names addObject:d];
			return @{ @"ok": @YES, @"scenarios": names };
		}
		// Stop any active local CLSimulationManager waypoint simulation before clearing/overriding via CoreSimulatorBridge.
		if (clSimMgr_) {
			MSG(void, id, SEL)(clSimMgr_, sel_getUid("stopLocationSimulation"));
			MSG(void, id, SEL)(clSimMgr_, sel_getUid("clearSimulatedLocations"));
		}
		if ([q[@"clear"] boolValue]) r = bridgeCall(@{ @"routine": @"clear_location", @"timeout": @25 });
		else if (q[@"scenario"]) r = bridgeCall(@{ @"routine": @"set_location_scenario", @"strings": @[ q[@"scenario"] ], @"timeout": @25 });
		else r = bridgeCall(@{ @"routine": @"set_location_lat_lon", @"ints": @[ q[@"lat"] ?: @0, q[@"lon"] ?: @0 ], @"timeout": @25 });
		if (bridgeError(r)) return bridgeFail(r);
		return q[@"scenario"] ? @{ @"ok": @YES, @"scenario": q[@"scenario"] } : @{ @"ok": @YES };
	}
	dlopen("/System/Library/Frameworks/CoreLocation.framework/CoreLocation", RTLD_NOW);
	if (!clSimMgr_) clSimMgr_ = [NSClassFromString(@"CLSimulationManager") new];
	id m = clSimMgr_;
	if (!m) return @{ @"ok": @NO, @"error": @"no CLSimulationManager" };
	if ([q[@"list"] boolValue]) {
		NSMutableArray* names = [NSMutableArray new];
		for (id u in scenarioURLs(m)) [names addObject:scenarioName(m, u)];
		return @{ @"ok": @YES, @"scenarios": names };
	}
	MSG(void, id, SEL)(m, sel_getUid("stopLocationSimulation"));
	MSG(void, id, SEL)(m, sel_getUid("clearSimulatedLocations"));
	if ([q[@"clear"] boolValue]) return @{ @"ok": @YES };
	id (^loc)(double, double) = ^id(double lat, double lon) {
		return MSG(id, id, SEL, double, double)([NSClassFromString(@"CLLocation") alloc], sel_getUid("initWithLatitude:longitude:"), lat, lon);
	};
	if (q[@"scenario"]) {
		id found = nil;
		for (id u in scenarioURLs(m))
			if ([scenarioName(m, u) caseInsensitiveCompare:q[@"scenario"]] == NSOrderedSame) found = u;
		if (!found) return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"no scenario named %@ (location list)", q[@"scenario"]] };
		MSG(void, id, SEL, id)(m, sel_getUid("selectScenario:"), found);
		MSG(void, id, SEL)(m, sel_getUid("startLocationSimulation"));
		return @{ @"ok": @YES, @"scenario": scenarioName(m, found) };
	}
	NSArray* pts = q[@"points"] ?: @[ @[ q[@"lat"] ?: @0, q[@"lon"] ?: @0 ] ];
	for (NSArray* p in pts) MSG(void, id, SEL, id)(m, sel_getUid("appendSimulatedLocation:"), loc([p[0] doubleValue], [p[1] doubleValue]));
	if (pts.count == 1) {
		// one location: delivered every second and repeated (locationd's simulation controller only sends while it has
		// a next location to send)
		MSG(void, id, SEL, double)(m, sel_getUid("setLocationInterval:"), 1.0);
		MSG(void, id, SEL, unsigned long)(m, sel_getUid("setLocationRepeatBehavior:"), 1);
	} else {
		// waypoints (simctl location start): moved along at <speed> m/s (default 20), an update every <distance> m or
		// every <interval> s (default 1 s); stops at the last waypoint
		MSG(void, id, SEL, unsigned long)(m, sel_getUid("setLocationRepeatBehavior:"), 0);
		MSG(void, id, SEL, double)(m, sel_getUid("setLocationSpeed:"), q[@"speed"] ? [q[@"speed"] doubleValue] : 20.0);
		if (q[@"distance"]) MSG(void, id, SEL, double)(m, sel_getUid("setLocationDistance:"), [q[@"distance"] doubleValue]);
		else MSG(void, id, SEL, double)(m, sel_getUid("setLocationInterval:"), q[@"interval"] ? [q[@"interval"] doubleValue] : 1.0);
	}
	MSG(void, id, SEL)(m, sel_getUid("startLocationSimulation"));
	return @{ @"ok": @YES, @"points": @(pts.count) };
}

// x86Sim: simctl privacy, as CoreSimulatorBridge's privacy.m does it. q: {action: grant|revoke|reset, service, bundle}.
// location / location-always: +[CLLocationManager setAuthorizationStatusByType:forBundleIdentifier:] (locationd keeps
// it in clients.plist; entitlement com.apple.locationd.authorizeapplications); the TCC services (calendar, contacts,
// photos, microphone, motion, reminders, siri, ...): TCCAccessSetForBundleId / TCCAccessResetForBundleId (tccd;
// com.apple.private.tcc.manager). "all" applies the action to every service.
static NSDictionary* privacy(NSDictionary* q) {
	NSString *act = q[@"action"], *svc = q[@"service"], *bid = q[@"bundle"];
	BOOL grant = [act isEqual:@"grant"], reset = [act isEqual:@"reset"];
	if (!grant && !reset && ![act isEqual:@"revoke"]) return @{ @"ok": @NO, @"error": @"action: grant, revoke or reset" };
	if (!reset && ![bid isKindOfClass:NSString.class]) return @{ @"ok": @NO, @"error": @"grant / revoke need a bundle identifier" };
	NSDictionary* tcc = @{ @"calendar": @"kTCCServiceCalendar", @"calendar-add": @"kTCCServiceCalendar",
		@"contacts": @"kTCCServiceAddressBook", @"contacts-limited": @"kTCCServiceAddressBook",
		@"photos": @"kTCCServicePhotos", @"photos-add": @"kTCCServicePhotosAdd", @"media-library": @"kTCCServiceMediaLibrary",
		@"microphone": @"kTCCServiceMicrophone", @"motion": @"kTCCServiceMotion", @"reminders": @"kTCCServiceReminders",
		@"siri": @"kTCCServiceSiri", @"camera": @"kTCCServiceCamera", @"homekit": @"kTCCServiceWillow",
		@"passes": @"kTCCServicePKPassLibraryBackgroundAddPasses" };
	NSArray* svcs = [svc isEqual:@"all"] ? @[ @"location", @"calendar", @"contacts", @"photos", @"photos-add",
		@"media-library", @"microphone", @"motion", @"reminders", @"siri", @"camera", @"homekit" ] : @[ svc ?: @"" ];
	NSMutableArray* done = [NSMutableArray new];
	for (NSString* s in svcs) {
		if ([s isEqual:@"location"] || [s isEqual:@"location-always"]) {
			dlopen("/System/Library/Frameworks/CoreLocation.framework/CoreLocation", RTLD_NOW);
			Class cl = NSClassFromString(@"CLLocationManager");
			SEL set = sel_getUid("setAuthorizationStatusByType:forBundleIdentifier:");
			if (![cl respondsToSelector:set]) return @{ @"ok": @NO, @"error": @"no +[CLLocationManager setAuthorizationStatusByType:forBundleIdentifier:]" };
			// CLAuthorizationStatus: 0 not determined, 2 denied, 3 always, 4 when in use
			int st = reset ? 0 : !grant ? 2 : [s isEqual:@"location-always"] ? 3 : 4;
			if (bid) MSG(void, id, SEL, int, id)(cl, set, st, bid);
		} else if ([s isEqual:@"alarmkit"]) {
			// #549: AlarmKit authorization store in mobiletimerd (AuthorizationState: 0 not determined, 1 denied, 2 authorized).
			if (!bid) return @{ @"ok": @NO, @"error": @"alarmkit: reset needs a bundle identifier" };
			dlopen("/System/Library/Frameworks/AlarmKit.framework/AlarmKit", RTLD_NOW);
			NSError* e = nil;
			if (!MSG(BOOL, id, SEL, id, id, NSError**)([NSClassFromString(@"_TtC8AlarmKit18AlarmAuthorization") new], sel_getUid("setWithState:bundleID:error:"), @(reset ? 0 : grant ? 2 : 1), bid, &e))
				return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"AlarmKit refused %@: %@", bid, e] };
		} else if (tcc[s]) {
			void* h = dlopen("/System/Library/PrivateFrameworks/TCC.framework/TCC", RTLD_NOW);
			int (*setf)(CFStringRef, CFStringRef, Boolean) = h ? dlsym(h, "TCCAccessSetForBundleId") : NULL;
			int (*setOpts)(CFStringRef, CFStringRef, Boolean, CFDictionaryRef) = h ? dlsym(h, "TCCAccessSetForBundleIdWithOptions") : NULL;
			int (*resetf)(CFStringRef, CFStringRef) = h ? dlsym(h, "TCCAccessResetForBundleId") : NULL;
			int (*resetAll)(CFStringRef) = h ? dlsym(h, "TCCAccessReset") : NULL;
			if ((!setf && !setOpts) || !resetf || !resetAll) return @{ @"ok": @NO, @"error": @"no TCC SPI (TCCAccessSetForBundleId)" };
			CFStringRef k = (__bridge CFStringRef)tcc[s];
			int ok;
			if (reset) {
				ok = bid ? resetf(k, (__bridge CFStringRef)bid) : resetAll(k);
			} else if (setOpts) {
				// auth_value: 0 denied, 2 allowed (full access), 3 limited (contacts-limited),
				// 4 add/modify added (calendar-add -> EKAuthorizationStatusWriteOnly on iOS 17+). Passing auth_value
				// through TCCAccessSetForBundleIdWithOptions uses TCC's v2 SPI so versioned services (Photos,
				// Calendar, AddressBook) record auth_version=2, which PHPhotoLibrary/EKEventStore require on iOS 14+.
				int val = !grant ? 0 : [s isEqual:@"contacts-limited"] ? 3 : [s isEqual:@"calendar-add"] ? 4 : 2;
				ok = setOpts(k, (__bridge CFStringRef)bid, grant, (__bridge CFDictionaryRef)@{ @"auth_value": @(val) });
			} else {
				ok = setf(k, (__bridge CFStringRef)bid, grant);
			}
			if (!ok && !reset) return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"TCC refused %@ for %@", tcc[s], bid] };
		} else {
			return @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"unknown service %@", s] };
		}
		[done addObject:s];
	}
	return @{ @"ok": @YES, @"services": done };
}

static NSDictionary* xpcPing(NSString* name) {
	// (marked unavailable in the iOS SDK; present in libxpc)
	xpc_connection_t (*create)(const char*, dispatch_queue_t, uint64_t) = dlsym(RTLD_DEFAULT, "xpc_connection_create_mach_service");
	xpc_connection_t c = create(name.UTF8String, NULL, 0);
	xpc_connection_set_event_handler(c, ^(xpc_object_t e) { (void)e; });
	xpc_connection_resume(c);
	xpc_object_t m = xpc_dictionary_create(NULL, NULL, 0);
	xpc_dictionary_set_string(m, "x86sim", "ping");
	dispatch_semaphore_t done = dispatch_semaphore_create(0);
	NSObject* lock = [NSObject new];
	__block NSString* r = @"no reply in 5 s";
	__block BOOL timedOut = NO;
	xpc_connection_send_message_with_reply(c, m, dispatch_get_global_queue(0, 0), ^(xpc_object_t rep) {
		char* d = xpc_copy_description(rep);
		NSString* desc = d ? @(d) : @"";
		free(d);
		@synchronized (lock) {
			if (!timedOut) r = desc;
		}
		dispatch_semaphore_signal(done);
	});
	if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
		@synchronized (lock) { timedOut = YES; }
	}
	xpc_connection_cancel(c);
	NSString* replyCopy = nil;
	@synchronized (lock) { replyCopy = [r copy]; }
	return @{ @"ok": @YES, @"reply": replyCopy ?: @"no reply in 5 s" };
}

static NSDictionary* addMedia(NSArray* paths) {
	dlopen("/System/Library/Frameworks/Photos.framework/Photos", RTLD_NOW);
	id lib = MSG(id, id, SEL)(NSClassFromString(@"PHPhotoLibrary"), sel_getUid("sharedPhotoLibrary"));
	Class cr = NSClassFromString(@"PHAssetChangeRequest");
	NSMutableArray* bad = [NSMutableArray new];
	NSError* err = nil;
	BOOL ok = MSG(BOOL, id, SEL, id, NSError**)(lib, sel_getUid("performChangesAndWait:error:"), ^{
		for (NSString* p in paths) {
			NSURL* u = [NSURL fileURLWithPath:devPath(p)];
			NSString* e = u.pathExtension.lowercaseString;
			BOOL video = [@[ @"mov", @"mp4", @"m4v" ] containsObject:e];
			id r = MSG(id, id, SEL, id)(cr, sel_getUid(video ? "creationRequestForAssetFromVideoAtFileURL:" : "creationRequestForAssetFromImageAtFileURL:"), u);
			if (!r) [bad addObject:p];
		}
	}, &err);
	if (!ok || bad.count) return @{ @"ok": @NO, @"error": err.description ?: @"", @"failed": bad };
	return @{ @"ok": @YES, @"added": @(paths.count) };
}

static NSDictionary* addContact(NSDictionary* q) {
	NSString* given = [q[@"given"] isKindOfClass:NSString.class] ? q[@"given"] : @"";
	NSString* family = [q[@"family"] isKindOfClass:NSString.class] ? q[@"family"] : @"";
	NSString* phone = [q[@"phone"] isKindOfClass:NSString.class] ? q[@"phone"] : @"";
	NSString* email = [q[@"email"] isKindOfClass:NSString.class] ? q[@"email"] : @"";
	if (!given.length && !family.length) return @{ @"ok": @NO, @"error": @"given or family name required" };
	dlopen("/System/Library/Frameworks/Contacts.framework/Contacts", RTLD_NOW);
	Class storeCls = NSClassFromString(@"CNContactStore");
	Class contactCls = NSClassFromString(@"CNMutableContact");
	Class saveCls = NSClassFromString(@"CNSaveRequest");
	Class lvCls = NSClassFromString(@"CNLabeledValue");
	Class phoneCls = NSClassFromString(@"CNPhoneNumber");
	if (!storeCls || !contactCls || !saveCls) return @{ @"ok": @NO, @"error": @"Contacts.framework unavailable" };
	id c = [contactCls new];
	if (given.length) MSG(void, id, SEL, id)(c, sel_getUid("setGivenName:"), given);
	if (family.length) MSG(void, id, SEL, id)(c, sel_getUid("setFamilyName:"), family);
	if (phone.length && lvCls && phoneCls) {
		id pn = MSG(id, id, SEL, id)(phoneCls, sel_getUid("phoneNumberWithStringValue:"), phone);
		if (pn) {
			id lv = MSG(id, id, SEL, id, id)(lvCls, sel_getUid("labeledValueWithLabel:value:"), @"_$!<Mobile>!$_", pn);
			if (lv) MSG(void, id, SEL, id)(c, sel_getUid("setPhoneNumbers:"), @[ lv ]);
		}
	}
	if (email.length && lvCls) {
		id lv = MSG(id, id, SEL, id, id)(lvCls, sel_getUid("labeledValueWithLabel:value:"), @"_$!<Home>!$_", email);
		if (lv) MSG(void, id, SEL, id)(c, sel_getUid("setEmailAddresses:"), @[ lv ]);
	}
	id req = [saveCls new];
	MSG(void, id, SEL, id, id)(req, sel_getUid("addContact:toContainerWithIdentifier:"), c, nil);
	id store = [storeCls new];
	NSError* err = nil;
	BOOL ok = MSG(BOOL, id, SEL, id, NSError**)(store, sel_getUid("executeSaveRequest:error:"), req, &err);
	if (!ok) return @{ @"ok": @NO, @"error": err.description ?: @"executeSaveRequest failed" };
	NSString* ident = MSG(id, id, SEL)(c, sel_getUid("identifier"));
	return @{ @"ok": @YES, @"identifier": [ident isKindOfClass:NSString.class] ? ident : @"" };
}

// x86Sim: simctl ui / status_bar / pbcopy / pbpaste / keychain, language (cli/libexec/devctl.py)
#include "devctl.m"

static void request(NSString* rest) {
	NSRange sp = [rest rangeOfString:@" "];
	if (sp.location == NSNotFound) return;
	NSString* rid = [rest substringToIndex:sp.location];
	NSData* j = [[rest substringFromIndex:sp.location + 1] dataUsingEncoding:NSUTF8StringEncoding];
	NSDictionary* q = [NSJSONSerialization JSONObjectWithData:j options:0 error:nil];
	if (![q isKindOfClass:NSDictionary.class]) { answer(rid, @{ @"ok": @NO, @"error": @"bad request" }); return; }
	NSString* c = q[@"cmd"];
	NSDictionary* r = nil;
	@try {
		if ([c isEqual:@"launch"]) r = bridgeLaunch(q);
		else if ([c isEqual:@"terminate"]) r = bridgeTerminate(q[@"bundle"]);
		else if ([c isEqual:@"install"]) r = bridgeInstallReq(q[@"path"]);
		else if ([c isEqual:@"uninstall"]) r = bridgeUninstallReq(q[@"bundle"]);
		else if ([c isEqual:@"container"]) r = bridgeContainer(q[@"bundle"]);
		else if ([c isEqual:@"listapps"]) r = bridgeListApps();
		else if ([c isEqual:@"push"]) r = bridgePush(q[@"bundle"], q[@"payload"]);
		else if ([c isEqual:@"location"]) r = location(q);
		else if ([c isEqual:@"privacy"]) r = privacy(q);
		else if ([c isEqual:@"xpcping"]) r = xpcPing(q[@"service"]);
		else if ([c isEqual:@"addmedia"]) r = addMedia(q[@"paths"]);
		else if ([c isEqual:@"addcontact"]) r = addContact(q);
		else if ([c isEqual:@"spawn"]) r = spawnProgram(q);
		else if ([c isEqual:@"bridge"]) r = bridgeCall(q);
		else if ([c isEqual:@"kill"]) {   // x86Sim: {pid, signal}: a test process past its time allowance (x86sim test)
			int pid = [q[@"pid"] intValue], sig = q[@"signal"] ? [q[@"signal"] intValue] : SIGKILL;
			r = pid > 1 && kill(pid, sig) == 0 ? @{ @"ok": @YES } :
			    @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"kill %d: %s", pid, strerror(errno)] };
		}
		else if ((r = devctlRequest(c, q))) {}
		else r = @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"unknown cmd %@", c] };
	} @catch (id ex) {
		r = @{ @"ok": @NO, @"error": [NSString stringWithFormat:@"openurl exception in %@: %@", c ?: @"?", exceptionDesc(ex)] };
	}
	answer(rid, r ?: @{ @"ok": @NO, @"error": @"empty response" });
}

// x86Sim: a Linux system call (Darling processes are Linux processes): under libarm64jit, "svc #0xfffe" is one, with
// x8 = the x86_64 syscall number (as in simfb)
static long linux_syscall3(long n, long a, long b, long c) {
	register long x0 __asm__("x0") = a, x1 __asm__("x1") = b, x2 __asm__("x2") = c;
	register long x8 __asm__("x8") = n;
	__asm__ volatile("svc #0xfffe" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x8) : "memory");
	return x0;
}

static _Atomic BOOL wake;
static _Atomic BOOL watch_alive;
static CFRunLoopRef main_rl_;
static CFRunLoopSourceRef wake_src_;

// Strictly signals wake without draining requests: offMain/uiSettings pump NSDefaultRunLoopMode while an active
// request is in flight, so draining inside this callback would cause re-entrant request execution.
static void wakePerform(void* info) {
	(void)info;
	atomic_store(&wake, YES);
}

// x86Sim (RAM 2): what is on screen, for x86sim-ctl jetsam. RunningBoard never backgrounds or suspends an app
// that keeps a background mode (Maps: its darwin role stays UI_FOCAL at the home screen), so the Linux side can't tell
// it left the screen; FrontBoard can. A request is <data>/tmp/x86sim-frontmost.req (its own file, so it never races
// the openurl trigger), optionally with Darling pids, one per line; the answer <data>/tmp/x86sim-frontmost (written
// .new, then renamed):
//   line 1        SBSCopyFrontmostApplicationDisplayIdentifier (empty: nil, "?": not found). It answers nil for every
//                 app here (also with Maps on screen), so jetsam no longer uses it; kept for diagnosis.
//   (An FBSDisplayLayoutMonitor was tried too: it delivered one nil layout and nothing after it; not kept.)
//   pid <pid> <visible> <task state>   per requested pid: RunningBoard's state (RBSProcessHandle currentState):
//                 visible = 1 with the com.apple.frontboard.visibility endowment (FrontBoard shows the process),
//                 0 without, -1 unknown; task state RBSTaskState (-1 unknown); scenes (RAM 4): visibility
//                 endowments of a UIScene FrontBoard shows (0 = left at the home screen), -1 unknown.
//   "dump <pid> <bundle id>" lines (diagnosis): RunningBoard's full state and BKSApplicationStateMonitor's.
static void dumpState(NSString* arg, NSMutableString* o) {
	NSArray* f = [arg componentsSeparatedByString:@" "];
	int pid = [f[0] intValue];
	NSString* bid = f.count > 1 ? f[1] : nil;
	dlopen("/System/Library/PrivateFrameworks/BackBoardServices.framework/BackBoardServices", RTLD_NOW);
	Class idc = NSClassFromString(@"RBSProcessIdentifier"), hc = NSClassFromString(@"RBSProcessHandle");
	id ident = MSG(id, id, SEL, int)(idc, sel_getUid("identifierWithPid:"), pid);
	id h = ident ? MSG(id, id, SEL, id, id*)(hc, sel_getUid("handleForIdentifier:error:"), ident, NULL) : nil;
	id st = h ? MSG(id, id, SEL)(h, sel_getUid("currentState")) : nil;
	[o appendFormat:@"dump %d state %@\n", pid, [st debugDescription]];
	Class mc = NSClassFromString(@"BKSApplicationStateMonitor");
	if (mc && bid) {
		static id mon;
		if (!mon) mon = MSG(id, id, SEL)(MSG(id, id, SEL)(mc, sel_getUid("alloc")), sel_getUid("init"));
		unsigned st2 = MSG(unsigned, id, SEL, id)(mon, sel_getUid("applicationStateForApplication:"), bid);
		id info = [mon respondsToSelector:sel_getUid("applicationInfoForApplication:")] ?
			MSG(id, id, SEL, id)(mon, sel_getUid("applicationInfoForApplication:"), bid) : nil;
		[o appendFormat:@"dump %d bks %u %@\n", pid, st2, info];
	}
}

static void frontmost(NSString* home, NSString* req) {
	static BOOL loaded;
	if (!loaded) {
		loaded = YES;
		dlopen("/System/Library/PrivateFrameworks/RunningBoardServices.framework/RunningBoardServices", RTLD_NOW);
	}
	// Line 1 stays empty: SBSCopyFrontmostApplicationDisplayIdentifier always returned nil here and jetsam relies on
	// RunningBoard pid/scene visibility below; skipping the synchronous SpringBoard IPC prevents head-of-line stalls (issue #89).
	NSMutableString* o = [NSMutableString stringWithString:@"\n"];
	@try {
		Class idc = NSClassFromString(@"RBSProcessIdentifier"), hc = NSClassFromString(@"RBSProcessHandle");
		for (NSString* line in [req componentsSeparatedByString:@"\n"]) {
			if ([line hasPrefix:@"dump "]) { dumpState([line substringFromIndex:5], o); continue; }
			int pid = line.intValue;
			if (pid <= 0) continue;
			long vis = -1, task = -1, scenes = -1;
			id ident = idc ? MSG(id, id, SEL, int)(idc, sel_getUid("identifierWithPid:"), pid) : nil;
			id h = ident ? MSG(id, id, SEL, id, id*)(hc, sel_getUid("handleForIdentifier:error:"), ident, NULL) : nil;
			id st = h ? MSG(id, id, SEL)(h, sel_getUid("currentState")) : nil;
			if (st) {
				NSSet* en = MSG(id, id, SEL)(st, sel_getUid("endowmentNamespaces"));
				vis = [en containsObject:@"com.apple.frontboard.visibility"] ? 1 : 0;
				task = (long)MSG(unsigned char, id, SEL)(st, sel_getUid("taskState"));
				// RAM 4: the visibility endowments FrontBoard gives per UIScene it shows (env "UIScene:<workspace>/<scene id>").
				// An app left at the home screen keeps the env-less visibility endowment, its role, BKS state 8 and
				// "frontmost", but loses its scene's endowment: the one signal here that it went off screen.
				scenes = 0;
				for (id info in MSG(id, id, SEL)(st, sel_getUid("endowmentInfos"))) {
					NSString* ns = [info respondsToSelector:sel_getUid("endowmentNamespace")] ? MSG(id, id, SEL)(info, sel_getUid("endowmentNamespace")) : nil;
					NSString* env = [info respondsToSelector:sel_getUid("environment")] ? MSG(id, id, SEL)(info, sel_getUid("environment")) : nil;
					if ([ns isEqual:@"com.apple.frontboard.visibility"] && [env isKindOfClass:NSString.class] && [env hasPrefix:@"UIScene:"])
						scenes++;
				}
			}
			[o appendFormat:@"pid %d %ld %ld %ld\n", pid, vis, task, scenes];
		}
	} @catch (id ex) {
		fprintf(logf_, "openurl frontmost exception: %s\n", exceptionDesc(ex).UTF8String);
		fflush(logf_);
	}
	NSString* out = [home stringByAppendingString:@"/tmp/x86sim-frontmost"];
	NSString* tmp = [out stringByAppendingString:@".new"];
	[o writeToFile:tmp atomically:NO encoding:NSUTF8StringEncoding error:nil];
	rename(tmp.UTF8String, out.UTF8String);
}

// x86Sim: waits for the request file to be renamed into place (see main)
static void* watchThread(void* arg) {
	long ifd = (long)arg;
	char buf[4096];
	int consecutive_errs = 0;
	for (;;) {
		long r = linux_syscall3(0 /* read */, ifd, (long)buf, sizeof(buf));
		if (r < 0) {
			// arm64jit svc #0xfffe wraps glibc syscall(), which returns -1 on EINTR as well as hard errors.
			// Tolerate bounded transient errors (e.g. thread-suspend/SIGCHLD EINTR) before dropping to 0.3 s poll.
			if (r == -4 /* raw -EINTR */)
				continue;
			if (++consecutive_errs < 8) {
				usleep(50000);
				continue;
			}
			linux_syscall3(3 /* close */, ifd, 0, 0);
			atomic_store(&watch_alive, NO);
			return NULL;
		}
		if (r == 0) {
			linux_syscall3(3 /* close */, ifd, 0, 0);
			atomic_store(&watch_alive, NO);
			return NULL;
		}
		consecutive_errs = 0;
		atomic_store(&wake, YES);
		CFRunLoopSourceSignal(wake_src_);
		CFRunLoopWakeUp(main_rl_);
	}
}

int main(void) {
	signal(SIGPIPE, SIG_IGN);
	@autoreleasepool {
		NSString* home = @(getenv("HOME") ?: "/private/var/tmp");
		home_ = home;
		// x86Sim: diagnosis: this process's os_log into var/log/oslog.openurl.<pid>.log through libsimshim, when <data>/tmp/x86sim-openurl.oslog exists
		if (access([home stringByAppendingString:@"/tmp/x86sim-openurl.oslog"].UTF8String, F_OK) == 0) {
			setenv("X86SIM_OSLOG", "all", 1);
			setenv("X86SIM_OSLOG_DIR", [home stringByAppendingString:@"/var/log"].UTF8String, 1);
		}
		logf_ = fopen([home stringByAppendingString:@"/var/log/x86sim-openurl.log"].UTF8String, "a");
		if (logf_) fcntl(fileno(logf_), F_SETFD, FD_CLOEXEC);
		else logf_ = stderr;
		dlopen("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices", RTLD_NOW);
		dlopen("/System/Library/Frameworks/MobileCoreServices.framework/MobileCoreServices", RTLD_NOW);
		fprintf(logf_, "openurl: ready\n"); fflush(logf_);
		const char* path = [home stringByAppendingString:@"/tmp/x86sim-openurl"].UTF8String;
		NSString* freq = [home stringByAppendingString:@"/tmp/x86sim-frontmost.req"];
		NSString* freqClaim = [home stringByAppendingString:@"/tmp/x86sim-frontmost.req.active"];
		NSString* qClaim = [home stringByAppendingString:@"/tmp/x86sim-openurl.active"];
		unlink(freqClaim.UTF8String);
		unlink(qClaim.UTF8String);
		// x86Sim: wait for the request file instead of polling it every 0.3 s (~40 wakeups a second at idle, and up to
		// 0.3 s added to every `x86sim app`). The writers rename x86sim-openurl.new over it: a Linux inotify watch on the
		// directory (IN_MOVED_TO/IN_CLOSE_WRITE; Darling processes make Linux syscalls directly, as simfb's futex does)
		// wakes a non-reentrant CFRunLoopSourceRef on the main run loop. (A DISPATCH_SOURCE_TYPE_VNODE on the directory
		// never registered under Darling's libkqueue.) The run loop still runs between requests (CoreLocation delivers
		// on the main queue); a 5 s poll stays as a fallback, 0.3 s if the watch can't be set up.

		int dirfd = open([home stringByAppendingString:@"/tmp"].UTF8String, O_RDONLY | O_CLOEXEC);
		long ifd = dirfd >= 0 ? linux_syscall3(294 /* inotify_init1 */, 02000000 /* IN_CLOEXEC; blocking: watchThread reads it */, 0, 0) : -1;
		if (ifd >= 0) {
			char fdpath[64];
			snprintf(fdpath, sizeof(fdpath), "/proc/self/fd/%d", dirfd);
			if (linux_syscall3(254 /* inotify_add_watch */, ifd, (long)fdpath, 0x80 | 0x8 /* IN_MOVED_TO|IN_CLOSE_WRITE */) < 0) {
				linux_syscall3(3 /* close */, ifd, 0, 0);
				ifd = -1;
			}
		}
		if (dirfd >= 0) close(dirfd);
		if (ifd >= 0) {
			// Register the CFRunLoopSource BEFORE spawning watchThread so main_rl_ and wake_src_ are live before any event.
			main_rl_ = CFRunLoopGetMain();
			CFRunLoopSourceContext sctx = { 0 };
			sctx.perform = wakePerform;
			wake_src_ = CFRunLoopSourceCreate(NULL, 0, &sctx);
			CFRunLoopAddSource(main_rl_, wake_src_, kCFRunLoopDefaultMode);
			atomic_store(&watch_alive, YES);
			pthread_t th;
			if (pthread_create(&th, NULL, watchThread, (void*)ifd) == 0) {
				pthread_detach(th);
				fprintf(logf_, "openurl: watching %s/tmp (inotify)\n", home.UTF8String); fflush(logf_);
			} else {
				atomic_store(&watch_alive, NO);
				CFRunLoopRemoveSource(main_rl_, wake_src_, kCFRunLoopDefaultMode);
				CFRelease(wake_src_);
				wake_src_ = NULL;
				linux_syscall3(3 /* close */, ifd, 0, 0);
				ifd = -1;
			}
		}
		for (;;) {
			@autoreleasepool {
				if (!atomic_load(&wake))
					[[NSRunLoop currentRunLoop] runMode:NSDefaultRunLoopMode
						beforeDate:[NSDate dateWithTimeIntervalSinceNow:atomic_load(&watch_alive) ? 5.0 : 0.3]];
				// Clear wake BEFORE claiming files so any arrival during/after claim triggers an immediate re-check.
				atomic_store(&wake, NO);
				// Drain foreground CLI/simctl requests BEFORE periodic jetsam frontmost queries (issue #89).
				if (rename(path, qClaim.UTF8String) == 0) {
					NSString* s = [NSString stringWithContentsOfFile:qClaim encoding:NSUTF8StringEncoding error:nil];
					unlink(qClaim.UTF8String);
					if (!s) {
						fprintf(logf_, "openurl: dropped unreadable/non-UTF-8 queue file\n"); fflush(logf_);
					} else {
						for (NSString* line in [s componentsSeparatedByString:@"\n"]) {
							NSString* u = [line stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
							if ([u hasPrefix:@"req "]) { request([u substringFromIndex:4]); continue; }
							// "app <bundle id>[\t<arg>...]": launch (arguments tab-separated)
							if ([u hasPrefix:@"app "]) {
								@try {
									NSArray* f = [[u substringFromIndex:4] componentsSeparatedByString:@"\t"];
									NSString* bid = [f[0] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
									NSDictionary* r = bridgeLaunch(@{ @"bundle": bid, @"args": [f subarrayWithRange:NSMakeRange(1, f.count - 1)] });
									fprintf(logf_, "openurl %s -> %s: %s\n", bid.UTF8String, bid.UTF8String, [r[@"ok"] boolValue] ? "ok" : [r[@"error"] description].UTF8String);
									fflush(logf_);
								} @catch (id ex) {
									fprintf(logf_, "openurl app exception: %s\n", exceptionDesc(ex).UTF8String);
									fflush(logf_);
								}
								continue;
							}
							// "install <path>" (absolute, or relative to the device's data directory), "uninstall <bundle id>"
							if ([u hasPrefix:@"install "]) {
								NSString* raw = [[u substringFromIndex:8] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
								@try {
									bridgeInstall(raw);
								} @catch (id ex) {
									fprintf(logf_, "install %s (?): failed exception %s\n", devPath(raw).UTF8String, flattenLine(exceptionDesc(ex)).UTF8String);
									fflush(logf_);
								}
								continue;
							}
							if ([u hasPrefix:@"uninstall "]) {
								NSString* bid = [[u substringFromIndex:10] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
								@try {
									bridgeUninstall(bid);
								} @catch (id ex) {
									fprintf(logf_, "uninstall %s: failed exception %s\n", bid.UTF8String, flattenLine(exceptionDesc(ex)).UTF8String);
									fflush(logf_);
								}
								continue;
							}
							BOOL ls = [u hasPrefix:@"ls "];
							if (ls) u = [[u substringFromIndex:3] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
							if (!u.length) continue;
							NSURL* url = [NSURL URLWithString:u];
							if (!url) { fprintf(logf_, "openurl %s: not a URL\n", u.UTF8String); fflush(logf_); continue; }
							@try {
								if (ls) openViaLS(url, u); else bridgeOpenURL(u);
							} @catch (id ex) {
								fprintf(logf_, "openurl %s: error exception %s\n", u.UTF8String, exceptionDesc(ex).UTF8String);
								fflush(logf_);
							}
						}
					}
				}
				if (rename(freq.UTF8String, freqClaim.UTF8String) == 0) {
					NSString* fr = [NSString stringWithContentsOfFile:freqClaim encoding:NSUTF8StringEncoding error:nil];
					unlink(freqClaim.UTF8String);
					frontmost(home, fr ?: @"");
				}
			}
		}
	}
}
