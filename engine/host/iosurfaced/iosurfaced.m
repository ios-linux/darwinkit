// x86Sim: iosurfaced -- the simulator's "com.apple.IOSurface.Remote" service (Darling side).
//
// On a Mac, CoreSimulator's SimRenderServer hosts IOSurfaceRemoteServer and every simulator process's
// IOSurface.framework talks to it (docs/protocols/IOSURFACE.md). Here the simulator's own IOSurface clients
// talk to this process instead: a launchd job of the device (core mksimdevice.rs, X86SIM_IOSURFACE=1).
//
// Surfaces are mmap(MAP_SHARED|MAP_ANON) memory handed out as xpc_shmem ("MemoryObject"). darlingserver moves
// shared anonymous memory into a memfd when it is first shared, so every process that maps the surface (and
// mtlvk, via syscall 599 in metalhostd) sees the same pages.
//
// State: global table of surfaces (id -> Surf), per-connection reference counts (released when the
// connection goes away), mach ports minted by CreateMachPort (we keep the receive right; a lookup by port
// finds the surface by the port's name in our space). A minted port keeps its surface alive, as a Mach port to a
// kernel IOSurface does on a Mac: the surface is freed only once no connection references it and the port has no
// senders left (MACH_NOTIFY_NO_SENDERS). Otherwise a surface handed to another process by port (VisionKit's
// ImageAnalyzer -> mediaanalysisd) was gone, released by its creator, before the receiver looked it up.
#import <Foundation/Foundation.h>
#import <xpc/xpc.h>
#import <mach/mach.h>
#import <mach/notify.h>
#import <sys/mman.h>
#import <stdatomic.h>
#import <fcntl.h>
#import <errno.h>
#import <string.h>
#import <stdlib.h>
#import <sys/stat.h>
#import <mach/mach_time.h>

extern xpc_connection_t x86_xpc_connection_create_mach_service(const char* name, dispatch_queue_t q, uint64_t flags)
	__asm__("_xpc_connection_create_mach_service");
// mach_msg is marked unavailable on tvOS / watchOS (the symbol is there): receive the no-senders notification with it
extern mach_msg_return_t x86_mach_msg(mach_msg_header_t* msg, mach_msg_option_t option, mach_msg_size_t send_size,
	mach_msg_size_t rcv_size, mach_port_name_t rcv_name, mach_msg_timeout_t timeout, mach_port_name_t notify)
	__asm__("_mach_msg");
extern void x86_mach_msg_destroy(mach_msg_header_t* msg) __asm__("_mach_msg_destroy");
extern pid_t x86_xpc_connection_get_pid(xpc_connection_t c) __asm__("_xpc_connection_get_pid");
extern xpc_object_t xpc_shmem_create(void* region, size_t length);
extern size_t xpc_shmem_map(xpc_object_t xshmem, void** region);
extern CFDataRef IOCFSerialize(CFTypeRef object, CFOptionFlags options);
extern CFTypeRef IOCFUnserializeBinary(const char* buffer, size_t bufferSize, CFAllocatorRef allocator,
	CFOptionFlags options, CFStringRef* errorString);

#define kIOReturnUnsupported 0xE00002C7u
#define kIOReturnNotFound    0xE00002F0u
#define kIOReturnBadArgument 0xE00002C2u
#define kIOReturnNoMemory    0xE00002BDu
#define kIOReturnTimeout     0xE00002D6u
#define kIOReturnNoSpace     0xE00002C3u

#include "iosurfaced_shm.h"
#include "vkmtl_event_ipc.h"

#pragma pack(push, 1)
typedef struct {
	uint32_t one, offsetMask, bprMask, maxBpr, maxWidth, maxHeight;
	uint64_t unknown, flags;
} Limits;
#pragma pack(pop)
_Static_assert(sizeof(Limits) == 0x28, "Limits");

#define MAXPLANES IOSURF_MAXPLANES
typedef struct Surf {
	uint32_t id;
	void* mem;          // page-aligned mapping
	size_t mapsize;     // round_page(alloc)
	uint64_t gpuObject;
	xpc_object_t memory;
	bool clientMem;     // ClientProvidedShmem: unmap only
	SurfaceState st;
	PlaneState planes[MAXPLANES];
	IosurfShmSlot* shmSlot;
	CFMutableDictionaryRef values;
	xpc_object_t bulk;  // SetBulkAttachments keys
	mach_port_t port;   // receive right minted by CreateMachPort
	bool senders;       // port's no-senders notification armed (send rights may be out there)
	dispatch_source_t nsSrc;  // receives that notification on the port itself
	int refs;           // sum of all connections' references
	int useCount, catUse[16];
	uint32_t yuvMatrix;
} Surf;

static NSMutableDictionary<NSNumber*, NSValue*>* gByID;    // id -> Surf*
static NSMutableDictionary<NSNumber*, NSNumber*>* gByPort; // port name -> id
static dispatch_queue_t gSignalQueue;
static uint32_t gNextID = 1;
static bool gLog;

#define LOG(...) do { if (gLog) fprintf(stderr, "iosurfaced: " __VA_ARGS__); } while (0)


static Surf* surfFor(uint32_t sid) { return (Surf*)[gByID[@(sid)] pointerValue]; }

static uint64_t num(CFDictionaryRef d, const char* key, uint64_t dflt) {
	CFStringRef k = CFStringCreateWithCString(NULL, key, kCFStringEncodingUTF8);
	CFTypeRef v = CFDictionaryGetValue(d, k);
	CFRelease(k);
	if (!v) return dflt;
	if (CFGetTypeID(v) == CFNumberGetTypeID()) {
		int64_t x = 0;
		CFNumberGetValue(v, kCFNumberSInt64Type, &x);
		return (uint64_t)x;
	}
	if (CFGetTypeID(v) == CFBooleanGetTypeID()) return CFBooleanGetValue(v);
	return dflt;
}
static bool has(CFDictionaryRef d, const char* key) {
	CFStringRef k = CFStringCreateWithCString(NULL, key, kCFStringEncodingUTF8);
	bool r = CFDictionaryContainsKey(d, k);
	CFRelease(k);
	return r;
}
static uint32_t align64(uint64_t x) { return (uint32_t)((x + 63) & ~63ull); }
// x86Sim: a row pitch the client leaves to us is a multiple of 256 bytes, the pitch AMD's Vulkan driver (RADV) lays a
// DRM_FORMAT_MOD_LINEAR image at: mtlvk then renders and samples the surface in place over its pages, where at 64 it
// copied every full-screen surface into an image of its own and back at each command buffer (about 18 MB a frame on an
// iPad). Clients read IOSurfaceGetBytesPerRow, which was already padded (64); at most 252 bytes more a row.
static uint32_t align_row(uint64_t x) { return (uint32_t)((x + 255) & ~255ull); }

