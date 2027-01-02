// x86Sim: libvkmtl.dylib -- our MTLDevice for the Metal simulator service (metalhostd).
//
// Apple's MTLSimImplementation (the server half of the iOS simulator's Metal transport) replays every app's
// Metal calls on the device MTLCreateSystemDefaultDevice() returns in its process. In metalhostd that is
// VKMTLDevice: Metal objects that forward to mtlvk, a native Linux process running them on Vulkan, over a
// Unix socket in the VKMTL protocol (vkmtl_proto.h). Buffer memory goes over without copies: the memfd
// behind the pages (Darling syscall 599) is passed with SCM_RIGHTS and mtlvk imports the same pages.
//
// Stages 1-3 of PLAN.md: device info, buffers, textures (replaceRegion/getBytes), blit encoders, render
// passes that only clear, command buffers with handlers, shared events, fences. Stage 4: libraries
// (metallibs, translated to SPIR-V by mtlvk), functions with constants, compute pipeline states, samplers,
// compute encoders, GPU addresses of buffers (the runtime's: shaders read pointers through them). Stage 5:
// render pipeline states (vertex descriptors, blending, attachment formats), depth-stencil states, render
// encoders (state, bindings, draws), textures over buffers and IOSurfaces (the surface's pages from
// iosurfaced, imported without copies). Anything else is logged ("vkmtl: unimplemented") and answers zero/nil.
#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>
#import <Metal/Metal.h>
#import <IOSurface/IOSurfaceRef.h>
#import <objc/runtime.h>
#import <objc/message.h>
// The iOS / tvOS / watchOS simulator SDKs' Metal headers leave MTLSharedTextureHandle out (the visionOS one has it);
// the class is in every runtime's Metal and only used here as a pointer type.
@class MTLSharedTextureHandle;
#import <mach/mach.h>
#import <mach/mach_time.h>
#import <dlfcn.h>
#import <mach-o/dyld.h>
#import <mach-o/loader.h>
#import <sys/mman.h>
#import <sys/stat.h>
#import <sys/socket.h>
#import <sys/un.h>
#import <pthread.h>
#import <stdatomic.h>
#import <fcntl.h>
#import <errno.h>
#import <stdarg.h>
#import <string.h>
#import <unistd.h>
#import <time.h>
#include "iosurfaced_shm.h"
#include "vkmtl_send.h"
#include "vkmtl_cmd.h"
#include "vkmtl_event_ipc.h"

// mach_msg / mach_msg_destroy are marked unavailable on tvOS / watchOS SDKs (symbols exist in libSystem).
extern mach_msg_return_t x86_mach_msg(mach_msg_header_t* msg, mach_msg_option_t option, mach_msg_size_t send_size,
	mach_msg_size_t rcv_size, mach_port_name_t rcv_name, mach_msg_timeout_t timeout, mach_port_name_t notify)
	__asm__("_mach_msg");
extern void x86_mach_msg_destroy(mach_msg_header_t* msg) __asm__("_mach_msg_destroy");

static uint64_t vk_now_ns(void) {
	static mach_timebase_info_data_t tb = { 1, 1 };
	static dispatch_once_t once;
	dispatch_once(&once, ^{ mach_timebase_info(&tb); });
	uint64_t t = mach_absolute_time();
	return tb.denom ? (uint64_t)(((__uint128_t)t * tb.numer) / tb.denom) : t;
}

static int g_verbose;
static int g_probe_caps;
static int g_direct_mode;
static int g_present_on_complete;
static _Atomic int g_direct_log_lines;
static FILE* g_direct_log_fp;
static pthread_mutex_t g_direct_log_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t g_probe_lock = PTHREAD_MUTEX_INITIALIZER;
static char g_probe_seen[128][96];
static int g_probe_seen_count;

static void vk_log_line(const char* fmt, ...) __attribute__((format(printf, 1, 2)));
static void vk_log_line(const char* fmt, ...) {
	char buf[1024];
	va_list ap;
	va_start(ap, fmt);
	int n = vsnprintf(buf, sizeof(buf), fmt, ap);
	va_end(ap);
	if (n < 0) return;
	fprintf(stderr, "vkmtl: %s\n", buf);
	fflush(stderr);
	if (g_direct_mode && atomic_fetch_add(&g_direct_log_lines, 1) < 256) {
		pthread_mutex_lock(&g_direct_log_lock);
		if (!g_direct_log_fp) {
			const char* prog = getprogname();
			const char* sock = getenv("X86SIM_MTLVK_SOCKET");
			char path[512];
			if (sock && *sock) {
				const char* slash = strrchr(sock, '/');
				if (slash && slash > sock) {
					size_t dlen = (size_t)(slash - sock);
					if (dlen < 360) {
						snprintf(path, sizeof(path), "/Volumes/SystemRoot%.*s/vkmtl-direct-%s-%d.log",
							(int)dlen, sock, prog ? prog : "proc", (int)getpid());
						g_direct_log_fp = fopen(path, "a");
					}
				}
			}
			if (!g_direct_log_fp) {
				snprintf(path, sizeof(path), "/private/tmp/vkmtl-direct-%s-%d.log", prog ? prog : "proc", (int)getpid());
				g_direct_log_fp = fopen(path, "a");
			}
		}
		if (g_direct_log_fp) {
			fprintf(g_direct_log_fp, "vkmtl: %s\n", buf);
			fflush(g_direct_log_fp);
		}
		pthread_mutex_unlock(&g_direct_log_lock);
	}
}
#define VKLOG(...) vk_log_line(__VA_ARGS__)
#define VKTRACE(...) do { if (g_verbose) VKLOG(__VA_ARGS__); } while (0)

static void vk_probe_log_once(const char* kind, const char* key) {
	if (!g_probe_caps || !kind || !key) return;
	char full[96];
	snprintf(full, sizeof(full), "%s:%s", kind, key);
	pthread_mutex_lock(&g_probe_lock);
	for (int i = 0; i < g_probe_seen_count; i++) {
		if (strcmp(g_probe_seen[i], full) == 0) {
			pthread_mutex_unlock(&g_probe_lock);
			return;
		}
	}
	if (g_probe_seen_count < 128) {
		strncpy(g_probe_seen[g_probe_seen_count], full, sizeof(g_probe_seen[0]) - 1);
		g_probe_seen[g_probe_seen_count][sizeof(g_probe_seen[0]) - 1] = '\0';
		g_probe_seen_count++;
		pthread_mutex_unlock(&g_probe_lock);
		VKLOG("probe_caps: %s", full);
		return;
	}
	pthread_mutex_unlock(&g_probe_lock);
}

void VKMTLSetDirectMode(int on) { g_direct_mode = on; }

// Platforms 1: the same libSystem symbol under another name (tvOS/watchOS headers mark syscall() unavailable)
extern int x86sim_syscall(int, ...) __asm("_syscall");
#define SYS_X86SIM_MEMFD_FOR_REGION 599

// ---------------------------------------------------------------------------------------------------------
// Connection to mtlvk

static _Atomic int g_sock = -1;
static pthread_mutex_t g_send_lock = PTHREAD_MUTEX_INITIALIZER;
static _Atomic uint64_t g_seq = 1;
static _Atomic uint64_t g_next_id = 1;

typedef struct pending { uint64_t seq; void* data; uint32_t size; int done; pthread_cond_t cond; struct pending* next; } pending;
static pending* g_pending;
static pthread_mutex_t g_plock = PTHREAD_MUTEX_INITIALIZER;

static uint64_t vk_new_id(void) { return atomic_fetch_add(&g_next_id, 1); }

typedef struct {
	int fd;
	size_t pos, len;
	unsigned char buf[65536];
} vk_rbuf;

static int rbuf_read_all(vk_rbuf* rb, void* dst, size_t n) {
	unsigned char* out = dst;
	while (n) {
		size_t avail = rb->len - rb->pos;
		if (avail) {
			size_t take = avail < n ? avail : n;
			memcpy(out, rb->buf + rb->pos, take);
			rb->pos += take;
			out += take;
			n -= take;
			continue;
		}
		if (n >= sizeof(rb->buf)) {
			ssize_t r = read(rb->fd, out, n);
			if (r < 0) { if (errno == EINTR) continue; return -1; }
			if (r == 0) return -1;
			out += r;
			n -= (size_t)r;
		} else {
			ssize_t r = read(rb->fd, rb->buf, sizeof(rb->buf));
			if (r < 0) { if (errno == EINTR) continue; return -1; }
			if (r == 0) return -1;
			rb->pos = 0;
			rb->len = (size_t)r;
		}
	}
	return 0;
}

enum { VK_DEL_BATCH_MAX = 32 };
static uint64_t g_del_batch[VK_DEL_BATCH_MAX];
static uint32_t g_del_count;
static dispatch_source_t g_del_timer;
static int g_del_timer_armed;

static int vk_flush_del_locked(int sock) {
	if (!g_del_count) return 0;
	uint32_t n = g_del_count;
	g_del_count = 0;
	if (g_del_timer_armed && g_del_timer) {
		dispatch_source_set_timer(g_del_timer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
		g_del_timer_armed = 0;
	}
	if (sock < 0) return 0;
	return vk_write_frame(sock, VKMTL_OBJ_DEL, 0, g_del_batch, n * (uint32_t)sizeof(uint64_t), NULL, 0, -1);
}

static void vk_del_flush_timer_cb(void) {
	pthread_mutex_lock(&g_send_lock);
	int sock = g_sock;
	if (vk_flush_del_locked(sock) < 0 && sock >= 0) {
		VKLOG("send op %u: %s", VKMTL_OBJ_DEL, strerror(errno));
		shutdown(sock, SHUT_RDWR);
	}
	pthread_mutex_unlock(&g_send_lock);
}

static int vk_send_parts(uint32_t op, uint64_t seq, const void* prefix, uint32_t prefix_size,
	const void* body, size_t body_size, int fd) {
	int rc = 0;
	pthread_mutex_lock(&g_send_lock);
	int sock = g_sock;
	if (op == VKMTL_OBJ_DEL && seq == 0 && prefix_size == sizeof(uint64_t) && body_size == 0 && fd < 0) {
		if (sock >= 0) {
			uint64_t id;
			memcpy(&id, prefix, sizeof(id));
			g_del_batch[g_del_count++] = id;
			if (g_del_count >= VK_DEL_BATCH_MAX) {
				if (vk_flush_del_locked(sock) < 0) {
					VKLOG("send op %u: %s", op, strerror(errno));
					shutdown(sock, SHUT_RDWR);
					rc = -1;
				}
			} else if (!g_del_timer_armed) {
				if (!g_del_timer) {
					g_del_timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
						dispatch_get_global_queue(QOS_CLASS_UTILITY, 0));
					dispatch_source_set_event_handler(g_del_timer, ^{ vk_del_flush_timer_cb(); });
					dispatch_resume(g_del_timer);
				}
				dispatch_source_set_timer(g_del_timer, dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC),
					DISPATCH_TIME_FOREVER, 20 * NSEC_PER_MSEC);
				g_del_timer_armed = 1;
			}
		} else {
			rc = -1;
		}
		pthread_mutex_unlock(&g_send_lock);
		return rc;
	}
	if (sock >= 0) {
		if (vk_flush_del_locked(sock) < 0) {
			VKLOG("send op %u: %s", VKMTL_OBJ_DEL, strerror(errno));
			shutdown(sock, SHUT_RDWR);
			rc = -1;
		} else if (vk_write_frame(sock, op, seq, prefix, prefix_size, body, body_size, fd) < 0) {
			VKLOG("send op %u: %s", op, strerror(errno));
			// A partial frame cannot be resumed by another sender. Wake the connection-loss reader.
			shutdown(sock, SHUT_RDWR);
			rc = -1;
		}
	} else {
		rc = -1;
	}
	pthread_mutex_unlock(&g_send_lock);
	return rc;
}
static void vk_send_seq(uint32_t op, uint64_t seq, const void* payload, uint32_t size, int fd) {
	vk_send_parts(op, seq, payload, size, NULL, 0, fd);
}
static void vk_send(uint32_t op, const void* payload, uint32_t size) { vk_send_seq(op, 0, payload, size, -1); }

// Sends a request and waits for its reply. Returns the reply payload (malloc'd; caller frees) or NULL.
static void* vk_call_fd(uint32_t op, const void* payload, uint32_t size, int fd, uint32_t* out_size) {
	pending p = { atomic_fetch_add(&g_seq, 1), NULL, 0, 0, PTHREAD_COND_INITIALIZER, NULL };
	pthread_cond_init(&p.cond, NULL);
	pthread_mutex_lock(&g_plock);
	p.next = g_pending; g_pending = &p;
	pthread_mutex_unlock(&g_plock);
	vk_send_seq(op, p.seq, payload, size, fd);
	pthread_mutex_lock(&g_plock);
	while (!p.done && g_sock >= 0) pthread_cond_wait(&p.cond, &g_plock);
	for (pending** pp = &g_pending; *pp; pp = &(*pp)->next) if (*pp == &p) { *pp = p.next; break; }
	pthread_mutex_unlock(&g_plock);
	pthread_cond_destroy(&p.cond);
	if (out_size) *out_size = p.size;
	return p.data;
}
static void* vk_call(uint32_t op, const void* payload, uint32_t size, uint32_t* out_size) { return vk_call_fd(op, payload, size, -1, out_size); }

@class VKMTLCommandBuffer;
__thread pid_t g_vkmtl_client_pid = 0;
static void vk_cb_done(uint64_t cb, uint32_t status, uint32_t error, double start, double end);
static void vk_buf_data(uint64_t cb_id, uint64_t buf_id, uint64_t off, uint64_t len, const void* bytes);
static void vk_wake_all_inflight(void);

static void* vk_reader(void* arg) {
	(void)arg;
	pthread_setname_np("vkmtl.reader");
	vk_rbuf rb = { g_sock, 0, 0, { 0 } };
	unsigned char* push_buf = NULL;
	size_t push_cap = 0;
	for (;;) {
		vkmtl_hdr h;
		if (rbuf_read_all(&rb, &h, sizeof(h)) < 0) break;
		if (h.op == VKMTL_EV_CB_DONE && h.size == 32) {
			unsigned char ev[32];
			if (rbuf_read_all(&rb, ev, 32) < 0) break;
			uint64_t cb; uint32_t st, er; double t0, t1;
			memcpy(&cb, ev, 8); memcpy(&st, ev + 8, 4); memcpy(&er, ev + 12, 4);
			memcpy(&t0, ev + 16, 8); memcpy(&t1, ev + 24, 8);
			@autoreleasepool { vk_cb_done(cb, st, er, t0, t1); }
			continue;
		}
		if (h.op == VKMTL_EV_BUF_DATA && h.size >= 32) {
			unsigned char hdr32[32];
			if (rbuf_read_all(&rb, hdr32, 32) < 0) break;
			uint64_t cb_id, buf_id, off, len;
			memcpy(&cb_id, hdr32, 8);
			memcpy(&buf_id, hdr32 + 8, 8);
			memcpy(&off, hdr32 + 16, 8);
			memcpy(&len, hdr32 + 24, 8);
			size_t body_len = (size_t)h.size - 32u;
			unsigned char* dst = NULL;
			unsigned char* oneshot = NULL;
			if (body_len > 0) {
				if (body_len <= (size_t)(8 * 1024 * 1024)) {
					if (body_len > push_cap) {
						unsigned char* grown = realloc(push_buf, body_len);
						if (!grown) break;
						push_buf = grown;
						push_cap = body_len;
					}
					dst = push_buf;
				} else {
					oneshot = malloc(body_len);
					if (!oneshot) break;
					dst = oneshot;
				}
				if (rbuf_read_all(&rb, dst, body_len) < 0) {
					free(oneshot);
					break;
				}
			}
			if (len == (uint64_t)body_len) {
				@autoreleasepool { vk_buf_data(cb_id, buf_id, off, len, dst); }
			}
			free(oneshot);
			continue;
		}
		void* data = h.size ? malloc(h.size) : NULL;
		if (h.size && !data) break;
		if (h.size && rbuf_read_all(&rb, data, h.size) < 0) { free(data); break; }
		if (h.op & VKMTL_REPLY) {
			pthread_mutex_lock(&g_plock);
			for (pending* p = g_pending; p; p = p->next) {
				if (p->seq == h.seq) {
					p->data = data; p->size = h.size; p->done = 1; data = NULL;
					pthread_cond_signal(&p->cond);
					break;
				}
			}
			pthread_mutex_unlock(&g_plock);
			free(data);
		} else if (h.op == VKMTL_EV_CB_DONE && h.size >= 32) {
			uint64_t cb; uint32_t st, er; double t0, t1;
			memcpy(&cb, data, 8); memcpy(&st, (char*)data + 8, 4); memcpy(&er, (char*)data + 12, 4);
			memcpy(&t0, (char*)data + 16, 8); memcpy(&t1, (char*)data + 24, 8);
			free(data);
			@autoreleasepool { vk_cb_done(cb, st, er, t0, t1); }
		} else {
			free(data);
		}
	}
	free(push_buf);
	VKLOG("connection to mtlvk lost");
	// x86Sim: without mtlvk every object fails (a black screen in CA). Exit, so the clients' connections end and
	// launchd's next metalhostd (started on demand) refuses new clients until mtlvk is back: they then get no
	// device and fall back to software rendering (see metalhostd.m).
	// (exit on the main queue: an _exit() from this thread while others were inside darlingserver calls made
	// darlingserver abort in Thread::setPendingCall and took the whole simulator down)
	if (!g_direct_mode && !getenv("X86SIM_VKMTL_KEEP_ON_LOSS")) dispatch_async(dispatch_get_main_queue(), ^{ exit(2); });
	pthread_mutex_lock(&g_send_lock);
	int dead_fd = rb.fd;
	pthread_mutex_lock(&g_plock);
	g_sock = -1;
	for (pending* p = g_pending; p; p = p->next) pthread_cond_signal(&p->cond);
	pthread_mutex_unlock(&g_plock);
	if (dead_fd >= 0) close(dead_fd);
	pthread_mutex_unlock(&g_send_lock);
	vk_wake_all_inflight();
	return NULL;
}

// mtlvk's socket ($X86SIM_MTLVK_SOCKET, a Linux path) as seen from Darling.
void VKMTLSocketAddress(struct sockaddr_un* a) {
	const char* path = getenv("X86SIM_MTLVK_SOCKET");
	memset(a, 0, sizeof(*a));
	a->sun_family = AF_UNIX;
	snprintf(a->sun_path, sizeof(a->sun_path), "/Volumes/SystemRoot%s", path ? path : VKMTL_SOCKET_DEFAULT);
}

static int vk_connect(void) {
	struct sockaddr_un a;
	VKMTLSocketAddress(&a);
	const char* full = a.sun_path;
	int max_attempts = g_direct_mode ? 10 : 50;
	useconds_t retry_us = g_direct_mode ? 50000 : 100000;
	for (int attempt = 0; attempt < max_attempts; attempt++) {
		int s = socket(AF_UNIX, SOCK_STREAM, 0);
		if (s < 0) {
			if (attempt == 0) VKLOG("socket: errno %d (retrying)", errno);
			usleep(retry_us);
			continue;
		}
		// x86Sim: a write to a peer that went away fails with EPIPE (vk_send_parts shuts the socket down, the reader sees
		// the loss) instead of raising SIGPIPE, whose default action terminates metalhostd and every client's Metal with it
		int one = 1;
		if (setsockopt(s, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one)) < 0 && attempt == 0) VKLOG("SO_NOSIGPIPE: errno %d", errno);
		if (connect(s, (struct sockaddr*)&a, sizeof(a)) == 0) {
			g_sock = s;
			pthread_t t;
			if (pthread_create(&t, NULL, vk_reader, NULL) == 0) {
				pthread_detach(t);
				return 0;
			}
			g_sock = -1;
			close(s);
			return -1;
		}
		if (attempt == 0) VKLOG("connect %s: errno %d (retrying)", full, errno);
		close(s);
		if (g_direct_mode && errno == EACCES) break;
		usleep(retry_us);
	}
	VKLOG("no mtlvk at %s", full);
	return -1;
}

// little-endian payload builder (wbuf, wb_put, wb_u32, wb_u64) and in-place commands (wb_cmd): vkmtl_cmd.h

// ---------------------------------------------------------------------------------------------------------
// Forwarding base: logs selectors we don't implement (answering zero) instead of raising

static const char* const kProtocols[] = { "MTLDevice", "MTLDeviceSPI", "MTLBuffer", "MTLBufferSPI", "MTLTexture", "MTLTextureSPI",
	"MTLResource", "MTLResourceSPI", "MTLAllocation", "MTLCommandQueue", "MTLCommandQueueSPI", "MTLCommandBuffer", "MTLCommandBufferSPI",
	"MTLBlitCommandEncoder", "MTLBlitCommandEncoderSPI", "MTLRenderCommandEncoder", "MTLRenderCommandEncoderSPI", "MTLCommandEncoder",
	"MTLSharedEvent", "MTLEvent", "MTLFence", "MTLComputeCommandEncoder", "MTLComputeCommandEncoderSPI", "MTLLibrary", "MTLLibrarySPI",
	"MTLFunction", "MTLFunctionSPI", "MTLComputePipelineState", "MTLSamplerState", "MTLRenderPipelineState", "MTLDepthStencilState", NULL };

@interface VKMTLObject : NSObject {
@public
	uint64_t _vkid;
	NSString* _label;
}
@property (copy) NSString* label;
@end

// Platforms 2: every resource mtlvk makes is hazard-tracked. Fences (updateFence/waitForFence) and render encoders'
// memory barriers are not carried to mtlvk, so an untracked resource had nothing ordering its uses: RealityKit renders
// its environment into an untracked texture and composes it into the frame in a later pass ordered only by a fence,
// and the compose read the texture while it was still being drawn (each visionOS frame showed a room part-drawn at a
// different point: black walls, missing furniture). Metal's automatic tracking orders at least as much as the
// program's fences would. The client still sees the options it asked for.
static inline MTLResourceOptions vk_tracked(MTLResourceOptions o) {
	return (o & ~(MTLResourceOptions)MTLResourceHazardTrackingModeMask) | MTLResourceHazardTrackingModeTracked;
}

@implementation VKMTLObject
@synthesize label = _label;
- (void)dealloc { [_label release]; [super dealloc]; }
- (NSMethodSignature*)methodSignatureForSelector:(SEL)sel {
	NSMethodSignature* s = [super methodSignatureForSelector:sel];
	if (s) return s;
	for (int i = 0; kProtocols[i]; i++) {
		Protocol* p = objc_getProtocol(kProtocols[i]);
		if (!p) continue;
		for (int req = 1; req >= 0; req--) {
			struct objc_method_description d = protocol_getMethodDescription(p, sel, req, YES);
			if (d.types) return [NSMethodSignature signatureWithObjCTypes:d.types];
		}
	}
	// unknown: guess object-sized arguments and return
	const char* n = sel_getName(sel);
	char types[64] = "@@:";
	for (const char* c = n; *c && strlen(types) < sizeof(types) - 2; c++) if (*c == ':') strcat(types, "@");
	return [NSMethodSignature signatureWithObjCTypes:types];
}
- (void)forwardInvocation:(NSInvocation*)inv {
	VKLOG("unimplemented -[%s %s]", class_getName([self class]), sel_getName(inv.selector));
	NSUInteger n = inv.methodSignature.methodReturnLength;
	if (n) {
		void* z = calloc(1, n);
		[inv setReturnValue:z];
		free(z);
	}
}
@end

// ---------------------------------------------------------------------------------------------------------
// Device

@interface VKMTLDevice : VKMTLObject {
@public
	NSString* _name;
	uint64_t _registryID, _workingSet, _maxBufferLength;
	BOOL _unified;
	BOOL _simCaps;
	NSUInteger _profile;
	NSUInteger _linearAlignment;
}
@end

static VKMTLDevice* g_device;

@interface VKMTLResource : VKMTLObject {
@public
	MTLResourceOptions _options;
}
@end

@implementation VKMTLResource
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (MTLResourceOptions)resourceOptions { return _options; }
- (MTLCPUCacheMode)cpuCacheMode { return (MTLCPUCacheMode)(_options & 0xf); }
- (MTLStorageMode)storageMode { return (MTLStorageMode)((_options >> 4) & 0xf); }
- (MTLHazardTrackingMode)hazardTrackingMode { return (MTLHazardTrackingMode)((_options >> 8) & 0x3); }
- (MTLPurgeableState)setPurgeableState:(MTLPurgeableState)state { (void)state; return MTLPurgeableStateNonVolatile; }
- (void)makeAliasable {}
- (BOOL)isAliasable { return NO; }
- (id<MTLHeap>)heap { return nil; }
- (NSUInteger)heapOffset { return 0; }
- (NSUInteger)unfilteredResourceOptions { return _options; }
- (uint64_t)uniqueIdentifier { return _vkid; }
- (BOOL)isPurgeable { return NO; }
- (void)dealloc {
	if (_vkid) vk_send(VKMTL_OBJ_DEL, &_vkid, 8);  // VKMTLBuffer/VKMTLTexture sent it already (and cleared _vkid)
	[super dealloc];
}
@end

// ---------------------------------------------------------------------------------------------------------
// Buffers

@interface VKMTLBuffer : VKMTLResource {
@public
	void* _contents;
	NSUInteger _length;
	size_t _ownedLen;          // our own mmap (newBufferWithLength/Bytes)
	void (^_deallocator)(void*, NSUInteger);
	BOOL _brokerPlane;
	BOOL _copied;              // mtlvk holds a copy: selective BUF_WRITE before commits, BUF_READ after writes
	uint64_t _gpuAddress;      // the buffer's address in mtlvk's (the runtime's) GPU address space
	_Atomic int _addrExposed;  // sticky: -gpuAddress (or backing texture -gpuResourceID) was observed by guest
	uint32_t _pendingGpuWrites;// in-flight CBs writing this _copied buffer (guarded by g_copied_lock)
	uint32_t _pendingWaitWrites;// subset of _pendingGpuWrites from CBs encoding C_WAIT (guarded by g_copied_lock)
}
- (void)vkMarkAddrExposed;
- (void)pushToGPU;
- (void)pullFromGPU;
@end

static _Atomic uint32_t g_copied_count;
static uint32_t g_server_caps;
static NSHashTable* g_exposedCopied;      // weak VKMTLBuffer with _copied && _addrExposed
static pthread_mutex_t g_copied_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_copied_write_cond = PTHREAD_COND_INITIALIZER;

// Open-addressed table mapping live _copied buffer _vkid -> non-owning VKMTLBuffer* (under g_copied_lock).
// Entries are inserted before initial pushToGPU and removed in dealloc BEFORE munmap/_deallocator so
// vk_reader's VKMTL_EV_BUF_DATA memcpy can never UAF a freed buffer.
typedef struct {
	uint64_t id;
	VKMTLBuffer* buf;
} vk_copied_slot;
static vk_copied_slot* g_copied_map;
static size_t g_copied_map_cap;
static size_t g_copied_map_len;
static size_t g_copied_map_tomb;

static inline size_t vk_copied_hash(uint64_t id) {
	return (size_t)((id ^ (id >> 32)) * 0x9e3779b97f4a7c15ULL);
}

static void vk_copied_rehash_locked(size_t new_cap) {
	vk_copied_slot* next = calloc(new_cap, sizeof(*next));
	if (!next) abort();
	size_t mask = new_cap - 1u;
	for (size_t i = 0; i < g_copied_map_cap; i++) {
		uint64_t id = g_copied_map[i].id;
		if (id != 0u && id != UINT64_MAX) {
			size_t idx = vk_copied_hash(id) & mask;
			while (next[idx].id != 0u) idx = (idx + 1u) & mask;
			next[idx] = g_copied_map[i];
		}
	}
	free(g_copied_map);
	g_copied_map = next;
	g_copied_map_cap = new_cap;
	g_copied_map_tomb = 0;
}

static void vk_copied_put_locked(uint64_t id, VKMTLBuffer* buf) {
	if (!id || id == UINT64_MAX) return;
	if (!g_copied_map_cap || (g_copied_map_len + g_copied_map_tomb + 1u) * 10u >= g_copied_map_cap * 6u) {
		size_t target = g_copied_map_cap ? g_copied_map_cap : 64u;
		if (g_copied_map_len * 10u >= target * 5u) target *= 2u;
		vk_copied_rehash_locked(target);
	}
	size_t mask = g_copied_map_cap - 1u;
	size_t idx = vk_copied_hash(id) & mask;
	size_t first_tomb = SIZE_MAX;
	for (;;) {
		uint64_t cur = g_copied_map[idx].id;
		if (cur == 0u) {
			size_t dst = (first_tomb != SIZE_MAX) ? first_tomb : idx;
			if (first_tomb != SIZE_MAX) g_copied_map_tomb--;
			g_copied_map[dst].id = id;
			g_copied_map[dst].buf = buf;
			g_copied_map_len++;
			return;
		}
		if (cur == id) {
			g_copied_map[idx].buf = buf;
			return;
		}
		if (cur == UINT64_MAX && first_tomb == SIZE_MAX) first_tomb = idx;
		idx = (idx + 1u) & mask;
	}
}

static void vk_copied_del_locked(uint64_t id) {
	if (!id || id == UINT64_MAX || !g_copied_map_cap) return;
	size_t mask = g_copied_map_cap - 1u;
	size_t idx = vk_copied_hash(id) & mask;
	for (;;) {
		uint64_t cur = g_copied_map[idx].id;
		if (cur == 0u) return;
		if (cur == id) {
			g_copied_map[idx].id = UINT64_MAX;
			g_copied_map[idx].buf = nil;
			g_copied_map_len--;
			g_copied_map_tomb++;
			return;
		}
		idx = (idx + 1u) & mask;
	}
}

static VKMTLBuffer* vk_copied_find_locked(uint64_t id) {
	if (!id || id == UINT64_MAX || !g_copied_map_cap) return nil;
	size_t mask = g_copied_map_cap - 1u;
	size_t idx = vk_copied_hash(id) & mask;
	for (;;) {
		uint64_t cur = g_copied_map[idx].id;
		if (cur == 0u) return nil;
		if (cur == id) return g_copied_map[idx].buf;
		idx = (idx + 1u) & mask;
	}
}

@implementation VKMTLBuffer
// Sole owner of (p, owned) on entry: if initialization or VKMTL_BUF_NEW fails, -initWithPointer:
// / -dealloc unmaps (p, owned) exactly once; callers MUST NOT call munmap(p, owned) on nil return.
- (instancetype)initWithPointer:(void*)p length:(NSUInteger)len options:(MTLResourceOptions)opts owned:(size_t)owned {
	self = [super init];
	if (!self) {
		if (owned && p) munmap(p, owned);
		return nil;
	}
	_vkid = vk_new_id();
	_contents = p; _length = len; _options = opts; _ownedLen = owned;
	BOOL isPrivate = ((opts >> 4) & 0xf) == MTLStorageModePrivate;
	uint64_t off = 0; uint32_t shared = 0;
	int fd = -1;
	if (!isPrivate && p) {
		fd = x86sim_syscall(SYS_X86SIM_MEMFD_FOR_REGION, (uint64_t)(uintptr_t)p, (uint64_t)(len ? len : 1), &off, &shared);
		if (fd < 0) VKLOG("buffer %llu: no memfd for %p+%lu (errno %d): mtlvk keeps a copy", _vkid, p, (unsigned long)len, errno);
	}
	wbuf b = { 0 };
	wb_u64(&b, _vkid); wb_u64(&b, len); wb_u64(&b, vk_tracked(opts)); wb_u64(&b, off);
	wb_u32(&b, fd >= 0); wb_u32(&b, shared);
	uint32_t rs = 0;
	int32_t* r = vk_call_fd(VKMTL_BUF_NEW, b.p, (uint32_t)b.n, fd, &rs);
	free(b.p);
	if (fd >= 0) close(fd);
	if (!r || rs < 8 || r[0] != 0) {
		VKLOG("buffer %llu (%lu bytes): mtlvk refused", _vkid, (unsigned long)len);
		free(r);
		[self release];
		return nil;
	}
	_copied = !isPrivate && (r[1] != 0 || fd < 0);
	_brokerPlane = rs >= 20 && r[4] == 1;
	if (rs >= 16) memcpy(&_gpuAddress, (char*)r + 8, 8);
	free(r);
	VKTRACE("buffer %llu: %p %lu bytes options %#lx fd-offset %llu shared %u%s%s", _vkid, p, (unsigned long)len, (unsigned long)opts, off, shared,
		isPrivate ? " (private)" : "", _copied ? " (copied)" : "");
	if (isPrivate) {
		// Defensive: if a Private buffer was given initial bytes, upload once without tracking it as copied,
		// and release the temporary host staging mmap immediately since -contents is always NULL.
		if (p && len) [self pushToGPU];
		if (_ownedLen) {
			munmap(_contents, _ownedLen);
			_contents = NULL;
			_ownedLen = 0;
		}
	} else if (_copied) {
		atomic_fetch_add_explicit(&g_copied_count, 1, memory_order_relaxed);
		pthread_mutex_lock(&g_copied_lock);
		vk_copied_put_locked(_vkid, self);
		pthread_mutex_unlock(&g_copied_lock);
		[self pushToGPU];
	}
	return self;
}
- (void)vkMarkAddrExposed {
	if (!atomic_exchange_explicit(&_addrExposed, 1, memory_order_relaxed)) {
		if (_copied) {
			pthread_mutex_lock(&g_copied_lock);
			if (!g_exposedCopied) g_exposedCopied = [[NSHashTable weakObjectsHashTable] retain];
			[g_exposedCopied addObject:self];
			pthread_mutex_unlock(&g_copied_lock);
		}
		if (((_options >> 4) & 0xf) != MTLStorageModePrivate && _vkid) {
			uint64_t id_ = _vkid;
			vk_send(VKMTL_BUF_ADDR_EXPOSED, &id_, 8);
		}
	}
}
- (void)pushToGPU {
	if (!_contents || !_length) return;
	vkmtl_buf_write prefix = { _vkid, 0, _length };
	_Static_assert(sizeof(prefix) == 24, "BUF_WRITE prefix wire size");
	vk_send_parts(VKMTL_BUF_WRITE, 0, &prefix, sizeof(prefix), _contents, _length, -1);
}
- (void)pullFromGPU {
	if (!_contents || !_length) return;
	uint64_t q[3] = { _vkid, 0, _length };
	uint32_t rs = 0;
	char* r = vk_call(VKMTL_BUF_READ, q, sizeof(q), &rs);
	if (r && rs >= 8 + _length && *(int32_t*)r == 0) memcpy(_contents, r + 8, _length);
	free(r);
}
- (void)dealloc {
	if (_copied) {
		atomic_fetch_sub_explicit(&g_copied_count, 1, memory_order_relaxed);
		pthread_mutex_lock(&g_copied_lock);
		vk_copied_del_locked(_vkid);
		if (atomic_load_explicit(&_addrExposed, memory_order_relaxed)) {
			[g_exposedCopied removeObject:self];
		}
		pthread_mutex_unlock(&g_copied_lock);
	}
	if (_vkid) vk_send(VKMTL_OBJ_DEL, &_vkid, 8);
	_vkid = 0;
	if (_ownedLen) munmap(_contents, _ownedLen);
	if (_deallocator) { _deallocator(_contents, _length); [_deallocator release]; }
	[super dealloc];
}
- (void*)contents { return ((_options >> 4) & 0xf) == MTLStorageModePrivate ? NULL : _contents; }
- (NSUInteger)length { return _length; }
- (NSUInteger)allocatedSize { return (_length + 4095) & ~(NSUInteger)4095; }
- (void)didModifyRange:(NSRange)range { if (_copied) [self pushToGPU]; (void)range; }
- (uint64_t)gpuAddress { [self vkMarkAddrExposed]; return _gpuAddress; }
- (id<MTLBuffer>)remoteStorageBuffer { return nil; }
- (void)addDebugMarker:(NSString*)m range:(NSRange)r { (void)m; (void)r; }
- (void)removeAllDebugMarkers {}
- (BOOL)isSparse { return NO; }
@end

