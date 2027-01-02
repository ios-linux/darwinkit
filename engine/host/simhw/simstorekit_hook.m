// Wave S Virtual Hardware Suite (simstorekit): storekitd private local-testing certificate hook,
// StoreKit / StoreKit 2 runtime hooks (SKProductsRequest, SKPaymentQueue, ASDStoreKitClient),
// and local ES256 JWS transaction verifier.
//
// Reads $X86SIM_SIMHW_DIR/storekit/StoreKitTestCertificate.der and storekit-local.json.
// Explicitly NEVER opens, reads, or modifies TrustStore.sqlite3.
#import <Foundation/Foundation.h>
#import <Security/Security.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include "simhw_jws.h"
#include "simhw_proto.h"
#include <sys/stat.h>

static NSString* g_simhw_dir;
static NSData* g_cached_cert_der;
static struct timespec g_cert_mtime;
static NSDictionary* g_cached_state;
static struct timespec g_state_mtime;
static NSHashTable* g_payment_observers;

static NSString* simhw_root(void) {
	@synchronized([NSProcessInfo class]) {
		if (!g_simhw_dir.length) {
			const char* env = getenv(SIMHW_ENV_DIR);
			g_simhw_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
		}
		return [g_simhw_dir copy];
	}
}

__attribute__((visibility("default")))
NSData* simstorekit_copy_local_cert_der(void) {
	NSString* path = [simhw_root() stringByAppendingPathComponent:@SIMHW_FILE_STOREKIT_CERT];
	@synchronized([NSProcessInfo class]) {
		struct stat st;
		if (stat(path.fileSystemRepresentation, &st) != 0) {
			g_cached_cert_der = nil;
			memset(&g_cert_mtime, 0, sizeof(g_cert_mtime));
			return nil;
		}
		if (g_cached_cert_der &&
		    st.st_mtimespec.tv_sec == g_cert_mtime.tv_sec &&
		    st.st_mtimespec.tv_nsec == g_cert_mtime.tv_nsec) {
			return [g_cached_cert_der copy];
		}
		g_cert_mtime = st.st_mtimespec;
		g_cached_cert_der = [NSData dataWithContentsOfFile:path];
		return [g_cached_cert_der copy];
	}
}

__attribute__((visibility("default")))
NSDictionary* simstorekit_local_state(void) {
	NSString* path = [simhw_root() stringByAppendingPathComponent:@SIMHW_FILE_STOREKIT_STATE];
	@synchronized([NSProcessInfo class]) {
		struct stat st;
		if (stat(path.fileSystemRepresentation, &st) != 0) {
			g_cached_state = nil;
			memset(&g_state_mtime, 0, sizeof(g_state_mtime));
			return nil;
		}
		if (g_cached_state &&
		    st.st_mtimespec.tv_sec == g_state_mtime.tv_sec &&
		    st.st_mtimespec.tv_nsec == g_state_mtime.tv_nsec) {
			return g_cached_state;
		}
		g_state_mtime = st.st_mtimespec;
		NSData* data = [NSData dataWithContentsOfFile:path];
		id obj = data.length ? [NSJSONSerialization JSONObjectWithData:data options:0 error:nil] : nil;
		g_cached_state = [obj isKindOfClass:NSDictionary.class] ? obj : nil;
		return g_cached_state;
	}
}

__attribute__((visibility("default")))
bool simstorekit_verify_local_jws(const char* jws, char* payload_out, size_t payload_cap) {
	if (!jws || !jws[0]) return false;
	simhw_jws_parsed_t parsed;
	if (!simhw_jws_parse_es256(jws, &parsed)) return false;

	NSData* certDer = simstorekit_copy_local_cert_der();
	if (!certDer.length) return false;

	SecCertificateRef cert = SecCertificateCreateWithData(kCFAllocatorDefault, (__bridge CFDataRef)certDer);
	if (!cert) return false;
	SecKeyRef pubKey = SecCertificateCopyKey(cert);
	CFRelease(cert);
	if (!pubKey) return false;

	uint8_t sigDer[80];
	size_t sigDerLen = 0;
	bool ok = false;
	if (simhw_ecdsa_p1363_to_der(parsed.sig_raw, sigDer, sizeof(sigDer), &sigDerLen)) {
		CFDataRef msg = CFDataCreate(kCFAllocatorDefault, (const UInt8*)jws, (CFIndex)parsed.signing_input_len);
		CFDataRef sig = CFDataCreate(kCFAllocatorDefault, sigDer, (CFIndex)sigDerLen);
		if (msg && sig) {
			CFErrorRef err = NULL;
			ok = SecKeyVerifySignature(pubKey, kSecKeyAlgorithmECDSASignatureMessageX962SHA256, msg, sig, &err);
			if (err) CFRelease(err);
		}
		if (msg) CFRelease(msg);
		if (sig) CFRelease(sig);
	}
	CFRelease(pubKey);

	if (ok && payload_out && payload_cap > 0) {
		size_t n = strlen(parsed.payload_json);
		if (n >= payload_cap) n = payload_cap - 1;
		memcpy(payload_out, parsed.payload_json, n);
		payload_out[n] = '\0';
	}
	return ok;
}