static _Atomic uint32_t* gPending;
static IosurfShmTable* gShm;
#include "broker_plane.h"
#include "surface_memory.h"

static void surfFree(Surf* s) {
	LOG("free surface %u\n", s->id);
	iosurf_shm_unpublish(s->shmSlot);
	s->shmSlot = NULL;
	[gByID removeObjectForKey:@(s->id)];
	if (s->port) {
		[gByPort removeObjectForKey:@(s->port)];
		// #640: release the receive right inside the source's cancel handler so the port
		// never vanishes while libdispatch is still monitoring it.
		mach_port_t port = s->port;
		if (s->nsSrc) dispatch_source_set_cancel_handler(s->nsSrc, ^{ mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1); });
		else mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
	}
	if (s->nsSrc) { dispatch_source_cancel(s->nsSrc); dispatch_release(s->nsSrc); }
	bool canPool = !s->clientMem &&
	    (!gPending || atomic_load(&gPending[s->id % IOSURF_PENDING_N]) == 0);
	if (!canPool || !parkGPUPlane(s)) {
		releaseGPU(s->gpuObject);
		if (s->memory) xpc_release(s->memory);
		if (s->mem) munmap(s->mem, s->mapsize);
	}
	if (s->values) CFRelease(s->values);
	if (s->bulk) xpc_release(s->bulk);
	free(s);
}

// Infer element byte size from well-known packed pixel formats when IOSurfaceBytesPerElement is omitted,
// matching Apple's IOSurfaceRemoteServer defaults so broker plane checks see the true element width.
static uint32_t defaultBpeForPixelFormat(uint32_t pf) {
	switch (pf) {
	case 0x42475241u: /* 'BGRA' */
	case 0x52474241u: /* 'RGBA' */
	case 0x6c313072u: /* 'l10r' kCVPixelFormatType_ARGB2101010LEPacked */
		return 4;
	case 0x52476841u: /* 'RGhA' kCVPixelFormatType_64RGBAHalf */
		return 8;
	default:
		return 1;
	}
}