// ---------------------------------------------------------------------------------------------------------
// Textures

static NSUInteger vk_bytes_per_pixel(MTLPixelFormat f) {
	switch (f) {
	case MTLPixelFormatA8Unorm: case MTLPixelFormatR8Unorm: case MTLPixelFormatR8Unorm_sRGB: case MTLPixelFormatR8Snorm:
	case MTLPixelFormatR8Uint: case MTLPixelFormatR8Sint: case MTLPixelFormatStencil8: return 1;
	case MTLPixelFormatR16Unorm: case MTLPixelFormatR16Snorm: case MTLPixelFormatR16Uint: case MTLPixelFormatR16Sint:
	case MTLPixelFormatR16Float: case MTLPixelFormatRG8Unorm: case MTLPixelFormatRG8Unorm_sRGB: case MTLPixelFormatRG8Snorm:
	case MTLPixelFormatRG8Uint: case MTLPixelFormatRG8Sint: case MTLPixelFormatB5G6R5Unorm: case MTLPixelFormatA1BGR5Unorm:
	case MTLPixelFormatABGR4Unorm: case MTLPixelFormatBGR5A1Unorm: case MTLPixelFormatDepth16Unorm: return 2;
	case MTLPixelFormatR32Uint: case MTLPixelFormatR32Sint: case MTLPixelFormatR32Float: case MTLPixelFormatRG16Unorm:
	case MTLPixelFormatRG16Snorm: case MTLPixelFormatRG16Uint: case MTLPixelFormatRG16Sint: case MTLPixelFormatRG16Float:
	case MTLPixelFormatRGBA8Unorm: case MTLPixelFormatRGBA8Unorm_sRGB: case MTLPixelFormatRGBA8Snorm: case MTLPixelFormatRGBA8Uint:
	case MTLPixelFormatRGBA8Sint: case MTLPixelFormatBGRA8Unorm: case MTLPixelFormatBGRA8Unorm_sRGB: case MTLPixelFormatRGB10A2Unorm:
	case MTLPixelFormatRGB10A2Uint: case MTLPixelFormatRG11B10Float: case MTLPixelFormatRGB9E5Float: case MTLPixelFormatBGR10A2Unorm:
	case MTLPixelFormatDepth32Float: case (MTLPixelFormat)255 /* Depth24Unorm_Stencil8 */: return 4;
	case MTLPixelFormatRG32Uint: case MTLPixelFormatRG32Sint: case MTLPixelFormatRG32Float: case MTLPixelFormatRGBA16Unorm:
	case MTLPixelFormatRGBA16Snorm: case MTLPixelFormatRGBA16Uint: case MTLPixelFormatRGBA16Sint: case MTLPixelFormatRGBA16Float:
	case MTLPixelFormatDepth32Float_Stencil8: return 8;
	case MTLPixelFormatRGBA32Uint: case MTLPixelFormatRGBA32Sint: case MTLPixelFormatRGBA32Float: return 16;
	default: return 0;
	}
}

// Bytes a region of rows/images covers in the caller's memory.
static size_t vk_region_bytes(MTLPixelFormat f, MTLRegion r, NSUInteger bpr, NSUInteger bpi) {
	NSUInteger bpp = vk_bytes_per_pixel(f);
	NSUInteger rows = r.size.height ? r.size.height : 1, images = r.size.depth ? r.size.depth : 1;
	if (!bpp) return (size_t)bpr * rows * images; // block-compressed etc.: whole rows (over-estimate)
	size_t last_row = (size_t)r.size.width * bpp;
	if (images > 1 && !bpi) bpi = bpr * rows;
	return (images - 1) * (size_t)bpi + (rows - 1) * (size_t)bpr + last_row;
}

// P8: acyclic backing holder for cached IOSurface-backed textures (associated onto IOSurfaceRef via kIOSurfTexKey).
// Holds NO IOSurfaceRef (preventing retain cycles); owns the mtlvk texture _vkid and deletes it before releasing _buffer.
@interface VKMTLTexBacking : NSObject {
@public
	uint64_t _vkid;
	uint64_t _rid;
	VKMTLBuffer* _buffer;
	vkmtl_texdesc _td;
	NSUInteger _offset, _bpr, _plane;
	BOOL _planar, _brokerSynced;
}
@end
@implementation VKMTLTexBacking
- (void)dealloc {
	if (_vkid) {
		vk_send(VKMTL_OBJ_DEL, &_vkid, 8);
		_vkid = 0;
	}
	[_buffer release];
	[super dealloc];
}
@end

@interface VKMTLTexture : VKMTLResource {
@public
	MTLTextureType _type;
	MTLPixelFormat _format;
	NSUInteger _width, _height, _depth, _mips, _array, _samples;
	MTLTextureUsage _usage;
	BOOL _allowOpt;
	MTLTextureSwizzleChannels _swizzle;
	// x86Sim: stage 5: a texture over a buffer's bytes (IOSurface plane or newTextureWithDescriptor:offset:bytesPerRow:)
	VKMTLTexBacking* _texBacking; // P8: non-nil when _vkid is owned by a cached IOSurface VKMTLTexBacking
	id _buffer;              // VKMTLBuffer (retained)
	NSUInteger _bufOffset, _bufBPR;
	IOSurfaceRef _iosurface; // retained
	NSUInteger _plane;
	BOOL _planar;            // YES for multi-plane IOSurfaces (planes > 0)
	IOSurfaceRef _shareToken; // Platforms 2: newSharedTextureWithDescriptor:'s handle identity (retained), see there
	// x86Sim: texture views: the parent (retained) and where the view starts in it
	id _parent;
	NSUInteger _parentLevel, _parentSlice;
	// gpuResourceID: mtlvk's (the runtime's set-1 index and its format word), what a shader reads of a texture
	// written into an argument buffer; the object id is not one
	uint64_t _rid;
	pid_t _responsibleProcess;
}
@end

static uint32_t vk_swizzle_bits(MTLTextureSwizzleChannels s) {
	return (uint32_t)s.red | (uint32_t)s.green << 8 | (uint32_t)s.blue << 16 | (uint32_t)s.alpha << 24;
}

static vkmtl_texdesc vk_make_texdesc(MTLTextureDescriptor* d) {
	return (vkmtl_texdesc){
		(uint32_t)d.textureType, (uint32_t)d.pixelFormat,
		d.width, d.height, d.depth,
		(uint32_t)d.mipmapLevelCount, (uint32_t)d.sampleCount,
		d.arrayLength, vk_tracked(d.resourceOptions), d.usage,
		vk_swizzle_bits(d.swizzle), d.allowGPUOptimizedContents
	};
}

static BOOL vk_texdesc_eq(const vkmtl_texdesc* a, const vkmtl_texdesc* b) {
	return a->textureType == b->textureType && a->pixelFormat == b->pixelFormat
		&& a->width == b->width && a->height == b->height && a->depth == b->depth
		&& a->mipmapLevelCount == b->mipmapLevelCount && a->sampleCount == b->sampleCount
		&& a->arrayLength == b->arrayLength && a->resourceOptions == b->resourceOptions
		&& a->usage == b->usage && a->swizzle == b->swizzle
		&& a->allowGPUOptimizedContents == b->allowGPUOptimizedContents;
}

static _Atomic uint32_t* vk_pending(void);

@implementation VKMTLTexture
// A new texture's fields from its descriptor, and the descriptor as TEX_NEW / TEX_NEW_BUF send it.
- (vkmtl_texdesc)vk_takeDescriptor:(MTLTextureDescriptor*)d assignId:(BOOL)assignId {
	if (assignId) _vkid = vk_new_id();
	_type = d.textureType; _format = d.pixelFormat;
	_width = d.width; _height = d.height; _depth = d.depth; _mips = d.mipmapLevelCount;
	_array = d.arrayLength; _samples = d.sampleCount; _usage = d.usage;
	_options = d.resourceOptions;
	_allowOpt = d.allowGPUOptimizedContents;
	_swizzle = d.swizzle;
	return (vkmtl_texdesc){ (uint32_t)_type, (uint32_t)_format, _width, _height, _depth, (uint32_t)_mips, (uint32_t)_samples, _array,
		vk_tracked(_options), _usage, vk_swizzle_bits(_swizzle), _allowOpt };
}
- (vkmtl_texdesc)vk_takeDescriptor:(MTLTextureDescriptor*)d {
	return [self vk_takeDescriptor:d assignId:YES];
}
- (instancetype)initWithDescriptor:(MTLTextureDescriptor*)d {
	self = [super init];
	vkmtl_texdesc td = [self vk_takeDescriptor:d];
	wbuf b = { 0 };
	wb_u64(&b, _vkid); wb_put(&b, &td, sizeof(td));
	uint32_t rs = 0;
	int32_t* r = vk_call(VKMTL_TEX_NEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	if (!r || rs < 4 || r[0] != 0) {
		VKLOG("texture %llu: mtlvk refused (format %lu %lux%lux%lu type %lu usage %#lx options %#lx)", _vkid,
			(unsigned long)_format, (unsigned long)_width, (unsigned long)_height, (unsigned long)_depth, (unsigned long)_type,
			(unsigned long)_usage, (unsigned long)_options);
		free(r);
		[self release];
		return nil;
	}
	if (rs >= 16) memcpy(&_rid, (char*)r + 8, 8);
	free(r);
	VKTRACE("texture %llu: format %lu %lux%lux%lu mips %lu usage %#lx options %#lx", _vkid, (unsigned long)_format,
		(unsigned long)_width, (unsigned long)_height, (unsigned long)_depth, (unsigned long)_mips, (unsigned long)_usage, (unsigned long)_options);
	return self;
}
- (MTLTextureType)textureType { return _type; }
- (MTLPixelFormat)pixelFormat { return _format; }
- (NSUInteger)width { return _width; }
- (NSUInteger)height { return _height; }
- (NSUInteger)depth { return _depth; }
- (NSUInteger)mipmapLevelCount { return _mips; }
- (NSUInteger)arrayLength { return _array; }
- (NSUInteger)sampleCount { return _samples; }
- (MTLTextureUsage)usage { return _usage; }
- (BOOL)isFramebufferOnly { return NO; }
- (BOOL)allowGPUOptimizedContents { return _allowOpt; }
- (MTLTextureSwizzleChannels)swizzle { return _swizzle; }
- (BOOL)isShareable { return _iosurface != NULL || _shareToken != NULL; }  // Platforms 2
- (NSUInteger)protectionOptions { return 0; }
- (pid_t)responsibleProcess { return _responsibleProcess; }
- (void)setResponsibleProcess:(pid_t)p { _responsibleProcess = p; }
- (BOOL)isSparse { return NO; }
- (IOSurfaceRef)iosurface { return _iosurface ?: _shareToken; }  // Platforms 2: MTLSimDriver rebuilds a shared texture from it
// Platforms 2: a shared texture's handle is its IOSurface (Metal's MTLSharedTextureHandle sends the surface's port)
- (MTLSharedTextureHandle*)newSharedTextureHandle {
	IOSurfaceRef s = _shareToken ?: _iosurface;
	if (!s) return nil;
	// Metal's -initWithIOSurface:label: checks the surface's kMetalRegistryID against its own device lookup, which here
	// answers nil; its _priv ({surface, device, label}) is filled in directly (its encodeWithCoder: sends the surface's
	// port; the receiving process's Metal reads kMetalRegistryID, set in newSharedTextureWithDescriptor:)
	Class hc = objc_getClass("MTLSharedTextureHandle");
	Ivar iv = class_getInstanceVariable(hc, "_priv");
	if (!hc || !iv) return nil;
	id h = class_createInstance(hc, 0);
	struct { IOSurfaceRef surface; id device; id label; }* pv = calloc(1, 3 * sizeof(void*));
	pv->surface = (IOSurfaceRef)CFRetain(s);
	pv->device = [g_device retain];
	pv->label = [_label copy];
	*(void**)((char*)h + ivar_getOffset(iv)) = pv;
	return (MTLSharedTextureHandle*)h;
}
- (NSUInteger)iosurfacePlane { return _plane; }
- (id<MTLTexture>)parentTexture { return _parent; }
- (id<MTLTexture>)rootResource { return _parent ? [_parent rootResource] ?: _parent : nil; }
- (NSUInteger)parentRelativeLevel { return _parentLevel; }
- (NSUInteger)parentRelativeSlice { return _parentSlice; }
// x86Sim: texture views (MercuryPoster's wallpaper uses newTextureViewWithPixelFormat:textureType:levels:slices:)
- (id<MTLTexture>)vk_viewWithFormat:(MTLPixelFormat)pf type:(MTLTextureType)tt levels:(NSRange)levels slices:(NSRange)slices
	swizzle:(const MTLTextureSwizzleChannels*)swz {
	VKMTLTexture* v = [[VKMTLTexture alloc] init];
	v->_vkid = vk_new_id();
	v->_type = tt; v->_format = pf;
	v->_width = MAX(_width >> levels.location, 1); v->_height = MAX(_height >> levels.location, 1);
	v->_depth = tt == MTLTextureType3D ? MAX(_depth >> levels.location, 1) : 1;
	v->_mips = levels.length;
	v->_samples = _samples; v->_usage = _usage; v->_options = _options; v->_allowOpt = _allowOpt;
	v->_array = (tt == MTLTextureTypeCube || tt == MTLTextureTypeCubeArray) ? MAX(slices.length / 6, 1) :
		(tt == MTLTextureType2DArray || tt == MTLTextureType1DArray || tt == MTLTextureType2DMultisampleArray) ? slices.length : 1;
	v->_swizzle = swz ? *swz : _swizzle;
	v->_parent = [self retain]; v->_parentLevel = levels.location; v->_parentSlice = slices.location;
	v->_buffer = [_buffer retain]; v->_bufOffset = _bufOffset; v->_bufBPR = _bufBPR;
	if (_iosurface) { v->_iosurface = (IOSurfaceRef)CFRetain(_iosurface); v->_plane = _plane; }
	wbuf b = { 0 };
	wb_u64(&b, v->_vkid); wb_u64(&b, _vkid); wb_u32(&b, (uint32_t)pf); wb_u32(&b, (uint32_t)tt);
	wb_u64(&b, levels.location); wb_u64(&b, levels.length); wb_u64(&b, slices.location); wb_u64(&b, slices.length);
	wb_u32(&b, swz != NULL);
	wb_u32(&b, swz ? vk_swizzle_bits(*swz) : 0);
	uint32_t rs = 0;
	int32_t* r = vk_call(VKMTL_TEX_VIEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	if (!r || rs < 4 || r[0] != 0) {
		VKLOG("texture view of %llu: mtlvk refused (format %lu type %lu levels %lu+%lu slices %lu+%lu)", _vkid, (unsigned long)pf,
			(unsigned long)tt, (unsigned long)levels.location, (unsigned long)levels.length, (unsigned long)slices.location,
			(unsigned long)slices.length);
		free(r);
		[v release];
		return nil;
	}
	if (rs >= 16) memcpy(&v->_rid, (char*)r + 8, 8);
	free(r);
	VKTRACE("texture %llu: view of %llu format %lu", v->_vkid, _vkid, (unsigned long)pf);
	return (id<MTLTexture>)v;
}
- (id<MTLTexture>)newTextureViewWithPixelFormat:(MTLPixelFormat)pf {
	NSUInteger slices = (_type == MTLTextureTypeCube || _type == MTLTextureTypeCubeArray) ? _array * 6 : _array;
	return [self vk_viewWithFormat:pf type:_type levels:NSMakeRange(0, _mips) slices:NSMakeRange(0, MAX(slices, 1)) swizzle:NULL];
}
- (id<MTLTexture>)newTextureViewWithPixelFormat:(MTLPixelFormat)pf textureType:(MTLTextureType)tt levels:(NSRange)levels slices:(NSRange)slices {
	return [self vk_viewWithFormat:pf type:tt levels:levels slices:slices swizzle:NULL];
}
- (id<MTLTexture>)newTextureViewWithPixelFormat:(MTLPixelFormat)pf textureType:(MTLTextureType)tt levels:(NSRange)levels slices:(NSRange)slices
	swizzle:(MTLTextureSwizzleChannels)swizzle {
	return [self vk_viewWithFormat:pf type:tt levels:levels slices:slices swizzle:&swizzle];
}
- (id<MTLBuffer>)buffer { return _iosurface ? nil : (id<MTLBuffer>)_buffer; }
- (NSUInteger)bufferOffset { return _iosurface ? 0 : _bufOffset; }
- (NSUInteger)bufferBytesPerRow { return _iosurface ? 0 : _bufBPR; }
- (void)dealloc {
	if (_texBacking) {
		_vkid = 0;  // owned by _texBacking; suppress duplicate VKMTL_OBJ_DEL
		[_texBacking release];
		_texBacking = nil;
	} else if (_vkid) {
		vk_send(VKMTL_OBJ_DEL, &_vkid, 8);  // before the buffer it lives in
		_vkid = 0;
	}
	[_buffer release];
	[_parent release];
	if (_iosurface) CFRelease(_iosurface);
	if (_shareToken) CFRelease(_shareToken);
	[super dealloc];
}
- (instancetype)initWithDescriptor:(MTLTextureDescriptor*)d backing:(VKMTLTexBacking*)backing iosurface:(IOSurfaceRef)surface {
	self = [super init];
	[self vk_takeDescriptor:d assignId:NO];
	_vkid = backing->_vkid;
	_rid = backing->_rid;
	_texBacking = [backing retain];
	_buffer = [backing->_buffer retain];
	_bufOffset = backing->_offset;
	_bufBPR = backing->_bpr;
	_plane = backing->_plane;
	_planar = backing->_planar;
	if (surface) _iosurface = (IOSurfaceRef)CFRetain(surface);
	return self;
}
// x86Sim: a texture over `buffer`'s bytes from `offset` (rows `bpr` apart); an IOSurface's plane when `surface` is set.
- (instancetype)initWithDescriptor:(MTLTextureDescriptor*)d buffer:(id)buffer offset:(NSUInteger)offset bytesPerRow:(NSUInteger)bpr
	iosurface:(IOSurfaceRef)surface plane:(NSUInteger)plane planar:(BOOL)planar {
	self = [super init];
	vkmtl_texdesc td = [self vk_takeDescriptor:d];
	_buffer = [buffer retain]; _bufOffset = offset; _bufBPR = bpr; _plane = plane; _planar = planar;
	if (surface) _iosurface = (IOSurfaceRef)CFRetain(surface);
	wbuf b = { 0 };
	wb_u64(&b, _vkid); wb_u64(&b, ((VKMTLObject*)buffer)->_vkid); wb_put(&b, &td, sizeof(td));
	wb_u64(&b, offset); wb_u64(&b, bpr); wb_u32(&b, surface != NULL); wb_u32(&b, planar);
	if (surface && ((VKMTLBuffer*)buffer)->_brokerPlane && vk_pending()) wb_u32(&b, 1);
	uint32_t rs = 0;
	int32_t* r = vk_call(VKMTL_TEX_NEW_BUF, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	if (!r || rs < 4 || r[0] != 0) {
		VKLOG("texture %llu over buffer %llu: mtlvk refused (format %lu %lux%lu usage %#lx%s)", _vkid, ((VKMTLObject*)buffer)->_vkid,
			(unsigned long)_format, (unsigned long)_width, (unsigned long)_height, (unsigned long)_usage, surface ? ", IOSurface" : "");
		free(r);
		[self release];
		return nil;
	}
	if (rs >= 16) memcpy(&_rid, (char*)r + 8, 8);
	free(r);
	VKTRACE("texture %llu: format %lu %lux%lu over buffer %llu +%lu row %lu%s", _vkid, (unsigned long)_format, (unsigned long)_width,
		(unsigned long)_height, ((VKMTLObject*)buffer)->_vkid, (unsigned long)offset, (unsigned long)bpr, surface ? " (IOSurface)" : "");
	return self;
}
- (NSUInteger)firstMipmapInTail { return _mips; }
- (NSUInteger)tailSizeInBytes { return 0; }
- (MTLTextureCompressionType)compressionType { return MTLTextureCompressionTypeLossless; }
// x86Sim: iOS 27 MTLSimTexture compressionMetadata (lossy/compressed layouts); none of ours are compressed.
- (id)compressionMetadata { return nil; }
- (MTLResourceID)gpuResourceID {
	if (_buffer && [_buffer isKindOfClass:[VKMTLBuffer class]]) [(VKMTLBuffer*)_buffer vkMarkAddrExposed];
	MTLResourceID r; r._impl = _rid; return r;
}
- (NSUInteger)allocatedSize {
	NSUInteger bpp = vk_bytes_per_pixel(_format) ?: 4;
	return _width * _height * _depth * _array * bpp * _samples * (_mips > 1 ? 2 : 1);
}
- (void)replaceRegion:(MTLRegion)region mipmapLevel:(NSUInteger)level slice:(NSUInteger)slice withBytes:(const void*)bytes
	bytesPerRow:(NSUInteger)bpr bytesPerImage:(NSUInteger)bpi {
	size_t n = vk_region_bytes(_format, region, bpr, bpi);
	vkmtl_region r = { region.origin.x, region.origin.y, region.origin.z, region.size.width, region.size.height, region.size.depth };
	vkmtl_tex_replace prefix = { _vkid, r, (uint32_t)level, (uint32_t)slice, bpr, bpi, n };
	_Static_assert(sizeof(prefix) == 88, "TEX_REPLACE prefix wire size");
	vk_send_parts(VKMTL_TEX_REPLACE, 0, &prefix, sizeof(prefix), bytes, n, -1);
}
- (void)replaceRegion:(MTLRegion)region mipmapLevel:(NSUInteger)level withBytes:(const void*)bytes bytesPerRow:(NSUInteger)bpr {
	[self replaceRegion:region mipmapLevel:level slice:0 withBytes:bytes bytesPerRow:bpr bytesPerImage:0];
}
- (void)getBytes:(void*)bytes bytesPerRow:(NSUInteger)bpr bytesPerImage:(NSUInteger)bpi fromRegion:(MTLRegion)region
	mipmapLevel:(NSUInteger)level slice:(NSUInteger)slice {
	size_t n = vk_region_bytes(_format, region, bpr, bpi);
	vkmtl_region r = { region.origin.x, region.origin.y, region.origin.z, region.size.width, region.size.height, region.size.depth };
	wbuf b = { 0 };
	wb_u64(&b, _vkid); wb_put(&b, &r, sizeof(r)); wb_u32(&b, (uint32_t)level); wb_u32(&b, (uint32_t)slice);
	wb_u64(&b, bpr); wb_u64(&b, bpi); wb_u64(&b, n);
	uint32_t rs = 0;
	char* rep = vk_call(VKMTL_TEX_GETBYTES, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	if (rep && rs >= 16 && *(int32_t*)rep == 0) {
		uint64_t got; memcpy(&got, rep + 8, 8);
		size_t avail = (size_t)(rs - 16);
		size_t copy = got < n ? (size_t)got : n;
		if (copy > avail) copy = avail;
		if (copy > 0) memcpy(bytes, rep + 16, copy);
	} else {
		VKLOG("texture %llu: getBytes failed", _vkid);
	}
	free(rep);
}
- (void)getBytes:(void*)bytes bytesPerRow:(NSUInteger)bpr fromRegion:(MTLRegion)region mipmapLevel:(NSUInteger)level {
	[self getBytes:bytes bytesPerRow:bpr bytesPerImage:0 fromRegion:region mipmapLevel:level slice:0];
}
@end

// ---------------------------------------------------------------------------------------------------------
// Events and fences

@interface VKMTLSharedEvent : VKMTLObject {
@public
	NSMutableArray* _listeners; // [value, block, listener]
	mach_port_t _port;          // Platforms 2: what newSharedEventHandle hands out (see vk_event_for_port)
	_Atomic uint64_t _lastSignaled; // monotonic lower-bound cache to avoid redundant VKMTL_EVENT_GET RPCs
}
- (void)checkListeners;
@end

static NSHashTable* g_events; // weak VKMTLSharedEvent with listeners
static pthread_mutex_t g_events_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t g_event_wait_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_event_wait_cond = PTHREAD_COND_INITIALIZER;
static _Atomic uint64_t g_event_epoch;

static void vk_event_notify_waiters(void) {
	pthread_mutex_lock(&g_event_wait_lock);
	atomic_fetch_add_explicit(&g_event_epoch, 1, memory_order_release);
	pthread_cond_broadcast(&g_event_wait_cond);
	pthread_mutex_unlock(&g_event_wait_lock);
}

static uint64_t vk_mono_ns(void) {
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

// Platforms 2 (visionOS): events and textures shared between processes (the compositor, wakeboardd, and its clients:
// backboardd's RealityKit renderer asked for both and its compositor layer failed, -1000, so nothing was presented).
// Every client's Metal goes through this process (MTLSimDriver -> metalhostd), so a handle only has to mean something
// here: an event's handle carries a port this process holds the receive right of (a port keeps its name in a task, so
// the handle that comes back through another process names the same event); a texture's carries its IOSurface.
static NSMapTable* g_event_ports;   // port name -> weak VKMTLSharedEvent
static NSMapTable* g_shared_tex;   // IOSurface ID of a shared texture's handle token -> weak VKMTLTexture
static pthread_mutex_t g_shared_lock = PTHREAD_MUTEX_INITIALIZER;
static mach_port_t g_event_pset = MACH_PORT_NULL;
static BOOL g_event_loop_started = NO;
struct vk_event_handle_priv { uint32_t port; id label; uint64_t trace; };   // MTLSharedEventHandle's _priv
static _Atomic uint32_t g_active_listeners;

// Background Mach receiver for cross-process IOSurfaceSignalEvent (iosurfaced Method 19 -> VKMTLSharedEvent).
// Lazily started on first -newSharedEventHandle (darwinkit#98).
static void* vk_event_port_loop(void* arg) {
	(void)arg;
	pthread_setname_np("vkmtl.eventport");
	for (;;) {
		vkmtl_mach_signal_rcv rcv;
		memset(&rcv, 0, sizeof(rcv));
		mach_msg_return_t kr = x86_mach_msg(&rcv.req.hdr, MACH_RCV_MSG | MACH_RCV_LARGE,
			0, (mach_msg_size_t)sizeof(rcv), g_event_pset, MACH_MSG_TIMEOUT_NONE, MACH_PORT_NULL);
		if (kr == MACH_RCV_TOO_LARGE) {
			size_t need = (size_t)rcv.req.hdr.msgh_size + sizeof(mach_msg_trailer_t) + 64u;
			mach_msg_header_t* big = malloc(need);
			if (big) {
				if (x86_mach_msg(big, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, (mach_msg_size_t)need,
					g_event_pset, 0, MACH_PORT_NULL) == MACH_MSG_SUCCESS) {
					x86_mach_msg_destroy(big);
				}
				free(big);
			}
			continue;
		}
		if (kr != MACH_MSG_SUCCESS) {
			usleep(10000);
			continue;
		}
		if (rcv.req.hdr.msgh_id == VKMTL_MACH_SIGNAL_EVENT_ID &&
		    rcv.req.hdr.msgh_size >= sizeof(vkmtl_mach_signal_req) &&
		    rcv.req.body.magic == VKMTL_MACH_SIGNAL_MAGIC) {
			uint32_t status = KERN_INVALID_NAME;
			// Wrap NSMapTable lookup (objc_loadWeak autoreleases) + signaling in an outer autoreleasepool
			// so this raw pthread never leaks VKMTLSharedEvent instances under -fno-objc-arc.
			@autoreleasepool {
				mach_port_t lport = rcv.req.hdr.msgh_local_port;
				uint64_t value = rcv.req.body.value;
				pthread_mutex_lock(&g_shared_lock);
				VKMTLSharedEvent* ev = [[g_event_ports objectForKey:(id)(uintptr_t)lport] retain];
				pthread_mutex_unlock(&g_shared_lock);
				if (ev) {
					[ev setSignaledValue:value];
					// Wait for mtlvk to process VKMTL_EVENT_SET before replying so callers of synchronous
					// IOSurfaceSignalEvent observe strict happens-before across connections.
					free(vk_call(VKMTL_SYNC, NULL, 0, NULL));
					[ev release];
					status = KERN_SUCCESS;
				}
			}
			if (MACH_PORT_VALID(rcv.req.hdr.msgh_remote_port)) {
				vkmtl_mach_signal_rep rep;
				memset(&rep, 0, sizeof(rep));
				rep.hdr.msgh_bits = MACH_MSGH_BITS(MACH_MSGH_BITS_REMOTE(rcv.req.hdr.msgh_bits), 0);
				rep.hdr.msgh_size = (mach_msg_size_t)sizeof(rep);
				rep.hdr.msgh_remote_port = rcv.req.hdr.msgh_remote_port;
				rep.hdr.msgh_local_port = MACH_PORT_NULL;
				rep.hdr.msgh_id = VKMTL_MACH_SIGNAL_EVENT_REPLY;
				rep.magic = VKMTL_MACH_SIGNAL_MAGIC;
				rep.status = status;
				if (x86_mach_msg(&rep.hdr, MACH_SEND_MSG | MACH_SEND_TIMEOUT,
					(mach_msg_size_t)sizeof(rep), 0, MACH_PORT_NULL, VKMTL_MACH_SEND_TIMEOUT_MS, MACH_PORT_NULL) != MACH_MSG_SUCCESS) {
					x86_mach_msg_destroy(&rep.hdr);
				}
			}
		} else {
			x86_mach_msg_destroy(&rcv.req.hdr);
		}
	}
	return NULL;
}

@implementation VKMTLSharedEvent
- (instancetype)initShared:(BOOL)shared {
	self = [super init];
	_vkid = vk_new_id();
	uint64_t p[2] = { _vkid, shared };
	vk_send(VKMTL_EVENT_NEW, p, sizeof(p));
	return self;
}
- (void)dealloc {
	pthread_mutex_lock(&g_events_lock);
	[g_events removeObject:self];
	pthread_mutex_unlock(&g_events_lock);
	if (_port) {
		pthread_mutex_lock(&g_shared_lock);
		[g_event_ports removeObjectForKey:(id)(uintptr_t)_port];
		if (MACH_PORT_VALID(g_event_pset)) {
			mach_port_move_member(mach_task_self(), _port, MACH_PORT_NULL);
		}
		pthread_mutex_unlock(&g_shared_lock);
		// Release both the send right created by mach_port_insert_right and the receive right.
		mach_port_deallocate(mach_task_self(), _port);
		mach_port_mod_refs(mach_task_self(), _port, MACH_PORT_RIGHT_RECEIVE, -1);
	}
	if (_listeners.count) atomic_fetch_sub_explicit(&g_active_listeners, (uint32_t)_listeners.count, memory_order_release);
	vk_send(VKMTL_OBJ_DEL, &_vkid, 8);
	[_listeners release];
	[super dealloc];
}
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (MTLSharedEventHandle*)newSharedEventHandle {
	pthread_mutex_lock(&g_shared_lock);
	if (!_port) {
		mach_port_t p = MACH_PORT_NULL;
		if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &p) == KERN_SUCCESS) {
			if (mach_port_insert_right(mach_task_self(), p, p, MACH_MSG_TYPE_MAKE_SEND) == KERN_SUCCESS) {
				if (!MACH_PORT_VALID(g_event_pset)) {
					mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_PORT_SET, &g_event_pset);
				}
				if (MACH_PORT_VALID(g_event_pset)) {
					mach_port_move_member(mach_task_self(), p, g_event_pset);
					if (!g_event_loop_started) {
						pthread_t th;
						pthread_attr_t attr;
						pthread_attr_init(&attr);
						pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
						if (pthread_create(&th, &attr, vk_event_port_loop, NULL) == 0) {
							g_event_loop_started = YES;
						}
						pthread_attr_destroy(&attr);
					}
				}
				_port = p;
				if (!g_event_ports) g_event_ports = [[NSMapTable mapTableWithKeyOptions:NSPointerFunctionsOpaqueMemory | NSPointerFunctionsOpaquePersonality
					valueOptions:NSPointerFunctionsWeakMemory] retain];
				[g_event_ports setObject:self forKey:(id)(uintptr_t)p];
			} else {
				mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1);
			}
		}
	}
	pthread_mutex_unlock(&g_shared_lock);
	if (!_port) return nil;
	// Metal's own handle class (its encodeWithCoder: sends the port), its _priv filled in as Metal would
	Class hc = objc_getClass("MTLSharedEventHandle");
	Ivar iv = class_getInstanceVariable(hc, "_priv");
	if (!hc || !iv) return nil;
	id h = class_createInstance(hc, 0);
	struct vk_event_handle_priv* pv = calloc(1, sizeof(*pv));
	pv->port = _port;
	pv->label = [_label copy];
	mach_port_mod_refs(mach_task_self(), _port, MACH_PORT_RIGHT_SEND, 1);   // the handle's own send right
	*(void**)((char*)h + ivar_getOffset(iv)) = pv;
	VKLOG("event %llu: shared handle with port %#x", _vkid, _port);
	return (MTLSharedEventHandle*)h;
}
- (void)vkRecordSignaled:(uint64_t)v {
	uint64_t cur = atomic_load_explicit(&_lastSignaled, memory_order_relaxed);
	while (v > cur && !atomic_compare_exchange_weak_explicit(&_lastSignaled, &cur, v,
		memory_order_release, memory_order_relaxed)) {
	}
}
- (uint64_t)signaledValue {
	uint32_t rs = 0;
	uint64_t* r = vk_call(VKMTL_EVENT_GET, &_vkid, 8, &rs);
	uint64_t v = (r && rs >= 8) ? *r : 0;
	free(r);
	[self vkRecordSignaled:v];
	return v;
}
- (void)setSignaledValue:(uint64_t)v {
	uint64_t p[2] = { _vkid, v };
	vk_send(VKMTL_EVENT_SET, p, sizeof(p));
	// Store unconditionally so lowering an event value never leaves a stale higher cache entry.
	atomic_store_explicit(&_lastSignaled, v, memory_order_release);
	vk_event_notify_waiters();
	[self checkListeners];
}
- (BOOL)waitUntilSignaledValue:(uint64_t)v timeoutMS:(uint64_t)ms {
	if (atomic_load_explicit(&_lastSignaled, memory_order_acquire) >= v) return YES;
	if (g_sock < 0) return NO;
	if (self.signaledValue >= v) return YES;
	if (ms == 0) return NO;

	uint64_t now = vk_mono_ns();
	uint64_t span_ns = (ms > UINT64_MAX / 1000000ull) ? (UINT64_MAX - now) : (ms * 1000000ull);
	uint64_t deadline = (span_ns > UINT64_MAX - now) ? UINT64_MAX : (now + span_ns);
	uint64_t backoff_ms = 2;

	// Event-driven condvar wait woken immediately by GPU CB completions (vk_check_all_listeners),
	// local setSignaledValue:, or connection loss, with bounded exponential backoff (2..50 ms)
	// for cross-process remote signals — eliminating the 1 ms VKMTL_EVENT_GET RPC spin.
	for (;;) {
		now = vk_mono_ns();
		if (now >= deadline || g_sock < 0) break;
		uint64_t rem_ns = deadline - now;
		uint64_t slice_ns = backoff_ms * 1000000ull;
		if (slice_ns > rem_ns) slice_ns = rem_ns;

		uint64_t seen = atomic_load_explicit(&g_event_epoch, memory_order_acquire);
		struct timespec rt;
		clock_gettime(CLOCK_REALTIME, &rt);
		uint64_t wake_ns = (uint64_t)rt.tv_nsec + slice_ns;
		rt.tv_sec += (time_t)(wake_ns / 1000000000ull);
		rt.tv_nsec = (long)(wake_ns % 1000000000ull);

		pthread_mutex_lock(&g_event_wait_lock);
		while (atomic_load_explicit(&g_event_epoch, memory_order_acquire) == seen && g_sock >= 0) {
			if (pthread_cond_timedwait(&g_event_wait_cond, &g_event_wait_lock, &rt) == ETIMEDOUT) break;
		}
		pthread_mutex_unlock(&g_event_wait_lock);

		if (atomic_load_explicit(&_lastSignaled, memory_order_acquire) >= v) return YES;
		if (g_sock < 0) return NO;
		if (self.signaledValue >= v) return YES;

		if (atomic_load_explicit(&g_event_epoch, memory_order_acquire) != seen) {
			backoff_ms = 2;
		} else if (backoff_ms < 50) {
			backoff_ms = backoff_ms * 2;
			if (backoff_ms > 50) backoff_ms = 50;
		}
	}
	if (atomic_load_explicit(&_lastSignaled, memory_order_acquire) >= v) return YES;
	return g_sock >= 0 && self.signaledValue >= v;
}
- (void)notifyListener:(MTLSharedEventListener*)listener atValue:(uint64_t)value block:(MTLSharedEventNotificationBlock)block {
	@synchronized (self) {
		if (!_listeners) _listeners = [[NSMutableArray alloc] init];
		[_listeners addObject:@[ @(value), [[block copy] autorelease], listener ?: (id)[NSNull null] ]];
		atomic_fetch_add_explicit(&g_active_listeners, 1, memory_order_release);
	}
	pthread_mutex_lock(&g_events_lock);
	if (!g_events) g_events = [[NSHashTable weakObjectsHashTable] retain];
	[g_events addObject:self];
	pthread_mutex_unlock(&g_events_lock);
	[self checkListeners];
}
- (void)checkListeners {
	NSArray* fire = nil;
	@synchronized (self) {
		if (!_listeners.count) return;
		uint64_t v = self.signaledValue;
		NSIndexSet* idx = [_listeners indexesOfObjectsPassingTest:^BOOL(NSArray* l, NSUInteger i, BOOL* stop) {
			(void)i; (void)stop; return [l[0] unsignedLongLongValue] <= v; }];
		if (idx.count) {
			fire = [[_listeners objectsAtIndexes:idx] retain];
			[_listeners removeObjectsAtIndexes:idx];
			atomic_fetch_sub_explicit(&g_active_listeners, (uint32_t)idx.count, memory_order_release);
		}
	}
	for (NSArray* l in fire) {
		MTLSharedEventNotificationBlock b = l[1];
		id listener = l[2];
		dispatch_queue_t q = [listener isKindOfClass:[MTLSharedEventListener class]] ? [(MTLSharedEventListener*)listener dispatchQueue] : nil;
		uint64_t v = [l[0] unsignedLongLongValue];
		[self retain];
		dispatch_async(q ?: dispatch_get_global_queue(0, 0), ^{ b((id<MTLSharedEvent>)self, v); [self release]; });
	}
	[fire release];
}
@end

static void vk_check_all_listeners(void) {
	vk_event_notify_waiters();
	if (atomic_load_explicit(&g_active_listeners, memory_order_acquire) == 0) return;
	pthread_mutex_lock(&g_events_lock);
	NSArray* all = [g_events allObjects];
	pthread_mutex_unlock(&g_events_lock);
	for (VKMTLSharedEvent* e in all) [e checkListeners];
}

@interface VKMTLFence : VKMTLObject
@end
@implementation VKMTLFence
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
@end

@implementation VKMTLBuffer (VKTextures)
- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor*)d offset:(NSUInteger)o bytesPerRow:(NSUInteger)bpr {
	return (id<MTLTexture>)[[VKMTLTexture alloc] initWithDescriptor:d buffer:self offset:o bytesPerRow:bpr iosurface:NULL plane:0 planar:NO];
}
@end

