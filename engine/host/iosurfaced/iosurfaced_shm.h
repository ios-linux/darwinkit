#pragma once

// x86Sim: shared-memory IOSurface control plane between iosurfaced and libsimshim.
// Hot IOSurface XPC methods (Lock when GPU-idle, Unlock, GetPlaneState, BindAccel,
// NeedsBindAccelerator, SetPurgeable, UseCount/IsInUse, CategoryUseCount,
// GetYCbCrMatrix) are served in-process via C11 atomics + seqlock, bypassing Mach/XPC
// round-trips through darlingserver and iosurfaced. Lifecycle, SignalEvent (Method 19),
// metadata methods (Create/Lookup/Release/CreateMachPort/Values/BulkAttachments), and
// GPU-busy sync Locks continue through iosurfaced XPC using the same atomic counters as
// single source of truth.

#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#ifndef IOSURF_PENDING_PATH
#define IOSURF_PENDING_PATH "/private/tmp/x86sim-iosurface-pending"
#endif
#ifndef IOSURF_PENDING_N
#define IOSURF_PENDING_N 65536u
#endif
#define kIOSurfaceLockAvoidSync 2u

#define IOSURF_SHM_PATH "/private/tmp/x86sim-iosurface-shm"
#define IOSURF_SHM_MAGIC 0x58384953u /* 'X8IS' */
#define IOSURF_SHM_VERSION 4u
#define IOSURF_SHM_SLOTS 4096u
#define IOSURF_SHM_MASK (IOSURF_SHM_SLOTS - 1u)
#define IOSURF_MAXPLANES 20u

#define IOSURF_BULK_COUNT 15u
#define IOSURF_BULK_EMPTY 0u
#define IOSURF_BULK_SCALAR 1u
#define IOSURF_BULK_FALLBACK 2u

#define IOSURF_VAL_NONE 0u
#define IOSURF_VAL_UINT64 1u
#define IOSURF_VAL_INT64 2u
#define IOSURF_VAL_BOOL 3u
#define IOSURF_VAL_DOUBLE 4u
#define IOSURF_VAL_DATA 5u

#define IOSURF_BULK_BLOB_MAX 256u
#define IOSURF_PROPS_MAX 4096u
#define IOSURF_CS_MAX 4096u

#define IOSURF_CACHE_ABSENT 0u
#define IOSURF_CACHE_INLINE 1u
#define IOSURF_CACHE_FALLBACK 2u

__attribute__((unused))
static const char* const kIosurfBulkKeys[IOSURF_BULK_COUNT + 1] = {
	"CleanAperture", "PixelAspectRatio", "MasteringDisplayColorVolume", "GammaLevel",
	"EDRFactor", "ContentLightLevelInfo", "FieldCount", "FieldDetail", "YCbCrMatrixIndex", "ColorPrimariesIndex",
	"TransferFunctionIndex", "ChromaLocationTopField", "ChromaLocationBottomField", "ChromaSubsampling",
	"PremultipliedAlpha", NULL
};

#pragma pack(push, 1)
typedef struct {
	uint32_t zero, id, allocSize, width, height, bytesPerRow, offset, pixelFormat, cacheMode, planeCount;
	uint32_t bytesPerElement, elementWidth, elementHeight, seed, subsampling;
	uint8_t flags;
	uint64_t traceID;
	uint8_t pad[3];
} SurfaceState;
typedef struct {
	uint16_t zero, index;
	uint32_t width, height, offset, bytesPerRow, size;
	uint32_t extended[4];
	uint16_t bytesPerElement;
	uint8_t elementWidth, elementHeight, ncomp;
	uint8_t depth[4], bitoff[4], name[4], type[4], range[4];
	uint8_t pad[7];
} PlaneState;
#pragma pack(pop)
_Static_assert(sizeof(SurfaceState) == 0x48, "SurfaceState");
_Static_assert(sizeof(PlaneState) == 0x48, "PlaneState");

