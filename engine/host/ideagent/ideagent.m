// Prototype: Xcode's side of testmanagerd's IDE link, inside the phone, with Apple's own DTX and XCTest classes.
//   ideagent <testmanagerd unix socket> <session UUID> <XCTestCore path> <xctestconfiguration> --pidfile <file>
// Opens the session and control connections as Xcode does, logs every message testmanagerd / the runner sends (one
// line each on stdout, and as JSON in $IDEAGENT_EVENTS), authorizes the runner whose pid the caller writes to <file>,
// answers _XCT_testRunnerReadyWithCapabilities: with the configuration, starts the test plan, exits when it ends.
#import <Foundation/Foundation.h>
#import <objc/runtime.h>
#import <objc/message.h>
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <stdatomic.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void say(NSString *fmt, ...) {
	va_list ap;
	va_start(ap, fmt);
	NSString *s = [[NSString alloc] initWithFormat:fmt arguments:ap];
	va_end(ap);
	printf("%s\n", s.UTF8String);
	fflush(stdout);
}

static int connect_unix(const char *path) {
	int fd = socket(AF_UNIX, SOCK_STREAM, 0);
	struct sockaddr_un a = {0};
	a.sun_family = AF_UNIX;
	strlcpy(a.sun_path, path, sizeof a.sun_path);
	if (connect(fd, (struct sockaddr *)&a, sizeof a) < 0) {
		perror("connect");
		exit(1);
	}
	return fd;
}

static struct objc_method_description find_method(Protocol *p, SEL sel) {
	for (int req = 1; req >= 0; req--) {
		struct objc_method_description d = protocol_getMethodDescription(p, sel, req, YES);
		if (d.name)
			return d;
	}
	unsigned n = 0;
	Protocol *__unsafe_unretained *sub = protocol_copyProtocolList(p, &n);
	for (unsigned i = 0; i < n; i++) {
		struct objc_method_description d = find_method(sub[i], sel);
		if (d.name) {
			free(sub);
			return d;
		}
	}
	free(sub);
	return (struct objc_method_description){0};
}

// ---- each message as one JSON line in $IDEAGENT_EVENTS: {"t", "from", "sel", "args": [...]}
static id kv(id o, NSString *k) {
	@try { return [o valueForKey:k]; } @catch (id e) { return nil; }
}

