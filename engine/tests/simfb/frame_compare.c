#include "../../host/simfb/frame_compare.h"
#include <assert.h>

static void test_slot_updates(void) {
	enum { SIZE = 41 * 4096 + 17 };
	static char surface[SIZE], slots[3][SIZE + 2];
	for (size_t frame = 0; frame < 45; frame++) {
		char* slot = slots[frame % 3] + 1;
		size_t size = frame % 7 == 0 ? SIZE / 2 : SIZE;
		memset(surface + (frame * 239) % (size - 19), (int)frame, 19);
		surface[size - 1] ^= 1;
		if (frame % 9 == 2) memset(surface, (int)frame, size);  // dense fallback
		if (frame % 11 == 4) memset(slot, 0, size);             // discarded pages
		slot[-1] = slot[size] = 123;
		update_frame_slot(slot, surface, size);
		assert(!memcmp(slot, surface, size));
		assert(slot[-1] == 123 && slot[size] == 123);
		update_frame_slot(slot, surface, size);                 // identical slot
		assert(!memcmp(slot, surface, size));
	}
}

static void test_adaptive_slot_copy(void) {
	enum { SIZE = 256 * 4096 + 13 };
	static char src[SIZE], dst_buf[SIZE + 2];
	char* dst = dst_buf + 1;
	dst[-1] = dst[SIZE] = 77;
	memset(src, 0x11, SIZE);
	memset(dst, 0x11, SIZE);

	// Single dirty page: exact 4096-byte sparse copy.
	src[17 * 4096 + 5] = 0x22;
	assert(update_frame_slot_counted(dst, src, SIZE) == 4096);
	assert(!memcmp(dst, src, SIZE));
	assert(dst[-1] == 77 && dst[SIZE] == 77);

	// Full-frame dirty: exponential chunk growth copies every byte including unaligned tail.
	memset(src, 0x33, SIZE);
	assert(update_frame_slot_counted(dst, src, SIZE) == SIZE);
	assert(!memcmp(dst, src, SIZE));
	assert(dst[-1] == 77 && dst[SIZE] == 77);

	// Top half dirty + bottom half static except final tail byte: streak resets and tail is copied.
	memset(src, 0x44, 128 * 4096);
	src[SIZE - 1] = 0x55;
	size_t copied = update_frame_slot_counted(dst, src, SIZE);
	assert(copied >= 128 * 4096 + 13 && copied < SIZE);
	assert(!memcmp(dst, src, SIZE));
	assert(dst[-1] == 77 && dst[SIZE] == 77);
}

int main(void) {
	test_slot_updates();
	test_adaptive_slot_copy();
	// Padded rows and a partial final block. The last byte is outside all sampled rows.
	enum { STRIDE = 1088, HEIGHT = 129 };
	static char a[STRIDE * HEIGHT], b[sizeof(a)];
	struct frame_probe probe = {0};
	assert(same_frame(&probe, a, b, STRIDE, HEIGHT));
	const size_t edits[] = { sizeof(a) - 1, sizeof(a) - 2, STRIDE, 0, 65536, 65535 };
	for (size_t i = 0; i < sizeof(edits) / sizeof(*edits); i++) {
		size_t at = edits[i];
		b[at] = 1;
		assert(!same_frame(&probe, a, b, STRIDE, HEIGHT));
		assert(probe.offset <= at && at - probe.offset < probe.length);
		assert(!same_frame(&probe, a, b, STRIDE, HEIGHT));
		b[at] = 0;
		assert(same_frame(&probe, a, b, STRIDE, HEIGHT));
	}
	// Resizing can leave a hint extending past the end, or wholly outside it.
	for (size_t length = 1; length <= 16; length++) {
		probe = (struct frame_probe){ length - 1, 64 };
		assert(same_frame(&probe, a, b, length, 1));
		probe = (struct frame_probe){ sizeof(a), 1 };
		b[length - 1] = 1;
		assert(!same_frame(&probe, a, b, length, 1));
		b[length - 1] = 0;
	}
	return 0;
}