typedef struct {
	uint32_t state;
	uint32_t mask;
	uint8_t kind[IOSURF_BULK_COUNT];
	uint64_t val[IOSURF_BULK_COUNT];
	uint16_t dataOff[IOSURF_BULK_COUNT];
	uint16_t dataLen[IOSURF_BULK_COUNT];
	uint16_t blobUsed;
	uint8_t blob[IOSURF_BULK_BLOB_MAX];
} IosurfBulkSnapshot;

typedef struct {
	_Atomic uint32_t seq;       // even = stable, odd = writer in progress
	_Atomic uint32_t alive;     // 1 = live, 0 = unused/freed
	_Atomic uint32_t epoch;     // odd = live publication epoch, even = unpublished (bumped only on publish/unpublish)
	uint32_t sid;
	_Atomic uint64_t seed;      // packed (epoch << 32) | seed
	_Atomic uint64_t useCount;  // packed (epoch << 32) | useCount
	_Atomic uint64_t catUse[16];// packed (epoch << 32) | catUse[i]
	_Atomic uint32_t yuvMatrix;
	_Atomic uint32_t bulkState; // 0 = empty, 1 = inline cached, 2 = XPC fallback
	uint32_t bulkMask;
	uint8_t bulkKind[IOSURF_BULK_COUNT];
	uint64_t bulkVal[IOSURF_BULK_COUNT];
	uint16_t bulkDataOff[IOSURF_BULK_COUNT];
	uint16_t bulkDataLen[IOSURF_BULK_COUNT];
	uint16_t bulkBlobUsed;
	uint8_t bulkBlob[IOSURF_BULK_BLOB_MAX];
	_Atomic uint32_t propsState; // 0 = absent, 1 = inline IOCFSerialize bytes, 2 = XPC fallback
	uint32_t propsLen;
	uint8_t propsBytes[IOSURF_PROPS_MAX];
	_Atomic uint32_t csState;    // 0 = absent (kIOReturnNotFound), 1 = inline CFData, 2 = XPC fallback
	uint32_t csLen;
	uint8_t csBytes[IOSURF_CS_MAX];
	SurfaceState st;
	PlaneState planes[IOSURF_MAXPLANES];
} IosurfShmSlot;

typedef struct {
	_Atomic uint32_t magic;
	uint32_t version;
	uint32_t slotCount;
	uint32_t reserved;
	IosurfShmSlot slots[IOSURF_SHM_SLOTS];
} IosurfShmTable;

static inline PlaneState iosurf_shm_plane_for(const SurfaceState* st, const PlaneState* planes, uint32_t i) {
	if (st->planeCount) return planes[i];
	PlaneState p;
	memset(&p, 0, sizeof p);
	p.width = st->width;
	p.height = st->height;
	p.offset = st->offset;
	p.bytesPerRow = st->bytesPerRow;
	p.size = st->allocSize - st->offset;
	p.bytesPerElement = (uint16_t)st->bytesPerElement;
	p.elementWidth = (uint8_t)st->elementWidth;
	p.elementHeight = (uint8_t)st->elementHeight;
	return p;
}

static inline bool iosurf_shm_dec_sat(_Atomic uint32_t* v) {
	uint32_t cur = atomic_load_explicit(v, memory_order_acquire);
	while (cur > 0) {
		if (atomic_compare_exchange_weak_explicit(v, &cur, cur - 1, memory_order_acq_rel, memory_order_acquire))
			return true;
	}
	return false;
}

static inline uint64_t iosurf_shm_pack(uint32_t epoch, uint32_t val) {
	return ((uint64_t)epoch << 32) | (uint64_t)val;
}

static inline uint32_t iosurf_shm_unpack_epoch(uint64_t packed) {
	return (uint32_t)(packed >> 32);
}

static inline uint32_t iosurf_shm_unpack_val(uint64_t packed) {
	return (uint32_t)packed;
}

enum {
	IOSURF_CAS_STALE = 0,     // slot epoch changed (unpublished/reused): word NOT mutated
	IOSURF_CAS_OK = 1,        // mutation applied cleanly at matching epoch
	IOSURF_CAS_UNDERFLOW = 2, // saturating dec saw count == 0 at matching epoch: word NOT mutated
};

