// Wave S Virtual Hardware Suite (simauth): LocalAuthentication (LAContext) Biometrics++,
// AuthenticationServices (ASAuthorizationController) WebAuthn Passkeys assertion signer,
// and SecTrust staged root certificate anchor injector (NEVER mutating TrustStore.sqlite3).
#import <Foundation/Foundation.h>
#import <CommonCrypto/CommonDigest.h>
#import <Security/Security.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include "simhw_jws.h"
#include "simhw_proto.h"
#include <dirent.h>
#include <dlfcn.h>
#include <mach/mach.h>
#include <mach/vm_map.h>
#include <mach-o/dyld.h>
#include <mach-o/loader.h>
#include <pthread.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

static NSString* g_auth_dir;
static NSDictionary* g_auth_cfg;
static struct timespec g_auth_mtime;
static NSArray* g_staged_anchors; // NSArray of bridged SecCertificateRef
static struct timespec g_certs_dir_mtime;

enum {
	SIMAUTH_ERR_AUTH_FAILED  = -1,
	SIMAUTH_ERR_USER_CANCEL  = -2,
	SIMAUTH_ERR_NOT_ENROLLED = -7,
	SIMAUTH_ERR_LOCKOUT      = -8,
};

enum {
	SIMAUTH_BIO_NONE    = 0,
	SIMAUTH_BIO_TOUCHID = 1,
	SIMAUTH_BIO_FACEID  = 2,
	SIMAUTH_BIO_OPTICID = 4,
};

