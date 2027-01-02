// Wave S Virtual Hardware Suite (simauth): LocalAuthentication (LAContext) Biometrics++ &
// WebAuthn Passkeys shim reading $X86SIM_SIMHW_DIR/auth.json.
#import <Foundation/Foundation.h>
#import <objc/runtime.h>
#include "simhw_proto.h"
#include <sys/stat.h>

static NSString* g_auth_dir;
static NSDictionary* g_auth_cfg;
static struct timespec g_auth_mtime;

// LocalAuthentication error codes (matching Apple LAError.h)
enum {
	SIMAUTH_ERR_AUTH_FAILED    = -1,
	SIMAUTH_ERR_USER_CANCEL    = -2,
	SIMAUTH_ERR_NOT_ENROLLED   = -7,
	SIMAUTH_ERR_LOCKOUT        = -8,
};

// LocalAuthentication biometry types (matching Apple LABiometryType)
enum {
	SIMAUTH_BIO_NONE    = 0,
	SIMAUTH_BIO_TOUCHID = 1,
	SIMAUTH_BIO_FACEID  = 2,
	SIMAUTH_BIO_OPTICID = 4,
};

static NSString* auth_root(void) {
	if (g_auth_dir.length) return g_auth_dir;
	const char* env = getenv(SIMHW_ENV_DIR);
	g_auth_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
	return g_auth_dir;
}

static NSDictionary* load_auth_config(void) {
	NSString* path = [auth_root() stringByAppendingPathComponent:@SIMHW_FILE_AUTH_JSON];
	@synchronized([NSProcessInfo class]) {
		struct stat st;
		if (stat(path.fileSystemRepresentation, &st) != 0) {
			g_auth_cfg = nil;
			memset(&g_auth_mtime, 0, sizeof(g_auth_mtime));
			return nil;
		}
		if (g_auth_cfg &&
		    st.st_mtimespec.tv_sec == g_auth_mtime.tv_sec &&
		    st.st_mtimespec.tv_nsec == g_auth_mtime.tv_nsec) {
			return g_auth_cfg;
		}
		g_auth_mtime = st.st_mtimespec;
		NSData* d = [NSData dataWithContentsOfFile:path];
		id o = d.length ? [NSJSONSerialization JSONObjectWithData:d options:0 error:nil] : nil;
		g_auth_cfg = [o isKindOfClass:NSDictionary.class] ? o : nil;
		return g_auth_cfg;
	}
}

static NSInteger (*orig_biometryType)(id, SEL);
static BOOL (*orig_canEvaluate)(id, SEL, NSInteger, NSError**);
static void (*orig_evaluate)(id, SEL, NSInteger, NSString*, void (^)(BOOL, NSError*));

static NSInteger hook_biometryType(id self, SEL _cmd) {
	NSDictionary* cfg = load_auth_config();
	if (cfg) {
		NSString* bio = [cfg[@"biometry"] isKindOfClass:NSString.class] ? cfg[@"biometry"] : @"faceid";
		if ([bio isEqualToString:@"touchid"]) return SIMAUTH_BIO_TOUCHID;
		if ([bio isEqualToString:@"faceid"]) return SIMAUTH_BIO_FACEID;
		if ([bio isEqualToString:@"opticid"]) return SIMAUTH_BIO_OPTICID;
		return SIMAUTH_BIO_NONE;
	}
	return orig_biometryType ? orig_biometryType(self, _cmd) : SIMAUTH_BIO_NONE;
}

static BOOL hook_canEvaluate(id self, SEL _cmd, NSInteger policy, NSError** error) {
	NSDictionary* cfg = load_auth_config();
	if (cfg) {
		BOOL enrolled = [cfg[@"enrolled"] boolValue];
		NSString* bio = [cfg[@"biometry"] isKindOfClass:NSString.class] ? cfg[@"biometry"] : @"none";
		if (!enrolled || [bio isEqualToString:@"none"]) {
			if (error) {
				*error = [NSError errorWithDomain:@"com.apple.LocalAuthentication"
				                             code:SIMAUTH_ERR_NOT_ENROLLED
				                         userInfo:@{ NSLocalizedDescriptionKey: @"Biometry is not enrolled." }];
			}
			return NO;
		}
		return YES;
	}
	return orig_canEvaluate ? orig_canEvaluate(self, _cmd, policy, error) : NO;
}

