// x86Sim: a paired iPhone and Apple Watch (x86sim pair / pair_activate / unpair, as simctl's): what CoreSimulator does
// for a pair on a Mac, for one device of it.
//
// On a Mac (CoreSimulator 1174.21, iOS 27.2 + watchOS 27.2, seen there): `simctl pair` only writes the pair into
// device_set.plist (DevicePairs: companion, gizmo, active). Each boot of the pair, CoreSimulatorService
//  - puts the peer device's com.apple.IDSSimRPC.local send right (ids_simd's MIG port) into this device's bootstrap as
//    com.apple.IDSSimRPC.remote.<peer UDID>: both launchd_sims run on the Mac's one kernel, so the port crosses as is;
//  - asks this device's CoreSimulatorBridge (Xcode's, over com.apple.CoreSimulator.host_support) for
//    ids_relay_remove_unpaired(host's pairs), ids_relay_connect(peer), then ids_relay_set_active(peer). The bridge calls
//    IDSSimulatorLocalPairingTransportConnect(peer) (IDSSimulatorSupport.framework -> ids_simd, which looks the remote
//    name up in its own bootstrap) and NanoRegistry's simulator pairing: pairWithSimulator: the first time,
//    switchToSimulator: later (nanoregistryd then makes the peer ids_simd's active paired device), unpairWithSimulator:
//    for a device the host no longer pairs with this one.
// From then on IDS traffic between the two (NanoRegistry's sync, WatchConnectivity's messages, ...) is ids_simd to
// ids_simd: MIG routines 1000 (payload out, retcode back) and 1001 (payload out, payload back) on the peer's port,
// each a complex message with one out-of-line payload (ids_simd's obj_to_wire plist).
//
// Here each device is its own Darling container: no Mach right can reach the other one. This simulator job
// (x86sim-ctl boot: com.x86sim.pairsimhost, RunAtLoad, only on a paired iPhone / watch) holds
// com.apple.IDSSimRPC.remote.<peer UDID> itself (MachServices) and carries each message on it to the peer device's
// pairsimhost over a Unix socket (Linux $XDG_RUNTIME_DIR/x86sim-pair/<UDID>.sock, the container's
// /var/run/x86sim-pair.sock and /var/run/x86sim-pair-peer.sock), which sends it to its own ids_simd's
// com.apple.IDSSimRPC.local and returns the reply the same way. And it makes the bridge's calls: connect + set active
// when the peer answers (both booted: "connected"), disconnect when it goes away.
//
// Env: PAIRSIM_PEER (the peer's UDID), PAIRSIM_SOCK / PAIRSIM_PEER_SOCK (the two sockets), PAIRSIM_ACTIVE (0: an
// inactive pair: only the transport, as Apple's). PAIRSIM_PEER empty: only remove_unpaired (after x86sim unpair).
//
// Wire between the two (stream, little endian): frame = u32 length (of what follows), u32 kind, body.
//   kind 1 HELLO  body: the sender's UDID (36 bytes)
//   kind 2 MSG    body: u32 seq, u32 msgh_bits (complex or not), u32 msgh_id, u32 ndesc, ndesc x u32 OOL sizes,
//                 u32 inline length, inline bytes (the message after its descriptors), the OOL bytes in order
//   kind 3 REPLY  body: as MSG (the reply), seq = the request's; kind 4 NOREPLY: u32 seq, i32 error
#import <Foundation/Foundation.h>
#import <objc/message.h>
#include <mach/mach.h>
#include <dlfcn.h>
#include <pthread.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <errno.h>
#include <signal.h>

// the simulator SDKs have no servers/bootstrap.h, and the watchOS one marks the Mach message calls unavailable: libSystem
// has them all (ids_simd calls the same)
extern mach_port_t bootstrap_port;
extern kern_return_t bootstrap_check_in(mach_port_t, const char*, mach_port_t*);
extern kern_return_t bootstrap_look_up(mach_port_t, const char*, mach_port_t*);
extern mach_msg_return_t ps_mach_msg(mach_msg_header_t*, mach_msg_option_t, mach_msg_size_t, mach_msg_size_t, mach_port_name_t,
                                     mach_msg_timeout_t, mach_port_name_t) __asm__("_mach_msg");
extern void ps_mach_msg_destroy(mach_msg_header_t*) __asm__("_mach_msg_destroy");
#define mach_msg ps_mach_msg
#define mach_msg_destroy ps_mach_msg_destroy