static inline bool iosurf_shm_load_epoch(_Atomic uint64_t* v, uint32_t epoch, uint32_t* outVal) {
	uint64_t cur = atomic_load_explicit(v, memory_order_acquire);
	if (iosurf_shm_unpack_epoch(cur) != epoch) return false;
	if (outVal) *outVal = iosurf_shm_unpack_val(cur);
	return true;
}

static inline bool iosurf_shm_inc_epoch(_Atomic uint64_t* v, uint32_t epoch, uint32_t* outNew) {
	uint64_t cur = atomic_load_explicit(v, memory_order_acquire);
	for (;;) {
		if (iosurf_shm_unpack_epoch(cur) != epoch) return false;
		uint32_t nextVal = iosurf_shm_unpack_val(cur) + 1u;
		uint64_t next = iosurf_shm_pack(epoch, nextVal);
		if (atomic_compare_exchange_weak_explicit(v, &cur, next, memory_order_acq_rel, memory_order_acquire)) {
			if (outNew) *outNew = nextVal;
			return true;
		}
	}
}

static inline int iosurf_shm_dec_sat_epoch(_Atomic uint64_t* v, uint32_t epoch) {
	uint64_t cur = atomic_load_explicit(v, memory_order_acquire);
	for (;;) {
		if (iosurf_shm_unpack_epoch(cur) != epoch) return IOSURF_CAS_STALE;
		uint32_t val = iosurf_shm_unpack_val(cur);
		if (val == 0u) return IOSURF_CAS_UNDERFLOW;
		uint64_t next = iosurf_shm_pack(epoch, val - 1u);
		if (atomic_compare_exchange_weak_explicit(v, &cur, next, memory_order_acq_rel, memory_order_acquire))
			return IOSURF_CAS_OK;
	}
}

// Seqlock write-side fences: relaxed odd store + acq_rel fence prevents subsequent payload stores
// from hoisting ahead of the opening seq store on weakly-ordered architectures (ARM64).
static inline uint32_t iosurf_shm_seq_begin(IosurfShmSlot* slot) {
	uint32_t s0 = atomic_load_explicit(&slot->seq, memory_order_relaxed);
	atomic_store_explicit(&slot->seq, s0 + 1u, memory_order_relaxed);
	atomic_thread_fence(memory_order_acq_rel);
	return s0;
}

static inline void iosurf_shm_seq_end(IosurfShmSlot* slot, uint32_t s0) {
	atomic_store_explicit(&slot->seq, s0 + 2u, memory_order_release);
}

// Called only on iosurfaced's serial main queue. Returns NULL if shm is unavailable or
// if the hash slot is still occupied by an older live surface (in which case that surface
// transparently uses normal XPC).
static inline IosurfShmSlot* iosurf_shm_publish(
	IosurfShmTable* tbl,
	uint32_t sid,
	const SurfaceState* st,
	const PlaneState* planes,
	uint32_t yuvMatrix
) {
	if (!tbl || sid == 0) return NULL;
	IosurfShmSlot* slot = &tbl->slots[sid & IOSURF_SHM_MASK];
	if (atomic_load_explicit(&slot->alive, memory_order_relaxed) != 0) return NULL;
	uint32_t s0 = iosurf_shm_seq_begin(slot);
	uint32_t ep = atomic_load_explicit(&slot->epoch, memory_order_relaxed) + 1u;
	if ((ep & 1u) == 0u) ep += 1u;
	atomic_store_explicit(&slot->epoch, ep, memory_order_relaxed);
	slot->sid = sid;
	slot->st = *st;
	uint32_t np = st->planeCount <= IOSURF_MAXPLANES ? st->planeCount : IOSURF_MAXPLANES;
	if (np > 0 && planes) memcpy(slot->planes, planes, np * sizeof(PlaneState));
	atomic_store_explicit(&slot->seed, iosurf_shm_pack(ep, st->seed), memory_order_relaxed);
	atomic_store_explicit(&slot->useCount, iosurf_shm_pack(ep, 0u), memory_order_relaxed);
	for (uint32_t i = 0; i < 16; i++)
		atomic_store_explicit(&slot->catUse[i], iosurf_shm_pack(ep, 0u), memory_order_relaxed);
	atomic_store_explicit(&slot->yuvMatrix, yuvMatrix, memory_order_relaxed);
	atomic_store_explicit(&slot->bulkState, IOSURF_BULK_EMPTY, memory_order_relaxed);
	slot->bulkMask = 0;
	memset(slot->bulkKind, 0, sizeof slot->bulkKind);
	memset(slot->bulkVal, 0, sizeof slot->bulkVal);
	memset(slot->bulkDataOff, 0, sizeof slot->bulkDataOff);
	memset(slot->bulkDataLen, 0, sizeof slot->bulkDataLen);
	slot->bulkBlobUsed = 0;
	atomic_store_explicit(&slot->propsState, IOSURF_CACHE_FALLBACK, memory_order_relaxed);
	slot->propsLen = 0;
	atomic_store_explicit(&slot->csState, IOSURF_CACHE_ABSENT, memory_order_relaxed);
	slot->csLen = 0;
	atomic_store_explicit(&slot->alive, 1u, memory_order_release);
	iosurf_shm_seq_end(slot, s0);
	return slot;
}