static id jsonable(id o, int depth) {
	if (!o || o == [NSNull null] || depth > 8)
		return [NSNull null];
	if ([o isKindOfClass:[NSString class]] || [o isKindOfClass:[NSNumber class]])
		return o;
	if ([o isKindOfClass:[NSDate class]])
		return @{@"date": @([(NSDate *)o timeIntervalSince1970])};
	if ([o isKindOfClass:[NSUUID class]])
		return [(NSUUID *)o UUIDString];
	if ([o isKindOfClass:[NSURL class]])
		return @{@"url": [(NSURL *)o absoluteString]};
	if ([o isKindOfClass:[NSData class]]) {
		NSString *t = [[NSString alloc] initWithData:o encoding:NSUTF8StringEncoding];
		return t ? @{@"text": t} : @{@"base64": [(NSData *)o base64EncodedStringWithOptions:0]};
	}
	if ([o isKindOfClass:[NSArray class]] || [o isKindOfClass:[NSSet class]] || [o isKindOfClass:[NSOrderedSet class]]) {
		NSMutableArray *a = [NSMutableArray array];
		for (id x in o)
			[a addObject:jsonable(x, depth + 1)];
		return a;
	}
	if ([o isKindOfClass:[NSDictionary class]]) {
		NSMutableDictionary *d = [NSMutableDictionary dictionary];
		for (id k in o)
			d[[k description]] = jsonable(o[k], depth + 1);
		return d;
	}
	NSString *cls = NSStringFromClass([o class]);
	NSMutableDictionary *d = [NSMutableDictionary dictionaryWithObject:cls forKey:@"class"];
	if ([cls containsString:@"TestIdentifier"]) {
		d[@"components"] = jsonable(kv(o, @"components"), depth + 1);
		// (not every identifier class has it: a class identifier's KVC lookup throws)
		if ([o respondsToSelector:NSSelectorFromString(@"stringRepresentation")])
			d[@"string"] = jsonable(kv(o, @"stringRepresentation"), depth + 1);
	} else if ([o isKindOfClass:NSClassFromString(@"XCTIssue")]) {   // (XCTMutableIssue too)
		for (NSString *k in @[@"type", @"compactDescription", @"detailedDescription", @"isDecided"])
			d[k] = jsonable(kv(o, k), depth + 1);
		id loc = kv(kv(o, @"sourceCodeContext"), @"location");
		if (loc)
			d[@"location"] = @{@"file": jsonable(kv(kv(loc, @"fileURL"), @"path"), depth + 1),
			                   @"line": jsonable(kv(loc, @"lineNumber"), depth + 1)};
		// the call stack (XCTSourceCodeFrame: its address and, when XCTest found it in-process, its symbol): the IDE
		// symbolicates what XCTest could not (Xcode: from the dSYMs)
		NSMutableArray *frames = [NSMutableArray array];
		for (id fr in (NSArray *)kv(kv(o, @"sourceCodeContext"), @"callStack") ?: @[]) {
			if (frames.count >= 64)
				break;
			id si = kv(fr, @"symbolInfo"), sl = kv(si, @"location");
			[frames addObject:@{@"address": jsonable(kv(fr, @"address"), depth + 1),
			                    @"image": jsonable(kv(si, @"imageName"), depth + 1),
			                    @"symbol": jsonable(kv(si, @"symbolName"), depth + 1),
			                    @"file": jsonable(kv(kv(sl, @"fileURL"), @"path"), depth + 1),
			                    @"line": jsonable(kv(sl, @"lineNumber"), depth + 1)}];
		}
		if (frames.count)
			d[@"callStack"] = frames;
		NSError *err = kv(o, @"associatedError");
		if (err) {
			NSMutableDictionary *ui = [NSMutableDictionary dictionary];
			for (id k in err.userInfo)
				ui[[k description]] = [err.userInfo[k] description] ?: @"";
			d[@"error"] = @{@"domain": err.domain ?: @"", @"code": @(err.code), @"userInfo": ui};
		}
		d[@"attachments"] = jsonable(kv(o, @"attachments"), depth + 1);
	} else if ([o isKindOfClass:NSClassFromString(@"XCTExpectedFailure")]) {
		d[@"failureReason"] = jsonable(kv(o, @"failureReason"), depth + 1);
		d[@"issue"] = jsonable(kv(o, @"issue"), depth + 1);
	} else if ([o isKindOfClass:NSClassFromString(@"XCActivityRecord")] || [cls containsString:@"ActivityRecord"]) {
		for (NSString *k in @[@"title", @"activityType", @"uuid", @"parentID", @"start", @"finish", @"attachments"])
			d[k] = jsonable(kv(o, k), depth + 1);
	} else if ([o isKindOfClass:NSClassFromString(@"XCTAttachment")] || [cls containsString:@"Attachment"]) {
		// #414: avoid 6 KVC exceptions per pending XCTAttachmentFutureMetadata placeholder during UI tests.
		BOOL pending = [cls isEqualToString:@"XCTAttachmentFutureMetadata"];
		for (NSString *k in @[@"name", @"uniformTypeIdentifier", @"lifetime", @"timestamp", @"userInfo", @"payload"]) {
			id value = pending && ![o respondsToSelector:NSSelectorFromString(k)] ? nil : kv(o, k);
			d[k] = jsonable(value, depth + 1);
		}
	} else {
		d[@"description"] = [o description] ?: @"";
	}
	return d;
}

static void event(NSString *from, SEL sel, NSArray *args) {
	static FILE *f;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		const char *p = getenv("IDEAGENT_EVENTS");
		f = p ? fopen(p, "a") : NULL;
	});
	if (!f)
		return;
	NSDictionary *e = @{@"t": @([[NSDate date] timeIntervalSince1970]), @"from": from, @"sel": NSStringFromSelector(sel),
	                    @"args": args};
	NSData *j = [NSJSONSerialization dataWithJSONObject:e options:0 error:NULL];
	if (!j)
		return;
	@synchronized ([NSNull null]) {
		fwrite(j.bytes, 1, j.length, f);
		fputc('\n', f);
		fflush(f);
	}
}