// properties -> layout (docs/protocols/IOSURFACE.md section 5, after IOSurfaceClientCreate_Emulated)
static uint32_t surfCreate(CFDictionaryRef props, xpc_object_t clientShmem, Surf** out) {
	Surf* s = calloc(1, sizeof(Surf));
	uint32_t W = (uint32_t)num(props, "IOSurfaceWidth", 0), H = (uint32_t)num(props, "IOSurfaceHeight", 0);
	uint32_t pf = (uint32_t)num(props, "IOSurfacePixelFormat", 0);
	uint32_t defaultBpe = defaultBpeForPixelFormat(pf);
	uint32_t bpe = has(props, "IOSurfaceBytesPerElement")
		? (uint32_t)num(props, "IOSurfaceBytesPerElement", defaultBpe)
		: defaultBpe;
	uint32_t ew = (uint32_t)num(props, "IOSurfaceElementWidth", 1), eh = (uint32_t)num(props, "IOSurfaceElementHeight", 1);
	if (!bpe) bpe = defaultBpe;
	if (!ew) ew = 1;
	if (!eh) eh = 1;
	uint32_t offset = (uint32_t)num(props, "IOSurfaceOffset", 0);
	uint32_t explicitBprVal = has(props, "IOSurfaceBytesPerRow") ? (uint32_t)num(props, "IOSurfaceBytesPerRow", 0) : 0;
	bool hasExplicitBpr = explicitBprVal != 0;
	uint32_t bpr = hasExplicitBpr ? explicitBprVal
	                              : align_row((uint64_t)((W + ew - 1) / ew) * bpe);
	s->st.width = W; s->st.height = H; s->st.bytesPerElement = bpe; s->st.elementWidth = ew; s->st.elementHeight = eh;
	s->st.offset = offset; s->st.bytesPerRow = bpr;
	s->st.pixelFormat = pf;
	s->st.cacheMode = (uint32_t)num(props, "IOSurfaceCacheMode", 0);
	s->st.subsampling = (uint32_t)num(props, "IOSurfaceSubsampling", 0);
	if (num(props, "IOSurfacePixelSizeCastingAllowed", 1)) s->st.flags |= 1;
	if (num(props, "_IOSurfaceIsDisplayable", 0) || num(props, "IOSurfaceIsDisplayable", 0)) s->st.flags |= 4;

	// planes: per-plane properties, defaults laid out one after another
	CFArrayRef pi = CFDictionaryGetValue(props, CFSTR("IOSurfacePlaneInfo"));
	uint32_t np = 0, next = offset;
	bool plane0ExplicitBpr = false;
	bool plane0ExplicitSize = false;
	if (pi && CFGetTypeID(pi) == CFArrayGetTypeID()) {
		np = (uint32_t)CFArrayGetCount(pi);
		if (np > MAXPLANES) np = MAXPLANES;
		for (uint32_t i = 0; i < np; i++) {
			CFDictionaryRef p = CFArrayGetValueAtIndex(pi, i);
			if (!p || CFGetTypeID(p) != CFDictionaryGetTypeID()) { free(s); return kIOReturnBadArgument; }
			PlaneState* ps = &s->planes[i];
			ps->index = (uint16_t)i;
			ps->width = (uint32_t)num(p, "IOSurfacePlaneWidth", W);
			ps->height = (uint32_t)num(p, "IOSurfacePlaneHeight", H);
			uint32_t planeDefaultBpe = (np == 1) ? bpe : 1;
			ps->bytesPerElement = has(p, "IOSurfacePlaneBytesPerElement")
				? (uint16_t)num(p, "IOSurfacePlaneBytesPerElement", planeDefaultBpe)
				: (uint16_t)planeDefaultBpe;
			ps->elementWidth = (uint8_t)num(p, "IOSurfacePlaneElementWidth", 1);
			ps->elementHeight = (uint8_t)num(p, "IOSurfacePlaneElementHeight", 1);
			if (!ps->bytesPerElement) ps->bytesPerElement = (uint16_t)planeDefaultBpe;
			if (!ps->elementWidth) ps->elementWidth = 1;
			if (!ps->elementHeight) ps->elementHeight = 1;
			uint32_t planeBprVal = has(p, "IOSurfacePlaneBytesPerRow") ? (uint32_t)num(p, "IOSurfacePlaneBytesPerRow", 0) : 0;
			bool hasPlaneBpr = planeBprVal != 0;
			if (i == 0) plane0ExplicitBpr = hasPlaneBpr;
			ps->bytesPerRow = hasPlaneBpr ? planeBprVal
				: align_row((uint64_t)((ps->width + ps->elementWidth - 1) / ps->elementWidth) * ps->bytesPerElement);
			ps->offset = has(p, "IOSurfacePlaneOffset") ? (uint32_t)num(p, "IOSurfacePlaneOffset", 0) : align64(next);
			uint32_t planeSizeVal = has(p, "IOSurfacePlaneSize") ? (uint32_t)num(p, "IOSurfacePlaneSize", 0) : 0;
			bool hasPlaneSize = planeSizeVal != 0;
			if (i == 0) plane0ExplicitSize = hasPlaneSize;
			ps->size = hasPlaneSize ? planeSizeVal
				: align64((uint64_t)((ps->height + ps->elementHeight - 1) / ps->elementHeight) * ps->bytesPerRow);
			next = ps->offset + ps->size;
		}
	}
	s->st.planeCount = np;
	uint64_t explicitAllocVal = has(props, "IOSurfaceAllocSize") ? num(props, "IOSurfaceAllocSize", 0) : 0;
	bool hasExplicitAlloc = explicitAllocVal != 0;
	uint64_t alloc = hasExplicitAlloc ? explicitAllocVal
		: np ? align64(next) : align64((uint64_t)((H + eh - 1) / eh) * bpr + offset);
	bool invalidSize = !np && H && alloc < offset + (uint64_t)((H + eh - 1) / eh - 1) * bpr + ((W + ew - 1) / ew) * bpe;
	if (!alloc) alloc = 1;  // zero-size surfaces exist (e.g. values-only); give them a page
	s->st.allocSize = (uint32_t)alloc;
	size_t pg = (size_t)getpagesize();
	s->mapsize = (alloc + pg - 1) & ~(pg - 1);
	bool implicitPitch = (np == 1) ? !plane0ExplicitBpr : !hasExplicitBpr;
	bool fixedSize = hasExplicitAlloc || (np == 1 && plane0ExplicitSize);
	bool brokered = !clientShmem && gPending &&
	    allocateGPUPlane(s, alloc, implicitPitch, fixedSize);
	if (!brokered && invalidSize) { free(s); return kIOReturnBadArgument; }
	if (clientShmem) {
		void* m = NULL;
		size_t sz = xpc_shmem_map(clientShmem, &m);
		if (!sz || sz < alloc) { if (m) munmap(m, sz); free(s); return kIOReturnNoMemory; }
		s->mem = m; s->mapsize = sz; s->clientMem = true;
	} else if (!brokered) {
		s->mem = mmap(NULL, s->mapsize, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANON, -1, 0);
		if (s->mem == MAP_FAILED) { free(s); return kIOReturnNoMemory; }
	}
	s->values = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
	// the kernel's IOSurface keeps the dictionary it was created with as a value (Metal's MTLSharedTextureHandle reads
	// kMetalRegistryID from it to find the texture's device)
	CFDictionarySetValue(s->values, CFSTR("CreationProperties"), props);
	s->id = gNextID++;
	if (gNextID == 0) gNextID = 1;
	s->st.id = s->id;
	s->shmSlot = iosurf_shm_publish(gShm, s->id, &s->st, s->planes, s->yuvMatrix);
	if (s->shmSlot) {
		CFDataRef ser = IOCFSerialize(s->values, 1);
		if (ser) {
			iosurf_shm_set_props(s->shmSlot, CFDataGetBytePtr(ser), (size_t)CFDataGetLength(ser));
			CFRelease(ser);
		} else {
			iosurf_shm_set_props(s->shmSlot, NULL, 0);
		}
		CFTypeRef cs = CFDictionaryGetValue(s->values, CFSTR("IOSurfaceColorSpace"));
		if (cs && CFGetTypeID(cs) == CFDataGetTypeID()) {
			iosurf_shm_set_colorspace(s->shmSlot, true, CFDataGetBytePtr(cs), (size_t)CFDataGetLength(cs));
		} else {
			iosurf_shm_set_colorspace(s->shmSlot, false, NULL, 0);
		}
	}
	gByID[@(s->id)] = [NSValue valueWithPointer:s];
	*out = s;
	LOG("create %u: %ux%u '%.4s' bpe %u bpr %u alloc %u planes %u%s\n", s->id, W, H, (char*)&s->st.pixelFormat,
	    bpe, s->st.bytesPerRow, s->st.allocSize, np, clientShmem ? " (client memory)" : "");
	return 0;
}

static void putState(xpc_object_t reply, Surf* s) {
	SurfaceState st = s->st;
	if (s->shmSlot) st.seed = iosurf_shm_unpack_val(atomic_load_explicit(&s->shmSlot->seed, memory_order_acquire));
	xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
}

static PlaneState planeFor(Surf* s, uint32_t i) {
	return iosurf_shm_plane_for(&s->st, s->planes, i);
}

static xpc_object_t serialize(CFTypeRef obj) {
	CFDataRef d = IOCFSerialize(obj, 1);
	if (!d) return NULL;
	xpc_object_t x = xpc_data_create(CFDataGetBytePtr(d), (size_t)CFDataGetLength(d));
	CFRelease(d);
	return x;
}
static void syncShmValues(Surf* s) {
	if (!s || !s->shmSlot) return;
	CFDataRef ser = IOCFSerialize(s->values, 1);
	if (ser) {
		iosurf_shm_set_props(s->shmSlot, CFDataGetBytePtr(ser), (size_t)CFDataGetLength(ser));
		CFRelease(ser);
	} else {
		iosurf_shm_set_props(s->shmSlot, NULL, 0);
	}
	CFTypeRef cs = CFDictionaryGetValue(s->values, CFSTR("IOSurfaceColorSpace"));
	if (cs && CFGetTypeID(cs) == CFDataGetTypeID()) {
		iosurf_shm_set_colorspace(s->shmSlot, true, CFDataGetBytePtr(cs), (size_t)CFDataGetLength(cs));
	} else {
		iosurf_shm_set_colorspace(s->shmSlot, false, NULL, 0);
	}
}
static CFTypeRef deserialize(xpc_object_t msg, const char* key) {
	size_t len = 0;
	const void* p = xpc_dictionary_get_data(msg, key, &len);
	if (!p) return NULL;
	return IOCFUnserializeBinary(p, len, NULL, 0, NULL);
}