// ---- StoreKit proxy objects for local catalog & ES256 JWS transactions ----

@interface X86SimSKProduct : NSObject
@property (copy) NSString* productIdentifier;
@property (copy) NSString* localizedTitle;
@property (copy) NSString* localizedDescription;
@property (strong) NSDecimalNumber* price;
@property (strong) NSLocale* priceLocale;
@property (copy) NSString* subscriptionGroupIdentifier;
@property (assign) BOOL isFamilyShareable;
@end

@implementation X86SimSKProduct
@end

@interface X86SimSKProductsResponse : NSObject
@property (strong) NSArray<X86SimSKProduct*>* products;
@property (strong) NSArray<NSString*>* invalidProductIdentifiers;
@end

@implementation X86SimSKProductsResponse
@end

@interface X86SimSKPaymentTransaction : NSObject
@property (strong) id payment;
@property (copy) NSString* transactionIdentifier;
@property (strong) NSDate* transactionDate;
@property (assign) NSInteger transactionState; // 1 = SKPaymentTransactionStatePurchased
@property (strong) NSError* error;
@property (copy) NSString* jwsRepresentation;
@end

@implementation X86SimSKPaymentTransaction
@end

static NSArray<X86SimSKProduct*>* build_sk_products(NSDictionary* state, NSSet<NSString*>* requested, NSMutableArray<NSString*>* invalidOut) {
	NSDictionary* catalog = [state[@"catalog"] isKindOfClass:NSDictionary.class] ? state[@"catalog"] : nil;
	NSArray* items = [catalog[@"products"] isKindOfClass:NSArray.class] ? catalog[@"products"] : nil;
	NSMutableDictionary<NSString*, NSDictionary*>* byId = [NSMutableDictionary dictionary];
	for (NSDictionary* item in items) {
		if ([item isKindOfClass:NSDictionary.class] && [item[@"product_id"] isKindOfClass:NSString.class]) {
			byId[item[@"product_id"]] = item;
		}
	}
	NSMutableArray<X86SimSKProduct*>* found = [NSMutableArray array];
	NSLocale* locale = [NSLocale localeWithLocaleIdentifier:@"en_US"];
	for (NSString* pid in requested) {
		NSDictionary* info = byId[pid];
		if (!info) {
			[invalidOut addObject:pid];
			continue;
		}
		X86SimSKProduct* prod = [X86SimSKProduct new];
		prod.productIdentifier = pid;
		prod.localizedTitle = [info[@"display_name"] isKindOfClass:NSString.class]
			? info[@"display_name"]
			: ([info[@"reference_name"] isKindOfClass:NSString.class] ? info[@"reference_name"] : pid);
		prod.localizedDescription = [info[@"description"] isKindOfClass:NSString.class] ? info[@"description"] : @"";
		NSString* priceStr = [info[@"display_price"] isKindOfClass:NSString.class] ? info[@"display_price"] : @"0.99";
		NSDecimalNumber* dec = [NSDecimalNumber decimalNumberWithString:priceStr];
		prod.price = (dec && ![dec isEqualToNumber:NSDecimalNumber.notANumber]) ? dec : [NSDecimalNumber zero];
		prod.priceLocale = locale;
		if ([info[@"subscription_group_id"] isKindOfClass:NSString.class]) {
			prod.subscriptionGroupIdentifier = info[@"subscription_group_id"];
		}
		prod.isFamilyShareable = [info[@"family_shareable"] boolValue];
		[found addObject:prod];
	}
	return found;
}

static char kSKReqProductIdsKey;

@interface X86SimSKHookMethods : NSObject
- (instancetype)x86sim_initWithProductIdentifiers:(NSSet*)ids __attribute__((objc_method_family(init)));
@end