#define LOG(fmt, ...) do { fprintf(stderr, "pairsimhost: " fmt "\n", ##__VA_ARGS__); } while (0)
#define LOCAL_SERVICE "com.apple.IDSSimRPC.local"
#define REMOTE_PREFIX "com.apple.IDSSimRPC.remote."
enum { K_HELLO = 1, K_MSG = 2, K_REPLY = 3, K_NOREPLY = 4 };

// NanoRegistry's NRDevice (a private framework, looked up at run time)
@interface NSObject (NRDevice)
- (id)valueForProperty:(NSString*)key;
@end

static const char* env(const char* k) { const char* v = getenv(k); return v && *v ? v : NULL; }
static NSString *peerUDID, *selfUDID;

// ---- framing ----

static int writeall(int fd, const void* p, size_t n)
{
	const char* c = p;
	while (n) {
		ssize_t w = write(fd, c, n);
		if (w < 0 && errno == EINTR) continue;
		if (w <= 0) return -1;
		c += w; n -= (size_t)w;
	}
	return 0;
}

static int readall(int fd, void* p, size_t n)
{
	char* c = p;
	while (n) {
		ssize_t r = read(fd, c, n);
		if (r < 0 && errno == EINTR) continue;
		if (r <= 0) return -1;
		c += r; n -= (size_t)r;
	}
	return 0;
}

static int send_frame(int fd, uint32_t kind, NSData* body)
{
	uint32_t h[2] = { (uint32_t)body.length + 4, kind };
	NSMutableData* d = [NSMutableData dataWithBytes:h length:sizeof h];
	[d appendData:body];
	return writeall(fd, d.bytes, d.length);
}

// a frame, or nil at EOF / error; *kind its kind
static NSData* read_frame(int fd, uint32_t* kind)
{
	uint32_t len;
	if (readall(fd, &len, 4) || len < 4 || len > (256u << 20)) return nil;
	if (readall(fd, kind, 4)) return nil;
	NSMutableData* d = [NSMutableData dataWithLength:len - 4];
	if (len > 4 && readall(fd, d.mutableBytes, len - 4)) return nil;
	return d;
}

// ---- Mach messages <-> bytes ----

// A received message (header + body) as a MSG body after seq. Only out-of-line memory descriptors (ids_simd's
// routines have exactly one); a port descriptor cannot cross to the other device: NO.
static BOOL msg_to_bytes(mach_msg_header_t* m, NSMutableData* out)
{
	if (!m || m->msgh_size < sizeof(*m)) return NO;
	uint32_t bits = m->msgh_bits & MACH_MSGH_BITS_COMPLEX, id = (uint32_t)m->msgh_id, nd = 0;
	char* p = (char*)(m + 1);
	char* end = (char*)m + m->msgh_size;
	NSMutableArray* ools = [NSMutableArray array];
	if (bits) {
		if ((size_t)(end - p) < sizeof(mach_msg_body_t)) return NO;
		nd = ((mach_msg_body_t*)p)->msgh_descriptor_count;
		p += sizeof(mach_msg_body_t);
		if (nd > 16 || (size_t)(end - p) < (size_t)nd * sizeof(mach_msg_ool_descriptor_t)) return NO;
		for (uint32_t i = 0; i < nd; i++) {
			mach_msg_ool_descriptor_t* o = (mach_msg_ool_descriptor_t*)p;
			if (o->type != MACH_MSG_OOL_DESCRIPTOR && o->type != MACH_MSG_OOL_VOLATILE_DESCRIPTOR) {
				LOG("message %d has a descriptor of type %d: not carried", m->msgh_id, o->type);
				return NO;
			}
			if (o->size && !o->address) return NO;
			[ools addObject:o->size ? [NSData dataWithBytes:o->address length:o->size] : [NSData data]];
			p += sizeof *o;
		}
	}
	if (p > end) return NO;
	[out appendBytes:&bits length:4];
	[out appendBytes:&id length:4];
	[out appendBytes:&nd length:4];
	for (NSData* o in ools) { uint32_t s = (uint32_t)o.length; [out appendBytes:&s length:4]; }
	uint32_t il = (uint32_t)(end - p);
	[out appendBytes:&il length:4];
	[out appendBytes:p length:il];
	for (NSData* o in ools) [out appendData:o];
	return YES;
}