static void hook_evaluate(id self, SEL _cmd, NSInteger policy, NSString* reason, void (^reply)(BOOL, NSError*)) {
	NSDictionary* cfg = load_auth_config();
	if (cfg && reply) {
		NSString* mode = [cfg[@"policy"] isKindOfClass:NSString.class] ? cfg[@"policy"] : @"match";
		BOOL enrolled = [cfg[@"enrolled"] boolValue];
		dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
			if (!enrolled || [mode isEqualToString:@"notenrolled"]) {
				NSError* err = [NSError errorWithDomain:@"com.apple.LocalAuthentication"
				                                   code:SIMAUTH_ERR_NOT_ENROLLED
				                               userInfo:@{ NSLocalizedDescriptionKey: @"Biometry is not enrolled." }];
				reply(NO, err);
			} else if ([mode isEqualToString:@"match"]) {
				reply(YES, nil);
			} else if ([mode isEqualToString:@"lockout"]) {
				NSError* err = [NSError errorWithDomain:@"com.apple.LocalAuthentication"
				                                   code:SIMAUTH_ERR_LOCKOUT
				                               userInfo:@{ NSLocalizedDescriptionKey: @"Biometry is locked out." }];
				reply(NO, err);
			} else if ([mode isEqualToString:@"cancel"]) {
				NSError* err = [NSError errorWithDomain:@"com.apple.LocalAuthentication"
				                                   code:SIMAUTH_ERR_USER_CANCEL
				                               userInfo:@{ NSLocalizedDescriptionKey: @"Canceled by user." }];
				reply(NO, err);
			} else {
				NSError* err = [NSError errorWithDomain:@"com.apple.LocalAuthentication"
				                                   code:SIMAUTH_ERR_AUTH_FAILED
				                               userInfo:@{ NSLocalizedDescriptionKey: @"Biometric authentication failed." }];
				reply(NO, err);
			}
		});
		return;
	}
	if (orig_evaluate) orig_evaluate(self, _cmd, policy, reason, reply);
}

__attribute__((visibility("default")))
NSArray<NSDictionary*>* simauth_passkeys_for_rp(NSString* rpId) {
	NSDictionary* cfg = load_auth_config();
	NSArray* all = [cfg[@"passkeys"] isKindOfClass:NSArray.class] ? cfg[@"passkeys"] : nil;
	if (!all.count) return @[];
	NSMutableArray* out = [NSMutableArray array];
	for (NSDictionary* p in all) {
		if (![p isKindOfClass:NSDictionary.class]) continue;
		if (!rpId.length || [p[@"rp_id"] isEqualToString:rpId]) {
			[out addObject:p];
		}
	}
	return out;
}

__attribute__((visibility("default")))
void simauth_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		g_auth_dir = [NSString stringWithUTF8String:simhw_dir_override];
	}
	Class laCtx = NSClassFromString(@"LAContext");
	if (!laCtx) return;
	Method mBio = class_getInstanceMethod(laCtx, NSSelectorFromString(@"biometryType"));
	if (mBio) {
		orig_biometryType = (NSInteger (*)(id, SEL))method_getImplementation(mBio);
		method_setImplementation(mBio, (IMP)hook_biometryType);
	}
	Method mCan = class_getInstanceMethod(laCtx, NSSelectorFromString(@"canEvaluatePolicy:error:"));
	if (mCan) {
		orig_canEvaluate = (BOOL (*)(id, SEL, NSInteger, NSError**))method_getImplementation(mCan);
		method_setImplementation(mCan, (IMP)hook_canEvaluate);
	}
	Method mEval = class_getInstanceMethod(laCtx, NSSelectorFromString(@"evaluatePolicy:localizedReason:reply:"));
	if (mEval) {
		orig_evaluate = (void (*)(id, SEL, NSInteger, NSString*, void (^)(BOOL, NSError*)))method_getImplementation(mEval);
		method_setImplementation(mEval, (IMP)hook_evaluate);
	}
}