// ---------------------------------------------------------------------------------------------------------
// Command queues, buffers, encoders

@class VKMTLCommandBuffer, VKMTLRenderCommandEncoder;
@interface VKMTLCommandQueue : VKMTLObject {
@public
	NSUInteger _max;
	// x86Sim: command buffers run in the order they were enqueued (Metal: -enqueue reserves the place, -commit may come
	// later and from another thread). Enqueued, not yet sent to mtlvk, oldest first; not retained (see -dealloc).
	pthread_mutex_t _olock;
	VKMTLCommandBuffer* _ohead;
	VKMTLCommandBuffer* _otail;
	BOOL _flushing;             // serializes vkFlush FIFO drain without holding _olock during vkFireScheduled/vkSend
	// x86Sim: bounded free list of VKMTLCommandBuffer _cmds allocations, guarded by its own leaf lock so -vkFlush
	// never deadlocks with -dealloc or blocks CB creation.
	pthread_mutex_t _plock;
	wb_pool _cmdPool;
	// Dedicated leaf lock for _completionQueue / _submissionQueue so vk_cb_done (on vk_reader)
	// never acquires _olock.
	pthread_mutex_t _cqlock;
	dispatch_queue_t _submissionQueue;
	dispatch_queue_t _completionQueue;
	NSUInteger _gpuPriority;
}
- (void)vkEnqueue:(VKMTLCommandBuffer*)cb;
- (BOOL)vkCommitEnqueue:(VKMTLCommandBuffer*)cb;
- (void)vkRemove:(VKMTLCommandBuffer*)cb;
- (void)vkUnlink:(VKMTLCommandBuffer*)cb;
- (void)vkFlush;
- (void)vkHolWatchdogTick;
- (wbuf)vkTakeCmds;
- (void)vkPutCmds:(wbuf*)b;
@end

typedef NS_ENUM(int, VKCBState) { VKCBRecording, VKCBCommitted, VKCBDone };

@interface VKMTLCommandBuffer : VKMTLObject {
@public
	VKMTLCommandQueue* _queue;
	wbuf _cmds;
	uint32_t _count;
	NSMutableArray* _scheduled;
	NSMutableArray* _completed;
	MTLCommandBufferStatus _status;
	NSError* _error;
	double _start, _end;
	BOOL _retained;
	pthread_mutex_t _lock;
	pthread_cond_t _cond;
	NSMutableArray* _keep;     // resources used (retained until completion, like retainedReferences)
	wb_recent _kept;           // x86Sim: the last few objects put in _keep (one bound again adds nothing: see -keep:)
	uint32_t _surfsInline[8];
	uint32_t* _surfs; uint32_t _nsurfs, _surfsCap;  // IOSurfaces under textures in _keep: their implicit-sync counts (see vk_pending)
	_Atomic int _surfsReleased;
	VKMTLCommandBuffer* _onext;           // the queue's enqueue order (VKMTLCommandQueue _ohead), under its _olock
	_Atomic BOOL _enqueued;               // in that order (atomic so -dealloc reads safely on ARM64)
	BOOL _ready;                          // committed, waiting for the ones enqueued before it (under _olock)
	BOOL _committed;                      // double-commit guard (under _lock)
	BOOL _inSend;                         // vkFlush is actively running vkFireScheduled/vkSend (under _lock)
	BOOL _aborted;                        // mtlvk connection lost before completion (under _lock)
	uint64_t _enqueuedAtNs;               // monotonic timestamp when enqueued (under _olock, for HOL watchdog)
	// x86Sim: the render encoder recording straight into _cmds (unretained: it retains this command buffer; nil: none)
	// and where its C_RENDER_PASS is (see -vkOpenPass:pass:)
	VKMTLRenderCommandEncoder* _openPass;
	wb_pass _openAt;
	// x86Sim: _copied buffers in WriteSet(CB) U exposed_copied to pull on completion (nil when none).
	NSMutableArray* _pullCopied;
	// x86Sim: buffer IDs proactively populated by mtlvk via VKMTL_EV_BUF_DATA ahead of EV_CB_DONE.
	uint64_t _pushedInline[8];
	uint64_t* _pushedBufs;
	uint32_t _npushed, _pushedCap;
	// x86Sim (direct mode): drawables registered via presentDrawable: (presented right after vkSend).
	NSMutableArray* _drawables;
	NSUInteger _protectionOptions;
	BOOL _hasWait;
	BOOL _hasSignal;
}
- (void)vkFireScheduled;
- (BOOL)vkSend;
- (void)vkCountSurfaces;
- (void)vkReleaseSurfaces;
- (void)addCommand:(uint32_t)kind data:(const void*)d size:(uint32_t)n;
- (void)addCommand:(uint32_t)kind prefix:(const void*)p size:(uint32_t)pn body:(const void*)d length:(size_t)n;
- (void)appendCommands:(const void*)d size:(size_t)n count:(uint32_t)count;
- (void)keep:(id)o;
- (BOOL)vkOpenPass:(VKMTLRenderCommandEncoder*)e pass:(const vkmtl_pass*)p;
- (void)vkClosePass:(VKMTLRenderCommandEncoder*)e pass:(const vkmtl_pass*)p;
- (void)vkDetachPass;
- (void)vkDropPass:(VKMTLRenderCommandEncoder*)e;
@end

static NSMutableDictionary* g_inflight; // @(cb id) -> VKMTLCommandBuffer
static pthread_mutex_t g_inflight_lock = PTHREAD_MUTEX_INITIALIZER;
static dispatch_queue_t g_internal_completion_queue;
static dispatch_queue_t g_completion_queue;

@interface VKMTLEncoder : VKMTLObject {
@public
	VKMTLCommandBuffer* _cb;
}
@end
@implementation VKMTLEncoder
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (void)insertDebugSignpost:(NSString*)s { (void)s; }
- (void)pushDebugGroup:(NSString*)s { (void)s; }
- (void)popDebugGroup {}
- (void)updateFence:(id<MTLFence>)f { (void)f; }
- (void)waitForFence:(id<MTLFence>)f { (void)f; }
- (void)updateFence:(id<MTLFence>)f afterStages:(MTLRenderStages)s { (void)f; (void)s; }
- (void)waitForFence:(id<MTLFence>)f beforeStages:(MTLRenderStages)s { (void)f; (void)s; }
- (void)barrierAfterQueueStages:(NSUInteger)a beforeStages:(NSUInteger)b { (void)a; (void)b; }
- (void)dealloc { [_cb release]; [super dealloc]; }
@end

@interface VKMTLBlitCommandEncoder : VKMTLEncoder
@end

@implementation VKMTLBlitCommandEncoder
static uint64_t vid(id o) { return o ? ((VKMTLObject*)o)->_vkid : 0; }
- (void)endEncoding {}
- (void)copyFromBuffer:(id<MTLBuffer>)src sourceOffset:(NSUInteger)so toBuffer:(id<MTLBuffer>)dst destinationOffset:(NSUInteger)dof size:(NSUInteger)n {
	uint64_t c[5] = { vid(src), so, vid(dst), dof, n };
	[_cb keep:src]; [_cb keep:dst];
	[_cb addCommand:VKMTL_C_COPY_BB data:c size:sizeof(c)];
}
- (void)copyFromBuffer:(id<MTLBuffer>)src sourceOffset:(NSUInteger)so sourceBytesPerRow:(NSUInteger)bpr sourceBytesPerImage:(NSUInteger)bpi
	sourceSize:(MTLSize)size toTexture:(id<MTLTexture>)dst destinationSlice:(NSUInteger)slice destinationLevel:(NSUInteger)level
	destinationOrigin:(MTLOrigin)o options:(MTLBlitOption)opt {
	struct { uint64_t src, so, bpr, bpi, w, h, d, dst; uint32_t slice, level; uint64_t x, y, z, opt; } c = { vid(src), so, bpr, bpi,
		size.width, size.height, size.depth, vid(dst), (uint32_t)slice, (uint32_t)level, o.x, o.y, o.z, opt };
	_Static_assert(sizeof(c) == 104, "C_COPY_BT wire size");
	[_cb keep:src]; [_cb keep:dst];
	[_cb addCommand:VKMTL_C_COPY_BT data:&c size:sizeof(c)];
}
- (void)copyFromBuffer:(id<MTLBuffer>)src sourceOffset:(NSUInteger)so sourceBytesPerRow:(NSUInteger)bpr sourceBytesPerImage:(NSUInteger)bpi
	sourceSize:(MTLSize)size toTexture:(id<MTLTexture>)dst destinationSlice:(NSUInteger)slice destinationLevel:(NSUInteger)level
	destinationOrigin:(MTLOrigin)o {
	[self copyFromBuffer:src sourceOffset:so sourceBytesPerRow:bpr sourceBytesPerImage:bpi sourceSize:size toTexture:dst
		destinationSlice:slice destinationLevel:level destinationOrigin:o options:MTLBlitOptionNone];
}
- (void)copyFromTexture:(id<MTLTexture>)src sourceSlice:(NSUInteger)slice sourceLevel:(NSUInteger)level sourceOrigin:(MTLOrigin)o
	sourceSize:(MTLSize)size toBuffer:(id<MTLBuffer>)dst destinationOffset:(NSUInteger)dof destinationBytesPerRow:(NSUInteger)bpr
	destinationBytesPerImage:(NSUInteger)bpi options:(MTLBlitOption)opt {
	struct { uint64_t src; uint32_t slice, level; uint64_t x, y, z, w, h, d, dst, dof, bpr, bpi, opt; } c = { vid(src), (uint32_t)slice,
		(uint32_t)level, o.x, o.y, o.z, size.width, size.height, size.depth, vid(dst), dof, bpr, bpi, opt };
	_Static_assert(sizeof(c) == 104, "C_COPY_TB wire size");
	[_cb keep:src]; [_cb keep:dst];
	[_cb addCommand:VKMTL_C_COPY_TB data:&c size:sizeof(c)];
}
- (void)copyFromTexture:(id<MTLTexture>)src sourceSlice:(NSUInteger)slice sourceLevel:(NSUInteger)level sourceOrigin:(MTLOrigin)o
	sourceSize:(MTLSize)size toBuffer:(id<MTLBuffer>)dst destinationOffset:(NSUInteger)dof destinationBytesPerRow:(NSUInteger)bpr
	destinationBytesPerImage:(NSUInteger)bpi {
	[self copyFromTexture:src sourceSlice:slice sourceLevel:level sourceOrigin:o sourceSize:size toBuffer:dst destinationOffset:dof
		destinationBytesPerRow:bpr destinationBytesPerImage:bpi options:MTLBlitOptionNone];
}
- (void)copyFromTexture:(id<MTLTexture>)src sourceSlice:(NSUInteger)ss sourceLevel:(NSUInteger)sl sourceOrigin:(MTLOrigin)so
	sourceSize:(MTLSize)size toTexture:(id<MTLTexture>)dst destinationSlice:(NSUInteger)ds destinationLevel:(NSUInteger)dl
	destinationOrigin:(MTLOrigin)dor {
	struct { uint64_t src; uint32_t ss, sl; uint64_t sx, sy, sz, w, h, d, dst; uint32_t ds, dl; uint64_t dx, dy, dz; } c = { vid(src),
		(uint32_t)ss, (uint32_t)sl, so.x, so.y, so.z, size.width, size.height, size.depth, vid(dst), (uint32_t)ds, (uint32_t)dl,
		dor.x, dor.y, dor.z };
	_Static_assert(sizeof(c) == 104, "C_COPY_TT wire size");
	[_cb keep:src]; [_cb keep:dst];
	[_cb addCommand:VKMTL_C_COPY_TT data:&c size:sizeof(c)];
}
- (void)copyFromTexture:(id<MTLTexture>)src sourceSlice:(NSUInteger)ss sourceLevel:(NSUInteger)sl toTexture:(id<MTLTexture>)dst
	destinationSlice:(NSUInteger)ds destinationLevel:(NSUInteger)dl sliceCount:(NSUInteger)sc levelCount:(NSUInteger)lc {
	for (NSUInteger s = 0; s < sc; s++)
		for (NSUInteger l = 0; l < lc; l++) {
			NSUInteger w = MAX(src.width >> (sl + l), 1), h = MAX(src.height >> (sl + l), 1), d = MAX(src.depth >> (sl + l), 1);
			[self copyFromTexture:src sourceSlice:ss + s sourceLevel:sl + l sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(w, h, d)
				toTexture:dst destinationSlice:ds + s destinationLevel:dl + l destinationOrigin:MTLOriginMake(0, 0, 0)];
		}
}
- (void)copyFromTexture:(id<MTLTexture>)src toTexture:(id<MTLTexture>)dst {
	NSUInteger slices = src.textureType == MTLTextureTypeCube || src.textureType == MTLTextureTypeCubeArray ? src.arrayLength * 6 : src.arrayLength;
	[self copyFromTexture:src sourceSlice:0 sourceLevel:0 toTexture:dst destinationSlice:0 destinationLevel:0 sliceCount:slices
		levelCount:MIN(src.mipmapLevelCount, dst.mipmapLevelCount)];
}
- (void)fillBuffer:(id<MTLBuffer>)buffer range:(NSRange)range value:(uint8_t)value {
	uint64_t c[4] = { vid(buffer), range.location, range.length, value };
	[_cb keep:buffer];
	[_cb addCommand:VKMTL_C_FILL data:c size:sizeof(c)];
}
- (void)generateMipmapsForTexture:(id<MTLTexture>)t {
	uint64_t c = vid(t);
	[_cb keep:t];
	[_cb addCommand:VKMTL_C_MIPMAPS data:&c size:8];
}
- (void)synchronizeResource:(id<MTLResource>)r { (void)r; }
- (void)synchronizeTexture:(id<MTLTexture>)t slice:(NSUInteger)s level:(NSUInteger)l { (void)t; (void)s; (void)l; }
- (void)optimizeContentsForGPUAccess:(id<MTLTexture>)t { (void)t; }
- (void)optimizeContentsForGPUAccess:(id<MTLTexture>)t slice:(NSUInteger)s level:(NSUInteger)l { (void)t; (void)s; (void)l; }
- (void)optimizeContentsForCPUAccess:(id<MTLTexture>)t { (void)t; }
- (void)optimizeContentsForCPUAccess:(id<MTLTexture>)t slice:(NSUInteger)s level:(NSUInteger)l { (void)t; (void)s; (void)l; }
@end


// ---------------------------------------------------------------------------------------------------------
// Stage 4: libraries, functions, compute pipeline states, samplers, compute encoders

static NSError* vk_error(NSString* domain, NSInteger code, const char* text, uint32_t len) {
	NSString* msg = text ? [[[NSString alloc] initWithBytes:text length:len encoding:NSUTF8StringEncoding] autorelease] : @"mtlvk refused";
	return [NSError errorWithDomain:domain code:code userInfo:@{ NSLocalizedDescriptionKey: msg ?: @"mtlvk refused" }];
}
// The {u32 len, text} error at `off` of a reply.
static NSError* vk_reply_error(NSString* domain, NSInteger code, const char* r, uint32_t rs, uint32_t off) {
	uint32_t len = 0;
	if (r && rs >= off + 4) { memcpy(&len, r + off, 4); if (off + 4 + len > rs) len = rs - off - 4; }
	return vk_error(domain, code, r && len ? r + off + 4 : NULL, len);
}

@interface VKMTLLibrary : VKMTLObject {
@public
	NSArray<NSString*>* _names;
	NSMutableDictionary<NSString*, NSNumber*>* _types;
	NSString* _overrideTriple;
}
@end
@interface VKMTLFunction : VKMTLObject {
@public
	VKMTLLibrary* _library;
	NSString* _name;
	MTLFunctionType _type;
	MTLFunctionOptions _fnOptions;
}
@end

@implementation VKMTLFunction
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (NSString*)name { return _name; }
- (MTLFunctionType)functionType { return _type; }
- (MTLFunctionOptions)options { return _fnOptions; }
- (MTLPatchType)patchType { return MTLPatchTypeNone; }
- (NSInteger)patchControlPointCount { return -1; }
- (NSArray*)vertexAttributes { return nil; }
- (NSArray*)stageInputAttributes { return nil; }
- (NSDictionary*)functionConstantsDictionary { return @{}; }
- (NSString*)description { return [NSString stringWithFormat:@"<VKMTLFunction %@ type %lu>", _name, (unsigned long)_type]; }
- (void)dealloc { vk_send(VKMTL_OBJ_DEL, &_vkid, 8); [_library release]; [_name release]; [super dealloc]; }
@end

static int g_dump_libs;
static _Atomic int g_dump_n;

@implementation VKMTLLibrary
- (instancetype)initWithBytes:(const void*)p length:(size_t)n error:(NSError**)error {
	self = [super init];
	_vkid = vk_new_id();
	if (g_dump_libs) {
		// x86Sim: into $X86SIM_VKMTL_DUMP_DIR (a Darling path), default $HOME/tmp (the device's data/tmp for metalhostd)
		char path[1024], dflt[900];
		const char* dir = getenv("X86SIM_VKMTL_DUMP_DIR");
		if (!dir) { snprintf(dflt, sizeof(dflt), "%s/tmp", getenv("HOME") ?: "/private/tmp"); dir = dflt; }
		snprintf(path, sizeof(path), "%s/lib-%d-%d.metallib", dir, getpid(), atomic_fetch_add(&g_dump_n, 1));
		FILE* f = fopen(path, "wb");
		if (f) { fwrite(p, 1, n, f); fclose(f); VKLOG("library %llu (%zu bytes) saved to %s", _vkid, n, path); }
	}
	wbuf b = { 0 };
	wb_u64(&b, _vkid); wb_u64(&b, n); wb_put(&b, p, n);
	uint32_t rs = 0;
	char* r = vk_call(VKMTL_LIB_NEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	int32_t st = -1; uint32_t count = 0;
	if (r && rs >= 8) { memcpy(&st, r, 4); memcpy(&count, r + 4, 4); }
	if (st != 0) {
		NSError* e = vk_reply_error(MTLLibraryErrorDomain, MTLLibraryErrorInternal, r, rs, 8);
		VKLOG("library %llu (%zu bytes): mtlvk refused: %s", _vkid, n, e.localizedDescription.UTF8String);
		if (error) *error = e;
		free(r);
		[self release];
		return nil;
	}
	NSMutableArray* names = [NSMutableArray array];
	_types = [[NSMutableDictionary alloc] init];
	uint32_t off = 8;
	for (uint32_t i = 0; i < count && off + 8 <= rs; i++) {
		uint32_t ty, nl; memcpy(&ty, r + off, 4); memcpy(&nl, r + off + 4, 4); off += 8;
		if (off + nl > rs) break;
		NSString* name = [[[NSString alloc] initWithBytes:r + off length:nl encoding:NSUTF8StringEncoding] autorelease];
		off += nl;
		[names addObject:name];
		_types[name] = @(ty);
	}
	_names = [names copy];
	free(r);
	VKTRACE("library %llu: %zu bytes, functions %s", _vkid, n, [_names componentsJoinedByString:@","].UTF8String);
	return self;
}
- (void)dealloc { vk_send(VKMTL_OBJ_DEL, &_vkid, 8); [_names release]; [_types release]; [_overrideTriple release]; [super dealloc]; }
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (NSArray<NSString*>*)functionNames { return _names; }
- (MTLLibraryType)type { return MTLLibraryTypeExecutable; }
// MTLSimImplementation sets "air64-apple-macosx10.14.0" (for the Mac's compiler); metal2vulkan takes the
// simulator's triple as it is, so it is only remembered.
- (NSString*)overrideTriple { return _overrideTriple; }
- (void)setOverrideTriple:(NSString*)t { [_overrideTriple release]; _overrideTriple = [t copy]; VKTRACE("library %llu: overrideTriple %s", _vkid, t.UTF8String); }
- (NSString*)installName { return nil; }
- (id<MTLFunction>)newFunctionWithName:(NSString*)name constants:(MTLFunctionConstantValues*)cv error:(NSError**)error {
	if (!name) return nil;
	if (g_probe_caps) vk_probe_log_once("fn", name.UTF8String);
	wbuf b = { 0 };
	uint64_t fid = vk_new_id();
	const char* nm = name.UTF8String;
	uint32_t nl = (uint32_t)strlen(nm), nconst = 0;
	wbuf cb = { 0 };
	if (cv) {
		// MTLFunctionConstantValues has no public getters: vk_constant_values() reads what its setters recorded
		extern uint32_t vk_constant_values(MTLFunctionConstantValues* cv, wbuf* out);
		nconst = vk_constant_values(cv, &cb);
	}
	wb_u64(&b, fid); wb_u64(&b, _vkid); wb_u32(&b, nl); wb_u32(&b, nconst); wb_put(&b, nm, nl);
	if (cb.n) wb_put(&b, cb.p, cb.n);
	free(cb.p);
	uint32_t rs = 0;
	char* r = vk_call(VKMTL_FUNC_NEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	int32_t st = -1; uint32_t ty = 0;
	if (r && rs >= 8) { memcpy(&st, r, 4); memcpy(&ty, r + 4, 4); }
	if (st != 0) {
		NSError* e = vk_reply_error(MTLLibraryErrorDomain, MTLLibraryErrorFunctionNotFound, r, rs, 8);
		VKLOG("function %s: mtlvk refused: %s", nm, e.localizedDescription.UTF8String);
		if (error) *error = e;
		free(r);
		return nil;
	}
	free(r);
	VKMTLFunction* f = [[VKMTLFunction alloc] init];
	f->_vkid = fid;
	f->_library = [self retain];
	f->_name = [name copy];
	f->_type = (MTLFunctionType)ty;
	VKTRACE("function %llu: %s type %u, %u constants", fid, nm, ty, nconst);
	return (id<MTLFunction>)f;
}
- (id<MTLFunction>)newFunctionWithName:(NSString*)name { return [self newFunctionWithName:name constants:nil error:NULL]; }
- (id<MTLFunction>)newFunctionWithName:(NSString*)name constantValues:(MTLFunctionConstantValues*)cv error:(NSError**)error {
	return [self newFunctionWithName:name constants:cv error:error];
}
- (void)newFunctionWithName:(NSString*)name constantValues:(MTLFunctionConstantValues*)cv
	completionHandler:(void (^)(id<MTLFunction>, NSError*))handler {
	NSError* e = nil;
	id<MTLFunction> f = [self newFunctionWithName:name constants:cv error:&e];
	handler(f, e);
	[f release];
}
- (id<MTLFunction>)newFunctionWithDescriptor:(MTLFunctionDescriptor*)d error:(NSError**)error {
	VKMTLFunction* f = (VKMTLFunction*)[self newFunctionWithName:d.name constants:d.constantValues error:error];
	if (f) f->_fnOptions = d.options;
	return (id<MTLFunction>)f;
}
- (id<MTLFunction>)newFunctionWithDescriptor:(MTLFunctionDescriptor*)d options:(NSUInteger)options error:(NSError**)error {
	(void)options;
	return [self newFunctionWithDescriptor:d error:error];
}
- (id<MTLFunction>)newFunctionWithName:(NSString*)name constantValues:(MTLFunctionConstantValues*)cv
	pipelineLibrary:(id)pipelineLibrary error:(NSError**)error {
	(void)pipelineLibrary;
	return [self newFunctionWithName:name constants:cv error:error];
}
- (void)newFunctionWithName:(NSString*)name constantValues:(MTLFunctionConstantValues*)cv
	pipelineLibrary:(id)pipelineLibrary completionHandler:(void (^)(id<MTLFunction>, NSError*))handler {
	(void)pipelineLibrary;
	[self newFunctionWithName:name constantValues:cv completionHandler:handler];
}
- (id<MTLFunction>)newFunctionWithName:(NSString*)name constantValues:(MTLFunctionConstantValues*)cv
	functionCache:(id)cache error:(NSError**)error {
	(void)cache;
	return [self newFunctionWithName:name constants:cv error:error];
}
- (void)newFunctionWithDescriptor:(MTLFunctionDescriptor*)d completionHandler:(void (^)(id<MTLFunction>, NSError*))handler {
	NSError* e = nil;
	id<MTLFunction> f = [self newFunctionWithDescriptor:d error:&e];
	handler(f, e);
	[f release];
}
@end

// Function constant values: MTLFunctionConstantValues keeps them in a private MTLFunctionConstantValuesInternal
// whose layout we don't know and has no getters, so its three setters are swizzled (in metalhostd only) to
// record what is set, keyed by the object.
static NSMapTable* g_cv_records; // MTLFunctionConstantValues -> NSMutableArray of @[index or name, type, NSData]
static pthread_mutex_t g_cv_lock = PTHREAD_MUTEX_INITIALIZER;

static size_t vk_data_type_size(MTLDataType t) {
	switch (t) {
	case MTLDataTypeBool: case MTLDataTypeChar: case MTLDataTypeUChar: return 1;
	case MTLDataTypeBool2: case MTLDataTypeChar2: case MTLDataTypeUChar2: case MTLDataTypeShort: case MTLDataTypeUShort: case MTLDataTypeHalf: return 2;
	case MTLDataTypeBool3: case MTLDataTypeChar3: case MTLDataTypeUChar3: return 3;
	case MTLDataTypeBool4: case MTLDataTypeChar4: case MTLDataTypeUChar4: case MTLDataTypeShort2: case MTLDataTypeUShort2: case MTLDataTypeHalf2:
	case MTLDataTypeInt: case MTLDataTypeUInt: case MTLDataTypeFloat: return 4;
	case MTLDataTypeShort3: case MTLDataTypeUShort3: case MTLDataTypeHalf3: return 6;
	case MTLDataTypeShort4: case MTLDataTypeUShort4: case MTLDataTypeHalf4: case MTLDataTypeInt2: case MTLDataTypeUInt2: case MTLDataTypeFloat2:
	case MTLDataTypeLong: case MTLDataTypeULong: return 8;
	case MTLDataTypeInt3: case MTLDataTypeUInt3: case MTLDataTypeFloat3: return 12;
	case MTLDataTypeInt4: case MTLDataTypeUInt4: case MTLDataTypeFloat4:
	case MTLDataTypeLong2: case MTLDataTypeULong2: return 16;
	case MTLDataTypeLong3: case MTLDataTypeULong3: return 24;
	case MTLDataTypeLong4: case MTLDataTypeULong4: return 32;
	case 121: return 2; // MTLDataTypeBFloat
	case 122: return 4; // MTLDataTypeBFloat2
	case 123: return 6; // MTLDataTypeBFloat3
	case 124: return 8; // MTLDataTypeBFloat4
	default: return 0;
	}
}

static void (*real_setIndex)(id, SEL, const void*, MTLDataType, NSUInteger);
static void (*real_setName)(id, SEL, const void*, MTLDataType, NSString*);
static void (*real_setRange)(id, SEL, const void*, MTLDataType, NSRange);
static id (*real_cv_copy)(id, SEL, NSZone*);
static void (*real_cv_reset)(id, SEL);
static NSMapTable* vk_cv_table_locked(void) {
	if (!g_cv_records) {
		g_cv_records = [[NSMapTable mapTableWithKeyOptions:(NSPointerFunctionsWeakMemory | NSPointerFunctionsObjectPointerPersonality)
		                                     valueOptions:NSPointerFunctionsStrongMemory] retain];
	}
	return g_cv_records;
}
static void vk_cv_record(id cv, id key, MTLDataType t, const void* v) {
	size_t n = vk_data_type_size(t);
	if (!n || !v) return;
	pthread_mutex_lock(&g_cv_lock);
	NSMapTable* tbl = vk_cv_table_locked();
	NSMutableDictionary* d = [tbl objectForKey:cv];
	if (!d) { d = [NSMutableDictionary dictionary]; [tbl setObject:d forKey:cv]; }
	d[key] = @[ @(t), [NSData dataWithBytes:v length:n] ];
	pthread_mutex_unlock(&g_cv_lock);
}
static void my_setIndex(id self, SEL sel, const void* v, MTLDataType t, NSUInteger i) { vk_cv_record(self, @(i), t, v); real_setIndex(self, sel, v, t, i); }
static void my_setName(id self, SEL sel, const void* v, MTLDataType t, NSString* n) { if (n) vk_cv_record(self, [[n copy] autorelease], t, v); real_setName(self, sel, v, t, n); }
static void my_setRange(id self, SEL sel, const void* v, MTLDataType t, NSRange r) {
	size_t n = vk_data_type_size(t);
	if (v && n) {
		for (NSUInteger i = 0; i < r.length; i++) vk_cv_record(self, @(r.location + i), t, (const char*)v + i * n);
	}
	real_setRange(self, sel, v, t, r);
}
static id my_cv_copy(id self, SEL sel, NSZone* zone) {
	id copy = real_cv_copy(self, sel, zone);
	if (copy && copy != self) {
		pthread_mutex_lock(&g_cv_lock);
		NSMutableDictionary* src = g_cv_records ? [g_cv_records objectForKey:self] : nil;
		if (src.count) {
			NSMutableDictionary* dst = [src mutableCopy];
			[vk_cv_table_locked() setObject:dst forKey:copy];
			[dst release];
		}
		pthread_mutex_unlock(&g_cv_lock);
	}
	return copy;
}
static void my_cv_reset(id self, SEL sel) {
	pthread_mutex_lock(&g_cv_lock);
	if (g_cv_records) [g_cv_records removeObjectForKey:self];
	pthread_mutex_unlock(&g_cv_lock);
	real_cv_reset(self, sel);
}
static pthread_once_t g_cv_hook_once = PTHREAD_ONCE_INIT;
static void vk_hook_constant_values_impl(void) {
	Class c = objc_getClass("MTLFunctionConstantValuesInternal") ?: [MTLFunctionConstantValues class];
	Method m;
	if ((m = class_getInstanceMethod(c, @selector(setConstantValue:type:atIndex:))) && method_getImplementation(m) != (IMP)my_setIndex)
		real_setIndex = (void*)method_setImplementation(m, (IMP)my_setIndex);
	if ((m = class_getInstanceMethod(c, @selector(setConstantValue:type:withName:))) && method_getImplementation(m) != (IMP)my_setName)
		real_setName = (void*)method_setImplementation(m, (IMP)my_setName);
	if ((m = class_getInstanceMethod(c, @selector(setConstantValues:type:withRange:))) && method_getImplementation(m) != (IMP)my_setRange)
		real_setRange = (void*)method_setImplementation(m, (IMP)my_setRange);
	if ((m = class_getInstanceMethod(c, @selector(copyWithZone:))) && method_getImplementation(m) != (IMP)my_cv_copy)
		real_cv_copy = (void*)method_setImplementation(m, (IMP)my_cv_copy);
	if ((m = class_getInstanceMethod(c, @selector(reset))) && method_getImplementation(m) != (IMP)my_cv_reset)
		real_cv_reset = (void*)method_setImplementation(m, (IMP)my_cv_reset);
}
static void vk_hook_constant_values(void) {
	pthread_once(&g_cv_hook_once, vk_hook_constant_values_impl);
}
__attribute__((constructor)) static void vk_early_hook_constant_values(void) {
	vk_hook_constant_values();
}
uint32_t vk_constant_values(MTLFunctionConstantValues* cv, wbuf* out) {
	pthread_mutex_lock(&g_cv_lock);
	NSDictionary* dict = [[[g_cv_records objectForKey:cv] copy] autorelease];
	pthread_mutex_unlock(&g_cv_lock);
	uint32_t n = 0;
	for (id key in dict) {
		NSArray* e = dict[key];
		NSData* d = e[1];
		vkmtl_fconst fc = { 0, (uint32_t)[e[0] unsignedIntValue], (uint32_t)d.length, 0 };
		const char* name = NULL;
		if ([key isKindOfClass:[NSString class]]) { fc.index = ~0u; name = [key UTF8String]; fc.nameLen = (uint32_t)strlen(name); }
		else fc.index = [key unsignedIntValue];
		wb_put(out, &fc, sizeof(fc));
		if (name) wb_put(out, name, fc.nameLen);
		wb_put(out, d.bytes, d.length);
		n++;
	}
	if (cv && !dict.count) {
		const char* desc = [[cv description] UTF8String];
		VKLOG("function constant values %p (%s): none recorded (desc=%.160s)", cv, object_getClassName(cv), desc ?: "");
	}
	return n;
}

@interface VKMTLComputePipelineState : VKMTLObject {
@public
	NSUInteger _tew, _maxTotal, _staticTG;
	BOOL _icb;
	uint32_t _csWriteMask;
	uint8_t _writesUnbound;
}
@end
@implementation VKMTLComputePipelineState
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (NSUInteger)threadExecutionWidth { return _tew; }
- (NSUInteger)maxTotalThreadsPerThreadgroup { return _maxTotal; }
- (NSUInteger)staticThreadgroupMemoryLength { return _staticTG; }
- (BOOL)supportIndirectCommandBuffers { return _icb; }
- (MTLResourceID)gpuResourceID { MTLResourceID r; r._impl = _vkid; return r; }
- (NSUInteger)imageblockMemoryLengthForDimensions:(MTLSize)d { (void)d; return 0; }
- (MTLShaderValidation)shaderValidation { return MTLShaderValidationDefault; }
- (MTLSize)requiredThreadsPerThreadgroup { return MTLSizeMake(0, 0, 0); }
- (uint64_t)uniqueIdentifier { return _vkid; }
// x86Sim: iOS 27 persistent-kernel / forward-progress queries on compute pipelines.
- (NSInteger)forwardProgressUsage { return 0; }
- (MTLSize)recommendedPersistentThreadgroupsPerGridForThreadsPerThreadgroup:(MTLSize)tpt {
	(void)tpt; return MTLSizeMake(0, 0, 0);
}
- (void)dealloc { vk_send(VKMTL_OBJ_DEL, &_vkid, 8); [super dealloc]; }
@end

@interface VKMTLSamplerState : VKMTLObject {
@public
	uint64_t _rid;
}
@end
@implementation VKMTLSamplerState
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (MTLResourceID)gpuResourceID { MTLResourceID r; r._impl = _rid; return r; }
- (void)dealloc { vk_send(VKMTL_OBJ_DEL, &_vkid, 8); [super dealloc]; }
@end

@interface VKMTLComputeCommandEncoder : VKMTLEncoder {
@public
	MTLDispatchType _dispatchType;
}
@end
@implementation VKMTLComputeCommandEncoder
- (instancetype)initWithCB:(VKMTLCommandBuffer*)cb type:(MTLDispatchType)t {
	self = [super init];
	_cb = [cb retain];
	_dispatchType = t;
	uint32_t c[2] = { (uint32_t)t, 0 };
	[_cb addCommand:VKMTL_C_CS_BEGIN data:c size:sizeof(c)];
	return self;
}
- (MTLDispatchType)dispatchType { return _dispatchType; }
- (void)endEncoding { [_cb addCommand:VKMTL_C_CS_END data:NULL size:0]; }
- (void)setComputePipelineState:(id<MTLComputePipelineState>)p {
	uint64_t c = vid(p);
	[_cb keep:p];
	[_cb addCommand:VKMTL_C_CS_PIPELINE data:&c size:8];
}
- (void)setBuffer:(id<MTLBuffer>)b offset:(NSUInteger)o atIndex:(NSUInteger)i {
	uint64_t c[3] = { vid(b), o, (uint32_t)i };
	[_cb keep:b];
	[_cb addCommand:VKMTL_C_CS_BUFFER data:c size:sizeof(c)];
}
- (void)setBuffers:(const id<MTLBuffer> __unsafe_unretained*)bs offsets:(const NSUInteger*)os withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self setBuffer:bs[k] offset:os ? os[k] : 0 atIndex:r.location + k];
}
- (void)setBuffer:(id<MTLBuffer>)b offset:(NSUInteger)o attributeStride:(NSUInteger)s atIndex:(NSUInteger)i { (void)s; [self setBuffer:b offset:o atIndex:i]; }
- (void)setBufferOffset:(NSUInteger)o atIndex:(NSUInteger)i {
	uint64_t c[2] = { o, (uint32_t)i };
	[_cb addCommand:VKMTL_C_CS_BUFFER_OFFSET data:c size:sizeof(c)];
}
- (void)setBytes:(const void*)p length:(NSUInteger)n atIndex:(NSUInteger)i {
	// x86Sim: {index, len} and the caller's bytes go into the command buffer's list in one copy (no temporary buffer)
	uint32_t c[2] = { (uint32_t)i, (uint32_t)n };
	[_cb addCommand:VKMTL_C_CS_BYTES prefix:c size:sizeof(c) body:p length:n];
}
- (void)setTexture:(id<MTLTexture>)t atIndex:(NSUInteger)i {
	uint64_t c[2] = { vid(t), (uint32_t)i };
	[_cb keep:t];
	[_cb addCommand:VKMTL_C_CS_TEXTURE data:c size:sizeof(c)];
}
- (void)setTextures:(const id<MTLTexture> __unsafe_unretained*)ts withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self setTexture:ts[k] atIndex:r.location + k];
}
- (void)vkSampler:(id<MTLSamplerState>)s index:(NSUInteger)i lod:(BOOL)lod min:(float)mn max:(float)mx {
	struct { uint64_t s; uint32_t index, hasLod; float mn, mx; } c = { vid(s), (uint32_t)i, lod, mn, mx };
	[_cb keep:s];
	[_cb addCommand:VKMTL_C_CS_SAMPLER data:&c size:sizeof(c)];
}
- (void)setSamplerState:(id<MTLSamplerState>)s atIndex:(NSUInteger)i { [self vkSampler:s index:i lod:NO min:0 max:0]; }
- (void)setSamplerState:(id<MTLSamplerState>)s lodMinClamp:(float)mn lodMaxClamp:(float)mx atIndex:(NSUInteger)i {
	[self vkSampler:s index:i lod:YES min:mn max:mx];
}
- (void)setSamplerStates:(const id<MTLSamplerState> __unsafe_unretained*)ss withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self setSamplerState:ss[k] atIndex:r.location + k];
}
- (void)setSamplerStates:(const id<MTLSamplerState> __unsafe_unretained*)ss lodMinClamps:(const float*)mn lodMaxClamps:(const float*)mx withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self setSamplerState:ss[k] lodMinClamp:mn[k] lodMaxClamp:mx[k] atIndex:r.location + k];
}
- (void)setThreadgroupMemoryLength:(NSUInteger)n atIndex:(NSUInteger)i {
	uint32_t c[2] = { (uint32_t)n, (uint32_t)i };
	[_cb addCommand:VKMTL_C_CS_TGMEM data:c size:sizeof(c)];
}
// x86Sim: the region a [[stage_in]] kernel's thread-position fetch is offset by and clamped to
- (void)setStageInRegion:(MTLRegion)r {
	uint64_t c[6] = { r.origin.x, r.origin.y, r.origin.z, r.size.width, r.size.height, r.size.depth };
	[_cb addCommand:VKMTL_C_CS_STAGE_IN_REGION data:c size:sizeof(c)];
}
- (void)setStageInRegionWithIndirectBuffer:(id<MTLBuffer>)b indirectBufferOffset:(NSUInteger)o {
	(void)b; (void)o;
	VKLOG("setStageInRegionWithIndirectBuffer: not supported (the encoder keeps its region)");
}
- (void)vkDispatch:(uint32_t)kind grid:(MTLSize)g group:(MTLSize)t {
	struct { uint32_t kind, pad; uint64_t g[3], t[3]; } c = { kind, 0, { g.width, g.height, g.depth }, { t.width, t.height, t.depth } };
	[_cb addCommand:VKMTL_C_CS_DISPATCH data:&c size:sizeof(c)];
}
- (void)dispatchThreads:(MTLSize)g threadsPerThreadgroup:(MTLSize)t { [self vkDispatch:0 grid:g group:t]; }
- (void)dispatchThreadgroups:(MTLSize)g threadsPerThreadgroup:(MTLSize)t { [self vkDispatch:1 grid:g group:t]; }
// the threadgroup counts stay in the buffer for mtlvk to read (MetalCoverage compute/indirect_dispatch: unimplemented,
// it ran no thread)
- (void)dispatchThreadgroupsWithIndirectBuffer:(id<MTLBuffer>)ib indirectBufferOffset:(NSUInteger)io threadsPerThreadgroup:(MTLSize)t {
	struct { uint64_t ib, io, t[3]; } c = { vid(ib), io, { t.width, t.height, t.depth } };
	[_cb keep:ib];
	[_cb addCommand:VKMTL_C_CS_DISPATCH_INDIRECT data:&c size:sizeof(c)];
}
- (void)memoryBarrierWithScope:(MTLBarrierScope)s {
	uint64_t c = s;
	[_cb addCommand:VKMTL_C_CS_BARRIER data:&c size:8];
}
- (void)memoryBarrierWithResources:(const id<MTLResource> __unsafe_unretained*)r count:(NSUInteger)n {
	(void)r; (void)n;
	[self memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures];
}
- (void)useResource:(id<MTLResource>)r usage:(MTLResourceUsage)u {
	if (!r) return;
	struct { uint64_t id; uint32_t usage, isTex; } c = { vid(r), (uint32_t)u, [(id)r isKindOfClass:[VKMTLTexture class]] };
	[_cb keep:r];
	[_cb addCommand:VKMTL_C_CS_USE data:&c size:sizeof(c)];
}
- (void)useResource:(id<MTLResource>)r usage:(MTLResourceUsage)u stages:(MTLRenderStages)s { (void)s; [self useResource:r usage:u]; }
- (void)useResources:(const id<MTLResource> __unsafe_unretained*)rs count:(NSUInteger)n usage:(MTLResourceUsage)u {
	for (NSUInteger k = 0; k < n; k++) [self useResource:rs[k] usage:u];
}
- (void)useHeap:(id<MTLHeap>)h { (void)h; VKLOG("useHeap: heaps are not implemented"); }
- (void)useHeaps:(const id<MTLHeap> __unsafe_unretained*)h count:(NSUInteger)n { (void)h; (void)n; VKLOG("useHeaps: heaps are not implemented"); }
- (void)setImageblockWidth:(NSUInteger)w height:(NSUInteger)h { (void)w; (void)h; }
@end