static inline void iosurf_shm_set_bulk_scalar(
	IosurfShmSlot* slot,
	uint32_t idx,
	uint8_t kind,
	uint64_t val
) {
	if (!slot || idx >= IOSURF_BULK_COUNT) return;
	if (atomic_load_explicit(&slot->bulkState, memory_order_relaxed) == IOSURF_BULK_FALLBACK) return;
	uint32_t s0 = iosurf_shm_seq_begin(slot);
	slot->bulkKind[idx] = kind;
	slot->bulkVal[idx] = val;
	slot->bulkDataOff[idx] = 0;
	slot->bulkDataLen[idx] = 0;
	slot->bulkMask |= (1u << idx);
	atomic_store_explicit(&slot->bulkState, IOSURF_BULK_SCALAR, memory_order_release);
	iosurf_shm_seq_end(slot, s0);
}

static inline void iosurf_shm_set_bulk_data(
	IosurfShmSlot* slot,
	uint32_t idx,
	const void* data,
	size_t len
) {
	if (!slot || idx >= IOSURF_BULK_COUNT) return;
	if (atomic_load_explicit(&slot->bulkState, memory_order_relaxed) == IOSURF_BULK_FALLBACK) return;
	if (len > IOSURF_BULK_BLOB_MAX || (len > 0 && !data)) {
		uint32_t s0 = iosurf_shm_seq_begin(slot);
		atomic_store_explicit(&slot->bulkState, IOSURF_BULK_FALLBACK, memory_order_release);
		iosurf_shm_seq_end(slot, s0);
		return;
	}
	uint32_t s0 = iosurf_shm_seq_begin(slot);
	uint16_t off = 0;
	if ((slot->bulkMask & (1u << idx)) && slot->bulkKind[idx] == IOSURF_VAL_DATA && len <= slot->bulkDataLen[idx]) {
		off = slot->bulkDataOff[idx];
	} else if ((size_t)slot->bulkBlobUsed + len <= IOSURF_BULK_BLOB_MAX) {
		off = slot->bulkBlobUsed;
		slot->bulkBlobUsed = (uint16_t)(slot->bulkBlobUsed + len);
	} else {
		atomic_store_explicit(&slot->bulkState, IOSURF_BULK_FALLBACK, memory_order_release);
		iosurf_shm_seq_end(slot, s0);
		return;
	}
	if (len > 0) memcpy(slot->bulkBlob + off, data, len);
	slot->bulkKind[idx] = IOSURF_VAL_DATA;
	slot->bulkDataOff[idx] = off;
	slot->bulkDataLen[idx] = (uint16_t)len;
	slot->bulkMask |= (1u << idx);
	atomic_store_explicit(&slot->bulkState, IOSURF_BULK_SCALAR, memory_order_release);
	iosurf_shm_seq_end(slot, s0);
}

