#import <Foundation/Foundation.h>
#import <CoreFoundation/CoreFoundation.h>
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Security/Security.h>
#import <Security/AuthSession.h>
#import <ServiceManagement/ServiceManagement.h>
#include <CommonCrypto/CommonDigest.h>
#include <bsm/libbsm.h>
#include <mach-o/dyld.h>
#include <pthread.h>
#include <stdint.h>
#include <sys/acl.h>
#include <sys/attr.h>
#include <sys/event.h>
#include <sys/mount.h>
#include <sys/vnode.h>
#include <sys/xattr.h>
#include <membership.h>
#include <uuid/uuid.h>

uint32_t hello_macos_framework_probe(void) {
    @autoreleasepool {
        // Exercise Security + AuthSession + CommonCrypto + bsm + AppKit + ServiceManagement symbols
        SecuritySessionId sid = 0;
        SessionAttributeBits attrs = 0;
        OSStatus st = SessionGetInfo(callerSecuritySession, &sid, &attrs);

        unsigned char digest[CC_SHA256_DIGEST_LENGTH];
        const char *msg = "ios-on-linux-macos-probe";
        CC_SHA256(msg, (CC_LONG)strlen(msg), digest);

        // Reference AppKit, CoreFoundation, and ServiceManagement symbols for real linker verification
        Class app_cls = [NSApplication class];
        Class svc_cls = [SMAppService class];
        CFStringRef cf_str = CFSTR("HelloMacOSLinux");
        CFIndex cf_len = CFStringGetLength(cf_str);

        // Reference libbsm audit symbol
        au_id_t auid = AU_DEFAUDITID;
        (void)audit_token_to_pid;
        (void)auid;

        uint32_t score = (uint32_t)cf_len + (uint32_t)digest[0];
        if (app_cls != Nil) score += 1;
        if (svc_cls != Nil) score += 1;
        if (st == errSecSuccess) score += 1;
        return score;
    }
}
