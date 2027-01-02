// Wave S Virtual Hardware Suite (simapns): local APNs & PushKit VoIP JSONL queue reader
// delivering notifications matching NSBundle.mainBundle.bundleIdentifier.
#import <Foundation/Foundation.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include "simhw_proto.h"
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

static NSString* g_apns_dir;
static dispatch_source_t g_apns_timer;
static dispatch_queue_t g_apns_queue;
static off_t g_apns_offset;
static ino_t g_apns_inode;

static NSString* apns_root(void) {
	if (g_apns_dir.length) return g_apns_dir;
	const char* env = getenv(SIMHW_ENV_DIR);
	g_apns_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
	return g_apns_dir;
}

static NSDictionary* build_user_info(NSDictionary* rec) {
	NSMutableDictionary* info = [NSMutableDictionary dictionary];
	if ([rec[@"custom"] isKindOfClass:NSDictionary.class]) {
		[info addEntriesFromDictionary:rec[@"custom"]];
	}
	if ([rec[@"aps"] isKindOfClass:NSDictionary.class]) {
		info[@"aps"] = rec[@"aps"];
	}
	return info;
}

static void dispatch_apns_record(NSDictionary* rec) {
	NSString* myBundle = NSBundle.mainBundle.bundleIdentifier;
	NSString* targetBundle = [rec[@"bundle_id"] isKindOfClass:NSString.class] ? rec[@"bundle_id"] : nil;
	if (!myBundle.length || !targetBundle.length || ![myBundle isEqualToString:targetBundle]) return;

	NSString* pushType = [rec[@"push_type"] isKindOfClass:NSString.class] ? rec[@"push_type"] : @"alert";
	NSDictionary* userInfo = build_user_info(rec);
	dispatch_async(dispatch_get_main_queue(), ^{
		// Broadcast a structured notification for UIApplicationDelegate / PKPushRegistry listeners
		// and invoke UIApplicationDelegate directly when it implements remote notification receipt.
		[NSNotificationCenter.defaultCenter postNotificationName:@"com.x86sim.simapns.didReceivePush"
		                                                  object:nil
		                                                userInfo:@{
		                                                    @"push_type": pushType,
		                                                    @"topic": rec[@"topic"] ?: targetBundle,
		                                                    @"payload": userInfo,
		                                                }];
		if ([pushType isEqualToString:@"voip"]) return;
		Class appCls = NSClassFromString(@"UIApplication");
		if (!appCls) return;
		SEL sharedSel = NSSelectorFromString(@"sharedApplication");
		if (![appCls respondsToSelector:sharedSel]) return;
		id app = ((id (*)(id, SEL))objc_msgSend)(appCls, sharedSel);
		SEL delSel = NSSelectorFromString(@"delegate");
		if (!app || ![app respondsToSelector:delSel]) return;
		id del = ((id (*)(id, SEL))objc_msgSend)(app, delSel);
		SEL recvSel = NSSelectorFromString(@"application:didReceiveRemoteNotification:fetchCompletionHandler:");
		if (del && [del respondsToSelector:recvSel]) {
			void (^done)(NSUInteger) = ^(NSUInteger result) { (void)result; };
			((void (*)(id, SEL, id, id, id))objc_msgSend)(del, recvSel, app, userInfo, done);
		}
	});
}

static void poll_apns_queue(void) {
	NSString* path = [apns_root() stringByAppendingPathComponent:@SIMHW_FILE_APNS_QUEUE];
	struct stat st;
	if (stat(path.fileSystemRepresentation, &st) != 0) {
		g_apns_offset = 0;
		g_apns_inode = 0;
		return;
	}
	if (st.st_ino != g_apns_inode || st.st_size < g_apns_offset) {
		g_apns_inode = st.st_ino;
		g_apns_offset = 0;
	}
	if (st.st_size == g_apns_offset) return;

	int fd = open(path.fileSystemRepresentation, O_RDONLY | O_CLOEXEC);
	if (fd < 0) return;
	if (lseek(fd, g_apns_offset, SEEK_SET) < 0) {
		close(fd);
		return;
	}
	off_t to_read = st.st_size - g_apns_offset;
	if (to_read > 4 * 1024 * 1024) to_read = 4 * 1024 * 1024;
	NSMutableData* buf = [NSMutableData dataWithLength:(NSUInteger)to_read];
	ssize_t n = read(fd, buf.mutableBytes, (size_t)to_read);
	close(fd);
	if (n <= 0) return;
	g_apns_offset += n;

	NSString* text = [[NSString alloc] initWithBytes:buf.bytes length:(NSUInteger)n encoding:NSUTF8StringEncoding];
	for (NSString* line in [text componentsSeparatedByString:@"\n"]) {
		if (!line.length) continue;
		NSData* d = [line dataUsingEncoding:NSUTF8StringEncoding];
		id obj = d.length ? [NSJSONSerialization JSONObjectWithData:d options:0 error:nil] : nil;
		if ([obj isKindOfClass:NSDictionary.class]) {
			dispatch_apns_record(obj);
		}
	}
}

__attribute__((visibility("default")))
void simapns_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		g_apns_dir = [NSString stringWithUTF8String:simhw_dir_override];
	}
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		g_apns_queue = dispatch_queue_create("com.x86sim.simapns", DISPATCH_QUEUE_SERIAL);
		g_apns_timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, g_apns_queue);
		dispatch_source_set_timer(g_apns_timer, dispatch_time(DISPATCH_TIME_NOW, 0), 250 * NSEC_PER_MSEC, 50 * NSEC_PER_MSEC);
		dispatch_source_set_event_handler(g_apns_timer, ^{ poll_apns_queue(); });
		dispatch_resume(g_apns_timer);
	});
}