static inline void iosurf_shm_set_props(IosurfShmSlot* slot, const void* data, size_t len) {
	if (!slot) return;
	uint32_t s0 = iosurf_shm_seq_begin(slot);
	if (data && len > 0 && len <= IOSURF_PROPS_MAX) {
		memcpy(slot->propsBytes, data, len);
		slot->propsLen = (uint32_t)len;
		atomic_store_explicit(&slot->propsState, IOSURF_CACHE_INLINE, memory_order_release);
	} else {
		slot->propsLen = 0;
		atomic_store_explicit(&slot->propsState, IOSURF_CACHE_FALLBACK, memory_order_release);
	}
	iosurf_shm_seq_end(slot, s0);
}

static inline void iosurf_shm_set_colorspace(IosurfShmSlot* slot, bool present, const void* data, size_t len) {
	if (!slot) return;
	uint32_t s0 = iosurf_shm_seq_begin(slot);
	if (!present) {
		slot->csLen = 0;
		atomic_store_explicit(&slot->csState, IOSURF_CACHE_ABSENT, memory_order_release);
	} else if (len <= IOSURF_CS_MAX && (len == 0 || data != NULL)) {
		if (len > 0) memcpy(slot->csBytes, data, len);
		slot->csLen = (uint32_t)len;
		atomic_store_explicit(&slot->csState, IOSURF_CACHE_INLINE, memory_order_release);
	} else {
		slot->csLen = 0;
		atomic_store_explicit(&slot->csState, IOSURF_CACHE_FALLBACK, memory_order_release);
	}
	iosurf_shm_seq_end(slot, s0);
}

static inline void iosurf_shm_mark_bulk_fallback(IosurfShmSlot* slot) {
	if (!slot) return;
	uint32_t s0 = iosurf_shm_seq_begin(slot);
	atomic_store_explicit(&slot->bulkState, IOSURF_BULK_FALLBACK, memory_order_release);
	iosurf_shm_seq_end(slot, s0);
}

static inline void iosurf_shm_unpublish(IosurfShmSlot* slot) {
	if (!slot) return;
	uint32_t s0 = iosurf_shm_seq_begin(slot);
	atomic_store_explicit(&slot->alive, 0u, memory_order_release);
	uint32_t deadEp = atomic_load_explicit(&slot->epoch, memory_order_relaxed) + 1u;
	if ((deadEp & 1u) != 0u) deadEp += 1u;
	atomic_store_explicit(&slot->epoch, deadEp, memory_order_release);
	uint64_t deadWord = iosurf_shm_pack(deadEp, 0u);
	atomic_store_explicit(&slot->seed, deadWord, memory_order_release);
	atomic_store_explicit(&slot->useCount, deadWord, memory_order_release);
	for (uint32_t i = 0; i < 16; i++)
		atomic_store_explicit(&slot->catUse[i], deadWord, memory_order_release);
	slot->sid = 0;
	atomic_store_explicit(&slot->bulkState, IOSURF_BULK_EMPTY, memory_order_relaxed);
	slot->bulkMask = 0;
	slot->bulkBlobUsed = 0;
	atomic_store_explicit(&slot->propsState, IOSURF_CACHE_FALLBACK, memory_order_relaxed);
	slot->propsLen = 0;
	atomic_store_explicit(&slot->csState, IOSURF_CACHE_ABSENT, memory_order_relaxed);
	slot->csLen = 0;
	iosurf_shm_seq_end(slot, s0);
}

static inline bool iosurf_shm_is_alive(const IosurfShmTable* tbl, uint32_t sid) {
	if (!tbl || sid == 0) return false;
	const IosurfShmSlot* slot = &tbl->slots[sid & IOSURF_SHM_MASK];
	for (int attempt = 0; attempt < 4; attempt++) {
		uint32_t s1 = atomic_load_explicit(&slot->seq, memory_order_acquire);
		if (s1 & 1u) continue;
		bool ok = atomic_load_explicit(&slot->alive, memory_order_acquire) != 0 && slot->sid == sid;
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&slot->seq, memory_order_acquire) == s1)
			return ok;
	}
	return true; // conservative under rare write contention
}

