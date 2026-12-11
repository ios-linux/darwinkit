// indigotap: records the Indigo messages Apple's SimulatorHID receives in an Apple simulator's backboardd (the Mac side
// of tests/indigo: what SimulatorKit / CoreSimulator really send). Built for the simulator on the Mac and inserted into
// backboardd (tests/indigo/mac/tap.sh: launchctl setenv DYLD_INSERT_LIBRARIES inside the device, then backboardd is
// restarted). Each received message whose body looks like Indigo (payload size 0xa0) is appended to $INDIGOTAP_OUT
// (default /tmp/indigotap.log) as one line: "<ns> <hex of bytes 0x18..msgh_size>".
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <pthread.h>

#define INTERPOSE(r, o) __attribute__((used)) static struct { const void* n; const void* o; } _i_##o \
	__attribute__((section("__DATA,__interpose"))) = { (const void*)(r), (const void*)(o) }

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;

static void record(const mach_msg_header_t* h) {
	if (h->msgh_size < 0x20 || h->msgh_size > 0x10000) return;
	const uint8_t* m = (const uint8_t*)h;
	uint32_t psz; memcpy(&psz, m + 0x18, 4);
	if (psz != 0xa0) return;
	const char* path = getenv("INDIGOTAP_OUT");
	pthread_mutex_lock(&mu);
	FILE* f = fopen(path && *path ? path : "/tmp/indigotap.log", "a");
	if (f) {
		fprintf(f, "%llu ", (unsigned long long)mach_absolute_time());
		for (uint32_t i = 0x18; i < h->msgh_size; i++) fprintf(f, "%02x", m[i]);
		fputc('\n', f);
		fclose(f);
	}
	pthread_mutex_unlock(&mu);
}

static mach_msg_return_t my_mach_msg(mach_msg_header_t* msg, mach_msg_option_t opt, mach_msg_size_t ss, mach_msg_size_t rs,
	mach_port_name_t rn, mach_msg_timeout_t to, mach_port_name_t notify) {
	mach_msg_return_t r = mach_msg(msg, opt, ss, rs, rn, to, notify);
	if (r == MACH_MSG_SUCCESS && (opt & MACH_RCV_MSG)) record(msg);
	return r;
}
INTERPOSE(my_mach_msg, mach_msg);