// the OOL memory a received message carries (the receiver owns it)
static void free_ool(mach_msg_header_t* m)
{
	if (!m || !(m->msgh_bits & MACH_MSGH_BITS_COMPLEX) || m->msgh_size < sizeof(*m) + sizeof(mach_msg_body_t)) return;
	mach_msg_body_t* b = (mach_msg_body_t*)(m + 1);
	mach_msg_ool_descriptor_t* o = (mach_msg_ool_descriptor_t*)(b + 1);
	size_t max_nd = (m->msgh_size - sizeof(*m) - sizeof(mach_msg_body_t)) / sizeof(mach_msg_ool_descriptor_t);
	uint32_t nd = b->msgh_descriptor_count < max_nd ? b->msgh_descriptor_count : (uint32_t)max_nd;
	for (uint32_t i = 0; i < nd; i++, o++)
		if ((o->type == MACH_MSG_OOL_DESCRIPTOR || o->type == MACH_MSG_OOL_VOLATILE_DESCRIPTOR) && o->address && o->size)
			vm_deallocate(mach_task_self(), (vm_address_t)o->address, o->size);
}

// bytes (a MSG body after seq) -> a message in buf (OOL copied into fresh pages the send moves); its size, 0 if bad
static mach_msg_size_t bytes_to_msg(const uint8_t* b, size_t n, mach_msg_header_t* m, size_t cap)
{
	const uint8_t* e = b + n;
#define GET32(v) do { if ((size_t)(e - b) < 4) return 0; memcpy(&(v), b, 4); b += 4; } while (0)
	uint32_t bits, id, nd, il;
	GET32(bits); GET32(id); GET32(nd);
	if (nd > 16) return 0;
	uint32_t sz[16];
	for (uint32_t i = 0; i < nd; i++) GET32(sz[i]);
	GET32(il);
	if ((size_t)(e - b) < (size_t)il) return 0;
	const uint8_t* inl = b; b += il;
	size_t hdr_bytes = sizeof *m + (bits ? sizeof(mach_msg_body_t) + (size_t)nd * sizeof(mach_msg_ool_descriptor_t) : 0);
	if (hdr_bytes > cap || (size_t)il > cap - hdr_bytes) return 0;
	size_t total = hdr_bytes + (size_t)il;
	memset(m, 0, sizeof *m);
	m->msgh_bits = bits ? MACH_MSGH_BITS_COMPLEX : 0;
	m->msgh_id = (mach_msg_id_t)id;
	char* p = (char*)(m + 1);
	if (bits) {
		mach_msg_body_t* body = (mach_msg_body_t*)p;
		body->msgh_descriptor_count = nd;
		p += sizeof(mach_msg_body_t);
		mach_msg_ool_descriptor_t* first_o = (mach_msg_ool_descriptor_t*)p;
		for (uint32_t i = 0; i < nd; i++) {
			if ((size_t)(e - b) < (size_t)sz[i]) {
				for (uint32_t j = 0; j < i; j++)
					if (first_o[j].address && first_o[j].size)
						vm_deallocate(mach_task_self(), (vm_address_t)first_o[j].address, first_o[j].size);
				return 0;
			}
			mach_msg_ool_descriptor_t* o = &first_o[i];
			vm_address_t a = 0;
			if (sz[i] && vm_allocate(mach_task_self(), &a, sz[i], VM_FLAGS_ANYWHERE) != KERN_SUCCESS) {
				for (uint32_t j = 0; j < i; j++)
					if (first_o[j].address && first_o[j].size)
						vm_deallocate(mach_task_self(), (vm_address_t)first_o[j].address, first_o[j].size);
				return 0;
			}
			if (sz[i]) memcpy((void*)a, b, sz[i]);
			b += sz[i];
			o->address = (void*)a; o->size = sz[i]; o->deallocate = TRUE; o->copy = MACH_MSG_VIRTUAL_COPY;
			o->type = MACH_MSG_OOL_DESCRIPTOR;
			p += sizeof *o;
		}
	}
	memcpy(p, inl, il);
	m->msgh_size = (mach_msg_size_t)total;
	return m->msgh_size;
#undef GET32
}

// ---- the peer connection (this device's requests out, their replies back) ----

static pthread_mutex_t peerLock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t peerWriteLock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t peerCond = PTHREAD_COND_INITIALIZER;
static int peerFd = -1;
static uint32_t seqNext = 1;
// replies by seq, filled by the reader thread (only for in-flight seqs in waiters)
static NSMutableDictionary<NSNumber*, NSData*>* replies;
static NSMutableSet<NSNumber*>* waitingSeqs;

