// Private to iosurfaced.m. Creation and release both run on the IOSurface service's serial queue.
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
#include "vkmtl_proto.h"

#ifndef broker_getpagesize
#define broker_getpagesize() ((size_t)getpagesize())
#endif

// Caller-supplied IOSurfaceAllocSize may include multi-row tile padding beyond pitch * height
// (e.g., 64-row alignment = 143,616 B on 804x1748@3264, or 832x1792x4 = 258,304 B). Keep the
// page-rounding mapped tail strictly under 64 KiB while allowing up to 1 MiB of logical tail.
#define BROKER_MAX_LOGICAL_TAIL (1024ull * 1024ull)
#define BROKER_MAX_MAPPED_TAIL 65536ull
#define BROKER_POOL_MAX 32u
#define BROKER_POOL_MAX_BYTES (128ull * 1024ull * 1024ull)
#define BROKER_POOL_MAX_ENTRY_BYTES (16ull * 1024ull * 1024ull)
#define BROKER_POOL_IDLE_SEC 30

static int gpuSocket = -1;
static uint64_t nextGPUObject = 1;
static bool incompatibleGPU;
static bool driverPitch;
static bool brokerSurfaceFd;
static bool brokerSurfaceReset;

typedef struct {
	uint64_t gpuObject;
	xpc_object_t memory;
	void* mem;
	size_t mapsize;
	uint32_t width, height, format, pitch;
	uint64_t logical;
	int64_t parkedSec;
} BrokerPoolEntry;

static BrokerPoolEntry brokerPool[BROKER_POOL_MAX];
static size_t brokerPoolCount;
static size_t brokerPoolBytes;
static void brokerPoolClear(bool notifyGpu);

typedef struct {
	uint32_t w, h, format, usage;
	uint64_t pitch, logical;
} broker_layout_req;
typedef struct {
	int32_t status;
	uint32_t pitch;
	uint64_t logical, mapped;
} broker_layout_rep;
typedef struct {
	uint64_t id;
	uint32_t w, h, format, usage;
	uint64_t pitch, logical, mapped;
} broker_surface_req;
_Static_assert(sizeof(broker_layout_req) == 32, "TEX_SURFACE_LAYOUT req");
_Static_assert(sizeof(broker_layout_rep) == 24, "TEX_SURFACE_LAYOUT rep");
_Static_assert(sizeof(broker_surface_req) == 48, "TEX_BIND_SURFACE / TEX_ALLOC_SURFACE req");

static void disconnectGPU(void) {
	brokerPoolClear(false);
	if (gpuSocket >= 0) close(gpuSocket);
	gpuSocket = -1;
	driverPitch = false;
	brokerSurfaceFd = false;
	brokerSurfaceReset = false;
}

static bool transferGPU(void* bytes, size_t length, bool sending) {
	char* p = bytes;
	while (length) {
		ssize_t n = sending ? write(gpuSocket, p, length) : read(gpuSocket, p, length);
		if (n < 0 && errno == EINTR) continue;
		if (n <= 0) return false;
		p += n;
		length -= (size_t)n;
	}
	return true;
}

static bool sendGPU(uint32_t op, uint64_t sequence, void* body, uint32_t size) {
	vkmtl_hdr h = {op, size, sequence};
	return transferGPU(&h, sizeof(h), true) && (!size || transferGPU(body, size, true));
}

static bool sendGPUFd(uint32_t op, uint64_t sequence, void* body, uint32_t size, int fd) {
	vkmtl_hdr h = {op, size, sequence};
	struct iovec iov[2] = {
		{&h, sizeof(h)},
		{body, size},
	};
	union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; } control;
	memset(&control, 0, sizeof(control));
	struct msghdr msg = {0};
	msg.msg_iov = iov;
	msg.msg_iovlen = size ? 2 : 1;
	msg.msg_control = control.bytes;
	msg.msg_controllen = CMSG_SPACE(sizeof(int));
	struct cmsghdr* c = CMSG_FIRSTHDR(&msg);
	c->cmsg_level = SOL_SOCKET;
	c->cmsg_type = SCM_RIGHTS;
	c->cmsg_len = CMSG_LEN(sizeof(int));
	memcpy(CMSG_DATA(c), &fd, sizeof(fd));
	int flags = 0;
