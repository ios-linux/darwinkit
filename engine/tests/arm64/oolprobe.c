// Services 1: out-of-line memory in Mach messages, as XNU defines it; the same binary runs in a phone (`x86sim spawn
// PHONE tests/arm64/oolprobe.sim`) and in Apple's simulator (`xcrun simctl spawn`), which is the oracle.
//   dealloc-sent       a sent buffer with `deallocate` is gone from the sender once mach_msg returns, and arrives intact
//   dealloc-unsent     a send that fails before the copyin (a dead destination) leaves the buffer mapped
//   dealloc-timedout   a send that times out on a full queue after its copyin hands the message back (pseudo-receive):
//                      the data comes back in the sender's buffer, at an address of a new region
//   dealloc-rcv-error  a combined send and receive whose receive times out has sent the message: the buffer is gone
//   free-neighbors     received buffers freed one by one with their own sizes leave the other buffers of the message
//                      intact (the translator frees guest 16K pages; Darling maps out-of-line data in 4K pages)
// Darling frees the sender's buffers in libsystem_kernel after the copyin (DSERVER_MACH_SEND_CLIENT_FREES_OOL), and
// the translator trims a guest free of received data to that data's own mapping; these are the cases that has to keep.
// Prints one "ok"/"FAIL" line per case and "oolprobe: N failed"; exit 1 when one failed.
#include <mach/mach.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
	mach_msg_header_t h;
	mach_msg_body_t b;
	mach_msg_ool_descriptor_t d[3];
} omsg_t;
typedef struct {
	omsg_t m;
	mach_msg_max_trailer_t t;
} orcv_t;

static int failed;
static void check(const char* name, int ok, const char* detail) {
	printf("%s %s%s%s\n", ok ? "ok  " : "FAIL", name, detail && *detail ? ": " : "", detail ? detail : "");
	if (!ok) failed++;
}

// is any of [a, a + n) mapped?
static int mapped(vm_address_t a, vm_size_t n) {
	vm_address_t r = a;
	vm_size_t sz = 0;
	vm_region_basic_info_data_64_t info;
	mach_msg_type_number_t cnt = VM_REGION_BASIC_INFO_COUNT_64;
	mach_port_t obj = MACH_PORT_NULL;
	if (vm_region_64(mach_task_self(), &r, &sz, VM_REGION_BASIC_INFO_64, (vm_region_info_t)&info, &cnt, &obj) != KERN_SUCCESS)
		return 0;
	return r < a + n;
}

static void* buffer(size_t n, char fill) {
	vm_address_t a = 0;
	if (vm_allocate(mach_task_self(), &a, n, VM_FLAGS_ANYWHERE) != KERN_SUCCESS) return NULL;
	memset((void*)a, fill, n);
	return (void*)a;
}

static mach_port_t port(void) {
	mach_port_t p = MACH_PORT_NULL;
	mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &p);
	mach_port_insert_right(mach_task_self(), p, p, MACH_MSG_TYPE_MAKE_SEND);
	return p;
}

static void ool_msg(omsg_t* m, mach_port_t dst, int count, void** bufs, size_t* sizes) {
	memset(m, 0, sizeof *m);
	m->h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX;
	m->h.msgh_size = sizeof(mach_msg_header_t) + sizeof(mach_msg_body_t) + count * sizeof(mach_msg_ool_descriptor_t);
	m->h.msgh_remote_port = dst;
	m->h.msgh_id = 0x4f4f4c;
	m->b.msgh_descriptor_count = count;
	for (int i = 0; i < count; i++) {
		m->d[i].address = bufs[i];
		m->d[i].size = (mach_msg_size_t)sizes[i];
		m->d[i].deallocate = TRUE;
		m->d[i].copy = MACH_MSG_VIRTUAL_COPY;
		m->d[i].type = MACH_MSG_OOL_DESCRIPTOR;
	}
}

static int all(const void* p, size_t n, char c) {
	const char* s = p;
	for (size_t i = 0; i < n; i++)
		if (s[i] != c) return 0;
	return 1;
}