static const char* const kBulkKeys[] = { "CleanAperture", "PixelAspectRatio", "MasteringDisplayColorVolume", "GammaLevel",
	"EDRFactor", "ContentLightLevelInfo", "FieldCount", "FieldDetail", "YCbCrMatrixIndex", "ColorPrimariesIndex",
	"TransferFunctionIndex", "ChromaLocationTopField", "ChromaLocationBottomField", "ChromaSubsampling",
	"PremultipliedAlpha", NULL };

// per connection: id -> number of references this peer holds
typedef NSMutableDictionary<NSNumber*, NSNumber*> Refs;

static void addRef(Refs* refs, Surf* s) {
	refs[@(s->id)] = @([refs[@(s->id)] intValue] + 1);
	s->refs++;
}
static bool dropRef(Refs* refs, uint32_t sid) {
	int n = [refs[@(sid)] intValue];
	Surf* s = surfFor(sid);
	if (n <= 0 || !s) return false;
	if (n == 1) [refs removeObjectForKey:@(sid)]; else refs[@(sid)] = @(n - 1);
	if (--s->refs <= 0) {
		if (s->senders) LOG("surface %u: no references, kept for its port's senders\n", s->id);
		else surfFree(s);
	}
	return true;
}

// the port's last send right is gone (main queue): free the surface if no connection references it either
static void portNoSenders(uint32_t sid) {
	Surf* s = surfFor(sid);
	if (!s) return;
	struct { mach_msg_header_t h; mach_msg_trailer_t t; char pad[64]; } m;
	while (x86_mach_msg(&m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof m, s->port, 0, MACH_PORT_NULL) == MACH_MSG_SUCCESS) {
		if (m.h.msgh_id != MACH_NOTIFY_NO_SENDERS) continue;
		// a send right minted since the notification was sent: the port has senders again, re-arm
		mach_port_status_t st; mach_msg_type_number_t n = MACH_PORT_RECEIVE_STATUS_COUNT;
		if (mach_port_get_attributes(mach_task_self(), s->port, MACH_PORT_RECEIVE_STATUS, (mach_port_info_t)&st, &n) == KERN_SUCCESS &&
		    st.mps_srights) {
			mach_port_t prev = MACH_PORT_NULL;
			mach_port_request_notification(mach_task_self(), s->port, MACH_NOTIFY_NO_SENDERS, st.mps_mscount, s->port,
				MACH_MSG_TYPE_MAKE_SEND_ONCE, &prev);
			if (MACH_PORT_VALID(prev)) mach_port_deallocate(mach_task_self(), prev);
			continue;
		}
		s->senders = false;
		LOG("surface %u: port has no senders (%d references)\n", s->id, s->refs);
		if (s->refs <= 0) { surfFree(s); return; }
	}
}
static void armNoSenders(Surf* s) {
	if (s->senders) return;
	mach_port_t prev = MACH_PORT_NULL;
	// sync 0: fires once the port has no send rights (it has the one just made)
	if (mach_port_request_notification(mach_task_self(), s->port, MACH_NOTIFY_NO_SENDERS, 0, s->port,
	                                   MACH_MSG_TYPE_MAKE_SEND_ONCE, &prev) != KERN_SUCCESS) return;
	if (MACH_PORT_VALID(prev)) mach_port_deallocate(mach_task_self(), prev);
	s->senders = true;
	if (!s->nsSrc) {
		uint32_t sid = s->id;
		s->nsSrc = dispatch_source_create(DISPATCH_SOURCE_TYPE_MACH_RECV, s->port, 0, dispatch_get_main_queue());
		dispatch_source_set_event_handler(s->nsSrc, ^{ portNoSenders(sid); });
		dispatch_resume(s->nsSrc);
	}
}

// x86Sim: implicit IOSurface GPU sync. On a Mac, IOSurfaceLock without kIOSurfaceLockAvoidSync waits until the GPU
// work already submitted against the surface is done, so a CPU reader sees what the GPU wrote: CoreAnimation relies
// on it (UIKit's drawViewHierarchyInRect:afterScreenUpdates: has backboardd render the window into an IOSurface,
// then reads it in the app; backboardd does not wait for its command buffer). metalhostd (vkmtl.m) counts, per
// surface, the committed command buffers that use a texture over it (IOSURF_PENDING_PATH, IOSURF_PENDING_N atomic
// counters indexed by id % N); a Lock waits for that count to reach 0 (deferred reply, up to X86SIM_IOSURFACE_LOCK_TIMEOUT_MS, default 5 s).
static void pendingInit(void) {
	int fd = open(IOSURF_PENDING_PATH, O_RDWR | O_CREAT, 0666);
	if (fd < 0) { fprintf(stderr, "iosurfaced: %s: %s (no implicit GPU sync)\n", IOSURF_PENDING_PATH, strerror(errno)); return; }
	fchmod(fd, 0666);
	// a new table: counts left by an earlier metalhostd belong to command buffers that will never complete
	if (ftruncate(fd, 0) == 0 && ftruncate(fd, IOSURF_PENDING_N * sizeof(uint32_t)) == 0) {
		void* m = mmap(NULL, IOSURF_PENDING_N * sizeof(uint32_t), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
		if (m != MAP_FAILED) gPending = m;
	}
	close(fd);
}

static void shmInit(void) {
	const char* env = getenv("X86SIM_IOSURFACE_SHM");
	if (env && strcmp(env, "0") == 0) {
		unlink(IOSURF_SHM_PATH);
		return;
	}
	int fd = open(IOSURF_SHM_PATH, O_RDWR | O_CREAT, 0666);
	if (fd < 0) { fprintf(stderr, "iosurfaced: %s: %s (no shm fast-path)\n", IOSURF_SHM_PATH, strerror(errno)); return; }
	fchmod(fd, 0666);
	if (ftruncate(fd, 0) == 0 && ftruncate(fd, (off_t)sizeof(IosurfShmTable)) == 0) {
		void* m = mmap(NULL, sizeof(IosurfShmTable), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
		if (m != MAP_FAILED) {
			IosurfShmTable* tbl = (IosurfShmTable*)m;
			tbl->version = IOSURF_SHM_VERSION;
			tbl->slotCount = IOSURF_SHM_SLOTS;
			tbl->reserved = 0;
			atomic_store_explicit(&tbl->magic, IOSURF_SHM_MAGIC, memory_order_release);
			gShm = tbl;
		}
	}
	close(fd);
}
static uint64_t lockTimeoutMs(void) {
	static uint64_t cached = 5000;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		const char* env = getenv("X86SIM_IOSURFACE_LOCK_TIMEOUT_MS");
		long ms = 5000;
		if (env && *env) {
			char* end = NULL;
			long v = strtol(env, &end, 10);
			if (end != env && *end == '\0' && v > 0) {
				if (v < 250) v = 250;
				if (v > 30000) v = 30000;
				ms = v;
			}
		}
		cached = (uint64_t)ms;
	});
	return cached;
}
static uint64_t lockDeadline(void) {
	mach_timebase_info_data_t tb = { 1, 1 };
	mach_timebase_info(&tb);
	uint64_t timeout_ns = lockTimeoutMs() * 1000000ull;
	uint64_t ticks = tb.numer ? (uint64_t)(((__uint128_t)timeout_ns * tb.denom) / tb.numer) : timeout_ns;
	return mach_absolute_time() + ticks;
}