static void peer_dropped(int fd)
{
	pthread_mutex_lock(&peerLock);
	if (peerFd == fd) {
		peerFd = -1;
		[replies removeAllObjects];
		[waitingSeqs removeAllObjects];
		pthread_cond_broadcast(&peerCond);
	}
	pthread_mutex_unlock(&peerLock);
	shutdown(fd, SHUT_RDWR);
	// Acquire peerWriteLock before closing fd so no concurrent peer_call writes to a reused FD.
	pthread_mutex_lock(&peerWriteLock);
	close(fd);
	pthread_mutex_unlock(&peerWriteLock);
}

// a request to the peer and its reply body (kind REPLY: the message bytes after seq), nil when it could not be
// delivered; *err the peer's error for a NOREPLY
static NSData* peer_call(NSData* msgBytes, int32_t* err)
{
	pthread_mutex_lock(&peerLock);
	int fd = peerFd;
	uint32_t seq = seqNext++;
	if (fd >= 0) [waitingSeqs addObject:@(seq)];
	pthread_mutex_unlock(&peerLock);
	if (fd < 0) { *err = MACH_SEND_INVALID_DEST; return nil; }
	NSMutableData* body = [NSMutableData dataWithBytes:&seq length:4];
	[body appendData:msgBytes];
	// Serialize writes under dedicated peerWriteLock so full-duplex writeall() never blocks outbound_reader on peerLock.
	pthread_mutex_lock(&peerWriteLock);
	pthread_mutex_lock(&peerLock);
	int curFd = peerFd;
	pthread_mutex_unlock(&peerLock);
	int bad = (curFd != fd) || send_frame(fd, K_MSG, body);
	pthread_mutex_unlock(&peerWriteLock);
	if (bad) {
		pthread_mutex_lock(&peerLock);
		[waitingSeqs removeObject:@(seq)];
		[replies removeObjectForKey:@(seq)];
		pthread_mutex_unlock(&peerLock);
		*err = MACH_SEND_INVALID_DEST;
		return nil;
	}
	NSData* r = nil;
	struct timespec until;
	clock_gettime(CLOCK_REALTIME, &until);
	until.tv_sec += 60;
	pthread_mutex_lock(&peerLock);
	while (!(r = replies[@(seq)]) && peerFd == fd)
		if (pthread_cond_timedwait(&peerCond, &peerLock, &until) == ETIMEDOUT) break;
	[waitingSeqs removeObject:@(seq)];
	[replies removeObjectForKey:@(seq)];
	pthread_mutex_unlock(&peerLock);
	if (!r) { *err = MACH_RCV_TIMED_OUT; return nil; }
	int32_t e = 0;
	if (r.length >= 4) memcpy(&e, r.bytes, 4);
	*err = e;
	return r.length > 4 ? [r subdataWithRange:NSMakeRange(4, r.length - 4)] : nil;
}

// ---- the remote port: ids_simd's messages for the peer ----

