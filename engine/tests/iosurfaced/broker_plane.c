// Exercise host/iosurfaced/broker_plane.h over a real AF_UNIX socketpair with SCM_RIGHTS.
// Build: cc -std=c11 -Wall -Wextra -Werror -O1 -g -fsanitize=address,undefined
//        -I engine/host/metalhostd engine/tests/iosurfaced/broker_plane.c -lpthread -o broker_plane_test
#define _DARWIN_C_SOURCE
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

typedef struct {
	uint32_t width, height, bytesPerRow, offset, pixelFormat, planeCount;
	uint32_t bytesPerElement, elementWidth, elementHeight, allocSize;
} SurfaceState;

typedef struct {
	uint32_t width, height, offset, bytesPerRow, size;
	uint16_t bytesPerElement;
	uint8_t elementWidth, elementHeight;
} PlaneState;

typedef struct xpc_shmem_obj {
	int fd;
	size_t len;
	void* map;
	void* alias;
} xpc_shmem_obj;

typedef xpc_shmem_obj* xpc_object_t;

typedef struct {
	void* mem;
	size_t mapsize;
	uint64_t gpuObject;
	xpc_object_t memory;
	SurfaceState st;
	PlaneState planes[2];
} Surf;

static size_t gPageSize = 16384;
static xpc_shmem_obj* gActiveShmem;
static int gLiveShmems;
static int gShmemCreates;
static bool gBreakSameBacking;
static dev_t gLastShmemDev;
static ino_t gLastShmemIno;

static int makeUnlinkedFile(size_t len) {
	const char* dir = getenv("TMPDIR");
	if (!dir || !*dir) dir = "/var/tmp";
	char path[512];
	int n = snprintf(path, sizeof(path), "%s/x86sim-broker-test-XXXXXX", dir);
	assert(n > 0 && (size_t)n < sizeof(path));
	int fd = mkstemp(path);
	assert(fd >= 0);
	assert(unlink(path) == 0);
	assert(ftruncate(fd, (off_t)len) == 0);
	return fd;
}

static xpc_object_t xpc_shmem_create(void* addr, size_t len) {
	gShmemCreates++;
	xpc_shmem_obj* obj = calloc(1, sizeof(*obj));
	assert(obj != NULL);
	obj->fd = makeUnlinkedFile(len);
	obj->len = len;
	obj->map = addr;
	struct stat st;
	assert(fstat(obj->fd, &st) == 0);
	gLastShmemDev = st.st_dev;
	gLastShmemIno = st.st_ino;
	gActiveShmem = obj;
	gLiveShmems++;
	return obj;
}

static size_t xpc_shmem_map(xpc_object_t memory, void** out) {
	void* p = mmap(NULL, memory->len, PROT_READ | PROT_WRITE, MAP_SHARED, memory->fd, 0);
	if (p == MAP_FAILED) return 0;
	memory->alias = p;
	*out = p;
	return memory->len;
}

static void xpc_release(xpc_object_t memory) {
	if (!memory) return;
	if (gActiveShmem == memory) gActiveShmem = NULL;
	if (memory->fd >= 0) close(memory->fd);
	free(memory);
	gLiveShmems--;
}

static int broker_syscall(int num, ...) {
	assert(num == 599);
	va_list ap;
	va_start(ap, num);
	uint64_t addr = va_arg(ap, uint64_t);
	uint64_t size = va_arg(ap, uint64_t);
	uint64_t* off = va_arg(ap, uint64_t*);
	uint32_t* shared = va_arg(ap, uint32_t*);
	va_end(ap);
	if (!gActiveShmem || size != gActiveShmem->len) return -1;
	*off = 0;
	*shared = 1;
	if (addr == (uint64_t)(uintptr_t)gActiveShmem->map) return dup(gActiveShmem->fd);
	if (addr == (uint64_t)(uintptr_t)gActiveShmem->alias) {
		if (gBreakSameBacking) return makeUnlinkedFile((size_t)size);
		return dup(gActiveShmem->fd);
	}
	return -1;
}

#define BROKER_PLANE_TEST 1
#define broker_getpagesize() (gPageSize)
#include "../../host/iosurfaced/broker_plane.h"