static bool machPortIsDead(mach_port_t port) {
	if (!MACH_PORT_VALID(port)) return true;
	mach_port_type_t ptype = 0;
	if (mach_port_type(mach_task_self(), port, &ptype) != KERN_SUCCESS) return true;
	return (ptype & MACH_PORT_TYPE_DEAD_NAME) != 0;
}

// Runs on gSignalQueue (never on the main XPC queue): delivers IOSurfaceSignalEvent (Method 19)
// to the target VKMTLSharedEvent receive port in metalhostd / direct-vkmtl (darwinkit#98).
static kern_return_t sendSignalEventMach(mach_port_t eventPort, uint64_t value, uint64_t op) {
	if (!MACH_PORT_VALID(eventPort)) return KERN_INVALID_NAME;
	mach_port_t replyPort = MACH_PORT_NULL;
	kern_return_t kr = mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &replyPort);
	if (kr != KERN_SUCCESS) return kr;

	vkmtl_mach_signal_req req;
	memset(&req, 0, sizeof(req));
	req.hdr.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
	req.hdr.msgh_size = (mach_msg_size_t)sizeof(req);
	req.hdr.msgh_remote_port = eventPort;
	req.hdr.msgh_local_port = replyPort;
	req.hdr.msgh_id = VKMTL_MACH_SIGNAL_EVENT_ID;
	req.body.magic = VKMTL_MACH_SIGNAL_MAGIC;
	req.body.op = (uint32_t)op;
	req.body.value = value;

	kr = x86_mach_msg(&req.hdr, MACH_SEND_MSG | MACH_SEND_TIMEOUT,
		(mach_msg_size_t)sizeof(req), 0, MACH_PORT_NULL, VKMTL_MACH_SEND_TIMEOUT_MS, MACH_PORT_NULL);
	if (kr == MACH_MSG_SUCCESS) {
		struct {
			vkmtl_mach_signal_rep rep;
			mach_msg_trailer_t trailer;
		} rcv;
		memset(&rcv, 0, sizeof(rcv));
		kern_return_t rkr = x86_mach_msg(&rcv.rep.hdr, MACH_RCV_MSG | MACH_RCV_TIMEOUT,
			0, (mach_msg_size_t)sizeof(rcv), replyPort, VKMTL_MACH_RCV_TIMEOUT_MS, MACH_PORT_NULL);
		if (rkr == MACH_MSG_SUCCESS) {
			if (rcv.rep.hdr.msgh_id == VKMTL_MACH_SIGNAL_EVENT_REPLY &&
			    rcv.rep.hdr.msgh_size >= sizeof(vkmtl_mach_signal_rep) &&
			    rcv.rep.magic == VKMTL_MACH_SIGNAL_MAGIC) {
				kr = (kern_return_t)rcv.rep.status;
			} else {
				kr = KERN_FAILURE;
			}
			x86_mach_msg_destroy(&rcv.rep.hdr);
		} else {
			kr = rkr;
		}
	}
	mach_port_mod_refs(mach_task_self(), replyPort, MACH_PORT_RIGHT_RECEIVE, -1);
	return kr;
}

// Deferred Method 19 SignalEvent polling on the main queue (passes only sid, never Surf*).
// Waits until gPending[sid] reaches 0 before signaling the shared event; fails closed on timeout
// or dead port so consumers never read unrendered surface pixels (darwinkit#98).
static void signalEventWhenIdle(uint32_t sid, mach_port_t eventPort, uint64_t value, uint64_t op, uint64_t deadline, int polls) {
	if (machPortIsDead(eventPort)) {
		LOG("signalEvent surface %u: event port %#x dead after %d polls; dropping value %llu\n",
			sid, eventPort, polls, (unsigned long long)value);
		mach_port_deallocate(mach_task_self(), eventPort);
		return;
	}
	uint32_t n = gPending ? atomic_load_explicit(&gPending[sid % IOSURF_PENDING_N], memory_order_acquire) : 0u;
	if (n && mach_absolute_time() < deadline) {
		uint64_t delay_us = polls < 2 ? 500 : (polls < 6 ? 1000 : 2000);
		dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(delay_us * NSEC_PER_USEC)), dispatch_get_main_queue(), ^{
			signalEventWhenIdle(sid, eventPort, value, op, deadline, polls + 1);
		});
		return;
	}
	if (n) {
		fprintf(stderr, "iosurfaced: signalEvent surface %u: GPU work still pending after %llu ms (%u CBs); dropping value %llu\n",
			sid, (unsigned long long)lockTimeoutMs(), n, (unsigned long long)value);
		mach_port_deallocate(mach_task_self(), eventPort);
		return;
	}
	if (polls) LOG("signalEvent surface %u waited %d polls for the GPU -> value %llu\n", sid, polls, (unsigned long long)value);
	dispatch_async(gSignalQueue, ^{
		kern_return_t skr = sendSignalEventMach(eventPort, value, op);
		if (skr != KERN_SUCCESS) LOG("signalEvent surface %u deferred mach_msg -> %#x\n", sid, skr);
		mach_port_deallocate(mach_task_self(), eventPort);
	});
}

