// tests/ipclat/ipclat.m: IPC round-trip latency in a simulator device, the same probe on x86Sim and on Apple's simulator
// (run.sh / ref-mac.sh). One binary, two roles:
//   ipclat serve                launchd job com.x86sim.ipclat (ipclat.plist): MachServices com.x86sim.ipclat.mach (raw
//                               mach_msg), .xpc (xpc_connection), .ns (NSXPCConnection)
//   ipclat MODE [N] [MS]        client; N samples, MS ms idle between them (0: back to back)
// Modes:
//   mach      raw mach_msg round trip to a thread of this process (send + wait for the send-once reply)
//   machx     raw mach_msg round trip to the serve process
//   machxc    machx as one mach_msg (send + receive in the same call, as MIG routines and XPC's sync sends)
//   machool   machx with an out-of-line buffer each way (QS / RS bytes, default 64 / 256)
//   xsend     one-way mach_msg send to a thread of the serve process that waits for it (the sender's cost)
//   trap      one Mach trap without IPC (semaphore_signal, nobody waiting): the cost of entering the kernel
//   xpc       xpc_connection_send_message_with_reply_sync to the serve process
//   nsxpc     NSXPCConnection synchronous proxy call to the serve process
//   connect   a new xpc connection + its first reply per sample (server running)
//   ondemand  the server exits after each reply; the next message makes launchd start it again (process start, dyld,
//             check-in, first reply). Needs MS >= 1100 (the job's ThrottleInterval is 1 s)
//   sys       one sample row per system service an app talks to (cfprefsd, lsd, SpringBoard, ...): sysprobe.m
// Each sample also splits the round trip at the server: request leg (client send -> server got it) and reply leg
// (server sent -> client woke). mach_absolute_time is one clock for all processes on both platforms.
// Output: one line per series: "<mode> <series> n= mean p50 p90 p99 max us"; with IPCLAT_RAW=1 every sample too.
#import <Foundation/Foundation.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
// servers/bootstrap.h is not in the iOS SDK
extern mach_port_t bootstrap_port;
kern_return_t bootstrap_check_in(mach_port_t bp, const char* service_name, mach_port_t* sp);
kern_return_t bootstrap_look_up(mach_port_t bp, const char* service_name, mach_port_t* sp);
#include <xpc/xpc.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/wait.h>
#include <os/log.h>
#include <notify.h>
#include <time.h>

#include <objc/message.h>
#define SVC "com.x86sim.ipclat"
// the iOS SDK marks the Mach-service forms unavailable; system processes and the simulator's daemons use them all the same
extern xpc_connection_t ipc_create_mach_service(const char* name, dispatch_queue_t q, uint64_t flags) __asm("_xpc_connection_create_mach_service");
static double tbf;
static double us(uint64_t d) { return d * tbf / 1e3; }
static uint64_t now(void) { return mach_absolute_time(); }

// ---- statistics
static int cmpd(const void* a, const void* b) { double x = *(const double*)a, y = *(const double*)b; return x < y ? -1 : x > y; }
static void report(const char* mode, const char* series, double* v, int n) {
	if (n <= 0) return;
	if (getenv("IPCLAT_RAW")) { printf("raw %s %s", mode, series); for (int i = 0; i < n; i++) printf(" %.0f", v[i]); printf("\n"); }
	qsort(v, n, sizeof *v, cmpd);
	double s = 0; for (int i = 0; i < n; i++) s += v[i];
	printf("%s %s n=%d mean %.1f p50 %.1f p90 %.1f p99 %.1f max %.1f us\n", mode, series, n, s / n, v[n / 2], v[(n * 9) / 10], v[(n * 99) / 100], v[n - 1]);
	fflush(stdout);
}