static void* remote_server(void* arg)
{
	mach_port_t port = (mach_port_t)(uintptr_t)arg;
	size_t cap = 1 << 16;
	mach_msg_header_t* m = malloc(cap);
	size_t out_cap = 1 << 20;
	uint8_t* out = malloc(out_cap);
	for (;;) @autoreleasepool {
		kern_return_t kr = mach_msg(m, MACH_RCV_MSG | MACH_RCV_LARGE, 0, (mach_msg_size_t)cap, port, 0, MACH_PORT_NULL);
		if (kr == MACH_RCV_TOO_LARGE) {
			cap = m->msgh_size + 1024;
			m = realloc(m, cap);
			continue;
		}
		if (kr != KERN_SUCCESS) { LOG("receive on the remote port: %x", kr); sleep(1); continue; }
		mach_port_t reply = m->msgh_remote_port;
		mach_msg_type_name_t rt = MACH_MSGH_BITS_REMOTE(m->msgh_bits);
		NSMutableData* bytes = [NSMutableData data];
		BOOL ok = msg_to_bytes(m, bytes);
		free_ool(m);
		if (m->msgh_voucher_port) mach_port_deallocate(mach_task_self(), m->msgh_voucher_port);
		int32_t err = 0;
		NSData* r = ok ? peer_call(bytes, &err) : nil;
		if (!reply) continue;
		if (r && r.length + 1024 > out_cap) {
			size_t ncap = r.length + 4096;
			uint8_t* grown = realloc(out, ncap);
			if (grown) { out = grown; out_cap = ncap; }
		}
		mig_reply_error_t fallback_err;
		mach_msg_header_t* rm = out ? (mach_msg_header_t*)out : &fallback_err.Head;
		mach_msg_size_t rs = (r && out) ? bytes_to_msg(r.bytes, r.length, rm, out_cap) : 0;
		if (!rs) {
			// a MIG error reply (mig_reply_error_t): the client's routine returns err, as when the remote end is gone
			mig_reply_error_t* e = out ? (mig_reply_error_t*)out : &fallback_err;
			rm = &e->Head;
			memset(e, 0, sizeof *e);
			e->Head.msgh_id = m->msgh_id + 100;
			e->Head.msgh_size = sizeof *e;
			e->NDR = NDR_record;
			e->RetCode = err ? err : MIG_SERVER_DIED;
			rs = sizeof *e;
		}
		rm->msgh_bits |= MACH_MSGH_BITS(rt == MACH_MSG_TYPE_PORT_SEND_ONCE ? MACH_MSG_TYPE_MOVE_SEND_ONCE : MACH_MSG_TYPE_MOVE_SEND, 0);
		rm->msgh_remote_port = reply;
		rm->msgh_local_port = MACH_PORT_NULL;
		kr = mach_msg(rm, MACH_SEND_MSG, rs, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
		if (kr != KERN_SUCCESS) {
			LOG("reply to %d: %x", m->msgh_id, kr);
			mach_msg_destroy(rm);
		}
	}
	free(out);
	free(m);
	return NULL;
}

// ---- the peer's messages for this device's ids_simd ----

static mach_port_t local_port(BOOL again)
{
	static mach_port_t p;
	static pthread_mutex_t l = PTHREAD_MUTEX_INITIALIZER;
	pthread_mutex_lock(&l);
	if (again && p) { mach_port_deallocate(mach_task_self(), p); p = 0; }
	if (!p) {
		kern_return_t kr = bootstrap_look_up(bootstrap_port, LOCAL_SERVICE, &p);
		if (kr) { LOG("look up %s: %d", LOCAL_SERVICE, kr); p = 0; }
	}
	mach_port_t r = p;
	pthread_mutex_unlock(&l);
	return r;
}

// one request from the peer, delivered here; the reply's frame
static void deliver(int fd, NSData* body, pthread_mutex_t* wl)
{
	uint32_t seq;
	memcpy(&seq, body.bytes, 4);
	uint8_t* buf = malloc(1 << 20);
	mach_msg_header_t* m = (mach_msg_header_t*)buf;
	int32_t err = 0;
	NSMutableData* out = [NSMutableData dataWithBytes:&seq length:4];
	mach_port_t rp = MACH_PORT_NULL;
	mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &rp);
	for (int attempt = 0; attempt < 2; attempt++) {
		mach_msg_size_t sz = bytes_to_msg((const uint8_t*)body.bytes + 4, body.length - 4, m, 1 << 20);
		if (!sz) { err = MIG_BAD_ARGUMENTS; break; }
		mach_port_t dest = local_port(attempt > 0);
		if (!dest) { free_ool(m); err = MACH_SEND_INVALID_DEST; break; }
		m->msgh_bits |= MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
		m->msgh_remote_port = dest;
		m->msgh_local_port = rp;
		kern_return_t kr = mach_msg(m, MACH_SEND_MSG | MACH_RCV_MSG | MACH_RCV_LARGE | MACH_SEND_TIMEOUT | MACH_RCV_TIMEOUT,
		                            sz, 1 << 20, rp, 60000, MACH_PORT_NULL);
		// a failed send leaves the message ours: only its OOL pages to free (the header's rights were never moved)
		if (kr == MACH_SEND_INVALID_DEST) { free_ool(m); err = kr; continue; }  // ids_simd restarted: look it up again
		if (kr != KERN_SUCCESS) {
			if ((kr & ~0xff) == 0x10000000) free_ool(m);  // MACH_SEND_*: not sent
			err = kr;
			break;
		}
		NSMutableData* rb = [NSMutableData data];
		if (msg_to_bytes(m, rb)) {
			int32_t z = 0;
			[out appendBytes:&z length:4];
			[out appendData:rb];
			err = 0;
		} else
			err = MIG_TYPE_ERROR;
		free_ool(m);
		if (m->msgh_voucher_port) mach_port_deallocate(mach_task_self(), m->msgh_voucher_port);
		break;
	}
	mach_port_mod_refs(mach_task_self(), rp, MACH_PORT_RIGHT_RECEIVE, -1);
	free(buf);
	if (err) {
		LOG("delivery of a message from the peer: %x", err);
		out = [NSMutableData dataWithBytes:&seq length:4];
		[out appendBytes:&err length:4];
	}
	pthread_mutex_lock(wl);
	send_frame(fd, err ? K_NOREPLY : K_REPLY, out);
	pthread_mutex_unlock(wl);
}