// ---------------------------------------------------------------------------------------------------------
// Stage 5: render pipeline states, depth-stencil states, render encoders

@interface VKMTLRenderPipelineState : VKMTLObject {
@public
	uint32_t _vtxWriteMask, _fragWriteMask;
	uint8_t _writesUnbound;
}
@end
@implementation VKMTLRenderPipelineState
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (MTLResourceID)gpuResourceID { MTLResourceID r; r._impl = _vkid; return r; }
- (NSUInteger)maxTotalThreadsPerThreadgroup { return 0; }
- (BOOL)threadgroupSizeMatchesTileSize { return NO; }
- (NSUInteger)imageblockSampleLength { return 0; }
- (BOOL)supportIndirectCommandBuffers { return NO; }
- (MTLShaderValidation)shaderValidation { return MTLShaderValidationDefault; }
- (uint64_t)uniqueIdentifier { return _vkid; }
- (NSUInteger)imageblockMemoryLengthForDimensions:(MTLSize)d { (void)d; return 0; }
- (void)dealloc { vk_send(VKMTL_OBJ_DEL, &_vkid, 8); [super dealloc]; }
@end

@interface VKMTLDepthStencilState : VKMTLObject
@end
@implementation VKMTLDepthStencilState
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (MTLResourceID)gpuResourceID { MTLResourceID r; r._impl = _vkid; return r; }
- (void)dealloc { vk_send(VKMTL_OBJ_DEL, &_vkid, 8); [super dealloc]; }
@end

// x86Sim: the encoder records straight into its command buffer's list, after a C_RENDER_PASS reserved where it begins;
// endEncoding writes the pass (with the store actions known by then) over that reservation and adds RE_END. A list of
// its own (_rc) took every render command once more: grown by realloc as the pass went on and then copied whole into
// the command buffer's. It is still the encoder's list when anything else reaches the command buffer before
// endEncoding (Metal forbids it): -[VKMTLCommandBuffer vkDetachPass] moves the pass there, and endEncoding sends it as
// before (the pass, that list, RE_END).
@interface VKMTLRenderCommandEncoder : VKMTLEncoder {
@public
	vkmtl_pass _pass;
	wbuf _rc;
	uint32_t _rcount;
	BOOL _ended;
	BOOL _inPlace;                // recording into _cb's list (its _openPass); NO: into _rc
	id<MTLBuffer> _vis;           // Platforms 2: the pass's visibilityResultBuffer
	NSMutableIndexSet* _visOffsets;  // offsets a draw's visibility query writes
}
@end

@implementation VKMTLRenderCommandEncoder
static void vk_att(vkmtl_attachment* a, MTLRenderPassAttachmentDescriptor* d, VKMTLCommandBuffer* cb) {
	a->texture = vid(d.texture);
	if (d.texture) [cb keep:d.texture];
	a->level = (uint32_t)d.level; a->slice = (uint32_t)d.slice; a->depthPlane = (uint32_t)d.depthPlane;
	a->loadAction = (uint32_t)d.loadAction; a->storeAction = (uint32_t)d.storeAction;
	a->resolveTexture = vid(d.resolveTexture);
	if (d.resolveTexture) [cb keep:d.resolveTexture];
	a->resolveLevel = (uint32_t)d.resolveLevel; a->resolveSlice = (uint32_t)d.resolveSlice;
}
- (instancetype)initWithPass:(MTLRenderPassDescriptor*)p cb:(VKMTLCommandBuffer*)cb {
	self = [super init];
	_cb = [cb retain];
	memset(&_pass, 0, sizeof(_pass));
	for (int i = 0; i < VKMTL_MAX_COLOR; i++) {
		MTLRenderPassColorAttachmentDescriptor* c = p.colorAttachments[i];
		if (!c.texture) continue;
		vk_att(&_pass.color[i], c, cb);
		MTLClearColor cc = c.clearColor;
		_pass.color[i].clear[0] = cc.red; _pass.color[i].clear[1] = cc.green; _pass.color[i].clear[2] = cc.blue; _pass.color[i].clear[3] = cc.alpha;
	}
	if (p.depthAttachment.texture) { vk_att(&_pass.depth, p.depthAttachment, cb); _pass.depth.clear[0] = p.depthAttachment.clearDepth; }
	if (p.stencilAttachment.texture) { vk_att(&_pass.stencil, p.stencilAttachment, cb); _pass.stencil.clear[1] = p.stencilAttachment.clearStencil; }
	_pass.renderTargetWidth = p.renderTargetWidth; _pass.renderTargetHeight = p.renderTargetHeight;
	_pass.renderTargetArrayLength = p.renderTargetArrayLength; _pass.defaultRasterSampleCount = p.defaultRasterSampleCount;
	_vis = [p.visibilityResultBuffer retain];
	_inPlace = [cb vkOpenPass:self pass:&_pass];
	return self;
}
- (void)dealloc {
	if (_inPlace) [_cb vkDropPass:self];  // released without endEncoding: nothing of the pass is sent, as before
	free(_rc.p); [_vis release]; [_visOffsets release]; [super dealloc];
}
// x86Sim: one command, its fixed fields (prefix) and the caller's bytes (body) written into the list in one copy each:
// the command buffer's own list while the pass is in place there, else the encoder's
- (void)cmd:(uint32_t)kind prefix:(const void*)p size:(uint32_t)pn body:(const void*)d length:(size_t)n {
	if (wb_cmd(_inPlace ? &_cb->_cmds : &_rc, kind, p, pn, d, n) < 0) { VKLOG("render command %u: %zu bytes do not fit a command", kind, n); return; }
	if (_inPlace) _cb->_count++; else _rcount++;
}
- (void)cmd:(uint32_t)kind data:(const void*)d size:(uint32_t)n { [self cmd:kind prefix:d size:n body:NULL length:0]; }
- (void)endEncoding {
	if (_ended) return;
	_ended = YES;
	// unknown store actions (the app never set them): store; a multisample attachment with a resolve texture resolves
	vkmtl_attachment* all[VKMTL_MAX_COLOR + 2];
	for (int i = 0; i < VKMTL_MAX_COLOR; i++) all[i] = &_pass.color[i];
	all[VKMTL_MAX_COLOR] = &_pass.depth; all[VKMTL_MAX_COLOR + 1] = &_pass.stencil;
	for (int i = 0; i < VKMTL_MAX_COLOR + 2; i++)
		if (all[i]->storeAction == MTLStoreActionUnknown) all[i]->storeAction = all[i]->resolveTexture ? MTLStoreActionMultisampleResolve : MTLStoreActionStore;
	if (_inPlace) {
		// the pass's commands are in the command buffer's list already: the final pass over its C_RENDER_PASS, then RE_END
		_inPlace = NO;
		[_cb vkClosePass:self pass:&_pass];
	} else {
		[_cb addCommand:VKMTL_C_RENDER_PASS data:&_pass size:sizeof(_pass)];
		[_cb appendCommands:_rc.p size:_rc.n count:_rcount];
		[_cb addCommand:VKMTL_C_RE_END data:NULL size:0];
	}
	// Platforms 2: occlusion queries answer "visible". Visibility results are not carried to mtlvk, and the buffer was
	// left as it was: RealityKit's occlusion culling read stale results and dropped whole meshes at random each frame
	// (visionOS's room flickered: no walls in one frame, no furniture in the next). Every queried draw now reports
	// samples passed, written as the command buffer completes (when Metal writes them), which culls nothing.
	if (_vis && _visOffsets.count) {
		id<MTLBuffer> vb = [_vis retain];
		NSIndexSet* offs = [_visOffsets copy];
		[(id<MTLCommandBuffer>)_cb addCompletedHandler:^(id<MTLCommandBuffer> c) {
			(void)c;
			uint8_t* base = (uint8_t*)[vb contents];
			NSUInteger len = [vb length];
			if (base) {
				[offs enumerateIndexesUsingBlock:^(NSUInteger o, BOOL* stop) {
					(void)stop;
					if (o <= len && len - o >= 8) { uint64_t v = 0x10000; memcpy(base + o, &v, 8); }
				}];
			} else if (((VKMTLObject*)vb)->_vkid) {
				uint64_t vid_ = ((VKMTLObject*)vb)->_vkid;
				[offs enumerateIndexesUsingBlock:^(NSUInteger o, BOOL* stop) {
					(void)stop;
					if (o <= len && len - o >= 8) {
						uint64_t v = 0x10000;
						vkmtl_buf_write prefix = { vid_, o, 8 };
						vk_send_parts(VKMTL_BUF_WRITE, 0, &prefix, sizeof(prefix), &v, 8, -1);
					}
				}];
			}
			[vb release];
			[offs release];
		}];
	}
}
- (void)setColorStoreAction:(MTLStoreAction)a atIndex:(NSUInteger)i { if (i < VKMTL_MAX_COLOR) _pass.color[i].storeAction = (uint32_t)a; }
- (void)setDepthStoreAction:(MTLStoreAction)a { _pass.depth.storeAction = (uint32_t)a; }
- (void)setStencilStoreAction:(MTLStoreAction)a { _pass.stencil.storeAction = (uint32_t)a; }
- (void)setColorStoreActionOptions:(MTLStoreActionOptions)o atIndex:(NSUInteger)i { (void)o; (void)i; }
- (void)setDepthStoreActionOptions:(MTLStoreActionOptions)o { (void)o; }
- (void)setStencilStoreActionOptions:(MTLStoreActionOptions)o { (void)o; }

- (void)setRenderPipelineState:(id<MTLRenderPipelineState>)p {
	uint64_t c = vid(p);
	[_cb keep:p];
	[self cmd:VKMTL_C_RE_PIPELINE data:&c size:8];
}
- (void)vkBuffer:(id<MTLBuffer>)b offset:(NSUInteger)o stage:(uint32_t)st index:(NSUInteger)i {
	struct { uint64_t b, o; uint32_t st, i; } c = { vid(b), o, st, (uint32_t)i };
	[_cb keep:b];
	[self cmd:VKMTL_C_RE_BUFFER data:&c size:sizeof(c)];
}
- (void)vkBufferOffset:(NSUInteger)o stage:(uint32_t)st index:(NSUInteger)i {
	struct { uint64_t o; uint32_t st, i; } c = { o, st, (uint32_t)i };
	[self cmd:VKMTL_C_RE_BUFFER_OFFSET data:&c size:sizeof(c)];
}
- (void)vkBytes:(const void*)p length:(NSUInteger)n stage:(uint32_t)st index:(NSUInteger)i {
	// x86Sim: setVertexBytes:/setFragmentBytes: (per-draw constants) need no temporary buffer: one copy into the list
	uint32_t c[4] = { st, (uint32_t)i, (uint32_t)n, 0 };
	[self cmd:VKMTL_C_RE_BYTES prefix:c size:sizeof(c) body:p length:n];
}
- (void)vkTexture:(id<MTLTexture>)t stage:(uint32_t)st index:(NSUInteger)i {
	struct { uint64_t t; uint32_t st, i; } c = { vid(t), st, (uint32_t)i };
	[_cb keep:t];
	[self cmd:VKMTL_C_RE_TEXTURE data:&c size:sizeof(c)];
}
- (void)vkSampler:(id<MTLSamplerState>)s stage:(uint32_t)st index:(NSUInteger)i lod:(BOOL)lod min:(float)mn max:(float)mx {
	struct { uint64_t s; uint32_t st, i, lod; float mn, mx; uint32_t pad; } c = { vid(s), st, (uint32_t)i, lod, mn, mx, 0 };
	[_cb keep:s];
	[self cmd:VKMTL_C_RE_SAMPLER data:&c size:sizeof(c)];
}
// vertex stage
- (void)setVertexBuffer:(id<MTLBuffer>)b offset:(NSUInteger)o atIndex:(NSUInteger)i { [self vkBuffer:b offset:o stage:0 index:i]; }
- (void)setVertexBuffer:(id<MTLBuffer>)b offset:(NSUInteger)o attributeStride:(NSUInteger)s atIndex:(NSUInteger)i { (void)s; [self vkBuffer:b offset:o stage:0 index:i]; }
- (void)setVertexBuffers:(const id<MTLBuffer> __unsafe_unretained*)bs offsets:(const NSUInteger*)os withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkBuffer:bs[k] offset:os ? os[k] : 0 stage:0 index:r.location + k];
}
- (void)setVertexBufferOffset:(NSUInteger)o atIndex:(NSUInteger)i { [self vkBufferOffset:o stage:0 index:i]; }
- (void)setVertexBufferOffset:(NSUInteger)o attributeStride:(NSUInteger)s atIndex:(NSUInteger)i { (void)s; [self vkBufferOffset:o stage:0 index:i]; }
- (void)setVertexBytes:(const void*)p length:(NSUInteger)n atIndex:(NSUInteger)i { [self vkBytes:p length:n stage:0 index:i]; }
- (void)setVertexBytes:(const void*)p length:(NSUInteger)n attributeStride:(NSUInteger)s atIndex:(NSUInteger)i { (void)s; [self vkBytes:p length:n stage:0 index:i]; }
- (void)setVertexTexture:(id<MTLTexture>)t atIndex:(NSUInteger)i { [self vkTexture:t stage:0 index:i]; }
- (void)setVertexTextures:(const id<MTLTexture> __unsafe_unretained*)ts withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkTexture:ts[k] stage:0 index:r.location + k];
}
- (void)setVertexSamplerState:(id<MTLSamplerState>)s atIndex:(NSUInteger)i { [self vkSampler:s stage:0 index:i lod:NO min:0 max:0]; }
- (void)setVertexSamplerState:(id<MTLSamplerState>)s lodMinClamp:(float)mn lodMaxClamp:(float)mx atIndex:(NSUInteger)i {
	[self vkSampler:s stage:0 index:i lod:YES min:mn max:mx];
}
- (void)setVertexSamplerStates:(const id<MTLSamplerState> __unsafe_unretained*)ss withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkSampler:ss[k] stage:0 index:r.location + k lod:NO min:0 max:0];
}
- (void)setVertexSamplerStates:(const id<MTLSamplerState> __unsafe_unretained*)ss lodMinClamps:(const float*)mn lodMaxClamps:(const float*)mx withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkSampler:ss[k] stage:0 index:r.location + k lod:YES min:mn[k] max:mx[k]];
}
// fragment stage
- (void)setFragmentBuffer:(id<MTLBuffer>)b offset:(NSUInteger)o atIndex:(NSUInteger)i { [self vkBuffer:b offset:o stage:1 index:i]; }
- (void)setFragmentBuffers:(const id<MTLBuffer> __unsafe_unretained*)bs offsets:(const NSUInteger*)os withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkBuffer:bs[k] offset:os ? os[k] : 0 stage:1 index:r.location + k];
}
- (void)setFragmentBufferOffset:(NSUInteger)o atIndex:(NSUInteger)i { [self vkBufferOffset:o stage:1 index:i]; }
- (void)setFragmentBytes:(const void*)p length:(NSUInteger)n atIndex:(NSUInteger)i { [self vkBytes:p length:n stage:1 index:i]; }
- (void)setFragmentTexture:(id<MTLTexture>)t atIndex:(NSUInteger)i { [self vkTexture:t stage:1 index:i]; }
- (void)setFragmentTextures:(const id<MTLTexture> __unsafe_unretained*)ts withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkTexture:ts[k] stage:1 index:r.location + k];
}
- (void)setFragmentSamplerState:(id<MTLSamplerState>)s atIndex:(NSUInteger)i { [self vkSampler:s stage:1 index:i lod:NO min:0 max:0]; }
- (void)setFragmentSamplerState:(id<MTLSamplerState>)s lodMinClamp:(float)mn lodMaxClamp:(float)mx atIndex:(NSUInteger)i {
	[self vkSampler:s stage:1 index:i lod:YES min:mn max:mx];
}
- (void)setFragmentSamplerStates:(const id<MTLSamplerState> __unsafe_unretained*)ss withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkSampler:ss[k] stage:1 index:r.location + k lod:NO min:0 max:0];
}
- (void)setFragmentSamplerStates:(const id<MTLSamplerState> __unsafe_unretained*)ss lodMinClamps:(const float*)mn lodMaxClamps:(const float*)mx withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self vkSampler:ss[k] stage:1 index:r.location + k lod:YES min:mn[k] max:mx[k]];
}
// fixed-function state
- (void)setViewport:(MTLViewport)v {
	double c[6] = { v.originX, v.originY, v.width, v.height, v.znear, v.zfar };
	[self cmd:VKMTL_C_RE_VIEWPORT data:c size:sizeof(c)];
}
// MetalCoverage render/multiple_viewports: only the first was sent, [[viewport_array_index]] > 0 drew nothing
- (void)setViewports:(const MTLViewport*)v count:(NSUInteger)n {
	if (n == 1) { [self setViewport:v[0]]; return; }
	if (!n || n > 16) return;
	struct { uint32_t n, pad; double v[16][6]; } c = { (uint32_t)n, 0 };
	for (NSUInteger k = 0; k < n; k++) {
		double* d = c.v[k];
		d[0] = v[k].originX; d[1] = v[k].originY; d[2] = v[k].width; d[3] = v[k].height; d[4] = v[k].znear; d[5] = v[k].zfar;
	}
	[self cmd:VKMTL_C_RE_VIEWPORTS data:&c size:8 + n * 48];
}
- (void)setScissorRect:(MTLScissorRect)r {
	uint64_t c[4] = { r.x, r.y, r.width, r.height };
	[self cmd:VKMTL_C_RE_SCISSOR data:c size:sizeof(c)];
}
- (void)setScissorRects:(const MTLScissorRect*)r count:(NSUInteger)n {
	if (n == 1) { [self setScissorRect:r[0]]; return; }
	if (!n || n > 16) return;
	struct { uint32_t n, pad; uint64_t r[16][4]; } c = { (uint32_t)n, 0 };
	for (NSUInteger k = 0; k < n; k++) { c.r[k][0] = r[k].x; c.r[k][1] = r[k].y; c.r[k][2] = r[k].width; c.r[k][3] = r[k].height; }
	[self cmd:VKMTL_C_RE_SCISSORS data:&c size:8 + n * 32];
}
- (void)setCullMode:(MTLCullMode)m { uint32_t c[2] = { (uint32_t)m, 0 }; [self cmd:VKMTL_C_RE_CULL data:c size:8]; }
- (void)setFrontFacingWinding:(MTLWinding)w { uint32_t c[2] = { (uint32_t)w, 0 }; [self cmd:VKMTL_C_RE_WINDING data:c size:8]; }
- (void)setTriangleFillMode:(MTLTriangleFillMode)m { uint32_t c[2] = { (uint32_t)m, 0 }; [self cmd:VKMTL_C_RE_FILL data:c size:8]; }
- (void)setDepthClipMode:(MTLDepthClipMode)m { uint32_t c[2] = { (uint32_t)m, 0 }; [self cmd:VKMTL_C_RE_DEPTH_CLIP data:c size:8]; }
- (void)setDepthBias:(float)b slopeScale:(float)s clamp:(float)cl {
	struct { float b, s, cl; uint32_t pad; } c = { b, s, cl, 0 };
	[self cmd:VKMTL_C_RE_DEPTH_BIAS data:&c size:sizeof(c)];
}
- (void)setStencilFrontReferenceValue:(uint32_t)f backReferenceValue:(uint32_t)b {
	uint32_t c[2] = { f, b };
	[self cmd:VKMTL_C_RE_STENCIL_REF data:c size:8];
}
- (void)setStencilReferenceValue:(uint32_t)v { [self setStencilFrontReferenceValue:v backReferenceValue:v]; }
- (void)setBlendColorRed:(float)r green:(float)g blue:(float)b alpha:(float)a {
	float c[4] = { r, g, b, a };
	[self cmd:VKMTL_C_RE_BLEND_COLOR data:c size:sizeof(c)];
}
- (void)setDepthStencilState:(id<MTLDepthStencilState>)d {
	uint64_t c = vid(d);
	[_cb keep:d];
	[self cmd:VKMTL_C_RE_DSS data:&c size:8];
}
- (void)setVisibilityResultMode:(MTLVisibilityResultMode)m offset:(NSUInteger)o {
	if (m == MTLVisibilityResultModeDisabled || !_vis) return;
	if (!_visOffsets) _visOffsets = [[NSMutableIndexSet alloc] init];
	[_visOffsets addIndex:o];
}
- (void)setVertexAmplificationCount:(NSUInteger)n viewMappings:(const MTLVertexAmplificationViewMapping*)v { (void)n; (void)v; }
- (void)setTriangleFillMode:(MTLTriangleFillMode)m stages:(NSUInteger)s { (void)s; [self setTriangleFillMode:m]; }
- (void)textureBarrier {}
- (void)memoryBarrierWithScope:(MTLBarrierScope)s afterStages:(MTLRenderStages)a beforeStages:(MTLRenderStages)b { (void)s; (void)a; (void)b; }
- (void)memoryBarrierWithResources:(const id<MTLResource> __unsafe_unretained*)r count:(NSUInteger)n afterStages:(MTLRenderStages)a beforeStages:(MTLRenderStages)b {
	(void)r; (void)n; (void)a; (void)b; }
- (void)useResource:(id<MTLResource>)r usage:(MTLResourceUsage)u {
	if (!r) return;
	struct { uint64_t id; uint32_t usage, isTex; } c = { vid(r), (uint32_t)u, [(id)r isKindOfClass:[VKMTLTexture class]] };
	[_cb keep:r];
	[self cmd:VKMTL_C_RE_USE data:&c size:sizeof(c)];
}
- (void)useResource:(id<MTLResource>)r usage:(MTLResourceUsage)u stages:(MTLRenderStages)s { (void)s; [self useResource:r usage:u]; }
- (void)useResources:(const id<MTLResource> __unsafe_unretained*)rs count:(NSUInteger)n usage:(MTLResourceUsage)u {
	for (NSUInteger k = 0; k < n; k++) [self useResource:rs[k] usage:u];
}
- (void)useResources:(const id<MTLResource> __unsafe_unretained*)rs count:(NSUInteger)n usage:(MTLResourceUsage)u stages:(MTLRenderStages)s {
	(void)s; [self useResources:rs count:n usage:u];
}
- (void)useHeap:(id<MTLHeap>)h { (void)h; VKLOG("useHeap: heaps are not implemented"); }
- (void)useHeap:(id<MTLHeap>)h stages:(MTLRenderStages)s { (void)h; (void)s; VKLOG("useHeap: heaps are not implemented"); }
// draws
- (void)drawPrimitives:(MTLPrimitiveType)t vertexStart:(NSUInteger)s vertexCount:(NSUInteger)n instanceCount:(NSUInteger)i baseInstance:(NSUInteger)bi {
	uint32_t c[6] = { (uint32_t)t, (uint32_t)s, (uint32_t)n, (uint32_t)i, (uint32_t)bi, 0 };
	[self cmd:VKMTL_C_RE_DRAW data:c size:sizeof(c)];
}
- (void)drawPrimitives:(MTLPrimitiveType)t vertexStart:(NSUInteger)s vertexCount:(NSUInteger)n instanceCount:(NSUInteger)i {
	[self drawPrimitives:t vertexStart:s vertexCount:n instanceCount:i baseInstance:0];
}
- (void)drawPrimitives:(MTLPrimitiveType)t vertexStart:(NSUInteger)s vertexCount:(NSUInteger)n {
	[self drawPrimitives:t vertexStart:s vertexCount:n instanceCount:1 baseInstance:0];
}
- (void)drawIndexedPrimitives:(MTLPrimitiveType)t indexCount:(NSUInteger)n indexType:(MTLIndexType)it indexBuffer:(id<MTLBuffer>)b
	indexBufferOffset:(NSUInteger)o instanceCount:(NSUInteger)i baseVertex:(NSInteger)bv baseInstance:(NSUInteger)bi {
	struct { uint32_t t, n, it, i; uint64_t b, o; int32_t bv; uint32_t bi; } c = { (uint32_t)t, (uint32_t)n, (uint32_t)it, (uint32_t)i, vid(b), o, (int32_t)bv, (uint32_t)bi };
	[_cb keep:b];
	[self cmd:VKMTL_C_RE_DRAW_INDEXED data:&c size:sizeof(c)];
}
- (void)drawIndexedPrimitives:(MTLPrimitiveType)t indexCount:(NSUInteger)n indexType:(MTLIndexType)it indexBuffer:(id<MTLBuffer>)b
	indexBufferOffset:(NSUInteger)o instanceCount:(NSUInteger)i {
	[self drawIndexedPrimitives:t indexCount:n indexType:it indexBuffer:b indexBufferOffset:o instanceCount:i baseVertex:0 baseInstance:0];
}
- (void)drawIndexedPrimitives:(MTLPrimitiveType)t indexCount:(NSUInteger)n indexType:(MTLIndexType)it indexBuffer:(id<MTLBuffer>)b indexBufferOffset:(NSUInteger)o {
	[self drawIndexedPrimitives:t indexCount:n indexType:it indexBuffer:b indexBufferOffset:o instanceCount:1 baseVertex:0 baseInstance:0];
}
// Platforms 1: indirect draws (watchOS face rendering uses both); the arguments stay in the buffer for mtlvk to read
- (void)drawPrimitives:(MTLPrimitiveType)t indirectBuffer:(id<MTLBuffer>)ib indirectBufferOffset:(NSUInteger)io {
	struct { uint32_t t, pad; uint64_t ib, io; } c = { (uint32_t)t, 0, vid(ib), io };
	[_cb keep:ib];
	[self cmd:VKMTL_C_RE_DRAW_INDIRECT data:&c size:sizeof(c)];
}
- (void)drawIndexedPrimitives:(MTLPrimitiveType)t indexType:(MTLIndexType)it indexBuffer:(id<MTLBuffer>)b indexBufferOffset:(NSUInteger)o
	indirectBuffer:(id<MTLBuffer>)ib indirectBufferOffset:(NSUInteger)io {
	struct { uint32_t t, it; uint64_t b, o, ib, io; } c = { (uint32_t)t, (uint32_t)it, vid(b), o, vid(ib), io };
	[_cb keep:b];
	[_cb keep:ib];
	[self cmd:VKMTL_C_RE_DRAW_INDEXED_INDIRECT data:&c size:sizeof(c)];
}
@end