// ---- raw mach
typedef struct { mach_msg_header_t h; uint64_t t_send, t_srv_rcv, t_srv_send; uint32_t op; } pmsg_t;
typedef struct { pmsg_t m; mach_msg_max_trailer_t tr; } prcv_t;
enum { OP_PING = 0, OP_EXIT = 1, OP_OOL = 2 };
// machool: a request and its reply each carry one out-of-line buffer (deallocated by the sender, as MIG's [dealloc]
// data does), e.g. SCDynamicStore's configget: the key goes out, the value comes back as serialized XML
typedef struct { mach_msg_header_t h; mach_msg_body_t b; mach_msg_ool_descriptor_t d;
	uint64_t t_send, t_srv_rcv, t_srv_send; uint32_t op, rsize; } omsg_t;
typedef struct { omsg_t m; mach_msg_max_trailer_t tr; } orcv_t;
static void* ool_buf(size_t n) {
	vm_address_t a = 0;
	if (vm_allocate(mach_task_self(), &a, n, VM_FLAGS_ANYWHERE)) return NULL;
	memset((void*)a, 'x', n);
	return (void*)a;
}
static void ool_fill(omsg_t* m, void* buf, size_t n) {
	m->h.msgh_bits |= MACH_MSGH_BITS_COMPLEX; m->b.msgh_descriptor_count = 1;
	m->d.address = buf; m->d.size = (mach_msg_size_t)n; m->d.deallocate = TRUE;
	m->d.copy = MACH_MSG_VIRTUAL_COPY; m->d.type = MACH_MSG_OOL_DESCRIPTOR;
}

static mach_port_t mkport(void) {
	mach_port_t p = MACH_PORT_NULL;
	mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &p);
	mach_port_insert_right(mach_task_self(), p, p, MACH_MSG_TYPE_MAKE_SEND);
	return p;
}
static void mach_serve(mach_port_t p) {
	for (;;) {
		union { prcv_t p; orcv_t o; } u;
		prcv_t r;
		if (mach_msg(&u.p.m.h, MACH_RCV_MSG, 0, sizeof u, p, 0, 0) != KERN_SUCCESS) continue;
		uint64_t t = now();
		if (!MACH_PORT_VALID(u.p.m.h.msgh_remote_port)) continue;
		if (u.p.m.h.msgh_bits & MACH_MSGH_BITS_COMPLEX) {
			orcv_t* o = &u.o;
			if (o->m.b.msgh_descriptor_count == 1 && o->m.d.address)
				vm_deallocate(mach_task_self(), (vm_address_t)o->m.d.address, o->m.d.size);
			omsg_t m = o->m; uint32_t rs = o->m.rsize;
			m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_MOVE_SEND_ONCE, 0);
			m.h.msgh_size = sizeof m; m.h.msgh_local_port = MACH_PORT_NULL; m.h.msgh_id++;
			ool_fill(&m, ool_buf(rs), rs);
			m.t_srv_rcv = t; m.t_srv_send = now();
			mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, 0, 0, 0);
			continue;
		}
		r = u.p;
		pmsg_t m = r.m;
		m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_MOVE_SEND_ONCE, 0);
		m.h.msgh_size = sizeof m; m.h.msgh_local_port = MACH_PORT_NULL; m.h.msgh_id++;
		m.t_srv_rcv = t; m.t_srv_send = now();
		mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, 0, 0, 0);
		if (r.m.op == OP_EXIT) exit(0);
	}
}
static void* mach_serve_thread(void* a) { mach_serve((mach_port_t)(uintptr_t)a); return NULL; }
// one round trip; fills the three legs (us)
static int mach_rt(mach_port_t dst, mach_port_t reply, double* rt, double* req, double* rep) {
	pmsg_t m = {0};
	m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
	m.h.msgh_size = sizeof m; m.h.msgh_remote_port = dst; m.h.msgh_local_port = reply; m.h.msgh_id = 0x1000;
	uint64_t t0 = now(); m.t_send = t0;
	if (mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, 0, 0, 0)) return -1;
	prcv_t r;
	if (mach_msg(&r.m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof r, reply, 10000, 0)) return -1;
	uint64_t t1 = now();
	*rt = us(t1 - t0); *req = us(r.m.t_srv_rcv - t0); *rep = us(t1 - r.m.t_srv_send);
	return 0;
}