// An app the UI tests launch, as Xcode does it for XCUIApplication (XCUIXcodeApplicationManaging): the caller
// (x86sim test) launches it. A request <dir>/<kind>-<n>.json ($IDEAGENT_LAUNCH: a device path), its answer in
// <dir>/<kind>-<n>.done (the app's pid; 0: failed). The pid is the launch's token.
static long host_request(NSString *kind, NSDictionary *req) {
	static long n;
	static NSObject *lock;
	static dispatch_once_t once;
	dispatch_once(&once, ^{ lock = [NSObject new]; });
	long k;
	@synchronized (lock) { k = ++n; }
	const char *d = getenv("IDEAGENT_LAUNCH");
	if (!d)
		return 0;
	NSString *base = [@(d) stringByAppendingPathComponent:[NSString stringWithFormat:@"%@-%ld", kind, k]];
	NSData *j = [NSJSONSerialization dataWithJSONObject:req options:0 error:NULL];
	NSString *tmp = [base stringByAppendingString:@".tmp"];
	if (!j || ![j writeToFile:tmp atomically:NO] ||
	    rename(tmp.fileSystemRepresentation, [base stringByAppendingString:@".json"].fileSystemRepresentation))
		return 0;
	NSString *done = [base stringByAppendingString:@".done"];
	for (int i = 0; i < 1200; i++) {   // (2 min: a cold launch under load)
		NSString *s = [NSString stringWithContentsOfFile:done encoding:NSUTF8StringEncoding error:NULL];
		if (s)
			return s.integerValue;
		usleep(100000);
	}
	say(@"%@-%ld: no answer", kind, k);
	return 0;
}

static NSMutableArray *answers;   // (what the agent answered: kept alive for DTX)
static void drive_queue(id runner, id config);

// every message of a protocol, logged; the answers the session needs
@interface Recorder : NSProxy
@property(strong) Protocol *proto;
@property(copy) NSString *label;
@property(strong) id configuration;
@property(strong) id runnerProxy;
@end

