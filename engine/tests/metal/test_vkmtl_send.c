// Force each possible short-write boundary in the production sender.
// Also checks the in-place command-list builder (vkmtl_cmd.h) whose lists are CB_COMMIT bodies.
#include <assert.h>
#include <errno.h>
#include <string.h>
#include <unistd.h>
#include <sys/socket.h>
#include <sys/uio.h>

static ssize_t capture(int, const struct msghdr*, int);
#define sendmsg capture
#include "../../host/metalhostd/vkmtl_send.h"
#undef sendmsg
#include "../../host/metalhostd/vkmtl_cmd.h"

static unsigned char received[128];
static size_t used, limit;
static int calls, passed_fd, real_socket;
static ssize_t capture(int sock, const struct msghdr* m, int flags) {
	if (real_socket) return sendmsg(sock, m, flags);
	assert(sock == 3 && flags == 0);
	if (!used && passed_fd >= 0) {
		const struct cmsghdr* c = CMSG_FIRSTHDR(m);
		int fd;
		assert(c && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS);
		assert(c->cmsg_len == CMSG_LEN(sizeof(fd)));
		memcpy(&fd, CMSG_DATA(c), sizeof(fd));
		assert(fd == passed_fd);
	} else {
		assert(!m->msg_control && !m->msg_controllen);
	}
	if (++calls == 1) { errno = EINTR; return -1; }
	size_t n = 0;
	for (size_t i = 0; i < (size_t)m->msg_iovlen && n < limit; i++) {
		size_t take = m->msg_iov[i].iov_len;
		if (take > limit - n) take = limit - n;
		assert(used + take <= sizeof(received));
		memcpy(received + used, m->msg_iov[i].iov_base, take);
		n += take; used += take;
	}
	return (ssize_t)n;
}

// Expected bytes use absolute wire offsets, independently of the C layouts.
static void check_upload(uint32_t op, const void* prefix, size_t prefix_size,
	const unsigned char* expected, size_t total) {
	passed_fd = -1;
	for (limit = 1; limit <= total; limit++) {
		used = calls = 0;
		assert(!vk_write_frame(3, op, 0, prefix, prefix_size, "xyz", 3, -1));
		assert(used == total && !memcmp(received, expected, total));
	}
}

// Commands are written in place: {u32 kind, u32 size, prefix, body} at absolute wire offsets, across list growth.
static void check_commands(void) {
	wbuf b = { 0 };
	uint32_t cs[2] = { 5, 3 }, re[4] = { 1, 7, 2, 0 }, re0[4] = { 0, 2, 0, 0 };
	assert(!wb_cmd(&b, VKMTL_C_CS_BYTES, cs, sizeof(cs), "xyz", 3));
	assert(!wb_cmd(&b, VKMTL_C_RE_BYTES, re, sizeof(re), "ab", 2));
	assert(!wb_cmd(&b, VKMTL_C_CS_END, NULL, 0, NULL, 0));
	assert(!wb_cmd(&b, VKMTL_C_RE_BYTES, re0, sizeof(re0), NULL, 0));
	const unsigned char wire[77] = {
		[0] = VKMTL_C_CS_BYTES, [4] = 11, [8] = 5, [12] = 3, [16] = 'x', 'y', 'z',
		[19] = VKMTL_C_RE_BYTES, [23] = 18, [27] = 1, [31] = 7, [35] = 2, [43] = 'a', 'b',
		[45] = VKMTL_C_CS_END,
		[53] = VKMTL_C_RE_BYTES, [57] = 16, [65] = 2
	};
	assert(b.n == sizeof(wire) && b.n <= b.cap && !memcmp(b.p, wire, sizeof(wire)));
	// the list is CB_COMMIT's body, after its 24-byte {queue, cb, count, pad} prefix
	struct { uint64_t queue, cb; uint32_t count, pad; } prefix = { 1, 2, 4, 0 };
	unsigned char commit[16 + 24 + sizeof(wire)];
	memset(commit, 0, sizeof(commit));
	commit[0] = VKMTL_CB_COMMIT; commit[4] = 24 + sizeof(wire); commit[16] = 1; commit[24] = 2; commit[32] = 4;
	memcpy(commit + 40, wire, sizeof(wire));
	passed_fd = -1; limit = sizeof(received); used = calls = 0;
	assert(!vk_write_frame(3, VKMTL_CB_COMMIT, 0, &prefix, sizeof(prefix), b.p, b.n, -1));
	assert(used == sizeof(commit) && !memcmp(received, commit, used));
	// every body length up to 299, 600 commands (the list reallocates under them), walked back
	unsigned char pattern[300];
	for (size_t k = 0; k < sizeof(pattern); k++) pattern[k] = (unsigned char)(k * 7 + 1);
	wbuf g = { 0 };
	for (uint32_t k = 0; k < 600; k++) {
		uint32_t pre[2] = { k, k % 300 };
		assert(!wb_cmd(&g, VKMTL_C_CS_BYTES, pre, sizeof(pre), pattern, k % 300));
	}
	size_t at = 0;
	for (uint32_t k = 0; k < 600; k++) {
		uint32_t h[4];
		memcpy(h, g.p + at, sizeof(h));
		assert(h[0] == VKMTL_C_CS_BYTES && h[1] == 8 + k % 300 && h[2] == k && h[3] == k % 300);
		assert(!memcmp(g.p + at + 16, pattern, k % 300));
		at += 16 + k % 300;
	}
	assert(at == g.n && g.n <= g.cap);
	// a command whose size does not fit a u32 is refused and leaves the list as it was
	size_t before = b.n;
	assert(wb_cmd(&b, VKMTL_C_CS_BYTES, cs, sizeof(cs), "x", (size_t)UINT32_MAX - 7) < 0 && b.n == before);
	// the request builder still writes little-endian fields back to back; an empty put allocates nothing
	wbuf r = { 0 };
	wb_put(&r, NULL, 0);
	assert(r.n == 0 && r.p == NULL);
	wb_u64(&r, 0x0102030405060708ull); wb_u32(&r, 9); wb_put(&r, "zz", 2);
	const unsigned char req[14] = { 8, 7, 6, 5, 4, 3, 2, 1, 9, 0, 0, 0, 'z', 'z' };
	assert(r.n == sizeof(req) && !memcmp(r.p, req, sizeof(req)));
	free(b.p); free(g.p); free(r.p);
}

