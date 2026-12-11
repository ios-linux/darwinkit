// Writes one VKMTL stream frame while the caller holds the connection's send lock.
#ifndef VKMTL_SEND_H
#define VKMTL_SEND_H
#include "vkmtl_proto.h"
#include <errno.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>

static inline int vk_write_frame(int sock, uint32_t op, uint64_t seq,
	const void* prefix, uint32_t prefix_size, const void* body, size_t body_size, int fd) {
	if (body_size > UINT32_MAX - prefix_size) { errno = EMSGSIZE; return -1; }
	vkmtl_hdr h = { op, prefix_size + (uint32_t)body_size, seq };
	struct iovec iov[3] = {{ &h, sizeof(h) }};
	struct msghdr m = { 0 };
	m.msg_iov = iov; m.msg_iovlen = 1;
	if (prefix_size) iov[m.msg_iovlen++] = (struct iovec){ (void*)prefix, prefix_size };
	if (body_size) iov[m.msg_iovlen++] = (struct iovec){ (void*)body, body_size };

	union { struct cmsghdr c; char buf[CMSG_SPACE(sizeof(int))]; } control = { 0 };
	if (fd >= 0) {
		m.msg_control = control.buf; m.msg_controllen = sizeof(control.buf);
		struct cmsghdr* c = CMSG_FIRSTHDR(&m);
		c->cmsg_level = SOL_SOCKET; c->cmsg_type = SCM_RIGHTS; c->cmsg_len = CMSG_LEN(sizeof(int));
		memcpy(CMSG_DATA(c), &fd, sizeof(fd));
	}
	while (m.msg_iovlen) {
		ssize_t n = sendmsg(sock, &m, 0);
		if (n < 0) { if (errno == EINTR) continue; return -1; }
		if (n == 0) { errno = EPIPE; return -1; }
		// The first accepted byte carried the fd, even on a short header write.
		m.msg_control = NULL; m.msg_controllen = 0;
		size_t sent = (size_t)n;
		while (m.msg_iovlen && sent >= m.msg_iov->iov_len) {
			sent -= m.msg_iov->iov_len;
			m.msg_iov++; m.msg_iovlen--;
		}
		if (sent) {
			m.msg_iov->iov_base = (char*)m.msg_iov->iov_base + sent;
			m.msg_iov->iov_len -= sent;
		}
	}
	return 0;
}
#endif