@implementation Recorder
- (instancetype)initWithProtocol:(Protocol *)p label:(NSString *)l {
	self.proto = p;
	self.label = l;
	return self;
}
- (BOOL)respondsToSelector:(SEL)s {
	return find_method(self.proto, s).name != NULL;
}
- (BOOL)conformsToProtocol:(Protocol *)p {
	return protocol_conformsToProtocol(self.proto, p) || protocol_isEqual(self.proto, p);
}
- (NSMethodSignature *)methodSignatureForSelector:(SEL)s {
	struct objc_method_description d = find_method(self.proto, s);
	return d.types ? [NSMethodSignature signatureWithObjCTypes:d.types] : [NSMethodSignature signatureWithObjCTypes:"v@:"];
}
- (void)forwardInvocation:(NSInvocation *)inv {
	NSMethodSignature *sig = inv.methodSignature;
	NSMutableArray *args = [NSMutableArray array], *jargs = [NSMutableArray array], *objs = [NSMutableArray array];
	for (NSUInteger i = 2; i < sig.numberOfArguments; i++) {
		const char *t = [sig getArgumentTypeAtIndex:i];
		if (t[0] == '@') {
			__unsafe_unretained id o = nil;
			[inv getArgument:&o atIndex:i];
			[jargs addObject:jsonable(o, 0)];
			[objs addObject:o ?: [NSNull null]];
			[args addObject:[NSString stringWithFormat:@"%@: %@", o ? NSStringFromClass([o class]) : @"nil", o]];
		} else if (t[0] == 'q' || t[0] == 'Q' || t[0] == 'i' || t[0] == 'I') {
			long long v = 0;
			[inv getArgument:&v atIndex:i];
			[jargs addObject:@(v)];
			[objs addObject:@(v)];
			[args addObject:@(v).stringValue];
		} else {
			[jargs addObject:[NSNull null]];
			[objs addObject:[NSNull null]];
			[args addObject:[NSString stringWithFormat:@"<%s>", t]];
		}
	}
	SEL sel = inv.selector;
	event(self.label, sel, jargs);
	say(@"%@ %@ %@", self.label, NSStringFromSelector(sel), [args componentsJoinedByString:@" | "]);
	id answer = nil;
	if (sel == NSSelectorFromString(@"_XCT_testRunnerReadyWithCapabilities:"))
		answer = self.configuration;
	// XCUIApplication's launches and terminations, which Xcode does (XCTMessagingRole_UIAutomation): the launch's
	// token is its pid; it has finished launching when the caller answers (progress 1)
	if (sel == NSSelectorFromString(@"_XCT_launchProcessWithPath:bundleID:arguments:environmentVariables:")) {
		NSDictionary *req = @{@"path": objs[0], @"bundleID": objs[1], @"arguments": jsonable(objs[2], 0),
		                      @"environment": jsonable(objs[3], 0)};
		long pid = host_request(@"launch", req);
		answer = pid > 0 ? @(pid) : nil;
	}
	// XCUIApplication.open(_:) on the app under test (XCUIApplicationImpl, through the IDE as a launch is): the IDE
	// launches the app with these arguments and environment (a running copy ended first, as Xcode does), then opens the
	// URL in it; the answer is the launch's token (the pid), as for a launch. Unanswered, XCUIAutomation fails the test
	// ("Failed to launch ... via Xcode: No failure details provided")
	if (sel == NSSelectorFromString(@"_XCT_openURL:processPath:bundleID:arguments:environmentVariables:")) {
		NSURL *u = [objs[0] isKindOfClass:[NSURL class]] ? objs[0] : nil;
		NSDictionary *req = @{@"url": u.absoluteString ?: [objs[0] description], @"path": objs[1], @"bundleID": objs[2],
		                      @"arguments": jsonable(objs[3], 0), @"environment": jsonable(objs[4], 0)};
		long pid = host_request(@"openurl", req);
		answer = pid > 0 ? @(pid) : nil;
	}
	if (sel == NSSelectorFromString(@"_XCT_getProgressForLaunch:"))
		answer = @1.0f;
	if (sel == NSSelectorFromString(@"_XCT_terminateProcess:"))
		answer = @(host_request(@"terminate", @{@"token": objs[0]}) >= 0);
	if (answer) {
		@synchronized (answers) { [answers addObject:answer]; }
	}
	__unsafe_unretained id ret = answer;
	if (sig.methodReturnLength)
		[inv setReturnValue:&ret];
	if (sel == NSSelectorFromString(@"_XCT_didFinishExecutingTestPlan") && !getenv("IDEAGENT_QUEUE"))
		dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{ say(@"done"); exit(0); });
	if (sel == NSSelectorFromString(@"_XCT_testRunnerReadyWithCapabilities:") && self.runnerProxy && getenv("IDEAGENT_QUEUE")) {
		id r = self.runnerProxy, c = self.configuration;   // (a parallel worker: the IDE drives its tests, drive_queue())
		dispatch_async(dispatch_get_global_queue(0, 0), ^{ drive_queue(r, c); });
	} else if (sel == NSSelectorFromString(@"_XCT_testRunnerReadyWithCapabilities:") && self.runnerProxy) {
		id r = self.runnerProxy;
		dispatch_async(dispatch_get_global_queue(0, 0), ^{
			id receipt = ((id(*)(id, SEL, id))objc_msgSend)(r, NSSelectorFromString(@"_IDE_startExecutingTestPlanWithProtocolVersion:"), @36);
			say(@"start plan sent: %@", receipt);
		});
	}
}
@end

static BOOL await_receipt(id receipt, NSString *what) {
	dispatch_semaphore_t sem = dispatch_semaphore_create(0);
	if ([receipt respondsToSelector:NSSelectorFromString(@"handleCompletion:")]) {
		__block BOOL ok = NO;
		void (^done)(id, NSError *) = ^(id value, NSError *err) {
			say(@"%@ -> %@ %@", what, value, err ?: @"");
			ok = (err == nil) && (![value isKindOfClass:[NSNumber class]] || [value boolValue]);
			dispatch_semaphore_signal(sem);
		};
		((void (*)(id, SEL, id))objc_msgSend)(receipt, NSSelectorFromString(@"handleCompletion:"), done);
		if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC)) != 0) {
			say(@"%@ -> timed out after 30s", what);
			return NO;
		}
		return ok;
	}
	say(@"%@ -> %@", what, receipt);
	return receipt != nil;
}

// a receipt's value, waiting up to `secs` (<= 0: no limit); *ok: it completed without an error
static id receipt_value(id receipt, NSString *what, double secs, BOOL *ok) {
	__block id value = nil;
	__block BOOL good = NO;
	if (![receipt respondsToSelector:NSSelectorFromString(@"handleCompletion:")]) {
		say(@"%@ -> %@", what, receipt);
		if (ok)
			*ok = receipt != nil;
		return receipt;
	}
	dispatch_semaphore_t sem = dispatch_semaphore_create(0);
	void (^done)(id, NSError *) = ^(id v, NSError *err) {
		say(@"%@ -> %@: %@ %@", what, v ? NSStringFromClass([v class]) : @"nil", v, err ?: @"");
		value = v;
		good = err == nil;
		dispatch_semaphore_signal(sem);
	};
	((void (*)(id, SEL, id))objc_msgSend)(receipt, NSSelectorFromString(@"handleCompletion:"), done);
	long timedout = dispatch_semaphore_wait(sem, secs > 0 ? dispatch_time(DISPATCH_TIME_NOW, (int64_t)(secs * NSEC_PER_SEC))
	                                                      : DISPATCH_TIME_FOREVER);
	if (ok)
		*ok = !timedout && good;
	return value;
}