@implementation X86SimSKHookMethods
- (instancetype)x86sim_initWithProductIdentifiers:(NSSet*)ids {
	id r = [self x86sim_initWithProductIdentifiers:ids];
	if (r && [ids isKindOfClass:NSSet.class]) {
		objc_setAssociatedObject(r, &kSKReqProductIdsKey, [ids copy], OBJC_ASSOCIATION_COPY_NONATOMIC);
	}
	return r;
}
@end

static void install_storekit_hooks(void) {
	static NSMutableSet<NSValue*>* hooked;
	@synchronized([X86SimSKProduct class]) {
		if (!hooked) hooked = [NSMutableSet set];
		if (!g_payment_observers) g_payment_observers = [NSHashTable weakObjectsHashTable];

		// 1. Hook storekitd's private local-testing certificate provider (never touching TrustStore.sqlite3).
		const char* cert_classes[] = {
			"OctaneCertificateProvider",
			"SKTestCertificateProvider",
			"StoreKitTestingCertificate",
			NULL,
		};
		SEL certSel = NSSelectorFromString(@"localTestingCertificateData");
		for (int i = 0; cert_classes[i]; i++) {
			Class cls = objc_getClass(cert_classes[i]);
			if (!cls) continue;
			Method m = class_getInstanceMethod(cls, certSel) ?: class_getClassMethod(cls, certSel);
			if (m && ![hooked containsObject:[NSValue valueWithPointer:m]]) {
				[hooked addObject:[NSValue valueWithPointer:m]];
				NSData* (*orig)(id, SEL) = (NSData* (*)(id, SEL))method_getImplementation(m);
				method_setImplementation(m, imp_implementationWithBlock(^NSData*(id self) {
					NSData* local = simstorekit_copy_local_cert_der();
					if (local.length) return local;
					return orig ? orig(self, certSel) : nil;
				}));
			}
		}

		// 2. Hook SKProductsRequest (initWithProductIdentifiers: + start) to answer from storekit-local.json.
		Class reqCls = NSClassFromString(@"SKProductsRequest");
		if (reqCls) {
			SEL initSel = NSSelectorFromString(@"initWithProductIdentifiers:");
			SEL swizSel = @selector(x86sim_initWithProductIdentifiers:);
			Method mInit = class_getInstanceMethod(reqCls, initSel);
			if (mInit && ![hooked containsObject:[NSValue valueWithPointer:mInit]]) {
				Method mHelper = class_getInstanceMethod(X86SimSKHookMethods.class, swizSel);
				if (mHelper && class_addMethod(reqCls, swizSel, method_getImplementation(mHelper), method_getTypeEncoding(mHelper))) {
					Method mAdded = class_getInstanceMethod(reqCls, swizSel);
					if (mAdded) {
						[hooked addObject:[NSValue valueWithPointer:mInit]];
						[hooked addObject:[NSValue valueWithPointer:mAdded]];
						method_exchangeImplementations(mInit, mAdded);
					}
				}
			}
			Method mStart = class_getInstanceMethod(reqCls, NSSelectorFromString(@"start"));
			if (mStart && ![hooked containsObject:[NSValue valueWithPointer:mStart]]) {
				[hooked addObject:[NSValue valueWithPointer:mStart]];
				void (*orig)(id, SEL) = (void (*)(id, SEL))method_getImplementation(mStart);
				method_setImplementation(mStart, imp_implementationWithBlock(^(id self) {
					NSDictionary* state = simstorekit_local_state();
					NSSet<NSString*>* ids = objc_getAssociatedObject(self, &kSKReqProductIdsKey);
					if (state && ids.count) {
						NSMutableArray<NSString*>* invalid = [NSMutableArray array];
						NSArray<X86SimSKProduct*>* prods = build_sk_products(state, ids, invalid);
						X86SimSKProductsResponse* resp = [X86SimSKProductsResponse new];
						resp.products = prods;
						resp.invalidProductIdentifiers = invalid;
						id del = [self respondsToSelector:NSSelectorFromString(@"delegate")]
							? ((id (*)(id, SEL))objc_msgSend)(self, NSSelectorFromString(@"delegate")) : nil;
						dispatch_async(dispatch_get_main_queue(), ^{
							SEL recvSel = NSSelectorFromString(@"productsRequest:didReceiveResponse:");
							if (del && [del respondsToSelector:recvSel]) {
								((void (*)(id, SEL, id, id))objc_msgSend)(del, recvSel, self, resp);
							}
							SEL finSel = NSSelectorFromString(@"requestDidFinish:");
							if (del && [del respondsToSelector:finSel]) {
								((void (*)(id, SEL, id))objc_msgSend)(del, finSel, self);
							}
						});
						return;
					}
					if (orig) orig(self, NSSelectorFromString(@"start"));
				}));
			}
		}

		// 3. Hook SKPaymentQueue (+canMakePayments, -addTransactionObserver:, -addPayment:) for local transactions.
		Class pqCls = NSClassFromString(@"SKPaymentQueue");
		if (pqCls) {
			Method mCan = class_getClassMethod(pqCls, NSSelectorFromString(@"canMakePayments"));
			if (mCan && ![hooked containsObject:[NSValue valueWithPointer:mCan]]) {
				[hooked addObject:[NSValue valueWithPointer:mCan]];
				BOOL (*orig)(id, SEL) = (BOOL (*)(id, SEL))method_getImplementation(mCan);
				method_setImplementation(mCan, imp_implementationWithBlock(^BOOL(id self) {
					if (simstorekit_local_state()) return YES;
					return orig ? orig(self, NSSelectorFromString(@"canMakePayments")) : NO;
				}));
			}
			Method mObs = class_getInstanceMethod(pqCls, NSSelectorFromString(@"addTransactionObserver:"));
			if (mObs && ![hooked containsObject:[NSValue valueWithPointer:mObs]]) {
				[hooked addObject:[NSValue valueWithPointer:mObs]];
				void (*orig)(id, SEL, id) = (void (*)(id, SEL, id))method_getImplementation(mObs);
				method_setImplementation(mObs, imp_implementationWithBlock(^(id self, id obs) {
					if (obs) {
						@synchronized([X86SimSKProduct class]) { [g_payment_observers addObject:obs]; }
					}
					if (orig) orig(self, NSSelectorFromString(@"addTransactionObserver:"), obs);
				}));
			}
			Method mPay = class_getInstanceMethod(pqCls, NSSelectorFromString(@"addPayment:"));
			if (mPay && ![hooked containsObject:[NSValue valueWithPointer:mPay]]) {
				[hooked addObject:[NSValue valueWithPointer:mPay]];
				void (*orig)(id, SEL, id) = (void (*)(id, SEL, id))method_getImplementation(mPay);
				method_setImplementation(mPay, imp_implementationWithBlock(^(id self, id payment) {
					NSDictionary* state = simstorekit_local_state();
					NSString* pid = [payment respondsToSelector:NSSelectorFromString(@"productIdentifier")]
						? ((id (*)(id, SEL))objc_msgSend)(payment, NSSelectorFromString(@"productIdentifier")) : nil;
					if (state && pid.length) {
						NSArray* txs = [state[@"transactions"] isKindOfClass:NSArray.class] ? state[@"transactions"] : @[];
						NSDictionary* matchTx = nil;
						for (NSDictionary* t in txs) {
							if ([t isKindOfClass:NSDictionary.class] && [t[@"product_id"] isEqualToString:pid]) {
								NSString* jws = [t[@"jws"] isKindOfClass:NSString.class] ? t[@"jws"] : nil;
								if (jws.length && simstorekit_verify_local_jws(jws.UTF8String, NULL, 0)) {
									matchTx = t;
								}
							}
						}
						X86SimSKPaymentTransaction* tx = [X86SimSKPaymentTransaction new];
						tx.payment = payment;
						tx.transactionIdentifier = matchTx[@"transaction_id"] ?: [NSString stringWithFormat:@"simhw-%@", [NSUUID UUID].UUIDString];
						tx.transactionDate = [NSDate date];
						tx.transactionState = 1; // Purchased
						tx.jwsRepresentation = matchTx[@"jws"];
						NSArray* observers = nil;
						@synchronized([X86SimSKProduct class]) { observers = g_payment_observers.allObjects; }
						dispatch_async(dispatch_get_main_queue(), ^{
							SEL updSel = NSSelectorFromString(@"paymentQueue:updatedTransactions:");
							for (id obs in observers) {
								if ([obs respondsToSelector:updSel]) {
									((void (*)(id, SEL, id, id))objc_msgSend)(obs, updSel, self, @[ tx ]);
								}
							}
						});
						return;
					}
					if (orig) orig(self, NSSelectorFromString(@"addPayment:"), payment);
				}));
			}
		}
	}
}

__attribute__((visibility("default")))
void simstorekit_install_hooks(void) {
	install_storekit_hooks();
}

__attribute__((visibility("default")))
void simstorekit_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		NSString* dir = [NSString stringWithUTF8String:simhw_dir_override];
		@synchronized([NSProcessInfo class]) {
			g_simhw_dir = [dir copy];
		}
	}
	install_storekit_hooks();
}
