// x86Sim: cross-process Mach signaling protocol for IOSurfaceSignalEvent (iosurfaced Method 19)
// -> VKMTLSharedEvent receive port (metalhostd / libvkmtl.dylib) (darwinkit#98).
// Shared by vkmtl.m, iosurfaced.m, and host C11 unit tests.
#ifndef VKMTL_EVENT_IPC_H
#define VKMTL_EVENT_IPC_H

#include <stdint.h>

#define VKMTL_MACH_SIGNAL_EVENT_ID    0x564B4556u /* 'VKEV' */
#define VKMTL_MACH_SIGNAL_EVENT_REPLY 0x564B4557u /* 'VKEW' */
#define VKMTL_MACH_SIGNAL_MAGIC       0x58384556u /* 'X8EV' */

#define VKMTL_MACH_SEND_TIMEOUT_MS    50u
#define VKMTL_MACH_RCV_TIMEOUT_MS     200u

typedef struct {
	uint32_t magic;
	uint32_t op;
	uint64_t value;
} vkmtl_mach_signal_body;

_Static_assert(sizeof(vkmtl_mach_signal_body) == 16, "vkmtl_mach_signal_body wire size");

#ifdef __APPLE__
#include <mach/mach.h>

typedef struct {
	mach_msg_header_t hdr;
	vkmtl_mach_signal_body body;
} vkmtl_mach_signal_req;

typedef struct {
	mach_msg_header_t hdr;
	uint32_t magic;
	uint32_t status;
} vkmtl_mach_signal_rep;

typedef struct {
	vkmtl_mach_signal_req req;
	mach_msg_trailer_t trailer;
} vkmtl_mach_signal_rcv;

_Static_assert(sizeof(vkmtl_mach_signal_req) == sizeof(mach_msg_header_t) + 16, "vkmtl_mach_signal_req size");
_Static_assert(sizeof(vkmtl_mach_signal_rep) == sizeof(mach_msg_header_t) + 8, "vkmtl_mach_signal_rep size");
#endif

#endif /* VKMTL_EVENT_IPC_H */