// ---- a parallel worker's tests, as Xcode's scheduler hands them out (Xcode 27.2's scheduling.log: "Parallelization
// enabled; test execution driven by the IDE"). The workers of a target share a queue directory ($IDEAGENT_QUEUE, a
// device path: each worker has an agent of its own, as Xcode has a session per worker):
//   groups.archive / groups.txt  the parallelizable groups the first worker answered (_IDE_fetchParallelizableTestIdentifiers),
//                                in dispatch order: the classes, then Swift Testing's placeholder group
//   next                         the index of the next group to hand out
//   log.txt                      the scheduler's lines (<time> <runner pid> <what> [<group>]), for the scheduling.log
// A worker takes a group at a time (_IDE_executeTestsWithIdentifiersToRun:identifiersToSkip:) until none is left, then
// is told to shut down (_IDE_shutdown); one that finished bootstrapping after the last group went out gets none.
static int runner_pid;
static NSString *qpath(NSString *n) { return [@(getenv("IDEAGENT_QUEUE")) stringByAppendingPathComponent:n]; }
static void qlock(void) {
	for (int i = 0; mkdir(qpath(@"lock").fileSystemRepresentation, 0700) != 0; i++) {
		if (errno != EEXIST || i > 6000) {   // (10 min: a worker holding it died? go on)
			say(@"queue lock: %s", strerror(errno));
			return;
		}
		usleep(100000);
	}
}
static void qunlock(void) { rmdir(qpath(@"lock").fileSystemRepresentation); }
static void qlog(NSString *what, id group) {
	NSString *s = [NSString stringWithFormat:@"%.6f %d %@%@\n", [[NSDate date] timeIntervalSince1970], runner_pid, what,
	                                         group ? [@" " stringByAppendingString:[group description]] : @""];
	FILE *f = fopen(qpath(@"log.txt").fileSystemRepresentation, "a");
	if (f) {
		fputs(s.UTF8String, f);
		fclose(f);
	}
}
// (declared, so that ARC counts alloc + init as it does for any init: called through a cast objc_msgSend, the
// allocation is released once too often, which crashed the second dispatch)
@interface NSObject (XCTTestIdentifierSetCreation)
- (instancetype)initWithTestIdentifiers:(const id __unsafe_unretained *)ids count:(NSUInteger)n;
@end
static id identifier_set(NSArray *ids) {
	Class S = NSClassFromString(@"XCTTestIdentifierSet");
	__unsafe_unretained id buf[ids.count ?: 1];
	for (NSUInteger i = 0; i < ids.count; i++)
		buf[i] = ids[i];
	return [[S alloc] initWithTestIdentifiers:buf count:ids.count];
}
static void drive_queue(id runner, id config) {
	say(@"queue %s", getenv("IDEAGENT_QUEUE"));
	// (first, as for any run: the runner is ready for testing (XCTRunnerIDESession's readyForTestingPromise, which its
	// test worker waits for); with testsDrivenByIDE it then waits for the IDE's groups instead of running its plan)
	id receipt = ((id(*)(id, SEL, id))objc_msgSend)(runner, NSSelectorFromString(@"_IDE_startExecutingTestPlanWithProtocolVersion:"), @36);
	say(@"start plan sent: %@", receipt);
	qlock();
	NSArray *groups = nil;
	NSData *ga = [NSData dataWithContentsOfFile:qpath(@"groups.archive")];
	if (ga) {
		groups = [NSKeyedUnarchiver unarchiveObjectWithData:ga];
	} else {
		qlog(@"fetch", nil);
		BOOL ok = NO;
		id got = receipt_value(((id(*)(id, SEL))objc_msgSend)(runner, NSSelectorFromString(@"_IDE_fetchParallelizableTestIdentifiers")),
		                       @"fetchParallelizableTestIdentifiers", 120, &ok);
		if (getenv("IDEAGENT_DEBUG"))
			receipt_value(((id(*)(id, SEL))objc_msgSend)(runner, NSSelectorFromString(@"_IDE_fetchAllTestIdentifiers")),
			              @"fetchAllTestIdentifiers", 60, NULL);
		NSMutableArray *classes = [NSMutableArray array], *rest = [NSMutableArray array];
		// (an XCTTestIdentifierSet: its identifiers, one group each, in its order, as Xcode's log lists them)
		NSMutableArray *all = [NSMutableArray array];
		if ([got conformsToProtocol:@protocol(NSFastEnumeration)])
			for (id g in (id<NSFastEnumeration>)got)
				[all addObject:g];
		else if (got)
			[all addObject:got];
		for (id g in all) {
			NSString *d = [g description];
			[([d containsString:@", class ["] ? classes : rest) addObject:g];
		}
		// (Xcode 27.2 dispatches the classes by name, then the rest: Swift Testing's placeholder)
		[classes sortUsingComparator:^NSComparisonResult(id a, id b) { return [[a description] compare:[b description]]; }];
		groups = [classes arrayByAddingObjectsFromArray:rest];
		[[NSKeyedArchiver archivedDataWithRootObject:groups] writeToFile:qpath(@"groups.archive") atomically:YES];
		NSMutableString *txt = [NSMutableString string];
		for (id g in all)
			[txt appendFormat:@"%@\n", g];
		[txt writeToFile:qpath(@"groups.txt") atomically:YES encoding:NSUTF8StringEncoding error:NULL];
		[@"0" writeToFile:qpath(@"next") atomically:YES encoding:NSUTF8StringEncoding error:NULL];
		qlog(ok ? @"groups" : @"groups-failed", nil);
	}
	qunlock();
	say(@"queue: %lu groups", (unsigned long)groups.count);
	id skip = nil;
	@try { skip = [config valueForKeyPath:@"testSelection.identifiersToSkip"]; } @catch (id e) { skip = nil; }
	if (!skip)
		skip = identifier_set(@[]);
	for (;;) {
		qlock();
		NSInteger i = [[NSString stringWithContentsOfFile:qpath(@"next") encoding:NSUTF8StringEncoding error:NULL] integerValue];
		id g = i < (NSInteger)groups.count ? groups[i] : nil;
		if (g)
			[[NSString stringWithFormat:@"%ld", (long)i + 1] writeToFile:qpath(@"next") atomically:YES encoding:NSUTF8StringEncoding error:NULL];
		if (g)
			qlog(@"dispatch", g);
		qunlock();
		if (!g)
			break;
		receipt_value(((id(*)(id, SEL, id, id))objc_msgSend)(runner, NSSelectorFromString(@"_IDE_executeTestsWithIdentifiersToRun:identifiersToSkip:"),
		                                                    identifier_set(@[g]), skip),
		              [NSString stringWithFormat:@"execute %@", g], 0, NULL);
		qlog(@"finished", g);
	}
	say(@"queue: no group left");
	qlog(@"shutdown", nil);
	receipt_value(((id(*)(id, SEL))objc_msgSend)(runner, NSSelectorFromString(@"_IDE_shutdown")), @"shutdown", 60, NULL);
	// (the runner ends after its shutdown: the session connection closes, which ends the agent; else here)
	dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{ say(@"done"); exit(0); });
}