/// reply to a Lock once the surface has no GPU work in flight (or after X86SIM_IOSURFACE_LOCK_TIMEOUT_MS, default 5 s)
static void lockReplyWhenIdle(xpc_connection_t peer, xpc_object_t reply, uint32_t sid, uint64_t deadline, int polls) {
	uint32_t n = gPending ? atomic_load(&gPending[sid % IOSURF_PENDING_N]) : 0;
	if (n && mach_absolute_time() < deadline) {
		// P8: cap progressive backoff at 2 ms (500 us -> 1 ms -> 2 ms) so heavy frames avoid 4 ms tail overshoot
		uint64_t delay_us = polls < 2 ? 500 : (polls < 6 ? 1000 : 2000);
		dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(delay_us * NSEC_PER_USEC)), dispatch_get_main_queue(), ^{
			lockReplyWhenIdle(peer, reply, sid, deadline, polls + 1);
		});
		return;
	}
	if (n) fprintf(stderr, "iosurfaced: lock of surface %u: GPU work still pending after %llu ms (%u command buffers)\n",
		sid, (unsigned long long)lockTimeoutMs(), n);
	else if (polls) LOG("lock of surface %u waited %d polls for the GPU\n", sid, polls);
	Surf* s = surfFor(sid);
	if (s) putState(reply, s);
	uint32_t error = s ? 0 : kIOReturnNotFound;
	if (s && s->gpuObject && n) error = kIOReturnTimeout;
	xpc_dictionary_set_uint64(reply, "ErrorCode", error);
	xpc_connection_send_message(peer, reply);
	xpc_release(reply);
	xpc_release(peer);
}