static NSString* auth_root(void) {
	@synchronized([NSProcessInfo class]) {
		if (!g_auth_dir.length) {
			const char* env = getenv(SIMHW_ENV_DIR);
			g_auth_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
		}
		return [g_auth_dir copy];
	}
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

// Loads staged X.509 DER certificates from $X86SIM_SIMHW_DIR/auth-certs/*.der.
static NSArray* load_staged_root_certs(void) {
	NSString* dir = [auth_root() stringByAppendingPathComponent:@SIMHW_FILE_AUTH_CERTS_DIR];
	@synchronized([NSProcessInfo class]) {
		struct stat st;
		if (stat(dir.fileSystemRepresentation, &st) != 0) {
			g_staged_anchors = nil;
			memset(&g_certs_dir_mtime, 0, sizeof(g_certs_dir_mtime));
			return nil;
		}
		if (g_staged_anchors &&
		    st.st_mtimespec.tv_sec == g_certs_dir_mtime.tv_sec &&
		    st.st_mtimespec.tv_nsec == g_certs_dir_mtime.tv_nsec) {
			return g_staged_anchors;
		}
		g_certs_dir_mtime = st.st_mtimespec;
		NSMutableArray* certs = [NSMutableArray array];
		DIR* d = opendir(dir.fileSystemRepresentation);
		if (d) {
			struct dirent* ent;
			while ((ent = readdir(d)) != NULL) {
				NSString* name = [NSString stringWithUTF8String:ent->d_name];
				if (![name hasSuffix:@".der"] || [name hasPrefix:@"."]) continue;
				NSData* der = [NSData dataWithContentsOfFile:[dir stringByAppendingPathComponent:name]];
				if (!der.length) continue;
				SecCertificateRef c = SecCertificateCreateWithData(kCFAllocatorDefault, (__bridge CFDataRef)der);
				if (c) {
					[certs addObject:(__bridge_transfer id)c];
				}
			}
			closedir(d);
		}
		g_staged_anchors = certs.count ? [certs copy] : nil;
		return g_staged_anchors;
	}
}

// Applies staged X.509 root certificates to a SecTrustRef without ever modifying TrustStore.sqlite3.
__attribute__((visibility("default")))
bool simauth_apply_staged_anchors(SecTrustRef trust) {
	if (!trust) return false;
	NSArray* anchors = load_staged_root_certs();
	if (!anchors.count) return false;
	OSStatus s1 = SecTrustSetAnchorCertificates(trust, (__bridge CFArrayRef)anchors);
	OSStatus s2 = SecTrustSetAnchorCertificatesOnly(trust, false);
	return s1 == errSecSuccess && s2 == errSecSuccess;
}

// Runtime Mach-O symbol-pointer rebinding for SecTrustEvaluateWithError & SecTrustEvaluateAsyncWithError
// (works reliably even when libsimhw.dylib is dlopen'd rather than DYLD_INSERT_LIBRARIES'd).
static bool (*g_orig_SecTrustEvaluateWithError)(SecTrustRef, CFErrorRef*);
static OSStatus (*g_orig_SecTrustEvaluateAsyncWithError)(SecTrustRef, dispatch_queue_t, SecTrustWithErrorCallback);

static bool simauth_SecTrustEvaluateWithError(SecTrustRef trust, CFErrorRef* error) {
	(void)simauth_apply_staged_anchors(trust);
	return g_orig_SecTrustEvaluateWithError ? g_orig_SecTrustEvaluateWithError(trust, error)
		: SecTrustEvaluateWithError(trust, error);
}

static OSStatus simauth_SecTrustEvaluateAsyncWithError(SecTrustRef trust, dispatch_queue_t queue, SecTrustWithErrorCallback result) {
	(void)simauth_apply_staged_anchors(trust);
	return g_orig_SecTrustEvaluateAsyncWithError ? g_orig_SecTrustEvaluateAsyncWithError(trust, queue, result)
		: SecTrustEvaluateAsyncWithError(trust, queue, result);
}

static void rebind_sym_in_image(const struct mach_header_64* mh, intptr_t slide, void* from, void* to) {
	if (!mh || !from || !to || from == to) return;
	long page = sysconf(_SC_PAGESIZE);
	if (page <= 0) return;
	const uint8_t* p = (const uint8_t*)(mh + 1);
	for (uint32_t i = 0; i < mh->ncmds; i++) {
		const struct load_command* lc = (const void*)p;
		if (lc->cmdsize < sizeof(*lc)) break;
		if (lc->cmd == LC_SEGMENT_64) {
			const struct segment_command_64* sg = (const void*)lc;
			const struct section_64* s = (const void*)(sg + 1);
			for (uint32_t j = 0; j < sg->nsects; j++, s++) {
				uint32_t type = s->flags & SECTION_TYPE;
				if (type != S_NON_LAZY_SYMBOL_POINTERS && type != S_LAZY_SYMBOL_POINTERS &&
				    strncmp(s->sectname, "__got", 16) && strncmp(s->sectname, "__auth_got", 16) &&
				    strncmp(s->sectname, "__la_symbol_ptr", 16))
					continue;
				void** v = (void**)(s->addr + slide);
				size_t count = s->size / sizeof(void*);
				for (size_t k = 0; k < count; k++) {
					if (v[k] != from) continue;
					uintptr_t a = (uintptr_t)&v[k] & ~(uintptr_t)(page - 1);
					bool writable = mprotect((void*)a, (size_t)page, PROT_READ | PROT_WRITE) == 0;
					if (!writable) {
						writable = vm_protect(mach_task_self(), (vm_address_t)a, (vm_size_t)page,
							FALSE, VM_PROT_READ | VM_PROT_WRITE | VM_PROT_COPY) == KERN_SUCCESS;
					}
					if (!writable) continue;
					v[k] = to;
					if (!strncmp(sg->segname, "__DATA_CONST", 16)) mprotect((void*)a, (size_t)page, PROT_READ);
				}
			}
		}
		p += lc->cmdsize;
	}
}

static pthread_mutex_t g_rebind_mu = PTHREAD_MUTEX_INITIALIZER;

static void install_sectrust_rebinds(void) {
	if (!load_staged_root_certs().count) return;
	pthread_mutex_lock(&g_rebind_mu);
	if (!g_orig_SecTrustEvaluateWithError) {
		g_orig_SecTrustEvaluateWithError = dlsym(RTLD_DEFAULT, "SecTrustEvaluateWithError");
	}
	if (!g_orig_SecTrustEvaluateAsyncWithError) {
		g_orig_SecTrustEvaluateAsyncWithError = dlsym(RTLD_DEFAULT, "SecTrustEvaluateAsyncWithError");
	}
	Dl_info selfInfo;
	const void* selfBase = dladdr((const void*)&simauth_SecTrustEvaluateWithError, &selfInfo) ? selfInfo.dli_fbase : NULL;
	uint32_t nimg = _dyld_image_count();
	for (uint32_t i = 0; i < nimg; i++) {
		const struct mach_header* mh = _dyld_get_image_header(i);
		if (!mh || mh->magic != MH_MAGIC_64 || (const void*)mh == selfBase) continue;
		intptr_t slide = _dyld_get_image_vmaddr_slide(i);
		if (g_orig_SecTrustEvaluateWithError) {
			rebind_sym_in_image((const struct mach_header_64*)mh, slide,
				(void*)g_orig_SecTrustEvaluateWithError, (void*)simauth_SecTrustEvaluateWithError);
		}
		if (g_orig_SecTrustEvaluateAsyncWithError) {
			rebind_sym_in_image((const struct mach_header_64*)mh, slide,
				(void*)g_orig_SecTrustEvaluateAsyncWithError, (void*)simauth_SecTrustEvaluateAsyncWithError);
		}
	}
	pthread_mutex_unlock(&g_rebind_mu);
}

// ---- WebAuthn Passkeys proxy & P-256 assertion signing ----

@interface X86SimPasskeyAssertion : NSObject
@property (strong) NSData* credentialID;
@property (strong) NSData* userID;
@property (strong) NSData* rawClientDataJSON;
@property (strong) NSData* rawAuthenticatorData;
@property (strong) NSData* signature;
@end

@implementation X86SimPasskeyAssertion
@end

@interface X86SimAuthorization : NSObject
@property (strong) id provider;
@property (strong) id credential;
@end

@implementation X86SimAuthorization
@end

static NSData* b64url_to_data(NSString* s) {
	if (![s isKindOfClass:NSString.class] || !s.length) return nil;
	size_t cap = s.length + 4;
	NSMutableData* out = [NSMutableData dataWithLength:cap];
	size_t dec_len = 0;
	if (!simhw_b64url_decode(s.UTF8String, strlen(s.UTF8String), out.mutableBytes, cap, &dec_len)) return nil;
	[out setLength:dec_len];
	return out;
}

static const uint8_t* find_uncompressed_p256_bitstring(const uint8_t* buf, size_t len, size_t start) {
	// ASN.1 BIT STRING carrying a 65-byte uncompressed P-256 point: 0x03 0x42 0x00 0x04 <64B XY>
	for (size_t i = start; i + 68 <= len; i++) {
		if (buf[i] == 0x03 && buf[i + 1] == 0x42 && buf[i + 2] == 0x00 && buf[i + 3] == 0x04) {
			return buf + i + 3;
		}
	}
	return NULL;
}

static NSData* sign_passkey_with_pem(NSString* pem, NSString* spkiB64, NSData* message) {
	if (![pem isKindOfClass:NSString.class] || !message.length) return nil;
	NSMutableString* b64 = [NSMutableString string];
	for (NSString* line in [pem componentsSeparatedByCharactersInSet:NSCharacterSet.newlineCharacterSet]) {
		if ([line hasPrefix:@"-----"]) continue;
		[b64 appendString:[line stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet]];
	}
	NSData* pkcs8 = [[NSData alloc] initWithBase64EncodedString:b64 options:0];
	if (pkcs8.length < 34) return nil;
	// Locate 32-byte P-256 private scalar (OCTET STRING tag 0x04 0x20 inside ECPrivateKey).
	const uint8_t* p = pkcs8.bytes;
	const uint8_t* priv = NULL;
	for (size_t i = 0; i + 34 <= pkcs8.length; i++) {
		if (p[i] == 0x04 && p[i + 1] == 0x20) {
			priv = p + i + 2;
			break;
		}
	}
	if (!priv) return nil;
	// Scan strictly AFTER the 32-byte private scalar for ASN.1 BIT STRING {0x03,0x42,0x00,0x04};
	// if PKCS#8 omitted the optional publicKey field, fall back to public_key_spki_b64.
	size_t after_priv = (size_t)(priv - p) + 32u;
	NSData* spkiData = nil;
	const uint8_t* pub = find_uncompressed_p256_bitstring(p, pkcs8.length, after_priv);
	if (!pub && [spkiB64 isKindOfClass:NSString.class] && spkiB64.length) {
		spkiData = [[NSData alloc] initWithBase64EncodedString:spkiB64 options:0];
		if (spkiData.length >= 68) {
			pub = find_uncompressed_p256_bitstring(spkiData.bytes, spkiData.length, 0);
		}
	}
	if (!pub) return nil;
	// Apple SecKeyCreateWithData expects X9.63 format for EC private keys: 0x04 || X || Y || d (97 bytes).
	uint8_t x963[97];
	memcpy(x963, pub, 65);
	memcpy(x963 + 65, priv, 32);
	NSData* keyData = [NSData dataWithBytes:x963 length:sizeof(x963)];
	NSDictionary* attrs = @{
		(__bridge id)kSecAttrKeyType: (__bridge id)kSecAttrKeyTypeECSECPrimeRandom,
		(__bridge id)kSecAttrKeyClass: (__bridge id)kSecAttrKeyClassPrivate,
		(__bridge id)kSecAttrKeySizeInBits: @256,
	};
	CFErrorRef err = NULL;
	SecKeyRef key = SecKeyCreateWithData((__bridge CFDataRef)keyData, (__bridge CFDictionaryRef)attrs, &err);
	if (err) {
		CFRelease(err);
		err = NULL;
	}
	if (!key) return nil;
	CFDataRef sig = SecKeyCreateSignature(key, kSecKeyAlgorithmECDSASignatureMessageX962SHA256,
		(__bridge CFDataRef)message, &err);
	CFRelease(key);
	if (err) {
		CFRelease(err);
		err = NULL;
	}
	return (__bridge_transfer NSData*)sig;
}

__attribute__((visibility("default")))
NSArray<NSDictionary*>* simauth_passkeys_for_rp(NSString* rpId) {
	NSDictionary* cfg = load_auth_config();
	NSArray* all = [cfg[@"passkeys"] isKindOfClass:NSArray.class] ? cfg[@"passkeys"] : nil;
	if (!all.count) return @[];
	NSMutableArray* out = [NSMutableArray array];
	for (NSDictionary* p in all) {
		if (![p isKindOfClass:NSDictionary.class]) continue;
		if (!rpId.length || [p[@"rp_id"] isEqualToString:rpId]) [out addObject:p];
	}
	return out;
}

static void install_auth_hooks(void) {
	static NSMutableSet<NSValue*>* hooked;
	@synchronized([X86SimPasskeyAssertion class]) {
		if (!hooked) hooked = [NSMutableSet set];

		// 1. LAContext Biometrics++ hooks
		Class laCtx = NSClassFromString(@"LAContext");
		if (laCtx) {
			Method mBio = class_getInstanceMethod(laCtx, NSSelectorFromString(@"biometryType"));
			if (mBio && ![hooked containsObject:[NSValue valueWithPointer:mBio]]) {
				[hooked addObject:[NSValue valueWithPointer:mBio]];
				NSInteger (*orig)(id, SEL) = (NSInteger (*)(id, SEL))method_getImplementation(mBio);
				method_setImplementation(mBio, imp_implementationWithBlock(^NSInteger(id self) {
					NSDictionary* cfg = load_auth_config();
					if (cfg) {
						NSString* bio = [cfg[@"biometry"] isKindOfClass:NSString.class] ? cfg[@"biometry"] : @"faceid";
						if ([bio isEqualToString:@"touchid"]) return SIMAUTH_BIO_TOUCHID;
						if ([bio isEqualToString:@"faceid"]) return SIMAUTH_BIO_FACEID;
						if ([bio isEqualToString:@"opticid"]) return SIMAUTH_BIO_OPTICID;
						return SIMAUTH_BIO_NONE;
					}
					return orig ? orig(self, NSSelectorFromString(@"biometryType")) : SIMAUTH_BIO_NONE;
				}));
			}
			Method mCan = class_getInstanceMethod(laCtx, NSSelectorFromString(@"canEvaluatePolicy:error:"));
			if (mCan && ![hooked containsObject:[NSValue valueWithPointer:mCan]]) {
				[hooked addObject:[NSValue valueWithPointer:mCan]];
				BOOL (*orig)(id, SEL, NSInteger, NSError**) = (BOOL (*)(id, SEL, NSInteger, NSError**))method_getImplementation(mCan);
				method_setImplementation(mCan, imp_implementationWithBlock(^BOOL(id self, NSInteger policy, NSError** error) {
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
					return orig ? orig(self, NSSelectorFromString(@"canEvaluatePolicy:error:"), policy, error) : NO;
				}));
			}
			Method mEval = class_getInstanceMethod(laCtx, NSSelectorFromString(@"evaluatePolicy:localizedReason:reply:"));
			if (mEval && ![hooked containsObject:[NSValue valueWithPointer:mEval]]) {
				[hooked addObject:[NSValue valueWithPointer:mEval]];
				void (*orig)(id, SEL, NSInteger, NSString*, void (^)(BOOL, NSError*)) =
					(void (*)(id, SEL, NSInteger, NSString*, void (^)(BOOL, NSError*)))method_getImplementation(mEval);
				method_setImplementation(mEval, imp_implementationWithBlock(^(id self, NSInteger policy, NSString* reason, void (^reply)(BOOL, NSError*)) {
					NSDictionary* cfg = load_auth_config();
					if (cfg && reply) {
						NSString* mode = [cfg[@"policy"] isKindOfClass:NSString.class] ? cfg[@"policy"] : @"match";
						BOOL enrolled = [cfg[@"enrolled"] boolValue];
						dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
							if (!enrolled || [mode isEqualToString:@"notenrolled"]) {
								reply(NO, [NSError errorWithDomain:@"com.apple.LocalAuthentication" code:SIMAUTH_ERR_NOT_ENROLLED
								                          userInfo:@{ NSLocalizedDescriptionKey: @"Biometry is not enrolled." }]);
							} else if ([mode isEqualToString:@"match"]) {
								reply(YES, nil);
							} else if ([mode isEqualToString:@"lockout"]) {
								reply(NO, [NSError errorWithDomain:@"com.apple.LocalAuthentication" code:SIMAUTH_ERR_LOCKOUT
								                          userInfo:@{ NSLocalizedDescriptionKey: @"Biometry is locked out." }]);
							} else if ([mode isEqualToString:@"cancel"]) {
								reply(NO, [NSError errorWithDomain:@"com.apple.LocalAuthentication" code:SIMAUTH_ERR_USER_CANCEL
								                          userInfo:@{ NSLocalizedDescriptionKey: @"Canceled by user." }]);
							} else {
								reply(NO, [NSError errorWithDomain:@"com.apple.LocalAuthentication" code:SIMAUTH_ERR_AUTH_FAILED
								                          userInfo:@{ NSLocalizedDescriptionKey: @"Biometric authentication failed." }]);
							}
						});
						return;
					}
					if (orig) orig(self, NSSelectorFromString(@"evaluatePolicy:localizedReason:reply:"), policy, reason, reply);
				}));
			}
		}

		// 2. ASAuthorizationController -performRequests -> WebAuthn Passkeys assertion delivery
		Class asCls = NSClassFromString(@"ASAuthorizationController");
		if (asCls) {
			Method mPerf = class_getInstanceMethod(asCls, NSSelectorFromString(@"performRequests"));
			if (mPerf && ![hooked containsObject:[NSValue valueWithPointer:mPerf]]) {
				[hooked addObject:[NSValue valueWithPointer:mPerf]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mPerf);
				method_setImplementation(mPerf, imp_implementationWithBlock(^(id self) {
					NSArray* reqs = [self respondsToSelector:NSSelectorFromString(@"authorizationRequests")]
						? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"authorizationRequests")) : nil;
					for (id req in reqs) {
						id provider = [req respondsToSelector:NSSelectorFromString(@"provider")]
							? ((id (*)(id, SEL))objc_msgSend)(req, NSSelectorFromString(@"provider")) : nil;
						NSString* rpId = [provider respondsToSelector:NSSelectorFromString(@"relyingPartyIdentifier")]
							? ((id (*)(id, SEL))objc_msgSend)(provider, NSSelectorFromString(@"relyingPartyIdentifier")) : nil;
						NSArray<NSDictionary*>* pks = rpId.length ? simauth_passkeys_for_rp(rpId) : nil;
						if (!pks.count) continue;
						NSDictionary* pk = pks.firstObject;
						NSData* challenge = [req respondsToSelector:NSSelectorFromString(@"challenge")]
							? ((id (*)(id, SEL))objc_msgSend)(req, NSSelectorFromString(@"challenge")) : [NSData data];
						char chalB64[512] = { 0 };
						if (challenge.length) {
							simhw_b64url_encode(challenge.bytes, challenge.length, chalB64, sizeof(chalB64));
						}
						NSString* clientJson = [NSString stringWithFormat:
							@"{\"type\":\"webauthn.get\",\"challenge\":\"%s\",\"origin\":\"https://%@\",\"crossOrigin\":false}",
							chalB64, rpId];
						NSData* clientData = [clientJson dataUsingEncoding:NSUTF8StringEncoding];
						uint8_t rpHash[CC_SHA256_DIGEST_LENGTH];
						NSData* rpBytes = [rpId dataUsingEncoding:NSUTF8StringEncoding];
						CC_SHA256(rpBytes.bytes, (CC_LONG)rpBytes.length, rpHash);
						NSMutableData* authData = [NSMutableData dataWithBytes:rpHash length:sizeof(rpHash)];
						uint8_t tail[5] = { 0x05, 0, 0, 0, 1 }; // UP|UV + signCount=1
						[authData appendBytes:tail length:sizeof(tail)];
						uint8_t cdHash[CC_SHA256_DIGEST_LENGTH];
						CC_SHA256(clientData.bytes, (CC_LONG)clientData.length, cdHash);
						NSMutableData* toSign = [authData mutableCopy];
						[toSign appendBytes:cdHash length:sizeof(cdHash)];

						NSData* sig = sign_passkey_with_pem(pk[@"private_key_pem"], pk[@"public_key_spki_b64"], toSign);
						if (!sig.length) continue;

						X86SimPasskeyAssertion* cred = [X86SimPasskeyAssertion new];
						cred.credentialID = b64url_to_data(pk[@"credential_id"]) ?: [NSData data];
						cred.userID = [pk[@"user_id"] isKindOfClass:NSString.class]
							? [pk[@"user_id"] dataUsingEncoding:NSUTF8StringEncoding] : [NSData data];
						cred.rawClientDataJSON = clientData;
						cred.rawAuthenticatorData = authData;
						cred.signature = sig;

						X86SimAuthorization* auth = [X86SimAuthorization new];
						auth.provider = provider;
						auth.credential = cred;

						id del = [self respondsToSelector:NSSelectorFromString(@"delegate")]
							? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"delegate")) : nil;
						SEL okSel = NSSelectorFromString(@"authorizationController:didCompleteWithAuthorization:");
						if (del && [del respondsToSelector:okSel]) {
							dispatch_async(dispatch_get_main_queue(), ^{
								((void (*)(id, SEL, id, id))objc_msgSend)(del, okSel, self, auth);
							});
							return;
						}
					}
					if (orig) orig(self, NSSelectorFromString(@"performRequests"));
				}));
			}
		}
	}
}

__attribute__((visibility("default")))
void simauth_install_hooks(void) {
	install_auth_hooks();
	install_sectrust_rebinds();
}

__attribute__((visibility("default")))
void simauth_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		NSString* dir = [NSString stringWithUTF8String:simhw_dir_override];
		@synchronized([NSProcessInfo class]) {
			g_auth_dir = [dir copy];
		}
	}
	install_auth_hooks();
	install_sectrust_rebinds();
}
