// x86Sim: MIG & XPC-aware lightweight guest stub daemon (`com.x86sim.simstubd`).
//
// Wave P Boot Acceleration (E8 / FEAT-P-BOOT):
// Under libarm64jit, every resident arm64 system daemon consumes ~150-450 MB VmRSS.
// Simply removing parked daemons from LaunchDaemons causes Mach lookup retries or 90s client
// hangs (e.g. CMPedometer.isStepCountingAvailable() waiting on locationd, or Wallet/FinanceKit
// receiving MACH_PORT_NULL). Conversely, answering a binary MIG/NDR client with an XPC dict
// causes MIG_TYPE_ERROR or client aborts.
//
// `simstubd` claims ONLY the MachServices explicitly stripped from parked daemons by mksimdevice
// (never claiming active simhw services such as storekitd, simcam, simble, simapns, simauth,
// or simmotion), and dispatches each service according to its wire protocol:
//   - XPC services (`X86SIM_SIMSTUBD_XPC_SERVICES` or JSON config `xpc_services`):
//     served via `xpc_connection_create_mach_service(..., XPC_CONNECTION_MACH_SERVICE_LISTENER)`.
//     Replies immediately (<0.1 ms) with clean empty/unavailable XPC dictionaries so callers
//     never hang or trigger 10 s launchd respawn storms.
//   - MIG services (`X86SIM_SIMSTUBD_MIG_SERVICES` or JSON config `mig_services`):
//     checked in via `bootstrap_check_in` and driven by `DISPATCH_SOURCE_TYPE_MACH_RECV`
//     (zero polling threads). Replies with a well-formed NDR `mig_reply_error_t`
//     (`msgh_id = req->msgh_id + 100`, `NDR_record`, `KERN_NOT_SUPPORTED` / `KERN_SUCCESS`)
//     and destroys incoming OOL/port descriptors cleanly without leaking send-once rights.
//
// Config sources (merged in order):
//   1. JSON manifest at `X86SIM_SIMSTUBD_CONFIG` (written by mksimdevice to
//      `<data>/var/run/simstubd-services.json`).
//   2. Comma-separated `X86SIM_SIMSTUBD_XPC_SERVICES` and `X86SIM_SIMSTUBD_MIG_SERVICES`.
//   3. Built-in fallback defaults if neither config nor env vars are provided.

#import <Foundation/Foundation.h>
#include <TargetConditionals.h>
#include <dispatch/dispatch.h>
#include <mach/mach.h>
#include <mach/mig_errors.h>
#include <mach/ndr.h>
#include <mach/notify.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <xpc/xpc.h>

// Marked unavailable in simulator SDK headers (watchOS/tvOS/iOS), present in libSystem / libxpc.
extern mach_port_t bootstrap_port;
extern kern_return_t bootstrap_check_in(mach_port_t bp, const char *name, mach_port_t *sp);
extern mach_msg_return_t stub_mach_msg(
    mach_msg_header_t *msg,
    mach_msg_option_t option,
    mach_msg_size_t send_size,
    mach_msg_size_t rcv_size,
    mach_port_name_t rcv_name,
    mach_msg_timeout_t timeout,
    mach_port_name_t notify
) __asm__("_mach_msg");
extern void stub_mach_msg_destroy(mach_msg_header_t *msg) __asm__("_mach_msg_destroy");
extern XPC_RETURNS_RETAINED xpc_connection_t stub_xpc_create_mach_service(
    const char *name,
    dispatch_queue_t targetq,
    uint64_t flags
) __asm__("_xpc_connection_create_mach_service");
extern pid_t stub_xpc_get_pid(xpc_connection_t conn) __asm__("_xpc_connection_get_pid");

#define SIMSTUBD_MAX_MSG_SIZE 65536u
#define SIMSTUBD_MAX_DYN_MSG_SIZE (4u * 1024u * 1024u)
#define SIMSTUBD_MAX_SERVICES 128

static bool g_verbose = false;
static bool g_simhw_active = false;
static _Atomic uint64_t g_xpc_served = 0;
static _Atomic uint64_t g_mig_served = 0;
static _Atomic uint64_t g_xpc_peers_active = 0;