// a connection the peer opened: its requests
static void* inbound(void* arg)
{
	int fd = (int)(intptr_t)arg;
	// replies go out from the delivery blocks, one frame at a time; dispatch_group_t guarantees
	// fd and wl outlive every in-flight deliver() (up to 120 s) without a hardcoded 70 s timer UAF.
	pthread_mutex_t* wl = malloc(sizeof *wl);
	pthread_mutex_init(wl, NULL);
	dispatch_group_t grp = dispatch_group_create();
	uint32_t kind;
	NSData* f;
	while ((f = read_frame(fd, &kind))) @autoreleasepool {
		if (kind == K_HELLO) {
			NSString* who = [[NSString alloc] initWithData:f encoding:NSUTF8StringEncoding];
			LOG("peer %s connected", who.UTF8String);
		} else if (kind == K_MSG && f.length >= 4) {
			NSData* body = f;
			dispatch_group_enter(grp);
			dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
				@autoreleasepool { deliver(fd, body, wl); }
				dispatch_group_leave(grp);
			});
		}
	}
	shutdown(fd, SHUT_RDWR);
	dispatch_group_notify(grp, dispatch_get_global_queue(0, 0), ^{
		close(fd);
		pthread_mutex_destroy(wl);
		free(wl);
	});
	return NULL;
}

static void* listener(void* arg)
{
	int s = (int)(intptr_t)arg;
	for (;;) {
		// Darling's accept() crashes with a NULL address buffer.
		struct sockaddr_un peer;
		socklen_t plen = sizeof(peer);
		int c = accept(s, (struct sockaddr*)&peer, &plen);
		if (c < 0) { if (errno != EINTR) sleep(1); continue; }
		pthread_t t;
		if (pthread_create(&t, NULL, inbound, (void*)(intptr_t)c) == 0) pthread_detach(t);
		else close(c);
	}
	return NULL;
}

// the peer's replies on this device's connection
static void* outbound_reader(void* arg)
{
	int fd = (int)(intptr_t)arg;
	uint32_t kind;
	NSData* f;
	while ((f = read_frame(fd, &kind))) @autoreleasepool {
		if ((kind != K_REPLY && kind != K_NOREPLY) || f.length < 8) continue;
		uint32_t seq;
		memcpy(&seq, f.bytes, 4);
		NSData* rest = [f subdataWithRange:NSMakeRange(4, f.length - 4)];
		// REPLY: seq, i32 0, message bytes; NOREPLY: seq, i32 error
		pthread_mutex_lock(&peerLock);
		if ([waitingSeqs containsObject:@(seq)]) {
			replies[@(seq)] = rest;
			pthread_cond_broadcast(&peerCond);
		}
		pthread_mutex_unlock(&peerLock);
	}
	peer_dropped(fd);
	return NULL;
}

// ---- the bridge's pairing calls ----

typedef void (^Completion)(NSError*);
static void (*idsConnect)(NSUUID*, Completion, dispatch_queue_t);
static void (*idsDisconnect)(NSUUID*, Completion, dispatch_queue_t);

static NSError* wait_call_for(void (^call)(Completion), int secs)
{
	dispatch_semaphore_t s = dispatch_semaphore_create(0);
	__block NSError* e = nil;
	call(^(NSError* err) { e = err; dispatch_semaphore_signal(s); });
	if (dispatch_semaphore_wait(s, dispatch_time(DISPATCH_TIME_NOW, (int64_t)secs * NSEC_PER_SEC)))
		return [NSError errorWithDomain:NSPOSIXErrorDomain code:ETIMEDOUT userInfo:nil];
	return e;
}

static NSError* wait_call(void (^call)(Completion)) { return wait_call_for(call, 60); }