// x86Sim: implicit IOSurface GPU sync (see host/iosurfaced: a Lock without kIOSurfaceLockAvoidSync waits until the
// surface's count is 0). Every committed command buffer counts once for each IOSurface whose texture it uses, until
// mtlvk reports it done: then a CPU reader in any process sees what the GPU wrote, as with Apple's driver.
static _Atomic uint32_t* vk_pending(void) {
	static _Atomic(uintptr_t) table;
	uintptr_t cached = atomic_load_explicit(&table, memory_order_acquire);
	if (cached) return (_Atomic uint32_t*)cached;
	static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
	static int logged;
	pthread_mutex_lock(&lock);
	cached = atomic_load_explicit(&table, memory_order_relaxed);
	if (!cached) {
		size_t bytes = IOSURF_PENDING_N * sizeof(uint32_t);
		int fd = open(IOSURF_PENDING_PATH, O_RDWR);
		if (fd < 0) {
			if (!logged) {
				VKLOG("%s: %s: waiting for implicit IOSurface sync table", IOSURF_PENDING_PATH, strerror(errno));
				logged = 1;
			}
		} else {
			struct stat st;
			void* m = (!fstat(fd, &st) && (uint64_t)st.st_size >= bytes)
				? mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)
				: MAP_FAILED;
			close(fd);
			if (m != MAP_FAILED) {
				cached = (uintptr_t)m;
				atomic_store_explicit(&table, cached, memory_order_release);
			}
		}
	}
	pthread_mutex_unlock(&lock);
	return (_Atomic uint32_t*)cached;
}

@implementation VKMTLCommandBuffer
- (instancetype)initWithQueue:(VKMTLCommandQueue*)q retained:(BOOL)retained {
	self = [super init];
	_vkid = vk_new_id();
	_queue = [q retain];
	_retained = retained;
	_status = MTLCommandBufferStatusNotEnqueued;
	if (q) _cmds = [q vkTakeCmds];
	// _scheduled and _completed are allocated lazily when a handler is registered.
	_keep = [[NSMutableArray alloc] init];
	pthread_mutex_init(&_lock, NULL);
	pthread_cond_init(&_cond, NULL);
	return self;
}
- (void)dealloc {
	if (atomic_load_explicit(&_enqueued, memory_order_acquire)) [_queue vkRemove:self];   // enqueued and never committed: don't hold up the ones after it
	[self vkReleaseSurfaces];   // guarantee gPending is never leaked if deallocated without finishWithStatus:
	if (_cmds.p) {
		if (_queue) [_queue vkPutCmds:&_cmds];
		else free(_cmds.p);
	}
	if (_pushedBufs && _pushedBufs != _pushedInline) free(_pushedBufs);
	[_queue release]; [_scheduled release]; [_completed release]; [_keep release]; [_pullCopied release]; [_drawables release]; [_error release];
	pthread_mutex_destroy(&_lock); pthread_cond_destroy(&_cond);
	[super dealloc];
}
// x86Sim: an object bound again (the pass's pipeline and buffers at every draw, ...) is in _keep already: added once, not
// retained and released again for each bind, and walked once by -vkSend. Every pointer in _kept is retained by _keep
// until -finishWithStatus: empties both, so none is freed (and its address reused) while it is there.
- (void)keep:(id)o { if (o && !wb_recent_note(&_kept, (const void*)o)) [_keep addObject:o]; }
// x86Sim: {u32 kind, u32 size, prefix, body} reserved once at the end of the list and filled in place
- (void)addCommand:(uint32_t)kind prefix:(const void*)p size:(uint32_t)pn body:(const void*)d length:(size_t)n {
	if (_openPass) [self vkDetachPass];
	if (wb_cmd(&_cmds, kind, p, pn, d, n) < 0) { VKLOG("command %u: %zu bytes do not fit a command", kind, n); return; }
	_count++;
}
- (void)addCommand:(uint32_t)kind data:(const void*)d size:(uint32_t)n { [self addCommand:kind prefix:d size:n body:NULL length:0]; }
- (void)appendCommands:(const void*)d size:(size_t)n count:(uint32_t)count {
	if (_openPass) [self vkDetachPass];
	if (n) wb_put(&_cmds, d, n);
	_count += count;
}
// x86Sim: render encoder e begins: its C_RENDER_PASS is reserved at the end of the list and its commands follow it in
// place (VKMTLRenderCommandEncoder). NO when this command buffer is committed already (Metal forbids it): the encoder
// keeps a list of its own, which goes nowhere, as before.
- (BOOL)vkOpenPass:(VKMTLRenderCommandEncoder*)e pass:(const vkmtl_pass*)p {
	if (_status >= MTLCommandBufferStatusCommitted) return NO;
	if (_openPass) [self vkDetachPass];
	_openAt = wb_pass_open(&_cmds, &_count, p, (uint32_t)sizeof(*p));
	_openPass = e;
	return YES;
}
// e's endEncoding: its final pass (the store actions set late) over the reservation, and RE_END
- (void)vkClosePass:(VKMTLRenderCommandEncoder*)e pass:(const vkmtl_pass*)p {
	if (_openPass != e) return;
	wb_pass_patch(&_cmds, _openAt, p, (uint32_t)sizeof(*p));
	_openPass = nil;
	[self addCommand:VKMTL_C_RE_END data:NULL size:0];
}
// Something else reached the list before the open pass's endEncoding (another encoder's or this command buffer's
// command, its commit): the pass's commands go to the encoder's own list, which its endEncoding sends as before
- (void)vkDetachPass {
	VKMTLRenderCommandEncoder* e = _openPass;
	if (!e) return;
	_openPass = nil;
	e->_inPlace = NO;
	wb_pass_detach(&_cmds, &_count, _openAt, (uint32_t)sizeof(vkmtl_pass), &e->_rc, &e->_rcount);
}
// The open pass's encoder was released without endEncoding: none of it is sent
- (void)vkDropPass:(VKMTLRenderCommandEncoder*)e {
	if (_openPass != e) return;
	_openPass = nil;
	wb_pass_detach(&_cmds, &_count, _openAt, (uint32_t)sizeof(vkmtl_pass), NULL, NULL);
}
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (id<MTLCommandQueue>)commandQueue { return (id<MTLCommandQueue>)_queue; }
- (BOOL)retainedReferences { return _retained; }
- (MTLCommandBufferErrorOption)errorOptions { return MTLCommandBufferErrorOptionNone; }
- (NSUInteger)protectionOptions { return _protectionOptions; }
- (void)setProtectionOptions:(NSUInteger)o { _protectionOptions = o; }
- (MTLCommandBufferStatus)status { return _status; }
- (NSError*)error { return _error; }
- (CFTimeInterval)GPUStartTime { return _start; }
- (CFTimeInterval)GPUEndTime { return _end; }
- (CFTimeInterval)kernelStartTime { return _start; }
- (CFTimeInterval)kernelEndTime { return _end; }
- (id<MTLLogContainer>)logs { return nil; }
- (void)pushDebugGroup:(NSString*)s { (void)s; }
- (void)popDebugGroup {}
- (id<MTLBlitCommandEncoder>)blitCommandEncoder {
	VKMTLBlitCommandEncoder* e = [[VKMTLBlitCommandEncoder alloc] init];
	e->_cb = [self retain];
	return [(id<MTLBlitCommandEncoder>)e autorelease];
}
- (id<MTLBlitCommandEncoder>)blitCommandEncoderWithDescriptor:(MTLBlitPassDescriptor*)d { (void)d; return [self blitCommandEncoder]; }
- (id<MTLRenderCommandEncoder>)renderCommandEncoderWithDescriptor:(MTLRenderPassDescriptor*)d {
	return [(id<MTLRenderCommandEncoder>)[[VKMTLRenderCommandEncoder alloc] initWithPass:d cb:self] autorelease];
}
- (id<MTLComputeCommandEncoder>)computeCommandEncoderWithDispatchType:(MTLDispatchType)t {
	return [(id<MTLComputeCommandEncoder>)[[VKMTLComputeCommandEncoder alloc] initWithCB:self type:t] autorelease];
}
- (id<MTLComputeCommandEncoder>)computeCommandEncoder { return [self computeCommandEncoderWithDispatchType:MTLDispatchTypeSerial]; }
- (id<MTLComputeCommandEncoder>)computeCommandEncoderWithDescriptor:(MTLComputePassDescriptor*)d {
	return [self computeCommandEncoderWithDispatchType:d ? d.dispatchType : MTLDispatchTypeSerial];
}
- (void)encodeSignalEvent:(id<MTLEvent>)e value:(uint64_t)v {
	uint64_t c[2] = { vid(e), v };
	_hasSignal = YES;
	[self keep:e];
	[self addCommand:VKMTL_C_SIGNAL data:c size:sizeof(c)];
}
- (void)encodeWaitForEvent:(id<MTLEvent>)e value:(uint64_t)v {
	uint64_t c[2] = { vid(e), v };
	_hasWait = YES;
	[self keep:e];
	[self addCommand:VKMTL_C_WAIT data:c size:sizeof(c)];
}
// Apple MTLCommandBufferSPI declares timeout:(unsigned int) in milliseconds (32-bit w4 under AAPCS64;
// using uint64_t left upper 32 bits garbage, darwinkit#98). 0 or UINT32_MAX means unbounded.
- (void)encodeWaitForEvent:(id<MTLEvent>)e value:(uint64_t)v timeout:(uint32_t)t {
	if (t == 0u || t == UINT32_MAX) {
		[self encodeWaitForEvent:e value:v];
		return;
	}
	uint64_t c[3] = { vid(e), v, (uint64_t)t };
	_hasWait = YES;
	[self keep:e];
	[self addCommand:VKMTL_C_WAIT data:c size:sizeof(c)];
}
- (void)presentDrawable:(id<MTLDrawable>)d {
	if (!d) return;
	@synchronized (self) {
		if (!_drawables) _drawables = [[NSMutableArray alloc] init];
		[_drawables addObject:d];
	}
}
- (void)presentDrawable:(id<MTLDrawable>)d atTime:(CFTimeInterval)t { (void)t; [self presentDrawable:d]; }
- (void)presentDrawable:(id<MTLDrawable>)d afterMinimumDuration:(CFTimeInterval)dur { (void)dur; [self presentDrawable:d]; }
- (NSArray*)vkTakeDrawables {
	NSArray* out = nil;
	@synchronized (self) {
		out = _drawables;
		_drawables = nil;
	}
	return out;
}
- (void)addScheduledHandler:(MTLCommandBufferHandler)b {
	if (!b) return;
	BOOL now = NO;
	@synchronized (self) {
		if (_status >= MTLCommandBufferStatusScheduled) now = YES;
		else {
			if (!_scheduled) _scheduled = [[NSMutableArray alloc] init];
			[_scheduled addObject:[[b copy] autorelease]];
		}
	}
	if (now) b((id<MTLCommandBuffer>)self);
}
- (void)addCompletedHandler:(MTLCommandBufferHandler)b {
	if (!b) return;
	BOOL now = NO;
	@synchronized (self) {
		if (_status >= MTLCommandBufferStatusCompleted) now = YES;
		else {
			if (!_completed) _completed = [[NSMutableArray alloc] init];
			[_completed addObject:[[b copy] autorelease]];
		}
	}
	if (now) b((id<MTLCommandBuffer>)self);
}
- (void)enqueue {
	[_queue vkEnqueue:self];
	if (_status < MTLCommandBufferStatusEnqueued) _status = MTLCommandBufferStatusEnqueued;
}
- (void)commitAndHold { [self commit]; }
- (void)commitWithOptions:(NSDictionary*)opts { (void)opts; [self commit]; }
- (void)commitAndWaitUntilCompleted { [self commit]; [self waitUntilCompleted]; }
- (void)commitAndWaitUntilScheduled { [self commit]; [self waitUntilScheduled]; }
- (void)vkFireScheduled {
	NSArray* sched = nil;
	@synchronized (self) {
		pthread_mutex_lock(&_lock);
		if (_status < MTLCommandBufferStatusScheduled) _status = MTLCommandBufferStatusScheduled;
		pthread_cond_broadcast(&_cond);
		pthread_mutex_unlock(&_lock);
		sched = _scheduled;
		_scheduled = nil;
	}
	for (MTLCommandBufferHandler h in sched) h((id<MTLCommandBuffer>)self);
	[sched release];
}
- (void)commit {
	pthread_mutex_lock(&_lock);
	if (_committed || _status >= MTLCommandBufferStatusCommitted) {
		pthread_mutex_unlock(&_lock);
		VKLOG("command buffer committed twice");
		return;
	}
	_committed = YES;
	_status = MTLCommandBufferStatusCommitted;
	pthread_mutex_unlock(&_lock);
	// x86Sim: a render encoder not ended yet is not sent (it was in a list of its own until its endEncoding)
	if (_openPass) [self vkDetachPass];
	// #309/#343: count IOSurfaces at commit time (before enqueue wait / vkSend) so a concurrent CPU
	// reader's IOSurfaceLock cannot observe the surface before GPU work is tracked. Must precede
	// inserting into g_inflight so vk_wake_all_inflight never races with _surfs initialization.
	[self vkCountSurfaces];
	pthread_mutex_lock(&g_inflight_lock);
	if (!g_inflight) g_inflight = [[NSMutableDictionary alloc] init];
	g_inflight[@(_vkid)] = self;
	pthread_mutex_unlock(&g_inflight_lock);
	// x86Sim: to mtlvk in enqueue order, not commit order. Atomically ensure self is in _queue's FIFO
	// (re-enqueuing if HOL watchdog evicted it) and mark _ready = YES under one _olock acquisition so
	// vkHolWatchdogTick can never orphan a committed CB between enqueue and _ready = YES.
	if ([_queue vkCommitEnqueue:self]) {
		[_queue vkFlush];
	}
}
static void vk_prepare_copied_sync(VKMTLCommandBuffer* cb) {
	if (atomic_load_explicit(&g_copied_count, memory_order_relaxed) == 0) return;
	@autoreleasepool {
		NSMutableArray* cands = [[NSMutableArray alloc] init];
		vk_sync_entry* entries = NULL;
		uint8_t* exposedOnly = NULL;
		size_t nentries = 0, cap_entries = 0;
		vk_tex_backing* texs = NULL;
		size_t ntexs = 0, cap_texs = 0;
		vk_pipe_write_mask* pipes = NULL;
		size_t npipes = 0, cap_pipes = 0;

		NSArray* exposed = nil;
		pthread_mutex_lock(&g_copied_lock);
		if (g_exposedCopied) exposed = [[g_exposedCopied allObjects] retain];
		pthread_mutex_unlock(&g_copied_lock);

		// Add every exposed _copied buffer first (conservatively pre-marked READ | WRITE).
		for (VKMTLBuffer* b in exposed) {
			if (!b->_copied || !b->_vkid) continue;
			size_t i = 0;
			for (; i < nentries && entries[i].id != b->_vkid; i++) {}
			if (i < nentries) {
				entries[i].flags |= (uint8_t)(VK_SYNC_READ | VK_SYNC_WRITE);
				continue;
			}
			if (nentries == cap_entries) {
				cap_entries = cap_entries ? cap_entries * 2u : 8u;
				entries = realloc(entries, cap_entries * sizeof(*entries));
				exposedOnly = realloc(exposedOnly, cap_entries * sizeof(*exposedOnly));
				if (!entries || !exposedOnly) abort();
			}
			entries[nentries] = (vk_sync_entry){ b->_vkid, (uint8_t)(VK_SYNC_READ | VK_SYNC_WRITE) };
			exposedOnly[nentries] = 1u;
			nentries++;
			[cands addObject:b];
		}
		[exposed release];

		// Collect _copied buffers referenced directly or through buffer-backed textures in cb->_keep.
		for (id o in cb->_keep) {
			VKMTLBuffer* b = nil;
			if ([o isKindOfClass:[VKMTLBuffer class]]) {
				b = (VKMTLBuffer*)o;
			} else if ([o isKindOfClass:[VKMTLRenderPipelineState class]]) {
				VKMTLRenderPipelineState* p = (VKMTLRenderPipelineState*)o;
				if (p->_vkid) {
					size_t pi = 0;
					for (; pi < npipes && pipes[pi].pipe_id != p->_vkid; pi++) {}
					if (pi == npipes) {
						if (npipes == cap_pipes) {
							cap_pipes = cap_pipes ? cap_pipes * 2u : 8u;
							pipes = realloc(pipes, cap_pipes * sizeof(*pipes));
							if (!pipes) abort();
						}
						pipes[npipes++] = (vk_pipe_write_mask){
							p->_vkid, p->_vtxWriteMask, p->_fragWriteMask, 0u, p->_writesUnbound
						};
					}
				}
				continue;
			} else if ([o isKindOfClass:[VKMTLComputePipelineState class]]) {
				VKMTLComputePipelineState* p = (VKMTLComputePipelineState*)o;
				if (p->_vkid) {
					size_t pi = 0;
					for (; pi < npipes && pipes[pi].pipe_id != p->_vkid; pi++) {}
					if (pi == npipes) {
						if (npipes == cap_pipes) {
							cap_pipes = cap_pipes ? cap_pipes * 2u : 8u;
							pipes = realloc(pipes, cap_pipes * sizeof(*pipes));
							if (!pipes) abort();
						}
						pipes[npipes++] = (vk_pipe_write_mask){
							p->_vkid, 0u, 0u, p->_csWriteMask, p->_writesUnbound
						};
					}
				}
				continue;
			} else if ([o isKindOfClass:[VKMTLTexture class]]) {
				VKMTLTexture* t = (VKMTLTexture*)o;
				if (t->_vkid) {
					VKMTLBuffer* tb = (t->_buffer && [t->_buffer isKindOfClass:[VKMTLBuffer class]]) ? (VKMTLBuffer*)t->_buffer : nil;
					uint64_t bid = (tb && tb->_copied && tb->_vkid) ? tb->_vkid : 0u;
					if (bid) b = tb;
					size_t ti = 0;
					for (; ti < ntexs && texs[ti].tex_id != t->_vkid; ti++) {}
					if (ti == ntexs) {
						if (ntexs == cap_texs) {
							cap_texs = cap_texs ? cap_texs * 2u : 8u;
							texs = realloc(texs, cap_texs * sizeof(*texs));
							if (!texs) abort();
						}
						uint8_t writable = bid && (t->_usage == 0 || (t->_usage & MTLTextureUsageShaderWrite) != 0) ? 1u : 0u;
						uint8_t full_buf = 0u;
						if (bid && t->_iosurface != NULL && !t->_planar
							&& t->_bufOffset == 0 && t->_parent == nil && t->_mips <= 1 && t->_array <= 1 && t->_depth <= 1
							&& t->_bufBPR > 0 && t->_width > 0 && t->_height > 0) {
							uint64_t plane_bytes = (uint64_t)t->_bufBPR * (uint64_t)t->_height;
							if (plane_bytes <= (uint64_t)tb->_length && ((uint64_t)tb->_length - plane_bytes) <= 16384u) {
								full_buf = 1u;
							}
						}
						texs[ntexs++] = (vk_tex_backing){
							t->_vkid, bid, (uint32_t)t->_width, (uint32_t)t->_height, writable, full_buf
						};
					}
				}
			}
			if (!b || !b->_copied || !b->_vkid) continue;
			size_t i = 0;
			for (; i < nentries && entries[i].id != b->_vkid; i++) {}
			if (i < nentries) {
				exposedOnly[i] = 0u;
			} else {
				if (nentries == cap_entries) {
					cap_entries = cap_entries ? cap_entries * 2u : 8u;
					entries = realloc(entries, cap_entries * sizeof(*entries));
					exposedOnly = realloc(exposedOnly, cap_entries * sizeof(*exposedOnly));
					if (!entries || !exposedOnly) abort();
				}
				entries[nentries] = (vk_sync_entry){ b->_vkid, 0u };
				exposedOnly[nentries] = 0u;
				nentries++;
				[cands addObject:b];
			}
		}

		if (nentries > 0) {
			vk_scan_cb_sync_with_pipelines(cb->_cmds.p, cb->_cmds.n, cb->_count,
				entries, nentries, texs, ntexs, pipes, npipes,
				(g_server_caps & VKMTL_CAP_SHADER_WRITE_MASKS) != 0u);
			// Pass 1 (wait & push): wait for all in-flight GPU writes to any buffer we read or
			// partially overwrite BEFORE incrementing _pendingGpuWrites for this CB, preventing
			// cross-queue AB-BA deadlocks when two queues touch overlapping copied buffers.
			// Never wait on in-flight C_WAIT CBs (_pendingWaitWrites) when this CB encodes
			// C_SIGNAL or when `b` was only pulled in conservatively via g_exposedCopied, since
			// those waiting CBs cannot complete until a cross-queue signal CB is committed.
			for (size_t i = 0; i < nentries; i++) {
				VKMTLBuffer* b = cands[i];
				// Push ReadSet U (WriteSet \ FullOverwrite) U exposed: full-buffer Clear/DontCare render
				// targets overwrite every pixel on the GPU and skip redundant pre-CB BUF_WRITE uploads.
				if ((entries[i].flags & VK_SYNC_READ)
					|| ((entries[i].flags & VK_SYNC_WRITE) && !(entries[i].flags & VK_SYNC_FULL_OVERWRITE))) {
					BOOL skipPush = NO;
					pthread_mutex_lock(&g_copied_lock);
					if (exposedOnly[i] && b->_pendingWaitWrites > 0) {
						// Unrelated conservatively-exposed buffer pinned by a C_WAIT CB: do not block
						// or emit BUF_WRITE (which would also stall mtlvk's drain_in_flight_guest_cbs).
						skipPush = YES;
					} else {
						while (g_sock >= 0) {
							uint32_t blocking = (cb->_hasSignal || exposedOnly[i])
								? (b->_pendingGpuWrites > b->_pendingWaitWrites ? b->_pendingGpuWrites - b->_pendingWaitWrites : 0u)
								: b->_pendingGpuWrites;
							if (blocking == 0u) break;
							pthread_cond_wait(&g_copied_write_cond, &g_copied_lock);
						}
					}
					pthread_mutex_unlock(&g_copied_lock);
					if (!skipPush) [b pushToGPU];
				}
			}
			// Pass 2 (mark pull & pending GPU writes): immediately precedes VKMTL_CB_COMMIT.
			// Pull ONLY WriteSet U exposed on completion (skip synchronous BUF_READ for read-only buffers).
			if (g_sock >= 0) {
				pthread_mutex_lock(&g_copied_lock);
				for (size_t i = 0; i < nentries; i++) {
					if (entries[i].flags & VK_SYNC_WRITE) {
						VKMTLBuffer* b = cands[i];
						if (exposedOnly[i] && b->_pendingWaitWrites > 0 && cb->_hasSignal) continue;
						if (!cb->_pullCopied) cb->_pullCopied = [[NSMutableArray alloc] init];
						[cb->_pullCopied addObject:b];
						b->_pendingGpuWrites++;
						if (cb->_hasWait) b->_pendingWaitWrites++;
					}
				}
				pthread_mutex_unlock(&g_copied_lock);
			}
		}
		free(entries);
		free(exposedOnly);
		free(texs);
		free(pipes);
		[cands release];
	}
}

// implicit IOSurface sync: counts once for each IOSurface under a texture this command buffer uses,
// until vkReleaseSurfaces (called at commit: everything is encoded, #309/#343).
- (void)vkCountSurfaces {
	_Atomic uint32_t* pend = vk_pending();
	if (!pend) return;
	pthread_mutex_lock(&_lock);
	for (id o in _keep) {
		if (![o isKindOfClass:[VKMTLTexture class]]) continue;
		IOSurfaceRef sf = ((VKMTLTexture*)o)->_iosurface;
		if (!sf) continue;
		uint32_t sid = IOSurfaceGetID(sf), i;
		for (i = 0; i < _nsurfs && _surfs[i] != sid; i++) {}
		if (i < _nsurfs) continue;
		if (_nsurfs == 0) {
			_surfs = _surfsInline;
			_surfsCap = 8;
		} else if (_nsurfs == _surfsCap) {
			uint32_t newCap = _surfsCap * 2;
			uint32_t* grown = (_surfs == _surfsInline)
				? malloc(newCap * sizeof(uint32_t))
				: realloc(_surfs, newCap * sizeof(uint32_t));
			if (!grown) abort();
			if (_surfs == _surfsInline) memcpy(grown, _surfsInline, _nsurfs * sizeof(uint32_t));
			_surfs = grown;
			_surfsCap = newCap;
		}
		_surfs[_nsurfs++] = sid;
		atomic_fetch_add(&pend[sid % IOSURF_PENDING_N], 1);
	}
	pthread_mutex_unlock(&_lock);
}
// Idempotent saturating decrement of gPending for all tracked IOSurfaces (called from both
// -finishWithStatus: and -dealloc so gPending can never leak or underflow to UINT32_MAX, darwinkit#98).
- (void)vkReleaseSurfaces {
	if (atomic_exchange_explicit(&_surfsReleased, 1, memory_order_acq_rel) != 0) return;
	pthread_mutex_lock(&_lock);
	uint32_t* surfs = _surfs;
	uint32_t nsurfs = _nsurfs;
	_surfs = NULL;
	_nsurfs = 0;
	_surfsCap = 0;
	pthread_mutex_unlock(&_lock);
	_Atomic uint32_t* pend = nsurfs ? vk_pending() : NULL;
	for (uint32_t i = 0; pend && i < nsurfs; i++) {
		iosurf_shm_dec_sat(&pend[surfs[i] % IOSURF_PENDING_N]);
	}
	if (surfs && surfs != _surfsInline) free(surfs);
}
// to mtlvk (serialized by the queue's _flushing drain loop in enqueue order; _olock NOT held, _inSend == YES)
- (BOOL)vkSend {
	vk_prepare_copied_sync(self);
	struct { uint64_t queue, cb; uint32_t count, pad; } prefix = { _queue->_vkid, _vkid, _count, 0 };
	_Static_assert(sizeof(prefix) == 24, "CB_COMMIT prefix wire size");
	VKTRACE("commit cb %llu: %u commands, %zu bytes", _vkid, _count, _cmds.n);
	int send_rc = vk_send_parts(VKMTL_CB_COMMIT, 0, &prefix, sizeof(prefix), _cmds.p, _cmds.n, -1);
	// x86Sim: _cmds has been sent to mtlvk; return its backing storage to the queue pool immediately so the next CB
	// can reuse it while this CB is still in flight on the GPU.
	if (_cmds.p && _queue) [_queue vkPutCmds:&_cmds];
	pthread_mutex_lock(&_lock);
	_inSend = NO;
	BOOL aborted = _aborted;
	pthread_cond_broadcast(&_cond);
	pthread_mutex_unlock(&_lock);
	if (send_rc < 0 || aborted) {
		pthread_mutex_lock(&g_inflight_lock);
		VKMTLCommandBuffer* found = [g_inflight[@(_vkid)] retain];
		if (found) [g_inflight removeObjectForKey:@(_vkid)];
		pthread_mutex_unlock(&g_inflight_lock);
		// Finish exclusively if we removed self from g_inflight (send_rc < 0 before disconnect),
		// OR if vk_wake_all_inflight set _aborted while _inSend was YES and handed finish ownership to us.
		if (found || aborted) {
			@autoreleasepool {
				[self finishWithStatus:MTLCommandBufferStatusError error:MTLCommandBufferErrorInternal start:0 end:0];
			}
			[found release];
		}
		return NO;
	}
	return YES;
}
static void vk_cb_note_pushed(VKMTLCommandBuffer* cb, uint64_t buf_id) {
	pthread_mutex_lock(&cb->_lock);
	for (uint32_t i = 0; i < cb->_npushed; i++) {
		if (cb->_pushedBufs[i] == buf_id) {
			pthread_mutex_unlock(&cb->_lock);
			return;
		}
	}
	if (cb->_npushed == 0) {
		cb->_pushedBufs = cb->_pushedInline;
		cb->_pushedCap = 8;
	} else if (cb->_npushed == cb->_pushedCap) {
		uint32_t newCap = cb->_pushedCap * 2;
		uint64_t* grown = (cb->_pushedBufs == cb->_pushedInline)
			? malloc(newCap * sizeof(uint64_t))
			: realloc(cb->_pushedBufs, newCap * sizeof(uint64_t));
		if (!grown) abort();
		if (cb->_pushedBufs == cb->_pushedInline) memcpy(grown, cb->_pushedInline, cb->_npushed * sizeof(uint64_t));
		cb->_pushedBufs = grown;
		cb->_pushedCap = newCap;
	}
	cb->_pushedBufs[cb->_npushed++] = buf_id;
	pthread_mutex_unlock(&cb->_lock);
}

static BOOL vk_cb_was_pushed(VKMTLCommandBuffer* cb, uint64_t buf_id) {
	pthread_mutex_lock(&cb->_lock);
	BOOL found = NO;
	for (uint32_t i = 0; i < cb->_npushed; i++) {
		if (cb->_pushedBufs[i] == buf_id) { found = YES; break; }
	}
	pthread_mutex_unlock(&cb->_lock);
	return found;
}

static void vk_buf_data(uint64_t cb_id, uint64_t buf_id, uint64_t off, uint64_t len, const void* bytes) {
	int applied = 0;
	pthread_mutex_lock(&g_copied_lock);
	VKMTLBuffer* b = vk_copied_find_locked(buf_id);
	if (b && b->_contents && off <= (uint64_t)b->_length && len <= (uint64_t)b->_length - off) {
		if (len > 0 && bytes) memcpy((char*)b->_contents + off, bytes, (size_t)len);
		applied = 1;
	}
	pthread_mutex_unlock(&g_copied_lock);
	if (applied) {
		pthread_mutex_lock(&g_inflight_lock);
		VKMTLCommandBuffer* cb = g_inflight[@(cb_id)];
		if (cb) vk_cb_note_pushed(cb, buf_id);
		pthread_mutex_unlock(&g_inflight_lock);
	}
}

- (void)finishWithStatus:(uint32_t)st error:(uint32_t)er start:(double)t0 end:(double)t1 {
	NSArray* pull = _pullCopied;
	_pullCopied = nil;
	BOOL skipPull = (g_sock < 0) || (st != MTLCommandBufferStatusCompleted);
	for (VKMTLBuffer* b in pull) {
		if (!skipPull && (st != MTLCommandBufferStatusCompleted || !vk_cb_was_pushed(self, b->_vkid))) {
			[b pullFromGPU];
		}
		pthread_mutex_lock(&g_copied_lock);
		if (b->_pendingGpuWrites > 0) b->_pendingGpuWrites--;
		if (_hasWait && b->_pendingWaitWrites > 0) b->_pendingWaitWrites--;
		pthread_cond_broadcast(&g_copied_write_cond);
		pthread_mutex_unlock(&g_copied_lock);
	}
	[pull release];
	if (_pushedBufs && _pushedBufs != _pushedInline) free(_pushedBufs);
	_pushedBufs = NULL; _npushed = 0; _pushedCap = 0;
	// Release implicit IOSurface GPU counts BEFORE setting _status = Completed so a concurrent
	// waitUntilCompleted or addCompletedHandler: never observes Completed while gPending[sid] > 0.
	[self vkReleaseSurfaces];
	NSArray* done = nil;
	NSArray* drawables = nil;
	@synchronized (self) {
		_start = t0; _end = t1;
		if (st != MTLCommandBufferStatusCompleted) {
			_error = [[NSError alloc] initWithDomain:MTLCommandBufferErrorDomain code:er ?: MTLCommandBufferErrorInternal userInfo:nil];
			VKLOG("command buffer %llu failed (status %u error %u)", _vkid, st, er);
		}
		done = _completed;
		_completed = nil;
		drawables = _drawables;
		_drawables = nil;
		pthread_mutex_lock(&_lock);
		_status = st;
		pthread_cond_broadcast(&_cond);
		pthread_mutex_unlock(&_lock);
	}
	// Wake MTLSharedEventListeners immediately on g_internal_completion_queue so user handlers
	// waiting on a listener callback from g_completion_queue can never deadlock.
	vk_check_all_listeners();
	if (done.count || drawables.count) {
		// Dispatch user completion handlers & drawable presents off g_internal_completion_queue so a
		// user handler committing a new CB (or calling waitUntilCompleted) can never self-deadlock
		// internal _pendingGpuWrites / status bookkeeping for other command buffers.
		dispatch_queue_t cq = g_completion_queue;
		if (_queue) {
			pthread_mutex_lock(&_queue->_cqlock);
			if (_queue->_completionQueue) cq = _queue->_completionQueue;
			if (cq) dispatch_retain(cq);
			pthread_mutex_unlock(&_queue->_cqlock);
		} else if (cq) {
			dispatch_retain(cq);
		}
		if (cq) {
			dispatch_async(cq, ^{
				@autoreleasepool {
					for (MTLCommandBufferHandler h in done) h((id<MTLCommandBuffer>)self);
					for (id<MTLDrawable> d in drawables) [d present];
					wb_recent_clear(&_kept);  // before _keep lets go of the objects it points to
					[_keep removeAllObjects];
					vk_check_all_listeners();
				}
			});
			[done release];
			[drawables release];
			dispatch_release(cq);
			return;
		}
	}
	for (MTLCommandBufferHandler h in done) h((id<MTLCommandBuffer>)self);
	[done release];
	for (id<MTLDrawable> d in drawables) [d present];
	[drawables release];
	wb_recent_clear(&_kept);  // before _keep lets go of the objects it points to
	[_keep removeAllObjects];
	vk_check_all_listeners();
}
- (void)waitUntilScheduled {
	pthread_mutex_lock(&_lock);
	while (_status < MTLCommandBufferStatusScheduled && g_sock >= 0) pthread_cond_wait(&_cond, &_lock);
	pthread_mutex_unlock(&_lock);
}
- (void)waitUntilCompleted {
	pthread_mutex_lock(&_lock);
	while (_status < MTLCommandBufferStatusCompleted && g_sock >= 0) pthread_cond_wait(&_cond, &_lock);
	pthread_mutex_unlock(&_lock);
}
@end

static void vk_wake_all_inflight(void) {
	vk_event_notify_waiters();
	@autoreleasepool {
		// Unblock any thread waiting inside vk_prepare_copied_sync immediately once g_sock == -1.
		pthread_mutex_lock(&g_copied_lock);
		pthread_cond_broadcast(&g_copied_write_cond);
		pthread_mutex_unlock(&g_copied_lock);

		pthread_mutex_lock(&g_inflight_lock);
		NSArray* cbs = g_inflight ? [[g_inflight allValues] copy] : nil;
		[g_inflight removeAllObjects];
		pthread_mutex_unlock(&g_inflight_lock);
		for (VKMTLCommandBuffer* cb in cbs) {
			pthread_mutex_lock(&cb->_lock);
			cb->_aborted = YES;
			BOOL inSend = cb->_inSend;
			pthread_cond_broadcast(&cb->_cond);
			pthread_mutex_unlock(&cb->_lock);
			// Unlink unconditionally after setting _aborted (and while cbs retains cb) so a
			// concurrent vkCommitEnqueue: can never leave an unretained CB on _ohead.
			if (cb->_queue) [cb->_queue vkUnlink:cb];
			// If vkFlush is actively running vkFireScheduled/vkSend on cb, leave finishWithStatus:
			// to vkSend's exit path so we never race with _keep enumeration, _pullCopied, or scheduled order.
			if (!inSend) {
				[cb vkFireScheduled];
				[cb finishWithStatus:MTLCommandBufferStatusError error:MTLCommandBufferErrorInternal start:0 end:0];
			}
		}
		[cbs release];
		pthread_mutex_lock(&g_copied_lock);
		pthread_cond_broadcast(&g_copied_write_cond);
		pthread_mutex_unlock(&g_copied_lock);
	}
}