#ifdef MSG_NOSIGNAL
	flags = MSG_NOSIGNAL;
#endif
	ssize_t n;
	do { n = sendmsg(gpuSocket, &msg, flags); } while (n < 0 && errno == EINTR);
	if (n <= 0) return false;
	size_t sent = (size_t)n;
	if (sent < sizeof(h)) {
		if (!transferGPU((char*)&h + sent, sizeof(h) - sent, true)) return false;
		return !size || transferGPU(body, size, true);
	}
	sent -= sizeof(h);
	return sent >= size || transferGPU((char*)body + sent, size - sent, true);
}

static bool handshakeGPU(void) {
	uint32_t hello[] = {VKMTL_VERSION, (uint32_t)getpid()};
	vkmtl_hdr h;
	unsigned char data[4096];
	if (!sendGPU(VKMTL_HELLO, 1, hello, sizeof(hello)) || !transferGPU(&h, sizeof(h), false) ||
	    h.op != (VKMTL_HELLO | VKMTL_REPLY) || h.seq != 1 || h.size < 32 || h.size > sizeof(data) ||
	    !transferGPU(data, h.size, false)) goto fail;
	uint32_t nameSize, caps = 0;
	memcpy(&nameSize, data + 28, 4);
	if (h.size >= 36 && nameSize <= h.size - 36) memcpy(&caps, data + 32 + nameSize, 4);
	driverPitch = (caps & VKMTL_CAP_SURFACE_PITCH) != 0;
	brokerSurfaceFd = (caps & VKMTL_CAP_BROKER_SURFACE_FD) != 0;
	brokerSurfaceReset = (caps & VKMTL_CAP_BROKER_SURFACE_RESET) != 0;
	if (caps & (VKMTL_CAP_BROKER_SURFACE | VKMTL_CAP_BROKER_SURFACE_FD)) return true;
	incompatibleGPU = true;
fail:
	disconnectGPU();
	return false;
}

static bool connectGPU(void) {
	if (gpuSocket >= 0) return true;
	const char* path = getenv("X86SIM_MTLVK_SOCKET");
	if (!path || !*path || incompatibleGPU) return false;
	struct sockaddr_un addr = {0};
	addr.sun_family = AF_UNIX;
	if (snprintf(addr.sun_path, sizeof(addr.sun_path), "/Volumes/SystemRoot%s", path) >= (int)sizeof(addr.sun_path)) return false;
	gpuSocket = socket(AF_UNIX, SOCK_STREAM, 0);
	if (gpuSocket < 0) return false;
	struct timeval timeout = {.tv_sec = 1};
#ifdef SO_NOSIGPIPE
	int one = 1;
	if (setsockopt(gpuSocket, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one))) goto fail;
#endif
	if (setsockopt(gpuSocket, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) ||
	    setsockopt(gpuSocket, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ||
	    connect(gpuSocket, (struct sockaddr*)&addr, sizeof(addr))) goto fail;
	return handshakeGPU();
fail:
	disconnectGPU();
	return false;
}

static void releaseGPU(uint64_t id) {
	if (id && gpuSocket >= 0 && !sendGPU(VKMTL_OBJ_DEL, 0, &id, sizeof(id))) disconnectGPU();
}

// recvmsg must consume the first byte of the reply. A plain read there discards SCM_RIGHTS.
static bool receivePlane(uint64_t id, int* fd, int32_t* status, uint32_t* pitch) {
	vkmtl_hdr h;
	struct iovec iov = {&h, sizeof(h)};
	union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int) * 4)]; } control;
	struct msghdr msg = {0};
	msg.msg_iov = &iov;
	msg.msg_iovlen = 1;
	msg.msg_control = control.bytes;
	msg.msg_controllen = sizeof(control.bytes);
	ssize_t n;
	do { n = recvmsg(gpuSocket, &msg, 0); } while (n < 0 && errno == EINTR);
	if (n <= 0) return false;
	bool valid = !(msg.msg_flags & MSG_CTRUNC);
	for (struct cmsghdr* c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
		if (c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS || c->cmsg_len < CMSG_LEN(0)) {
			valid = false;
			continue;
		}
		size_t count = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
		for (size_t i = 0; i < count; ++i) {
			int received;
			memcpy(&received, (char*)CMSG_DATA(c) + i * sizeof(int), sizeof(int));
			if (*fd < 0) *fd = received;
			else { close(received); valid = false; }
		}
	}
	uint32_t reply[4];
	if (!valid || !transferGPU((char*)&h + n, sizeof(h) - (size_t)n, false) ||
	    h.op != (VKMTL_TEX_ALLOC_SURFACE | VKMTL_REPLY) || h.seq != id ||
	    h.size != sizeof(reply) || !transferGPU(reply, sizeof(reply), false)) return false;
	memcpy(status, reply, sizeof(*status));
	*pitch = reply[1];
	return (*status == 0) == (*fd >= 0);
}