// Seam C defense-in-depth: unconditionally refuse StoreKit and `com.x86sim.simhw.*` services,
// and when `X86SIM_SIMHW` is active refuse all real iOS Simulator Mach services owned by M1 simhw
// (even if invoked directly without mksimdevice's JSON config).
static bool is_exempt_service(NSString *serviceName) {
    if (!serviceName.length) {
        return true;
    }
    if ([serviceName isEqualToString:@"com.apple.storekitd"] ||
        [serviceName hasPrefix:@"com.apple.storekit."] ||
        [serviceName hasPrefix:@"com.x86sim.simhw."]) {
        return true;
    }
    if (g_simhw_active) {
        if ([serviceName isEqualToString:@"com.apple.bluetoothd"] ||
            [serviceName hasPrefix:@"com.apple.bluetoothd."] ||
            [serviceName isEqualToString:@"com.apple.apsd"] ||
            [serviceName hasPrefix:@"com.apple.apsd."] ||
            [serviceName isEqualToString:@"com.apple.locationd"] ||
            [serviceName hasPrefix:@"com.apple.locationd."] ||
            [serviceName isEqualToString:@"com.apple.usernotificationsd"] ||
            [serviceName hasPrefix:@"com.apple.usernotifications."] ||
            [serviceName isEqualToString:@"com.apple.CoreAuthentication.daemon"] ||
            [serviceName hasPrefix:@"com.apple.CoreAuthentication."] ||
            [serviceName isEqualToString:@"com.apple.LocalAuthenticationUIService"] ||
            [serviceName hasPrefix:@"com.apple.LocalAuthentication"] ||
            [serviceName isEqualToString:@"com.apple.cameracaptured"] ||
            [serviceName isEqualToString:@"com.apple.cmio.registerassistantservice"]) {
            return true;
        }
    }
    return false;
}

#define STUB_LOG(fmt, ...) do { fprintf(stderr, "simstubd: " fmt "\n", ##__VA_ARGS__); } while (0)
#define STUB_DBG(fmt, ...) do { if (g_verbose) STUB_LOG(fmt, ##__VA_ARGS__); } while (0)

static NSMutableArray<id> *g_xpc_listeners = nil;
static NSMutableArray<id> *g_mig_sources = nil;
static NSMutableSet<id> *g_active_peers = nil;
static dispatch_queue_t g_xpc_queue = nil;
static dispatch_queue_t g_mig_queue = nil;
static dispatch_queue_t g_peer_lock_queue = nil;

// Conservative built-in defaults used only when no config file or env list is passed.
// Never includes com.apple.storekitd or any simhw daemon services.
static NSArray<NSString *> *default_xpc_services(void) {
    return @[
        @"com.apple.managedappdistributiond.xpc",
        @"com.apple.VideoSubscriberAccount.videosubscriptionsd",
        @"com.apple.sharing.sharesheet",
        @"com.apple.WebBookmarks.webbookmarksd",
        @"com.apple.passd.usage",
        @"com.apple.passd.library",
        @"com.apple.financed.service",
    ];
}

static NSArray<NSString *> *default_mig_services(void) {
    return @[
        @"com.apple.locationd.desktop.registration",
        @"com.apple.locationd.registration",
        @"com.apple.usernotifications.usernotificationservice",
    ];
}