static id registry(void)
{
	Class c = NSClassFromString(@"NRPairedDeviceRegistry");
	return c ? [c performSelector:@selector(sharedInstance)] : nil;
}

static NSString* pairingIDKey(void)
{
	NSString* __unsafe_unretained* k = (NSString* __unsafe_unretained*)dlsym(RTLD_DEFAULT, "NRDevicePropertyPairingID");
	return k ? *k : @"pairingID";
}

static NSArray* paired_ids(id reg)
{
	NSMutableArray* r = [NSMutableArray array];
	for (id dev in [reg performSelector:@selector(getPairedDevices)]) {
		id u = [dev valueForProperty:pairingIDKey()];
		if (u) [r addObject:u];
	}
	return r;
}

// a NanoRegistry simulator call; done(): whether the registry already shows its effect. nanoregistryd often answers
// only after its sync with the peer (minutes under the translator, never while the peer is off), where the change
// itself is made at once: so the wait ends as soon as the registry shows it (polled every 2 s), up to 5 min.
static NSError* nr_call(SEL sel, id reg, NSUUID* u, BOOL (^done)(void))
{
	dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0);
	dispatch_semaphore_t s = dispatch_semaphore_create(0);
	__block NSError* e = nil;
	((void (*)(id, SEL, NSUUID*, dispatch_queue_t, Completion))objc_msgSend)(reg, sel, u, q, ^(NSError* err) {
		e = err; dispatch_semaphore_signal(s);
	});
	for (int i = 0; i < 150; i++) {
		if (!dispatch_semaphore_wait(s, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC))) return e;
		if (done()) return nil;
	}
	return [NSError errorWithDomain:NSPOSIXErrorDomain code:ETIMEDOUT userInfo:nil];
}

// ids_relay_remove_unpaired: NanoRegistry's simulator pairings other than this pair's peer; NO if one failed
static BOOL remove_unpaired(void)
{
	id reg = registry();
	if (!reg) { LOG("no NanoRegistry"); return NO; }
	NSUUID* peer = peerUDID ? [[NSUUID alloc] initWithUUIDString:peerUDID] : nil;
	NSArray* sim = paired_ids(reg);
	NSMutableArray* gone = [NSMutableArray array];
	for (NSUUID* u in sim)
		if (![u isEqual:peer]) [gone addObject:u];
	LOG("remove unpaired: host %s, sim %s, unpair %s", peerUDID.UTF8String ?: "-", sim.description.UTF8String, gone.description.UTF8String);
	BOOL ok = YES;
	for (NSUUID* u in gone) {
		NSError* e = nr_call(NSSelectorFromString(@"unpairWithSimulator:withQueue:withCompletion:"), reg, u,
		                     ^BOOL { return ![paired_ids(reg) containsObject:u]; });
		if (e) { LOG("unpair %s: %s", u.UUIDString.UTF8String, e.description.UTF8String); ok = NO; }
	}
	return ok;
}

// ids_relay_connect + ids_relay_set_active for the peer
static void connect_and_activate(BOOL active)
{
	NSUUID* peer = [[NSUUID alloc] initWithUUIDString:peerUDID];
	dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0);
	NSError* e = wait_call(^(Completion k) { idsConnect(peer, k, q); });
	LOG("connect to remote %s: %s", peerUDID.UTF8String, e ? e.description.UTF8String : "ok");
	if (!active) return;
	id reg = registry();
	id act = [reg performSelector:@selector(getActivePairedDevice)];
	if ([[act valueForProperty:pairingIDKey()] isEqual:peer]) { LOG("%s is the active pair", peerUDID.UTF8String); return; }
	BOOL before = [paired_ids(reg) containsObject:peer];
	LOG("%s %s", peerUDID.UTF8String, before ? "has previously paired: switching" : "has not previously paired: pairing");
	e = nr_call(NSSelectorFromString(before ? @"switchToSimulator:withQueue:withCompletion:" : @"pairWithSimulator:withQueue:withCompletion:"), reg, peer,
	            ^BOOL { return [[[reg performSelector:@selector(getActivePairedDevice)] valueForProperty:pairingIDKey()] isEqual:peer]; });
	LOG("make %s the active pair: %s", peerUDID.UTF8String, e ? e.description.UTF8String : "ok");
}