int main(void) {
	vkmtl_buf_write buf = { 11, 12, 3 };
	const unsigned char buf_wire[43] = {
		[0] = VKMTL_BUF_WRITE, [4] = 27, [16] = 11, [24] = 12, [32] = 3,
		[40] = 'x', 'y', 'z'
	};
	check_upload(VKMTL_BUF_WRITE, &buf, sizeof(buf), buf_wire, sizeof(buf_wire));
	vkmtl_tex_replace tex = { 1, {2,3,4,5,6,7}, 8, 9, 10, 11, 3 };
	const unsigned char tex_wire[107] = {
		[0] = VKMTL_TEX_REPLACE, [4] = 91, [16] = 1, [24] = 2, [32] = 3,
		[40] = 4, [48] = 5, [56] = 6, [64] = 7, [72] = 8, [76] = 9,
		[80] = 10, [88] = 11, [96] = 3, [104] = 'x', 'y', 'z'
	};
	check_upload(VKMTL_TEX_REPLACE, &tex, sizeof(tex), tex_wire, sizeof(tex_wire));
	const unsigned char expected[] = {
		8,0,0,0, 27,0,0,0, 0,0,0,0,0,0,0,0,
		1,0,0,0,0,0,0,0, 2,0,0,0,0,0,0,0, 1,0,0,0, 0,0,0,0, 'a','b','c'
	};
	for (passed_fd = -1; passed_fd <= 0; passed_fd++) {
		for (limit = 1; limit <= sizeof(expected); limit++) {
			used = calls = 0;
			assert(!vk_write_frame(3, VKMTL_CB_COMMIT, 0, expected + 16, 24, "abc", 3, passed_fd));
			assert(used == sizeof(expected) && !memcmp(received, expected, used));
			if (limit == used) assert(calls == 2); // EINTR then one successful call
		}
	}
	passed_fd = -1;
	used = calls = 0;
	assert(!vk_write_frame(3, VKMTL_HELLO, 42, NULL, 0, NULL, 0, -1));
	assert(used == 16 && received[0] == VKMTL_HELLO && received[4] == 0 && received[8] == 42);
	used = calls = 0;
	limit = 0;
	assert(vk_write_frame(3, 8, 0, NULL, 0, NULL, 0, -1) < 0 && errno == EPIPE);
	assert(vk_write_frame(3, 8, 0, "x", 1, NULL, UINT32_MAX, -1) < 0 && errno == EMSGSIZE);
	assert(calls == 2 && used == 0);
	check_commands();
	// Match mtlvk's 16-byte recvmsg followed by a payload read.
	int pair[2], pipefd[2], fd;
	assert(!socketpair(AF_UNIX, SOCK_STREAM, 0, pair) && !pipe(pipefd));
	real_socket = 1;
	assert(!vk_write_frame(pair[0], VKMTL_BUF_NEW, 42, "data", 4, NULL, 0, pipefd[1]));
	close(pipefd[1]);
	vkmtl_hdr header;
	struct iovec iov = { &header, sizeof(header) };
	union { struct cmsghdr c; char buf[CMSG_SPACE(sizeof(int))]; } control;
	struct msghdr msg = { 0 };
	msg.msg_iov = &iov; msg.msg_iovlen = 1;
	msg.msg_control = control.buf; msg.msg_controllen = sizeof(control.buf);
	assert(recvmsg(pair[1], &msg, MSG_WAITALL) == (ssize_t)sizeof(header));
	assert(header.op == VKMTL_BUF_NEW && header.seq == 42 && header.size == 4);
	struct cmsghdr* c = CMSG_FIRSTHDR(&msg);
	assert(c && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS);
	assert(c->cmsg_len == CMSG_LEN(sizeof(fd)) && !(msg.msg_flags & MSG_CTRUNC));
	memcpy(&fd, CMSG_DATA(c), sizeof(fd));
	assert(recv(pair[1], received, 4, MSG_WAITALL) == 4 && !memcmp(received, "data", 4));
	assert(write(fd, "x", 1) == 1 && read(pipefd[0], received, 1) == 1 && received[0] == 'x');
	close(fd); close(pipefd[0]); close(pair[0]); close(pair[1]);
	return 0;
}