static void add_csv_services(NSString *raw, NSMutableOrderedSet<NSString *> *dest) {
    if (!raw.length) {
        return;
    }
    for (NSString *part in [raw componentsSeparatedByString:@","]) {
        NSString *trimmed = [part stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        if (trimmed.length > 0 && dest.count < SIMSTUBD_MAX_SERVICES) {
            [dest addObject:trimmed];
        }
    }
}

static kern_return_t mig_retcode_for_service(NSString *serviceName, NSDictionary<NSString *, NSNumber *> *overrides) {
    NSNumber *ov = overrides[serviceName];
    if (ov != nil) {
        return (kern_return_t)ov.intValue;
    }
    // Returning KERN_NOT_SUPPORTED (46) in a valid NDR mig_reply_error_t tells MIG clients
    // (such as CoreMotion/CoreLocation availability probes) that the feature is unavailable
    // immediately without triggering MIG_TYPE_ERROR or 90-second mach_msg timeout stalls.
    return KERN_NOT_SUPPORTED;
}

static void populate_xpc_stub_reply(NSString *serviceName, xpc_object_t req, xpc_object_t reply) {
    (void)req;
    xpc_dictionary_set_bool(reply, "stubbed", true);
    xpc_dictionary_set_bool(reply, "available", false);
    xpc_dictionary_set_bool(reply, "authorized", false);
    xpc_dictionary_set_bool(reply, "eligible", false);
    xpc_dictionary_set_int64(reply, "status", 0);
    xpc_dictionary_set_int64(reply, "error_code", 0);

    if ([serviceName hasPrefix:@"com.apple.passd"] || [serviceName hasPrefix:@"com.apple.financed"]) {
        xpc_object_t empty = xpc_array_create(NULL, 0);
        xpc_dictionary_set_value(reply, "items", empty);
        xpc_dictionary_set_value(reply, "passes", empty);
    } else if ([serviceName hasPrefix:@"com.apple.sharing"]) {
        xpc_object_t empty = xpc_array_create(NULL, 0);
        xpc_dictionary_set_value(reply, "activities", empty);
    } else if ([serviceName hasPrefix:@"com.apple.spotlight"] || [serviceName hasPrefix:@"com.apple.searchd"]) {
        xpc_object_t empty = xpc_array_create(NULL, 0);
        xpc_dictionary_set_value(reply, "results", empty);
    } else if ([serviceName hasPrefix:@"com.apple.rapport"]) {
        xpc_object_t empty = xpc_array_create(NULL, 0);
        xpc_dictionary_set_value(reply, "devices", empty);
    }
}

static void handle_xpc_peer(NSString *serviceName, xpc_connection_t peer) {
    dispatch_sync(g_peer_lock_queue, ^{
        [g_active_peers addObject:peer];
    });
    atomic_fetch_add(&g_xpc_peers_active, 1);

    xpc_connection_set_target_queue(peer, g_xpc_queue);
    xpc_connection_set_event_handler(peer, ^(xpc_object_t event) {
        xpc_type_t type = xpc_get_type(event);
        if (type == XPC_TYPE_DICTIONARY) {
            uint64_t n = atomic_fetch_add(&g_xpc_served, 1) + 1;
            xpc_object_t reply = xpc_dictionary_create_reply(event);
            if (reply != NULL) {
                populate_xpc_stub_reply(serviceName, event, reply);
                xpc_connection_send_message(peer, reply);
                STUB_DBG("xpc[%s] pid=%d reply #%llu", serviceName.UTF8String, stub_xpc_get_pid(peer), (unsigned long long)n);
            } else {
                STUB_DBG("xpc[%s] pid=%d one-way #%llu", serviceName.UTF8String, stub_xpc_get_pid(peer), (unsigned long long)n);
            }
            return;
        }
        // Clean teardown on both INTERRUPTED and INVALID so peer slots never leak.
        if (event != XPC_ERROR_CONNECTION_INVALID) {
            xpc_connection_cancel(peer);
        }
        dispatch_async(g_peer_lock_queue, ^{
            if ([g_active_peers containsObject:peer]) {
                [g_active_peers removeObject:peer];
                atomic_fetch_sub(&g_xpc_peers_active, 1);
            }
        });
    });
    xpc_connection_activate(peer);
}

static bool register_xpc_service(NSString *serviceName) {
    if (is_exempt_service(serviceName)) {
        STUB_LOG("refusing exempt XPC service: %s", serviceName.UTF8String);
        return false;
    }
    xpc_connection_t listener = stub_xpc_create_mach_service(
        serviceName.UTF8String,
        g_xpc_queue,
        XPC_CONNECTION_MACH_SERVICE_LISTENER
    );
    if (listener == NULL) {
        STUB_LOG("xpc listener failed for %s", serviceName.UTF8String);
        return false;
    }
    xpc_connection_set_event_handler(listener, ^(xpc_object_t event) {
        if (xpc_get_type(event) == XPC_TYPE_CONNECTION) {
            handle_xpc_peer(serviceName, (xpc_connection_t)event);
        } else {
            STUB_DBG("xpc listener[%s] event=%p", serviceName.UTF8String, (__bridge void *)event);
        }
    });
    xpc_connection_activate(listener);
    [g_xpc_listeners addObject:listener];
    STUB_LOG("registered XPC stub: %s", serviceName.UTF8String);
    return true;
}

static void handle_mig_message(NSString *serviceName, mach_port_t port, kern_return_t retCode) {
    mach_msg_size_t bufSize = SIMSTUBD_MAX_MSG_SIZE;
    uint8_t *buf = (uint8_t *)calloc(1, bufSize);
    if (!buf) {
        return;
    }
    mach_msg_header_t *hdr = (mach_msg_header_t *)buf;
    hdr->msgh_size = bufSize;
    hdr->msgh_local_port = port;

    mach_msg_return_t mr = stub_mach_msg(
        hdr,
        MACH_RCV_MSG | MACH_RCV_TIMEOUT | MACH_RCV_LARGE,
        0,
        bufSize,
        port,
        0,
        MACH_PORT_NULL
    );
    if (mr == MACH_RCV_TOO_LARGE) {
        // Kernel wrote required message size into hdr->msgh_size without dequeuing.
        // Resize up to SIMSTUBD_MAX_DYN_MSG_SIZE, or drain-discard without MACH_RCV_LARGE
        // so DISPATCH_SOURCE_TYPE_MACH_RECV never spins at 100% CPU on an oversized message.
        mach_msg_size_t needed = hdr->msgh_size + (mach_msg_size_t)sizeof(mach_msg_max_trailer_t);
        if (needed > bufSize && needed <= SIMSTUBD_MAX_DYN_MSG_SIZE) {
            uint8_t *bigger = (uint8_t *)calloc(1, needed);
            if (bigger) {
                free(buf);
                buf = bigger;
                bufSize = needed;
                hdr = (mach_msg_header_t *)buf;
                hdr->msgh_size = bufSize;
                hdr->msgh_local_port = port;
                mr = stub_mach_msg(
                    hdr,
                    MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                    0,
                    bufSize,
                    port,
                    0,
                    MACH_PORT_NULL
                );
            }
        }
        if (mr == MACH_RCV_TOO_LARGE) {
            // Exceeds cap or allocation failed: drain-discard the head message cleanly.
            memset(buf, 0, bufSize);
            hdr->msgh_size = bufSize;
            hdr->msgh_local_port = port;
            mr = stub_mach_msg(
                hdr,
                MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                0,
                bufSize,
                port,
                0,
                MACH_PORT_NULL
            );
            STUB_LOG("mig[%s] drained oversized message (%u bytes, mr=0x%x)",
                     serviceName.UTF8String, (unsigned)needed, (unsigned)mr);
            if (mr == MACH_MSG_SUCCESS) {
                stub_mach_msg_destroy(hdr);
            }
            free(buf);
            return;
        }
    }
    if (mr != MACH_MSG_SUCCESS) {
        free(buf);
        return;
    }

    uint64_t n = atomic_fetch_add(&g_mig_served, 1) + 1;
    // Ignore kernel no-senders / dead-name notifications (msgh_id 64..72).
    if (hdr->msgh_id >= MACH_NOTIFY_FIRST && hdr->msgh_id <= MACH_NOTIFY_LAST) {
        stub_mach_msg_destroy(hdr);
        free(buf);
        return;
    }

    mach_port_t replyPort = hdr->msgh_remote_port;
    mach_msg_bits_t remoteType = MACH_MSGH_BITS_REMOTE(hdr->msgh_bits);

    if (replyPort != MACH_PORT_NULL &&
        (remoteType == MACH_MSG_TYPE_PORT_SEND_ONCE || remoteType == MACH_MSG_TYPE_PORT_SEND)) {
        mach_msg_bits_t replyBits = (remoteType == MACH_MSG_TYPE_PORT_SEND_ONCE)
            ? MACH_MSG_TYPE_MOVE_SEND_ONCE
            : MACH_MSG_TYPE_MOVE_SEND;
        mig_reply_error_t rep;
        memset(&rep, 0, sizeof(rep));
        rep.Head.msgh_bits = MACH_MSGH_BITS(replyBits, 0);
        rep.Head.msgh_size = (mach_msg_size_t)sizeof(rep);
        rep.Head.msgh_remote_port = replyPort;
        rep.Head.msgh_local_port = MACH_PORT_NULL;
        rep.Head.msgh_id = hdr->msgh_id + 100;
        rep.NDR = NDR_record;
        rep.RetCode = retCode;

        mach_msg_return_t sr = stub_mach_msg(
            &rep.Head,
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            rep.Head.msgh_size,
            0,
            MACH_PORT_NULL,
            200,
            MACH_PORT_NULL
        );
        if (sr == MACH_MSG_SUCCESS) {
            // Reply port right was consumed by the kernel send; clear before mach_msg_destroy
            // so we neither double-deallocate nor leak on failure.
            hdr->msgh_remote_port = MACH_PORT_NULL;
        }
        STUB_DBG("mig[%s] id=%d -> reply=%d ret=%d send=0x%x (#%llu)",
                 serviceName.UTF8String, (int)hdr->msgh_id, (int)rep.Head.msgh_id,
                 (int)retCode, (unsigned)sr, (unsigned long long)n);
    } else {
        STUB_DBG("mig[%s] id=%d one-way (#%llu)", serviceName.UTF8String, (int)hdr->msgh_id, (unsigned long long)n);
    }

    // Any remaining unconsumed reply/OOL port rights in hdr are released cleanly here.
    stub_mach_msg_destroy(hdr);
    free(buf);
}

static bool register_mig_service(NSString *serviceName, kern_return_t retCode) {
    if (is_exempt_service(serviceName)) {
        STUB_LOG("refusing exempt MIG service: %s", serviceName.UTF8String);
        return false;
    }
    mach_port_t port = MACH_PORT_NULL;
    kern_return_t kr = bootstrap_check_in(bootstrap_port, serviceName.UTF8String, &port);
    if (kr != KERN_SUCCESS || port == MACH_PORT_NULL) {
        STUB_LOG("bootstrap_check_in(%s) failed: kr=%d", serviceName.UTF8String, (int)kr);
        return false;
    }

    dispatch_source_t src = dispatch_source_create(DISPATCH_SOURCE_TYPE_MACH_RECV, port, 0, g_mig_queue);
    if (!src) {
        mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
        STUB_LOG("dispatch_source_create failed for %s", serviceName.UTF8String);
        return false;
    }
    dispatch_source_set_event_handler(src, ^{
        handle_mig_message(serviceName, port, retCode);
    });
    dispatch_source_set_cancel_handler(src, ^{
        mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    });
    dispatch_resume(src);
    [g_mig_sources addObject:src];
    STUB_LOG("registered MIG stub: %s (ret=%d)", serviceName.UTF8String, (int)retCode);
    return true;
}

static void load_config_file(
    NSString *path,
    NSMutableOrderedSet<NSString *> *xpcServices,
    NSMutableOrderedSet<NSString *> *migServices,
    NSMutableDictionary<NSString *, NSNumber *> *migRetOverrides
) {
    if (!path.length) {
        return;
    }
    NSData *data = [NSData dataWithContentsOfFile:path];
    if (!data) {
        STUB_LOG("config file not readable: %s", path.UTF8String);
        return;
    }
    NSError *err = nil;
    id parsed = [NSJSONSerialization JSONObjectWithData:data options:0 error:&err];
    if (![parsed isKindOfClass:[NSDictionary class]]) {
        STUB_LOG("invalid JSON config %s: %s", path.UTF8String, err.localizedDescription.UTF8String ?: "not an object");
        return;
    }
    NSDictionary *dict = (NSDictionary *)parsed;
    id xpcList = dict[@"xpc_services"];
    if ([xpcList isKindOfClass:[NSArray class]]) {
        for (id item in (NSArray *)xpcList) {
            if ([item isKindOfClass:[NSString class]] && [(NSString *)item length] > 0 && xpcServices.count < SIMSTUBD_MAX_SERVICES) {
                [xpcServices addObject:(NSString *)item];
            }
        }
    }
    id migList = dict[@"mig_services"];
    if ([migList isKindOfClass:[NSArray class]]) {
        for (id item in (NSArray *)migList) {
            if ([item isKindOfClass:[NSString class]] && [(NSString *)item length] > 0 && migServices.count < SIMSTUBD_MAX_SERVICES) {
                [migServices addObject:(NSString *)item];
            }
        }
    }
    id retMap = dict[@"mig_retcodes"];
    if ([retMap isKindOfClass:[NSDictionary class]]) {
        for (id k in (NSDictionary *)retMap) {
            id v = ((NSDictionary *)retMap)[k];
            if ([k isKindOfClass:[NSString class]] && [v isKindOfClass:[NSNumber class]]) {
                migRetOverrides[(NSString *)k] = (NSNumber *)v;
            }
        }
    }
}

int main(void) {
    @autoreleasepool {
        setvbuf(stderr, NULL, _IOLBF, 0);
        signal(SIGPIPE, SIG_IGN);

        const char *verb = getenv("X86SIM_SIMSTUBD_VERBOSE");
        g_verbose = (verb && strcmp(verb, "1") == 0);
        const char *hw = getenv("X86SIM_SIMHW");
        g_simhw_active = (hw && *hw && strcmp(hw, "0") != 0 && strcmp(hw, "false") != 0 && strcmp(hw, "off") != 0 && strcmp(hw, "no") != 0);

        g_xpc_listeners = [NSMutableArray array];
        g_mig_sources = [NSMutableArray array];
        g_active_peers = [NSMutableSet set];
        g_xpc_queue = dispatch_queue_create("com.x86sim.simstubd.xpc", DISPATCH_QUEUE_CONCURRENT);
        g_mig_queue = dispatch_queue_create("com.x86sim.simstubd.mig", DISPATCH_QUEUE_SERIAL);
        g_peer_lock_queue = dispatch_queue_create("com.x86sim.simstubd.peers", DISPATCH_QUEUE_SERIAL);

        NSMutableOrderedSet<NSString *> *xpcServices = [NSMutableOrderedSet orderedSet];
        NSMutableOrderedSet<NSString *> *migServices = [NSMutableOrderedSet orderedSet];
        NSMutableDictionary<NSString *, NSNumber *> *migRetOverrides = [NSMutableDictionary dictionary];

        const char *cfgPath = getenv("X86SIM_SIMSTUBD_CONFIG");
        if (cfgPath && *cfgPath) {
            load_config_file(@(cfgPath), xpcServices, migServices, migRetOverrides);
        }
        const char *xpcEnv = getenv("X86SIM_SIMSTUBD_XPC_SERVICES");
        if (xpcEnv && *xpcEnv) {
            add_csv_services(@(xpcEnv), xpcServices);
        }
        const char *migEnv = getenv("X86SIM_SIMSTUBD_MIG_SERVICES");
        if (migEnv && *migEnv) {
            add_csv_services(@(migEnv), migServices);
        }
        if (xpcServices.count == 0 && migServices.count == 0) {
            [xpcServices addObjectsFromArray:default_xpc_services()];
            [migServices addObjectsFromArray:default_mig_services()];
        }

        // Prevent accidental overlap: if a service appears in both sets, MIG wins only if explicitly
        // configured in migServices and removed from xpcServices so launchd bootstrap check-in never collides.
        for (NSString *m in migServices) {
            [xpcServices removeObject:m];
        }

        NSUInteger xpcCount = 0;
        for (NSString *svc in xpcServices) {
            if (register_xpc_service(svc)) {
                xpcCount++;
            }
        }
        NSUInteger migCount = 0;
        for (NSString *svc in migServices) {
            if (register_mig_service(svc, mig_retcode_for_service(svc, migRetOverrides))) {
                migCount++;
            }
        }

        // Clean SIGTERM handler emitting summary counters before exit.
        signal(SIGTERM, SIG_IGN);
        dispatch_source_t termSrc = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGTERM, 0, dispatch_get_main_queue());
        dispatch_source_set_event_handler(termSrc, ^{
            STUB_LOG("shutting down (xpc_served=%llu mig_served=%llu active_peers=%llu)",
                     (unsigned long long)atomic_load(&g_xpc_served),
                     (unsigned long long)atomic_load(&g_mig_served),
                     (unsigned long long)atomic_load(&g_xpc_peers_active));
            exit(0);
        });
        dispatch_resume(termSrc);
        [g_mig_sources addObject:termSrc];

        STUB_LOG("ready (xpc=%lu mig=%lu)", (unsigned long)xpcCount, (unsigned long)migCount);
    }
    dispatch_main();
    return 0;
}