static inline IosurfShmSlot* iosurf_shm_read_bulk(
	IosurfShmTable* tbl,
	uint32_t sid,
	SurfaceState* outSt,
	IosurfBulkSnapshot* outBulk,
	uint32_t* outSeq
) {
	if (!tbl || sid == 0 || !outBulk) return NULL;
	IosurfShmSlot* slot = &tbl->slots[sid & IOSURF_SHM_MASK];
	for (int attempt = 0; attempt < 4; attempt++) {
		uint32_t s1 = atomic_load_explicit(&slot->seq, memory_order_acquire);
		if (s1 & 1u) continue;
		if (atomic_load_explicit(&slot->alive, memory_order_acquire) == 0) return NULL;
		if (slot->sid != sid) return NULL;
		uint32_t bstate = atomic_load_explicit(&slot->bulkState, memory_order_acquire);
		if (bstate == IOSURF_BULK_FALLBACK) return NULL;
		SurfaceState st = slot->st;
		st.seed = iosurf_shm_unpack_val(atomic_load_explicit(&slot->seed, memory_order_acquire));
		IosurfBulkSnapshot b;
		b.state = bstate;
		b.mask = slot->bulkMask;
		b.blobUsed = 0;
		if (bstate == IOSURF_BULK_SCALAR && b.mask) {
			memcpy(b.kind, slot->bulkKind, sizeof b.kind);
			memcpy(b.val, slot->bulkVal, sizeof b.val);
			memcpy(b.dataOff, slot->bulkDataOff, sizeof b.dataOff);
			memcpy(b.dataLen, slot->bulkDataLen, sizeof b.dataLen);
			uint16_t used = slot->bulkBlobUsed;
			if (used > IOSURF_BULK_BLOB_MAX) continue;
			b.blobUsed = used;
			if (used > 0) memcpy(b.blob, slot->bulkBlob, used);
		}
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&slot->seq, memory_order_acquire) == s1) {
			if (outSt) *outSt = st;
			*outBulk = b;
			if (outSeq) *outSeq = s1;
			return slot;
		}
	}
	return NULL;
}

static inline IosurfShmSlot* iosurf_shm_read_props(
	IosurfShmTable* tbl,
	uint32_t sid,
	SurfaceState* outSt,
	uint8_t* outBuf,
	size_t outCap,
	uint32_t* outLen,
	uint32_t* outSeq
) {
	if (!tbl || sid == 0 || !outBuf || !outLen) return NULL;
	IosurfShmSlot* slot = &tbl->slots[sid & IOSURF_SHM_MASK];
	for (int attempt = 0; attempt < 4; attempt++) {
		uint32_t s1 = atomic_load_explicit(&slot->seq, memory_order_acquire);
		if (s1 & 1u) continue;
		if (atomic_load_explicit(&slot->alive, memory_order_acquire) == 0) return NULL;
		if (slot->sid != sid) return NULL;
		if (atomic_load_explicit(&slot->propsState, memory_order_acquire) != IOSURF_CACHE_INLINE) return NULL;
		uint32_t len = slot->propsLen;
		if (len == 0 || len > IOSURF_PROPS_MAX || len > outCap) return NULL;
		SurfaceState st = slot->st;
		st.seed = iosurf_shm_unpack_val(atomic_load_explicit(&slot->seed, memory_order_acquire));
		memcpy(outBuf, slot->propsBytes, len);
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&slot->seq, memory_order_acquire) == s1) {
			if (outSt) *outSt = st;
			*outLen = len;
			if (outSeq) *outSeq = s1;
			return slot;
		}
	}
	return NULL;
}

