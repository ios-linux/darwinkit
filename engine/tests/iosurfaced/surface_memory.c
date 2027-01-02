// Exercise the production reply helper with a counted XPC export.
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <string.h>

struct object {
	struct object* value;
};
typedef struct object* xpc_object_t;
typedef struct {
	void* mem;
	size_t mapsize;
	xpc_object_t memory;
} Surf;

static char pages[8192];
static struct object exported;
static unsigned creates;
static bool fail;

static xpc_object_t xpc_shmem_create(void* addr, size_t len) {
	assert(addr == pages && len == sizeof(pages));
	creates++;
	return fail ? NULL : &exported;
}

static void xpc_dictionary_set_value(xpc_object_t reply, const char* key, xpc_object_t value) {
	assert(strcmp(key, "MemoryObject") == 0);
	reply->value = value;
}

#include <stdlib.h>
#include "../../host/iosurfaced/iosurfaced_shm.h"
#include "../../host/iosurfaced/surface_memory.h"

static void test_iosurf_shm_control_plane(void) {
	IosurfShmTable* tbl = calloc(1, sizeof(IosurfShmTable));
	assert(tbl != NULL);
	tbl->version = IOSURF_SHM_VERSION;
	tbl->slotCount = IOSURF_SHM_SLOTS;
	atomic_store_explicit(&tbl->magic, IOSURF_SHM_MAGIC, memory_order_release);

	SurfaceState st = {0};
	st.id = 42;
	st.width = 804;
	st.height = 1748;
	st.bytesPerRow = 3328;
	st.allocSize = 3328 * 1748;
	st.bytesPerElement = 4;
	st.elementWidth = 1;
	st.elementHeight = 1;
	st.seed = 7;

	IosurfShmSlot* slot = iosurf_shm_publish(tbl, 42, &st, NULL, 3);
	assert(slot != NULL);

	SurfaceState snap = {0};
	PlaneState pl = {0};
	uint32_t seq = 0, ep = 0;
	assert(iosurf_shm_read_snapshot_epoch(tbl, 42, &snap, 0, &pl, &seq, &ep) == slot);
	assert((ep & 1u) == 1u);
	assert(snap.id == 42 && snap.seed == 7 && pl.width == 804 && pl.bytesPerRow == 3328);
	// Out-of-bounds plane index on non-planar surface returns NULL (falls back to XPC).
	assert(iosurf_shm_read_snapshot(tbl, 42, &snap, 1, &pl, &seq) == NULL);

	// Epoch-tagged atomic seed, useCount, and category useCount coherence + underflow saturation.
	uint32_t newSeed = 0, val = 0;
	assert(iosurf_shm_inc_epoch(&slot->seed, ep, &newSeed) && newSeed == 8);
	assert(iosurf_shm_read_snapshot(tbl, 42, &snap, -1, NULL, &seq) == slot);
	assert(snap.seed == 8);
	assert(iosurf_shm_dec_sat_epoch(&slot->useCount, ep) == IOSURF_CAS_UNDERFLOW);
	assert(iosurf_shm_inc_epoch(&slot->catUse[2], ep, &val) && val == 1);
	assert(iosurf_shm_inc_epoch(&slot->useCount, ep, &val) && val == 1);
	assert(iosurf_shm_dec_sat_epoch(&slot->catUse[2], ep) == IOSURF_CAS_OK);
	assert(iosurf_shm_dec_sat_epoch(&slot->useCount, ep) == IOSURF_CAS_OK);
	assert(iosurf_shm_load_epoch(&slot->useCount, ep, &val) && val == 0);
	assert(iosurf_shm_dec_sat_epoch(&slot->catUse[2], ep) == IOSURF_CAS_UNDERFLOW);

	// Metadata writes bump slot->seq without bumping slot->epoch so concurrent SHM mutations
	// still succeed once without falling back to XPC (prevents double inc/dec).
	uint32_t seqBeforeMeta = seq;
	const uint8_t metaProps[6] = {0xd3, 0x01, 0x02, 0x03, 0x04, 0x05};
	iosurf_shm_set_props(slot, metaProps, sizeof metaProps);
	assert(atomic_load_explicit(&slot->seq, memory_order_acquire) == seqBeforeMeta + 2u);
	assert(atomic_load_explicit(&slot->epoch, memory_order_acquire) == ep);
	assert(iosurf_shm_inc_epoch(&slot->useCount, ep, &val) && val == 1);
	assert(iosurf_shm_dec_sat_epoch(&slot->useCount, ep) == IOSURF_CAS_OK);

	// Odd seqlock sequence (writer in progress) must be rejected by readers.
	uint32_t oddSeq = iosurf_shm_seq_begin(slot);
	assert(iosurf_shm_read_snapshot_epoch(tbl, 42, &snap, -1, NULL, NULL, NULL) == NULL);
	assert(iosurf_shm_read_props(tbl, 42, &snap, (uint8_t[16]){0}, 16, &val, NULL) == NULL);
	iosurf_shm_seq_end(slot, oddSeq);
	assert(iosurf_shm_read_snapshot_epoch(tbl, 42, &snap, -1, NULL, &seq, NULL) == slot);

	// Hash collision (sid + 4096) must leave older active surface untouched and return NULL.
	assert(iosurf_shm_is_alive(tbl, 42));
	assert(!iosurf_shm_is_alive(tbl, 9999));

	// Bulk attachments SHM cache: empty -> scalar + inline data blob -> fallback.
	IosurfBulkSnapshot bulk = {0};
	assert(iosurf_shm_read_bulk(tbl, 42, &snap, &bulk, &seq) == slot);
	assert(bulk.state == IOSURF_BULK_EMPTY && bulk.mask == 0);
	iosurf_shm_set_bulk_scalar(slot, 8, IOSURF_VAL_UINT64, 3);
	double gamma = 2.2;
	uint64_t gbits = 0;
	memcpy(&gbits, &gamma, sizeof gbits);
	iosurf_shm_set_bulk_scalar(slot, 3, IOSURF_VAL_DOUBLE, gbits);
	const uint8_t cleanAp[8] = {1, 2, 3, 4, 5, 6, 7, 8};
	iosurf_shm_set_bulk_data(slot, 0, cleanAp, sizeof cleanAp);
	assert(iosurf_shm_read_bulk(tbl, 42, &snap, &bulk, &seq) == slot);
	assert(bulk.state == IOSURF_BULK_SCALAR);
	assert((bulk.mask & (1u << 8)) && bulk.kind[8] == IOSURF_VAL_UINT64 && bulk.val[8] == 3);
	assert((bulk.mask & (1u << 3)) && bulk.kind[3] == IOSURF_VAL_DOUBLE && bulk.val[3] == gbits);
	assert((bulk.mask & (1u << 0)) && bulk.kind[0] == IOSURF_VAL_DATA && bulk.dataLen[0] == sizeof cleanAp);
	assert(memcmp(bulk.blob + bulk.dataOff[0], cleanAp, sizeof cleanAp) == 0);
	// Overwrite same key in place without growing blobUsed.
	uint16_t prevUsed = bulk.blobUsed;
	const uint8_t cleanAp2[4] = {9, 10, 11, 12};
	iosurf_shm_set_bulk_data(slot, 0, cleanAp2, sizeof cleanAp2);
	assert(iosurf_shm_read_bulk(tbl, 42, &snap, &bulk, &seq) == slot);
	assert(bulk.blobUsed == prevUsed && bulk.dataLen[0] == sizeof cleanAp2);
	assert(memcmp(bulk.blob + bulk.dataOff[0], cleanAp2, sizeof cleanAp2) == 0);
	iosurf_shm_mark_bulk_fallback(slot);
	assert(iosurf_shm_read_bulk(tbl, 42, &snap, &bulk, &seq) == NULL);

	// PropertiesDictionary (method 10) and IOSurfaceColorSpace (method 18) SHM cache.
	uint8_t pbuf[64] = {0};
	uint32_t plen = 0, csState = 99, csLen = 99;
	iosurf_shm_set_props(slot, NULL, 0);
	assert(iosurf_shm_read_props(tbl, 42, &snap, pbuf, sizeof pbuf, &plen, &seq) == NULL);
	const uint8_t sampleProps[10] = {0xd3, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08};
	iosurf_shm_set_props(slot, sampleProps, sizeof sampleProps);
	assert(iosurf_shm_read_props(tbl, 42, &snap, pbuf, sizeof pbuf, &plen, &seq) == slot);
	assert(plen == sizeof sampleProps && memcmp(pbuf, sampleProps, sizeof sampleProps) == 0);
	iosurf_shm_set_props(slot, NULL, 0);
	assert(iosurf_shm_read_props(tbl, 42, &snap, pbuf, sizeof pbuf, &plen, &seq) == NULL);

	assert(iosurf_shm_read_colorspace(tbl, 42, &snap, &csState, pbuf, sizeof pbuf, &csLen, &seq) == slot);
	assert(csState == IOSURF_CACHE_ABSENT && csLen == 0);
	const uint8_t sampleIcc[12] = {'s', 'R', 'G', 'B', 0, 1, 2, 3, 4, 5, 6, 7};
	iosurf_shm_set_colorspace(slot, true, sampleIcc, sizeof sampleIcc);
	assert(iosurf_shm_read_colorspace(tbl, 42, &snap, &csState, pbuf, sizeof pbuf, &csLen, &seq) == slot);
	assert(csState == IOSURF_CACHE_INLINE && csLen == sizeof sampleIcc && memcmp(pbuf, sampleIcc, sizeof sampleIcc) == 0);
	iosurf_shm_set_colorspace(slot, true, sampleIcc, IOSURF_CS_MAX + 1u);
	assert(iosurf_shm_read_colorspace(tbl, 42, &snap, &csState, pbuf, sizeof pbuf, &csLen, &seq) == NULL);

	SurfaceState st2 = st;
	st2.id = 42 + IOSURF_SHM_SLOTS;
	st2.seed = 100;
	assert(iosurf_shm_publish(tbl, st2.id, &st2, NULL, 0) == NULL);
	assert(iosurf_shm_read_snapshot(tbl, 42, &snap, -1, NULL, &seq) == slot);
	assert(iosurf_shm_read_snapshot(tbl, st2.id, &snap, -1, NULL, &seq) == NULL);

	// Unpublish invalidates epoch-tagged words so stale client CAS fails without mutating.
	iosurf_shm_unpublish(slot);
	assert(!iosurf_shm_is_alive(tbl, 42));
	assert(iosurf_shm_read_snapshot(tbl, 42, &snap, -1, NULL, &seq) == NULL);
	assert(!iosurf_shm_inc_epoch(&slot->seed, ep, &newSeed));
	assert(!iosurf_shm_inc_epoch(&slot->useCount, ep, &val));
	assert(iosurf_shm_dec_sat_epoch(&slot->useCount, ep) == IOSURF_CAS_STALE);
	assert(!iosurf_shm_load_epoch(&slot->useCount, ep, &val));

	// Slot reuse by colliding ID gets a new odd epoch; stale-epoch CAS from old surface MUST NOT
	// corrupt the newly published surface's seed, useCount, or catUse.
	IosurfShmSlot* slot2 = iosurf_shm_publish(tbl, st2.id, &st2, NULL, 1);
	assert(slot2 == slot);
	uint32_t ep2 = 0;
	assert(iosurf_shm_read_snapshot_epoch(tbl, st2.id, &snap, -1, NULL, &seq, &ep2) == slot2);
	assert(ep2 != ep && (ep2 & 1u) == 1u && snap.seed == 100);
	assert(!iosurf_shm_inc_epoch(&slot2->seed, ep, &newSeed));
	assert(!iosurf_shm_inc_epoch(&slot2->useCount, ep, &val));
	assert(!iosurf_shm_inc_epoch(&slot2->catUse[2], ep, &val));
	assert(iosurf_shm_dec_sat_epoch(&slot2->useCount, ep) == IOSURF_CAS_STALE);
	assert(iosurf_shm_load_epoch(&slot2->seed, ep2, &val) && val == 100);
	assert(iosurf_shm_load_epoch(&slot2->useCount, ep2, &val) && val == 0);
	assert(iosurf_shm_load_epoch(&slot2->catUse[2], ep2, &val) && val == 0);
	free(tbl);
}

int main(void) {
	Surf s = { pages, sizeof(pages), NULL };
	struct object reply = {0};
	fail = true;
	assert(!putSurfaceMemory(&reply, &s));
	assert(!reply.value && !s.memory && creates == 1);

	fail = false;
	for (unsigned i = 0; i < 100; i++) {
		reply.value = NULL;
		assert(putSurfaceMemory(&reply, &s));
		assert(reply.value == &exported && s.memory == &exported);
	}
	assert(creates == 2);

	struct object brokered = {0};
	Surf gpu = { NULL, 0, &brokered };
	assert(putSurfaceMemory(&reply, &gpu));
	assert(reply.value == &brokered && creates == 2);

	test_iosurf_shm_control_plane();
	return 0;
}