int main(void) {
	const size_t pg = vm_page_size, n = 2 * pg - 100; // a partial last page: the whole page goes
	char detail[160];

	// dealloc-sent
	{
		mach_port_t p = port();
		void* b = buffer(n, 'a');
		size_t sz = n;
		omsg_t m;
		ool_msg(&m, p, 1, &b, &sz);
		kern_return_t kr = mach_msg(&m.h, MACH_SEND_MSG, m.h.msgh_size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
		int gone = !mapped((vm_address_t)b, 2 * pg);
		orcv_t r;
		kern_return_t rk = mach_msg(&r.m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof r, p, 1000, MACH_PORT_NULL);
		int intact = rk == KERN_SUCCESS && r.m.d[0].size == n && all(r.m.d[0].address, n, 'a');
		snprintf(detail, sizeof detail, "send %#x, source %s, receive %#x %s", kr, gone ? "gone" : "still mapped", rk, intact ? "intact" : "wrong");
		check("dealloc-sent", kr == KERN_SUCCESS && gone && intact, detail);
		if (rk == KERN_SUCCESS) vm_deallocate(mach_task_self(), (vm_address_t)r.m.d[0].address, r.m.d[0].size);
		mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1);
		mach_port_deallocate(mach_task_self(), p);
	}

	// dealloc-unsent: the destination's receive right is gone, the send right is a dead name
	{
		mach_port_t p = port();
		mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1);
		void* b = buffer(n, 'b');
		size_t sz = n;
		omsg_t m;
		ool_msg(&m, p, 1, &b, &sz);
		kern_return_t kr = mach_msg(&m.h, MACH_SEND_MSG, m.h.msgh_size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
		int kept = mapped((vm_address_t)b, n) && all(b, n, 'b');
		snprintf(detail, sizeof detail, "send %#x, source %s", kr, kept ? "kept" : "gone");
		check("dealloc-unsent", kr == MACH_SEND_INVALID_DEST && kept, detail);
		if (kept) vm_deallocate(mach_task_self(), (vm_address_t)b, n);
		mach_port_deallocate(mach_task_self(), p);
	}

	// dealloc-timedout: a queue limit of 1, already full
	{
		mach_port_t p = port();
		mach_port_limits_t lim = { .mpl_qlimit = 1 };
		mach_port_set_attributes(mach_task_self(), p, MACH_PORT_LIMITS_INFO, (mach_port_info_t)&lim, MACH_PORT_LIMITS_INFO_COUNT);
		mach_msg_header_t f = { .msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0), .msgh_size = sizeof f,
			.msgh_remote_port = p, .msgh_id = 1 };
		kern_return_t fk = mach_msg(&f, MACH_SEND_MSG | MACH_SEND_TIMEOUT, sizeof f, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
		void* b = buffer(n, 'c');
		size_t sz = n;
		omsg_t m;
		ool_msg(&m, p, 1, &b, &sz);
		kern_return_t kr = mach_msg(&m.h, MACH_SEND_MSG | MACH_SEND_TIMEOUT, m.h.msgh_size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
		void* back = m.d[0].address;
		int returned = kr == MACH_SEND_TIMED_OUT && back != NULL && m.d[0].size == n && all(back, n, 'c');
		snprintf(detail, sizeof detail, "fill %#x, send %#x, data %s", fk, kr, returned ? "handed back" : "not handed back");
		check("dealloc-timedout", fk == KERN_SUCCESS && returned, detail);
		if (returned) vm_deallocate(mach_task_self(), (vm_address_t)back, n);
		mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1);
		mach_port_deallocate(mach_task_self(), p);
	}

	// dealloc-rcv-error: send to one port, receive (nothing) on another
	{
		mach_port_t p = port(), q = port();
		void* b = buffer(n, 'd');
		size_t sz = n;
		orcv_t u;
		ool_msg(&u.m, p, 1, &b, &sz);
		kern_return_t kr = mach_msg(&u.m.h, MACH_SEND_MSG | MACH_RCV_MSG | MACH_RCV_TIMEOUT, u.m.h.msgh_size, sizeof u, q, 10, MACH_PORT_NULL);
		int gone = !mapped((vm_address_t)b, 2 * pg);
		orcv_t r;
		kern_return_t rk = mach_msg(&r.m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof r, p, 1000, MACH_PORT_NULL);
		int intact = rk == KERN_SUCCESS && all(r.m.d[0].address, n, 'd');
		snprintf(detail, sizeof detail, "call %#x, source %s, sent message %s", kr, gone ? "gone" : "still mapped", intact ? "intact" : "missing");
		check("dealloc-rcv-error", kr == MACH_RCV_TIMED_OUT && gone && intact, detail);
		if (rk == KERN_SUCCESS) vm_deallocate(mach_task_self(), (vm_address_t)r.m.d[0].address, r.m.d[0].size);
		mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1);
		mach_port_mod_refs(mach_task_self(), q, MACH_PORT_RIGHT_RECEIVE, -1);
		mach_port_deallocate(mach_task_self(), p);
		mach_port_deallocate(mach_task_self(), q);
	}

	// free-neighbors: three small buffers in one message, freed one by one with their own sizes
	{
		mach_port_t p = port();
		void* bufs[3];
		size_t sizes[3] = { 4096, 4096, 4096 };
		for (int i = 0; i < 3; i++) bufs[i] = buffer(sizes[i], (char)('x' + i));
		omsg_t m;
		ool_msg(&m, p, 3, bufs, sizes);
		kern_return_t kr = mach_msg(&m.h, MACH_SEND_MSG, m.h.msgh_size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
		orcv_t r;
		kern_return_t rk = mach_msg(&r.m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof r, p, 1000, MACH_PORT_NULL);
		int ok = kr == KERN_SUCCESS && rk == KERN_SUCCESS;
		for (int i = 0; ok && i < 3; i++) {
			for (int j = i; j < 3; j++)
				if (!all(r.m.d[j].address, sizes[j], (char)('x' + j))) { ok = 0; snprintf(detail, sizeof detail, "buffer %d lost after freeing %d", j, i - 1); }
			if (ok) vm_deallocate(mach_task_self(), (vm_address_t)r.m.d[i].address, r.m.d[i].size);
		}
		if (ok) snprintf(detail, sizeof detail, "send %#x, receive %#x", kr, rk);
		check("free-neighbors", ok, detail);
		mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1);
		mach_port_deallocate(mach_task_self(), p);
	}

	printf("oolprobe: %d failed\n", failed);
	return failed ? 1 : 0;
}