// one round trip with an out-of-line buffer each way (QS bytes out, RS back; the client frees what it got)
static int mach_ool_rt(mach_port_t dst, mach_port_t reply, size_t qs, size_t rs, double* rt, double* req, double* rep) {
	omsg_t m = {0};
	m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
	m.h.msgh_size = sizeof m; m.h.msgh_remote_port = dst; m.h.msgh_local_port = reply; m.h.msgh_id = 0x1000;
	m.op = OP_OOL; m.rsize = (uint32_t)rs;
	uint64_t t0 = now(); m.t_send = t0;
	ool_fill(&m, ool_buf(qs), qs);
	if (mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, 0, 0, 0)) return -1;
	orcv_t r;
	if (mach_msg(&r.m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof r, reply, 10000, 0)) return -1;
	if ((r.m.h.msgh_bits & MACH_MSGH_BITS_COMPLEX) && r.m.d.address)
		vm_deallocate(mach_task_self(), (vm_address_t)r.m.d.address, r.m.d.size);
	uint64_t t1 = now();
	*rt = us(t1 - t0); *req = us(r.m.t_srv_rcv - t0); *rep = us(t1 - r.m.t_srv_send);
	return 0;
}

// ---- NSXPC
@protocol IPCLatPing
- (void)ping:(uint64_t)tsend reply:(void (^)(uint64_t trcv, uint64_t tsent))reply;
@end
@interface IPCLatServer : NSObject <IPCLatPing, NSXPCListenerDelegate>
@end
@implementation IPCLatServer
- (void)ping:(uint64_t)tsend reply:(void (^)(uint64_t, uint64_t))reply { uint64_t t = now(); reply(t, now()); }
- (BOOL)listener:(NSXPCListener*)l shouldAcceptNewConnection:(NSXPCConnection*)c {
	c.exportedInterface = [NSXPCInterface interfaceWithProtocol:@protocol(IPCLatPing)];
	c.exportedObject = self;
	[c resume];
	return YES;
}
@end

// the server side of all three transports; listeners from launchd (serve) or anonymous ones (a spawned child)
static void serve_xpc(xpc_connection_t l) {
	xpc_connection_set_event_handler(l, ^(xpc_object_t peer) {
		if (xpc_get_type(peer) != XPC_TYPE_CONNECTION) return;
		xpc_connection_set_event_handler(peer, ^(xpc_object_t msg) {
			if (xpc_get_type(msg) != XPC_TYPE_DICTIONARY) return;
			uint64_t t = now();
			xpc_object_t r = xpc_dictionary_create_reply(msg);
			if (!r) return;
			xpc_dictionary_set_uint64(r, "rcv", t);
			uint64_t op = xpc_dictionary_get_uint64(msg, "op");
			xpc_dictionary_set_uint64(r, "sent", now());
			xpc_connection_send_message(peer, r);
			// leave once the reply is out (a barrier runs after the queued sends)
			if (op == OP_EXIT) xpc_connection_send_barrier(peer, ^{ exit(0); });
		});
		xpc_connection_resume(peer);
	});
	xpc_connection_resume(l);
}
static IPCLatServer* nsserver;
static void serve_ns(NSXPCListener* nl) {
	if (!nsserver) nsserver = [IPCLatServer new];
	nl.delegate = nsserver;
	[nl resume];
}
static int serve(void) {
	mach_port_t mp = MACH_PORT_NULL;
	kern_return_t k = bootstrap_check_in(bootstrap_port, SVC ".mach", &mp);
	if (k == KERN_SUCCESS) { pthread_t t; pthread_create(&t, NULL, mach_serve_thread, (void*)(uintptr_t)mp); }
	else fprintf(stderr, "ipclat serve: check-in of " SVC ".mach failed: %d\n", k);
	serve_xpc(ipc_create_mach_service(SVC ".xpc", NULL, XPC_CONNECTION_MACH_SERVICE_LISTENER));
	serve_ns(((id (*)(id, SEL, id))objc_msgSend)([NSXPCListener alloc], @selector(initWithMachServiceName:), @SVC ".ns"));
	dispatch_main();
}