static inline IosurfShmSlot* iosurf_shm_read_colorspace(
	IosurfShmTable* tbl,
	uint32_t sid,
	SurfaceState* outSt,
	uint32_t* outState,
	uint8_t* outBuf,
	size_t outCap,
	uint32_t* outLen,
	uint32_t* outSeq
) {
	if (!tbl || sid == 0 || !outState || !outLen) return NULL;
	IosurfShmSlot* slot = &tbl->slots[sid & IOSURF_SHM_MASK];
	for (int attempt = 0; attempt < 4; attempt++) {
		uint32_t s1 = atomic_load_explicit(&slot->seq, memory_order_acquire);
		if (s1 & 1u) continue;
		if (atomic_load_explicit(&slot->alive, memory_order_acquire) == 0) return NULL;
		if (slot->sid != sid) return NULL;
		uint32_t cst = atomic_load_explicit(&slot->csState, memory_order_acquire);
		if (cst == IOSURF_CACHE_FALLBACK) return NULL;
		uint32_t len = (cst == IOSURF_CACHE_INLINE) ? slot->csLen : 0u;
		if (len > IOSURF_CS_MAX) continue;
		SurfaceState st = slot->st;
		st.seed = iosurf_shm_unpack_val(atomic_load_explicit(&slot->seed, memory_order_acquire));
		if (cst == IOSURF_CACHE_INLINE && len > 0 && outBuf && len <= outCap) {
			memcpy(outBuf, slot->csBytes, len);
		}
		atomic_thread_fence(memory_order_acquire);
		if (atomic_load_explicit(&slot->seq, memory_order_acquire) == s1) {
			if (outSt) *outSt = st;
			*outState = cst;
			*outLen = len;
			if (outSeq) *outSeq = s1;
			return slot;
		}
	}
	return NULL;
}

// Seqlocked snapshot read for client fast-path. If planeIndex >= 0, also validates and
// fills *outPlane. Returns the live slot pointer, its observed even seq, and its live
// odd publication epoch on success, or NULL on miss/invalid plane/contention (caller falls
// back to XPC).
static inline IosurfShmSlot* iosurf_shm_read_snapshot_epoch(
	IosurfShmTable* tbl,
	uint32_t sid,
	SurfaceState* outSt,
	int planeIndex,
	PlaneState* outPlane,
	uint32_t* outSeq,
	uint32_t* outEpoch
) {
	if (!tbl || sid == 0) return NULL;
	IosurfShmSlot* slot = &tbl->slots[sid & IOSURF_SHM_MASK];
	for (int attempt = 0; attempt < 4; attempt++) {
		uint32_t s1 = atomic_load_explicit(&slot->seq, memory_order_acquire);
		if (s1 & 1u) continue;
		if (atomic_load_explicit(&slot->alive, memory_order_acquire) == 0) return NULL;
		if (slot->sid != sid) return NULL;
		uint32_t ep = atomic_load_explicit(&slot->epoch, memory_order_acquire);
		if ((ep & 1u) == 0u) return NULL;
		uint64_t seedWord = atomic_load_explicit(&slot->seed, memory_order_acquire);
		if (iosurf_shm_unpack_epoch(seedWord) != ep) continue;
		SurfaceState st = slot->st;
		st.seed = iosurf_shm_unpack_val(seedWord);
		PlaneState pl;
		bool planeOk = true;
		if (planeIndex >= 0) {
			uint32_t pi = (uint32_t)planeIndex;
			if (pi >= IOSURF_MAXPLANES || (st.planeCount ? pi >= st.planeCount : pi != 0)) {
				planeOk = false;
			} else {
				pl = iosurf_shm_plane_for(&st, slot->planes, pi);
			}
		}
		atomic_thread_fence(memory_order_acquire);
		uint32_t s2 = atomic_load_explicit(&slot->seq, memory_order_acquire);
		if (s1 == s2) {
			if (!planeOk) return NULL;
			if (outSt) *outSt = st;
			if (planeIndex >= 0 && outPlane) *outPlane = pl;
			if (outSeq) *outSeq = s1;
			if (outEpoch) *outEpoch = ep;
			return slot;
		}
	}
	return NULL;
}

static inline IosurfShmSlot* iosurf_shm_read_snapshot(
	IosurfShmTable* tbl,
	uint32_t sid,
	SurfaceState* outSt,
	int planeIndex,
	PlaneState* outPlane,
	uint32_t* outSeq
) {
	return iosurf_shm_read_snapshot_epoch(tbl, sid, outSt, planeIndex, outPlane, outSeq, NULL);
}
