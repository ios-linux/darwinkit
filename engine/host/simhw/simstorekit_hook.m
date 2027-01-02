// Wave S Virtual Hardware Suite (simstorekit): storekitd private local-testing certificate hook
// & StoreKit 2 local ES256 JWS transaction verifier.
//
// Reads $X86SIM_SIMHW_DIR/storekit/StoreKitTestCertificate.der and storekit-local.json.
// Explicitly NEVER opens, reads, or modifies TrustStore.sqlite3.
#import <Foundation/Foundation.h>
#import <Security/Security.h>
#import <objc/runtime.h>
#include "simhw_jws.h"
#include "simhw_proto.h"
#include <sys/stat.h>

static NSString* g_simhw_dir;
static NSData* g_cached_cert_der;
static struct timespec g_cert_mtime;
static NSDictionary* g_cached_state;
static struct timespec g_state_mtime;

static NSString* simhw_root(void) {
	if (g_simhw_dir.length) return g_simhw_dir;
	const char* env = getenv(SIMHW_ENV_DIR);
	g_simhw_dir = (env && env[0]) ? [NSString stringWithUTF8String:env] : @SIMHW_DEFAULT_DIR;
	return g_simhw_dir;
}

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

static NSData* (*orig_localCert)(id, SEL);
static NSData* hook_localCert(id self, SEL _cmd) {
	NSData* local = simstorekit_copy_local_cert_der();
	if (local.length) return local;
	return orig_localCert ? orig_localCert(self, _cmd) : nil;
}

__attribute__((visibility("default")))
void simstorekit_start(const char* simhw_dir_override) {
	if (simhw_dir_override && simhw_dir_override[0]) {
		g_simhw_dir = [NSString stringWithUTF8String:simhw_dir_override];
	}
	// Hook storekitd's private local-testing certificate provider if present in this process.
	const char* candidate_classes[] = {
		"OctaneCertificateProvider",
		"SKTestCertificateProvider",
		"StoreKitTestingCertificate",
		NULL,
	};
	SEL sel = NSSelectorFromString(@"localTestingCertificateData");
	for (int i = 0; candidate_classes[i]; i++) {
		Class cls = objc_getClass(candidate_classes[i]);
		if (!cls) continue;
		Method m = class_getInstanceMethod(cls, sel);
		if (!m) m = class_getClassMethod(cls, sel);
		if (m) {
			orig_localCert = (NSData* (*)(id, SEL))method_getImplementation(m);
			method_setImplementation(m, (IMP)hook_localCert);
			break;
		}
	}
}