static void handle(xpc_connection_t peer, Refs* refs, xpc_object_t msg) {
	xpc_object_t reply = xpc_dictionary_create_reply(msg);
	if (!reply) return;
	uint64_t method = xpc_dictionary_get_uint64(msg, "Method");
	uint32_t sid = (uint32_t)xpc_dictionary_get_uint64(msg, "SurfaceID");
	uint32_t kr = 0;
	Surf* s = NULL;
	if (method >= 4 && method <= 26) {
		s = surfFor(sid);
		if (!s) kr = kIOReturnNotFound;
	}
	if (!kr) switch (method) {
	case 0: {  // Initialize
		Limits l = { 1, 63, 63, 0x7fffffff, 0x7fffffff, 0x7fffffff, 0, 1 };
		xpc_dictionary_set_data(reply, "Limits", &l, sizeof l);
		xpc_dictionary_set_uint64(reply, "ProtocolVersion", 1);
		LOG("peer %p connected\n", (void*)peer);
		break;
	}
	case 1: {  // GetDebugInfo
		xpc_object_t ids = xpc_array_create(NULL, 0), rc = xpc_array_create(NULL, 0);
		for (NSNumber* k in gByID) {
			xpc_array_set_uint64(ids, XPC_ARRAY_APPEND, k.unsignedIntValue);
			xpc_array_set_uint64(rc, XPC_ARRAY_APPEND, (uint64_t)surfFor(k.unsignedIntValue)->refs);
		}
		xpc_dictionary_set_value(reply, "DebugSurfaceIDList", ids);
		xpc_dictionary_set_value(reply, "DebugSurfaceRefCount", rc);
		xpc_release(ids); xpc_release(rc);
		break;
	}
	case 2: {  // Create / Lookup
		if (xpc_dictionary_get_value(msg, "PropertiesDictionary")) {
			CFTypeRef props = deserialize(msg, "PropertiesDictionary");
			if (!props || CFGetTypeID(props) != CFDictionaryGetTypeID()) { kr = kIOReturnBadArgument; if (props) CFRelease(props); break; }
			xpc_object_t cs = xpc_dictionary_get_value(msg, "ClientProvidedShmem");
			kr = surfCreate(props, cs, &s);
			if (!kr) LOG("created %u by pid %d\n", s->id, x86_xpc_connection_get_pid(peer));
			CFRelease(props);
		} else if (xpc_dictionary_get_value(msg, "LookupID")) {
			s = surfFor((uint32_t)xpc_dictionary_get_uint64(msg, "LookupID"));
			if (!s) kr = kIOReturnNotFound;
			LOG("lookup id %llu -> %s\n", xpc_dictionary_get_uint64(msg, "LookupID"), s ? "found" : "not found");
		} else {
			mach_port_t p = xpc_dictionary_copy_mach_send(msg, "MachPort");
			NSNumber* id_ = MACH_PORT_VALID(p) ? gByPort[@(p)] : nil;
			s = id_ ? surfFor(id_.unsignedIntValue) : NULL;
			if (!s) kr = kIOReturnNotFound;
			LOG("lookup port %#x -> %u\n", p, s ? s->id : 0);
			if (MACH_PORT_VALID(p)) mach_port_deallocate(mach_task_self(), p);
		}
		if (!kr && s) {
			if (!putSurfaceMemory(reply, s)) {
				kr = kIOReturnNoMemory;
				if (s->refs == 0) surfFree(s);
				s = NULL;
				break;
			}
			addRef(refs, s);
			putState(reply, s);
		}
		s = NULL;  // state already added (or not, on error)
		break;
	}
	case 3:  // Release
		if (!dropRef(refs, sid)) kr = kIOReturnNotFound;
		break;
	case 4:  // Lock
		if (gPending && !(xpc_dictionary_get_uint64(msg, "Options") & kIOSurfaceLockAvoidSync) &&
			atomic_load(&gPending[sid % IOSURF_PENDING_N])) {
			xpc_retain(peer);
			lockReplyWhenIdle(peer, reply, sid, lockDeadline(), 0);   // takes the reply
			return;
		}
		break;
	case 5:  // Unlock
		if (!(xpc_dictionary_get_uint64(msg, "Options") & 1)) {
			if (s->shmSlot) {
				uint32_t ep = atomic_load_explicit(&s->shmSlot->epoch, memory_order_relaxed);
				iosurf_shm_inc_epoch(&s->shmSlot->seed, ep, NULL);
			} else {
				s->st.seed++;
			}
		}
		break;
	case 6: {  // GetPlaneState
		uint64_t i = xpc_dictionary_get_uint64(msg, "PlaneIndex");
		if (i >= MAXPLANES || (s->st.planeCount ? i >= s->st.planeCount : i != 0)) { kr = kIOReturnBadArgument; break; }
		PlaneState p = planeFor(s, (uint32_t)i);
		xpc_dictionary_set_data(reply, "PlaneState", &p, sizeof p);
		break;
	}
	case 7: break;  // BindAccel
	case 8: xpc_dictionary_set_bool(reply, "NeedsBindAccelerator", false); break;
	case 9: {  // SetValue
		CFTypeRef d = deserialize(msg, "PropertiesDictionary");
		if (!d || CFGetTypeID(d) != CFDictionaryGetTypeID()) { kr = kIOReturnBadArgument; if (d) CFRelease(d); break; }
		// the client sends {"key": k, "value": v} (IOSurfaceSetValue) or {"isSetValues": true, "value": dict}
		// (IOSurfaceSetValues: merge)
		CFTypeRef k = CFDictionaryGetValue(d, CFSTR("key")), v = CFDictionaryGetValue(d, CFSTR("value"));
		if (k && v) CFDictionarySetValue(s->values, k, v);
		else if (v && CFGetTypeID(v) == CFDictionaryGetTypeID()) {
			CFIndex n = CFDictionaryGetCount(v);
			const void** ks = malloc(sizeof(void*) * (size_t)n * 2 + 1);
			CFDictionaryGetKeysAndValues(v, ks, ks + n);
			for (CFIndex i = 0; i < n; i++) CFDictionarySetValue(s->values, ks[i], ks[n + i]);
			free(ks);
		} else kr = kIOReturnBadArgument;
		CFRelease(d);
		if (!kr) syncShmValues(s);
		break;
	}
	case 10: {  // CopyAllValues
		xpc_object_t x = serialize(s->values);
		if (x) { xpc_dictionary_set_value(reply, "PropertiesDictionary", x); xpc_release(x); }
		break;
	}
	case 11: {  // RemoveValue
		const char* k = xpc_dictionary_get_string(msg, "PropertyKey");
		if (k) {
			CFStringRef ks = CFStringCreateWithCString(NULL, k, kCFStringEncodingUTF8);
			CFDictionaryRemoveValue(s->values, ks);
			CFRelease(ks);
			syncShmValues(s);
		}
		break;
	}
	case 12: CFDictionaryRemoveAllValues(s->values); syncShmValues(s); break;
	case 13:  // SetPurgeable: always non-volatile
		LOG("purgeable %u pid %d new %llu size %u refs %d %ux%u\n", s->id, x86_xpc_connection_get_pid(peer),
		    xpc_dictionary_get_uint64(msg, "NewState"), s->st.allocSize, s->refs, s->st.width, s->st.height);
		xpc_dictionary_set_uint64(reply, "OldState", 0); break;
	case 14: {  // CreateMachPort
		if (!s->port) {
			mach_port_t p = MACH_PORT_NULL;
			if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &p) != KERN_SUCCESS) { kr = kIOReturnNoMemory; break; }
			s->port = p;
			gByPort[@(p)] = @(s->id);
		}
		// xpc_dictionary_set_mach_send copies a send right from our receive right
		mach_port_insert_right(mach_task_self(), s->port, s->port, MACH_MSG_TYPE_MAKE_SEND);
		armNoSenders(s);
		xpc_dictionary_set_mach_send(reply, "MachPort", s->port);
		mach_port_deallocate(mach_task_self(), s->port);
		LOG("surface %u -> port %#x\n", s->id, s->port);
		break;
	}
	case 15:
		if (s->shmSlot) {
			uint32_t ep = atomic_load_explicit(&s->shmSlot->epoch, memory_order_relaxed);
			iosurf_shm_inc_epoch(&s->shmSlot->useCount, ep, NULL);
		} else {
			s->useCount++;
		}
		break;
	case 16:
		if (s->shmSlot) {
			uint32_t ep = atomic_load_explicit(&s->shmSlot->epoch, memory_order_relaxed);
			iosurf_shm_dec_sat_epoch(&s->shmSlot->useCount, ep);
		} else if (s->useCount > 0) {
			s->useCount--;
		}
		break;
	case 17: {
		bool inUse = s->shmSlot ? (iosurf_shm_unpack_val(atomic_load_explicit(&s->shmSlot->useCount, memory_order_acquire)) > 0) : (s->useCount > 0);
		xpc_dictionary_set_bool(reply, "IsInUse", inUse);
		break;
	}
	case 18: {  // CopyDataValueBytes
		const char* k = xpc_dictionary_get_string(msg, "PropertyKey");
		uint64_t cap = xpc_dictionary_get_uint64(msg, "BufferSize");
		CFStringRef ks = k ? CFStringCreateWithCString(NULL, k, kCFStringEncodingUTF8) : NULL;
		CFTypeRef v = ks ? CFDictionaryGetValue(s->values, ks) : NULL;
		if (ks) CFRelease(ks);
		if (!v || CFGetTypeID(v) != CFDataGetTypeID()) { kr = kIOReturnNotFound; break; }
		uint64_t len = (uint64_t)CFDataGetLength(v);
		xpc_dictionary_set_uint64(reply, "BufferSize", len);
		if (len > cap) { kr = kIOReturnNoSpace; break; }
		xpc_dictionary_set_data(reply, "Buffer", CFDataGetBytePtr(v), len);
		break;
	}
	case 19: {  // SignalEvent (darwinkit#98)
		mach_port_t eventPort = xpc_dictionary_copy_mach_send(msg, "EventPort");
		uint64_t eventValue = xpc_dictionary_get_uint64(msg, "EventValue");
		uint64_t eventOp = xpc_dictionary_get_uint64(msg, "EventOperation");
		if (!MACH_PORT_VALID(eventPort)) {
			kr = kIOReturnBadArgument;
			break;
		}
		uint32_t pend = gPending ? atomic_load_explicit(&gPending[sid % IOSURF_PENDING_N], memory_order_acquire) : 0u;
		if (pend == 0u) {
			// GPU already idle: run synchronous Mach signal off the main queue before sending the
			// XPC reply so callers observe strict happens-before on the signaled MTLSharedEvent.
			putState(reply, s);
			xpc_dictionary_set_uint64(reply, "ErrorCode", 0);
			xpc_retain(peer);
			dispatch_async(gSignalQueue, ^{
				kern_return_t skr = sendSignalEventMach(eventPort, eventValue, eventOp);
				if (skr != KERN_SUCCESS) LOG("signalEvent surface %u sync mach_msg -> %#x\n", sid, skr);
				mach_port_deallocate(mach_task_self(), eventPort);
				xpc_connection_send_message(peer, reply);
				xpc_release(reply);
				xpc_release(peer);
			});
			return;
		}
		// GPU work still in flight on this surface: reply immediately to avoid producer pipeline
		// stalls or Event-A/Event-B deadlocks, and signal the event port once gPending[sid] == 0.
		signalEventWhenIdle(sid, eventPort, eventValue, eventOp, lockDeadline(), 0);
		break;
	}
	case 20: {  // SetBulkAttachments
		if (!s->bulk) s->bulk = xpc_dictionary_create(NULL, NULL, 0);
		for (uint32_t i = 0; i < IOSURF_BULK_COUNT && kBulkKeys[i]; i++) {
			xpc_object_t v = xpc_dictionary_get_value(msg, kBulkKeys[i]);
			if (!v) continue;
			xpc_dictionary_set_value(s->bulk, kBulkKeys[i], v);
			if (s->shmSlot) {
				xpc_type_t t = xpc_get_type(v);
				if (t == XPC_TYPE_UINT64) {
					iosurf_shm_set_bulk_scalar(s->shmSlot, i, IOSURF_VAL_UINT64, xpc_uint64_get_value(v));
				} else if (t == XPC_TYPE_INT64) {
					iosurf_shm_set_bulk_scalar(s->shmSlot, i, IOSURF_VAL_INT64, (uint64_t)xpc_int64_get_value(v));
				} else if (t == XPC_TYPE_BOOL) {
					iosurf_shm_set_bulk_scalar(s->shmSlot, i, IOSURF_VAL_BOOL, xpc_bool_get_value(v) ? 1u : 0u);
				} else if (t == XPC_TYPE_DOUBLE) {
					double dv = xpc_double_get_value(v);
					uint64_t bits = 0;
					memcpy(&bits, &dv, sizeof bits);
					iosurf_shm_set_bulk_scalar(s->shmSlot, i, IOSURF_VAL_DOUBLE, bits);
				} else if (t == XPC_TYPE_DATA) {
					iosurf_shm_set_bulk_data(s->shmSlot, i, xpc_data_get_bytes_ptr(v), xpc_data_get_length(v));
				} else {
					iosurf_shm_mark_bulk_fallback(s->shmSlot);
				}
			}
		}
		break;
	}
	case 21:
		if (s->bulk) for (int i = 0; kBulkKeys[i]; i++) {
			xpc_object_t v = xpc_dictionary_get_value(s->bulk, kBulkKeys[i]);
			if (v) xpc_dictionary_set_value(reply, kBulkKeys[i], v);
		}
		break;
	case 22: case 23: case 24: case 25: {
		uint64_t c = xpc_dictionary_get_uint64(msg, "Category");
		if (c >= 16) { kr = kIOReturnBadArgument; break; }
		if (s->shmSlot) {
			uint32_t ep = atomic_load_explicit(&s->shmSlot->epoch, memory_order_relaxed);
			if (method == 22) {
				iosurf_shm_inc_epoch(&s->shmSlot->catUse[c], ep, NULL);
				iosurf_shm_inc_epoch(&s->shmSlot->useCount, ep, NULL);
			} else if (method == 23) {
				if (iosurf_shm_dec_sat_epoch(&s->shmSlot->catUse[c], ep) == IOSURF_CAS_OK)
					iosurf_shm_dec_sat_epoch(&s->shmSlot->useCount, ep);
			} else if (method == 24) {
				xpc_dictionary_set_bool(reply, "IsInUse", iosurf_shm_unpack_val(atomic_load_explicit(&s->shmSlot->catUse[c], memory_order_acquire)) > 0);
			} else {
				uint32_t u = iosurf_shm_unpack_val(atomic_load_explicit(&s->shmSlot->useCount, memory_order_acquire));
				uint32_t cu = iosurf_shm_unpack_val(atomic_load_explicit(&s->shmSlot->catUse[c], memory_order_acquire));
				xpc_dictionary_set_bool(reply, "IsInUse", u > cu);
			}
		} else {
			if (method == 22) { s->catUse[c]++; s->useCount++; }
			else if (method == 23) { if (s->catUse[c] > 0) { s->catUse[c]--; s->useCount--; } }
			else if (method == 24) xpc_dictionary_set_bool(reply, "IsInUse", s->catUse[c] > 0);
			else xpc_dictionary_set_bool(reply, "IsInUse", s->useCount - s->catUse[c] > 0);
		}
		break;
	}
	case 26: {
		uint32_t ym = s->shmSlot ? atomic_load_explicit(&s->shmSlot->yuvMatrix, memory_order_acquire) : s->yuvMatrix;
		xpc_dictionary_set_uint64(reply, "YCbCrMatrixIndex", ym);
		break;
	}
	default:
		kr = kIOReturnUnsupported;
	}
	if (s && method >= 4) putState(reply, s);
	if (method != 4 && method != 5 && method != 6) LOG("method %llu surface %u -> %#x\n", method, sid, kr);
	xpc_dictionary_set_uint64(reply, "ErrorCode", kr);
	xpc_connection_send_message(peer, reply);
	xpc_release(reply);
}