typedef struct {
	int fd;
	bool rejectBind;
	uint32_t objDelCount;
	uint32_t bindCount;
	uint32_t resetCount;
	uint32_t syncCount;
	_Atomic uint32_t layoutCount;
	_Atomic uint32_t lastFormat;
} MockServer;

static bool readExact(int fd, void* dst, size_t n) {
	char* p = dst;
	while (n) {
		ssize_t r = read(fd, p, n);
		if (r < 0 && errno == EINTR) continue;
		if (r <= 0) return false;
		p += r;
		n -= (size_t)r;
	}
	return true;
}

static bool writeExact(int fd, const void* src, size_t n) {
	const char* p = src;
	while (n) {
		ssize_t w = write(fd, p, n);
		if (w < 0 && errno == EINTR) continue;
		if (w <= 0) return false;
		p += w;
		n -= (size_t)w;
	}
	return true;
}

static bool recvHdrFd(int fd, vkmtl_hdr* h, int* outFd) {
	*outFd = -1;
	char* p = (char*)h;
	size_t got = 0;
	while (got < sizeof(*h)) {
		struct iovec iov = {p + got, sizeof(*h) - got};
		union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int) * 2)]; } ctrl;
		struct msghdr msg = {0};
		msg.msg_iov = &iov;
		msg.msg_iovlen = 1;
		msg.msg_control = ctrl.bytes;
		msg.msg_controllen = sizeof(ctrl.bytes);
		ssize_t n;
		do { n = recvmsg(fd, &msg, 0); } while (n < 0 && errno == EINTR);
		if (n <= 0) return false;
		for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
			if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
				int received = -1;
				memcpy(&received, CMSG_DATA(c), sizeof(received));
				if (*outFd < 0) *outFd = received;
				else close(received);
			}
		}
		got += (size_t)n;
	}
	return true;
}

static uint32_t formatBpp(uint32_t fmt) {
	return fmt == 115u ? 8u : 4u;
}

static uint32_t llvmpipePitch(uint32_t w, uint32_t bpp) {
	// Match llvmpipe: 4-pixel raster blocks rounded up to 64-byte cache-line stride.
	return ((((w + 3u) & ~3u) * bpp) + 63u) & ~63u;
}