// A server a client spawns itself: Apple's launchd_sim (as x86Sim's) puts its runtime root before a loaded job's
// program path, so a test binary can't be a launchd job there. The child gets the client's rendezvous port through
// the task's registered ports (inherited by a spawned task) and sends back its three listener ports; the xpc and
// NSXPC endpoints travel as plain ports (libxpc's _4sim calls, NSXPCListenerEndpoint's xpc endpoint).
extern mach_port_t xpc_endpoint_copy_listener_port_4sim(xpc_endpoint_t);
extern xpc_endpoint_t xpc_endpoint_create_mach_port_4sim(mach_port_t);
typedef struct { mach_msg_header_t h; mach_msg_body_t b; mach_msg_port_descriptor_t p[3]; } portsmsg_t;
static int serve_child(void) {
	mach_port_array_t a = NULL; mach_msg_type_number_t k = 0;
	if (mach_ports_lookup(mach_task_self(), &a, &k) || k < 1 || !MACH_PORT_VALID(a[0])) { fprintf(stderr, "ipclat child: no rendezvous port\n"); return 1; }
	mach_port_t mp = mkport();
	pthread_t t; pthread_create(&t, NULL, mach_serve_thread, (void*)(uintptr_t)mp);
	xpc_connection_t xl = xpc_connection_create(NULL, NULL);
	serve_xpc(xl);
	NSXPCListener* nl = [NSXPCListener anonymousListener];
	serve_ns(nl);
	xpc_endpoint_t xe = xpc_endpoint_create(xl);
	xpc_endpoint_t ne = [nl.endpoint valueForKey:@"_endpoint"];
	portsmsg_t m = {0};
	m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX;
	m.h.msgh_size = sizeof m; m.h.msgh_remote_port = a[0]; m.h.msgh_id = 0x2000;
	m.b.msgh_descriptor_count = 3;
	mach_port_t ps[3] = { mp, xpc_endpoint_copy_listener_port_4sim(xe), xpc_endpoint_copy_listener_port_4sim(ne) };
	for (int i = 0; i < 3; i++) { m.p[i].name = ps[i]; m.p[i].disposition = MACH_MSG_TYPE_COPY_SEND; m.p[i].type = MACH_MSG_PORT_DESCRIPTOR; }
	if (mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, 0, 0, 0)) { fprintf(stderr, "ipclat child: send failed\n"); return 1; }
	dispatch_main();
}
typedef struct { mach_port_t mach, xpc, ns; pid_t pid; } peer_t;
extern char** environ;
#include <spawn.h>
#include <signal.h>
#include <mach-o/dyld.h>
static int spawn_child(peer_t* p) {
	mach_port_t rv = mkport();
	if (mach_ports_register(mach_task_self(), &rv, 1)) { printf("mach_ports_register failed\n"); return -1; }
	char path[1024]; uint32_t sz = sizeof path; _NSGetExecutablePath(path, &sz);
	char* av[] = { path, "serve-child", NULL };
	if (posix_spawn(&p->pid, path, NULL, NULL, av, environ)) { printf("posix_spawn failed\n"); return -1; }
	struct { portsmsg_t m; mach_msg_max_trailer_t t; } r;
	if (mach_msg(&r.m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof r, rv, 60000, 0)) { printf("no answer from the child\n"); return -1; }
	p->mach = r.m.p[0].name; p->xpc = r.m.p[1].name; p->ns = r.m.p[2].name;
	mach_ports_register(mach_task_self(), NULL, 0);
	return 0;
}
static peer_t peer;
static void need_peer(void) {
	if (peer.pid || getenv("IPCLAT_LAUNCHD")) return;
	if (spawn_child(&peer)) exit(1);
	atexit_b(^{ kill(peer.pid, SIGTERM); });
}

// ---- client modes
typedef int (*sample_fn)(void* ctx, double* rt, double* req, double* rep);