static void vk_cb_done(uint64_t cbid, uint32_t status, uint32_t error, double start, double end) {
	pthread_mutex_lock(&g_inflight_lock);
	VKMTLCommandBuffer* cb = [g_inflight[@(cbid)] retain];
	[g_inflight removeObjectForKey:@(cbid)];
	pthread_mutex_unlock(&g_inflight_lock);
	if (!cb) { VKLOG("completion for unknown command buffer %llu", cbid); return; }
	VKTRACE("cb %llu done: status %u", cbid, status);
	dispatch_queue_t iq = g_internal_completion_queue ?: g_completion_queue;
	if (iq) {
		dispatch_retain(iq);
		dispatch_async(iq, ^{
			@autoreleasepool { [cb finishWithStatus:status error:error start:start end:end]; }
			[cb release];
		});
		dispatch_release(iq);
	} else {
		@autoreleasepool { [cb finishWithStatus:status error:error start:start end:end]; }
		[cb release];
	}
}

// Shared zeroing-weak HOL watchdog registry for VKMTLCommandQueue (darwinkit#98).
// Armed only while at least one queue has a committed CB blocked behind an uncommitted head.
static NSHashTable* g_hol_queues;
static pthread_mutex_t g_hol_lock = PTHREAD_MUTEX_INITIALIZER;
static dispatch_source_t g_hol_timer;
static BOOL g_hol_timer_armed;

static uint64_t vk_get_hol_timeout_ns(void) {
	static uint64_t cached = 0;
	static dispatch_once_t once;
	dispatch_once(&once, ^{ cached = vk_parse_hol_timeout_ns(getenv("X86SIM_VKMTL_HOL_TIMEOUT_MS")); });
	return cached;
}

static void vk_hol_timer_tick(void) {
	pthread_mutex_lock(&g_hol_lock);
	NSArray* qs = g_hol_queues ? [[g_hol_queues allObjects] retain] : nil;
	if (!qs.count && g_hol_timer_armed && g_hol_timer) {
		dispatch_source_set_timer(g_hol_timer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
		g_hol_timer_armed = NO;
	}
	pthread_mutex_unlock(&g_hol_lock);
	for (VKMTLCommandQueue* q in qs) {
		@autoreleasepool { [q vkHolWatchdogTick]; }
	}
	[qs release];
}

static void vk_hol_queue_update(VKMTLCommandQueue* q, BOOL needsHol) {
	if (!q) return;
	pthread_mutex_lock(&g_hol_lock);
	if (needsHol) {
		if (!g_hol_queues) g_hol_queues = [[NSHashTable hashTableWithOptions:NSPointerFunctionsWeakMemory | NSPointerFunctionsObjectPointerPersonality] retain];
		[g_hol_queues addObject:q];
		if (!g_hol_timer) {
			g_hol_timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
				dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0));
			dispatch_source_set_event_handler(g_hol_timer, ^{ vk_hol_timer_tick(); });
			dispatch_resume(g_hol_timer);
		}
		if (!g_hol_timer_armed) {
			dispatch_source_set_timer(g_hol_timer, dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC),
				100 * NSEC_PER_MSEC, 20 * NSEC_PER_MSEC);
			g_hol_timer_armed = YES;
		}
	} else if (g_hol_queues) {
		[g_hol_queues removeObject:q];
		if (g_hol_queues.count == 0 && g_hol_timer_armed && g_hol_timer) {
			dispatch_source_set_timer(g_hol_timer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
			g_hol_timer_armed = NO;
		}
	}
	pthread_mutex_unlock(&g_hol_lock);
}

@implementation VKMTLCommandQueue
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (id<MTLCommandBuffer>)commandBuffer {
	return [(id<MTLCommandBuffer>)[[VKMTLCommandBuffer alloc] initWithQueue:self retained:YES] autorelease];
}
- (id<MTLCommandBuffer>)commandBufferWithUnretainedReferences {
	return [(id<MTLCommandBuffer>)[[VKMTLCommandBuffer alloc] initWithQueue:self retained:NO] autorelease];
}
- (id<MTLCommandBuffer>)commandBufferWithDescriptor:(MTLCommandBufferDescriptor*)d {
	return [(id<MTLCommandBuffer>)[[VKMTLCommandBuffer alloc] initWithQueue:self retained:d.retainedReferences] autorelease];
}
- (instancetype)init {
	self = [super init];
	pthread_mutex_init(&_olock, NULL);
	pthread_mutex_init(&_plock, NULL);
	pthread_mutex_init(&_cqlock, NULL);
	wb_pool_init(&_cmdPool);
	_gpuPriority = 2; // MTLGPUPriorityNormal
	return self;
}
- (wbuf)vkTakeCmds {
	pthread_mutex_lock(&_plock);
	wbuf b = wb_pool_take(&_cmdPool);
	pthread_mutex_unlock(&_plock);
	return b;
}
- (void)vkPutCmds:(wbuf*)b {
	if (!b || !b->p) return;
	pthread_mutex_lock(&_plock);
	wb_pool_put(&_cmdPool, b);
	pthread_mutex_unlock(&_plock);
}
- (BOOL)vkHasReadyBehindHeadLocked {
	if (!_ohead || _ohead->_ready) return NO;
	for (VKMTLCommandBuffer* c = _ohead->_onext; c; c = c->_onext) {
		if (c->_ready) return YES;
	}
	return NO;
}
- (void)vkEnqueue:(VKMTLCommandBuffer*)cb {
	pthread_mutex_lock(&_olock);
	if (!atomic_load_explicit(&cb->_enqueued, memory_order_relaxed) && !cb->_ready) {   // (_ready: committed, maybe sent already)
		atomic_store_explicit(&cb->_enqueued, YES, memory_order_release);
		cb->_enqueuedAtNs = vk_now_ns();
		cb->_onext = nil;
		if (_otail) _otail->_onext = cb; else _ohead = cb;
		_otail = cb;
		VKTRACE("enqueue cb %llu on queue %llu", cb->_vkid, _vkid);
	}
	pthread_mutex_unlock(&_olock);
}
- (BOOL)vkCommitEnqueue:(VKMTLCommandBuffer*)cb {
	pthread_mutex_lock(&_olock);
	pthread_mutex_lock(&cb->_lock);
	if (cb->_aborted) {
		pthread_mutex_unlock(&cb->_lock);
		pthread_mutex_unlock(&_olock);
		return NO;
	}
	if (!atomic_load_explicit(&cb->_enqueued, memory_order_relaxed) && !cb->_ready) {
		atomic_store_explicit(&cb->_enqueued, YES, memory_order_release);
		cb->_enqueuedAtNs = vk_now_ns();
		cb->_onext = nil;
		if (_otail) _otail->_onext = cb; else _ohead = cb;
		_otail = cb;
		VKTRACE("enqueue cb %llu on queue %llu (commit)", cb->_vkid, _vkid);
	}
	cb->_ready = YES;
	pthread_mutex_unlock(&cb->_lock);
	pthread_mutex_unlock(&_olock);
	return YES;
}
- (void)vkUnlink:(VKMTLCommandBuffer*)cb {
	pthread_mutex_lock(&_olock);
	VKMTLCommandBuffer* prev = nil;
	for (VKMTLCommandBuffer* c = _ohead; c; prev = c, c = c->_onext) {
		if (c != cb) continue;
		if (prev) prev->_onext = c->_onext; else _ohead = c->_onext;
		if (_otail == c) _otail = prev;
		c->_onext = nil;
		break;
	}
	atomic_store_explicit(&cb->_enqueued, NO, memory_order_release);
	pthread_mutex_unlock(&_olock);
}
- (void)vkRemove:(VKMTLCommandBuffer*)cb {
	[self vkUnlink:cb];
	[self vkFlush];
}
- (void)vkHolWatchdogTick {
	uint64_t timeout_ns = vk_get_hol_timeout_ns();
	uint64_t now = vk_now_ns();
	BOOL evicted = NO;
	pthread_mutex_lock(&_olock);
	while (_ohead && vk_hol_should_evict(_ohead->_ready ? 1 : 0, [self vkHasReadyBehindHeadLocked] ? 1 : 0,
		now, _ohead->_enqueuedAtNs, timeout_ns)) {
		VKMTLCommandBuffer* stalled = _ohead;
		uint64_t stalled_id = stalled->_vkid;
		uint64_t stalled_at = stalled->_enqueuedAtNs;
		_ohead = stalled->_onext;
		if (!_ohead) _otail = nil;
		stalled->_onext = nil;
		// Snapshot all fields before clearing _enqueued so a concurrent -dealloc cannot free stalled underneath us.
		atomic_store_explicit(&stalled->_enqueued, NO, memory_order_release);
		uint64_t waited_ms = now >= stalled_at ? (now - stalled_at) / 1000000ull : 0ull;
		VKLOG("queue %llu: evicting stalled uncommitted cb %llu after %llu ms to unblock queued commits",
			_vkid, stalled_id, (unsigned long long)waited_ms);
		evicted = YES;
	}
	if (!evicted && !(timeout_ns > 0 && [self vkHasReadyBehindHeadLocked])) {
		// Update leaf g_hol_lock while holding _olock so a concurrent commit cannot race and lose arming.
		vk_hol_queue_update(self, NO);
	}
	pthread_mutex_unlock(&_olock);
	if (evicted) [self vkFlush];
}
// send the committed command buffers at the head of the enqueue order (drops _olock during vkFireScheduled/vkSend)
- (void)vkFlush {
	NSMutableArray* toPresent = nil;
	pthread_mutex_lock(&_olock);
	if (_flushing) {
		pthread_mutex_unlock(&_olock);
		return;
	}
	_flushing = YES;
	for (;;) {
		if (!_ohead || !_ohead->_ready) {
			BOOL needsHol = (vk_get_hol_timeout_ns() > 0 && [self vkHasReadyBehindHeadLocked]);
			if (_ohead) {
				VKTRACE("queue %llu: cb %llu waits for cb %llu (enqueued before it, not committed)",
					_vkid, _otail->_vkid, _ohead->_vkid);
			}
			// Update leaf g_hol_lock under _olock so stale needsHol=NO can never disarm a freshly stalled queue.
			vk_hol_queue_update(self, needsHol);
			_flushing = NO;
			pthread_mutex_unlock(&_olock);
			break;
		}
		// A fast completion can drop the inflight reference while vkSend still uses c.
		VKMTLCommandBuffer* c = [_ohead retain];
		_ohead = c->_onext;
		if (!_ohead) _otail = nil;
		c->_onext = nil;
		atomic_store_explicit(&c->_enqueued, NO, memory_order_release);
		pthread_mutex_unlock(&_olock);

		pthread_mutex_lock(&c->_lock);
		if (c->_aborted) {
			pthread_mutex_unlock(&c->_lock);
			[c release];
			pthread_mutex_lock(&_olock);
			continue;
		}
		c->_inSend = YES;
		pthread_mutex_unlock(&c->_lock);

		// Scheduled handlers fire strictly before vkSend (so completion can never race ahead of
		// scheduled) and in FIFO enqueue order without holding _olock.
		[c vkFireScheduled];
		BOOL sent = [c vkSend];
		if (sent && !g_present_on_complete) {
			NSArray* ds = [c vkTakeDrawables];
			if (ds.count) {
				if (!toPresent) toPresent = [[NSMutableArray alloc] init];
				[toPresent addObjectsFromArray:ds];
			}
			[ds release];
		}
		[c release];
		pthread_mutex_lock(&_olock);
	}
	for (id<MTLDrawable> d in toPresent) [d present];
	[toPresent release];
}
- (void)insertDebugCaptureBoundary {}
- (void)setMaxCommandBufferCount:(NSUInteger)n { _max = n; }
- (NSUInteger)maxCommandBufferCount { return _max; }
- (void)setSubmissionQueue:(dispatch_queue_t)q {
	pthread_mutex_lock(&_cqlock);
	if (_submissionQueue != q) {
		if (q) dispatch_retain(q);
		if (_submissionQueue) dispatch_release(_submissionQueue);
		_submissionQueue = q;
	}
	pthread_mutex_unlock(&_cqlock);
}
- (void)setCompletionQueue:(dispatch_queue_t)q {
	pthread_mutex_lock(&_cqlock);
	if (_completionQueue != q) {
		if (q) dispatch_retain(q);
		if (_completionQueue) dispatch_release(_completionQueue);
		_completionQueue = q;
	}
	pthread_mutex_unlock(&_cqlock);
}
- (BOOL)setGPUPriority:(NSUInteger)p { _gpuPriority = p; return YES; }
- (BOOL)setGPUPriority:(NSUInteger)p offset:(unsigned short)o { (void)o; _gpuPriority = p; return YES; }
- (NSUInteger)getGPUPriority { return _gpuPriority; }
- (BOOL)setBackgroundGPUPriority:(NSUInteger)p { (void)p; return YES; }
- (BOOL)setBackgroundGPUPriority:(NSUInteger)p offset:(unsigned short)o { (void)p; (void)o; return YES; }
- (NSUInteger)getBackgroundGPUPriority { return 2; }
- (void)dealloc {
	vk_hol_queue_update(self, NO);
	vk_send(VKMTL_OBJ_DEL, &_vkid, 8);
	if (_submissionQueue) { dispatch_release(_submissionQueue); _submissionQueue = nil; }
	if (_completionQueue) { dispatch_release(_completionQueue); _completionQueue = nil; }
	wb_pool_drain(&_cmdPool);
	pthread_mutex_destroy(&_cqlock);
	pthread_mutex_destroy(&_plock);
	pthread_mutex_destroy(&_olock);
	[super dealloc];
}
@end

// ---------------------------------------------------------------------------------------------------------
// Device

// ---------------------------------------------------------------------------------------------------------
// Platforms 2 (visionOS): heaps and argument buffers. RealityKit's compositor (and other visionOS system code) makes
// MTLHeaps and argument encoders from shader reflection; iOS / tvOS / watchOS never did. Without them the device answered
// nil and the client's MTLSimDriver crashed (backboardd at MTLSimDriver+0xf1c, restarted in a loop).

// A heap hands out ordinary buffers and textures (mtlvk allocates each on its own); its sizes are bookkeeping only.
@interface VKMTLHeap : VKMTLObject {
@public
	MTLHeapDescriptor* _desc;
	NSUInteger _used;
}
@end

@implementation VKMTLHeap
- (void)dealloc { [_desc release]; [super dealloc]; }
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (MTLStorageMode)storageMode { return _desc.storageMode; }
- (MTLCPUCacheMode)cpuCacheMode { return _desc.cpuCacheMode; }
- (MTLHazardTrackingMode)hazardTrackingMode { return _desc.hazardTrackingMode; }
- (MTLResourceOptions)resourceOptions { return _desc.resourceOptions; }
- (MTLHeapType)type { return _desc.type; }
- (NSUInteger)size { return _desc.size; }
- (NSUInteger)usedSize { return _used; }
- (NSUInteger)currentAllocatedSize { return _desc.size; }
- (NSUInteger)maxAvailableSizeWithAlignment:(NSUInteger)a { (void)a; return _used < _desc.size ? _desc.size - _used : 0; }
- (MTLPurgeableState)setPurgeableState:(MTLPurgeableState)s { (void)s; return MTLPurgeableStateNonVolatile; }
- (id<MTLBuffer>)newBufferWithLength:(NSUInteger)len options:(MTLResourceOptions)o {
	_used += (len + 4095) & ~(NSUInteger)4095;
	return [(id<MTLDevice>)g_device newBufferWithLength:len options:o];
}
- (id<MTLBuffer>)newBufferWithLength:(NSUInteger)len options:(MTLResourceOptions)o offset:(NSUInteger)off {
	(void)off; return [self newBufferWithLength:len options:o];
}
- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor*)d {
	static int n;
	if (n++ < 200 && d.width >= 1024) VKLOG("heap %p texture %lux%lu f%lu (type %ld heap)", (void*)self, (unsigned long)d.width, (unsigned long)d.height, (unsigned long)d.pixelFormat, (long)_desc.type);
	_used += [(id<MTLDevice>)g_device heapTextureSizeAndAlignWithDescriptor:d].size;
	return [(id<MTLDevice>)g_device newTextureWithDescriptor:d];
}
- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor*)d offset:(NSUInteger)off {
	id<MTLTexture> t = [self newTextureWithDescriptor:d];
	static _Atomic int n;
	if (atomic_fetch_add_explicit(&n, 1, memory_order_relaxed) < 400)
		VKLOG("heap %p placement texture +%lu %lux%lu f%lu type %lu usage %#lx -> %#llx", (void*)self, (unsigned long)off,
			(unsigned long)d.width, (unsigned long)d.height, (unsigned long)d.pixelFormat, (unsigned long)d.textureType, (unsigned long)d.usage,
			t ? ((VKMTLTexture*)t)->_vkid : 0ULL);
	return t;
}
@end

// Argument buffers are laid out as the shader's struct (air.struct_type_info, which metal2vulkan reads): each member at
// its own offset, a buffer as its 8-byte GPU address, a texture or sampler as its 8-byte resource ID. Metal's own
// MTLEmulationIndirectArgumentBufferLayout groups buffers, then textures, then samplers instead, which is not what
// the translated shaders read.
static NSUInteger vk_data_size(MTLDataType t) {
	switch (t) {
	case MTLDataTypeBool: case MTLDataTypeChar: case MTLDataTypeUChar: return 1;
	case MTLDataTypeBool2: case MTLDataTypeChar2: case MTLDataTypeUChar2: case MTLDataTypeShort: case MTLDataTypeUShort: case MTLDataTypeHalf: return 2;
	case MTLDataTypeBool3: case MTLDataTypeChar3: case MTLDataTypeUChar3: case MTLDataTypeBool4: case MTLDataTypeChar4: case MTLDataTypeUChar4:
	case MTLDataTypeShort2: case MTLDataTypeUShort2: case MTLDataTypeHalf2: case MTLDataTypeFloat: case MTLDataTypeInt: case MTLDataTypeUInt: return 4;
	case MTLDataTypeShort3: case MTLDataTypeUShort3: case MTLDataTypeHalf3: case MTLDataTypeShort4: case MTLDataTypeUShort4: case MTLDataTypeHalf4:
	case MTLDataTypeFloat2: case MTLDataTypeInt2: case MTLDataTypeUInt2: case MTLDataTypeLong: case MTLDataTypeULong: return 8;
	case MTLDataTypeFloat3: case MTLDataTypeInt3: case MTLDataTypeUInt3: case MTLDataTypeFloat4: case MTLDataTypeInt4: case MTLDataTypeUInt4:
	case MTLDataTypeLong2: case MTLDataTypeULong2: case MTLDataTypeFloat2x2: return 16;
	case MTLDataTypeLong3: case MTLDataTypeULong3: case MTLDataTypeLong4: case MTLDataTypeULong4: case MTLDataTypeFloat2x3: case MTLDataTypeFloat2x4: return 32;
	case MTLDataTypeFloat3x3: case MTLDataTypeFloat3x4: return 48;
	case MTLDataTypeFloat4x4: return 64;
	default: return 8;  // pointers, textures, samplers, pipelines, tables: 8-byte handles
	}
}

static NSUInteger vk_struct_size(MTLStructType* st);
static NSUInteger vk_member_size(MTLStructMember* m) {
	MTLArrayType* a = m.arrayType;
	if (a) return a.arrayLength * (a.stride ?: vk_data_size(a.elementType));
	if (m.dataType == MTLDataTypeStruct && m.structType) return vk_struct_size(m.structType);
	return vk_data_size(m.dataType);
}
static NSUInteger vk_struct_size(MTLStructType* st) {
	NSUInteger end = 0;
	for (MTLStructMember* m in st.members) end = MAX(end, m.offset + vk_member_size(m));
	return (end + 7) & ~(NSUInteger)7;
}

// The byte offset of argument [[id(idx)]] in a struct at `base`, or NSNotFound; *member gets the member found.
static NSUInteger vk_arg_offset(MTLStructType* st, NSUInteger idx, NSUInteger base, MTLStructMember** member) {
	for (MTLStructMember* m in st.members) {
		NSUInteger ai = m.argumentIndex;
		MTLArrayType* a = m.arrayType;
		if (a) {
			NSUInteger step = a.argumentIndexStride ?: 1, n = a.arrayLength;
			if (idx >= ai && idx < ai + n * step && (idx - ai) % step == 0) {
				if (member) *member = m;
				return base + m.offset + ((idx - ai) / step) * (a.stride ?: vk_data_size(a.elementType));
			}
			continue;
		}
		if (m.dataType == MTLDataTypeStruct && m.structType) {
			NSUInteger r = vk_arg_offset(m.structType, idx, base + m.offset, member);
			if (r != NSNotFound) return r;
			continue;
		}
		if (ai == idx) {
			if (member) *member = m;
			return base + m.offset;
		}
	}
	return NSNotFound;
}

// Also Metal's own view of a layout (_MTLIndirectArgumentBufferLayout: the bridge runs in its client's process, where
// Metal.framework asks the layout itself); a VKMTLObject, so anything not answered here is logged, not an abort.
@interface VKMTLArgumentLayout : VKMTLObject {
@public
	MTLStructType* _st;
	NSUInteger _length;
}
@end

@implementation VKMTLArgumentLayout
- (instancetype)initWithStructType:(MTLStructType*)st {
	self = [super init];
	_st = [st retain];
	_length = vk_struct_size(st);
	return self;
}
- (void)dealloc { [_st release]; [super dealloc]; }
- (MTLStructType*)structType { return _st; }
- (NSUInteger)encodedLength { return _length; }
- (NSUInteger)stride { return _length; }
- (NSUInteger)alignment { return 8; }
- (id)device { return g_device; }
- (BOOL)bufferLayoutMatchesFrontEndLayout { return YES; }  // the struct's own offsets, as the shaders read them
- (uint32_t)hashValue { return 0; }
- (uint32_t)hashOffset { return 0; }
- (uint32_t)hashMask { return 0; }
- (uint32_t)hashSignature { return 0; }
- (NSUInteger)offsetAt:(NSUInteger)i { NSUInteger o = vk_arg_offset(_st, i, 0, NULL); return o == NSNotFound ? 0 : o; }
- (NSUInteger)constantOffsetAtIndex:(NSUInteger)i { return [self offsetAt:i]; }
- (NSUInteger)offsetForBuffer:(NSUInteger)i { return [self offsetAt:i]; }
- (NSUInteger)offsetForTexture:(NSUInteger)i { return [self offsetAt:i]; }
- (NSUInteger)offsetForSampler:(NSUInteger)i { return [self offsetAt:i]; }
- (NSUInteger)offsetForConstant:(NSUInteger)i { return [self offsetAt:i]; }
// what an argument buffer holds at an index: the 8-byte address / resource ID written there
- (uint64_t)valueAt:(NSUInteger)i in:(id<MTLBuffer>)b offset:(NSUInteger)o {
	NSUInteger at = vk_arg_offset(_st, i, o, NULL);
	uint64_t v = 0;
	if (b && [b contents] && at != NSNotFound && at + 8 <= [b length]) memcpy(&v, (uint8_t*)[b contents] + at, 8);
	return v;
}
- (uint64_t)virtualAddressForBufferAtIndex:(NSUInteger)i inIndirectArgumentBuffer:(id<MTLBuffer>)b atOffset:(NSUInteger)o { return [self valueAt:i in:b offset:o]; }
- (uint64_t)uniqueIdentifierForTextureAtIndex:(NSUInteger)i inIndirectArgumentBuffer:(id<MTLBuffer>)b atOffset:(NSUInteger)o { return [self valueAt:i in:b offset:o]; }
- (uint64_t)uniqueIdentifierForSamplerAtIndex:(NSUInteger)i inIndirectArgumentBuffer:(id<MTLBuffer>)b atOffset:(NSUInteger)o { return [self valueAt:i in:b offset:o]; }
- (uint64_t)uniqueIdentifierForRenderPipelineAtIndex:(NSUInteger)i inIndirectArgumentBuffer:(id<MTLBuffer>)b atOffset:(NSUInteger)o { return [self valueAt:i in:b offset:o]; }
- (uint64_t)uniqueIdentifierForComputePipelineAtIndex:(NSUInteger)i inIndirectArgumentBuffer:(id<MTLBuffer>)b atOffset:(NSUInteger)o { return [self valueAt:i in:b offset:o]; }
@end

@interface VKMTLArgumentEncoder : VKMTLObject {
@public
	VKMTLArgumentLayout* _layout;
	id<MTLBuffer> _argBuf;
	uint8_t* _base;
}
@end

@implementation VKMTLArgumentEncoder
- (instancetype)initWithLayout:(VKMTLArgumentLayout*)l {
	self = [super init];
	_layout = [l retain];
	return self;
}
- (void)dealloc { [_argBuf release]; [_layout release]; [super dealloc]; }
- (id<MTLDevice>)device { return (id<MTLDevice>)g_device; }
- (id)layout { return _layout; }
- (NSUInteger)encodedLength { return _layout->_length; }
- (NSUInteger)alignment { return 8; }
- (void)setArgumentBuffer:(id<MTLBuffer>)b offset:(NSUInteger)off {
	if (_argBuf != b) { [_argBuf release]; _argBuf = [b retain]; }
	uint8_t* ptr = b ? (uint8_t*)[b contents] : NULL;
	NSUInteger blen = b ? [b length] : 0;
	if (!ptr || off > blen || blen - off < _layout->_length) { _base = NULL; return; }
	_base = ptr + off;
}
- (void)setArgumentBuffer:(id<MTLBuffer>)b startOffset:(NSUInteger)start arrayElement:(NSUInteger)e {
	if (_argBuf != b) { [_argBuf release]; _argBuf = [b retain]; }
	uint8_t* ptr = b ? (uint8_t*)[b contents] : NULL;
	NSUInteger blen = b ? [b length] : 0;
	NSUInteger stride = _layout->_length;
	if (!ptr || (stride > 0 && e > NSUIntegerMax / stride)) { _base = NULL; return; }
	NSUInteger elemOff = e * stride;
	if (start > blen || elemOff > blen - start || blen - start - elemOff < stride) { _base = NULL; return; }
	_base = ptr + start + elemOff;
}
- (void)put:(uint64_t)v atIndex:(NSUInteger)i {
	NSUInteger o = vk_arg_offset(_layout->_st, i, 0, NULL);
	if (!_base || o == NSNotFound || o > _layout->_length || _layout->_length - o < 8) { VKLOG("argument encoder: no slot for index %lu", (unsigned long)i); return; }
	memcpy(_base + o, &v, 8);
}
- (void)setBuffer:(id<MTLBuffer>)b offset:(NSUInteger)off atIndex:(NSUInteger)i { [self put:(b ? [b gpuAddress] + off : 0) atIndex:i]; }
- (void)setBuffers:(const id<MTLBuffer> __unsafe_unretained*)b offsets:(const NSUInteger*)o withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self setBuffer:b ? b[k] : nil offset:o ? o[k] : 0 atIndex:r.location + k];
}
- (void)setTexture:(id<MTLTexture>)t atIndex:(NSUInteger)i { [self put:(t ? [t gpuResourceID]._impl : 0) atIndex:i]; }
- (void)setTextures:(const id<MTLTexture> __unsafe_unretained*)t withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self setTexture:t ? t[k] : nil atIndex:r.location + k];
}
- (void)setSamplerState:(id<MTLSamplerState>)s atIndex:(NSUInteger)i { [self put:(s ? [s gpuResourceID]._impl : 0) atIndex:i]; }
- (void)setSamplerStates:(const id<MTLSamplerState> __unsafe_unretained*)s withRange:(NSRange)r {
	for (NSUInteger k = 0; k < r.length; k++) [self setSamplerState:s ? s[k] : nil atIndex:r.location + k];
}
- (void*)constantDataAtIndex:(NSUInteger)i {
	NSUInteger o = vk_arg_offset(_layout->_st, i, 0, NULL);
	return _base && o != NSNotFound ? _base + o : NULL;
}
- (id<MTLArgumentEncoder>)newArgumentEncoderForBufferAtIndex:(NSUInteger)i {
	MTLStructMember* m = nil;
	if (vk_arg_offset(_layout->_st, i, 0, &m) == NSNotFound || !m) return nil;
	MTLStructType* inner = m.pointerType.elementStructType ?: m.structType;
	if (!inner) return nil;
	VKMTLArgumentLayout* l = [[VKMTLArgumentLayout alloc] initWithStructType:inner];
	VKMTLArgumentEncoder* e = [[VKMTLArgumentEncoder alloc] initWithLayout:l];
	[l release];
	return (id<MTLArgumentEncoder>)e;
}
@end

@implementation VKMTLDevice
- (BOOL)respondsToSelector:(SEL)sel {
	BOOL ok = [super respondsToSelector:sel];
	if (g_probe_caps && !ok && sel) vk_probe_log_once("respondsToSelector=NO", sel_getName(sel));
	return ok;
}
- (BOOL)isKindOfClass:(Class)cls {
	BOOL ok = [super isKindOfClass:cls];
	if (g_probe_caps && !ok && cls) vk_probe_log_once("isKindOfClass=NO", class_getName(cls));
	return ok;
}
- (BOOL)conformsToProtocol:(Protocol*)proto {
	BOOL ok = [super conformsToProtocol:proto];
	if (g_probe_caps && !ok && proto) vk_probe_log_once("conformsToProtocol=NO", protocol_getName(proto));
	return ok;
}
- (NSString*)name {
	NSString* r = _simCaps ? @"Apple iOS simulator GPU" : _name;
	if (g_probe_caps) vk_probe_log_once("cap:name", r.UTF8String ?: "nil");
	return r;
}
- (uint64_t)registryID { return _registryID; }
- (NSUInteger)featureProfile {
	if (g_probe_caps) {
		char buf[32];
		snprintf(buf, sizeof(buf), "%lu", (unsigned long)_profile);
		vk_probe_log_once("cap:featureProfile", buf);
	}
	return _profile;
}
- (BOOL)isLowPower { return NO; }
- (BOOL)isHeadless {
	BOOL r = _simCaps ? NO : YES;
	if (g_probe_caps) vk_probe_log_once("cap:isHeadless", r ? "1" : "0");
	return r;
}
- (BOOL)isRemovable { return NO; }
- (BOOL)hasUnifiedMemory {
	BOOL r = _simCaps ? NO : _unified;
	if (g_probe_caps) vk_probe_log_once("cap:hasUnifiedMemory", r ? "1" : "0");
	return r;
}
- (uint64_t)recommendedMaxWorkingSetSize { return _simCaps ? 0 : _workingSet; }
- (NSUInteger)maxBufferLength { return _simCaps ? (256u * 1024u * 1024u) : _maxBufferLength; }
- (NSUInteger)currentAllocatedSize { return 0; }
- (NSUInteger)location {
	NSUInteger r = _simCaps ? 0 /* MTLDeviceLocationBuiltIn */ : 1 /* MTLDeviceLocationSlot */;
	if (g_probe_caps) vk_probe_log_once("cap:location", r ? "1" : "0");
	return r;
}
- (NSUInteger)locationNumber { return 0; }
- (uint64_t)maxTransferRate { return 0; }
- (uint64_t)peerGroupID { return 0; }
- (uint32_t)peerIndex { return 0; }
- (uint32_t)peerCount { return 0; }
- (MTLSize)maxThreadsPerThreadgroup { return _simCaps ? MTLSizeMake(512, 512, 64) : MTLSizeMake(1024, 1024, 64); }
- (NSUInteger)maxThreadgroupMemoryLength { return 32768; }
// per-stage binding-table sizes (MetalSerializer checks encoder ranges against them)
- (NSUInteger)maxComputeBuffers { return 31; }
- (NSUInteger)maxComputeTextures { return 128; }
- (NSUInteger)maxComputeSamplers { return 16; }
- (NSUInteger)maxVertexBuffers { return 31; }
- (NSUInteger)maxVertexTextures { return 128; }
- (NSUInteger)maxVertexSamplers { return 16; }
- (NSUInteger)maxFragmentBuffers { return 31; }
- (NSUInteger)maxFragmentTextures { return 128; }
- (NSUInteger)maxFragmentSamplers { return 16; }
- (NSUInteger)maxViewportCount { return 16; }
// one entry per threadgroup-memory index (the deserializer checks setThreadgroupMemoryLength's index < count)
- (NSArray*)maxComputeLocalMemorySizes {
	static NSArray* a;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		NSMutableArray* m = [NSMutableArray array];
		for (int i = 0; i < 31; i++) [m addObject:@32768];
		a = [m copy];
	});
	return a;
}
- (NSUInteger)maxArgumentBufferSamplerCount { return 1024; }
- (MTLArgumentBuffersTier)argumentBuffersSupport {
	MTLArgumentBuffersTier r = _simCaps ? MTLArgumentBuffersTier1 : MTLArgumentBuffersTier2;
	if (g_probe_caps) vk_probe_log_once("cap:argBufTier", r == MTLArgumentBuffersTier2 ? "2" : "1");
	return r;
}
// Platforms 2: heaps and argument encoders from reflection (see VKMTLHeap / VKMTLArgumentEncoder)
- (id<MTLHeap>)newHeapWithDescriptor:(MTLHeapDescriptor*)d {
	VKMTLHeap* h = [[VKMTLHeap alloc] init];
	h->_desc = [d copy];
	return (id<MTLHeap>)h;
}
// Metal.framework's own (_MTLDevice: it only parses the reflection data)
- (MTLStructType*)newStructTypeWithSerializedData:(NSData*)data {
	static IMP imp;
	if (!imp) imp = class_getMethodImplementation(objc_getClass("_MTLDevice"), @selector(newStructTypeWithSerializedData:));
	return imp ? ((MTLStructType* (*)(id, SEL, NSData*))imp)(self, _cmd, data) : nil;
}
- (id)newIndirectArgumentBufferLayoutWithStructType:(MTLStructType*)st {
	return st ? [[VKMTLArgumentLayout alloc] initWithStructType:st] : nil;
}
- (id<MTLArgumentEncoder>)newArgumentEncoderWithLayout:(id)layout {
	if (![layout isKindOfClass:[VKMTLArgumentLayout class]]) { VKLOG("newArgumentEncoderWithLayout: not our layout (%s)", object_getClassName(layout)); return nil; }
	return (id<MTLArgumentEncoder>)[[VKMTLArgumentEncoder alloc] initWithLayout:layout];
}
- (MTLReadWriteTextureTier)readWriteTextureSupport {
	MTLReadWriteTextureTier r = _simCaps ? MTLReadWriteTextureTierNone : MTLReadWriteTextureTier2;
	if (g_probe_caps) vk_probe_log_once("cap:rwTexTier", r == MTLReadWriteTextureTier2 ? "2" : "0");
	return r;
}
- (BOOL)areProgrammableSamplePositionsSupported { return NO; }
- (BOOL)areRasterOrderGroupsSupported { return NO; }
- (BOOL)supportsRasterOrderGroups { return NO; }
- (BOOL)supports32BitFloatFiltering { return !_simCaps; }
- (BOOL)supports32BitMSAA { return !_simCaps; }
- (BOOL)supportsBCTextureCompression { return !_simCaps; }
- (BOOL)isDepth24Stencil8PixelFormatSupported { return NO; }
- (BOOL)supportsQueryTextureLOD { return !_simCaps; }
- (BOOL)supportsPullModelInterpolation { return NO; }
- (BOOL)supportsShaderBarycentricCoordinates { return NO; }
- (BOOL)supportsFunctionPointers { return NO; }
- (BOOL)supportsRaytracing { return NO; }
- (BOOL)supportsDynamicLibraries { return NO; }
// x86Sim: iOS 27 Metal sim device queries (MTLSimDriver / MTLSimImplementation 24A434). supportsFP8 and
// set*GlobalConstantsBase/Size: were removed; getters for *GlobalConstants* still exist on the client and
// fall through forwardInvocation (nil/0). These stubs avoid unimplemented spam and match Common3/Mac2.
- (BOOL)supportsPVRTC { return NO; }
- (BOOL)supportsRGBTextureBuffers { return !_simCaps; }
- (BOOL)supportsTextureMultifetch { return NO; }
- (BOOL)supportsMXUNarrowTileSizes { return NO; }
- (BOOL)supportsMXU { return NO; }
- (BOOL)supportsSIMDGroupParallelForwardProgress { return NO; }
- (BOOL)supportsMemorylessRenderTargets { return NO; }
- (BOOL)supportsYCBCRFormats12 { return NO; }
- (BOOL)supportsYCBCRPackedFormats12 { return NO; }
- (BOOL)supportsTileShaders { return NO; }
- (BOOL)supportsSIMDGroup { return NO; }
- (BOOL)supportsSIMDShuffleAndFill { return NO; }
- (BOOL)supportsSIMDReduction { return NO; }
- (BOOL)supportsLossyCompression { return NO; }
- (void)useInternalResidencySet:(id)set { (void)set; }
- (void)useInternalResidencySets:(const id*)sets count:(NSUInteger)count { (void)sets; (void)count; }
- (id)genericAddressSpaceDispatchInfo { return nil; }
- (BOOL)supportsTextureSampleCount:(NSUInteger)n { return n == 1 || n == 2 || n == 4 || n == 8; }
- (BOOL)supportsFamily:(MTLGPUFamily)f {
	// Real MTLSimDevice (featureProfile 1) advertises MTLGPUFamilyCommon1 only (Apple1=0, Apple2=0).
	BOOL ok = _simCaps
		? (f == MTLGPUFamilyCommon1)
		: (f == MTLGPUFamilyMac2 || f == MTLGPUFamilyCommon1 || f == MTLGPUFamilyCommon2 || f == MTLGPUFamilyCommon3);
	if (g_probe_caps) {
		char buf[48];
		snprintf(buf, sizeof(buf), "%ld=%d", (long)f, ok ? 1 : 0);
		vk_probe_log_once("supportsFamily", buf);
	}
	return ok;
}
- (BOOL)supportsFeatureSet:(MTLFeatureSet)fs {
	BOOL ok = _simCaps
		? (fs == 0 || fs == 2 || fs == 4 || fs == 8 || fs == 12)
		: (fs <= 14);
	if (g_probe_caps) {
		char buf[48];
		snprintf(buf, sizeof(buf), "%lu=%d", (unsigned long)fs, ok ? 1 : 0);
		vk_probe_log_once("supportsFeatureSet", buf);
	}
	return ok;
}
- (NSUInteger)minimumLinearTextureAlignmentForPixelFormat:(MTLPixelFormat)f {
	NSUInteger a = _linearAlignment ?: 256;
	NSUInteger bpp = vk_bytes_per_pixel(f);
	return bpp > a ? bpp : a;
}
// x86Sim: MetalSerializer's validateIOSurfaceDescriptor requires bytesPerRow % this == 0 (0 fails everything);
// mtlvk's runtime takes any row pitch (it copies where Vulkan's linear images can't alias the rows)
- (NSUInteger)iosurfaceTextureAlignmentBytes { return 16; }
- (NSUInteger)iosurfaceReadOnlyTextureAlignmentBytes { return 16; }
- (NSUInteger)minimumTextureBufferAlignmentForPixelFormat:(MTLPixelFormat)f { (void)f; return 256; }
- (MTLSizeAndAlign)heapBufferSizeAndAlignWithLength:(NSUInteger)len options:(MTLResourceOptions)o {
	(void)o; MTLSizeAndAlign r = { (len + 4095) & ~(NSUInteger)4095, 4096 }; return r; }