static void* mockServerThread(void* arg) {
	MockServer* srv = arg;
	vkmtl_hdr h;
	int fd = -1;
	while (recvHdrFd(srv->fd, &h, &fd)) {
		unsigned char body[128];
		assert(h.size <= sizeof(body));
		if (h.size) assert(readExact(srv->fd, body, h.size));
		if (h.op == VKMTL_HELLO) {
			assert(fd < 0);
			const char name[] = "llvmpipe-test";
			uint32_t nameLen = (uint32_t)(sizeof(name) - 1);
			unsigned char rep[64];
			memset(rep, 0, sizeof(rep));
			memcpy(rep + 28, &nameLen, 4);
			memcpy(rep + 32, name, nameLen);
			uint32_t caps = VKMTL_CAP_ALLOC_SURFACE | VKMTL_CAP_BROKER_SURFACE |
			                VKMTL_CAP_SURFACE_PITCH | VKMTL_CAP_BROKER_SURFACE_FD |
			                VKMTL_CAP_BROKER_SURFACE_RESET;
			memcpy(rep + 32 + nameLen, &caps, 4);
			uint32_t linearAlign = 64u;
			memcpy(rep + 36 + nameLen, &linearAlign, 4);
			vkmtl_hdr rh = {VKMTL_HELLO | VKMTL_REPLY, 40 + nameLen, h.seq};
			assert(writeExact(srv->fd, &rh, sizeof(rh)));
			assert(writeExact(srv->fd, rep, rh.size));
		} else if (h.op == VKMTL_TEX_SURFACE_LAYOUT) {
			assert(fd < 0 && h.size == sizeof(broker_layout_req));
			atomic_fetch_add(&srv->layoutCount, 1u);
			broker_layout_req req;
			memcpy(&req, body, sizeof(req));
			uint32_t dp = llvmpipePitch(req.w, formatBpp(req.format));
			broker_layout_rep rep = {-1, 0, 0, 0};
			if (req.pitch == 0 || req.pitch == dp) {
				uint64_t rows = (uint64_t)dp * req.h;
				uint64_t logical = req.logical ? req.logical : rows;
				uint64_t extraRows = (4u - req.h % 4u) % 4u;
				uint64_t required = rows + extraRows * dp;
				if (logical >= rows && logical - rows < BROKER_MAX_LOGICAL_TAIL) {
					uint64_t base = required > logical ? required : logical;
					rep.status = 0;
					rep.pitch = dp;
					rep.logical = logical;
					rep.mapped = (base + 4095u) & ~4095ull;
				}
			}
			vkmtl_hdr rh = {VKMTL_TEX_SURFACE_LAYOUT | VKMTL_REPLY, sizeof(rep), h.seq};
			assert(writeExact(srv->fd, &rh, sizeof(rh)));
			assert(writeExact(srv->fd, &rep, sizeof(rep)));
		} else if (h.op == VKMTL_TEX_BIND_SURFACE) {
			assert(fd >= 0 && h.size == sizeof(broker_surface_req));
			srv->bindCount++;
			broker_surface_req req;
			memcpy(&req, body, sizeof(req));
			atomic_store(&srv->lastFormat, req.format);
			struct stat st;
			assert(fstat(fd, &st) == 0);
			assert(st.st_dev == gLastShmemDev && st.st_ino == gLastShmemIno);
			assert((uint64_t)st.st_size == req.mapped);
			assert(req.mapped % gPageSize == 0);
			close(fd);
			fd = -1;
			uint32_t rep[4] = {0, 0, 0, 0};
			if (srv->rejectBind) {
				int32_t err = -1;
				memcpy(rep, &err, sizeof(err));
			} else {
				rep[1] = (uint32_t)req.pitch;
				uint64_t rid = 0x1000u + req.id;
				memcpy(rep + 2, &rid, sizeof(rid));
			}
			vkmtl_hdr rh = {VKMTL_TEX_BIND_SURFACE | VKMTL_REPLY, sizeof(rep), h.seq};
			assert(writeExact(srv->fd, &rh, sizeof(rh)));
			assert(writeExact(srv->fd, rep, sizeof(rep)));
		} else if (h.op == VKMTL_OBJ_DEL) {
			assert(fd < 0 && h.size == sizeof(uint64_t));
			srv->objDelCount++;
		} else if (h.op == VKMTL_TEX_RESET_SURFACE) {
			assert(fd < 0 && h.size == sizeof(uint64_t));
			srv->resetCount++;
		} else if (h.op == VKMTL_SYNC) {
			assert(fd < 0 && h.size == 0 && h.seq != 0);
			srv->syncCount++;
			vkmtl_hdr rh = {VKMTL_SYNC | VKMTL_REPLY, 0, h.seq};
			assert(writeExact(srv->fd, &rh, sizeof(rh)));
		} else {
			assert(!"unexpected op");
		}
		if (fd >= 0) { close(fd); fd = -1; }
	}
	return NULL;
}

static Surf makeSurfFmt(uint32_t w, uint32_t h, uint32_t pf, uint32_t bpe, uint32_t bpr, uint64_t alloc) {
	Surf s;
	memset(&s, 0, sizeof(s));
	s.st.width = w;
	s.st.height = h;
	s.st.bytesPerRow = bpr;
	s.st.pixelFormat = pf;
	s.st.bytesPerElement = bpe;
	s.st.elementWidth = 1;
	s.st.elementHeight = 1;
	s.st.allocSize = (uint32_t)alloc;
	s.mapsize = (size_t)((alloc + gPageSize - 1) & ~(gPageSize - 1));
	return s;
}

static Surf makeSurf(uint32_t w, uint32_t h, uint32_t bpr) {
	return makeSurfFmt(w, h, 0x42475241u, 4u, bpr, (uint64_t)bpr * h);
}