static void run_series(const char* mode, int n, int ms, sample_fn f, void* ctx, int warm) {
	double* rt = calloc(n, sizeof(double)), *rq = calloc(n, sizeof(double)), *rp = calloc(n, sizeof(double));
	int k = 0, fails = 0;
	for (int i = 0; i < warm; i++) { double a, b, c; f(ctx, &a, &b, &c); }
	for (int i = 0; i < n; i++) {
		if (ms) usleep(ms * 1000);
		if (f(ctx, &rt[k], &rq[k], &rp[k]) == 0) k++; else fails++;
	}
	if (fails) printf("%s failures %d of %d\n", mode, fails, n);
	report(mode, "roundtrip", rt, k);
	report(mode, "request", rq, k);
	report(mode, "reply", rp, k);
	free(rt); free(rq); free(rp);
}

typedef struct { mach_port_t dst, reply; } machctx;
static int s_mach(void* c, double* a, double* b, double* d) { machctx* m = c; return mach_rt(m->dst, m->reply, a, b, d); }
// the round trip as one mach_msg (send the request and wait for the reply in the same call), as MIG routines and
// xpc_connection_send_message_with_reply_sync do
static int s_machc(void* c, double* rt, double* req, double* rep) {
	machctx* x = c;
	union { pmsg_t m; prcv_t r; } u = {0};
	u.m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
	u.m.h.msgh_size = sizeof u.m; u.m.h.msgh_remote_port = x->dst; u.m.h.msgh_local_port = x->reply; u.m.h.msgh_id = 0x1000;
	uint64_t t0 = now(); u.m.t_send = t0;
	if (mach_msg(&u.m.h, MACH_SEND_MSG | MACH_RCV_MSG | MACH_RCV_TIMEOUT, sizeof u.m, sizeof u.r, x->reply, 10000, 0)) return -1;
	uint64_t t1 = now();
	*rt = us(t1 - t0); *req = us(u.r.m.t_srv_rcv - t0); *rep = us(t1 - u.r.m.t_srv_send);
	return 0;
}
// a one-way send to another process, whose thread waits for it (os_log's reflection to diagnosticd, notifications):
// the sender's cost; the receiver drops it (no reply port)
static int s_xsend(void* c, double* a, double* b, double* d) {
	machctx* x = c;
	pmsg_t m = {0};
	m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0); m.h.msgh_size = sizeof m; m.h.msgh_remote_port = x->dst;
	uint64_t t0 = now();
	if (mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, 0, 0, 0)) return -1;
	*a = us(now() - t0); *b = *d = 0; return 0;
}
// one Mach trap that does no IPC (semaphore_signal of a semaphore nobody waits on): what entering the kernel costs
static int s_trap(void* c, double* a, double* b, double* d) {
	semaphore_t s = (semaphore_t)(uintptr_t)c;
	uint64_t t0 = now();
	kern_return_t k = semaphore_signal(s);
	*a = us(now() - t0); *b = *d = 0;
	semaphore_wait(s);
	return k ? -1 : 0;
}
static size_t ool_qs = 64, ool_rs = 256;
static int s_mach_ool(void* c, double* a, double* b, double* d) { machctx* m = c; return mach_ool_rt(m->dst, m->reply, ool_qs, ool_rs, a, b, d); }