static int unix_socket(const char* path, BOOL listen_)
{
	struct sockaddr_un a = { .sun_family = AF_UNIX };
	if (strlen(path) >= sizeof a.sun_path) return -1;
	strcpy(a.sun_path, path);
	int s = socket(AF_UNIX, SOCK_STREAM, 0);
	if (s < 0) return -1;
	if (listen_) {
		unlink(path);
		if (bind(s, (struct sockaddr*)&a, sizeof a) || listen(s, 8)) { LOG("listen on %s: %s", path, strerror(errno)); close(s); return -1; }
	} else if (connect(s, (struct sockaddr*)&a, sizeof a)) {
		close(s);
		return -1;
	}
	return s;
}

int main(void)
{
	@autoreleasepool {
		signal(SIGPIPE, SIG_IGN);
		setvbuf(stderr, NULL, _IOLBF, 0);
		replies = [NSMutableDictionary dictionary];
		waitingSeqs = [NSMutableSet set];
		peerUDID = env("PAIRSIM_PEER") ? @(env("PAIRSIM_PEER")) : nil;
		selfUDID = env("SIMULATOR_UDID") ? @(env("SIMULATOR_UDID")) : @"";
		BOOL active = !env("PAIRSIM_ACTIVE") || strcmp(env("PAIRSIM_ACTIVE"), "0") != 0;
		void* ids = dlopen("/System/Library/PrivateFrameworks/IDSSimulatorSupport.framework/IDSSimulatorSupport", RTLD_NOW);
		dlopen("/System/Library/PrivateFrameworks/NanoRegistry.framework/NanoRegistry", RTLD_NOW);
		idsConnect = ids ? dlsym(ids, "IDSSimulatorLocalPairingTransportConnect") : NULL;
		idsDisconnect = ids ? dlsym(ids, "IDSSimulatorLocalPairingTransportDisconnect") : NULL;
		if (!idsConnect || !idsDisconnect) { LOG("no IDSSimulatorSupport: %s", dlerror()); return 1; }
		if (remove_unpaired() && env("PAIRSIM_CLEANUP"))
			unlink(env("PAIRSIM_CLEANUP"));  // the marker x86sim unpair leaves: done
		if (!peerUDID) return 0;
		LOG("device %s, peer %s%s", selfUDID.UTF8String, peerUDID.UTF8String, active ? "" : " (inactive pair)");

		mach_port_t rport = MACH_PORT_NULL;
		NSString* rname = [@REMOTE_PREFIX stringByAppendingString:peerUDID];
		kern_return_t kr = bootstrap_check_in(bootstrap_port, rname.UTF8String, &rport);
		if (kr) { LOG("check in %s: %d", rname.UTF8String, kr); return 1; }
		pthread_t t;
		pthread_create(&t, NULL, remote_server, (void*)(uintptr_t)rport);

		const char* sp = env("PAIRSIM_SOCK") ?: "/var/run/x86sim-pair.sock";
		const char* pp = env("PAIRSIM_PEER_SOCK") ?: "/var/run/x86sim-pair-peer.sock";
		int ls = unix_socket(sp, YES);
		if (ls < 0) return 1;
		pthread_create(&t, NULL, listener, (void*)(intptr_t)ls);

		// the peer: connect when it is up (the pair "connected"), disconnect when it goes
		for (;;) @autoreleasepool {
			int fd = unix_socket(pp, NO);
			if (fd < 0) { sleep(2); continue; }
			if (send_frame(fd, K_HELLO, [selfUDID dataUsingEncoding:NSUTF8StringEncoding])) { close(fd); sleep(2); continue; }
			pthread_mutex_lock(&peerLock);
			peerFd = fd;
			pthread_mutex_unlock(&peerLock);
			pthread_create(&t, NULL, outbound_reader, (void*)(intptr_t)fd);
			pthread_detach(t);
			LOG("peer %s is up", peerUDID.UTF8String);
			connect_and_activate(active);
			pthread_mutex_lock(&peerLock);
			while (peerFd == fd) pthread_cond_wait(&peerCond, &peerLock);
			pthread_mutex_unlock(&peerLock);
			LOG("peer %s went away", peerUDID.UTF8String);
			NSUUID* peer = [[NSUUID alloc] initWithUUIDString:peerUDID];
			NSError* e = wait_call(^(Completion k) { idsDisconnect(peer, k, dispatch_get_global_queue(0, 0)); });
			LOG("disconnect from remote %s: %s", peerUDID.UTF8String, e ? e.description.UTF8String : "ok");
			sleep(1);
		}
	}
}
