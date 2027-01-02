// Wave T (E15 / FEAT-T-ML): iOS Simulator CoreML & Vision zero-copy offload shim (`libsimml.dylib`).
//
// CRITICAL P2-14 ARCHITECTURE:
//   Darling syscall 599 (`SYS_X86SIM_MEMFD_FOR_REGION`) ONLY exports backing memfds for Darling
//   `MAP_SHARED` mmaps and `IOSurface` regions — NEVER for libmalloc heap pointers!
//   Therefore `libsimml.m`:
//     1. Reserves a page-aligned `MAP_SHARED | MAP_ANON` slab arena (`X86SIM_ML_ARENA_MB`, default 64 MiB),
//        exports its backing `memfd` ONCE via syscall 599, and registers it with host `mlrt` over
//        `$X86SIM_ML_SOCK` (`SCM_RIGHTS`).
//     2. Swizzles `-[MLMultiArray initWithShape:dataType:error:]` so CoreML tensors allocate 64-byte-aligned
//        slices directly out of the shared `memfd` arena via `-initWithDataPointer:shape:dataType:strides:deallocator:error:`,
//        giving true zero-copy tensor input AND output without per-call `mmap` or `SCM_RIGHTS`!
//     3. Handles `CVPixelBuffer` backed by an `IOSurface` with zero-copy syscall 599 `SCM_RIGHTS` export
//        (Vision / image pipelines).
//     4. Swizzles `MLModel` load & prediction with strict FAIL-CLOSED per-model CPU CoreML fallback:
//        if `mlrt` is unreachable or returns `SIMML_ERR_UNSUPPORTED`, that model transparently falls back
//        to Apple's native CPU CoreML implementation with zero crash and zero error.

#import <Foundation/Foundation.h>
#import <objc/message.h>
#import <objc/runtime.h>

#include "simml_proto.h"

#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

// Same libSystem syscall trampoline convention as `engine/host/metalhostd/vkmtl.m`.
extern int x86sim_syscall(int, ...) __asm("_syscall");
#define SYS_X86SIM_MEMFD_FOR_REGION 599