static int xpc_rt(xpc_connection_t c, uint64_t op, double* rt, double* req, double* rep) {
	xpc_object_t m = xpc_dictionary_create(NULL, NULL, 0);
	xpc_dictionary_set_uint64(m, "op", op);
	uint64_t t0 = now();
	xpc_object_t r = xpc_connection_send_message_with_reply_sync(c, m);
	uint64_t t1 = now();
	if (xpc_get_type(r) != XPC_TYPE_DICTIONARY) return -1;
	*rt = us(t1 - t0); *req = us(xpc_dictionary_get_uint64(r, "rcv") - t0); *rep = us(t1 - xpc_dictionary_get_uint64(r, "sent"));
	return 0;
}
static xpc_connection_t xconn_launchd(void) {
	xpc_connection_t c = ipc_create_mach_service(SVC ".xpc", NULL, 0);
	xpc_connection_set_event_handler(c, ^(xpc_object_t e) {});
	xpc_connection_resume(c);
	return c;
}
static xpc_connection_t xconn(void) {
	if (!peer.pid) return xconn_launchd();
	mach_port_mod_refs(mach_task_self(), peer.xpc, MACH_PORT_RIGHT_SEND, 1); // the endpoint takes one
	xpc_connection_t c = xpc_connection_create_from_endpoint(xpc_endpoint_create_mach_port_4sim(peer.xpc));
	xpc_connection_set_event_handler(c, ^(xpc_object_t e) {});
	xpc_connection_resume(c);
	return c;
}
static int s_xpc(void* c, double* a, double* b, double* d) { return xpc_rt((__bridge xpc_connection_t)c, OP_PING, a, b, d); }
static int s_connect(void* c, double* a, double* b, double* d) {
	uint64_t t0 = now();
	xpc_connection_t x = xconn();
	double rt; int r = xpc_rt(x, OP_PING, &rt, b, d);
	*a = us(now() - t0);
	xpc_connection_cancel(x);
	return r;
}
static int s_ondemand(void* c, double* a, double* b, double* d) {
	// the server is not running here (the previous sample ended it); a fresh connection, as an app's first use
	xpc_connection_t x = xconn_launchd();
	int r = xpc_rt(x, OP_EXIT, a, b, d);
	xpc_connection_cancel(x);
	return r;
}
static int s_spawn(void* c, double* a, double* b, double* d) {
	// posix_spawn of a server + its first raw reply: the process start part of an on-demand launch
	peer_t p = {0}; uint64_t t0 = now();
	if (spawn_child(&p)) return -1;
	mach_port_t reply = mkport(); double rt;
	int r = mach_rt(p.mach, reply, &rt, b, d);
	*a = us(now() - t0);
	kill(p.pid, SIGKILL); int st; waitpid(p.pid, &st, 0);
	return r;
}
static int s_nsxpc(void* c, double* a, double* b, double* d) {
	id<IPCLatPing> p = (__bridge id<IPCLatPing>)c;
	__block uint64_t rcv = 0, sent = 0;
	uint64_t t0 = now();
	[p ping:t0 reply:^(uint64_t r, uint64_t s) { rcv = r; sent = s; }];
	uint64_t t1 = now();
	if (!rcv) return -1;
	*a = us(t1 - t0); *b = us(rcv - t0); *d = us(t1 - sent);
	return 0;
}

// in-process costs apps pay on every log line / time conversion (what an os_log line costs when Xcode's
// OS_ACTIVITY_DT_MODE mirrors it to stderr and the activity stream)
static int s_oslog(void* c, double* a, double* b, double* d) {
	static int i; uint64_t t0 = now();
	os_log_error(OS_LOG_DEFAULT, "ipclat oslog sample %d", ++i);
	*a = us(now() - t0); *b = *d = 0; return 0;
}
static int s_localtime(void* c, double* a, double* b, double* d) {
	time_t t = time(NULL); struct tm tm; uint64_t t0 = now();
	localtime_r(&t, &tm);
	*a = us(now() - t0); *b = *d = 0; return 0;
}
static int s_notifycheck(void* c, double* a, double* b, double* d) {
	static int tok = -1; int ch;
	if (tok < 0) notify_register_check("com.apple.system.timezone", &tok);
	uint64_t t0 = now();
	notify_check(tok, &ch);
	*a = us(now() - t0); *b = *d = 0; return 0;
}

// one-way sends (what os_log's activity stream reflection and other fire-and-forget messages cost the sender): the
// send call alone; a thread of this process drains the port
static void* drain_thread(void* a) {
	mach_port_t p = (mach_port_t)(uintptr_t)a;
	for (;;) { prcv_t r; if (mach_msg(&r.m.h, MACH_RCV_MSG, 0, sizeof r, p, 0, 0)) return NULL; }
}
static int s_send(void* c, double* a, double* b, double* d) {
	mach_port_t p = (mach_port_t)(uintptr_t)c;
	pmsg_t m = {0};
	m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0); m.h.msgh_size = sizeof m; m.h.msgh_remote_port = p;
	uint64_t t0 = now();
	if (mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, 0, 0, 0)) return -1;
	*a = us(now() - t0); *b = *d = 0; return 0;
}