- (MTLSizeAndAlign)heapTextureSizeAndAlignWithDescriptor:(MTLTextureDescriptor*)d {
	NSUInteger bpp = vk_bytes_per_pixel(d.pixelFormat) ?: 4;
	MTLSizeAndAlign r = { ((d.width * d.height * d.depth * d.arrayLength * bpp * 2) + 65535) & ~(NSUInteger)65535, 65536 }; return r; }
- (BOOL)allowLibrariesFromOtherPlatforms { return YES; }
- (void)setAllowLibrariesFromOtherPlatforms:(BOOL)b { (void)b; }
- (BOOL)shouldMaximizeConcurrentCompilation { return NO; }
- (void)setShouldMaximizeConcurrentCompilation:(BOOL)b { (void)b; }
- (NSUInteger)maximumConcurrentCompilationTaskCount { return 1; }
// MTLDeviceSPI limits queried directly by QuartzCore / Skia in direct mode
- (NSUInteger)maxTextureWidth1D { return 16384; }
- (NSUInteger)maxTextureWidth2D { return 16384; }
- (NSUInteger)maxTextureHeight2D { return 16384; }
- (NSUInteger)maxTextureWidth3D { return 2048; }
- (NSUInteger)maxTextureHeight3D { return 2048; }
- (NSUInteger)maxTextureDepth3D { return 2048; }
- (NSUInteger)maxTextureDimensionCube { return 16384; }
- (NSUInteger)maxTextureLayers { return 2048; }
- (NSUInteger)maxColorAttachments { return 8; }
- (NSUInteger)maxVertexAttributes { return 31; }
- (NSUInteger)linearTextureAlignmentBytes { return _linearAlignment ?: 256; }
- (NSUInteger)deviceLinearTextureAlignmentBytes { return _linearAlignment ?: 256; }
- (NSUInteger)minConstantBufferAlignmentBytes { return 256; }
- (NSUInteger)minBufferNoCopyAlignmentBytes { return 4096; }

- (id<MTLBuffer>)newBufferWithLength:(NSUInteger)len options:(MTLResourceOptions)opts {
	if (((opts >> 4) & 0xf) == MTLStorageModePrivate) {
		return (id<MTLBuffer>)[[VKMTLBuffer alloc] initWithPointer:NULL length:len options:opts owned:0];
	}
	size_t map = (MAX(len, 1) + 4095) & ~(size_t)4095;
	void* p = mmap(NULL, map, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
	if (p == MAP_FAILED) return nil;
	// initWithPointer: takes sole ownership of (p, map) and unmaps it on failure/dealloc.
	VKMTLBuffer* b = [[VKMTLBuffer alloc] initWithPointer:p length:len options:opts owned:map];
	return (id<MTLBuffer>)b;
}
- (id<MTLBuffer>)newBufferWithBytes:(const void*)bytes length:(NSUInteger)len options:(MTLResourceOptions)opts {
	size_t map = (MAX(len, 1) + 4095) & ~(size_t)4095;
	void* p = mmap(NULL, map, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
	if (p == MAP_FAILED) return nil;
	memcpy(p, bytes, len);
	// initWithPointer: takes sole ownership of (p, map) and unmaps it on failure/dealloc.
	VKMTLBuffer* b = [[VKMTLBuffer alloc] initWithPointer:p length:len options:opts owned:map];
	return (id<MTLBuffer>)b;
}
- (id<MTLBuffer>)newBufferWithBytesNoCopy:(void*)p length:(NSUInteger)len options:(MTLResourceOptions)opts deallocator:(void (^)(void*, NSUInteger))d {
	VKMTLBuffer* b = [[VKMTLBuffer alloc] initWithPointer:p length:len options:opts owned:0];
	if (b && d) b->_deallocator = [d copy];
	return (id<MTLBuffer>)b;
}
- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor*)d {
	return (id<MTLTexture>)[[VKMTLTexture alloc] initWithDescriptor:d];
}
- (id<MTLCommandQueue>)newCommandQueue { return [self newCommandQueueWithMaxCommandBufferCount:64]; }
- (id<MTLCommandQueue>)newCommandQueueWithMaxCommandBufferCount:(NSUInteger)n {
	VKMTLCommandQueue* q = [[VKMTLCommandQueue alloc] init];
	q->_vkid = vk_new_id();
	q->_max = n;
	vk_send(VKMTL_QUEUE_NEW, &q->_vkid, 8);
	fprintf(stderr, "vkmtl: queue %llu -> guest pid %d\n", (unsigned long long)q->_vkid, (int)(g_vkmtl_client_pid ?: getpid()));
	return (id<MTLCommandQueue>)q;
}
- (id<MTLCommandQueue>)newCommandQueueWithDescriptor:(MTLCommandQueueDescriptor*)d {
	return [self newCommandQueueWithMaxCommandBufferCount:(d.maxCommandBufferCount ?: 64)];
}
- (id<MTLSharedEvent>)newSharedEvent { return (id<MTLSharedEvent>)[[VKMTLSharedEvent alloc] initShared:YES]; }
- (id<MTLSharedEvent>)newSharedEventWithOptions:(NSUInteger)o { (void)o; return [self newSharedEvent]; }
// Platforms 2: the event a handle from newSharedEventHandle names (see g_event_ports); an unknown one gets a new event
- (id<MTLSharedEvent>)newSharedEventWithHandle:(MTLSharedEventHandle*)h {
	mach_port_t p = h ? (mach_port_t)((uint32_t (*)(id, SEL))objc_msgSend)(h, sel_registerName("eventPort")) : 0;
	return [self newSharedEventWithMachPort:p];
}
// MTLSimDriver sends the handle's port itself: a send right to a port this process made lands under the same name
- (id<MTLSharedEvent>)newSharedEventWithMachPort:(mach_port_t)p {
	// Platforms 2: no port is no event, as Metal answers newSharedEventWithHandle:nil. visionOS's swapchains carry
	// optional events (CP_OBJECT_cp_swapchain encodes two, one may be nil); a stand-in event here was one that no
	// other process signals or waits on, and the compositor showed backboardd's frames before they were drawn
	if (!p) return nil;
	pthread_mutex_lock(&g_shared_lock);
	VKMTLSharedEvent* e = p ? [[g_event_ports objectForKey:(id)(uintptr_t)p] retain] : nil;
	pthread_mutex_unlock(&g_shared_lock);
	if (!e) VKLOG("newSharedEventWithMachPort: port %u is not one of ours: a new event", p);
	else VKLOG("newSharedEventWithMachPort: port %#x is event %llu", p, e->_vkid);
	return (id<MTLSharedEvent>)(e ?: [[VKMTLSharedEvent alloc] initShared:YES]);
}
// Platforms 2: a texture other processes can open (newSharedTextureHandle). Every process's Metal is this process, so it is
// an ordinary texture (any type: the compositor's per-eye 2D arrays, which metal2vulkan can't put over an IOSurface's
// pages: "can't create Layered Color texture"), and its handle carries a small IOSurface as an identity token:
// newSharedTextureWithHandle: in any process answers with this same texture.
- (id<MTLTexture>)newSharedTextureWithDescriptor:(MTLTextureDescriptor*)d {
	VKMTLTexture* t = (VKMTLTexture*)[self newTextureWithDescriptor:d];
	VKLOG("newSharedTextureWithDescriptor: type %lu format %lu %lux%lu array %lu storage %lu usage %#lx -> %s",
		(unsigned long)d.textureType, (unsigned long)d.pixelFormat, (unsigned long)d.width, (unsigned long)d.height,
		(unsigned long)d.arrayLength, (unsigned long)d.storageMode, (unsigned long)d.usage, t ? "ok" : "nil");
	if (!t) return nil;
	// the token has the texture's size (MTLSimDriver's client side builds its texture from the surface)
	NSUInteger bpr = (d.width * 4 + 63) & ~(NSUInteger)63;
	NSDictionary* props = @{ (id)kIOSurfaceWidth: @(d.width), (id)kIOSurfaceHeight: @(d.height), (id)kIOSurfaceBytesPerElement: @4,
		(id)kIOSurfaceBytesPerRow: @(bpr), (id)kIOSurfaceAllocSize: @(bpr * d.height),
		@"kMetalRegistryID": @(_registryID) };  // read back from the surface's "CreationProperties" (see below)
	t->_shareToken = IOSurfaceCreate((CFDictionaryRef)props);
	if (!t->_shareToken) { VKLOG("newSharedTextureWithDescriptor: no IOSurface for the handle"); return (id<MTLTexture>)t; }
	// Metal's MTLSharedTextureHandle (in every process: the client side builds its own from the surface) takes the
	// device from kMetalRegistryID in the surface's "CreationProperties" value (the dictionary it was created with) and
	// answers nil when that is missing or another device's; also set as a plain value for older readers
	IOSurfaceSetValue(t->_shareToken, CFSTR("kMetalRegistryID"), (CFTypeRef)@(_registryID));
	pthread_mutex_lock(&g_shared_lock);
	if (!g_shared_tex) g_shared_tex = [[NSMapTable mapTableWithKeyOptions:NSPointerFunctionsOpaqueMemory | NSPointerFunctionsOpaquePersonality
		valueOptions:NSPointerFunctionsWeakMemory] retain];
	[g_shared_tex setObject:t forKey:(id)(uintptr_t)IOSurfaceGetID(t->_shareToken)];
	VKLOG("shared texture %#llx: token surface %u", t->_vkid, IOSurfaceGetID(t->_shareToken));
	pthread_mutex_unlock(&g_shared_lock);
	return (id<MTLTexture>)t;
}
- (id<MTLTexture>)newSharedTextureWithHandle:(MTLSharedTextureHandle*)h {
	IOSurfaceRef s = h ? ((IOSurfaceRef (*)(id, SEL))objc_msgSend)(h, sel_registerName("ioSurface")) : NULL;
	if (!s) return nil;
	pthread_mutex_lock(&g_shared_lock);
	VKMTLTexture* t = [[g_shared_tex objectForKey:(id)(uintptr_t)IOSurfaceGetID(s)] retain];
	pthread_mutex_unlock(&g_shared_lock);
	VKLOG("newSharedTextureWithHandle: surface %u -> %s %#llx", IOSurfaceGetID(s), t ? "texture" : "no texture", t ? t->_vkid : 0);
	if (t) return (id<MTLTexture>)t;
	// a handle around another process's own IOSurface
	MTLTextureDescriptor* d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
		width:IOSurfaceGetWidth(s) height:IOSurfaceGetHeight(s) mipmapped:NO];
	return [self newTextureWithDescriptor:d iosurface:s plane:0];
}
- (id<MTLEvent>)newEvent { return (id<MTLEvent>)[[VKMTLSharedEvent alloc] initShared:NO]; }
- (id<MTLFence>)newFence { VKMTLFence* f = [[VKMTLFence alloc] init]; f->_vkid = vk_new_id(); return (id<MTLFence>)f; }
- (id<MTLLibrary>)newLibraryWithData:(dispatch_data_t)data error:(NSError**)error {
	if (g_probe_caps) vk_probe_log_once("lib", "newLibraryWithData");
	const void* p = NULL; size_t n = 0;
	dispatch_data_t map = dispatch_data_create_map(data, &p, &n);
	VKMTLLibrary* l = [[VKMTLLibrary alloc] initWithBytes:p length:n error:error];
	[map release];
	return (id<MTLLibrary>)l;
}
- (id<MTLLibrary>)newLibraryWithData:(dispatch_data_t)data options:(NSUInteger)options error:(NSError**)error {
	(void)options;
	return [self newLibraryWithData:data error:error];
}
- (id<MTLLibrary>)newLibraryWithURL:(NSURL*)url error:(NSError**)error {
	if (g_probe_caps) vk_probe_log_once("libURL", url.lastPathComponent.UTF8String ?: "nil");
	NSData* d = [NSData dataWithContentsOfURL:url options:0 error:error];
	return d ? (id<MTLLibrary>)[[VKMTLLibrary alloc] initWithBytes:d.bytes length:d.length error:error] : nil;
}
- (id<MTLLibrary>)newLibraryWithURL:(NSURL*)url options:(NSUInteger)options error:(NSError**)error {
	(void)options;
	return [self newLibraryWithURL:url error:error];
}
- (id<MTLLibrary>)newLibraryWithFile:(NSString*)path error:(NSError**)error { return [self newLibraryWithURL:[NSURL fileURLWithPath:path] error:error]; }
- (id<MTLLibrary>)newLibraryWithFile:(NSString*)path options:(NSUInteger)options error:(NSError**)error {
	(void)options;
	return [self newLibraryWithFile:path error:error];
}
- (id<MTLLibrary>)newDefaultLibrary {
	return [self newDefaultLibraryWithBundle:[NSBundle mainBundle] error:nil];
}
- (id<MTLLibrary>)newDefaultLibraryWithError:(NSError**)error {
	return [self newDefaultLibraryWithBundle:[NSBundle mainBundle] error:error];
}
- (id<MTLLibrary>)newDefaultLibraryWithBundle:(NSBundle*)bundle error:(NSError**)error {
	if (g_probe_caps) vk_probe_log_once("lib", "newDefaultLibraryWithBundle");
	NSURL* url = [(bundle ?: [NSBundle mainBundle]) URLForResource:@"default" withExtension:@"metallib"];
	if (!url) {
		if (error) *error = vk_error(MTLLibraryErrorDomain, MTLLibraryErrorUnsupported, "default.metallib not found", 26);
		return nil;
	}
	return [self newLibraryWithURL:url error:error];
}