// the IDE's capabilities: Xcode's, as the configuration carries them (x86sim test: XCODE_IDE_CAPABILITIES, read from a
// runner Xcode 27.2 started); none without one
static id ide_capabilities;
static id capabilities(void) {
	if (ide_capabilities)
		return ide_capabilities;
	Class B = NSClassFromString(@"XCTCapabilitiesBuilder");
	id b = [[B alloc] init];
	return ((id(*)(id, SEL))objc_msgSend)(b, NSSelectorFromString(@"capabilities"));
}

int main(int argc, char **argv) {
	@autoreleasepool {
		if (argc < 4) {
			fprintf(stderr, "usage: ideagent <socket> <session uuid> <XCTestCore> [<xctestconfiguration>]\n");
			return 2;
		}
		if (!dlopen("/System/Library/PrivateFrameworks/DTXConnectionServices.framework/DTXConnectionServices", RTLD_NOW) ||
		    !dlopen(argv[3], RTLD_NOW)) {
			fprintf(stderr, "dlopen: %s\n", dlerror());
			return 1;
		}
		answers = [NSMutableArray array];
		NSUUID *session = [[NSUUID alloc] initWithUUIDString:@(argv[2])];
		id config = nil;
		if (argc > 4) {
			NSData *d = [NSData dataWithContentsOfFile:@(argv[4])];
			config = [NSKeyedUnarchiver unarchiveObjectWithData:d];
			@try { [config setValue:session forKey:@"sessionIdentifier"]; } @catch (id e) { say(@"no sessionIdentifier: %@", e); }
			@try { ide_capabilities = [config valueForKey:@"IDECapabilities"]; } @catch (id e) { say(@"no IDECapabilities: %@", e); }
			say(@"configuration: %@", config);
		}
		Protocol *ideToDaemon = objc_getProtocol("XCTMessagingChannel_IDEToDaemon");
		Protocol *daemonToIDE = objc_getProtocol("XCTMessagingChannel_DaemonToIDE");
		Protocol *runnerToIDE = objc_getProtocol("XCTMessagingChannel_RunnerToIDE");
		Protocol *ideToRunner = objc_getProtocol("XCTMessagingChannel_IDEToRunner");
		if (!ideToDaemon || !daemonToIDE || !runnerToIDE || !ideToRunner) {
			fprintf(stderr, "XCTest's messaging protocols not found\n");
			return 1;
		}
		Class T = NSClassFromString(@"DTXSocketTransport"), C = NSClassFromString(@"DTXConnection");

		// the session connection: the runner's messages arrive here (testmanagerd opens the runner's proxy channel)
		id t1 = ((id(*)(id, SEL, int, id))objc_msgSend)([T alloc], NSSelectorFromString(@"initWithConnectedSocket:disconnectAction:"),
		                                               connect_unix(argv[1]), ^{ say(@"session connection closed"); exit(0); });
		id c1 = ((id(*)(id, SEL, id))objc_msgSend)([C alloc], NSSelectorFromString(@"initWithTransport:"), t1);
		Recorder *runner = [[Recorder alloc] initWithProtocol:runnerToIDE label:@"runner"];
		runner.configuration = config;
		void (^onRunner)(id) = ^(id channel) {
			say(@"runner channel: %@", channel);
			// (XCTest's classes allowed in the channel's replies, as XCTest sets them up for its own channels: else a
			// reply of an XCTest class, e.g. the parallelizable groups' XCTTestIdentifierSet, decodes as nil)
			SEL allow = NSSelectorFromString(@"xct_setAllowedClassesForTestingProtocols");
			if ([channel respondsToSelector:allow])
				((void (*)(id, SEL))objc_msgSend)(channel, allow);
			((void (*)(id, SEL, id, id))objc_msgSend)(channel, NSSelectorFromString(@"setExportedObject:queue:"), runner,
			                                          dispatch_queue_create("runner", 0));
			runner.runnerProxy = ((id(*)(id, SEL))objc_msgSend)(channel, NSSelectorFromString(@"remoteObjectProxy"));
		};
		((void (*)(id, SEL, id, id, id))objc_msgSend)(c1, NSSelectorFromString(@"xct_handleProxyRequestForInterface:peerInterface:handler:"),
		                                              runnerToIDE, ideToRunner, onRunner);
		((void (*)(id, SEL))objc_msgSend)(c1, NSSelectorFromString(@"resume"));
		id ch1 = ((id(*)(id, SEL, id, id))objc_msgSend)(c1, NSSelectorFromString(@"xct_makeProxyChannelWithRemoteInterface:exportedInterface:"),
		                                               ideToDaemon, daemonToIDE);
		Recorder *daemon1 = [[Recorder alloc] initWithProtocol:daemonToIDE label:@"daemon(session)"];
		((void (*)(id, SEL, id, id))objc_msgSend)(ch1, NSSelectorFromString(@"setExportedObject:queue:"), daemon1, dispatch_queue_create("d1", 0));
		id d1 = ((id(*)(id, SEL))objc_msgSend)(ch1, NSSelectorFromString(@"remoteObjectProxy"));
		if (!await_receipt(((id(*)(id, SEL, id, id))objc_msgSend)(d1, NSSelectorFromString(@"_IDE_initiateSessionWithIdentifier:capabilities:"),
		                                                          session, capabilities()), @"initiateSession")) {
			say(@"initiateSession failed");
			return 1;
		}

		// the control connection: authorizes the runner's pid
		static _Atomic BOOL control_closed = NO;
		atomic_store(&control_closed, NO);
		id t2 = ((id(*)(id, SEL, int, id))objc_msgSend)([T alloc], NSSelectorFromString(@"initWithConnectedSocket:disconnectAction:"),
		                                               connect_unix(argv[1]), ^{ atomic_store(&control_closed, YES); say(@"control connection closed"); });
		id c2 = ((id(*)(id, SEL, id))objc_msgSend)([C alloc], NSSelectorFromString(@"initWithTransport:"), t2);
		((void (*)(id, SEL))objc_msgSend)(c2, NSSelectorFromString(@"resume"));
		id ch2 = ((id(*)(id, SEL, id, id))objc_msgSend)(c2, NSSelectorFromString(@"xct_makeProxyChannelWithRemoteInterface:exportedInterface:"),
		                                               ideToDaemon, daemonToIDE);
		Recorder *daemon2 = [[Recorder alloc] initWithProtocol:daemonToIDE label:@"daemon(control)"];
		((void (*)(id, SEL, id, id))objc_msgSend)(ch2, NSSelectorFromString(@"setExportedObject:queue:"), daemon2, dispatch_queue_create("d2", 0));
		id d2 = ((id(*)(id, SEL))objc_msgSend)(ch2, NSSelectorFromString(@"remoteObjectProxy"));
		if (!await_receipt(((id(*)(id, SEL, id))objc_msgSend)(d2, NSSelectorFromString(@"_IDE_initiateControlSessionWithCapabilities:"),
		                                                      capabilities()), @"initiateControlSession")) {
			say(@"initiateControlSession failed");
			return 1;
		}
		say(@"ready %@", session.UUIDString);

		// the runner, launched here (its pid authorized on the control session, as Xcode does after it launches one):
		// argv[5] its path, argv[6...] KEY=VALUE environment (XCTestSessionIdentifier added)
		if (argc > 6 && !strcmp(argv[5], "--pidfile")) {
			// the runner, launched by the caller: its pid comes in this file (poll at 20 ms to minimize
			// pre-authorization race, requiring either a complete '\n'-terminated write or 2 identical reads
			// so a partial non-atomic write can never authorize a truncated PID, darwinkit#110)
			const char *pf = argv[6];
			int pid = 0, last_unterminated = 0;
			for (int i = 0; i < 6000 && pid <= 0; i++) {
				if (atomic_load(&control_closed)) {
					say(@"control connection closed before runner pid arrived");
					return 1;
				}
				FILE *f = fopen(pf, "r");
				if (f) {
					char buf[64];
					size_t n = fread(buf, 1, sizeof(buf) - 1, f);
					fclose(f);
					buf[n] = '\0';
					if (n > 0) {
						char *endp = NULL;
						long v = strtol(buf, &endp, 10);
						if (v > 0 && v <= INT_MAX && endp && endp != buf) {
							if (*endp == '\n' || *endp == '\r') {
								pid = (int)v;
							} else if (*endp == '\0') {
								if (last_unterminated == (int)v)
									pid = (int)v;
								else
									last_unterminated = (int)v;
							}
						}
					}
				}
				if (pid <= 0)
					usleep(20000);
			}
			say(@"runner pid %d", pid);
			runner_pid = pid;
			if (pid <= 0) {
				say(@"pidfile timed out without a valid runner pid");
				return 1;
			}
			BOOL authorized = NO;
			for (int attempt = 1; attempt <= 3; attempt++) {
				if (atomic_load(&control_closed)) {
					say(@"control connection closed before authorize completed for pid %d", pid);
					return 1;
				}
				if (await_receipt(((id(*)(id, SEL, id))objc_msgSend)(d2, NSSelectorFromString(@"_IDE_authorizeTestSessionWithProcessID:"), @(pid)),
				                  @"authorize")) {
					authorized = YES;
					say(@"authorized %d", pid);
					break;
				}
				if (atomic_load(&control_closed)) {
					say(@"control connection closed during authorize for pid %d", pid);
					return 1;
				}
				if (attempt < 3) {
					say(@"authorize attempt %d/3 failed for pid %d; retrying...", attempt, pid);
					usleep(500000);
				}
			}
			if (!authorized) {
				say(@"authorize failed for pid %d", pid);
				return 1;
			}
		}

		dispatch_main();
	}
}
