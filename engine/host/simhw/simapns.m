// Wave S Virtual Hardware Suite (simapns): local APNs & PushKit VoIP JSONL queue reader,
// UIApplication remote-notification registration hook, UNUserNotificationCenter delegate bridge,
// and PKPushRegistry VoIP dispatcher reading $X86SIM_SIMHW_DIR/apns-queue.jsonl.
#import <Foundation/Foundation.h>
#import <CommonCrypto/CommonDigest.h>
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
static NSHashTable* g_pk_registries;

static NSString* apns_root(void) {
	@synchronized([NSProcessInfo class]) {
		if (!g_apns_dir.length) {
			const char* env = getenv(SIMHW_ENV_DIR);
			g_apns_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
		}
		return [g_apns_dir copy];
	}
}

static NSData* deterministic_device_token(NSString* salt) {
	NSString* bundle = NSBundle.mainBundle.bundleIdentifier ?: @"com.x86sim.app";
	NSString* seed = [NSString stringWithFormat:@"x86sim-apns:%@:%@", bundle, salt ?: @"apns"];
	NSData* raw = [seed dataUsingEncoding:NSUTF8StringEncoding];
	uint8_t digest[CC_SHA256_DIGEST_LENGTH];
	CC_SHA256(raw.bytes, (CC_LONG)raw.length, digest);
	return [NSData dataWithBytes:digest length:sizeof(digest)];
}

// ---- PushKit VoIP proxy objects ----

@interface X86SimPKPushCredentials : NSObject
@property (copy) NSString* type;
@property (strong) NSData* token;
@end

@implementation X86SimPKPushCredentials
@end

@interface X86SimPKPushPayload : NSObject
@property (copy) NSString* type;
@property (strong) NSDictionary* dictionaryPayload;
@end

@implementation X86SimPKPushPayload
@end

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

static void dispatch_voip_push(NSDictionary* userInfo) {
	NSArray* regs = nil;
	@synchronized([X86SimPKPushPayload class]) {
		regs = g_pk_registries.allObjects;
	}
	X86SimPKPushPayload* payload = [X86SimPKPushPayload new];
	payload.type = @"PKPushTypeVoIP";
	payload.dictionaryPayload = userInfo;

	SEL modernSel = NSSelectorFromString(@"pushRegistry:didReceiveIncomingPushWithPayload:forType:withCompletionHandler:");
	SEL legacySel = NSSelectorFromString(@"pushRegistry:didReceiveIncomingPushWithPayload:forType:");
	for (id reg in regs) {
		id del = [reg respondsToSelector:NSSelectorFromString(@"delegate")]
			? ((id (*)(id, SEL))objc_msgSend)(reg, NSSelectorFromString(@"delegate")) : nil;
		if (!del) continue;
		if ([del respondsToSelector:modernSel]) {
			void (^done)(void) = ^{};
			((void (*)(id, SEL, id, id, id, id))objc_msgSend)(del, modernSel, reg, payload, payload.type, done);
		} else if ([del respondsToSelector:legacySel]) {
			((void (*)(id, SEL, id, id, id))objc_msgSend)(del, legacySel, reg, payload, payload.type);
		}
	}
}