#ifndef BROKER_PLANE_TEST
extern int broker_syscall(int, ...) __asm("_syscall");
#endif

// Verify that the MemoryObject actually exports this file, including any page-rounded tail.
// Some Darling mappings are snapshots or are moved into a new file on first Mach sharing.
static bool sameBacking(xpc_object_t memory, int fd, size_t bytes) {
	void* alias = NULL;
	size_t length = xpc_shmem_map(memory, &alias);
	if (!length) return false;
	uint64_t offset = 0;
	uint32_t shared = 0;
	int other = length == bytes ? broker_syscall(599, (uint64_t)(uintptr_t)alias, (uint64_t)bytes, &offset, &shared) : -1;
	struct stat a, b;
	bool same = other >= 0 && shared && !offset && !fstat(fd, &a) && !fstat(other, &b) &&
	    a.st_dev == b.st_dev && a.st_ino == b.st_ino;
	if (other >= 0) close(other);
	munmap(alias, length);
	return same;
}

static bool brokerFormatForSurface(const SurfaceState* st, uint32_t bpe,
                                   uint32_t* outFormat, uint32_t* outBpp) {
	switch (st->pixelFormat) {
	case 0x42475241u: /* 'BGRA' -> MTLPixelFormatBGRA8Unorm */
		*outFormat = 80;
		*outBpp = 4;
		return bpe == 4;
	case 0x52474241u: /* 'RGBA' -> MTLPixelFormatRGBA8Unorm */
		*outFormat = 70;
		*outBpp = 4;
		return bpe == 4;
	case 0x6c313072u: /* 'l10r' kCVPixelFormatType_ARGB2101010LEPacked -> MTLPixelFormatBGR10A2Unorm */
		*outFormat = 94;
		*outBpp = 4;
		return bpe == 4;
	case 0x52476841u: /* 'RGhA' kCVPixelFormatType_64RGBAHalf -> MTLPixelFormatRGBA16Float */
		*outFormat = 115;
		*outBpp = 8;
		return bpe == 8;
	case 0:
		// Untagged 2D packed color surfaces (omitted IOSurfacePixelFormat, e.g. CAMetalLayer /
		// Metal backing stores specifying only width/height/bytesPerElement). Root promotion adds
		// PIXEL_FORMAT_VIEW so any compatible same-width format opens zero-copy; skip 1D blobs.
		if (st->width <= 1 || st->height <= 1) return false;
		if (bpe == 4) {
			*outFormat = 80;
			*outBpp = 4;
			return true;
		}
		if (bpe == 8) {
			*outFormat = 115;
			*outBpp = 8;
			return true;
		}
		return false;
	default:
		return false;
	}
}

static bool brokerPlaneSpec(const Surf* s, uint32_t* outFormat, uint32_t* outBpp, uint32_t* outBpr) {
	const SurfaceState* st = &s->st;
	if (!st->width || !st->height || st->offset) return false;
	uint32_t bpe = 0, bpr = 0;
	if (st->planeCount == 0) {
		if (st->elementWidth != 1 || st->elementHeight != 1) return false;
		bpe = st->bytesPerElement;
		bpr = st->bytesPerRow;
	} else if (st->planeCount == 1) {
		const PlaneState* p0 = &s->planes[0];
		if (p0->offset || p0->width != st->width || p0->height != st->height ||
		    p0->elementWidth != 1 || p0->elementHeight != 1)
			return false;
		bpe = p0->bytesPerElement;
		bpr = p0->bytesPerRow;
	} else {
		return false;
	}
	uint32_t format = 0, bpp = 0;
	if (!brokerFormatForSurface(st, bpe, &format, &bpp)) return false;
	if (bpr < (uint64_t)st->width * bpp || bpr % bpp) return false;
	*outFormat = format;
	*outBpp = bpp;
	*outBpr = bpr;
	return true;
}