// how many messages a port queues before a send would block: the default limit and with MACH_PORT_QLIMIT_LARGE
// set by the receiver (as diagnosticd and other daemons do for bursty one-way traffic)
static int queued(int qlimit) {
	mach_port_t p = mkport();
	if (qlimit) {
		mach_port_limits_t l = { .mpl_qlimit = qlimit };
		kern_return_t k = mach_port_set_attributes(mach_task_self(), p, MACH_PORT_LIMITS_INFO, (mach_port_info_t)&l, MACH_PORT_LIMITS_INFO_COUNT);
		if (k) printf("qlimit: set_attributes %d failed: %d\n", qlimit, k);
	}
	int n = 0;
	for (; n < 5000; n++) {
		pmsg_t m = {0};
		m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0); m.h.msgh_size = sizeof m; m.h.msgh_remote_port = p;
		if (mach_msg(&m.h, MACH_SEND_MSG | MACH_SEND_TIMEOUT, sizeof m, 0, 0, 0, 0) != KERN_SUCCESS) break;
	}
	mach_port_status_t st; mach_msg_type_number_t c = MACH_PORT_RECEIVE_STATUS_COUNT;
	mach_port_get_attributes(mach_task_self(), p, MACH_PORT_RECEIVE_STATUS, (mach_port_info_t)&st, &c);
	printf("qlimit set %d: %d messages queued before the send timed out (port qlimit %u, msgcount %u)\n", qlimit, n, st.mps_qlimit, st.mps_msgcount);
	mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1);
	return n;
}

int sysprobe(int n, int ms);