// x86Sim (direct mode): compile MSL source via MTLSimDriver's MTLSimDevice + MTLCompilerService.xpc into AIR
// metallib bytes ("MTLB") and wrap them in VKMTLLibrary. Never initialized by processes that only load precompiled
// metallibs (e.g. backboardd).
static _Atomic uint64_t g_air_tmp_seq = 1;
static id vk_compiler_device(void) {
	static id dev;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		dlopen("/System/Library/PrivateFrameworks/MTLSimDriver.framework/MTLSimDriver", RTLD_NOW);
		Class cls = objc_getClass("MTLSimDevice");
		if (!cls) {
			VKLOG("vk_compiler_device: MTLSimDevice class unavailable");
			return;
		}
		dev = [[cls alloc] init];
		VKLOG("vk_compiler_device: initialized %s (%p)", dev ? object_getClassName(dev) : "nil", (void*)dev);
		if (g_probe_caps && dev) {
			NSUInteger fp = [dev respondsToSelector:@selector(featureProfile)]
				? ((NSUInteger (*)(id, SEL))objc_msgSend)(dev, @selector(featureProfile)) : 0;
			NSString* nm = [dev respondsToSelector:@selector(name)]
				? ((NSString* (*)(id, SEL))objc_msgSend)(dev, @selector(name)) : nil;
			BOOL f1001 = [dev respondsToSelector:@selector(supportsFamily:)] && ((BOOL (*)(id, SEL, MTLGPUFamily))objc_msgSend)(dev, @selector(supportsFamily:), (MTLGPUFamily)1001);
			BOOL f1002 = [dev respondsToSelector:@selector(supportsFamily:)] && ((BOOL (*)(id, SEL, MTLGPUFamily))objc_msgSend)(dev, @selector(supportsFamily:), (MTLGPUFamily)1002);
			BOOL f1003 = [dev respondsToSelector:@selector(supportsFamily:)] && ((BOOL (*)(id, SEL, MTLGPUFamily))objc_msgSend)(dev, @selector(supportsFamily:), (MTLGPUFamily)1003);
			BOOL f2002 = [dev respondsToSelector:@selector(supportsFamily:)] && ((BOOL (*)(id, SEL, MTLGPUFamily))objc_msgSend)(dev, @selector(supportsFamily:), (MTLGPUFamily)2002);
			BOOL f3001 = [dev respondsToSelector:@selector(supportsFamily:)] && ((BOOL (*)(id, SEL, MTLGPUFamily))objc_msgSend)(dev, @selector(supportsFamily:), (MTLGPUFamily)3001);
			VKLOG("probe_caps: real_sim name=\"%s\" featureProfile=%lu fam[1001=%d,1002=%d,1003=%d,2002=%d,3001=%d]",
				nm ? nm.UTF8String : "nil", (unsigned long)fp, f1001 ? 1 : 0, f1002 ? 1 : 0, f1003 ? 1 : 0, f2002 ? 1 : 0, f3001 ? 1 : 0);
		}
	});
	return dev;
}
static dispatch_data_t vk_data_if_mtlb(id obj) {
	if (!obj) return nil;
	if ([obj isKindOfClass:[NSData class]]) {
		NSData* nd = (NSData*)obj;
		if (nd.length >= 4 && memcmp(nd.bytes, "MTLB", 4) == 0) {
			return dispatch_data_create(nd.bytes, nd.length, NULL, DISPATCH_DATA_DESTRUCTOR_DEFAULT);
		}
		return nil;
	}
	return nil;
}
static dispatch_data_t vk_extract_air_from_library(id lib) {
	if (!lib) return nil;
	SEL serSel = sel_registerName("serializeToURL:error:");
	if ([lib respondsToSelector:serSel]) {
		char path[160];
		uint64_t seq = atomic_fetch_add(&g_air_tmp_seq, 1);
		snprintf(path, sizeof(path), "/private/tmp/vkmtl-air-%d-%llu.metallib", (int)getpid(), (unsigned long long)seq);
		NSURL* url = [NSURL fileURLWithPath:[NSString stringWithUTF8String:path]];
		NSError* serErr = nil;
		BOOL ok = ((BOOL (*)(id, SEL, NSURL*, NSError**))objc_msgSend)(lib, serSel, url, &serErr);
		NSData* data = ok ? [NSData dataWithContentsOfURL:url] : nil;
		unlink(path);
		dispatch_data_t air = vk_data_if_mtlb(data);
		if (air) return air;
		VKLOG("serializeToURL failed: ok=%d len=%lu err=%s", (int)ok, (unsigned long)data.length,
			serErr ? serErr.localizedDescription.UTF8String : "none");
	}
	SEL ldcSel = sel_registerName("libraryDataContents");
	if ([lib respondsToSelector:ldcSel]) {
		id obj = ((id (*)(id, SEL))objc_msgSend)(lib, ldcSel);
		dispatch_data_t air = vk_data_if_mtlb(obj);
		if (air) return air;
	}
	SEL bcSel = sel_registerName("bitcodeData");
	if ([lib respondsToSelector:bcSel]) {
		id obj = ((id (*)(id, SEL))objc_msgSend)(lib, bcSel);
		dispatch_data_t air = vk_data_if_mtlb(obj);
		if (air) return air;
	}
	VKLOG("newLibraryWithSource: could not extract AIR from %s", object_getClassName(lib));
	return nil;
}
- (id<MTLLibrary>)newLibraryWithSource:(NSString*)source options:(MTLCompileOptions*)options error:(NSError**)error {
	if (g_probe_caps) vk_probe_log_once("lib", "newLibraryWithSource");
	id comp = vk_compiler_device();
	if (!comp) {
		if (error) *error = vk_error(MTLLibraryErrorDomain, MTLLibraryErrorInternal, "MTLCompiler device unavailable", 30);
		return nil;
	}
	NSError* compErr = nil;
	id rawLib = [comp newLibraryWithSource:source options:options error:&compErr];
	dispatch_data_t air = rawLib ? vk_extract_air_from_library(rawLib) : nil;
	[rawLib release];
	if (!air) {
		if (error) *error = compErr ?: vk_error(MTLLibraryErrorDomain, MTLLibraryErrorCompileFailure, "MSL compile returned no AIR data", 32);
		return nil;
	}
	id<MTLLibrary> out = [self newLibraryWithData:air error:error];
	dispatch_release(air);
	return out;
}
- (id<MTLLibrary>)newLibraryWithStitchedDescriptor:(id)descriptor error:(NSError**)error {
	if (g_probe_caps) vk_probe_log_once("lib", "newLibraryWithStitchedDescriptor");
	id comp = vk_compiler_device();
	SEL stitchSel = sel_registerName("newLibraryWithStitchedDescriptor:error:");
	if (!comp || ![comp respondsToSelector:stitchSel]) {
		if (error) *error = vk_error(MTLLibraryErrorDomain, MTLLibraryErrorUnsupported, "MTLCompiler stitched library unavailable", 40);
		return nil;
	}
	NSError* compErr = nil;
	id rawLib = ((id (*)(id, SEL, id, NSError**))objc_msgSend)(comp, stitchSel, descriptor, &compErr);
	dispatch_data_t air = rawLib ? vk_extract_air_from_library(rawLib) : nil;
	[rawLib release];
	if (!air) {
		if (error) *error = compErr ?: vk_error(MTLLibraryErrorDomain, MTLLibraryErrorCompileFailure, "stitched library returned no AIR data", 37);
		return nil;
	}
	id<MTLLibrary> out = [self newLibraryWithData:air error:error];
	dispatch_release(air);
	return out;
}
- (void)newLibraryWithStitchedDescriptor:(id)descriptor completionHandler:(MTLNewLibraryCompletionHandler)completionHandler {
	id descCopy = [descriptor copy];
	MTLNewLibraryCompletionHandler h = [completionHandler copy];
	dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
		@autoreleasepool {
			NSError* err = nil;
			id<MTLLibrary> lib = [self newLibraryWithStitchedDescriptor:descCopy error:&err];
			if (h) h(lib, err);
			[lib release];
			[descCopy release];
			[h release];
		}
	});
}
- (void)newLibraryWithSource:(NSString*)source options:(MTLCompileOptions*)options completionHandler:(MTLNewLibraryCompletionHandler)completionHandler {
	NSString* srcCopy = [source copy];
	MTLCompileOptions* optCopy = [options copy];
	MTLNewLibraryCompletionHandler h = [completionHandler copy];
	dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
		@autoreleasepool {
			NSError* err = nil;
			id<MTLLibrary> lib = [self newLibraryWithSource:srcCopy options:optCopy error:&err];
			if (h) h(lib, err);
			[lib release];
			[srcCopy release];
			[optCopy release];
			[h release];
		}
	});
}
- (id<MTLComputePipelineState>)vkComputeWithFunction:(id<MTLFunction>)f maxTotal:(NSUInteger)maxTotal multiple:(BOOL)multiple icb:(BOOL)icb
	label:(NSString*)label error:(NSError**)error {
	return [self vkComputeWithFunction:f maxTotal:maxTotal multiple:multiple icb:icb stageInput:nil label:label error:error];
}
// x86Sim: the stage input descriptor of a [[stage_in]] kernel (MTLComputePipelineDescriptor.stageInputDescriptor) follows
// VKMTL_CPS_NEW's fields: without it mtlvk's kernel fetched nothing (its attributes read 0)
static void vk_put_stage_input(wbuf* b, MTLStageInputOutputDescriptor* sd) {
	wbuf lay = { 0 }, att = { 0 };
	uint32_t nl = 0, na = 0, used = 0;
	for (uint32_t i = 0; sd && i < 31; i++) {
		MTLAttributeDescriptor* a = sd.attributes[i];
		if (!a || a.format == MTLAttributeFormatInvalid) continue;
		vkmtl_vattr va = { i, (uint32_t)a.format, (uint32_t)a.offset, (uint32_t)a.bufferIndex };
		wb_put(&att, &va, sizeof(va)); na++;
		if (a.bufferIndex < 32) used |= 1u << a.bufferIndex;
	}
	for (uint32_t i = 0; sd && i < 31; i++) {
		MTLBufferLayoutDescriptor* l = sd.layouts[i];
		if (!l || !(used & (1u << i))) continue;
		// MTLBufferLayoutStrideDynamic (NSUIntegerMax) travels as ~0
		uint32_t stride = l.stride > UINT32_MAX ? UINT32_MAX : (uint32_t)l.stride;
		vkmtl_vlayout vl = { i, stride, (uint32_t)l.stepFunction, (uint32_t)l.stepRate };
		wb_put(&lay, &vl, sizeof(vl)); nl++;
	}
	// a descriptor's stageInputDescriptor is never nil: one without attributes is sent as none (pipelines as before)
	wb_u32(b, na != 0); wb_u32(b, sd ? (uint32_t)sd.indexType : 0); wb_u32(b, sd ? (uint32_t)sd.indexBufferIndex : 0);
	wb_u32(b, nl); wb_u32(b, na); wb_u32(b, 0);
	if (lay.n) wb_put(b, lay.p, lay.n);
	if (att.n) wb_put(b, att.p, att.n);
	free(lay.p); free(att.p);
}
- (id<MTLComputePipelineState>)vkComputeWithFunction:(id<MTLFunction>)f maxTotal:(NSUInteger)maxTotal multiple:(BOOL)multiple icb:(BOOL)icb
	stageInput:(MTLStageInputOutputDescriptor*)stageInput label:(NSString*)label error:(NSError**)error {
	if (![(id)f isKindOfClass:[VKMTLFunction class]]) {
		VKLOG("compute pipeline: function %s is not ours", f ? class_getName([(id)f class]) : "nil");
		if (error) *error = vk_error(MTLLibraryErrorDomain, MTLLibraryErrorInternal, "no function", 11);
		return nil;
	}
	uint64_t id_ = vk_new_id();
	wbuf b = { 0 };
	wb_u64(&b, id_); wb_u64(&b, vid(f)); wb_u32(&b, (uint32_t)maxTotal); wb_u32(&b, multiple);
	if (stageInput) vk_put_stage_input(&b, stageInput);
	uint32_t rs = 0;
	char* r = vk_call(VKMTL_CPS_NEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	int32_t st = -1;
	if (r && rs >= 16) memcpy(&st, r, 4);
	if (st != 0) {
		NSError* e = vk_reply_error(MTLLibraryErrorDomain, MTLLibraryErrorCompileFailure, r, rs, 16);
		VKLOG("compute pipeline %s: mtlvk refused: %s", f.name.UTF8String, e.localizedDescription.UTF8String);
		if (error) *error = e;
		free(r);
		return nil;
	}
	VKMTLComputePipelineState* p = [[VKMTLComputePipelineState alloc] init];
	p->_vkid = id_;
	uint32_t v[3]; memcpy(v, r + 4, 12);
	p->_tew = v[0]; p->_maxTotal = v[1]; p->_staticTG = v[2]; p->_icb = icb;
	p->_csWriteMask = ~0u;
	p->_writesUnbound = 1u;
	if ((g_server_caps & VKMTL_CAP_SHADER_WRITE_MASKS) != 0u && rs >= 24) {
		uint32_t wm[2]; memcpy(wm, r + 16, 8);
		p->_csWriteMask = wm[0];
		p->_writesUnbound = (wm[1] & 1u) ? 1u : 0u;
	}
	p.label = label;
	free(r);
	VKTRACE("compute pipeline %llu: %s width %lu max %lu", id_, f.name.UTF8String, (unsigned long)p->_tew, (unsigned long)p->_maxTotal);
	return (id<MTLComputePipelineState>)p;
}
- (id<MTLComputePipelineState>)newComputePipelineStateWithFunction:(id<MTLFunction>)f error:(NSError**)error {
	return [self vkComputeWithFunction:f maxTotal:0 multiple:NO icb:NO label:nil error:error];
}
- (id<MTLComputePipelineState>)newComputePipelineStateWithFunction:(id<MTLFunction>)f options:(MTLPipelineOption)o
	reflection:(MTLAutoreleasedComputePipelineReflection*)refl error:(NSError**)error {
	(void)o;
	if (refl) *refl = nil;
	return [self vkComputeWithFunction:f maxTotal:0 multiple:NO icb:NO label:nil error:error];
}
- (id<MTLComputePipelineState>)newComputePipelineStateWithDescriptor:(MTLComputePipelineDescriptor*)d error:(NSError**)error {
	return [self vkComputeWithFunction:d.computeFunction maxTotal:d.maxTotalThreadsPerThreadgroup
		multiple:d.threadGroupSizeIsMultipleOfThreadExecutionWidth icb:d.supportIndirectCommandBuffers stageInput:d.stageInputDescriptor
		label:d.label error:error];
}
- (id<MTLComputePipelineState>)newComputePipelineStateWithDescriptor:(MTLComputePipelineDescriptor*)d options:(MTLPipelineOption)o
	reflection:(MTLAutoreleasedComputePipelineReflection*)refl error:(NSError**)error {
	(void)o;
	if (refl) *refl = nil;
	return [self vkComputeWithFunction:d.computeFunction maxTotal:d.maxTotalThreadsPerThreadgroup
		multiple:d.threadGroupSizeIsMultipleOfThreadExecutionWidth icb:d.supportIndirectCommandBuffers stageInput:d.stageInputDescriptor
		label:d.label error:error];
}
- (void)newComputePipelineStateWithFunction:(id<MTLFunction>)f completionHandler:(MTLNewComputePipelineStateCompletionHandler)h {
	NSError* e = nil;
	id<MTLComputePipelineState> p = [self vkComputeWithFunction:f maxTotal:0 multiple:NO icb:NO label:nil error:&e];
	h(p, e);
	[p release];
}
- (void)newComputePipelineStateWithFunction:(id<MTLFunction>)f options:(MTLPipelineOption)o
	completionHandler:(MTLNewComputePipelineStateWithReflectionCompletionHandler)h {
	(void)o;
	NSError* e = nil;
	id<MTLComputePipelineState> p = [self vkComputeWithFunction:f maxTotal:0 multiple:NO icb:NO label:nil error:&e];
	h(p, nil, e);
	[p release];
}
- (void)newComputePipelineStateWithDescriptor:(MTLComputePipelineDescriptor*)d options:(MTLPipelineOption)o
	completionHandler:(MTLNewComputePipelineStateWithReflectionCompletionHandler)h {
	(void)o;
	NSError* e = nil;
	id<MTLComputePipelineState> p = [self vkComputeWithFunction:d.computeFunction maxTotal:d.maxTotalThreadsPerThreadgroup
		multiple:d.threadGroupSizeIsMultipleOfThreadExecutionWidth icb:d.supportIndirectCommandBuffers stageInput:d.stageInputDescriptor
		label:d.label error:&e];
	h(p, nil, e);
	[p release];
}
- (id<MTLSamplerState>)newSamplerStateWithDescriptor:(MTLSamplerDescriptor*)d {
	vkmtl_samplerdesc sd = { (uint32_t)d.minFilter, (uint32_t)d.magFilter, (uint32_t)d.mipFilter, (uint32_t)d.sAddressMode,
		(uint32_t)d.tAddressMode, (uint32_t)d.rAddressMode, (uint32_t)d.borderColor, d.normalizedCoordinates, d.lodMinClamp, d.lodMaxClamp,
		d.lodAverage, (uint32_t)d.maxAnisotropy, (uint32_t)d.compareFunction, d.supportArgumentBuffers };
	uint64_t id_ = vk_new_id();
	wbuf b = { 0 };
	wb_u64(&b, id_); wb_put(&b, &sd, sizeof(sd));
	uint32_t rs = 0;
	char* r = vk_call(VKMTL_SAMPLER_NEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	int32_t st = -1;
	if (r && rs >= 16) memcpy(&st, r, 4);
	if (st != 0) { VKLOG("sampler: mtlvk refused"); free(r); return nil; }
	VKMTLSamplerState* s = [[VKMTLSamplerState alloc] init];
	s->_vkid = id_;
	memcpy(&s->_rid, r + 8, 8);
	s.label = d.label;
	free(r);
	return (id<MTLSamplerState>)s;
}
enum { VK_IOSURF_CACHE_MAX = 16, VK_IOSURF_TEX_CACHE_MAX = 8, VK_IOSURF_PIN_MAX = 6 };
static const uint64_t VK_IOSURF_PIN_IDLE_NS = 2000000000ULL;
typedef struct {
	uint32_t sid;
	uint32_t hits;
	uint64_t lru;
	uint64_t last_ns;
	VKMTLBuffer* buf;
	NSMutableArray* texs;
	IOSurfaceRef pinned;
} vk_iosurf_cache_entry;
static vk_iosurf_cache_entry g_iosurf_cache[VK_IOSURF_CACHE_MAX];
static uint64_t g_iosurf_lru_seq = 0;
static int g_iosurf_pin_count = 0;
static pthread_mutex_t g_iosurf_buf_lock = PTHREAD_MUTEX_INITIALIZER;

static uint64_t vk_mono_ns(void) {
	struct timespec ts = { 0, 0 };
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static const IosurfShmTable* vk_iosurf_shm_get(void) {
	static _Atomic(uintptr_t) shm_ptr;
	uintptr_t cached = atomic_load_explicit(&shm_ptr, memory_order_acquire);
	if (cached) return (const IosurfShmTable*)cached;
	static pthread_mutex_t shm_lock = PTHREAD_MUTEX_INITIALIZER;
	pthread_mutex_lock(&shm_lock);
	cached = atomic_load_explicit(&shm_ptr, memory_order_relaxed);
	if (!cached) {
		int fd = open(IOSURF_SHM_PATH, O_RDONLY);
		if (fd >= 0) {
			struct stat st;
			if (fstat(fd, &st) == 0 && (size_t)st.st_size >= sizeof(IosurfShmTable)) {
				void* m = mmap(NULL, sizeof(IosurfShmTable), PROT_READ, MAP_SHARED, fd, 0);
				if (m != MAP_FAILED) {
					const IosurfShmTable* tbl = (const IosurfShmTable*)m;
					if (atomic_load_explicit(&tbl->magic, memory_order_acquire) == IOSURF_SHM_MAGIC
						&& tbl->version == IOSURF_SHM_VERSION
						&& tbl->slotCount == IOSURF_SHM_SLOTS) {
						atomic_store_explicit(&shm_ptr, (uintptr_t)tbl, memory_order_release);
						cached = (uintptr_t)tbl;
					} else {
						munmap(m, sizeof(IosurfShmTable));
					}
				}
			}
			close(fd);
		}
	}
	pthread_mutex_unlock(&shm_lock);
	return (const IosurfShmTable*)cached;
}

static vk_iosurf_cache_entry* vk_iosurf_find_locked(uint32_t sid) {
	for (int i = 0; i < VK_IOSURF_CACHE_MAX; i++) {
		if (g_iosurf_cache[i].buf && g_iosurf_cache[i].sid == sid) return &g_iosurf_cache[i];
	}
	return NULL;
}

typedef struct {
	id objs[VK_IOSURF_CACHE_MAX * 2 + 4];
	int n_objs;
	IOSurfaceRef surfs[VK_IOSURF_CACHE_MAX + 2];
	int n_surfs;
} vk_iosurf_garbage;

static void vk_iosurf_garbage_release(vk_iosurf_garbage* g) {
	for (int i = 0; i < g->n_objs; i++) [g->objs[i] release];
	for (int i = 0; i < g->n_surfs; i++) CFRelease(g->surfs[i]);
	g->n_objs = 0;
	g->n_surfs = 0;
}

static void vk_iosurf_sweep_locked(const IosurfShmTable* shm, uint64_t now_ns, uint32_t keep_sid, vk_iosurf_garbage* g) {
	for (int i = 0; i < VK_IOSURF_CACHE_MAX; i++) {
		vk_iosurf_cache_entry* e = &g_iosurf_cache[i];
		if (!e->buf) continue;
		if (e->pinned && e->sid != keep_sid && now_ns > e->last_ns && (now_ns - e->last_ns) >= VK_IOSURF_PIN_IDLE_NS) {
			g->surfs[g->n_surfs++] = e->pinned;
			e->pinned = NULL;
			if (g_iosurf_pin_count > 0) g_iosurf_pin_count--;
		}
		if (!e->pinned && e->sid != keep_sid && shm && !iosurf_shm_is_alive(shm, e->sid)) {
			if (e->texs) g->objs[g->n_objs++] = e->texs;
			g->objs[g->n_objs++] = e->buf;
			e->buf = nil;
			e->texs = nil;
			e->sid = 0;
			e->hits = 0;
			e->lru = 0;
			e->last_ns = 0;
		}
	}
}

// x86Sim: stage 5
- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor*)d iosurface:(IOSurfaceRef)s plane:(NSUInteger)plane slice:(NSUInteger)slice {
	(void)slice;
	return [self newTextureWithDescriptor:d iosurface:s plane:plane];
}
- (id<MTLTexture>)newTextureWithDescriptor:(MTLTextureDescriptor*)d iosurface:(IOSurfaceRef)s plane:(NSUInteger)plane {
	if (!s) return nil;
	uint32_t sid = IOSurfaceGetID(s);
	// Platforms 2: MTLSimDriver opens a shared texture (newSharedTextureWithHandle: in the client) by sending its
	// handle's surface here: a share token of newSharedTextureWithDescriptor: is that texture itself, not its pages
	pthread_mutex_lock(&g_shared_lock);
	VKMTLTexture* shared = g_shared_tex ? [[g_shared_tex objectForKey:(id)(uintptr_t)sid] retain] : nil;
	pthread_mutex_unlock(&g_shared_lock);
	if (shared) { VKLOG("IOSurface %u is a shared texture's token: that texture", sid); return (id<MTLTexture>)shared; }
	// the surface's memory in this process (mapped from iosurfaced's MemoryObject): a buffer over it (memfd, syscall
	// 599) and the plane's texture over that buffer -- the GPU renders into the same pages every process maps
	void* base = IOSurfaceGetBaseAddress(s);
	size_t alloc = IOSurfaceGetAllocSize(s);
	size_t planes = IOSurfaceGetPlaneCount(s);
	if (!base || !alloc) { VKLOG("IOSurface %u: no memory (emulated IOSurfaces are per-process: is iosurfaced running?)", sid); return nil; }
	size_t off = 0;
	if (planes) {
		if (plane >= planes) { VKLOG("IOSurface %u: invalid plane %lu (planes=%zu)", sid, (unsigned long)plane, planes); return nil; }
		void* pbase = IOSurfaceGetBaseAddressOfPlane(s, plane);
		if (!pbase || (char*)pbase < (char*)base) { VKLOG("IOSurface %u: invalid plane %lu base %p", sid, (unsigned long)plane, pbase); return nil; }
		off = (size_t)((char*)pbase - (char*)base);
	}
	size_t bpr = planes ? IOSurfaceGetBytesPerRowOfPlane(s, plane) : IOSurfaceGetBytesPerRow(s);
	// Bounded LRU keyed by monotonic IOSurfaceGetID(s) (iosurfaced never recycles IDs) so transient IOSurfaceRef
	// wrappers do not drop VKMTLBuffer/BrokerPlane between frames and trigger per-frame BUF_IMPORT + vkCreateImageView stalls.
	// Broker-plane buffers are imported by memfd in mtlvk and never dereference metalhostd's VA, so remapping the same
	// live sid at a different VA still hits the cached buffer and texture views without rebuilding them.
	const IosurfShmTable* shm = vk_iosurf_shm_get();
	uint64_t now_ns = vk_mono_ns();
	VKMTLBuffer* b = nil;
	vk_iosurf_garbage garbage = { .n_objs = 0, .n_surfs = 0 };
	pthread_mutex_lock(&g_iosurf_buf_lock);
	vk_iosurf_sweep_locked(shm, now_ns, sid, &garbage);
	vk_iosurf_cache_entry* hit = vk_iosurf_find_locked(sid);
	if (hit && !hit->buf->_copied && hit->buf->_length == alloc && (hit->buf->_brokerPlane || hit->buf->_contents == base)) {
		hit->lru = ++g_iosurf_lru_seq;
		hit->last_ns = now_ns;
		if (hit->hits < UINT32_MAX) hit->hits++;
		if (!hit->pinned && hit->hits >= 2 && g_iosurf_pin_count < VK_IOSURF_PIN_MAX) {
			hit->pinned = (IOSurfaceRef)CFRetain(s);
			g_iosurf_pin_count++;
		}
		b = [hit->buf retain];
	}
	pthread_mutex_unlock(&g_iosurf_buf_lock);
	vk_iosurf_garbage_release(&garbage);
	if (!b) {
		b = [[VKMTLBuffer alloc] initWithPointer:base length:alloc options:MTLResourceStorageModeShared owned:0];
		if (!b) return nil;
		if (b->_copied) {
			VKLOG("IOSurface %u: mtlvk could not import its pages: the texture is a copy", sid);
		} else {
			pthread_mutex_lock(&g_iosurf_buf_lock);
			vk_iosurf_sweep_locked(shm, now_ns, sid, &garbage);
			vk_iosurf_cache_entry* slot = vk_iosurf_find_locked(sid);
			if (slot && !slot->buf->_copied && slot->buf->_length == alloc && (slot->buf->_brokerPlane || slot->buf->_contents == base)) {
				slot->lru = ++g_iosurf_lru_seq;
				slot->last_ns = now_ns;
				if (slot->hits < UINT32_MAX) slot->hits++;
				garbage.objs[garbage.n_objs++] = b;
				b = [slot->buf retain];
			} else {
				if (!slot) {
					slot = &g_iosurf_cache[0];
					for (int i = 0; i < VK_IOSURF_CACHE_MAX; i++) {
						if (!g_iosurf_cache[i].buf) { slot = &g_iosurf_cache[i]; break; }
						if (g_iosurf_cache[i].lru < slot->lru) slot = &g_iosurf_cache[i];
					}
				}
				if (slot->texs) garbage.objs[garbage.n_objs++] = slot->texs;
				if (slot->buf) garbage.objs[garbage.n_objs++] = slot->buf;
				if (slot->pinned) {
					garbage.surfs[garbage.n_surfs++] = slot->pinned;
					slot->pinned = NULL;
					if (g_iosurf_pin_count > 0) g_iosurf_pin_count--;
				}
				slot->sid = sid;
				slot->hits = 1;
				slot->lru = ++g_iosurf_lru_seq;
				slot->last_ns = now_ns;
				slot->buf = [b retain];
				slot->texs = nil;
			}
			pthread_mutex_unlock(&g_iosurf_buf_lock);
			vk_iosurf_garbage_release(&garbage);
		}
	}
	VKMTLTexture* t = nil;
	if (!b->_copied) {
		// Cache acyclic VKMTLTexBacking per monotonic IOSurfaceID (up to 4 descriptors/planes) to eliminate
		// per-frame synchronous VKMTL_TEX_NEW_BUF round-trips + vkCreateImageView stalls on swapchain surfaces.
		vkmtl_texdesc td = vk_make_texdesc(d);
		BOOL planar = planes > 0;
		BOOL brokerSynced = b->_brokerPlane && vk_pending() != NULL;
		VKMTLTexBacking* backing = nil;
		pthread_mutex_lock(&g_iosurf_buf_lock);
		vk_iosurf_cache_entry* slot = vk_iosurf_find_locked(sid);
		if (slot && slot->buf == b) {
			slot->lru = ++g_iosurf_lru_seq;
			for (VKMTLTexBacking* e in slot->texs) {
				if (e->_buffer == b && e->_offset == off && e->_bpr == bpr && e->_plane == plane
					&& e->_planar == planar && e->_brokerSynced == brokerSynced && vk_texdesc_eq(&e->_td, &td)) {
					backing = [e retain];
					break;
				}
			}
		}
		pthread_mutex_unlock(&g_iosurf_buf_lock);
		if (!backing) {
			VKMTLTexBacking* nb = [[VKMTLTexBacking alloc] init];
			nb->_vkid = vk_new_id();
			nb->_buffer = [b retain];
			nb->_td = td;
			nb->_offset = off;
			nb->_bpr = bpr;
			nb->_plane = plane;
			nb->_planar = planar;
			nb->_brokerSynced = brokerSynced;
			wbuf wb = { 0 };
			wb_u64(&wb, nb->_vkid); wb_u64(&wb, b->_vkid); wb_put(&wb, &td, sizeof(td));
			wb_u64(&wb, off); wb_u64(&wb, bpr); wb_u32(&wb, 1); wb_u32(&wb, planar);
			if (brokerSynced) wb_u32(&wb, 1);
			uint32_t rs = 0;
			int32_t* r = vk_call(VKMTL_TEX_NEW_BUF, wb.p, (uint32_t)wb.n, &rs);
			free(wb.p);
			if (!r || rs < 4 || r[0] != 0) {
				VKLOG("texture %llu over buffer %llu: mtlvk refused (format %lu %lux%lu usage %#lx, IOSurface)",
					nb->_vkid, b->_vkid, (unsigned long)d.pixelFormat, (unsigned long)d.width,
					(unsigned long)d.height, (unsigned long)d.usage);
				free(r);
				nb->_vkid = 0;
				[nb release];
				[b release];
				return nil;
			}
			if (rs >= 16) memcpy(&nb->_rid, (char*)r + 8, 8);
			free(r);
			VKMTLTexBacking* evicted = nil;
			VKMTLTexBacking* dup = nil;
			pthread_mutex_lock(&g_iosurf_buf_lock);
			vk_iosurf_cache_entry* curSlot = vk_iosurf_find_locked(sid);
			if (curSlot && curSlot->buf == b) {
				curSlot->lru = ++g_iosurf_lru_seq;
				for (VKMTLTexBacking* e in curSlot->texs) {
					if (e->_buffer == b && e->_offset == off && e->_bpr == bpr && e->_plane == plane
						&& e->_planar == planar && e->_brokerSynced == brokerSynced && vk_texdesc_eq(&e->_td, &td)) {
						backing = [e retain];
						break;
					}
				}
				if (backing) {
					dup = nb;
				} else {
					if (!curSlot->texs) curSlot->texs = [[NSMutableArray alloc] initWithCapacity:VK_IOSURF_TEX_CACHE_MAX];
					if (curSlot->texs.count >= VK_IOSURF_TEX_CACHE_MAX) {
						evicted = [curSlot->texs[0] retain];
						[curSlot->texs removeObjectAtIndex:0];
					}
					[curSlot->texs addObject:nb];
					backing = nb;
				}
			} else {
				backing = nb;
			}
			pthread_mutex_unlock(&g_iosurf_buf_lock);
			[dup release];
			[evicted release];
		}
		t = [[VKMTLTexture alloc] initWithDescriptor:d backing:backing iosurface:s];
		[backing release];
	} else {
		t = [[VKMTLTexture alloc] initWithDescriptor:d buffer:b offset:off bytesPerRow:bpr iosurface:s plane:plane planar:planes > 0];
	}
	VKTRACE("IOSurface %u '%.4s' %zux%zu plane %lu -> texture %llu", sid, (char*)&(OSType){ IOSurfaceGetPixelFormat(s) },
		IOSurfaceGetWidth(s), IOSurfaceGetHeight(s), (unsigned long)plane, t ? t->_vkid : 0);
	[b release];
	return (id<MTLTexture>)t;
}
- (id<MTLDepthStencilState>)newDepthStencilStateWithDescriptor:(MTLDepthStencilDescriptor*)d {
	vkmtl_dssdesc dd = { (uint32_t)d.depthCompareFunction, d.depthWriteEnabled };
	MTLStencilDescriptor* faces[2] = { d.frontFaceStencil, d.backFaceStencil };
	vkmtl_stencil* out[2] = { &dd.front, &dd.back };
	for (int i = 0; i < 2; i++) {
		MTLStencilDescriptor* f = faces[i];
		if (!f) continue;
		*out[i] = (vkmtl_stencil){ 1, (uint32_t)f.stencilCompareFunction, (uint32_t)f.stencilFailureOperation, (uint32_t)f.depthFailureOperation,
			(uint32_t)f.depthStencilPassOperation, f.readMask, f.writeMask, 0 };
	}
	uint64_t id_ = vk_new_id();
	wbuf b = { 0 };
	wb_u64(&b, id_); wb_put(&b, &dd, sizeof(dd));
	uint32_t rs = 0;
	int32_t* r = vk_call(VKMTL_DSS_NEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	if (!r || rs < 4 || r[0] != 0) { VKLOG("depth-stencil state: mtlvk refused"); free(r); return nil; }
	free(r);
	VKMTLDepthStencilState* s = [[VKMTLDepthStencilState alloc] init];
	s->_vkid = id_;
	s.label = d.label;
	return (id<MTLDepthStencilState>)s;
}
- (id<MTLRenderPipelineState>)vkRenderWithDescriptor:(MTLRenderPipelineDescriptor*)d error:(NSError**)error {
	id vf = d.vertexFunction, ff = d.fragmentFunction;
	if (![vf isKindOfClass:[VKMTLFunction class]] || (ff && ![ff isKindOfClass:[VKMTLFunction class]])) {
		VKLOG("render pipeline: functions %s/%s are not ours", vf ? class_getName([vf class]) : "nil", ff ? class_getName([ff class]) : "nil");
		if (error) *error = vk_error(MTLLibraryErrorDomain, MTLLibraryErrorInternal, "no function", 11);
		return nil;
	}
	vkmtl_rpsdesc rd;
	memset(&rd, 0, sizeof(rd));
	rd.vertexFunction = vid(vf); rd.fragmentFunction = vid(ff);
	for (int i = 0; i < 8; i++) {
		MTLRenderPipelineColorAttachmentDescriptor* c = d.colorAttachments[i];
		if (!c || c.pixelFormat == MTLPixelFormatInvalid) continue;
		rd.color[i] = (vkmtl_colorattachment){ (uint32_t)c.pixelFormat, c.blendingEnabled, (uint32_t)c.sourceRGBBlendFactor,
			(uint32_t)c.destinationRGBBlendFactor, (uint32_t)c.rgbBlendOperation, (uint32_t)c.sourceAlphaBlendFactor,
			(uint32_t)c.destinationAlphaBlendFactor, (uint32_t)c.alphaBlendOperation, (uint32_t)c.writeMask, 0 };
	}
	rd.depthFormat = (uint32_t)d.depthAttachmentPixelFormat; rd.stencilFormat = (uint32_t)d.stencilAttachmentPixelFormat;
	rd.rasterSampleCount = (uint32_t)(d.rasterSampleCount ?: 1);
	rd.alphaToCoverage = d.alphaToCoverageEnabled; rd.alphaToOne = d.alphaToOneEnabled;
	rd.rasterizationEnabled = d.rasterizationEnabled;
	rd.inputPrimitiveTopology = (uint32_t)d.inputPrimitiveTopology;
	wbuf lay = { 0 }, att = { 0 };
	MTLVertexDescriptor* vd = d.vertexDescriptor;
	uint32_t used = 0;  // layouts the attributes use
	for (uint32_t i = 0; vd && i < 31; i++) {
		MTLVertexAttributeDescriptor* a = vd.attributes[i];
		if (!a || a.format == MTLVertexFormatInvalid) continue;
		vkmtl_vattr va = { i, (uint32_t)a.format, (uint32_t)a.offset, (uint32_t)a.bufferIndex };
		wb_put(&att, &va, sizeof(va));
		rd.nattrs++;
		if (a.bufferIndex < 32) used |= 1u << a.bufferIndex;
	}
	for (uint32_t i = 0; vd && i < 31; i++) {
		MTLVertexBufferLayoutDescriptor* l = vd.layouts[i];
		if (!l || !(used & (1u << i))) continue;
		vkmtl_vlayout vl = { i, (uint32_t)l.stride, (uint32_t)l.stepFunction, (uint32_t)l.stepRate };
		wb_put(&lay, &vl, sizeof(vl));
		rd.nlayouts++;
	}
	rd.hasVertexDescriptor = rd.nattrs > 0;
	uint64_t id_ = vk_new_id();
	wbuf b = { 0 };
	wb_u64(&b, id_); wb_put(&b, &rd, sizeof(rd));
	if (lay.n) wb_put(&b, lay.p, lay.n);
	if (att.n) wb_put(&b, att.p, att.n);
	free(lay.p); free(att.p);
	uint32_t rs = 0;
	char* r = vk_call(VKMTL_RPS_NEW, b.p, (uint32_t)b.n, &rs);
	free(b.p);
	int32_t st = -1;
	if (r && rs >= 8) memcpy(&st, r, 4);
	if (st != 0) {
		NSError* e = vk_reply_error(MTLLibraryErrorDomain, MTLLibraryErrorCompileFailure, r, rs, 8);
		VKLOG("render pipeline %s/%s: mtlvk refused: %s", [vf name].UTF8String, ff ? [ff name].UTF8String : "-", e.localizedDescription.UTF8String);
		if (error) *error = e;
		free(r);
		return nil;
	}
	uint32_t vtxWriteMask = ~0u, fragWriteMask = ~0u;
	uint8_t writesUnbound = 1u;
	if ((g_server_caps & VKMTL_CAP_SHADER_WRITE_MASKS) != 0u && rs >= 20) {
		uint32_t wm[3]; memcpy(wm, r + 8, 12);
		vtxWriteMask = wm[0];
		fragWriteMask = wm[1];
		writesUnbound = (wm[2] & 1u) ? 1u : 0u;
	}
	free(r);
	VKMTLRenderPipelineState* p = [[VKMTLRenderPipelineState alloc] init];
	p->_vkid = id_;
	p->_vtxWriteMask = vtxWriteMask;
	p->_fragWriteMask = fragWriteMask;
	p->_writesUnbound = writesUnbound;
	p.label = d.label;
	VKTRACE("render pipeline %llu: %s/%s", id_, [vf name].UTF8String, ff ? [ff name].UTF8String : "-");
	return (id<MTLRenderPipelineState>)p;
}
- (id<MTLRenderPipelineState>)newRenderPipelineStateWithDescriptor:(MTLRenderPipelineDescriptor*)d error:(NSError**)error {
	return [self vkRenderWithDescriptor:d error:error];
}
- (id<MTLRenderPipelineState>)newRenderPipelineStateWithDescriptor:(MTLRenderPipelineDescriptor*)d options:(MTLPipelineOption)o
	reflection:(MTLAutoreleasedRenderPipelineReflection*)refl error:(NSError**)error {
	(void)o;
	if (refl) *refl = nil;
	return [self vkRenderWithDescriptor:d error:error];
}
- (void)newRenderPipelineStateWithDescriptor:(MTLRenderPipelineDescriptor*)d completionHandler:(MTLNewRenderPipelineStateCompletionHandler)h {
	NSError* e = nil;
	id<MTLRenderPipelineState> p = [self vkRenderWithDescriptor:d error:&e];
	h(p, e);
	[p release];
}
- (void)newRenderPipelineStateWithDescriptor:(MTLRenderPipelineDescriptor*)d options:(MTLPipelineOption)o
	completionHandler:(MTLNewRenderPipelineStateWithReflectionCompletionHandler)h {
	(void)o;
	NSError* e = nil;
	id<MTLRenderPipelineState> p = [self vkRenderWithDescriptor:d error:&e];
	h(p, nil, e);
	[p release];
}
- (void)getDefaultSamplePositions:(MTLSamplePosition*)p count:(NSUInteger)n {
	for (NSUInteger i = 0; i < n; i++) p[i] = MTLSamplePositionMake(0.5f, 0.5f);
}
@end

// ---------------------------------------------------------------------------------------------------------
// MTLCreateSystemDefaultDevice / MTLCopyAllDevices in this process

// Methods of Metal.framework's _MTLDevice that don't depend on the device (the pipeline-descriptor
// deserializers MetalSerializer calls on its device): added to VKMTLDevice with Apple's implementation.
static void vk_register_protocols(void) {
	struct { const char* cls; Protocol* proto; } map[] = {
		{ "VKMTLDevice", @protocol(MTLDevice) },
		{ "VKMTLBuffer", @protocol(MTLBuffer) },
		{ "VKMTLTexture", @protocol(MTLTexture) },
		{ "VKMTLLibrary", @protocol(MTLLibrary) },
		{ "VKMTLFunction", @protocol(MTLFunction) },
		{ "VKMTLCommandQueue", @protocol(MTLCommandQueue) },
		{ "VKMTLCommandBuffer", @protocol(MTLCommandBuffer) },
		{ "VKMTLRenderPipelineState", @protocol(MTLRenderPipelineState) },
		{ "VKMTLComputePipelineState", @protocol(MTLComputePipelineState) },
		{ "VKMTLDepthStencilState", @protocol(MTLDepthStencilState) },
		{ "VKMTLSamplerState", @protocol(MTLSamplerState) },
		{ "VKMTLBlitCommandEncoder", @protocol(MTLBlitCommandEncoder) },
		{ "VKMTLComputeCommandEncoder", @protocol(MTLComputeCommandEncoder) },
		{ "VKMTLRenderCommandEncoder", @protocol(MTLRenderCommandEncoder) },
		{ "VKMTLSharedEvent", @protocol(MTLSharedEvent) },
		{ "VKMTLSharedEvent", @protocol(MTLEvent) },
		{ "VKMTLFence", @protocol(MTLFence) },
		{ "VKMTLHeap", @protocol(MTLHeap) },
		{ "VKMTLArgumentEncoder", @protocol(MTLArgumentEncoder) },
		{ NULL, NULL },
	};
	for (int i = 0; map[i].cls; i++) {
		Class c = objc_getClass(map[i].cls);
		if (c && map[i].proto) class_addProtocol(c, map[i].proto);
	}
	struct { const char* cls; const char* spi; } spi_map[] = {
		{ "VKMTLDevice", "MTLDeviceSPI" },
		{ "VKMTLBuffer", "MTLBufferSPI" },
		{ "VKMTLTexture", "MTLTextureSPI" },
		{ "VKMTLLibrary", "MTLLibrarySPI" },
		{ "VKMTLFunction", "MTLFunctionSPI" },
		{ "VKMTLCommandQueue", "MTLCommandQueueSPI" },
		{ "VKMTLCommandBuffer", "MTLCommandBufferSPI" },
		{ "VKMTLBlitCommandEncoder", "MTLBlitCommandEncoderSPI" },
		{ "VKMTLComputeCommandEncoder", "MTLComputeCommandEncoderSPI" },
		{ "VKMTLRenderCommandEncoder", "MTLRenderCommandEncoderSPI" },
		{ NULL, NULL },
	};
	for (int i = 0; spi_map[i].cls; i++) {
		Class c = objc_getClass(spi_map[i].cls);
		Protocol* p = objc_getProtocol(spi_map[i].spi);
		if (c && p) class_addProtocol(c, p);
	}
}

static void vk_borrow_device_methods(void) {
	Class from = objc_getClass("_MTLDevice"), to = objc_getClass("VKMTLDevice");
	const char* sels[] = { "newComputePipelineDescriptorWithSerializedData:deserializationContext:",
		"newRenderPipelineDescriptorWithSerializedData:deserializationContext:",
		"newTileRenderPipelineDescriptorWithSerializedData:deserializationContext:",
		"newMeshRenderPipelineDescriptorWithSerializedData:deserializationContext:", NULL };
	for (int i = 0; sels[i]; i++) {
		Method m = from ? class_getInstanceMethod(from, sel_registerName(sels[i])) : NULL;
		if (m) class_addMethod(to, method_getName(m), method_getImplementation(m), method_getTypeEncoding(m));
		else VKLOG("_MTLDevice has no %s", sels[i]);
	}
}

// Platforms 2 debug: SIGUSR2 writes slice 0 of every live shared texture (4-byte formats) to
// /Volumes/SystemRoot/tmp/vkshared-<surface id>-<format>-<w>x<h>.raw
static void vk_dump_shared(void) {
	pthread_mutex_lock(&g_shared_lock);
	NSMutableArray* texs = [NSMutableArray array];
	if (g_shared_tex) {
		NSMapEnumerator e = NSEnumerateMapTable(g_shared_tex);
		void *k, *v;
		while (NSNextMapEnumeratorPair(&e, &k, &v)) if (v) [texs addObject:@[ @((uintptr_t)k), (id)v ]];
		NSEndMapTableEnumeration(&e);
	}
	pthread_mutex_unlock(&g_shared_lock);
	for (NSArray* kt in texs) {
		VKMTLTexture* t = kt[1];
		NSUInteger w = t.width, h = t.height, f = t.pixelFormat;
		if (f != 70 && f != 71 && f != 80 && f != 81 && f != 90 && f != 94 && f != 252 && f != 55) continue;  // 4-byte texels
		size_t n = w * 4 * h;
		void* buf = malloc(n);
		if (!buf) continue;
		[t getBytes:buf bytesPerRow:w * 4 bytesPerImage:n fromRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0 slice:0];
		char path[200];
		snprintf(path, sizeof path, "/Volumes/SystemRoot/tmp/vkshared-%lu-%lu-%lux%lu.raw", [kt[0] unsignedLongValue], (unsigned long)f, (unsigned long)w, (unsigned long)h);
		FILE* fp = fopen(path, "wb");
		if (fp) { fwrite(buf, 1, n, fp); fclose(fp); }
		free(buf);
		VKLOG("dumped shared texture %s", path);
	}
}

static pthread_once_t g_once = PTHREAD_ONCE_INIT;
static void vk_make_device(void) {
	if (!g_direct_mode) {
		signal(SIGUSR2, SIG_IGN);
		static dispatch_source_t src;
		src = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGUSR2, 0, dispatch_get_global_queue(0, 0));
		dispatch_source_set_event_handler(src, ^{ @autoreleasepool { vk_dump_shared(); } });
		dispatch_resume(src);
	}
	g_verbose = getenv("X86SIM_VKMTL_LOG") != NULL;
	g_probe_caps = getenv("X86SIM_VKMTL_PROBE_CAPS") != NULL;
	g_dump_libs = getenv("X86SIM_VKMTL_DUMP") != NULL;
	const char* poc = getenv("X86SIM_VKMTL_PRESENT_ON_COMPLETE");
	// In direct mode, present drawables on command-buffer completion by default so backboardd does not
	// overlap on Lavapipe's single VkQueue before the app's command buffer finishes (override with =0).
	g_present_on_complete = poc ? (atoi(poc) != 0) : (g_direct_mode != 0);
	vk_hook_constant_values();
	vk_register_protocols();
	vk_borrow_device_methods();
	g_internal_completion_queue = dispatch_queue_create("vkmtl.completion.internal", DISPATCH_QUEUE_SERIAL);
	g_completion_queue = dispatch_queue_create("vkmtl.completion", DISPATCH_QUEUE_SERIAL);
	if (vk_connect() < 0) return;
	uint32_t hello[3] = { VKMTL_VERSION, (uint32_t)getpid(), VKMTL_CAP_PUSH_READBACK | VKMTL_CAP_SHADER_WRITE_MASKS };
	uint32_t rs = 0;
	char* r = vk_call(VKMTL_HELLO, hello, sizeof(hello), &rs);
	if (!r || rs < 32) { VKLOG("mtlvk did not answer HELLO"); free(r); return; }
	VKMTLDevice* d = [[VKMTLDevice alloc] init];
	memcpy(&d->_registryID, r, 8); memcpy(&d->_workingSet, r + 8, 8); memcpy(&d->_maxBufferLength, r + 16, 8);
	uint32_t unified, nl; memcpy(&unified, r + 24, 4); memcpy(&nl, r + 28, 4);
	d->_unified = unified != 0;
	d->_name = [[NSString alloc] initWithBytes:r + 32 length:MIN(nl, rs - 32) encoding:NSUTF8StringEncoding];
	uint32_t caps = 0;
	if (rs >= 36 && nl <= rs - 36) memcpy(&caps, r + 32 + nl, 4);
	g_server_caps = caps;
	d->_linearAlignment = 256;
	if (rs >= 40 && nl <= rs - 40) {
		uint32_t align = 0;
		memcpy(&align, r + 36 + nl, 4);
		if (align >= 16 && align <= 4096 && (align & (align - 1)) == 0) d->_linearAlignment = align;
	}
	free(r);
	// MTLDeviceFeatureProfile: 10001 = Mac2 + Common3 (a non-Apple GPU Mac: no tile shaders/imageblocks).
	// The client derives its GPU families and limits from this value alone (PROTOCOL.md section 1).
	// In direct mode for backboardd, match MTLSimDevice's Common1-only profile by default so QuartzCore keeps
	// its Vfx/Xc + VfxU10/TimgXc_Isrc shaders (preserving mtlvk quad_fast clear-fold & blit-bypass wins).
	const char* simCapsEnv = getenv("X86SIM_VKMTL_SIM_CAPS");
	const char* prog = getprogname();
	BOOL defaultSimCaps = g_direct_mode && prog && strcmp(prog, "backboardd") == 0;
	d->_simCaps = simCapsEnv ? (atoi(simCapsEnv) != 0) : defaultSimCaps;
	const char* prof = getenv("X86SIM_METAL_PROFILE");
	d->_profile = prof ? strtoul(prof, NULL, 0) : (d->_simCaps ? 1 : 10001);
	d->_vkid = vk_new_id();
	g_device = d;
	VKLOG("device \"%s\" registryID %#llx featureProfile %lu linearAlign %lu simCaps %d caps %#x", d->_name.UTF8String, d->_registryID, (unsigned long)d->_profile, (unsigned long)d->_linearAlignment, d->_simCaps ? 1 : 0, caps);
}

id<MTLDevice> VKMTLCreateSystemDefaultDevice(void) {
	pthread_once(&g_once, vk_make_device);
	return [(id<MTLDevice>)g_device retain];
}
NSArray* VKMTLCopyAllDevices(void) {
	pthread_once(&g_once, vk_make_device);
	return g_device ? [[NSArray alloc] initWithObjects:g_device, nil] : [[NSArray alloc] init];
}

// Points every GOT entry of `image_name_part` images that holds `real` at `ours` (the images bind
// MTLCreateSystemDefaultDevice from Metal.framework; chained fixups are resolved at load, so a scan for the
// bound value finds them).
int VKMTLRebind(const char* image_name_part, void* real, void* ours) {
	int patched = 0;
	for (uint32_t i = 0; i < _dyld_image_count(); i++) {
		const char* name = _dyld_get_image_name(i);
		if (!name || !strstr(name, image_name_part)) continue;
		const struct mach_header_64* mh = (const struct mach_header_64*)_dyld_get_image_header(i);
		intptr_t slide = _dyld_get_image_vmaddr_slide(i);
		const struct load_command* lc = (const struct load_command*)(mh + 1);
		for (uint32_t c = 0; c < mh->ncmds; c++, lc = (const struct load_command*)((const char*)lc + lc->cmdsize)) {
			if (lc->cmd != LC_SEGMENT_64) continue;
			const struct segment_command_64* seg = (const struct segment_command_64*)lc;
			if (strncmp(seg->segname, "__DATA", 6) != 0 && strcmp(seg->segname, "__AUTH_CONST") != 0) continue;
			const struct section_64* sect = (const struct section_64*)(seg + 1);
			for (uint32_t s = 0; s < seg->nsects; s++) {
				uint32_t type = sect[s].flags & SECTION_TYPE;
				if (type != S_NON_LAZY_SYMBOL_POINTERS && type != S_LAZY_SYMBOL_POINTERS && strcmp(sect[s].sectname, "__got") != 0 &&
					strcmp(sect[s].sectname, "__auth_got") != 0) continue;
				void** p = (void**)(sect[s].addr + slide);
				size_t n = sect[s].size / sizeof(void*);
				for (size_t k = 0; k < n; k++) {
					if (p[k] != real) continue;
					long raw_ps = sysconf(_SC_PAGESIZE);
					size_t ps = raw_ps > 0 ? (size_t)raw_ps : 4096u;
					uintptr_t page = (uintptr_t)&p[k] & ~(uintptr_t)(ps - 1u);
					mprotect((void*)page, ps, PROT_READ | PROT_WRITE);
					p[k] = ours;
					patched++;
				}
			}
		}
	}
	return patched;
}