int main(int argc, char** argv) {
	(void)argc; (void)argv;
	setvbuf(stderr, NULL, _IOLBF, 0);
	gLog = getenv("X86SIM_IOSURFACE_LOG") != NULL;
	pendingInit();
	shmInit();
	gByID = [NSMutableDictionary new];
	gByPort = [NSMutableDictionary new];
	gSignalQueue = dispatch_queue_create("com.x86sim.iosurfaced.signalevent", DISPATCH_QUEUE_CONCURRENT);
	// all state lives on the main queue: one serial queue for every peer
	dispatch_queue_t q = dispatch_get_main_queue();
	xpc_connection_t l = x86_xpc_connection_create_mach_service("com.apple.IOSurface.Remote", q, XPC_CONNECTION_MACH_SERVICE_LISTENER);
	if (!l) { fprintf(stderr, "iosurfaced: cannot listen\n"); return 1; }
	xpc_connection_set_event_handler(l, ^(xpc_object_t peer) {
		if (xpc_get_type(peer) != XPC_TYPE_CONNECTION) return;
		Refs* refs = [Refs new];
		xpc_connection_set_target_queue(peer, q);
		xpc_connection_set_event_handler(peer, ^(xpc_object_t m) {
			if (xpc_get_type(m) == XPC_TYPE_DICTIONARY) { @autoreleasepool { handle(peer, refs, m); } return; }
			if (m == XPC_ERROR_CONNECTION_INVALID) {
				// the peer is gone: drop its references
				int n = 0;
				for (NSNumber* k in refs.allKeys) {
					int c = [refs[k] intValue];
					for (int i = 0; i < c; i++) dropRef(refs, k.unsignedIntValue);
					n += c;
				}
				LOG("peer gone, %d references released, %lu surfaces left\n", n, (unsigned long)gByID.count);
			}
		});
		// The event handler block copied by xpc_connection_set_event_handler owns refs;
		// release our local +1 from [Refs new] so Refs does not leak on disconnect (-fno-objc-arc).
		[refs release];
		xpc_connection_resume(peer);
	});
	xpc_connection_resume(l);
	fprintf(stderr, "iosurfaced: serving com.apple.IOSurface.Remote\n");
	// x86Sim: CFRunLoopRun keeps the main thread draining the main queue. dispatch_main's
	// pthread_exit parks the A64 JIT main thread so XPC peer handlers never run (backboardd
	// hangs after "simfb: swapchain" waiting for Initialize). Same fix as metalhostd.
	fprintf(stderr, "iosurfaced: CFRunLoopRun\n");
	CFRunLoopRun();
	return 0;
}