int main(int argc, char** argv) {
	@autoreleasepool {
		mach_timebase_info_data_t tb; mach_timebase_info(&tb); tbf = (double)tb.numer / tb.denom;
		const char* mode = argc > 1 ? argv[1] : "mach";
		int n = argc > 2 ? atoi(argv[2]) : 200, ms = argc > 3 ? atoi(argv[3]) : 0;
		if (!strcmp(mode, "serve")) return serve();
		if (!strcmp(mode, "serve-child")) return serve_child();
		if (!strcmp(mode, "mach")) {
			machctx m = { mkport(), mkport() };
			pthread_t t; pthread_create(&t, NULL, mach_serve_thread, (void*)(uintptr_t)m.dst);
			run_series("mach", n, ms, s_mach, &m, 10);
		} else if (!strcmp(mode, "machx")) {
			machctx m = { MACH_PORT_NULL, mkport() };
			need_peer();
			kern_return_t k = peer.pid ? (m.dst = peer.mach, 0) : bootstrap_look_up(bootstrap_port, SVC ".mach", &m.dst);
			if (k) { printf("machx: look-up failed %d (job not loaded?)\n", k); return 1; }
			run_series("machx", n, ms, s_mach, &m, 3);
		} else if (!strcmp(mode, "machxc") || !strcmp(mode, "xsend")) {
			machctx m = { MACH_PORT_NULL, mkport() };
			need_peer();
			kern_return_t k = peer.pid ? (m.dst = peer.mach, 0) : bootstrap_look_up(bootstrap_port, SVC ".mach", &m.dst);
			if (k) { printf("%s: look-up failed %d (job not loaded?)\n", mode, k); return 1; }
			if (!strcmp(mode, "machxc")) run_series("machxc", n, ms, s_machc, &m, 3);
			else run_series("xsend", n, ms, s_xsend, &m, 5);
		} else if (!strcmp(mode, "trap")) {
			semaphore_t s; semaphore_create(mach_task_self(), &s, SYNC_POLICY_FIFO, 0);
			run_series("trap", n, ms, s_trap, (void*)(uintptr_t)s, 5);
		} else if (!strcmp(mode, "machool")) {
			// machool N MS [QS RS]: request / reply out-of-line sizes (default 64 / 256 bytes, as a configget)
			if (argc > 4) ool_qs = strtoul(argv[4], NULL, 0);
			if (argc > 5) ool_rs = strtoul(argv[5], NULL, 0);
			machctx m = { MACH_PORT_NULL, mkport() };
			need_peer();
			kern_return_t k = peer.pid ? (m.dst = peer.mach, 0) : bootstrap_look_up(bootstrap_port, SVC ".mach", &m.dst);
			if (k) { printf("machool: look-up failed %d (job not loaded?)\n", k); return 1; }
			run_series("machool", n, ms, s_mach_ool, &m, 3);
		} else if (!strcmp(mode, "xpc")) {
			need_peer();
			xpc_connection_t c = xconn();
			run_series("xpc", n, ms, s_xpc, (__bridge void*)c, 3);
		} else if (!strcmp(mode, "connect")) {
			need_peer();
			run_series("connect", n, ms, s_connect, NULL, 1);
		} else if (!strcmp(mode, "spawn")) {
			run_series("spawn", n, ms, s_spawn, NULL, 1);
		} else if (!strcmp(mode, "ondemand")) {
			// end a running server first
			if (bootstrap_look_up(bootstrap_port, SVC ".xpc", &(mach_port_t){0})) { printf("ondemand unavailable (no launchd job)\n"); return 0; }
			xpc_connection_t x = xconn_launchd(); double a, b, d; xpc_rt(x, OP_EXIT, &a, &b, &d); xpc_connection_cancel(x);
			if (ms < 1100) ms = 1100;
			run_series("ondemand", n, ms, s_ondemand, NULL, 0);
		} else if (!strcmp(mode, "nsxpc")) {
			need_peer();
			NSXPCConnection* c;
			if (peer.pid) {
				NSXPCListenerEndpoint* e = [NSXPCListenerEndpoint new];
				[e setValue:xpc_endpoint_create_mach_port_4sim(peer.ns) forKey:@"_endpoint"];
				c = [[NSXPCConnection alloc] initWithListenerEndpoint:e];
			} else
				c = ((id (*)(id, SEL, id, NSUInteger))objc_msgSend)([NSXPCConnection alloc], @selector(initWithMachServiceName:options:), @SVC ".ns", 0);
			c.remoteObjectInterface = [NSXPCInterface interfaceWithProtocol:@protocol(IPCLatPing)];
			[c resume];
			id p = [c synchronousRemoteObjectProxyWithErrorHandler:^(NSError* e) { fprintf(stderr, "nsxpc: %s\n", e.description.UTF8String); }];
			run_series("nsxpc", n, ms, s_nsxpc, (__bridge void*)p, 3);
			[c invalidate];
		} else if (!strcmp(mode, "send")) {
			mach_port_t p = mkport();
			pthread_t t; pthread_create(&t, NULL, drain_thread, (void*)(uintptr_t)p);
			run_series("send", n, ms, s_send, (void*)(uintptr_t)p, 5);
		} else if (!strcmp(mode, "qlimit")) {
			queued(0); queued(MACH_PORT_QLIMIT_LARGE); queued(MACH_PORT_QLIMIT_MAX);
		} else if (!strcmp(mode, "oslog")) {
			run_series(getenv("OS_ACTIVITY_DT_MODE") ? "oslog-dtmode" : "oslog", n, ms, s_oslog, NULL, 5);
		} else if (!strcmp(mode, "localtime")) {
			run_series("localtime", n, ms, s_localtime, NULL, 5);
		} else if (!strcmp(mode, "notifycheck")) {
			run_series("notifycheck", n, ms, s_notifycheck, NULL, 5);
		} else if (!strcmp(mode, "sys")) {
			return sysprobe(n, ms);
		} else {
			fprintf(stderr, "usage: ipclat serve | trap|mach|machx|machxc|machool|xsend|xpc|nsxpc|connect|spawn|ondemand|send|qlimit|oslog|localtime|notifycheck|sys [N] [MS]\n");
			return 2;
		}
	}
	return 0;
}