int main(void) {
	int sv[2];
	assert(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
	MockServer srv = {.fd = sv[1]};
	pthread_t thr;
	assert(pthread_create(&thr, NULL, mockServerThread, &srv) == 0);

	gpuSocket = sv[0];
	assert(handshakeGPU());
	assert(driverPitch && brokerSurfaceFd);

	// 1. 16 KiB arm64 guest page rounding for Compose BGRA8 sizes (including 804x1748!).
	const struct { uint32_t w, h, expectedPitch; uint64_t expectedLogical, expectedMapped; } cases[] = {
		{804, 1748, 3264, 5705472, 5718016},
		{804, 968, 3264, 3159552, 3162112},
		{1206, 2622, 4864, 12753408, 12763136},
	};
	for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
		uint32_t initBpr = ((cases[i].w * 4u) + 255u) & ~255u;
		Surf s = makeSurf(cases[i].w, cases[i].h, initBpr);
		assert(allocateGPUPlane(&s, s.st.allocSize, true, false));
		assert(s.st.bytesPerRow == cases[i].expectedPitch);
		assert(s.st.allocSize == cases[i].expectedLogical);
		assert(s.mapsize == cases[i].expectedMapped);
		assert(s.mapsize % 16384 == 0);
		assert(s.gpuObject != 0 && s.mem != NULL && s.memory != NULL);
		releaseGPU(s.gpuObject);
		xpc_release(s.memory);
		munmap(s.mem, s.mapsize);
		assert(gLiveShmems == 0);
	}

	// 2. Wide-color BGR10A2 ('l10r', 4 bpp) and HDR RGBA16F ('RGhA', 8 bpp) surfaces.
	const struct {
		uint32_t w, h, pf, bpe, expectedFmt, expectedPitch;
		uint64_t expectedLogical, expectedMapped;
	} wideCases[] = {
		{804, 1748, 0x6c313072u, 4, 94, 3264, 5705472, 5718016},
		{406, 182, 0x6c313072u, 4, 94, 1664, 302848, 311296},
		{192, 192, 0x52476841u, 8, 115, 1536, 294912, 294912},
		{174, 174, 0x52476841u, 8, 115, 1408, 244992, 262144},
	};
	for (size_t i = 0; i < sizeof(wideCases) / sizeof(wideCases[0]); i++) {
		uint32_t initBpr = ((wideCases[i].w * wideCases[i].bpe) + 255u) & ~255u;
		Surf s = makeSurfFmt(wideCases[i].w, wideCases[i].h, wideCases[i].pf, wideCases[i].bpe,
		                     initBpr, (uint64_t)initBpr * wideCases[i].h);
		assert(allocateGPUPlane(&s, s.st.allocSize, true, false));
		assert(atomic_load(&srv.lastFormat) == wideCases[i].expectedFmt);
		assert(s.st.bytesPerRow == wideCases[i].expectedPitch);
		assert(s.st.allocSize == wideCases[i].expectedLogical);
		assert(s.mapsize == wideCases[i].expectedMapped);
		assert(s.mapsize % 16384 == 0);
		releaseGPU(s.gpuObject);
		xpc_release(s.memory);
		munmap(s.mem, s.mapsize);
		assert(gLiveShmems == 0);
	}

	// 3. Untagged 2D packed color surfaces (pixelFormat == 0) bind by bpe; 1D blobs do not.
	Surf untagged4 = makeSurfFmt(804, 1748, 0, 4, 3328, 3328ull * 1748);
	assert(allocateGPUPlane(&untagged4, untagged4.st.allocSize, true, false));
	assert(atomic_load(&srv.lastFormat) == 80u && untagged4.st.bytesPerRow == 3264u);
	releaseGPU(untagged4.gpuObject);
	xpc_release(untagged4.memory);
	munmap(untagged4.mem, untagged4.mapsize);

	Surf untagged8 = makeSurfFmt(192, 192, 0, 8, 1536, 1536ull * 192);
	assert(allocateGPUPlane(&untagged8, untagged8.st.allocSize, true, false));
	assert(atomic_load(&srv.lastFormat) == 115u && untagged8.st.bytesPerRow == 1536u);
	releaseGPU(untagged8.gpuObject);
	xpc_release(untagged8.memory);
	munmap(untagged8.mem, untagged8.mapsize);

	uint32_t layoutsBefore1D = atomic_load(&srv.layoutCount);
	Surf blob1D = makeSurfFmt(804, 1, 0, 4, 3328, 3328);
	assert(!allocateGPUPlane(&blob1D, blob1D.st.allocSize, true, false));
	Surf tiny1x1 = makeSurfFmt(1, 1, 0, 4, 256, 256);
	assert(!allocateGPUPlane(&tiny1x1, tiny1x1.st.allocSize, true, false));
	assert(atomic_load(&srv.layoutCount) == layoutsBefore1D);

	// 4. Explicit/negotiated pitch with tile-padded IOSurfaceAllocSize (< 1 MiB) succeeds; >= 1 MiB is rejected early.
	uint64_t paddedAlloc = 3264ull * 1760; // 39,168 B tail over 3264 * 1748
	Surf paddedExplicit = makeSurfFmt(804, 1748, 0x42475241u, 4, 3264, paddedAlloc);
	assert(allocateGPUPlane(&paddedExplicit, paddedExplicit.st.allocSize, false, true));
	assert(paddedExplicit.st.bytesPerRow == 3264u && paddedExplicit.st.allocSize == paddedAlloc);
	assert(paddedExplicit.mapsize == 5750784u && paddedExplicit.mapsize % 16384 == 0);
	releaseGPU(paddedExplicit.gpuObject);
	xpc_release(paddedExplicit.memory);
	munmap(paddedExplicit.mem, paddedExplicit.mapsize);

	uint64_t padded64Alloc = 3264ull * 1792; // 143,616 B 64-row tile tail over 3264 * 1748
	Surf padded64 = makeSurfFmt(804, 1748, 0x42475241u, 4, 3264, padded64Alloc);
	assert(allocateGPUPlane(&padded64, padded64.st.allocSize, false, true));
	assert(padded64.st.bytesPerRow == 3264u && padded64.st.allocSize == padded64Alloc);
	assert(padded64.mapsize % 16384 == 0 && padded64.mapsize - padded64Alloc < BROKER_MAX_MAPPED_TAIL);
	releaseGPU(padded64.gpuObject);
	xpc_release(padded64.memory);
	munmap(padded64.mem, padded64.mapsize);

	uint64_t paddedTileAlloc = 832ull * 1792ull * 4ull; // 258,304 B tail when negotiated to pitch 3264
	Surf paddedTile = makeSurfFmt(804, 1748, 0x42475241u, 4, 3328, paddedTileAlloc);
	assert(allocateGPUPlane(&paddedTile, paddedTile.st.allocSize, true, true));
	assert(paddedTile.st.bytesPerRow == 3264u && paddedTile.st.allocSize == paddedTileAlloc);
	assert(paddedTile.mapsize % 16384 == 0 && paddedTile.mapsize - paddedTileAlloc < BROKER_MAX_MAPPED_TAIL);
	releaseGPU(paddedTile.gpuObject);
	xpc_release(paddedTile.memory);
	munmap(paddedTile.mem, paddedTile.mapsize);

	uint32_t layoutsBeforeHugeTail = atomic_load(&srv.layoutCount);
	Surf hugeTail = makeSurfFmt(804, 1748, 0x42475241u, 4, 3264, 3264ull * 1748 + BROKER_MAX_LOGICAL_TAIL);
	assert(!allocateGPUPlane(&hugeTail, hugeTail.st.allocSize, false, true));
	assert(atomic_load(&srv.layoutCount) == layoutsBeforeHugeTail);

	// 5. Single-plane IOSurfacePlaneInfo (planeCount == 1 at offset 0) binds and updates planes[0];
	// nonzero plane offset or multi-plane surfaces are rejected before querying GPU.
	Surf singlePlane = makeSurfFmt(406, 182, 0x6c313072u, 4, 1792, 1792ull * 182);
	singlePlane.st.planeCount = 1;
	singlePlane.planes[0] = (PlaneState){
		.width = 406, .height = 182, .offset = 0, .bytesPerRow = 1792,
		.size = 1792u * 182u, .bytesPerElement = 4, .elementWidth = 1, .elementHeight = 1,
	};
	assert(allocateGPUPlane(&singlePlane, singlePlane.st.allocSize, true, false));
	assert(singlePlane.st.bytesPerRow == 1664u && singlePlane.st.allocSize == 302848u);
	assert(singlePlane.planes[0].bytesPerRow == 1664u && singlePlane.planes[0].size == 302848u);
	releaseGPU(singlePlane.gpuObject);
	xpc_release(singlePlane.memory);
	munmap(singlePlane.mem, singlePlane.mapsize);

	uint32_t layoutsBeforePlanar = atomic_load(&srv.layoutCount);
	Surf offsetPlane = singlePlane;
	offsetPlane.gpuObject = 0; offsetPlane.mem = NULL; offsetPlane.memory = NULL;
	offsetPlane.planes[0].offset = 64;
	assert(!allocateGPUPlane(&offsetPlane, offsetPlane.st.allocSize, true, false));
	Surf twoPlane = singlePlane;
	twoPlane.gpuObject = 0; twoPlane.mem = NULL; twoPlane.memory = NULL;
	twoPlane.st.planeCount = 2;
	assert(!allocateGPUPlane(&twoPlane, twoPlane.st.allocSize, true, false));
	assert(atomic_load(&srv.layoutCount) == layoutsBeforePlanar);

	// 6. Non-direct explicit pitch fails in TEX_SURFACE_LAYOUT without allocating shmem.
	int createsBefore = gShmemCreates;
	Surf nonDirect = makeSurf(804, 968, 3328);
	assert(!allocateGPUPlane(&nonDirect, nonDirect.st.allocSize, false, true));
	assert(gShmemCreates == createsBefore && gLiveShmems == 0 && nonDirect.gpuObject == 0);

	// 7. Snapshot inode mismatch in sameBacking aborts before TEX_BIND_SURFACE and leaks nothing.
	uint32_t bindsBefore = srv.bindCount;
	gBreakSameBacking = true;
	Surf snap = makeSurf(804, 968, 3328);
	assert(!allocateGPUPlane(&snap, snap.st.allocSize, true, false));
	assert(srv.bindCount == bindsBefore && gLiveShmems == 0 && snap.memory == NULL && snap.mem == NULL);
	gBreakSameBacking = false;

	// 8. Server rejecting TEX_BIND_SURFACE cleans up mapping and xpc_object_t without leaking.
	srv.rejectBind = true;
	Surf rejected = makeSurf(804, 968, 3328);
	assert(!allocateGPUPlane(&rejected, rejected.st.allocSize, true, false));
	assert(gLiveShmems == 0 && rejected.gpuObject == 0 && rejected.memory == NULL && rejected.mem == NULL);
	srv.rejectBind = false;

	// 9. BrokerPlane reuse pool recycles matching parked surfaces without re-querying layout
	// or re-binding, zeroes backing pages, sends TEX_RESET_SURFACE, and drains on disconnectGPU.
	uint32_t bindsBeforePool = srv.bindCount;
	uint32_t layoutsBeforePool = atomic_load(&srv.layoutCount);
	Surf poolA = makeSurf(402, 874, 1664);
	assert(allocateGPUPlane(&poolA, poolA.st.allocSize, true, false));
	uint64_t poolObj = poolA.gpuObject;
	memset(poolA.mem, 0x5a, poolA.mapsize);
	assert(parkGPUPlane(&poolA));
	assert(poolA.gpuObject == 0 && poolA.mem == NULL && poolA.memory == NULL && gLiveShmems == 1);
	Surf poolB = makeSurf(402, 874, 1664);
	assert(allocateGPUPlane(&poolB, poolB.st.allocSize, true, false));
	assert(poolB.gpuObject == poolObj);
	assert(srv.bindCount == bindsBeforePool + 1);
	assert(atomic_load(&srv.layoutCount) == layoutsBeforePool + 1);
	assert(((unsigned char*)poolB.mem)[0] == 0 && ((unsigned char*)poolB.mem)[poolB.mapsize - 1] == 0);
	assert(parkGPUPlane(&poolB));
	assert(gLiveShmems == 1);

	disconnectGPU();
	assert(gLiveShmems == 0);
	assert(pthread_join(thr, NULL) == 0);
	close(sv[1]);
	assert(srv.objDelCount == 13 && srv.bindCount == 15 && srv.resetCount == 1 && srv.syncCount == 1 && atomic_load(&srv.layoutCount) == 17);
	return 0;
}