static int64_t brokerNowSec(void) {
	struct timespec ts;
	if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) return (int64_t)ts.tv_sec;
	return 0;
}

#ifndef BROKER_PLANE_TEST
// All broker pool state and timers are serialized on dispatch_get_main_queue() (see iosurfaced.m).
static dispatch_source_t brokerPoolTimer;
static bool brokerPoolTimerArmed;
static void brokerPoolEvictExpired(int64_t now);

static void brokerPoolSyncTimer(void) {
	dispatch_assert_queue(dispatch_get_main_queue());
	if (brokerPoolCount == 0) {
		if (brokerPoolTimer && brokerPoolTimerArmed) {
			dispatch_source_set_timer(brokerPoolTimer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
			brokerPoolTimerArmed = false;
		}
		return;
	}
	if (!brokerPoolTimer) {
		brokerPoolTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
		if (!brokerPoolTimer) return;
		dispatch_source_set_event_handler(brokerPoolTimer, ^{
			brokerPoolTimerArmed = false;
			brokerPoolEvictExpired(brokerNowSec());
			brokerPoolSyncTimer();
		});
		dispatch_resume(brokerPoolTimer);
	}
	int64_t now = brokerNowSec();
	int64_t due = brokerPool[0].parkedSec + BROKER_POOL_IDLE_SEC;
	int64_t delaySec = due > now ? (due - now) : 1;
	dispatch_source_set_timer(brokerPoolTimer, dispatch_time(DISPATCH_TIME_NOW, delaySec * NSEC_PER_SEC),
	                          DISPATCH_TIME_FOREVER, 1 * NSEC_PER_SEC);
	brokerPoolTimerArmed = true;
}
#else
static void brokerPoolSyncTimer(void) {}
#endif

static void brokerPoolDropAt(size_t idx, bool notifyGpu) {
	BrokerPoolEntry e = brokerPool[idx];
	if (idx + 1 < brokerPoolCount) {
		memmove(&brokerPool[idx], &brokerPool[idx + 1], (brokerPoolCount - idx - 1) * sizeof(e));
	}
	brokerPoolCount--;
	brokerPoolBytes -= e.mapsize;
	if (notifyGpu) releaseGPU(e.gpuObject);
	if (e.memory) xpc_release(e.memory);
	if (e.mem) munmap(e.mem, e.mapsize);
}

static void brokerPoolClear(bool notifyGpu) {
	while (brokerPoolCount > 0) brokerPoolDropAt(brokerPoolCount - 1, notifyGpu);
	brokerPoolSyncTimer();
}

static void brokerPoolEvictExpired(int64_t now) {
	size_t i = 0;
	while (i < brokerPoolCount) {
		if (now > brokerPool[i].parkedSec && now - brokerPool[i].parkedSec >= BROKER_POOL_IDLE_SEC) {
			brokerPoolDropAt(i, true);
		} else {
			i++;
		}
	}
}

static bool parkGPUPlane(Surf* s) {
	if (!brokerSurfaceReset || gpuSocket < 0 || !s->gpuObject || !s->memory || !s->mem ||
	    !s->mapsize || s->mapsize > BROKER_POOL_MAX_ENTRY_BYTES) {
		return false;
	}
	uint32_t format = 0, bpp = 0, bpr = 0;
	if (!brokerPlaneSpec(s, &format, &bpp, &bpr)) return false;
	int64_t now = brokerNowSec();
	brokerPoolEvictExpired(now);
	while (brokerPoolCount > 0 &&
	       (brokerPoolCount >= BROKER_POOL_MAX || brokerPoolBytes + s->mapsize > BROKER_POOL_MAX_BYTES)) {
		brokerPoolDropAt(0, true);
	}
	if (brokerPoolCount >= BROKER_POOL_MAX || brokerPoolBytes + s->mapsize > BROKER_POOL_MAX_BYTES) {
		brokerPoolSyncTimer();
		return false;
	}
	BrokerPoolEntry e = {
		.gpuObject = s->gpuObject,
		.memory = s->memory,
		.mem = s->mem,
		.mapsize = s->mapsize,
		.width = s->st.width,
		.height = s->st.height,
		.format = format,
		.pitch = bpr,
		.logical = s->st.allocSize,
		.parkedSec = now,
	};
	brokerPool[brokerPoolCount++] = e;
	brokerPoolBytes += e.mapsize;
	brokerPoolSyncTimer();
	s->gpuObject = 0;
	s->memory = NULL;
	s->mem = NULL;
	s->mapsize = 0;
	return true;
}

static bool takePooledGPUPlane(Surf* s, uint32_t format, uint32_t inBpr, uint64_t logical,
                               bool negotiate, bool fixedSize) {
	if (!brokerSurfaceReset || !brokerPoolCount) return false;
	brokerPoolEvictExpired(brokerNowSec());
	for (size_t i = brokerPoolCount; i > 0; i--) {
		size_t idx = i - 1;
		BrokerPoolEntry* p = &brokerPool[idx];
		if (p->width != s->st.width || p->height != s->st.height || p->format != format) continue;
		if (negotiate) {
			if (fixedSize && p->logical != logical) continue;
		} else {
			if (p->pitch != inBpr || p->logical != logical) continue;
		}
		BrokerPoolEntry e = *p;
		if (idx + 1 < brokerPoolCount) {
			memmove(&brokerPool[idx], &brokerPool[idx + 1], (brokerPoolCount - idx - 1) * sizeof(e));
		}
		brokerPoolCount--;
		brokerPoolBytes -= e.mapsize;
		brokerPoolSyncTimer();
		memset(e.mem, 0, e.mapsize);
		// Follow TEX_RESET_SURFACE with a synchronous VKMTL_SYNC barrier so mtlvk has cleared
		// BrokerPlane.alpha_state BEFORE this recycled IOSurface is returned to any other client
		// connection over XPC (eliminates cross-connection stale Opaque race).
		uint64_t syncSeq = nextGPUObject++;
		vkmtl_hdr syncReply;
		if (!sendGPU(VKMTL_TEX_RESET_SURFACE, 0, &e.gpuObject, sizeof(e.gpuObject)) ||
		    !sendGPU(VKMTL_SYNC, syncSeq, NULL, 0) ||
		    !transferGPU(&syncReply, sizeof(syncReply), false) ||
		    syncReply.op != (VKMTL_SYNC | VKMTL_REPLY) || syncReply.seq != syncSeq ||
		    syncReply.size != 0) {
			if (e.memory) xpc_release(e.memory);
			if (e.mem) munmap(e.mem, e.mapsize);
			disconnectGPU();
			return false;
		}
		if (negotiate) {
			s->st.bytesPerRow = e.pitch;
			s->st.allocSize = (uint32_t)e.logical;
			if (s->st.planeCount == 1) {
				s->planes[0].bytesPerRow = e.pitch;
				s->planes[0].size = (uint32_t)e.logical;
			}
		}
		s->mapsize = e.mapsize;
		s->mem = e.mem;
		s->memory = e.memory;
		s->gpuObject = e.gpuObject;
		return true;
	}
	return false;
}

static bool querySurfaceLayout(const SurfaceState* st, uint32_t format, uint32_t inBpr,
                               uint64_t logical, bool negotiate, bool fixedSize,
                               broker_layout_rep* out) {
	broker_layout_req req = {
		st->width, st->height, format, 5,
		negotiate ? 0 : inBpr,
		(negotiate && !fixedSize) ? 0 : logical,
	};
	uint64_t seq = nextGPUObject++;
	vkmtl_hdr h;
	broker_layout_rep rep;
	if (!sendGPU(VKMTL_TEX_SURFACE_LAYOUT, seq, &req, sizeof(req)) ||
	    !transferGPU(&h, sizeof(h), false) ||
	    h.op != (VKMTL_TEX_SURFACE_LAYOUT | VKMTL_REPLY) || h.seq != seq ||
	    h.size != sizeof(rep) || !transferGPU(&rep, sizeof(rep), false)) {
		disconnectGPU();
		return false;
	}
	*out = rep;
	return true;
}

static bool bindDarlingGPUPlane(Surf* s, uint32_t format, uint32_t bpp, uint32_t inBpr,
                                uint64_t logical, bool negotiate, bool fixedSize) {
	SurfaceState* st = &s->st;
	broker_layout_rep layout;
	if (!querySurfaceLayout(st, format, inBpr, logical, negotiate, fixedSize, &layout)) return false;
	if (layout.status) {
		uint64_t span = (uint64_t)inBpr * st->height;
		return negotiate && logical >= span && logical - span < BROKER_MAX_LOGICAL_TAIL &&
		    bindDarlingGPUPlane(s, format, bpp, inBpr, logical, false, fixedSize);
	}

	uint64_t pg = broker_getpagesize();
	if (!pg || (pg & (pg - 1))) return false;
	uint64_t pitch = layout.pitch;
	uint64_t outLogical = layout.logical;
	uint64_t rows = pitch * st->height;
	bool valid = pitch >= (uint64_t)st->width * bpp && !(pitch % bpp) &&
	    (negotiate ? (!(pitch % 64) && (!fixedSize || outLogical == logical))
	               : (pitch == inBpr && outLogical == logical)) &&
	    outLogical >= rows && outLogical - rows < BROKER_MAX_LOGICAL_TAIL && outLogical <= INT32_MAX &&
	    layout.mapped >= outLogical && layout.mapped <= (1ull << 31) &&
	    layout.mapped <= (1ull << 31) - (pg - 1);
	if (!valid) return false;
	// Round the mapping up to the guest page size (16 KiB on arm64) so Darling's
	// Mach memory entry covers whole guest pages and keeps the same memfd inode.
	uint64_t mapped = (layout.mapped + pg - 1) & ~(pg - 1);
	if (mapped > (1ull << 31) || mapped - outLogical >= BROKER_MAX_MAPPED_TAIL) return false;

	void* map = mmap(NULL, (size_t)mapped, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANON, -1, 0);
	if (map == MAP_FAILED) return false;
	// Promoting MAP_SHARED|MAP_ANON via xpc_shmem_create creates a darling-memory-entry memfd
	// tracked in darlingserver's descriptor table, so every process shares the same inode.
	xpc_object_t memory = xpc_shmem_create(map, (size_t)mapped);
	if (!memory) {
		munmap(map, (size_t)mapped);
		return false;
	}
	uint64_t off = 0;
	uint32_t shared = 0;
	int fd = broker_syscall(599, (uint64_t)(uintptr_t)map, mapped, &off, &shared);
	struct stat info;
	bool backingOk = fd >= 0 && shared && !off && !fstat(fd, &info) &&
	    info.st_size == (off_t)mapped && sameBacking(memory, fd, (size_t)mapped);
	if (!backingOk) {
		if (fd >= 0) close(fd);
		xpc_release(memory);
		munmap(map, (size_t)mapped);
		return false;
	}

	uint64_t id = nextGPUObject++;
	broker_surface_req req = {id, st->width, st->height, format, 5, pitch, outLogical, mapped};
	bool sent = sendGPUFd(VKMTL_TEX_BIND_SURFACE, id, &req, sizeof(req), fd);
	close(fd);
	vkmtl_hdr h;
	uint32_t reply[4];
	if (!sent || !transferGPU(&h, sizeof(h), false) ||
	    h.op != (VKMTL_TEX_BIND_SURFACE | VKMTL_REPLY) || h.seq != id ||
	    h.size != sizeof(reply) || !transferGPU(reply, sizeof(reply), false)) {
		xpc_release(memory);
		munmap(map, (size_t)mapped);
		disconnectGPU();
		return false;
	}
	int32_t status = -1;
	memcpy(&status, reply, sizeof(status));
	if (status != 0 || reply[1] != (uint32_t)pitch) {
		xpc_release(memory);
		munmap(map, (size_t)mapped);
		return false;
	}
	if (negotiate) {
		st->bytesPerRow = (uint32_t)pitch;
		st->allocSize = (uint32_t)outLogical;
		if (st->planeCount == 1) {
			s->planes[0].bytesPerRow = (uint32_t)pitch;
			s->planes[0].size = (uint32_t)outLogical;
		}
	}
	s->mapsize = (size_t)mapped;
	s->mem = map;
	s->memory = memory;
	s->gpuObject = id;
	return true;
}

static bool allocateGPUPlane(Surf* s, uint64_t logical, bool implicitPitch, bool fixedSize) {
	SurfaceState* st = &s->st;
	uint32_t format = 0, bpp = 0, inBpr = 0;
	if (!brokerPlaneSpec(s, &format, &bpp, &inBpr) || logical > UINT32_MAX || !connectGPU()) return false;
	uint64_t span = (uint64_t)inBpr * st->height;
	bool negotiate = implicitPitch && driverPitch;
	if (!negotiate && (logical < span || logical - span >= BROKER_MAX_LOGICAL_TAIL)) return false;
	if (takePooledGPUPlane(s, format, inBpr, logical, negotiate, fixedSize)) return true;
	if (brokerSurfaceFd) return bindDarlingGPUPlane(s, format, bpp, inBpr, logical, negotiate, fixedSize);
	// Legacy fallback for an mtlvk server without CAP_BROKER_SURFACE_FD.
	// llvmpipe lays out an uncompressed 2D image in four-row raster blocks.
	// Reserve its final partial block before publication. IOSurfaceAllocSize
	// and the buffer exposed to the client still describe the logical bytes.
	size_t mapped = s->mapsize;
	uint64_t pg = broker_getpagesize();
	uint64_t extraRows = (4u - st->height % 4u) % 4u;
	uint64_t imageBytes = span + extraRows * inBpr;
	uint64_t padded = (imageBytes + pg - 1) & ~(pg - 1);
	// Respect the broker's maximum buffer length and mapped-tail limit.
	if (padded > mapped && padded <= (1ull << 31) && padded - logical < BROKER_MAX_MAPPED_TAIL)
		mapped = (size_t)padded;
	uint64_t id = nextGPUObject++;
	broker_surface_req request =
	    {id, st->width, st->height, format, 5, inBpr, logical, mapped};
	if (negotiate) {
		request.pitch = request.mapped = 0;
		request.logical = fixedSize ? logical : 0;
	}
	uint32_t pitch = 0;
	int fd = -1;
	int32_t status = -1;
	if (!sendGPU(VKMTL_TEX_ALLOC_SURFACE, id, &request, sizeof(request)) || !receivePlane(id, &fd, &status, &pitch)) {
		if (fd >= 0) close(fd);
		disconnectGPU();
		return false;
	}
	if (status) return negotiate && allocateGPUPlane(s, logical, false, fixedSize);
	struct stat info;
	void* map = MAP_FAILED;
	bool valid = !fstat(fd, &info);
	if (negotiate) {
		uint64_t rows = (uint64_t)pitch * st->height;
		if (!fixedSize) logical = rows;
		valid = valid && pitch >= (uint64_t)st->width * bpp && !(pitch % 64) &&
		    logical >= rows && logical - rows < BROKER_MAX_LOGICAL_TAIL && logical <= INT32_MAX && info.st_size > 0 && (uint64_t)info.st_size >= logical &&
		    (uint64_t)info.st_size <= (1ull << 31) && (uint64_t)info.st_size - logical < BROKER_MAX_MAPPED_TAIL &&
		    !((uint64_t)info.st_size % pg);
		if (valid) mapped = (size_t)info.st_size;
	}
	if (valid && info.st_size == (off_t)mapped)
		map = mmap(NULL, mapped, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	xpc_object_t memory = map == MAP_FAILED ? NULL : xpc_shmem_create(map, mapped);
	bool ok = memory && sameBacking(memory, fd, mapped);
	close(fd);
	if (!ok) {
		if (memory) xpc_release(memory);
		if (map != MAP_FAILED) munmap(map, mapped);
		releaseGPU(id);
		return false;
	}
	if (negotiate) {
		st->bytesPerRow = pitch;
		st->allocSize = (uint32_t)logical;
		if (st->planeCount == 1) {
			s->planes[0].bytesPerRow = pitch;
			s->planes[0].size = (uint32_t)logical;
		}
	}
	s->mapsize = mapped;
	s->mem = map;
	s->memory = memory;
	s->gpuObject = id;
	return true;
}