static void dispatch_apns_record(NSDictionary* rec) {
	NSString* myBundle = NSBundle.mainBundle.bundleIdentifier;
	NSString* targetBundle = [rec[@"bundle_id"] isKindOfClass:NSString.class] ? rec[@"bundle_id"] : nil;
	if (!myBundle.length || !targetBundle.length || ![myBundle isEqualToString:targetBundle]) return;

	NSString* pushType = [rec[@"push_type"] isKindOfClass:NSString.class] ? rec[@"push_type"] : @"alert";
	NSDictionary* userInfo = build_user_info(rec);
	dispatch_async(dispatch_get_main_queue(), ^{
		[NSNotificationCenter.defaultCenter postNotificationName:@"com.x86sim.simapns.didReceivePush"
		                                                  object:nil
		                                                userInfo:@{
		                                                    @"push_type": pushType,
		                                                    @"topic": rec[@"topic"] ?: targetBundle,
		                                                    @"payload": userInfo,
		                                                }];
		if ([pushType isEqualToString:@"voip"]) {
			dispatch_voip_push(userInfo);
			return;
		}
		Class appCls = NSClassFromString(@"UIApplication");
		if (appCls && [appCls respondsToSelector:NSSelectorFromString(@"sharedApplication")]) {
			id app = ((id (*)(id, SEL))objc_msgSend)(appCls, NSSelectorFromString(@"sharedApplication"));
			id del = (app && [app respondsToSelector:NSSelectorFromString(@"delegate")])
				? ((id (*)(id, SEL))objc_msgSend)(app, NSSelectorFromString(@"delegate")) : nil;
			SEL recvSel = NSSelectorFromString(@"application:didReceiveRemoteNotification:fetchCompletionHandler:");
			if (del && [del respondsToSelector:recvSel]) {
				void (^done)(NSUInteger) = ^(NSUInteger result) { (void)result; };
				((void (*)(id, SEL, id, id, id))objc_msgSend)(del, recvSel, app, userInfo, done);
			}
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

	// MEDIUM-2: advance g_apns_offset ONLY through the last '\n' byte so a partial JSONL line
	// currently being appended by the host is never truncated or silently skipped.
	const char* bytes = (const char*)buf.bytes;
	ssize_t last_nl = -1;
	for (ssize_t i = n - 1; i >= 0; i--) {
		if (bytes[i] == '\n') {
			last_nl = i;
			break;
		}
	}
	if (last_nl < 0) return;
	g_apns_offset += (off_t)(last_nl + 1);

	NSString* text = [[NSString alloc] initWithBytes:bytes length:(NSUInteger)(last_nl + 1) encoding:NSUTF8StringEncoding];
	for (NSString* line in [text componentsSeparatedByString:@"\n"]) {
		if (!line.length) continue;
		NSData* d = [line dataUsingEncoding:NSUTF8StringEncoding];
		id obj = d.length ? [NSJSONSerialization JSONObjectWithData:d options:0 error:nil] : nil;
		if ([obj isKindOfClass:NSDictionary.class]) {
			dispatch_apns_record(obj);
		}
	}
}

static void install_apns_hooks(void) {
	static NSMutableSet<NSValue*>* hooked;
	@synchronized([X86SimPKPushPayload class]) {
		if (!hooked) hooked = [NSMutableSet set];
		if (!g_pk_registries) g_pk_registries = [NSHashTable weakObjectsHashTable];

		// 1. UIApplication -registerForRemoteNotifications -> deliver deterministic 32-byte APNs token.
		Class appCls = NSClassFromString(@"UIApplication");
		if (appCls) {
			Method mReg = class_getInstanceMethod(appCls, NSSelectorFromString(@"registerForRemoteNotifications"));
			if (mReg && ![hooked containsObject:[NSValue valueWithPointer:mReg]]) {
				[hooked addObject:[NSValue valueWithPointer:mReg]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mReg);
				method_setImplementation(mReg, imp_implementationWithBlock(^(id self) {
					if (orig) orig(self, NSSelectorFromString(@"registerForRemoteNotifications"));
					NSData* tok = deterministic_device_token(@"apns");
					dispatch_async(dispatch_get_main_queue(), ^{
						id del = [self respondsToSelector:NSSelectorFromString(@"delegate")]
							? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"delegate")) : nil;
						SEL okSel = NSSelectorFromString(@"application:didRegisterForRemoteNotificationsWithDeviceToken:");
						if (del && [del respondsToSelector:okSel]) {
							((void (*)(id, SEL, id, id))objc_msgSend)(del, okSel, self, tok);
						}
					});
				}));
			}
		}

		// 2. PKPushRegistry -setDelegate: & -setDesiredPushTypes: -> track VoIP registries & deliver token.
		Class pkCls = NSClassFromString(@"PKPushRegistry");
		if (pkCls) {
			Method mDel = class_getInstanceMethod(pkCls, NSSelectorFromString(@"setDelegate:"));
			if (mDel && ![hooked containsObject:[NSValue valueWithPointer:mDel]]) {
				[hooked addObject:[NSValue valueWithPointer:mDel]];
				void (*orig)(id, SEL, id) = (void (*)(id, SEL, id))method_getImplementation(mDel);
				method_setImplementation(mDel, imp_implementationWithBlock(^(id self, id del) {
					if (orig) orig(self, NSSelectorFromString(@"setDelegate:"), del);
					if (del) {
						@synchronized([X86SimPKPushPayload class]) { [g_pk_registries addObject:self]; }
					}
				}));
			}
			Method mTypes = class_getInstanceMethod(pkCls, NSSelectorFromString(@"setDesiredPushTypes:"));
			if (mTypes && ![hooked containsObject:[NSValue valueWithPointer:mTypes]]) {
				[hooked addObject:[NSValue valueWithPointer:mTypes]];
				void (*orig)(id, SEL, id) = (void (*)(id, SEL, id))method_getImplementation(mTypes);
				method_setImplementation(mTypes, imp_implementationWithBlock(^(id self, NSSet* types) {
					if (orig) orig(self, NSSelectorFromString(@"setDesiredPushTypes:"), types);
					@synchronized([X86SimPKPushPayload class]) { [g_pk_registries addObject:self]; }
					if ([types containsObject:@"PKPushTypeVoIP"]) {
						X86SimPKPushCredentials* creds = [X86SimPKPushCredentials new];
						creds.type = @"PKPushTypeVoIP";
						creds.token = deterministic_device_token(@"voip");
						dispatch_async(dispatch_get_main_queue(), ^{
							id del = [self respondsToSelector:NSSelectorFromString(@"delegate")]
								? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"delegate")) : nil;
							SEL updSel = NSSelectorFromString(@"pushRegistry:didUpdatePushCredentials:forType:");
							if (del && [del respondsToSelector:updSel]) {
								((void (*)(id, SEL, id, id, id))objc_msgSend)(del, updSel, self, creds, creds.type);
							}
						});
					}
				}));
			}
		}
	}
}

__attribute__((visibility("default")))
void simapns_install_hooks(void) {
	install_apns_hooks();
}

__attribute__((visibility("default")))
void simapns_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		NSString* dir = [NSString stringWithUTF8String:simhw_dir_override];
		@synchronized([NSProcessInfo class]) {
			g_apns_dir = [dir copy];
		}
	}
	install_apns_hooks();
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		g_apns_queue = dispatch_queue_create("com.x86sim.simapns", DISPATCH_QUEUE_SERIAL);
		g_apns_timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, g_apns_queue);
		dispatch_source_set_timer(g_apns_timer, dispatch_time(DISPATCH_TIME_NOW, 0), 250 * NSEC_PER_MSEC, 50 * NSEC_PER_MSEC);
		dispatch_source_set_event_handler(g_apns_timer, ^{ poll_apns_queue(); });
		dispatch_resume(g_apns_timer);
	});
}