#define SIMML_LOG(fmt, ...)                                                                        \
    do {                                                                                           \
        if (g_trace) fprintf(stderr, "libsimml: " fmt "\n", ##__VA_ARGS__);                        \
    } while (0)

// ---------------------------------------------------------------------------------------------------------
// Global state & shared MAP_SHARED memfd slab arena for MLMultiArray

typedef struct SimmlArenaBlock {
    size_t offset;
    size_t length;
    int    in_use;
    struct SimmlArenaBlock *next;
} SimmlArenaBlock;

static int              g_trace         = 0;
static int              g_sock          = -1;
static pthread_mutex_t  g_ipc_lock      = PTHREAD_MUTEX_INITIALIZER;
static _Atomic uint64_t g_seq           = 1;

static uint8_t         *g_arena_base    = NULL;
static size_t           g_arena_bytes   = 0;
static uint32_t         g_arena_id      = 0;
static int              g_arena_ready   = 0;
static SimmlArenaBlock *g_arena_blocks  = NULL;
static pthread_mutex_t  g_arena_lock    = PTHREAD_MUTEX_INITIALIZER;

// Per-MLModel offload table (keyed by unretained pointer identity, cleaned up on dealloc/unload).
#define SIMML_MODEL_TABLE_CAP 256
typedef struct SimmlModelSlot {
    const void *model_ptr;
    uint32_t    model_id;
    int         supported; /* 1 = offload active, 0 = fail-closed CPU CoreML fallback */
} SimmlModelSlot;

static SimmlModelSlot  g_models[SIMML_MODEL_TABLE_CAP];
static pthread_mutex_t g_models_lock = PTHREAD_MUTEX_INITIALIZER;

// Soft-linked CoreVideo / IOSurface symbols so libsimml builds cleanly across all simulator SDKs.
typedef void *(*CVPixelBufferGetIOSurfaceFn)(void *pixelBuffer);
typedef int   (*IOSurfaceLockFn)(void *surface, uint32_t options, uint32_t *seed);
typedef int   (*IOSurfaceUnlockFn)(void *surface, uint32_t options, uint32_t *seed);
typedef void *(*IOSurfaceGetBaseAddressFn)(void *surface);
typedef size_t (*IOSurfaceGetWidthFn)(void *surface);
typedef size_t (*IOSurfaceGetHeightFn)(void *surface);
typedef size_t (*IOSurfaceGetBytesPerRowFn)(void *surface);
typedef size_t (*IOSurfaceGetAllocSizeFn)(void *surface);

static CVPixelBufferGetIOSurfaceFn p_CVPixelBufferGetIOSurface = NULL;
static IOSurfaceLockFn             p_IOSurfaceLock             = NULL;
static IOSurfaceUnlockFn           p_IOSurfaceUnlock           = NULL;
static IOSurfaceGetBaseAddressFn   p_IOSurfaceGetBaseAddress   = NULL;
static IOSurfaceGetWidthFn         p_IOSurfaceGetWidth         = NULL;
static IOSurfaceGetHeightFn        p_IOSurfaceGetHeight        = NULL;
static IOSurfaceGetBytesPerRowFn   p_IOSurfaceGetBytesPerRow   = NULL;
static IOSurfaceGetAllocSizeFn     p_IOSurfaceGetAllocSize     = NULL;

static void simml_resolve_iosurface_syms(void) {
    p_CVPixelBufferGetIOSurface = (CVPixelBufferGetIOSurfaceFn)dlsym(RTLD_DEFAULT, "CVPixelBufferGetIOSurface");
    p_IOSurfaceLock             = (IOSurfaceLockFn)dlsym(RTLD_DEFAULT, "IOSurfaceLock");
    p_IOSurfaceUnlock           = (IOSurfaceUnlockFn)dlsym(RTLD_DEFAULT, "IOSurfaceUnlock");
    p_IOSurfaceGetBaseAddress   = (IOSurfaceGetBaseAddressFn)dlsym(RTLD_DEFAULT, "IOSurfaceGetBaseAddress");
    p_IOSurfaceGetWidth         = (IOSurfaceGetWidthFn)dlsym(RTLD_DEFAULT, "IOSurfaceGetWidth");
    p_IOSurfaceGetHeight        = (IOSurfaceGetHeightFn)dlsym(RTLD_DEFAULT, "IOSurfaceGetHeight");
    p_IOSurfaceGetBytesPerRow   = (IOSurfaceGetBytesPerRowFn)dlsym(RTLD_DEFAULT, "IOSurfaceGetBytesPerRow");
    p_IOSurfaceGetAllocSize     = (IOSurfaceGetAllocSizeFn)dlsym(RTLD_DEFAULT, "IOSurfaceGetAllocSize");
}

// ---------------------------------------------------------------------------------------------------------
// Slab allocator with coalescing inside MAP_SHARED memfd arena (64-byte alignment)

static size_t align64(size_t n) {
    return (n + 63u) & ~(size_t)63u;
}

static void *simml_arena_alloc(size_t raw_bytes) {
    if (!g_arena_ready || raw_bytes == 0) return NULL;
    size_t want = align64(raw_bytes);
    pthread_mutex_lock(&g_arena_lock);
    for (SimmlArenaBlock *b = g_arena_blocks; b; b = b->next) {
        if (!b->in_use && b->length >= want) {
            if (b->length > want) {
                SimmlArenaBlock *rem = (SimmlArenaBlock *)calloc(1, sizeof(*rem));
                if (rem) {
                    rem->offset = b->offset + want;
                    rem->length = b->length - want;
                    rem->in_use = 0;
                    rem->next   = b->next;
                    b->length   = want;
                    b->next     = rem;
                }
            }
            b->in_use = 1;
            void *ptr = g_arena_base + b->offset;
            pthread_mutex_unlock(&g_arena_lock);
            memset(ptr, 0, raw_bytes);
            return ptr;
        }
    }
    pthread_mutex_unlock(&g_arena_lock);
    return NULL;
}

static void simml_arena_free(void *ptr) {
    if (!ptr || !g_arena_base) return;
    uintptr_t p = (uintptr_t)ptr;
    uintptr_t lo = (uintptr_t)g_arena_base;
    if (p < lo || p >= lo + g_arena_bytes) return;
    size_t off = (size_t)(p - lo);

    pthread_mutex_lock(&g_arena_lock);
    for (SimmlArenaBlock *b = g_arena_blocks; b; b = b->next) {
        if (b->offset == off && b->in_use) {
            b->in_use = 0;
            // Forward coalesce with adjacent free blocks.
            while (b->next && !b->next->in_use) {
                SimmlArenaBlock *n = b->next;
                b->length += n->length;
                b->next = n->next;
                free(n);
            }
            break;
        }
    }
    // Single-pass coalesce for previous free block.
    for (SimmlArenaBlock *b = g_arena_blocks; b && b->next; ) {
        if (!b->in_use && !b->next->in_use) {
            SimmlArenaBlock *n = b->next;
            b->length += n->length;
            b->next = n->next;
            free(n);
        } else {
            b = b->next;
        }
    }
    pthread_mutex_unlock(&g_arena_lock);
}

static int simml_arena_lookup_offset(const void *ptr, size_t len, uint32_t *arena_id_out, uint64_t *offset_out) {
    if (!g_arena_ready || !ptr || !g_arena_base) return 0;
    uintptr_t p  = (uintptr_t)ptr;
    uintptr_t lo = (uintptr_t)g_arena_base;
    if (p < lo || p > lo + g_arena_bytes || len > (lo + g_arena_bytes - p)) return 0;
    if (arena_id_out) *arena_id_out = g_arena_id;
    if (offset_out)   *offset_out   = (uint64_t)(p - lo);
    return 1;
}

// ---------------------------------------------------------------------------------------------------------
// Unix domain socket + SCM_RIGHTS RPC client

static int simml_write_all_fd(int sock, const void *buf, size_t len, int attach_fd) {
    const uint8_t *p = (const uint8_t *)buf;
    int sent_fd = 0;
    while (len > 0) {
        ssize_t n;
        if (attach_fd >= 0 && !sent_fd) {
            struct iovec iov = { .iov_base = (void *)p, .iov_len = len };
            union {
                char buf[CMSG_SPACE(sizeof(int))];
                struct cmsghdr align;
            } ctrl;
            memset(&ctrl, 0, sizeof(ctrl));
            struct msghdr msg;
            memset(&msg, 0, sizeof(msg));
            msg.msg_iov        = &iov;
            msg.msg_iovlen     = 1;
            msg.msg_control    = ctrl.buf;
            msg.msg_controllen = sizeof(ctrl.buf);
            struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
            cm->cmsg_level     = SOL_SOCKET;
            cm->cmsg_type      = SCM_RIGHTS;
            cm->cmsg_len       = CMSG_LEN(sizeof(int));
            memcpy(CMSG_DATA(cm), &attach_fd, sizeof(int));
            n = sendmsg(sock, &msg, 0);
            if (n > 0) sent_fd = 1;
        } else {
            n = send(sock, p, len, 0);
        }
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        p   += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

static int simml_read_all(int sock, void *buf, size_t len) {
    uint8_t *p = (uint8_t *)buf;
    while (len > 0) {
        ssize_t n = recv(sock, p, len, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        p   += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

static int simml_connect_locked(void) {
    if (g_sock >= 0) return g_sock;
    const char *path = getenv("X86SIM_ML_SOCK");
    if (!path || path[0] == '\0' || strlen(path) >= sizeof(((struct sockaddr_un *)0)->sun_path)) {
        return -1;
    }
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, path, sizeof(addr.sun_path) - 1);
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return -1;
    }
    g_sock = fd;
    return g_sock;
}

static void simml_disconnect_locked(void) {
    if (g_sock >= 0) {
        close(g_sock);
        g_sock = -1;
    }
}

static int simml_rpc(uint16_t op, const void *req_payload, uint32_t req_len, int attach_fd,
                     SimmlHeader *resp_hdr, void **resp_payload_out) {
    pthread_mutex_lock(&g_ipc_lock);
    int sock = simml_connect_locked();
    if (sock < 0) {
        pthread_mutex_unlock(&g_ipc_lock);
        return SIMML_ERR_IO;
    }

    SimmlHeader hdr;
    hdr.magic       = SIMML_MAGIC;
    hdr.version     = SIMML_PROTO_VERSION;
    hdr.op          = op;
    hdr.seq         = atomic_fetch_add(&g_seq, 1);
    hdr.payload_len = req_len;
    hdr.status      = SIMML_OK;

    if (simml_write_all_fd(sock, &hdr, sizeof(hdr), attach_fd) != 0 ||
        (req_len > 0 && simml_write_all_fd(sock, req_payload, req_len, -1) != 0)) {
        simml_disconnect_locked();
        pthread_mutex_unlock(&g_ipc_lock);
        return SIMML_ERR_IO;
    }

    SimmlHeader rh;
    if (simml_read_all(sock, &rh, sizeof(rh)) != 0 || rh.magic != SIMML_MAGIC ||
        rh.payload_len > SIMML_MAX_PAYLOAD_LEN) {
        simml_disconnect_locked();
        pthread_mutex_unlock(&g_ipc_lock);
        return SIMML_ERR_IO;
    }

    void *rbody = NULL;
    if (rh.payload_len > 0) {
        rbody = malloc(rh.payload_len);
        if (!rbody || simml_read_all(sock, rbody, rh.payload_len) != 0) {
            free(rbody);
            simml_disconnect_locked();
            pthread_mutex_unlock(&g_ipc_lock);
            return SIMML_ERR_IO;
        }
    }
    pthread_mutex_unlock(&g_ipc_lock);

    if (resp_hdr) *resp_hdr = rh;
    if (resp_payload_out) {
        *resp_payload_out = rbody;
    } else {
        free(rbody);
    }
    return rh.status;
}

static int simml_init_arena(void) {
    long mb = 64;
    const char *env_mb = getenv("X86SIM_ML_ARENA_MB");
    if (env_mb && env_mb[0]) {
        long v = strtol(env_mb, NULL, 10);
        if (v >= 4 && v <= 1024) mb = v;
    }
    size_t bytes = (size_t)mb * 1024u * 1024u;
    void *base = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANON, -1, 0);
    if (base == MAP_FAILED) {
        SIMML_LOG("mmap MAP_SHARED arena (%zu bytes) failed: %s", bytes, strerror(errno));
        return -1;
    }

    // Export backing memfd via Darling syscall 599 (`SYS_X86SIM_MEMFD_FOR_REGION`).
    uint64_t fd_off = 0;
    uint32_t shared = 0;
    int memfd = x86sim_syscall(SYS_X86SIM_MEMFD_FOR_REGION, (uint64_t)(uintptr_t)base, (uint64_t)bytes,
                               &fd_off, &shared);
    if (memfd < 0 || !shared) {
        SIMML_LOG("syscall 599 failed for MAP_SHARED arena (%p, errno=%d, shared=%u)", base, errno, shared);
        if (memfd >= 0) close(memfd);
        munmap(base, bytes);
        return -1;
    }

    SimmlArenaRegReq req;
    req.arena_id  = 1u;
    req.flags     = 0u;
    req.fd_offset = fd_off;
    req.byte_len  = (uint64_t)bytes;

    SimmlHeader rh;
    int rc = simml_rpc(SIMML_OP_ARENA_REGISTER, &req, (uint32_t)sizeof(req), memfd, &rh, NULL);
    close(memfd);
    if (rc != SIMML_OK) {
        SIMML_LOG("SIMML_OP_ARENA_REGISTER rejected (status=%d)", rc);
        munmap(base, bytes);
        return -1;
    }

    SimmlArenaBlock *root = (SimmlArenaBlock *)calloc(1, sizeof(*root));
    if (!root) {
        munmap(base, bytes);
        return -1;
    }
    root->offset = 0;
    root->length = bytes;
    root->in_use = 0;
    root->next   = NULL;

    pthread_mutex_lock(&g_arena_lock);
    g_arena_base   = (uint8_t *)base;
    g_arena_bytes  = bytes;
    g_arena_id     = req.arena_id;
    g_arena_blocks = root;
    g_arena_ready  = 1;
    pthread_mutex_unlock(&g_arena_lock);

    SIMML_LOG("registered %ld MiB MAP_SHARED MLMultiArray memfd arena (id=%u, fd_off=%llu)",
              mb, req.arena_id, (unsigned long long)fd_off);
    return 0;
}

// ---------------------------------------------------------------------------------------------------------
// CoreML dtype helpers & per-model offload registry

static uint32_t ml_dtype_to_simml(NSInteger ml_dtype, size_t *elem_bytes_out) {
    // CoreML MLMultiArrayDataType values:
    //   Float16 = 65552 (0x10010), Float32 = 65568 (0x10020), Float64 = 65600 (0x10040), Int32 = 131104 (0x20020)
    switch (ml_dtype) {
        case 65552:
            if (elem_bytes_out) *elem_bytes_out = 2;
            return SIMML_DTYPE_FP16;
        case 65568:
            if (elem_bytes_out) *elem_bytes_out = 4;
            return SIMML_DTYPE_FP32;
        case 131104:
            if (elem_bytes_out) *elem_bytes_out = 4;
            return SIMML_DTYPE_INT32;
        default:
            if (elem_bytes_out) *elem_bytes_out = 0;
            return 0;
    }
}

static void simml_model_register(const void *model_ptr, uint32_t model_id, int supported) {
    pthread_mutex_lock(&g_models_lock);
    for (int i = 0; i < SIMML_MODEL_TABLE_CAP; ++i) {
        if (g_models[i].model_ptr == model_ptr || g_models[i].model_ptr == NULL) {
            g_models[i].model_ptr = model_ptr;
            g_models[i].model_id  = model_id;
            g_models[i].supported = supported;
            break;
        }
    }
    pthread_mutex_unlock(&g_models_lock);
}

static int simml_model_lookup(const void *model_ptr, uint32_t *model_id_out) {
    pthread_mutex_lock(&g_models_lock);
    for (int i = 0; i < SIMML_MODEL_TABLE_CAP; ++i) {
        if (g_models[i].model_ptr == model_ptr) {
            int sup = g_models[i].supported;
            if (model_id_out) *model_id_out = g_models[i].model_id;
            pthread_mutex_unlock(&g_models_lock);
            return sup;
        }
    }
    pthread_mutex_unlock(&g_models_lock);
    return 0;
}

static uint32_t simml_model_unregister(const void *model_ptr) {
    uint32_t removed_id = 0;
    pthread_mutex_lock(&g_models_lock);
    for (int i = 0; i < SIMML_MODEL_TABLE_CAP; ++i) {
        if (g_models[i].model_ptr == model_ptr) {
            removed_id = g_models[i].supported ? g_models[i].model_id : 0u;
            g_models[i].model_ptr = NULL;
            g_models[i].model_id  = 0;
            g_models[i].supported = 0;
            break;
        }
    }
    pthread_mutex_unlock(&g_models_lock);
    return removed_id;
}

static void simml_model_mark_fallback(const void *model_ptr) {
    pthread_mutex_lock(&g_models_lock);
    for (int i = 0; i < SIMML_MODEL_TABLE_CAP; ++i) {
        if (g_models[i].model_ptr == model_ptr) {
            g_models[i].supported = 0;
            break;
        }
    }
    pthread_mutex_unlock(&g_models_lock);
}

// ---------------------------------------------------------------------------------------------------------
// MLMultiArray swizzle: allocate tensor storage directly inside MAP_SHARED memfd arena

typedef id (*InitShapeIMP)(id, SEL, NSArray<NSNumber *> *, NSInteger, NSError **);
static InitShapeIMP g_orig_mlma_init_shape = NULL;

static id simml_mlma_init_with_shape(id self, SEL _cmd, NSArray<NSNumber *> *shape, NSInteger dataType,
                                     NSError **error) {
    size_t elem_bytes = 0;
    uint32_t dtype = ml_dtype_to_simml(dataType, &elem_bytes);
    if (g_arena_ready && dtype != 0 && shape != nil && [shape count] > 0 && [shape count] <= SIMML_MAX_DIMS) {
        NSUInteger ndim = [shape count];
        size_t total_elems = 1;
        BOOL overflow = NO;
        for (NSNumber *d in shape) {
            NSInteger v = [d integerValue];
            if (v <= 0 || total_elems > (SIZE_MAX / (size_t)v)) {
                overflow = YES;
                break;
            }
            total_elems *= (size_t)v;
        }
        size_t total_bytes = (!overflow && total_elems <= SIZE_MAX / elem_bytes) ? total_elems * elem_bytes : 0;
        SEL ptrSel = sel_registerName("initWithDataPointer:shape:dataType:strides:deallocator:error:");
        // H5: check selector availability BEFORE allocating or calling initWithDataPointer:.
        // Under MRC, once initWithDataPointer: is called on `self`, it consumes `self` (releasing it on nil return);
        // therefore NEVER message `self` again via g_orig_mlma_init_shape after initWithDataPointer: fails!
        if (total_bytes > 0 && [self respondsToSelector:ptrSel]) {
            void *arena_ptr = simml_arena_alloc(total_bytes);
            if (arena_ptr) {
                NSMutableArray<NSNumber *> *strides = [NSMutableArray arrayWithCapacity:ndim];
                size_t running = 1;
                NSUInteger raw_strides[SIMML_MAX_DIMS] = {0};
                for (NSInteger i = (NSInteger)ndim - 1; i >= 0; --i) {
                    raw_strides[i] = running;
                    running *= (size_t)[[shape objectAtIndex:(NSUInteger)i] integerValue];
                }
                for (NSUInteger i = 0; i < ndim; ++i) {
                    [strides addObject:@(raw_strides[i])];
                }

                void (^deallocBlock)(void *) = ^(void *bytes) {
                    simml_arena_free(bytes);
                };
                typedef id (*InitPtrFn)(id, SEL, void *, NSArray *, NSInteger, NSArray *, void (^)(void *), NSError **);
                id res = ((InitPtrFn)objc_msgSend)(self, ptrSel, arena_ptr, shape, dataType, strides,
                                                   deallocBlock, error);
                if (!res) {
                    simml_arena_free(arena_ptr);
                }
                return res;
            }
        }
    }
    return g_orig_mlma_init_shape(self, _cmd, shape, dataType, error);
}

// ---------------------------------------------------------------------------------------------------------
// MLModel swizzle: offload supported models, unregister on dealloc (no ABA), fail closed to CPU CoreML

typedef id   (*ModelWithUrlIMP)(id, SEL, NSURL *, id, NSError **);
typedef id   (*PredictIMP)(id, SEL, id, id, NSError **);
typedef void (*ModelDeallocIMP)(id, SEL);

static ModelWithUrlIMP g_orig_model_with_url = NULL;
static PredictIMP      g_orig_predict        = NULL;
static ModelDeallocIMP g_orig_model_dealloc  = NULL;

static void simml_model_dealloc(id self, SEL _cmd) {
    uint32_t model_id = simml_model_unregister((const void *)self);
    if (model_id != 0) {
        SimmlModelUnloadReq ureq = { model_id, 0u };
        SimmlHeader rh;
        (void)simml_rpc(SIMML_OP_MODEL_UNLOAD, &ureq, (uint32_t)sizeof(ureq), -1, &rh, NULL);
    }
    g_orig_model_dealloc(self, _cmd);
}

static id simml_model_with_url(id self, SEL _cmd, NSURL *url, id config, NSError **error) {
    id model = g_orig_model_with_url(self, _cmd, url, config, error);
    if (!model || !g_arena_ready || !url) return model;

    const char *path = [[url path] UTF8String];
    if (!path || path[0] == '\0') return model;
    uint32_t plen = (uint32_t)strlen(path);

    size_t req_bytes = sizeof(SimmlModelLoadReq) + plen;
    uint8_t *req_buf = (uint8_t *)malloc(req_bytes);
    if (!req_buf) return model;

    SimmlModelLoadReq lreq;
    lreq.flags    = 1u; /* on-disk .mlmodelc / .onnx / .dkml path */
    lreq.spec_len = plen;
    lreq.reserved = 0;
    memcpy(req_buf, &lreq, sizeof(lreq));
    memcpy(req_buf + sizeof(lreq), path, plen);

    SimmlHeader rh;
    void *rbody = NULL;
    int rc = simml_rpc(SIMML_OP_MODEL_LOAD, req_buf, (uint32_t)req_bytes, -1, &rh, &rbody);
    free(req_buf);

    if (rc == SIMML_OK && rbody && rh.payload_len >= sizeof(SimmlModelLoadResp)) {
        SimmlModelLoadResp lresp;
        memcpy(&lresp, rbody, sizeof(lresp));
        simml_model_register((const void *)model, lresp.model_id, 1);
        SIMML_LOG("model %s offloaded (model_id=%u, backend=%u)", path, lresp.model_id, lresp.backend_id);
    } else {
        // Fail-closed: keep model running on native Apple CPU CoreML!
        simml_model_register((const void *)model, 0, 0);
        SIMML_LOG("model %s unsupported by mlrt (status=%d): fail-closed to CPU CoreML", path, rc);
    }
    free(rbody);
    return model;
}

static int simml_fill_tensor_from_feature(id featureValue, SimmlTensorDesc *desc, int *scm_fd_out,
                                          void **iosurface_locked_out) {
    memset(desc, 0, sizeof(*desc));
    if (scm_fd_out) *scm_fd_out = -1;
    if (iosurface_locked_out) *iosurface_locked_out = NULL;

    // 1. MLMultiArray path (zero-copy if allocated inside MAP_SHARED memfd arena!).
    SEL maSel = sel_registerName("multiArrayValue");
    if ([featureValue respondsToSelector:maSel]) {
        id ma = ((id (*)(id, SEL))objc_msgSend)(featureValue, maSel);
        if (ma) {
            void *ptr = ((void *(*)(id, SEL))objc_msgSend)(ma, sel_registerName("dataPointer"));
            NSArray<NSNumber *> *shape = ((id (*)(id, SEL))objc_msgSend)(ma, sel_registerName("shape"));
            NSArray<NSNumber *> *strides = ((id (*)(id, SEL))objc_msgSend)(ma, sel_registerName("strides"));
            NSInteger dt = ((NSInteger (*)(id, SEL))objc_msgSend)(ma, sel_registerName("dataType"));
            size_t eb = 0;
            uint32_t sdt = ml_dtype_to_simml(dt, &eb);
            if (!ptr || !shape || sdt == 0 || [shape count] == 0 || [shape count] > SIMML_MAX_DIMS) return -1;

            size_t elems = 1;
            desc->ndim = (uint32_t)[shape count];
            for (uint32_t i = 0; i < desc->ndim; ++i) {
                uint32_t d = (uint32_t)[[shape objectAtIndex:i] unsignedIntegerValue];
                desc->shape[i] = d;
                desc->strides[i] = (strides && i < [strides count])
                                       ? (uint32_t)[[strides objectAtIndex:i] unsignedIntegerValue]
                                       : 1u;
                elems *= d;
            }
            desc->dtype    = sdt;
            desc->byte_len = (uint64_t)(elems * eb);

            uint32_t aid = 0;
            uint64_t off = 0;
            if (simml_arena_lookup_offset(ptr, (size_t)desc->byte_len, &aid, &off)) {
                desc->kind     = SIMML_BUF_ARENA;
                desc->arena_id = aid;
                desc->offset   = off;
                return 0;
            }
            // Non-arena MLMultiArray (e.g. caller passed malloc buffer): copy into arena would be needed,
            // or reject so caller falls back cleanly.
            return -1;
        }
    }

    // 2. CVPixelBuffer (IOSurface) zero-copy path via Darling syscall 599!
    SEL pbSel = sel_registerName("imageBufferValue");
    if ([featureValue respondsToSelector:pbSel] && p_CVPixelBufferGetIOSurface && p_IOSurfaceLock &&
        p_IOSurfaceUnlock && p_IOSurfaceGetBaseAddress && p_IOSurfaceGetWidth && p_IOSurfaceGetHeight &&
        p_IOSurfaceGetBytesPerRow && p_IOSurfaceGetAllocSize) {
        void *pb = ((void *(*)(id, SEL))objc_msgSend)(featureValue, pbSel);
        if (pb) {
            void *surf = p_CVPixelBufferGetIOSurface(pb);
            if (surf && p_IOSurfaceLock(surf, 1u /* kIOSurfaceLockReadOnly */, NULL) == 0) {
                void  *base = p_IOSurfaceGetBaseAddress(surf);
                size_t alloc_sz = p_IOSurfaceGetAllocSize(surf);
                uint64_t fd_off = 0;
                uint32_t shared = 0;
                int fd = x86sim_syscall(SYS_X86SIM_MEMFD_FOR_REGION, (uint64_t)(uintptr_t)base,
                                        (uint64_t)alloc_sz, &fd_off, &shared);
                if (fd >= 0 && shared) {
                    desc->kind       = SIMML_BUF_SCM_FD;
                    desc->dtype      = SIMML_DTYPE_BGRA8_IOSURFACE;
                    desc->ndim       = 4;
                    desc->offset     = fd_off;
                    desc->byte_len   = (uint64_t)alloc_sz;
                    desc->shape[0]   = 1u;
                    desc->shape[1]   = 4u;
                    desc->shape[2]   = (uint32_t)p_IOSurfaceGetHeight(surf);
                    desc->shape[3]   = (uint32_t)p_IOSurfaceGetWidth(surf);
                    desc->strides[0] = (uint32_t)p_IOSurfaceGetBytesPerRow(surf);
                    if (scm_fd_out) *scm_fd_out = fd;
                    if (iosurface_locked_out) *iosurface_locked_out = surf;
                    return 0;
                }
                if (fd >= 0) close(fd);
                p_IOSurfaceUnlock(surf, 1u, NULL);
            }
        }
    }
    return -1;
}

static id simml_predict(id self, SEL _cmd, id inputFeatures, id options, NSError **error) {
    uint32_t model_id = 0;
    if (!g_arena_ready || !simml_model_lookup((const void *)self, &model_id) || !inputFeatures) {
        return g_orig_predict(self, _cmd, inputFeatures, options, error);
    }

    NSSet<NSString *> *names = ((id (*)(id, SEL))objc_msgSend)(inputFeatures, sel_registerName("featureNames"));
    if (!names || [names count] == 0 || [names count] > SIMML_MAX_TENSORS) {
        return g_orig_predict(self, _cmd, inputFeatures, options, error);
    }

    NSArray<NSString *> *sortedNames = [[names allObjects] sortedArrayUsingSelector:@selector(compare:)];
    uint32_t n_in = (uint32_t)[sortedNames count];
    SimmlTensorDesc in_descs[SIMML_MAX_TENSORS];
    int attached_fd = -1;
    void *locked_surf = NULL;

    for (uint32_t i = 0; i < n_in; ++i) {
        id fv = ((id (*)(id, SEL, id))objc_msgSend)(inputFeatures, sel_registerName("featureValueForName:"),
                                                   [sortedNames objectAtIndex:i]);
        int fd = -1;
        void *surf = NULL;
        if (!fv || simml_fill_tensor_from_feature(fv, &in_descs[i], &fd, &surf) != 0) {
            if (attached_fd >= 0) close(attached_fd);
            if (locked_surf && p_IOSurfaceUnlock) p_IOSurfaceUnlock(locked_surf, 1u, NULL);
            return g_orig_predict(self, _cmd, inputFeatures, options, error);
        }
        if (fd >= 0) {
            if (attached_fd >= 0) {
                close(fd);
                if (surf && p_IOSurfaceUnlock) p_IOSurfaceUnlock(surf, 1u, NULL);
                close(attached_fd);
                if (locked_surf && p_IOSurfaceUnlock) p_IOSurfaceUnlock(locked_surf, 1u, NULL);
                return g_orig_predict(self, _cmd, inputFeatures, options, error);
            }
            attached_fd = fd;
            locked_surf = surf;
        }
    }

    // H5: derive actual output feature name, shape, strides, dtype, and byte size from
    // `MLModel.modelDescription.outputDescriptionsByName` (never hardcode 4096 bytes or @"output"!).
    NSString *outFeatureName = nil;
    NSArray<NSNumber *> *outShapeArr = nil;
    NSInteger outMlDtype = 65568; /* MLMultiArrayDataTypeFloat32 */
    size_t out_elem_bytes = 4u;
    uint32_t out_simml_dtype = SIMML_DTYPE_FP32;
    size_t out_bytes = 0;

    SEL descSel = sel_registerName("modelDescription");
    if ([self respondsToSelector:descSel]) {
        id modelDesc = ((id (*)(id, SEL))objc_msgSend)(self, descSel);
        if (modelDesc && [modelDesc respondsToSelector:sel_registerName("outputDescriptionsByName")]) {
            NSDictionary *outMap = ((id (*)(id, SEL))objc_msgSend)(modelDesc, sel_registerName("outputDescriptionsByName"));
            if (outMap && [outMap count] == 1) {
                outFeatureName = [[outMap allKeys] firstObject];
                id fdDesc = [outMap objectForKey:outFeatureName];
                if (fdDesc && [fdDesc respondsToSelector:sel_registerName("multiArrayConstraint")]) {
                    id cstr = ((id (*)(id, SEL))objc_msgSend)(fdDesc, sel_registerName("multiArrayConstraint"));
                    if (cstr) {
                        outShapeArr = ((id (*)(id, SEL))objc_msgSend)(cstr, sel_registerName("shape"));
                        outMlDtype  = ((NSInteger (*)(id, SEL))objc_msgSend)(cstr, sel_registerName("dataType"));
                        out_simml_dtype = ml_dtype_to_simml(outMlDtype, &out_elem_bytes);
                    }
                }
            }
        }
    }

    if (!outFeatureName || !outShapeArr || [outShapeArr count] == 0 || [outShapeArr count] > SIMML_MAX_DIMS ||
        out_simml_dtype == 0 || out_elem_bytes == 0) {
        if (attached_fd >= 0) close(attached_fd);
        if (locked_surf && p_IOSurfaceUnlock) p_IOSurfaceUnlock(locked_surf, 1u, NULL);
        return g_orig_predict(self, _cmd, inputFeatures, options, error);
    }

    SimmlTensorDesc out_desc;
    memset(&out_desc, 0, sizeof(out_desc));
    out_desc.kind  = SIMML_BUF_ARENA;
    out_desc.dtype = out_simml_dtype;
    out_desc.ndim  = (uint32_t)[outShapeArr count];
    size_t out_elems = 1u;
    BOOL shape_ok = YES;
    for (uint32_t i = 0; i < out_desc.ndim; ++i) {
        NSInteger d = [[outShapeArr objectAtIndex:i] integerValue];
        if (d <= 0 || out_elems > (SIZE_MAX / (size_t)d)) {
            shape_ok = NO;
            break;
        }
        out_desc.shape[i] = (uint32_t)d;
        out_elems *= (size_t)d;
    }
    if (!shape_ok || out_elems > (SIZE_MAX / out_elem_bytes)) {
        if (attached_fd >= 0) close(attached_fd);
        if (locked_surf && p_IOSurfaceUnlock) p_IOSurfaceUnlock(locked_surf, 1u, NULL);
        return g_orig_predict(self, _cmd, inputFeatures, options, error);
    }
    out_bytes = out_elems * out_elem_bytes;

    NSMutableArray<NSNumber *> *outStridesArr = [NSMutableArray arrayWithCapacity:out_desc.ndim];
    size_t run_stride = 1u;
    for (int i = (int)out_desc.ndim - 1; i >= 0; --i) {
        out_desc.strides[i] = (uint32_t)run_stride;
        run_stride *= out_desc.shape[i];
    }
    for (uint32_t i = 0; i < out_desc.ndim; ++i) {
        [outStridesArr addObject:@(out_desc.strides[i])];
    }

    void *out_ptr = simml_arena_alloc(out_bytes);
    if (!out_ptr) {
        if (attached_fd >= 0) close(attached_fd);
        if (locked_surf && p_IOSurfaceUnlock) p_IOSurfaceUnlock(locked_surf, 1u, NULL);
        return g_orig_predict(self, _cmd, inputFeatures, options, error);
    }
    out_desc.byte_len = (uint64_t)out_bytes;
    (void)simml_arena_lookup_offset(out_ptr, out_bytes, &out_desc.arena_id, &out_desc.offset);

    size_t payload_sz = sizeof(SimmlInferReq) + (n_in + 1u) * sizeof(SimmlTensorDesc);
    uint8_t *payload = (uint8_t *)malloc(payload_sz);
    int rc = SIMML_ERR_IO;
    if (payload) {
        SimmlInferReq ireq = { model_id, n_in, 1u, 0u };
        memcpy(payload, &ireq, sizeof(ireq));
        memcpy(payload + sizeof(ireq), in_descs, n_in * sizeof(SimmlTensorDesc));
        memcpy(payload + sizeof(ireq) + n_in * sizeof(SimmlTensorDesc), &out_desc, sizeof(out_desc));
        SimmlHeader rh;
        rc = simml_rpc(SIMML_OP_INFER, payload, (uint32_t)payload_sz, attached_fd, &rh, NULL);
        free(payload);
    }

    if (attached_fd >= 0) close(attached_fd);
    if (locked_surf && p_IOSurfaceUnlock) p_IOSurfaceUnlock(locked_surf, 1u, NULL);

    if (rc != SIMML_OK) {
        simml_arena_free(out_ptr);
        if (rc == SIMML_ERR_UNSUPPORTED) {
            simml_model_mark_fallback((const void *)self);
        }
        return g_orig_predict(self, _cmd, inputFeatures, options, error);
    }

    // Wrap zero-copy output buffer back into an MLMultiArray + MLDictionaryFeatureProvider (MRC: autoreleased).
    // H5: once `outArr` owns `out_ptr` via `deallocBlock`, clear `out_ptr = NULL` to prevent double-free!
    Class maCls   = objc_getClass("MLMultiArray");
    Class fvCls   = objc_getClass("MLFeatureValue");
    Class provCls = objc_getClass("MLDictionaryFeatureProvider");
    if (maCls && fvCls && provCls) {
        void (^deallocBlock)(void *) = ^(void *bytes) { simml_arena_free(bytes); };
        typedef id (*InitPtrFn)(id, SEL, void *, NSArray *, NSInteger, NSArray *, void (^)(void *), NSError **);
        id outArr = ((InitPtrFn)objc_msgSend)([maCls alloc],
                                              sel_registerName("initWithDataPointer:shape:dataType:strides:deallocator:error:"),
                                              out_ptr, outShapeArr, outMlDtype, outStridesArr,
                                              deallocBlock, error);
        if (outArr) {
            out_ptr = NULL;  // Ownership transferred to outArr's deallocBlock!
            [outArr autorelease];
            id outFv = ((id (*)(id, SEL, id))objc_msgSend)(fvCls, sel_registerName("featureValueWithMultiArray:"), outArr);
            if (outFv) {
                id provider = ((id (*)(id, SEL, id, NSError **))objc_msgSend)(
                    [provCls alloc], sel_registerName("initWithDictionary:error:"), @{ outFeatureName : outFv }, error);
                if (provider) return [provider autorelease];
            }
        }
    }
    if (out_ptr) simml_arena_free(out_ptr);
    return g_orig_predict(self, _cmd, inputFeatures, options, error);
}

// ---------------------------------------------------------------------------------------------------------
// Constructor: inert unless X86SIM_ML_OFFLOAD=1

__attribute__((constructor))
static void simml_bootstrap(void) {
    const char *en = getenv("X86SIM_ML_OFFLOAD");
    if (!en || strcmp(en, "1") != 0) return;

    const char *tr = getenv("X86SIM_ML_TRACE");
    g_trace = (tr && atoi(tr) != 0) ? 1 : 0;

    simml_resolve_iosurface_syms();

    SimmlHeader rh;
    void *rbody = NULL;
    int rc = simml_rpc(SIMML_OP_PING, NULL, 0, -1, &rh, &rbody);
    free(rbody);
    if (rc != SIMML_OK) {
        SIMML_LOG("mlrt daemon unreachable (status=%d): staying fail-closed on CPU CoreML", rc);
        return;
    }

    if (simml_init_arena() != 0) {
        SIMML_LOG("shared memfd arena setup failed: staying fail-closed on CPU CoreML");
        return;
    }

    Class maCls = objc_getClass("MLMultiArray");
    if (maCls) {
        Method m = class_getInstanceMethod(maCls, sel_registerName("initWithShape:dataType:error:"));
        if (m) {
            g_orig_mlma_init_shape = (InitShapeIMP)method_setImplementation(m, (IMP)simml_mlma_init_with_shape);
            SIMML_LOG("swizzled -[MLMultiArray initWithShape:dataType:error:] -> MAP_SHARED memfd arena");
        }
    }

    Class modelCls = objc_getClass("MLModel");
    if (modelCls) {
        Method mLoad = class_getClassMethod(modelCls, sel_registerName("modelWithContentsOfURL:configuration:error:"));
        if (mLoad) {
            g_orig_model_with_url = (ModelWithUrlIMP)method_setImplementation(mLoad, (IMP)simml_model_with_url);
        }
        Method mPred = class_getInstanceMethod(modelCls, sel_registerName("predictionFromFeatures:options:error:"));
        if (mPred) {
            g_orig_predict = (PredictIMP)method_setImplementation(mPred, (IMP)simml_predict);
        }
        Method mDealloc = class_getInstanceMethod(modelCls, sel_registerName("dealloc"));
        if (mDealloc) {
            g_orig_model_dealloc = (ModelDeallocIMP)method_setImplementation(mDealloc, (IMP)simml_model_dealloc);
        }
        SIMML_LOG("swizzled MLModel load/predict/dealloc with fail-closed CPU CoreML fallback");
    }
}
