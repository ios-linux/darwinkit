// x86Sim simulator shim, injected into every simulator process (mksimdevice).
// Stands in for host services a Linux host does not provide:
//
// - System power: IORegisterForSystemPower needs IOPMrootDomain, which Darling's
//   iokitd lacks. Return a working registration whose notification port never fires
//   (the "machine" never sleeps). Interposition only reaches callers outside the dyld
//   shared cache (plugins, daemons' own code), which is where these calls come from.
#include <IOKit/IOKitLib.h>
#include <TargetConditionals.h>
#include <Block.h>
#include <CoreFoundation/CoreFoundation.h>
#include <bsm/audit.h>
#include <dispatch/dispatch.h>
#include <dlfcn.h>
#include <errno.h>
#include <execinfo.h>
#include <fcntl.h>
#include <mach-o/dyld.h>
#include <mach-o/getsect.h>
#include <mach/mach.h>
#include <objc/message.h>
#include <mach/mach_time.h>
#include <time.h>
#include <objc/runtime.h>
#include <os/log.h>
#include <pthread.h>
#include <pwd.h>
#include <sched.h>
#include <semaphore.h>
#include <sqlite3.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <libkern/OSByteOrder.h>
#include <libkern/OSCacheControl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>
#include <xpc/xpc.h>
#include "iosurfaced_shm.h"

#define DYLD_INTERPOSE(_replacement, _replacee) \
	__attribute__((used)) static struct { const void* replacement; const void* replacee; } _interpose_##_replacee \
	__attribute__((section("__DATA,__interpose"))) = { (const void*) (unsigned long) &_replacement, (const void*) (unsigned long) &_replacee };

typedef void (*IOServiceInterestCallback)(void* refcon, io_service_t service, uint32_t messageType, void* messageArgument);
extern io_connect_t IORegisterForSystemPower(void* refcon, IONotificationPortRef* thePortRef,
	IOServiceInterestCallback callback, io_object_t* notifier);
extern IOReturn IODeregisterForSystemPower(io_object_t* notifier);
extern IOReturn IOAllowPowerChange(io_connect_t kernelPort, intptr_t notificationID);

// x86Sim (Speed 24): the fake ports are dead names, and IOServiceClose / IOObjectRelease on them succeed here. They
// are MIG calls to the object's port; while this process held the receive right, nothing ever replied. iOS 27.2's
// NSURLSession closes its system-power connection with IOServiceClose when a session is invalidated, so geod's
// session queue blocked for good, and Maps waited for geod at launch (black screen, SpringBoard waiting on Maps).
static mach_port_t fake_ports[64];
static int fake_nports;
static mach_port_t fake_port(void)
{
	mach_port_t port = MACH_PORT_NULL;
	if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &port) == KERN_SUCCESS) {
		mach_port_insert_right(mach_task_self(), port, port, MACH_MSG_TYPE_MAKE_SEND);
		// a dead name: a MIG request on it (io_service_close, io_object_release, ... from code the interposers below
		// don't reach, inside the shared cache) fails at once instead of waiting for a reply nobody sends
		mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
	}
	int i = __atomic_fetch_add(&fake_nports, 1, __ATOMIC_RELAXED);
	if (i < 64)
		fake_ports[i] = port;
	return port;
}
static int is_fake_port(mach_port_t port)
{
	if (port == MACH_PORT_NULL)
		return 0;
	int n = __atomic_load_n(&fake_nports, __ATOMIC_RELAXED);
	for (int i = 0; i < n && i < 64; i++)
		if (fake_ports[i] == port)
			return 1;
	return 0;
}
static IOReturn shim_IOServiceClose(io_connect_t connect)
{
	return is_fake_port(connect) ? kIOReturnSuccess : IOServiceClose(connect);
}
DYLD_INTERPOSE(shim_IOServiceClose, IOServiceClose)
static kern_return_t shim_IOObjectRelease(io_object_t object)
{
	return is_fake_port(object) ? KERN_SUCCESS : IOObjectRelease(object);
}
DYLD_INTERPOSE(shim_IOObjectRelease, IOObjectRelease)

static io_connect_t shim_IORegisterForSystemPower(void* refcon, IONotificationPortRef* thePortRef,
	IOServiceInterestCallback callback, io_object_t* notifier)
{
	io_connect_t real = IORegisterForSystemPower(refcon, thePortRef, callback, notifier);
	if (real != MACH_PORT_NULL)
		return real;
	if (thePortRef)
		*thePortRef = IONotificationPortCreate(MACH_PORT_NULL);
	if (notifier)
		*notifier = fake_port();
	return fake_port();
}
DYLD_INTERPOSE(shim_IORegisterForSystemPower, IORegisterForSystemPower)

static IOReturn shim_IODeregisterForSystemPower(io_object_t* notifier) { return kIOReturnSuccess; }
DYLD_INTERPOSE(shim_IODeregisterForSystemPower, IODeregisterForSystemPower)

static IOReturn shim_IOAllowPowerChange(io_connect_t kernelPort, intptr_t id) { return kIOReturnSuccess; }
DYLD_INTERPOSE(shim_IOAllowPowerChange, IOAllowPowerChange)

// libsystem_sim_kernel's csops_audittoken serves entitlement blobs itself but fails a short
// buffer with ENOENT instead of ERANGE (Darling's csops syscall gets it right), so libxpc gives up on
// any client whose entitlements exceed its first 0x408-byte guess (lsd: containermanagerd
// then refuses it). Route those ops through csops; the audit token names the same pid.
// Platforms 1: the same libSystem symbol under another name (tvOS/watchOS headers mark syscall() unavailable)
extern int x86sim_syscall(int, ...) __asm("_syscall");
static int is_entitlements_op(unsigned int ops)
{
	return ops == 7 /* CS_OPS_ENTITLEMENTS_BLOB */ || ops == 16 /* CS_OPS_DER_ENTITLEMENTS_BLOB */;
}
extern int csops_audittoken(pid_t pid, unsigned int ops, void* useraddr, size_t usersize, audit_token_t* token);
static int shim_csops_audittoken(pid_t pid, unsigned int ops, void* useraddr, size_t usersize, audit_token_t* token)
{
	if (is_entitlements_op(ops))
	{
		// the raw syscall: csops() in the simulator is libsystem_sim_kernel's own version
		int r = x86sim_syscall(169 /* SYS_csops */, pid, ops, useraddr, usersize);
		if (getenv("X86SIM_SHIMLOG"))
		{
			char line[128];
			int n = snprintf(line, sizeof(line), "simshim: csops_audittoken(%d, %u, %zu) -> %d errno %d\n", pid, ops, usersize, r, r ? errno : 0);
			write(2, line, n);
		}
		return r;
	}
	return csops_audittoken(pid, ops, useraddr, usersize, token);
}
DYLD_INTERPOSE(shim_csops_audittoken, csops_audittoken)

// Same for plain csops() (Security's SecTask uses it): entitlement blobs via the syscall
extern int csops(pid_t pid, unsigned int ops, void* useraddr, size_t usersize);
static int shim_csops(pid_t pid, unsigned int ops, void* useraddr, size_t usersize)
{
	if (is_entitlements_op(ops))
		return x86sim_syscall(169 /* SYS_csops */, pid, ops, useraddr, usersize);
	return csops(pid, ops, useraddr, usersize);
}
DYLD_INTERPOSE(shim_csops, csops)

// #471: installd reads a bundle's entitlements via _sim_load_entitlements_blob, which only inspects
// __TEXT,__entitlements. Device builds and x86Sim/darwinkit simulator builds carry entitlements in
// LC_CODE_SIGNATURE (slot 5, magic 0xfade7171); fall back to that blob when the section is missing.
extern int _sim_load_entitlements_blob(const char* path, void* buf, size_t size) __attribute__((weak_import));
static int shim_signature_entitlements(const char* path, uint8_t* buf, size_t size)
{
	int fd = open(path, O_RDONLY), r = -2;
	uint32_t h[8], magic;
	uint64_t base = 0;
	uint8_t* cmds = NULL;
	if (fd < 0)
		return -2;
	if (pread(fd, &magic, 4, 0) != 4)
		goto out;
	if (magic == 0xbebafeca) { // fat (big-endian): first arch, matching real function
		if (pread(fd, h, 28, 0) != 28)
			goto out;
		base = OSSwapBigToHostInt32(h[4]);
	}
	if (pread(fd, h, 32, base) != 32 || h[0] != 0xfeedfacf || h[5] > (1 << 20))
		goto out;
	uint32_t ncmds = h[4], sizeofcmds = h[5], csoff = 0, cssize = 0;
	cmds = malloc(sizeofcmds);
	if (!cmds || pread(fd, cmds, sizeofcmds, base + 32) != (ssize_t) sizeofcmds)
		goto out;
	for (uint32_t i = 0, at = 0; i < ncmds && at + 8 <= sizeofcmds; i++) {
		uint32_t lc_cmd, lc_size;
		memcpy(&lc_cmd, cmds + at, 4);
		memcpy(&lc_size, cmds + at + 4, 4);
		if (lc_size < 8 || lc_size > sizeofcmds - at)
			break;
		if (lc_cmd == 0x1d /* LC_CODE_SIGNATURE */ && lc_size >= 16) {
			memcpy(&csoff, cmds + at + 8, 4);
			memcpy(&cssize, cmds + at + 12, 4);
			break;
		}
		at += lc_size;
	}
	uint32_t sb[3];
	if (cssize < 12 || pread(fd, sb, 12, base + csoff) != 12 || OSSwapBigToHostInt32(sb[0]) != 0xfade0cc0)
		goto out;
	uint32_t sb_len = OSSwapBigToHostInt32(sb[1]);
	if (sb_len < 12 || sb_len > cssize)
		goto out;
	uint32_t count = OSSwapBigToHostInt32(sb[2]);
	for (uint32_t i = 0; i < count && i < 64 && 12u + 8u * (i + 1u) <= sb_len; i++) {
		uint32_t ix[2], blob[2];
		if (pread(fd, ix, 8, base + csoff + 12 + 8 * i) != 8)
			goto out;
		if (OSSwapBigToHostInt32(ix[0]) != 5 /* CSSLOT_ENTITLEMENTS */)
			continue;
		uint32_t off = OSSwapBigToHostInt32(ix[1]);
		if (off > sb_len || sb_len - off < 8 || pread(fd, blob, 8, base + csoff + off) != 8 || OSSwapBigToHostInt32(blob[0]) != 0xfade7171)
			goto out;
		uint32_t len = OSSwapBigToHostInt32(blob[1]);
		if (len <= 8 || len > sb_len - off)
			goto out;
		if (size < len) {
			if (size >= 8)
				memcpy(buf, blob, 8);
			errno = ERANGE;
			r = -1;
		} else
			r = pread(fd, buf, len, base + csoff + off) == (ssize_t) len ? 0 : -2;
		break;
	}
out:
	free(cmds);
	close(fd);
	return r;
}
static int shim_sim_load_entitlements_blob(const char* path, void* buf, size_t size)
{
	if (!_sim_load_entitlements_blob)
		return (!path || !buf) ? -2 : shim_signature_entitlements(path, buf, size);
	int r = _sim_load_entitlements_blob(path, buf, size), e = errno;
	if (r != -2 || !path || !buf)
		return r;
	int s = shim_signature_entitlements(path, buf, size);
	if (s == -2)
		errno = e;
	return s == -2 ? r : s;
}
DYLD_INTERPOSE(shim_sim_load_entitlements_blob, _sim_load_entitlements_blob)

// #688: match Apple's simulator where getpwuid(getuid()) returns NULL (no NSFileOwnerAccountName).
static struct passwd* shim_getpwuid(uid_t uid)
{
	if (uid == getuid())
		return NULL;
	return getpwuid(uid);
}
DYLD_INTERPOSE(shim_getpwuid, getpwuid)
static int shim_getpwuid_r(uid_t uid, struct passwd* pw, char* buf, size_t len, struct passwd** result)
{
	if (uid == getuid()) {
		if (result)
			*result = NULL;
		return 0;
	}
	return getpwuid_r(uid, pw, buf, len, result);
}
DYLD_INTERPOSE(shim_getpwuid_r, getpwuid_r)

// Diagnostics: print every Objective-C exception's name and reason to stderr (os_log may be
// off), then throw it as usual
extern void objc_exception_throw(id exception) __attribute__((noreturn));
static void shim_print_cfstring(const char* label, CFStringRef s)
{
	char buf[1024] = "(null)";
	if (s)
		CFStringGetCString(s, buf, sizeof(buf), kCFStringEncodingUTF8);
	char line[1200];
	int n = snprintf(line, sizeof(line), "simshim: exception %s: %s\n", label, buf);
	write(2, line, n);
}
static void shim_objc_exception_throw(id exception) __attribute__((noreturn));
static void shim_objc_exception_throw(id exception)
{
	// any object can be thrown (CIBarcode throws an NSError and catches it itself): ask only what it answers, else
	// the hook's own "unrecognized selector" exception escapes the thrower's @catch and kills the app
	CFStringRef (*msg)(id, SEL) = (CFStringRef (*)(id, SEL)) objc_msgSend;
	SEL nameSel = sel_registerName("name"), reasonSel = sel_registerName("reason");
	Class cls = exception ? object_getClass(exception) : NULL;
	if (cls && class_respondsToSelector(cls, nameSel) && class_respondsToSelector(cls, reasonSel))
	{
		shim_print_cfstring("name", msg(exception, nameSel));
		shim_print_cfstring("reason", msg(exception, reasonSel));
	}
	else
	{
		char line[256];
		int n = snprintf(line, sizeof(line), "simshim: exception object of class %s\n", cls ? class_getName(cls) : "nil");
		write(2, line, n);
	}
	void* frames[48];
	int n = backtrace(frames, 48);
	for (int i = 0; i < n; i++)
	{
		Dl_info info;
		char line[512];
		int len;
		if (dladdr(frames[i], &info) && info.dli_fname)
			len = snprintf(line, sizeof(line), "simshim:   %p %s+%#lx (%s+%#lx)\n", frames[i], strrchr(info.dli_fname, '/') ? strrchr(info.dli_fname, '/') + 1 : info.dli_fname,
				(unsigned long) ((char*) frames[i] - (char*) info.dli_fbase), info.dli_sname ? info.dli_sname : "?", info.dli_saddr ? (unsigned long) ((char*) frames[i] - (char*) info.dli_saddr) : 0);
		else
			len = snprintf(line, sizeof(line), "simshim:   %p\n", frames[i]);
		write(2, line, len);
	}
	objc_exception_throw(exception);
}
DYLD_INTERPOSE(shim_objc_exception_throw, objc_exception_throw)

// With os_log disabled (OS_ACTIVITY_MODE=disable, there is no logd), os_state_add_handler
// returns 0 and BaseBoard's BSLogAddStateCaptureBlockWithTitle returns nil, which SpringBoard
// adds to a set (PaperBoardUI) and crashes. Hand out dummy handles instead.
typedef uint64_t os_state_handle_t;
extern os_state_handle_t os_state_add_handler(dispatch_queue_t queue, void* block);
extern void os_state_remove_handler(os_state_handle_t handle);
#define SHIM_STATE_HANDLE_BASE 0x7a000000ULL
// x86Sim (Speed 24, diagnostics): X86SIM_STATEDUMP=<dir> in a job's environment (X86SIM_JOBENV) keeps its
// state-capture handlers (what sysdiagnose collects: RunningBoard's assertions and process states, ...); creating
// <dir>/req runs them all (every 5 s while it exists) and writes each one's title and data (a binary plist holding a
// description string; `strings` reads it) to <dir>/<pid>.<n>. <dir> must not be in the prefix overlay (the guest
// caches the miss): use a guest path into the device data, e.g. /Volumes/SystemRoot<data>/tmp/x86sim-state.
struct shim_state_hints { uint32_t version; const char* requestor; uint32_t api; uint32_t reason; };
struct shim_state_data { uint32_t type; uint32_t size; char decoder[96]; char title[64]; uint8_t data[]; };
typedef struct shim_state_data* (^shim_state_block)(struct shim_state_hints*);
static struct { dispatch_queue_t q; shim_state_block b; } shim_state[64];
static int shim_nstate;
static void shim_state_run(void* ctx)
{
	char req[512];
	snprintf(req, sizeof req, "%s/req", (const char*) ctx);
	if (access(req, F_OK))
		return;
	for (int i = 0; i < shim_nstate; i++)
		dispatch_async(shim_state[i].q ? shim_state[i].q : dispatch_get_global_queue(0, 0), ^{
			struct shim_state_hints h = { 1, "x86sim", 1, 1 };
			struct shim_state_data* d = shim_state[i].b(&h);
			if (!d)
				return;
			char p[512];
			snprintf(p, sizeof p, "%s/%d.%d", (const char*) ctx, getpid(), i);
			int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
			if (fd >= 0) { dprintf(fd, "%.64s\n", d->title); write(fd, d->data, d->size); close(fd); }
			free(d);
		});
}
static void shim_state_keep(dispatch_queue_t queue, void* block)
{
	static dispatch_source_t timer;
	const char* dir = getenv("X86SIM_STATEDUMP");
	if (!dir || shim_nstate >= 64)
		return;
	shim_state[shim_nstate].q = queue;
	shim_state[shim_nstate].b = Block_copy((shim_state_block) block);
	shim_nstate++;
	if (!timer) {
		timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_global_queue(0, 0));
		dispatch_set_context(timer, strdup(dir));
		dispatch_source_set_event_handler_f(timer, shim_state_run);
		dispatch_source_set_timer(timer, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC), 5 * NSEC_PER_SEC, NSEC_PER_SEC);
		dispatch_resume(timer);
	}
}
static os_state_handle_t shim_os_state_add_handler(dispatch_queue_t queue, void* block)
{
	static uint64_t next = SHIM_STATE_HANDLE_BASE;
	os_state_handle_t h = os_state_add_handler(queue, block);
	shim_state_keep(queue, block);
	return h ? h : __atomic_add_fetch(&next, 1, __ATOMIC_RELAXED);
}
DYLD_INTERPOSE(shim_os_state_add_handler, os_state_add_handler)
static void shim_os_state_remove_handler(os_state_handle_t handle)
{
	if (handle <= SHIM_STATE_HANDLE_BASE || handle > SHIM_STATE_HANDLE_BASE + 0x1000000)
		os_state_remove_handler(handle);
}
DYLD_INTERPOSE(shim_os_state_remove_handler, os_state_remove_handler)

// x86Sim: with os_log disabled here (OS_ACTIVITY_MODE=disable, shim_quiet_os_log below) os_signpost_id_generate returns
// OS_SIGNPOST_ID_NULL, where Apple's simulator (signposts on) gives an id. Code keys work on that id, not only signposts:
// SpringBoard's _createProcessExecutionContextFromContext:entity: takes an app launch's signpost id from
// libapp_launch_measurement's alm_app_will_launch_with_details_and_metrics_payload (os_signpost_id_generate on
// com.apple.FrontBoard/AppLaunch) and hands it to the app in its UIApplicationSceneTransitionContext (signpostID);
// the app's UIKit passes it to alm_app_did_present_with_metrics_payload, which records the launch only for a non-zero
// id. With 0 the launch was never recorded, and MetricKit's finishExtendedLaunchMeasurement failed MXErrorDomain 5
// (alm 6, no launch measured) where Apple's answers 4 (unknown task; sdkcov func:MetricKit). Give an id the way
// libtrace does when signposts are on (a process-wide counter); emitting with it stays a no-op while os_log is off.
// (With OS_ACTIVITY_MODE=disable os_log_create itself hands out OS_LOG_DISABLED, so that log gets ids too.)
static int g_quiet_apple_app_logs = 0;

// Inv 152 (P2-1): under default X86SIM_OS_LOG=off (and not DT mode), silence com.apple.* framework subsystems
// (UIKit/RemoteTextInput/TextInput/FrontBoard) inside installed apps while preserving all user-app subsystems and OSLogStore.
static os_log_t shim_os_log_create(const char* subsystem, const char* category)
{
	if (g_quiet_apple_app_logs && subsystem && strncmp(subsystem, "com.apple.", 10) == 0)
		return OS_LOG_DISABLED;
	return os_log_create(subsystem, category);
}
DYLD_INTERPOSE(shim_os_log_create, os_log_create)

typedef uint64_t shim_signpost_id_t;
extern shim_signpost_id_t os_signpost_id_generate(void* log);
static shim_signpost_id_t shim_os_signpost_id_generate(void* log)
{
	static shim_signpost_id_t next;
	shim_signpost_id_t id = os_signpost_id_generate(log);
	if (id)
		return id;
	if (!g_quiet_apple_app_logs) {
		const char* m = getenv("OS_ACTIVITY_MODE");
		if (!m || strcmp(m, "disable"))
			return id;
	}
	return __atomic_add_fetch(&next, 1, __ATOMIC_RELAXED);
}
DYLD_INTERPOSE(shim_os_signpost_id_generate, os_signpost_id_generate)

// BaseBoard's BSPathExistsOnSystemPartition(path): [path stringByStandardizingPath] hasPrefix BSSystemRootDirectory()
// (IPHONE_SIMULATOR_ROOT). On a Mac the runtime is a cryptex mounted under /private/var/run/com.apple.security.cryptexd/
// mnt/..., and standardizing drops the /private, so no path is ever "on the system partition" in Apple's simulator.
// Here the root has no /private and every runtime binary was: FrontBoard's FBServiceClientAuthenticator then let any
// system daemon through its "system partition" credential (e.g. SpringBoard's CFUserNotification server took
// mobiletimerd's AlarmKit prompt that Apple's refuses, FBServiceClientAuthenticatorErrorDomain 13). Answer as Apple's.
// (BaseBoard is referenced weakly and looked up at run time: -Wl,-U in mac-build-arm64-shims.sh.)
extern bool BSPathExistsOnSystemPartition(const void* path) __attribute__((weak_import));
static bool shim_BSPathExistsOnSystemPartition(const void* path) { (void) path; return false; }
DYLD_INTERPOSE(shim_BSPathExistsOnSystemPartition, BSPathExistsOnSystemPartition)

// Diagnostics: log failing sqlite3_open_v2 calls (path, result, message, errno)
static int shim_sqlite3_open_v2(const char* filename, sqlite3** db, int flags, const char* vfs)
{
	int rc = sqlite3_open_v2(filename, db, flags, vfs);
	if (rc != SQLITE_OK)
	{
		char line[1200];
		int n = snprintf(line, sizeof(line), "simshim: sqlite3_open_v2(%s, flags %#x, vfs %s) -> %d %s errno %d\n",
			filename, flags, vfs ? vfs : "-", rc, db && *db ? sqlite3_errmsg(*db) : "?", db && *db ? sqlite3_system_errno(*db) : 0);
		write(2, line, n);
	}
	return rc;
}
DYLD_INTERPOSE(shim_sqlite3_open_v2, sqlite3_open_v2)

// Sandbox extensions: the simulator's libsystem_sandbox issues them through __mac_syscall("Sandbox"), which
// Darling does not implement (ENOSYS), and nothing is sandboxed here anyway. Issue opaque tokens and accept any
// token. Without them PosterBoard could not hand poster paths to its extensions ("cannot extend access ...
// sandbox errno=78") and drew no wallpaper.
extern char* sandbox_extension_issue_file(const char*, const char*, uint32_t);
extern char* sandbox_extension_issue_file_to_process(const char*, const char*, uint32_t, audit_token_t);
extern char* sandbox_extension_issue_file_to_process_by_pid(const char*, const char*, uint32_t, pid_t);
extern char* sandbox_extension_issue_file_to_self(const char*, const char*, uint32_t);
extern char* sandbox_extension_issue_generic(const char*, uint32_t);
extern char* sandbox_extension_issue_generic_to_process(const char*, uint32_t, audit_token_t);
extern char* sandbox_extension_issue_generic_to_process_by_pid(const char*, uint32_t, pid_t);
extern char* sandbox_extension_issue_mach(const char*, const char*, uint32_t);
extern char* sandbox_extension_issue_mach_to_process(const char*, const char*, uint32_t, audit_token_t);
extern char* sandbox_extension_issue_mach_to_process_by_pid(const char*, const char*, uint32_t, pid_t);
extern char* sandbox_extension_issue_iokit_registry_entry_class(const char*, const char*, uint32_t);
extern char* sandbox_extension_issue_iokit_registry_entry_class_to_process(const char*, const char*, uint32_t, audit_token_t);
extern char* sandbox_extension_issue_iokit_registry_entry_class_to_process_by_pid(const char*, const char*, uint32_t, pid_t);
extern int64_t sandbox_extension_consume(const char*);
extern int sandbox_extension_release(int64_t);
static char* fake_token(const char* cls, const char* what)
{
	char buf[1200];
	snprintf(buf, sizeof(buf), "x86sim-sandbox-extension;%s;%s", cls ? cls : "", what ? what : "");
	return strdup(buf);
}
#define SB_FILE(name, ...) static char* shim_##name(const char* cls, const char* path, uint32_t flags, ##__VA_ARGS__) { return fake_token(cls, path); } DYLD_INTERPOSE(shim_##name, name)
#define SB_GEN(name, ...) static char* shim_##name(const char* cls, uint32_t flags, ##__VA_ARGS__) { return fake_token(cls, NULL); } DYLD_INTERPOSE(shim_##name, name)
SB_FILE(sandbox_extension_issue_file)
SB_FILE(sandbox_extension_issue_file_to_process, audit_token_t t)
SB_FILE(sandbox_extension_issue_file_to_process_by_pid, pid_t p)
SB_FILE(sandbox_extension_issue_file_to_self)
SB_GEN(sandbox_extension_issue_generic)
SB_GEN(sandbox_extension_issue_generic_to_process, audit_token_t t)
SB_GEN(sandbox_extension_issue_generic_to_process_by_pid, pid_t p)
SB_FILE(sandbox_extension_issue_mach)
SB_FILE(sandbox_extension_issue_mach_to_process, audit_token_t t)
SB_FILE(sandbox_extension_issue_mach_to_process_by_pid, pid_t p)
SB_FILE(sandbox_extension_issue_iokit_registry_entry_class)
SB_FILE(sandbox_extension_issue_iokit_registry_entry_class_to_process, audit_token_t t)
SB_FILE(sandbox_extension_issue_iokit_registry_entry_class_to_process_by_pid, pid_t p)
static int64_t shim_sandbox_extension_consume(const char* token)
{
	if (!token) { errno = EINVAL; return -1; }
	static int64_t next = 1;
	return __atomic_fetch_add(&next, 1, __ATOMIC_RELAXED);
}
DYLD_INTERPOSE(shim_sandbox_extension_consume, sandbox_extension_consume)
static int shim_sandbox_extension_release(int64_t handle) { return 0; }
DYLD_INTERPOSE(shim_sandbox_extension_release, sandbox_extension_release)
// Sandbox permission queries also invoke __mac_syscall("Sandbox"), returning -1/ENOSYS under Darling.
// Nothing is sandboxed in x86sim, so report allowed (0) instead of failing security-scoped transfers
// (e.g. PHPickerViewController loadFileRepresentation / PhotosPicker.appex / FileProvider).
extern int sandbox_check(pid_t, const char*, int, ...);
extern int sandbox_check_by_audit_token(audit_token_t, const char*, int, ...);
extern int sandbox_check_by_uniqueid(uid_t, pid_t, const char*, int, ...);
static int shim_sandbox_check(pid_t pid, const char* op, int type, ...) { (void)pid; (void)op; (void)type; return 0; }
DYLD_INTERPOSE(shim_sandbox_check, sandbox_check)
static int shim_sandbox_check_by_audit_token(audit_token_t t, const char* op, int type, ...) { (void)t; (void)op; (void)type; return 0; }
DYLD_INTERPOSE(shim_sandbox_check_by_audit_token, sandbox_check_by_audit_token)
static int shim_sandbox_check_by_uniqueid(uid_t uid, pid_t pid, const char* op, int type, ...) { (void)uid; (void)pid; (void)op; (void)type; return 0; }
DYLD_INTERPOSE(shim_sandbox_check_by_uniqueid, sandbox_check_by_uniqueid)

// x86Sim: no Metal here. IconFoundation's -[IFConcreteImage ICRIconLayer] (and CALayer, which calls it) builds the icon layer natively
// (ICRIconLayer: needs an RBDevice, i.e. Metal, and the image's layer data, which iconservicesagent cannot
// produce with its software renderer: "layer data size zero", TextureIOError.usingSoftwareRenderer), else nil.
// SpringBoard's home screen asks for native layers only (SBHGetIconLayerFromIconServicesImage without the
// CGImage-fallback option), so every icon loaded asynchronously after a cache miss stayed a gray placeholder
// (only icons served synchronously from a warm cache, which go the UIImage path, had colour). Fall back to a
// plain CALayer with the flat CGImage as contents, as SBHGetIconLayerFromIconServicesImage itself does with
// that option.
static IMP shim_ifimage_calayer_orig;
static id shim_ifimage_calayer(id self, SEL sel)
{
	id layer = ((id (*)(id, SEL)) shim_ifimage_calayer_orig)(self, sel);
	static int n;
	if (n++ < 3) { char b[160]; int k = snprintf(b, sizeof b, "simshim: IFConcreteImage ICRIconLayer -> %p\n", (void*) layer); write(2, b, k); }
	if (layer)
		return layer;
	void* image = ((void* (*)(id, SEL)) objc_msgSend)(self, sel_registerName("CGImage"));
	Class ca = objc_getClass("CALayer");
	if (!image || !ca)
		return nil;
	// off the main thread CA aborts on an implicit transaction: use an explicit background one, as
	// SBHGetIconLayerFromIconServicesImage does
	Class tx = objc_getClass("CATransaction");
	bool bg = !pthread_main_np() && tx;
	if (bg) {
		((void (*)(Class, SEL)) objc_msgSend)(tx, sel_registerName("begin"));
		if (class_respondsToSelector(object_getClass((id) tx), sel_registerName("activateBackground:")))
			((void (*)(Class, SEL, BOOL)) objc_msgSend)(tx, sel_registerName("activateBackground:"), YES);
	}
	layer = ((id (*)(Class, SEL)) objc_msgSend)(ca, sel_registerName("layer"));
	((void (*)(id, SEL, id)) objc_msgSend)(layer, sel_registerName("setContents:"), (id) image);
	double scale = ((double (*)(id, SEL)) objc_msgSend)(self, sel_registerName("scale"));
	if (scale > 0)
		((void (*)(id, SEL, double)) objc_msgSend)(layer, sel_registerName("setContentsScale:"), scale);
	if (bg)
		((void (*)(Class, SEL)) objc_msgSend)(tx, sel_registerName("commit"));
	return layer;
}
static void shim_ifimage_added(const struct mach_header* mh, intptr_t slide)
{
	if (shim_ifimage_calayer_orig)
		return;
	Class c = objc_getClass("IFConcreteImage");
	Method m = c ? class_getInstanceMethod(c, sel_registerName("ICRIconLayer")) : NULL;
	if (!m)
		return;
	shim_ifimage_calayer_orig = method_setImplementation(m, (IMP) shim_ifimage_calayer);
	write(2, "simshim: hooked IFConcreteImage ICRIconLayer\n", 45);
}
__attribute__((constructor)) static void shim_ifimage_init(void)
{
	_dyld_register_func_for_add_image(shim_ifimage_added);
}

// x86Sim: watchOS face snapshots. At every boot ClockFace has nanotimekitd's NTKFaceSnapshotService render the face
// gallery (~150 faces and variants; nothing is persisted across boots on this platform). Most gallery faces carry
// complications of apps the watchOS simulator runtime ships only as localization stubs (no executable: Heart Rate,
// Activity, World Clock, Timer, Mind, Weather), so chronod has no extension for them, the widget scene never gets live
// content, and each such complication waits out its content confirmation: 5 s (ensureContentWithTimeout:) + 10 s
// (prepareForSnapshotWithTimeout:, +[NTKWidgetRichComplicationView _widgetSnapshotTimeout]) per face, then renders
// empty anyway. The pass took ~37 min, and all that time the service stayed dirty (an XPC transaction) at 35-260 MB
// PSS (each render faults ~150-200 MB of dyld cache / AOT image back in), and relaunched at once when reclaimed.
// For a widget whose extension the host's CHSWidgetExtensionProvider does not know, the same calls run with a 50 ms
// timeout: the same empty complication, ~0.2-0.5 s per face, the pass is done in ~2-3 min and the idle service exits.
// Widgets of installed extensions keep their timeouts. X86SIM_CHUIS_FAST=0: off.
#if TARGET_OS_WATCH
static void (*shim_chuis_ensure_orig)(id, SEL, double, void*);
static void (*shim_chuis_snap_orig)(id, SEL, double, id, void*);
static void (*shim_chuis_prep_orig)(id, SEL, double, void*);
static Ivar shim_chuis_prov, shim_chuis_widget;
static double shim_chuis_timeout(id self, double t)
{
	id prov = shim_chuis_prov ? object_getIvar(self, shim_chuis_prov) : nil;
	id w = shim_chuis_widget ? object_getIvar(self, shim_chuis_widget) : nil;
	id ident = w ? ((id (*)(id, SEL)) objc_msgSend)(w, sel_registerName("extensionIdentity")) : nil;
	if (!prov || !ident || t <= 0.05)
		return t;
	id ext = ((id (*)(id, SEL, id)) objc_msgSend)(prov, sel_registerName("widgetExtensionForExtensionIdentity:"), ident);
	return ext ? t : 0.05;
}
static void shim_chuis_ensure(id self, SEL sel, double t, void* completion)
{
	shim_chuis_ensure_orig(self, sel, shim_chuis_timeout(self, t), completion);
}
static void shim_chuis_snap(id self, SEL sel, double t, id queue, void* completion)
{
	shim_chuis_snap_orig(self, sel, shim_chuis_timeout(self, t), queue, completion);
}
static void shim_chuis_prep(id self, SEL sel, double t, void* completion)
{
	shim_chuis_prep_orig(self, sel, shim_chuis_timeout(self, t), completion);
}
static void shim_chuis_added(const struct mach_header* mh, intptr_t slide)
{
	static bool done;
	Class h = objc_getClass("CHUISWidgetHostViewController"), wh = objc_getClass("CHUISWatchComplicationsWidgetHostViewController");
	if (done || !h || !wh)
		return;
	done = true;
	shim_chuis_prov = class_getInstanceVariable(h, "_extensionProvider");
	shim_chuis_widget = class_getInstanceVariable(h, "_widget");
	if (!shim_chuis_prov || !shim_chuis_widget)
		return;
	Method m;
	if ((m = class_getInstanceMethod(h, sel_registerName("ensureContentWithTimeout:completion:"))))
		shim_chuis_ensure_orig = (void*) method_setImplementation(m, (IMP) shim_chuis_ensure);
	if ((m = class_getInstanceMethod(h, sel_registerName("snapshotContentWithTimeout:queue:completion:"))))
		shim_chuis_snap_orig = (void*) method_setImplementation(m, (IMP) shim_chuis_snap);
	if ((m = class_getInstanceMethod(wh, sel_registerName("prepareForSnapshotWithTimeout:completion:"))))
		shim_chuis_prep_orig = (void*) method_setImplementation(m, (IMP) shim_chuis_prep);
}
__attribute__((constructor)) static void shim_chuis_init(void)
{
	const char* e = getenv("X86SIM_CHUIS_FAST");
	if (!(e && *e == '0'))
		_dyld_register_func_for_add_image(shim_chuis_added);
}
#endif

// x86Sim Platforms 1: tvOS system sleep. PineBoard's sleep (power button held, Settings > Sleep Now, the idle timer) runs
// -[PBPowerManager sleepSystemWithReason:completion:]: its own will-sleep step sends HDMI-CEC standby through
// +[PBExternalControlSystem sendAction:withCompletion:] and then cycles the display mode for sleep, and neither ever
// answers here (no HDMI sink, no CEC). The power state stayed "going down to sleep" (2), PineBoard's hot-black window
// covered the screen, and every wake was refused ("Unable to wake device for launch ... (wake failed)", power manager
// error 8001): a black TV until the device was restarted. The simulator has no TV to put in standby: the request
// completes at once as declined (NO, nil) and the system stays awake. X86SIM_TV_SLEEP=1 keeps PineBoard's own.
static void shim_pb_sleep(id self, SEL sel, unsigned long reason, void (^completion)(BOOL, id))
{
	(void) self; (void) sel;
	char b[120];
	int k = snprintf(b, sizeof b, "simshim: PineBoard sleep request (reason %lu) declined: no TV to put in standby\n", reason);
	write(2, b, k);
	if (completion)
		completion(NO, nil);
}
static void shim_pb_added(const struct mach_header* mh, intptr_t slide)
{
	static bool done;
	if (done)
		return;
	Class c = objc_getClass("PBPowerManager");
	Method m = c ? class_getInstanceMethod(c, sel_registerName("sleepSystemWithReason:completion:")) : NULL;
	if (!m)
		return;
	done = true;
	method_setImplementation(m, (IMP) shim_pb_sleep);
	write(2, "simshim: hooked PBPowerManager sleepSystemWithReason:completion:\n", 65);
}
// x86Sim Platforms 2 (visionOS): wakeboardd (the compositor) opens the named semaphore "wakeboardd.first-boot" and,
// when it has no count (the first wakeboardd since the device booted), keeps the display "pulsing until system shell
// (backboardd) comes up". Here that never ended: its real-time render loop never started, so backboardd's compositor
// layer timed out every 10 s (com.apple.compositor.layer -1000) and nothing was ever drawn. The semaphore is given its
// count before wakeboardd looks, as on its later starts. X86SIM_XR_PULSE=1 keeps the first-boot pulse.
// DEBUG (Platforms 2): log compositor-layer errors with their userInfo (the underlying error a -1000 wraps)
static id (*orig_err)(id, SEL, id, long, id);
static id dbg_err(id cls, SEL sel, id domain, long code, id info)
{
	if (code == -1000 && info) {
		id d = ((id (*)(id, SEL))objc_msgSend)(info, sel_registerName("description"));
		const char* c = d ? ((const char* (*)(id, SEL))objc_msgSend)(d, sel_registerName("UTF8String")) : "?";
		fprintf(stderr, "simshim: -1000 userInfo: %s\n", c);
	}
	return orig_err(cls, sel, domain, code, info);
}

static id (*orig_nst)(id, SEL, id);
static id dbg_nst(id self, SEL sel, id desc)
{
	id r = orig_nst(self, sel, desc);
	fprintf(stderr, "simshim: MTLSimDevice newSharedTextureWithDescriptor -> %p\n", (void*)r);
	return r;
}
static id (*orig_tinit)(id, SEL, id, unsigned long, void*, unsigned long, void*, id, id, BOOL);
static id dbg_tinit(id self, SEL sel, id desc, unsigned long fmt, void* surf, unsigned long plane, void* ref, id heap, id dev, BOOL shareable)
{
	id r = orig_tinit(self, sel, desc, fmt, surf, plane, ref, heap, dev, shareable);
	fprintf(stderr, "simshim: MTLSimTexture init iosurface %p plane %lu ref %p shareable %d -> %p\n", surf, plane, ref, shareable, (void*)r);
	return r;
}
static void dbg_add_image(const struct mach_header* mh, intptr_t slide)
{
	(void)mh; (void)slide;
	static int done;
	Class d = objc_getClass("MTLSimDevice"), t = objc_getClass("MTLSimTexture");
	if (done || !d || !t) return;
	done = 1;
	Method m = class_getInstanceMethod(d, sel_registerName("newSharedTextureWithDescriptor:"));
	if (m) orig_nst = (void*)method_setImplementation(m, (IMP)dbg_nst);
	m = class_getInstanceMethod(t, sel_registerName("initWithDescriptor:decompressedPixelFormat:iosurface:plane:textureRef:heap:device:shareable:"));
	if (m) orig_tinit = (void*)method_setImplementation(m, (IMP)dbg_tinit);
	fprintf(stderr, "simshim: MTLSimDriver debug hooks %p %p\n", (void*)orig_nst, (void*)orig_tinit);
}

// Platforms 2 debug (X86SIM_XR_EVLOG=1): shared event handles as they cross processes
static id (*ev_initcoder_orig)(id, SEL, id);
static id (*ev_open_orig)(id, SEL, id);
static id (*ev_newhandle_orig)(id, SEL);
static uint32_t ev_port(id h) { return h ? ((uint32_t (*)(id, SEL)) objc_msgSend)(h, sel_registerName("eventPort")) : 0; }
static id ev_initcoder(id self, SEL sel, id coder)
{
	id r = ev_initcoder_orig(self, sel, coder);
	fprintf(stderr, "simshim: event handle decoded: port %#x (%p)\n", ev_port(r), (void*) r);
	return r;
}
static id ev_open(id self, SEL sel, id h)
{
	id r = ev_open_orig(self, sel, h);
	fprintf(stderr, "simshim: newSharedEventWithHandle %p port %#x -> %p\n", (void*) h, ev_port(h), (void*) r);
	if (!h) {
		id st = ((id (*)(id, SEL)) objc_msgSend)((id) objc_getClass("NSThread"), sel_registerName("callStackSymbols"));
		id d = ((id (*)(id, SEL)) objc_msgSend)(st, sel_registerName("description"));
		fprintf(stderr, "%s\n", ((const char* (*)(id, SEL)) objc_msgSend)(d, sel_registerName("UTF8String")));
	}
	return r;
}
static id ev_newhandle(id self, SEL sel)
{
	id r = ev_newhandle_orig(self, sel);
	fprintf(stderr, "simshim: event %p newSharedEventHandle -> %p port %#x\n", (void*) self, (void*) r, ev_port(r));
	return r;
}
static void ev_added(const struct mach_header* mh, intptr_t slide)
{
	(void) mh; (void) slide;
	static bool h1, h2, h3;
	Class hc = objc_getClass("MTLSharedEventHandle"), dc = objc_getClass("MTLSimDevice"), ec = objc_getClass("MTLSimSharedEvent");
	Method m;
	if (!h1 && hc && (m = class_getInstanceMethod(hc, sel_registerName("initWithCoder:")))) { h1 = true; ev_initcoder_orig = (void*) method_setImplementation(m, (IMP) ev_initcoder); }
	if (!h2 && dc && (m = class_getInstanceMethod(dc, sel_registerName("newSharedEventWithHandle:")))) { h2 = true; ev_open_orig = (void*) method_setImplementation(m, (IMP) ev_open); }
	if (!h3 && ec && (m = class_getInstanceMethod(ec, sel_registerName("newSharedEventHandle")))) { h3 = true; ev_newhandle_orig = (void*) method_setImplementation(m, (IMP) ev_newhandle); }
}
__attribute__((constructor)) static void shim_ev_init(void)
{
	if (getenv("X86SIM_XR_EVLOG")) _dyld_register_func_for_add_image(ev_added);
}

// Platforms 2 debug (X86SIM_XR_INLOG=1): what RealitySimulation's digitizer input sees
extern int64_t IOHIDEventGetIntegerValue(void*, uint32_t) __attribute__((weak_import));
extern uint64_t IOHIDEventGetSenderID(void*) __attribute__((weak_import));
extern uint32_t IOHIDEventGetType(void*) __attribute__((weak_import));
extern CFArrayRef IOHIDEventGetChildren(void*) __attribute__((weak_import));
static void (*in_handle_orig)(id, SEL, void*);
static void in_handle(id self, SEL sel, void* ev)
{
	if (ev && IOHIDEventGetType) {
		CFArrayRef ch = IOHIDEventGetChildren(ev);
		fprintf(stderr, "simshim: RSDigitizerInput event type %u sender %#llx field6 %lld children %ld\n", IOHIDEventGetType(ev),
			(unsigned long long) IOHIDEventGetSenderID(ev), (long long) IOHIDEventGetIntegerValue(ev, 6), ch ? (long) CFArrayGetCount(ch) : -1L);
	}
	in_handle_orig(self, sel, ev);
}
static void in_added(const struct mach_header* mh, intptr_t slide)
{
	(void) mh; (void) slide;
	static bool done;
	Class c = objc_getClass("RSDigitizerInput");
	Method m = c ? class_getInstanceMethod(c, sel_registerName("handleEvent:")) : NULL;
	if (done || !m) return;
	done = true;
	in_handle_orig = (void (*)(id, SEL, void*)) method_setImplementation(m, (IMP) in_handle);
	fprintf(stderr, "simshim: hooked RSDigitizerInput handleEvent:\n");
}
// X86SIM_XR_HOOKS="Class:sel,Class:sel" (debug): log each call of these one-argument methods (first 40 per method)
#define HK_MAX 8
static struct { char cls[96], sel[96]; IMP orig; int n; bool done; } hk[HK_MAX];
static int hk_count;
#define HK_FN(k) static void* hk_fn##k(id self, SEL sel, void* a) { \
	if (hk[k].n++ < 40) { \
		uint32_t t = (a && IOHIDEventGetType && strstr(hk[k].sel, "vent")) ? IOHIDEventGetType(a) : 0; \
		fprintf(stderr, "simshim: hook -[%s %s] arg %p (hid type %u)\n", hk[k].cls, hk[k].sel, a, t); } \
	void* r = ((void* (*)(id, SEL, void*)) hk[k].orig)(self, sel, a); \
	if (hk[k].n < 40) fprintf(stderr, "simshim: hook -[%s %s] -> %p\n", hk[k].cls, hk[k].sel, r); \
	return r; }
HK_FN(0) HK_FN(1) HK_FN(2) HK_FN(3) HK_FN(4) HK_FN(5) HK_FN(6) HK_FN(7)
static IMP hk_fns[HK_MAX] = { (IMP) hk_fn0, (IMP) hk_fn1, (IMP) hk_fn2, (IMP) hk_fn3, (IMP) hk_fn4, (IMP) hk_fn5, (IMP) hk_fn6, (IMP) hk_fn7 };
static void hk_added(const struct mach_header* mh, intptr_t slide)
{
	(void) mh; (void) slide;
	for (int k = 0; k < hk_count; k++) {
		if (hk[k].done) continue;
		Class c = objc_getClass(hk[k].cls);
		Method m = c ? class_getInstanceMethod(c, sel_registerName(hk[k].sel)) : NULL;
		if (!m) continue;
		hk[k].done = true;
		hk[k].orig = method_setImplementation(m, hk_fns[k]);
		fprintf(stderr, "simshim: hooked -[%s %s]\n", hk[k].cls, hk[k].sel);
	}
}
__attribute__((constructor)) static void shim_in_init(void)
{
	if (getenv("X86SIM_XR_INLOG")) _dyld_register_func_for_add_image(in_added);
	const char* h = getenv("X86SIM_XR_HOOKS");
	if (!h) return;
	char buf[1024];
	snprintf(buf, sizeof buf, "%s", h);
	for (char *save = NULL, *t = strtok_r(buf, ",", &save); t && hk_count < HK_MAX; t = strtok_r(NULL, ",", &save)) {
		char* c = strchr(t, ':');
		if (!c) continue;
		*c = 0;
		snprintf(hk[hk_count].cls, sizeof hk[0].cls, "%s", t);
		snprintf(hk[hk_count].sel, sizeof hk[0].sel, "%s", c + 1);
		hk_count++;
	}
	_dyld_register_func_for_add_image(hk_added);
}

__attribute__((constructor)) static void shim_wb_init(void)
{
	const char* e = getenv("X86SIM_XR_PULSE");
	if (strcmp(getprogname(), "wakeboardd") || (e && *e == '1')) return;
	if (getenv("X86SIM_XR_ERRLOG")) {
		Method m = class_getClassMethod(objc_getClass("NSError"), sel_registerName("errorWithDomain:code:userInfo:"));
		if (m) orig_err = (void*)method_setImplementation(m, (IMP)dbg_err);
		_dyld_register_func_for_add_image(dbg_add_image);
	}
	sem_unlink("wakeboard.is-running");   // left by a wakeboardd that crashed: its successor got EACCES and aborted
	sem_t* s = sem_open("wakeboardd.first-boot", O_CREAT, 0644, 1);
	if (s == SEM_FAILED) { fprintf(stderr, "simshim: wakeboardd.first-boot: %d\n", errno); return; }
	sem_trywait(s);   // take the count if there is one, then give one back: exactly one either way
	sem_post(s);
	fprintf(stderr, "simshim: wakeboardd.first-boot given a count (no boot pulse)\n");
	// EXPERIMENT (Platforms 2): the compositor's state machine goes to Run (7) only while its "run requested" byte is
	// set (a layer asked for the display); otherwise it settles in Idle / DisplayOff and its real-time render context
	// never starts, so no layer ever gets the frame pacing it waits for. The read of that byte (ldarb w23 at
	// 0x10001a4f4 in wakeboardd 24N120) becomes mov w23, #1.
	const char* r = getenv("X86SIM_XR_RUN");
	if (r && *r == '0') return;
	const struct mach_header* mh = NULL;
	for (uint32_t i = 0; i < _dyld_image_count(); i++) {
		const char* n = _dyld_get_image_name(i);
		if (n && strlen(n) >= 23 && !strcmp(n + strlen(n) - 23, "/usr/libexec/wakeboardd")) { mh = _dyld_get_image_header(i); break; }
	}
	if (!mh) { fprintf(stderr, "simshim: wakeboardd image not found\n"); return; }
	// and from Idle the target is 4 - display-on (DisplayOff, or Idle): mov w8, #4 at 0x10001a4a0 becomes #7 (Run)
	uint32_t* insn = (uint32_t*)((uintptr_t)mh + (0x10001a4f4 - 0x100000000));
	uint32_t* insn2 = (uint32_t*)((uintptr_t)mh + (0x10001a4a0 - 0x100000000));
	if (*insn != 0x08dffd17u || *insn2 != 0x52800088u) { fprintf(stderr, "simshim: wakeboardd run check not found (%#x %#x)\n", *insn, *insn2); return; }
	uintptr_t page = (uintptr_t)insn2 & ~(uintptr_t)4095;
	if (mprotect((void*)page, 8192, PROT_READ | PROT_WRITE) != 0) { fprintf(stderr, "simshim: mprotect %d\n", errno); return; }
	*insn = 0x52800037u;    // mov w23, #1
	*insn2 = 0x528000e8u;   // mov w8, #7
	mprotect((void*)page, 8192, PROT_READ | PROT_EXEC);
	sys_icache_invalidate(insn2, 0x60);
	fprintf(stderr, "simshim: wakeboardd always runs its compositor\n");
}

// x86Sim Platforms 2 (visionOS): RealityKit's spatial audio. When its PHASE engine fails to start (here AudioToolbox's
// AQME finds no "Default-InputOutput" device: AudioIOUnit::Initialize -10851), REPHASEContext still turns every
// scene-understanding mesh into an audio occluder, and -[PHASEMaterial initWithEngine:...] throws "Cannot create a
// PHASEMaterial with nil or invalid PHASEEngine": backboardd (the RealityKit render server) aborted every few seconds
// and the compositor never got a frame. Without an engine the occluder calls do nothing (occluders only shape sound).
static id (*shim_re_create_orig)(id, SEL, const void*);
static void (*shim_re_void_orig[4])(id, SEL, const void*);
static bool shim_re_noengine(id self)
{
	id e = ((id (*)(id, SEL)) objc_msgSend)(self, sel_registerName("maybeEngine"));
	static bool said;
	if (!e && !said) {
		said = true;
		write(2, "simshim: RealityKit has no audio engine: audio occluders skipped\n", 65);
	}
	return e == nil;
}
static id shim_re_create(id self, SEL sel, const void* o)
{
	return shim_re_noengine(self) ? nil : shim_re_create_orig(self, sel, o);
}
#define SHIM_RE_VOID(k) static void shim_re_void##k(id self, SEL sel, const void* o) \
	{ if (!shim_re_noengine(self)) shim_re_void_orig[k](self, sel, o); }
SHIM_RE_VOID(0) SHIM_RE_VOID(1) SHIM_RE_VOID(2) SHIM_RE_VOID(3)
static void shim_re_added(const struct mach_header* mh, intptr_t slide)
{
	static bool done;
	(void) mh; (void) slide;
	if (done)
		return;
	Class c = objc_getClass("REPHASEContext");
	if (!c || !class_getInstanceMethod(c, sel_registerName("maybeEngine")))
		return;
	done = true;
	Method m = class_getInstanceMethod(c, sel_registerName("createPHASEShapeAndOccluder:"));
	if (m)
		shim_re_create_orig = (id (*)(id, SEL, const void*)) method_setImplementation(m, (IMP) shim_re_create);
	static const char* const sels[4] = { "addOccluder:", "updateOccluder:", "applyOccluderAdditions:", "applyOccluderUpdates:" };
	IMP imps[4] = { (IMP) shim_re_void0, (IMP) shim_re_void1, (IMP) shim_re_void2, (IMP) shim_re_void3 };
	for (int k = 0; k < 4; k++) {
		m = class_getInstanceMethod(c, sel_registerName(sels[k]));
		if (m)
			shim_re_void_orig[k] = (void (*)(id, SEL, const void*)) method_setImplementation(m, imps[k]);
	}
}
__attribute__((constructor)) static void shim_re_init(void)
{
	_dyld_register_func_for_add_image(shim_re_added);
}

// x86Sim Platforms 2 (visionOS): SurfBoard blanks the headset like a phone's auto-lock. Without user activity its
// user-active display assertion lapses right after boot ("Display assertions updated ... displayActive: 0" ->
// "Transitioning headset to not in use..." -> "Display will blank"), it locks the system and RealitySimulation puts its
// black reveal dome back over everything ("SurfBoard Display Blank" obscure assertion): the simulator showed black.
// A simulator display stays on (as the iOS simulator's never auto-locks). X86SIM_XR_BLANK=1 keeps SurfBoard's behavior.
// -[SFBDisplayController _queue_blankHeadsetIfNeeded:] is objc_direct (no method to swizzle): its first instruction
// (sub sp, sp, #0x50 at 0x22d278 in SurfBoardFramework 24N120) becomes ret.
__attribute__((constructor)) static void shim_sfb_init(void)
{
	const char* e = getenv("X86SIM_XR_BLANK");
	if ((e && *e == '1') || strcmp(getprogname(), "SurfBoard"))
		return;
	const struct mach_header* mh = NULL;
	for (uint32_t i = 0; i < _dyld_image_count(); i++) {
		const char* n = _dyld_get_image_name(i);
		size_t l = n ? strlen(n) : 0;
		if (l >= 19 && !strcmp(n + l - 19, "/SurfBoardFramework")) { mh = _dyld_get_image_header(i); break; }
	}
	if (!mh) { fprintf(stderr, "simshim: SurfBoardFramework not loaded: headset blank kept\n"); return; }
	// and -[SFBDisplayController _queue_acquireUserPresentDisplayBlankAssertionIfNeeded] (direct too, 0x22ca34: cbz x0),
	// which obscures the display while no user presence is detected
	uint32_t* insn = (uint32_t*)((uintptr_t)mh + 0x22d278);
	uint32_t* insn2 = (uint32_t*)((uintptr_t)mh + 0x22ca34);
	if (*insn != 0xd10143ffu || *insn2 != 0xb40006c0u) {
		fprintf(stderr, "simshim: SurfBoard headset blank not found (%#x %#x): kept\n", *insn, *insn2);
		return;
	}
	uintptr_t page = (uintptr_t)insn2 & ~(uintptr_t)4095;
	if (mprotect((void*)page, 8192, PROT_READ | PROT_WRITE) != 0) { fprintf(stderr, "simshim: mprotect %d\n", errno); return; }
	*insn = 0xd65f03c0u;   // ret
	*insn2 = 0xd65f03c0u;  // ret
	mprotect((void*)page, 8192, PROT_READ | PROT_EXEC);
	sys_icache_invalidate(insn2, 0x848);
	fprintf(stderr, "simshim: SurfBoard never blanks the headset (simulator display stays on)\n");
}

// x86Sim Platforms 2 (visionOS): a worn headset. SurfBoard counts a user as present from the headset's gaze or
// proximity signals (in Xcode, Simulator.app feeds gaze samples: -[SFBHeadset _simulator_updateGazeSample:error:]).
// With neither, the headset is never "in use": the system stays locked from boot ("Performing keybag lock
// immediately", isLayoutLocked 1), the Digital Crown's Home UI is refused ("Cannot show home when device is not
// allowing it") and the lock screen never comes up. Here the headset reports proximity, as one being worn does:
// -[SFBHeadset isProximityPresent] answers YES and the presence monitor gets the don event its headset would send.
// X86SIM_XR_PRESENCE=0: no simulated wearer.
static Boolean (*shim_sfb_prox_orig)(id, SEL);
static id (*shim_sfb_upm_init_orig)(id, SEL, id, id);
static Boolean shim_sfb_prox(id self, SEL sel)
{
	(void) self; (void) sel;
	return true;
}
static id shim_sfb_upm_init(id self, SEL sel, id headset, id queue)
{
	id m = shim_sfb_upm_init_orig(self, sel, headset, queue);
	if (!m || !headset || !queue)
		return m;
	SEL don = sel_registerName("headset:proximityPresenceDidChange:timestamp:");
	Method dm = class_getInstanceMethod(object_getClass(m), don);
	if (!dm) { write(2, "simshim: SFBUserPresenceMonitor has no proximity handler\n", 57); return m; }
	char t[16] = { 0 };
	method_getArgumentType(dm, 4, t, sizeof t);
	bool dbl = t[0] == 'd';
	dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC), (dispatch_queue_t) queue, ^{
		if (dbl)
			((void (*)(id, SEL, id, BOOL, double)) objc_msgSend)(m, don, headset, YES, (double) clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1e9);
		else
			((void (*)(id, SEL, id, BOOL, uint64_t)) objc_msgSend)(m, don, headset, YES, mach_absolute_time());
		write(2, "simshim: simulated headset worn (proximity present)\n", 52);
	});
	return m;
}
// and the unlock that follows a wearer on a device without a passcode: SurfBoard locks the keybag at boot and only a
// lock screen interaction (SleepLockScreen, never shown here) asks to unlock. -[SFBLockScreenController
// unlockWithRequest:completion:] with an SFBSUnlockRequest, sent on the display controller's queue.
static void (*shim_sfb_setlsc_orig)(id, SEL, id);
static void shim_sfb_setlsc(id self, SEL sel, id lsc)
{
	shim_sfb_setlsc_orig(self, sel, lsc);
	if (!lsc)
		return;
	id q = ((id (*)(id, SEL)) objc_msgSend)(self, sel_registerName("queue"));
	Class rc = objc_getClass("SFBSUnlockRequest");
	if (!q || !rc) { write(2, "simshim: no queue or SFBSUnlockRequest: no boot unlock\n", 55); return; }
	CFRetain((CFTypeRef) lsc);
	dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC), (dispatch_queue_t) q, ^{
		id req = ((id (*)(id, SEL, id)) objc_msgSend)(((id (*)(id, SEL)) objc_msgSend)((id) rc, sel_registerName("alloc")),
			sel_registerName("initWithReason:"), (id) CFSTR("x86Sim simulated wearer"));
		((void (*)(id, SEL, id, void (^)(id, id))) objc_msgSend)(lsc, sel_registerName("unlockWithRequest:completion:"), req,
			^(id a, id b) {
				char m[200];
				int k = snprintf(m, sizeof m, "simshim: boot unlock finished (%p %p)\n", (void*) a, (void*) b);
				write(2, m, k);
			});
		// then what a headset's transition to in use tells its observers: -[SFBDisplayController
		// _observers_displayControllerDidUnblankHeadset:] (objc_direct: self in x0, the headset in x1). The headset
		// already counts as in use here (queuedState 2: _queue_unblankHeadsetIfNeeded: returns at once), so the
		// cover sheet never heard of a display that is on (_displayIsOn) and kept the layout locked (no Home View)
		const struct mach_header* fh = NULL;
		for (uint32_t i = 0; i < _dyld_image_count(); i++) {
			const char* n = _dyld_get_image_name(i);
			size_t l = n ? strlen(n) : 0;
			if (l >= 19 && !strcmp(n + l - 19, "/SurfBoardFramework")) { fh = _dyld_get_image_header(i); break; }
		}
		Ivar hv = class_getInstanceVariable(object_getClass(self), "_headset");
		uint32_t* fn = fh ? (uint32_t*)((uintptr_t)fh + 0x22d904) : NULL;
		if (!fn || !hv || *fn != 0xaa1e03e2u) { write(2, "simshim: headset unblank not found\n", 35); return; }
		id hs = object_getIvar(self, hv);
		((void (*)(id, id)) fn)(self, hs);
		write(2, "simshim: display on (observers told)\n", 37);
		write(2, "simshim: boot unlock requested\n", 31);
	});
}
static void shim_sfb_presence_added(const struct mach_header* mh, intptr_t slide)
{
	static bool done;
	(void) mh; (void) slide;
	if (done)
		return;
	Class h = objc_getClass("SFBHeadset"), u = objc_getClass("SFBUserPresenceMonitor");
	Method hp = h ? class_getInstanceMethod(h, sel_registerName("isProximityPresent")) : NULL;
	Method ui = u ? class_getInstanceMethod(u, sel_registerName("initWithHeadset:queue:")) : NULL;
	if (!hp || !ui)
		return;
	done = true;
	shim_sfb_prox_orig = (Boolean (*)(id, SEL)) method_setImplementation(hp, (IMP) shim_sfb_prox);
	shim_sfb_upm_init_orig = (id (*)(id, SEL, id, id)) method_setImplementation(ui, (IMP) shim_sfb_upm_init);
	Class dc = objc_getClass("SFBDisplayController");
	Method sl = dc ? class_getInstanceMethod(dc, sel_registerName("setLockScreenController:")) : NULL;
	if (sl)
		shim_sfb_setlsc_orig = (void (*)(id, SEL, id)) method_setImplementation(sl, (IMP) shim_sfb_setlsc);
	write(2, "simshim: hooked SurfBoard headset presence\n", 43);
}
__attribute__((constructor)) static void shim_sfb_presence_init(void)
{
	const char* e = getenv("X86SIM_XR_PRESENCE");
	if (!strcmp(getprogname(), "SurfBoard") && !(e && *e == '0'))
		_dyld_register_func_for_add_image(shim_sfb_presence_added);
}

__attribute__((constructor)) static void shim_pb_init(void)
{
	const char* e = getenv("X86SIM_TV_SLEEP");
	if (!strcmp(getprogname(), "PineBoard") && !(e && *e == '1'))
		_dyld_register_func_for_add_image(shim_pb_added);
}

// x86Sim: button haptics. backboardd's BKButtonHapticsController enters a dispatch group, asks ButtonResolver
// -[BRButtonResolverController scheduleReadyNotificationOnDispatchQueue:withBlock:] and leaves the group in that block;
// every later haptics configuration waits on the group first (_configureAsyncWithBlock: -> dispatch_group_wait
// forever). ButtonResolver reports ready only once the button-haptics hardware answers, and there is none here: the
// first side-button press (lock) queued a configuration that never ran, and the unlock that followed froze the phone
// (SpringBoard's AnimationKit waited on it with the screen dimmed). The block now also runs 2 s after it was scheduled
// if ButtonResolver has not called it, and runs once either way: no hardware, zero haptic slots.
static IMP shim_br_ready_orig;
static void shim_br_ready(id self, SEL sel, dispatch_queue_t q, void (^blk)(void))
{
	if (!blk || !q) {
		((void (*)(id, SEL, dispatch_queue_t, void (^)(void))) shim_br_ready_orig)(self, sel, q, blk);
		return;
	}
	int* fired = calloc(1, sizeof(int));
	void (^b)(void) = Block_copy(blk);
	void (^once)(void) = ^{
		if (__sync_bool_compare_and_swap(fired, 0, 1))
			b();
	};
	((void (*)(id, SEL, dispatch_queue_t, void (^)(void))) shim_br_ready_orig)(self, sel, q, once);
	dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC), q, ^{
		if (__sync_bool_compare_and_swap(fired, 0, 1)) {
			write(2, "simshim: ButtonResolver not ready after 2 s (no button haptics hardware): ready block run\n", 90);
			b();
		}
	});
}
static void shim_br_added(const struct mach_header* mh, intptr_t slide)
{
	if (shim_br_ready_orig)
		return;
	Class c = objc_getClass("BRButtonResolverController");
	Method m = c ? class_getInstanceMethod(c, sel_registerName("scheduleReadyNotificationOnDispatchQueue:withBlock:")) : NULL;
	if (m)
		shim_br_ready_orig = method_setImplementation(m, (IMP) shim_br_ready);
}
__attribute__((constructor)) static void shim_br_init(void)
{
	_dyld_register_func_for_add_image(shim_br_added);
}

// x86Sim (arm64, Speed 11): iconservicesagent keeps its icon store (IconsCache/<uuid>/, which also holds the Metal
// shader cache __METAL_CACHE__ it points MTLSetShaderCachePath at) only if the store directory's owner is
// "_iconservices", the daemon's user on a device. Here every process runs as the host user, so the store was wiped
// at every launch ("one or more preconditions have been met to delete previous cache"): every boot re-rendered all
// icons and MTLCompilerService recompiled RenderBox's pipelines (~12 CPU-s, home 8-11 s later). In iconservicesagent
// only, a file owned by our own uid reports "_iconservices" as its owner account name.
static IMP shim_owner_orig[2];
static id shim_owner_name(id self, SEL sel, int k)
{
	id num = ((id (*)(id, SEL)) objc_msgSend)(self, sel_registerName("fileOwnerAccountID"));
	if (num && ((unsigned (*)(id, SEL)) objc_msgSend)(num, sel_registerName("unsignedIntValue")) == getuid())
		return (id) CFSTR("_iconservices");
	return ((id (*)(id, SEL)) shim_owner_orig[k])(self, sel);
}
static id shim_owner_name0(id self, SEL sel) { return shim_owner_name(self, sel, 0); }
static id shim_owner_name1(id self, SEL sel) { return shim_owner_name(self, sel, 1); }
static void shim_owner_added(const struct mach_header* mh, intptr_t slide)
{
	static const char* cls[2] = { "NSDictionary", "NSFileAttributes" };
	static const IMP imp[2] = { (IMP) shim_owner_name0, (IMP) shim_owner_name1 };
	SEL sel = sel_registerName("fileOwnerAccountName");
	for (int k = 0; k < 2; k++) {
		Class c = shim_owner_orig[k] ? Nil : objc_getClass(cls[k]);
		if (!c)
			continue;
		// only a method the class itself defines (NSFileAttributes may inherit NSDictionary's)
		unsigned n = 0;
		Method* ms = class_copyMethodList(c, &n);
		for (unsigned i = 0; i < n; i++)
			if (method_getName(ms[i]) == sel) {
				shim_owner_orig[k] = method_setImplementation(ms[i], imp[k]);
				char b[96]; int l = snprintf(b, sizeof b, "simshim: hooked %s fileOwnerAccountName\n", cls[k]); write(2, b, l);
			}
		free(ms);
	}
}
__attribute__((constructor)) static void shim_owner_init(void)
{
	if (!strcmp(getprogname(), "iconservicesagent"))
		_dyld_register_func_for_add_image(shim_owner_added);
}

// x86Sim (arm64, Speed 24): the simulator build of RunningBoard never suspends an app whose Info.plist lists the
// "audio" background mode (-[RBProcess _lock_suspend]: "Ignoring suspend because this process is simulated and has
// background audio capabilities"; a device suspends it unless it holds a running assertion, e.g. while it plays).
// Maps and Health stayed running in the background after every use (~1 GB each; jetsam only reclaims suspended
// processes). _lock_suspend is objc_direct (not swizzlable): -supportsBackgroundAudio answers NO when called from
// that one site, found by its log string in RunningBoard's __TEXT (the bl right before the cbz w0 that skips the
// message), so it holds for any runtime's build. The audio domain checks (RBPropertyDomainRestriction) see the
// real value.
static uintptr_t shim_rb_site;   // return address of _lock_suspend's [props supportsBackgroundAudio]
static IMP shim_rb_audio_orig[2];
static int shim_rb_valid_bundle(const char* s)
{
	if (!s || !*s)
		return 0;
	for (const char* p = s; *p; p++) {
		unsigned char c = (unsigned char) *p;
		int ok = (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-';
		if (!ok || (c == '.' && p[1] == '.'))
			return 0;
	}
	return 1;
}
// Keep background-audio apps running while libsimaudio holds an active output stream lock
// (standing in for mediaserverd's RunningBoard running assertion on a real iPhone); still suspend
// idle UIBackgroundModes:["audio"] apps (Maps, Health) once playback stops or after SIGKILL.
static int shim_rb_audio_stream_active(id self)
{
	const char* sock = getenv("X86SIM_AUDIO_SOCKET");
	if (!sock || !*sock)
		return 0;
	const char* slash = strrchr(sock, '/');
	if (!slash || slash == sock)
		return 0;
	SEL bsel = sel_registerName("bundleIdentifier");
	if (!((BOOL (*)(id, SEL, SEL)) objc_msgSend)(self, sel_registerName("respondsToSelector:"), bsel))
		return 0;
	id bid = ((id (*)(id, SEL)) objc_msgSend)(self, bsel);
	if (!bid || CFGetTypeID((CFTypeRef) bid) != CFStringGetTypeID())
		return 0;
	char bstr[128];
	if (!CFStringGetCString((CFStringRef) bid, bstr, sizeof bstr, kCFStringEncodingUTF8) || !shim_rb_valid_bundle(bstr))
		return 0;
	char lock_path[640];
	int n = snprintf(lock_path, sizeof lock_path, "%.*s/simaudio-out-bundle/%s.lock", (int) (slash - sock), sock, bstr);
	if (n <= 0 || (size_t) n >= sizeof lock_path)
		return 0;
	int fd = open(lock_path, O_RDONLY | O_CLOEXEC);
	if (fd < 0)
		return 0;
	int busy = (flock(fd, LOCK_EX | LOCK_NB) != 0 && (errno == EWOULDBLOCK || errno == EAGAIN));
	if (!busy)
		flock(fd, LOCK_UN);
	close(fd);
	return busy;
}
static BOOL shim_rb_audio(id self, SEL sel, int k, uintptr_t ret)
{
	BOOL r = ((BOOL (*)(id, SEL)) shim_rb_audio_orig[k])(self, sel);
	if (ret != shim_rb_site || !r)
		return r;
	if (shim_rb_audio_stream_active(self))
		return YES;
	static int n;
	if (n++ < 20)
		write(2, "simshim: RunningBoard suspends a background-audio app\n", 54);
	return NO;
}
__attribute__((noinline)) static BOOL shim_rb_audio0(id self, SEL sel) { return shim_rb_audio(self, sel, 0, (uintptr_t) __builtin_return_address(0)); }
__attribute__((noinline)) static BOOL shim_rb_audio1(id self, SEL sel) { return shim_rb_audio(self, sel, 1, (uintptr_t) __builtin_return_address(0)); }
static uintptr_t shim_rb_find_site(const struct mach_header* mh)
{
	unsigned long size = 0;
	const uint8_t* text = getsegmentdata((const struct mach_header_64*) mh, "__TEXT", &size);
	static const char msg[] = "Ignoring suspend because this process is simulated and has background audio";
	const uint8_t* str = text ? memmem(text, size, msg, sizeof msg - 1) : NULL;
	if (!str)
		return 0;
	while (str > text && str[-1])
		str--;   // the format string starts with "%{public}@ "
	const uint32_t* code = (const uint32_t*) text;
	for (unsigned long i = 1; i < size / 4; i++) {
		uint32_t add = code[i], adrp = code[i - 1];
		if ((add & 0xffc00000) != 0x91000000 || (adrp & 0x9f000000) != 0x90000000)
			continue;
		int64_t pg = ((int64_t) ((((adrp >> 5) & 0x7ffff) << 2) | ((adrp >> 29) & 3)) << 43) >> 31;
		uintptr_t target = (((uintptr_t) &code[i - 1]) & ~(uintptr_t) 0xfff) + pg + ((add >> 10) & 0xfff);
		if (target != (uintptr_t) str)
			continue;
		// back to "bl objc_msgSend; cbz w0" (the log-enabled checks are "bl; bl _OUTLINED; cbz w0")
		for (unsigned long j = i - 1; j > 1 && j + 24 > i; j--)
			if ((code[j] & 0xff00001f) == 0x34000000 && (code[j - 1] & 0xfc000000) == 0x94000000 &&
			    (code[j - 2] & 0xfc000000) != 0x94000000)
				return (uintptr_t) &code[j];
	}
	return 0;
}
static void shim_rb_added(const struct mach_header* mh, intptr_t slide)
{
	Dl_info di;
	if (shim_rb_site || !dladdr(mh, &di) || !strstr(di.dli_fname, "RunningBoard.framework/RunningBoard"))
		return;
	shim_rb_site = shim_rb_find_site(mh);
	if (!shim_rb_site) {
		write(2, "simshim: RunningBoard suspend site not found\n", 45);
		return;
	}
	static const char* cls[2] = { "RBBundleProperties", "RBLSBundleProperties" };
	static const IMP imp[2] = { (IMP) shim_rb_audio0, (IMP) shim_rb_audio1 };
	SEL sel = sel_registerName("supportsBackgroundAudio");
	for (int k = 0; k < 2; k++) {
		Class c = objc_getClass(cls[k]);
		unsigned n = 0;
		Method* ms = c ? class_copyMethodList(c, &n) : NULL;
		for (unsigned i = 0; i < n; i++)
			if (method_getName(ms[i]) == sel)
				shim_rb_audio_orig[k] = method_setImplementation(ms[i], imp[k]);
		free(ms);
	}
	char b[96]; int l = snprintf(b, sizeof b, "simshim: RunningBoard suspend site +0x%lx\n", (unsigned long) (shim_rb_site - (uintptr_t) mh)); write(2, b, l);
}
__attribute__((constructor)) static void shim_rb_init(void)
{
	if (!strcmp(getprogname(), "runningboardd"))
		_dyld_register_func_for_add_image(shim_rb_added);
}

// x86Sim: the Metal stand-in (host/metalhostd). MTLSimDriver marks its connections to com.apple.metal.simulator[.<proc>]
// as sim-to-host (xpc_connection_enable_sim2host_4sim: messages packed in the host's macOS XPC format, for the
// Mac-side SimMetalHost). Our service, metalhostd, runs inside the simulator on the simulator's libxpc, which drops
// such messages (the handshake failed with an XPC error), so those connections stay plain simulator connections.
// The same holds for com.apple.IOSurface.Remote (host/iosurfaced) and com.apple.FileProvider.sim2host
// (host/fpsim2host), com.apple.CoreSimulator.NearbyInteraction (host/nisimhost) and com.apple.modelmanager.simulator
// (host/mmhost, which relays FoundationModels to a Mac itself). iOS 27 may call enable_sim2host before the connection's name is set (MTLSimDriver, possibly
// IOSurface.Remote); sim2host framing on such an unnamed connection hung its first sync message
// (MTLCreateSystemDefaultDevice against metalhostd), so unnamed connections stay simulator connections too. Host
// services that really are forwarded set their name first.
extern void xpc_connection_enable_sim2host_4sim(xpc_connection_t c);
static void shim_xpc_connection_enable_sim2host_4sim(xpc_connection_t c)
{
	const char* name = xpc_connection_get_name(c);
	static int logged;
	if (getenv("X86SIM_SIMSHIM_XPC_LOG") && logged < 32) {
		logged++;
		fprintf(stderr, "simshim: enable_sim2host name=%s\n", name ? name : "(null)");
	}
	if (!name || strncmp(name, "com.apple.metal.simulator", 25) == 0 || strcmp(name, "com.apple.IOSurface.Remote") == 0 ||
	    strcmp(name, "com.apple.FileProvider.sim2host") == 0 || strcmp(name, "com.apple.CoreSimulator.NearbyInteraction") == 0 ||
	    strcmp(name, "com.apple.modelmanager.simulator") == 0)
		return;
	xpc_connection_enable_sim2host_4sim(c);
}
DYLD_INTERPOSE(shim_xpc_connection_enable_sim2host_4sim, xpc_connection_enable_sim2host_4sim)

// x86Sim: Shared-memory IOSurface control plane fast-path for "com.apple.IOSurface.Remote".
// Serves hot Lock/Unlock/GetPlaneState/UseCount/CategoryUseCount/IsInUse/BindAccel/SetPurgeable/
// GetYCbCrMatrix calls in-process via C11 atomics + seqlock, bypassing Mach/XPC traps
// through darlingserver and iosurfaced. Slow lifecycle/metadata calls and GPU-busy sync Locks fall
// through cleanly to iosurfaced XPC. Set X86SIM_IOSURFACE_SHM=0 (or X86SIM_IOSURFACE_LOG) to disable.
static _Atomic(IosurfShmTable*) g_iosurf_shm = NULL;
static _Atomic(uint32_t*) g_iosurf_pending = NULL;
static _Atomic int g_iosurf_shm_disabled = 0;
static pthread_mutex_t g_iosurf_shm_lock = PTHREAD_MUTEX_INITIALIZER;

static IosurfShmTable* iosurf_shm_get(void)
{
	if (atomic_load_explicit(&g_iosurf_shm_disabled, memory_order_relaxed))
		return NULL;
	IosurfShmTable* cur = atomic_load_explicit(&g_iosurf_shm, memory_order_acquire);
	if (cur)
		return cur;
	pthread_mutex_lock(&g_iosurf_shm_lock);
	cur = atomic_load_explicit(&g_iosurf_shm, memory_order_relaxed);
	if (!cur && !atomic_load_explicit(&g_iosurf_shm_disabled, memory_order_relaxed)) {
		const char* env = getenv("X86SIM_IOSURFACE_SHM");
		if ((env && strcmp(env, "0") == 0) || getenv("X86SIM_IOSURFACE_LOG") != NULL) {
			atomic_store_explicit(&g_iosurf_shm_disabled, 1, memory_order_relaxed);
		} else {
			int fd = open(IOSURF_SHM_PATH, O_RDWR);
			if (fd >= 0) {
				struct stat st;
				if (fstat(fd, &st) == 0 && (size_t)st.st_size >= sizeof(IosurfShmTable)) {
					void* m = mmap(NULL, sizeof(IosurfShmTable), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
					if (m != MAP_FAILED) {
						IosurfShmTable* tbl = (IosurfShmTable*)m;
						if (atomic_load_explicit(&tbl->magic, memory_order_acquire) == IOSURF_SHM_MAGIC &&
						    tbl->version == IOSURF_SHM_VERSION && tbl->slotCount == IOSURF_SHM_SLOTS) {
							cur = tbl;
							atomic_store_explicit(&g_iosurf_shm, tbl, memory_order_release);
						} else {
							munmap(m, sizeof(IosurfShmTable));
						}
					}
				}
				close(fd);
			}
			if (cur && !atomic_load_explicit(&g_iosurf_pending, memory_order_relaxed)) {
				int pfd = open(IOSURF_PENDING_PATH, O_RDONLY);
				if (pfd >= 0) {
					size_t psz = (size_t)IOSURF_PENDING_N * sizeof(uint32_t);
					struct stat pst;
					if (fstat(pfd, &pst) == 0 && (size_t)pst.st_size >= psz) {
						void* pm = mmap(NULL, psz, PROT_READ, MAP_SHARED, pfd, 0);
						if (pm != MAP_FAILED)
							atomic_store_explicit(&g_iosurf_pending, (uint32_t*)pm, memory_order_release);
					}
					close(pfd);
				}
			}
		}
	}
	pthread_mutex_unlock(&g_iosurf_shm_lock);
	return cur;
}

extern mach_port_t xpc_dictionary_copy_mach_send(xpc_object_t xdict, const char* key);
extern void xpc_dictionary_set_mach_send(xpc_object_t xdict, const char* key, mach_port_t value);

// x86Sim Inv 167 (C-P0-1): Per-process 32-entry LRU send-right cache for IOSurface Method 14
// (CreateMachPortWithOptions). iosurfaced reuses one receive right (s->port) per surface; caching
// a send right avoids 60 Hz XPC round-trips on swapchain IOSurfaces while evicting + deallocating
// before Method 3 (Release) preserves MACH_NOTIFY_NO_SENDERS semantics.
enum { IOSURF_PORT_CACHE_N = 32 };
typedef struct {
	uint32_t sid;
	uint32_t allocSize;
	uint32_t width;
	uint32_t height;
	mach_port_t port;
	uint64_t tick;
} IosurfPortCacheEntry;
static IosurfPortCacheEntry g_iosurf_port_cache[IOSURF_PORT_CACHE_N];
static uint64_t g_iosurf_port_tick = 0;
static pthread_mutex_t g_iosurf_port_lock = PTHREAD_MUTEX_INITIALIZER;

static void iosurf_port_cache_evict(uint32_t sid)
{
	if (!sid)
		return;
	mach_port_t old = MACH_PORT_NULL;
	pthread_mutex_lock(&g_iosurf_port_lock);
	for (int i = 0; i < IOSURF_PORT_CACHE_N; i++) {
		if (g_iosurf_port_cache[i].sid == sid) {
			old = g_iosurf_port_cache[i].port;
			memset(&g_iosurf_port_cache[i], 0, sizeof g_iosurf_port_cache[i]);
			break;
		}
	}
	pthread_mutex_unlock(&g_iosurf_port_lock);
	if (MACH_PORT_VALID(old))
		mach_port_deallocate(mach_task_self(), old);
}

static mach_port_t iosurf_port_cache_lookup(uint32_t sid, const SurfaceState* st)
{
	mach_port_t out = MACH_PORT_NULL;
	mach_port_t dead = MACH_PORT_NULL;
	pthread_mutex_lock(&g_iosurf_port_lock);
	for (int i = 0; i < IOSURF_PORT_CACHE_N; i++) {
		IosurfPortCacheEntry* e = &g_iosurf_port_cache[i];
		if (e->sid == sid) {
			if (e->allocSize == st->allocSize && e->width == st->width && e->height == st->height &&
			    MACH_PORT_VALID(e->port) &&
			    mach_port_mod_refs(mach_task_self(), e->port, MACH_PORT_RIGHT_SEND, 1) == KERN_SUCCESS) {
				e->tick = ++g_iosurf_port_tick;
				out = e->port;
			} else {
				dead = e->port;
				memset(e, 0, sizeof *e);
			}
			break;
		}
	}
	pthread_mutex_unlock(&g_iosurf_port_lock);
	if (MACH_PORT_VALID(dead))
		mach_port_deallocate(mach_task_self(), dead);
	return out;
}

static void iosurf_port_cache_insert(uint32_t sid, const SurfaceState* st, mach_port_t port)
{
	if (!sid || !MACH_PORT_VALID(port))
		return;
	mach_port_t evicted = MACH_PORT_NULL;
	pthread_mutex_lock(&g_iosurf_port_lock);
	int slot = -1;
	uint64_t oldest = UINT64_MAX;
	for (int i = 0; i < IOSURF_PORT_CACHE_N; i++) {
		if (g_iosurf_port_cache[i].sid == sid) {
			slot = i;
			break;
		}
		if (g_iosurf_port_cache[i].sid == 0 && oldest > 0) {
			slot = i;
			oldest = 0;
		} else if (oldest > 0 && g_iosurf_port_cache[i].tick < oldest) {
			oldest = g_iosurf_port_cache[i].tick;
			slot = i;
		}
	}
	if (slot >= 0) {
		evicted = g_iosurf_port_cache[slot].port;
		g_iosurf_port_cache[slot].sid = sid;
		g_iosurf_port_cache[slot].allocSize = st->allocSize;
		g_iosurf_port_cache[slot].width = st->width;
		g_iosurf_port_cache[slot].height = st->height;
		g_iosurf_port_cache[slot].port = port;
		g_iosurf_port_cache[slot].tick = ++g_iosurf_port_tick;
	} else {
		evicted = port;
	}
	pthread_mutex_unlock(&g_iosurf_port_lock);
	if (MACH_PORT_VALID(evicted))
		mach_port_deallocate(mach_task_self(), evicted);
}

static xpc_object_t iosurf_shm_fast_reply(xpc_object_t msg)
{
	if (!msg || xpc_get_type(msg) != XPC_TYPE_DICTIONARY)
		return NULL;
	uint64_t method = xpc_dictionary_get_uint64(msg, "Method");
	switch (method) {
	case 4: case 5: case 6: case 7: case 8: case 10: case 11: case 12: case 13: case 14:
	case 15: case 16: case 17: case 18: case 21:
	case 22: case 23: case 24: case 25: case 26:
		break;
	default:
		return NULL;
	}
	IosurfShmTable* tbl = iosurf_shm_get();
	if (!tbl)
		return NULL;
	uint32_t sid = (uint32_t)xpc_dictionary_get_uint64(msg, "SurfaceID");
	if (!sid)
		return NULL;
	if (method == 4) {
		uint64_t opts = xpc_dictionary_get_uint64(msg, "Options");
		if (!(opts & kIOSurfaceLockAvoidSync)) {
			_Atomic uint32_t* pend = (_Atomic uint32_t*)atomic_load_explicit(&g_iosurf_pending, memory_order_acquire);
			if (!pend)
				return NULL;
			uint32_t idx = sid % IOSURF_PENDING_N;
			if (atomic_load_explicit(&pend[idx], memory_order_acquire) != 0) {
				// Wait in-process for pending GPU command buffers on this surface (up to ~50 ms)
				// instead of bouncing through iosurfaced's dispatch_after XPC loop.
				bool ready = false;
				for (int spin = 0; spin < 16; spin++) {
					sched_yield();
					if (atomic_load_explicit(&pend[idx], memory_order_acquire) == 0) {
						ready = true;
						break;
					}
				}
				for (int poll = 0; !ready && poll < 120; poll++) {
					if (!iosurf_shm_is_alive(tbl, sid))
						return NULL;
					useconds_t delay_us = poll < 8 ? 50u : (poll < 24 ? 150u : 500u);
					usleep(delay_us);
					if (atomic_load_explicit(&pend[idx], memory_order_acquire) == 0) {
						ready = true;
						break;
					}
				}
				if (!ready)
					return NULL;
			}
		}
	}
	if (method == 10) {
		SurfaceState st;
		uint8_t propsBuf[IOSURF_PROPS_MAX];
		uint32_t propsLen = 0, seq = 0;
		IosurfShmSlot* slot = iosurf_shm_read_props(tbl, sid, &st, propsBuf, sizeof propsBuf, &propsLen, &seq);
		if (!slot)
			return NULL;
		xpc_object_t reply = xpc_dictionary_create(NULL, NULL, 0);
		if (!reply)
			return NULL;
		xpc_dictionary_set_data(reply, "PropertiesDictionary", propsBuf, propsLen);
		xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
		xpc_dictionary_set_uint64(reply, "ErrorCode", 0);
		return reply;
	}
	if (method == 11) {
		const char* propKey = xpc_dictionary_get_string(msg, "PropertyKey");
		if (!propKey)
			return NULL;
		size_t keyLen = strlen(propKey);
		bool ascii = keyLen > 0;
		for (size_t i = 0; i < keyLen; i++) {
			unsigned char ch = (unsigned char)propKey[i];
			if (ch < 0x20u || ch > 0x7eu) {
				ascii = false;
				break;
			}
		}
		if (!ascii)
			return NULL;
		SurfaceState st;
		uint8_t propsBuf[IOSURF_PROPS_MAX];
		uint32_t propsLen = 0, seq = 0;
		IosurfShmSlot* slot = iosurf_shm_read_props(tbl, sid, &st, propsBuf, sizeof propsBuf, &propsLen, &seq);
		if (!slot)
			return NULL;
		// IOCFSerialize(s->values, 1) stores CFString keys verbatim as raw UTF-8 bytes;
		// if propKey does not appear anywhere in propsBuf, RemoveValue is a provable no-op.
		if (memmem(propsBuf, propsLen, propKey, keyLen) != NULL)
			return NULL;
		xpc_object_t reply = xpc_dictionary_create(NULL, NULL, 0);
		if (!reply)
			return NULL;
		xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
		xpc_dictionary_set_uint64(reply, "ErrorCode", 0);
		return reply;
	}
	if (method == 12) {
		SurfaceState st;
		uint8_t propsBuf[IOSURF_PROPS_MAX];
		uint32_t propsLen = 0, seq = 0;
		IosurfShmSlot* slot = iosurf_shm_read_props(tbl, sid, &st, propsBuf, sizeof propsBuf, &propsLen, &seq);
		if (!slot || propsLen > 8)
			return NULL;
		xpc_object_t reply = xpc_dictionary_create(NULL, NULL, 0);
		if (!reply)
			return NULL;
		xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
		xpc_dictionary_set_uint64(reply, "ErrorCode", 0);
		return reply;
	}
	if (method == 14) {
		SurfaceState st;
		uint32_t seq = 0;
		IosurfShmSlot* slot = iosurf_shm_read_snapshot(tbl, sid, &st, -1, NULL, &seq);
		if (!slot)
			return NULL;
		mach_port_t p = iosurf_port_cache_lookup(sid, &st);
		if (!MACH_PORT_VALID(p))
			return NULL;
		if (atomic_load_explicit(&slot->seq, memory_order_acquire) != seq ||
		    atomic_load_explicit(&slot->alive, memory_order_acquire) == 0) {
			mach_port_deallocate(mach_task_self(), p);
			iosurf_port_cache_evict(sid);
			return NULL;
		}
		xpc_object_t reply = xpc_dictionary_create(NULL, NULL, 0);
		if (!reply) {
			mach_port_deallocate(mach_task_self(), p);
			return NULL;
		}
		xpc_dictionary_set_mach_send(reply, "MachPort", p);
		mach_port_deallocate(mach_task_self(), p);
		xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
		xpc_dictionary_set_uint64(reply, "ErrorCode", 0);
		return reply;
	}
	if (method == 18) {
		const char* propKey = xpc_dictionary_get_string(msg, "PropertyKey");
		if (!propKey || strcmp(propKey, "IOSurfaceColorSpace") != 0)
			return NULL;
		uint64_t cap = xpc_dictionary_get_uint64(msg, "BufferSize");
		SurfaceState st;
		uint8_t csBuf[IOSURF_CS_MAX];
		uint32_t csState = 0, csLen = 0, seq = 0;
		IosurfShmSlot* slot = iosurf_shm_read_colorspace(tbl, sid, &st, &csState, csBuf, sizeof csBuf, &csLen, &seq);
		if (!slot)
			return NULL;
		xpc_object_t reply = xpc_dictionary_create(NULL, NULL, 0);
		if (!reply)
			return NULL;
		uint64_t kr = 0;
		if (csState == IOSURF_CACHE_ABSENT) {
			kr = 0xE00002F0u; // kIOReturnNotFound
		} else {
			xpc_dictionary_set_uint64(reply, "BufferSize", csLen);
			if (csLen > cap) {
				kr = 0xE00002C3u; // kIOReturnNoSpace
			} else {
				xpc_dictionary_set_data(reply, "Buffer", csBuf, csLen);
			}
		}
		xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
		xpc_dictionary_set_uint64(reply, "ErrorCode", kr);
		return reply;
	}
	if (method == 21) {
		SurfaceState st;
		IosurfBulkSnapshot bulk;
		uint32_t seq = 0;
		IosurfShmSlot* slot = iosurf_shm_read_bulk(tbl, sid, &st, &bulk, &seq);
		if (!slot)
			return NULL;
		xpc_object_t reply = xpc_dictionary_create(NULL, NULL, 0);
		if (!reply)
			return NULL;
		if (bulk.state == IOSURF_BULK_SCALAR && bulk.mask) {
			for (uint32_t i = 0; i < IOSURF_BULK_COUNT; i++) {
				if (!(bulk.mask & (1u << i)))
					continue;
				const char* key = kIosurfBulkKeys[i];
				switch (bulk.kind[i]) {
				case IOSURF_VAL_UINT64:
					xpc_dictionary_set_uint64(reply, key, bulk.val[i]);
					break;
				case IOSURF_VAL_INT64:
					xpc_dictionary_set_int64(reply, key, (int64_t)bulk.val[i]);
					break;
				case IOSURF_VAL_BOOL:
					xpc_dictionary_set_bool(reply, key, bulk.val[i] != 0);
					break;
				case IOSURF_VAL_DOUBLE: {
					double dv = 0.0;
					memcpy(&dv, &bulk.val[i], sizeof dv);
					xpc_dictionary_set_double(reply, key, dv);
					break;
				}
				case IOSURF_VAL_DATA:
					if ((uint32_t)bulk.dataOff[i] + (uint32_t)bulk.dataLen[i] <= bulk.blobUsed) {
						xpc_dictionary_set_data(reply, key, bulk.blob + bulk.dataOff[i], bulk.dataLen[i]);
					}
					break;
				default:
					break;
				}
			}
		}
		xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
		xpc_dictionary_set_uint64(reply, "ErrorCode", 0);
		return reply;
	}
	int planeIdx = -1;
	if (method == 6) {
		uint64_t pi = xpc_dictionary_get_uint64(msg, "PlaneIndex");
		if (pi >= IOSURF_MAXPLANES)
			return NULL;
		planeIdx = (int)pi;
	}
	uint64_t cat = 0;
	if (method >= 22 && method <= 25) {
		cat = xpc_dictionary_get_uint64(msg, "Category");
		if (cat >= 16)
			return NULL;
	}
	SurfaceState st;
	PlaneState pl;
	uint32_t epoch = 0;
	IosurfShmSlot* slot = iosurf_shm_read_snapshot_epoch(tbl, sid, &st, planeIdx, &pl, NULL, &epoch);
	if (!slot)
		return NULL;

	// Allocate the reply before any epoch-checked atomic mutation so OOM can never trigger a
	// post-mutation XPC fallback. Epoch-tagged 64-bit CAS guarantees zero cross-surface corruption
	// on slot reuse and zero double-mutation when concurrent metadata writes bump slot->seq.
	xpc_object_t reply = xpc_dictionary_create(NULL, NULL, 0);
	if (!reply)
		return NULL;

	bool boolVal = false;
	uint64_t u64Val = 0;
	switch (method) {
	case 4:  // Lock (GPU idle or AvoidSync)
	case 6:  // GetPlaneState
	case 7:  // BindAccel
		break;
	case 5:  // Unlock
		if (!(xpc_dictionary_get_uint64(msg, "Options") & 1)) {
			uint32_t newSeed = 0;
			if (!iosurf_shm_inc_epoch(&slot->seed, epoch, &newSeed))
				goto fail;
			st.seed = newSeed;
		}
		break;
	case 8:  // NeedsBindAccelerator
		boolVal = false;
		break;
	case 13: // SetPurgeable
		u64Val = 0;
		break;
	case 15: // IncrementUseCount
		if (!iosurf_shm_inc_epoch(&slot->useCount, epoch, NULL))
			goto fail;
		break;
	case 16: // DecrementUseCount
		if (iosurf_shm_dec_sat_epoch(&slot->useCount, epoch) == IOSURF_CAS_STALE)
			goto fail;
		break;
	case 17: { // IsInUse
		uint32_t u = 0;
		if (!iosurf_shm_load_epoch(&slot->useCount, epoch, &u))
			goto fail;
		boolVal = u > 0;
		break;
	}
	case 22: // IncrementCategoryUseCount
		if (!iosurf_shm_inc_epoch(&slot->catUse[cat], epoch, NULL))
			goto fail;
		if (!iosurf_shm_inc_epoch(&slot->useCount, epoch, NULL))
			goto fail;
		break;
	case 23: { // DecrementCategoryUseCount
		int rc = iosurf_shm_dec_sat_epoch(&slot->catUse[cat], epoch);
		if (rc == IOSURF_CAS_STALE)
			goto fail;
		if (rc == IOSURF_CAS_OK &&
		    iosurf_shm_dec_sat_epoch(&slot->useCount, epoch) == IOSURF_CAS_STALE)
			goto fail;
		break;
	}
	case 24: { // IsInUseForCategory
		uint32_t cu = 0;
		if (!iosurf_shm_load_epoch(&slot->catUse[cat], epoch, &cu))
			goto fail;
		boolVal = cu > 0;
		break;
	}
	case 25: { // IsInUseForOtherCategories
		uint32_t u = 0, cu = 0;
		if (!iosurf_shm_load_epoch(&slot->useCount, epoch, &u) ||
		    !iosurf_shm_load_epoch(&slot->catUse[cat], epoch, &cu))
			goto fail;
		boolVal = u > cu;
		break;
	}
	case 26: // GetYCbCrMatrix
		u64Val = atomic_load_explicit(&slot->yuvMatrix, memory_order_acquire);
		if (atomic_load_explicit(&slot->epoch, memory_order_acquire) != epoch)
			goto fail;
		break;
	default:
		goto fail;
	}

	if (method == 6)
		xpc_dictionary_set_data(reply, "PlaneState", &pl, sizeof pl);
	else if (method == 8)
		xpc_dictionary_set_bool(reply, "NeedsBindAccelerator", boolVal);
	else if (method == 13)
		xpc_dictionary_set_uint64(reply, "OldState", u64Val);
	else if (method == 17 || method == 24 || method == 25)
		xpc_dictionary_set_bool(reply, "IsInUse", boolVal);
	else if (method == 26)
		xpc_dictionary_set_uint64(reply, "YCbCrMatrixIndex", u64Val);
	xpc_dictionary_set_data(reply, "SurfaceState", &st, sizeof st);
	xpc_dictionary_set_uint64(reply, "ErrorCode", 0);
	return reply;

fail:
	xpc_release(reply);
	return NULL;
}

enum { IOSURF_CONN_RING = 16 };
static _Atomic(void*) g_iosurf_conns[IOSURF_CONN_RING];
static _Atomic uint32_t g_iosurf_conn_cursor = 0;

static bool is_iosurf_conn(xpc_connection_t c)
{
	if (!c)
		return false;
	const char* name = xpc_connection_get_name(c);
	if (name && name[0] == 'c' && strcmp(name, "com.apple.IOSurface.Remote") == 0)
		return true;
	for (uint32_t i = 0; i < IOSURF_CONN_RING; i++) {
		if (atomic_load_explicit(&g_iosurf_conns[i], memory_order_relaxed) == (void*)c)
			return true;
	}
	return false;
}

extern xpc_connection_t x86_xpc_connection_create_mach_service(const char* name, dispatch_queue_t q, uint64_t flags)
	__asm__("_xpc_connection_create_mach_service");

static xpc_connection_t shim_xpc_create_mach_service(const char* name, dispatch_queue_t q, uint64_t flags)
{
	xpc_connection_t c = x86_xpc_connection_create_mach_service(name, q, flags);
	if (c && name && name[0] == 'c' && strcmp(name, "com.apple.IOSurface.Remote") == 0) {
		uint32_t idx = atomic_fetch_add_explicit(&g_iosurf_conn_cursor, 1u, memory_order_relaxed) % IOSURF_CONN_RING;
		atomic_store_explicit(&g_iosurf_conns[idx], (void*)c, memory_order_release);
	}
	return c;
}
DYLD_INTERPOSE(shim_xpc_create_mach_service, x86_xpc_connection_create_mach_service)

typedef struct {
	xpc_handler_t handler;
	xpc_object_t reply;
} iosurf_async_reply_ctx;

static void iosurf_deliver_async_reply(void* raw)
{
	iosurf_async_reply_ctx* ctx = (iosurf_async_reply_ctx*)raw;
	if (ctx->handler) {
		ctx->handler(ctx->reply);
		Block_release(ctx->handler);
	}
	xpc_release(ctx->reply);
	free(ctx);
}

static void shim_xpc_send_with_reply(xpc_connection_t c, xpc_object_t msg, dispatch_queue_t q, xpc_handler_t handler)
{
	if (is_iosurf_conn(c) && msg && xpc_get_type(msg) == XPC_TYPE_DICTIONARY) {
		if (xpc_dictionary_get_uint64(msg, "Method") == 3)
			iosurf_port_cache_evict((uint32_t)xpc_dictionary_get_uint64(msg, "SurfaceID"));
		if (handler) {
			xpc_object_t fast = iosurf_shm_fast_reply(msg);
			if (fast) {
				iosurf_async_reply_ctx* ctx = (iosurf_async_reply_ctx*)malloc(sizeof *ctx);
				if (ctx) {
					ctx->handler = (xpc_handler_t)Block_copy(handler);
					ctx->reply = fast;
					dispatch_queue_t target = q ? q : dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0);
					dispatch_async_f(target, ctx, iosurf_deliver_async_reply);
					return;
				}
				xpc_release(fast);
			}
		}
	}
	xpc_connection_send_message_with_reply(c, msg, q, handler);
}
DYLD_INTERPOSE(shim_xpc_send_with_reply, xpc_connection_send_message_with_reply)

static xpc_object_t shim_xpc_send_sync(xpc_connection_t c, xpc_object_t msg)
{
	uint64_t method = 0;
	uint32_t sid = 0;
	bool is_iosurf = is_iosurf_conn(c);
	if (is_iosurf && msg && xpc_get_type(msg) == XPC_TYPE_DICTIONARY) {
		method = xpc_dictionary_get_uint64(msg, "Method");
		sid = (uint32_t)xpc_dictionary_get_uint64(msg, "SurfaceID");
		if (method == 3 && sid) {
			iosurf_port_cache_evict(sid);
		} else {
			xpc_object_t fast = iosurf_shm_fast_reply(msg);
			if (fast)
				return fast;
		}
	}
	xpc_object_t reply = xpc_connection_send_message_with_reply_sync(c, msg);
	if (is_iosurf && method == 14 && sid && reply && xpc_get_type(reply) == XPC_TYPE_DICTIONARY &&
	    xpc_dictionary_get_uint64(reply, "ErrorCode") == 0) {
		IosurfShmTable* tbl = iosurf_shm_get();
		if (tbl) {
			SurfaceState st;
			uint32_t seq = 0;
			if (iosurf_shm_read_snapshot(tbl, sid, &st, -1, NULL, &seq)) {
				mach_port_t cached = xpc_dictionary_copy_mach_send(reply, "MachPort");
				if (MACH_PORT_VALID(cached)) {
					if (iosurf_shm_is_alive(tbl, sid))
						iosurf_port_cache_insert(sid, &st, cached);
					else
						mach_port_deallocate(mach_task_self(), cached);
				}
			}
		}
	}
	return reply;
}
DYLD_INTERPOSE(shim_xpc_send_sync, xpc_connection_send_message_with_reply_sync)

// x86Sim: diagnostics, opt-in. Apps get no log file from launchd here; if the Darling file
// /private/var/tmp/x86sim-stderr-progs (~/.darling/private/var/tmp/) lists a process name (comma-separated, e.g.
// "Preferences,Photos,Maps"), that process sends stderr, and its os_log (DT mode), to
// /private/var/tmp/x86sim-<name>.log. Off by default: DT mode also streams to diagnosticd (see X86SIM_NODT).
static void shim_quiet_os_log(void)
{
	// x86Sim: every process logs as in Apple's simulator: into its firehose buffer, which the runtime's logd drains into
	// the device's data/var/db/diagnostics and diagnosticd streams live (logd, logd_helper and diagnosticd are
	// the boot's MIN jobs on every platform). Readers: OSLogStore (tests/apps/sdkcov func:OSLog), `log stream` in the
	// phone, and testmanagerd's signpost listener: XCTApplicationLaunchMetric measures a launch from SpringBoard's
	// com.apple.FrontBoard / com.apple.app_launch_measurement AppLaunch intervals (begun in SpringBoard, ended in the
	// app), so with SpringBoard quiet it recorded nothing.
	// X86SIM_OS_LOG=off (the boot writes /private/var/tmp/x86sim-os-log-off; apps that RunningBoard starts don't
	// get our environment) brings back the old quiet mode: os_log off everywhere but in installed apps (and their
	// extensions: data/Containers/Bundle/Application/...). libtrace reads OS_ACTIVITY_MODE at its first log call,
	// after this constructor. (Before logd and diagnosticd were jobs, each message of a process with os_log on looked
	// up com.apple.diagnosticd: ~45,000 failed lookups in a few minutes, the reason for the quiet mode.)
	// X86SIM_OS_LOG=off (writes /private/var/tmp/x86sim-os-log-off) silences system daemons while keeping os_log on in
	// installed apps (for OSLogStore tests). X86SIM_OS_LOG=none (writes /private/var/tmp/x86sim-os-log-none) silences
	// os_log in installed apps too (eliminating UIKit/RemoteTextInput firehose churn in headless/CI benchmarks).
	int quiet_all = access("/private/var/tmp/x86sim-os-log-none", F_OK) == 0;
	if (!quiet_all && access("/private/var/tmp/x86sim-os-log-off", F_OK) != 0)
		return;
	char exe[1024];
	uint32_t exelen = sizeof exe;
	if (!quiet_all && _NSGetExecutablePath(exe, &exelen) == 0 && strstr(exe, "/Containers/Bundle/Application/")) {
		if (!getenv("OS_ACTIVITY_MODE") && !getenv("OS_ACTIVITY_DT_MODE"))
			g_quiet_apple_app_logs = 1;
		return;
	}
	if (!getenv("OS_ACTIVITY_MODE") && !getenv("OS_ACTIVITY_DT_MODE"))
		setenv("OS_ACTIVITY_MODE", "disable", 1);
}

__attribute__((constructor)) static void shim_app_stderr_init(void)
{
	char buf[1024] = "";
	int lf = open("/private/var/tmp/x86sim-stderr-progs", O_RDONLY);
	ssize_t got = lf >= 0 ? read(lf, buf, sizeof buf - 1) : 0;
	if (lf >= 0)
		close(lf);
	buf[got > 0 ? got : 0] = 0;
	for (char* q = buf; *q; q++) if (*q == '\n' || *q == ' ') *q = ',';
	const char* p = getprogname();
	size_t n = strlen(p);
	for (const char* s = buf; *s; ) {
		const char* e = strchr(s, ',');
		size_t l = e ? (size_t) (e - s) : strlen(s);
		// x86Sim: "name+" also turns on info/debug messages (OS_ACTIVITY_MODE=debug)
		int dbg = l > 0 && s[l - 1] == '+';
		if (dbg) l--;
		if (l == n && !strncmp(s, p, n)) {
			// x86Sim: launchd jobs get OS_ACTIVITY_MODE=disable (mksimdevice), which also silences DT mode
			if (dbg) setenv("OS_ACTIVITY_MODE", "debug", 1);
			else if (getenv("OS_ACTIVITY_MODE") && !strcmp(getenv("OS_ACTIVITY_MODE"), "disable")) unsetenv("OS_ACTIVITY_MODE");
			char path[256];
			snprintf(path, sizeof path, "/private/var/tmp/x86sim-%s.log", p);
			int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0644);
			if (fd >= 0) { dup2(fd, 2); close(fd); setenv("OS_ACTIVITY_DT_MODE", "1", 1); }
			break;
		}
		if (!e)
			break;
		s = e + 1;
	}
	shim_quiet_os_log();
}


// x86Sim (agents): host/simax, the accessibility reader agents read the screen through (x86sim snapshot, the MCP
// server's snapshot / tap tools), runs in every process with UIKit: apps, SpringBoard, view services. It links UIKit
// and WebKit, so it is not inserted everywhere: processes that have UIKitCore at launch dlopen it here
// (X86SIM_AX_DYLIB, set by mksimdevice; X86SIM_AX_OFF=1 turns it off).
static void shim_ax_load(void* ax)
{
	if (!dlopen((const char*) ax, RTLD_NOW | RTLD_LOCAL)) {
		char b[512]; int k = snprintf(b, sizeof b, "simshim: simax: %s\n", dlerror() ?: "dlopen failed"); write(2, b, k);
	}
}

static int shim_is_uikitcore(const char* n)
{
	size_t l = n ? strlen(n) : 0;
	return l >= 10 && !strcmp(n + l - 10, "/UIKitCore");
}

// UIKit loaded after launch: a Unity app's executable links no UIKit; its main() loads UnityFramework, which does.
// dlopen is not allowed inside dyld's add-image callback, so it waits for the main queue (UIApplicationMain's run loop);
// simax then starts itself in the running app.
static void shim_ax_added(const struct mach_header* mh, intptr_t slide)
{
	static int queued;
	Dl_info di;
	(void) slide;
	if (queued || !dladdr(mh, &di) || !shim_is_uikitcore(di.dli_fname))
		return;
	queued = 1;
	dispatch_async_f(dispatch_get_main_queue(), (void*) getenv("X86SIM_AX_DYLIB"), shim_ax_load);
}

__attribute__((constructor)) static void shim_ax_init(void)
{
	const char* ax = getenv("X86SIM_AX_DYLIB");
	if (!ax || !*ax || getenv("X86SIM_AX_OFF"))
		return;
	for (uint32_t i = 0; i < _dyld_image_count(); i++) {
		if (shim_is_uikitcore(_dyld_get_image_name(i))) {
			shim_ax_load((void*) ax);
			return;
		}
	}
	_dyld_register_func_for_add_image(shim_ax_added);
}

// Wave S Virtual Hardware Suite (host/simhw/libsimhw.dylib): loaded lazily into simulator apps
// and hooked daemons whenever $X86SIM_SIMHW_DIR contains any active virtual hardware config
// (cam.json, ble.json, storekit/storekit-local.json, apns-queue.jsonl, auth.json, motion.json).
static int shim_simhw_has_config(const char* dir)
{
	static const char* const files[] = {
		"cam.json",
		"ble.json",
		"storekit/storekit-local.json",
		"apns-queue.jsonl",
		"auth.json",
		"motion.json",
	};
	struct stat st;
	char p[1024];
	for (size_t i = 0; i < sizeof(files) / sizeof(files[0]); i++) {
		int n = snprintf(p, sizeof(p), "%s/%s", dir, files[i]);
		if (n > 0 && (size_t) n < sizeof(p) && stat(p, &st) == 0 && st.st_size > 0)
			return 1;
	}
	return 0;
}

__attribute__((constructor)) static void shim_simhw_init(void)
{
	const char* lib = getenv("X86SIM_SIMHW_DYLIB");
	if (!lib || !*lib || getenv("X86SIM_SIMHW_OFF"))
		return;
	const char* dir = getenv("X86SIM_SIMHW_DIR");
	char fallback[1024];
	if (!dir || !*dir) {
		const char* home = getenv("HOME");
		if (home && *home) {
			int n = snprintf(fallback, sizeof(fallback), "%s/tmp/x86sim-simhw", home);
			if (n > 0 && (size_t) n < sizeof(fallback))
				dir = fallback;
		}
	}
	if (!dir || !*dir)
		dir = "/tmp/x86sim-simhw";
	if (!shim_simhw_has_config(dir))
		return;
	void* h = dlopen(lib, RTLD_NOW | RTLD_LOCAL);
	if (!h) {
		char b[512];
		int k = snprintf(b, sizeof(b), "simshim: simhw: %s\n", dlerror() ?: "dlopen failed");
		write(2, b, (size_t) k);
		return;
	}
	void (*start)(const char*) = (void (*)(const char*)) dlsym(h, "simhw_start_all");
	if (start)
		start(dir);
}

// x86Sim (Web Inspector): webinspectord's debugger socket. The job (com.apple.webinspectord) declares a launchd socket
// (SecureSocketWithKey RWI_LISTEN_SOCKET, the socket Safari's Develop menu connects to on a Mac). launchd_sim binds it in
// a mkdtemp directory of the device's /private/var/tmp, which on the host is longer than a sun_path: Darling truncates it
// (com.apple.launchd.XXXXXXXXXX/com.apple.t, the same for every such socket of a job), and launchd_sim refuses
// SockPathName. mksimdevice drops the Sockets entry and sets X86SIM_RWI_SOCKET, a short path in the host's
// /run/user/<uid> (/Volumes/SystemRoot/run/user/... inside), and this binds the listener there instead of asking launchd:
// -[_RWITCPServer _listenOnLaunchdProvidedSocket:] is launch_activate_socket(name), the first fd into _listenSocket,
// then _createListenDispatchSource (WebInspector.framework, iOS 27.2). The launcher's RWI client
// (tools/launcher/core/src/rwi.rs) connects to it from the host.
static BOOL (*shim_rwi_listen_orig)(id, SEL, const char*);
static BOOL shim_rwi_listen(id self, SEL sel, const char* name)
{
	const char* path = getenv("X86SIM_RWI_SOCKET");
	Ivar iv = class_getInstanceVariable(object_getClass(self), "_listenSocket");
	if (!path || !*path || !iv || strlen(path) >= sizeof(((struct sockaddr_un*) 0)->sun_path))
		return shim_rwi_listen_orig(self, sel, name);
	char b[300];
	int s = socket(AF_UNIX, SOCK_STREAM, 0), k;
	struct sockaddr_un a;
	memset(&a, 0, sizeof a);
	a.sun_family = AF_UNIX;
	strlcpy(a.sun_path, path, sizeof a.sun_path);
	unlink(path);
	if (s < 0 || bind(s, (struct sockaddr*) &a, sizeof a) < 0 || listen(s, 16) < 0) {
		k = snprintf(b, sizeof b, "simshim: webinspectord socket %s: %s\n", path, strerror(errno));
		write(2, b, k);
		if (s >= 0)
			close(s);
		return NO;
	}
	chmod(path, 0600);
	fcntl(s, F_SETFD, FD_CLOEXEC);
	*(int*) ((char*) (void*) self + ivar_getOffset(iv)) = s;
	k = snprintf(b, sizeof b, "simshim: webinspectord listens on %s (for %s)\n", path, name ? name : "?");
	write(2, b, k);
	return ((BOOL (*)(id, SEL)) objc_msgSend)(self, sel_registerName("_createListenDispatchSource"));
}
static void shim_rwi_added(const struct mach_header* mh, intptr_t slide)
{
	static bool done;
	if (done)
		return;
	Class c = objc_getClass("_RWITCPServer");
	Method m = c ? class_getInstanceMethod(c, sel_registerName("_listenOnLaunchdProvidedSocket:")) : NULL;
	if (!m)
		return;
	done = true;
	shim_rwi_listen_orig = (BOOL (*)(id, SEL, const char*)) method_setImplementation(m, (IMP) shim_rwi_listen);
	write(2, "simshim: hooked _RWITCPServer _listenOnLaunchdProvidedSocket:\n", 62);
}
__attribute__((constructor)) static void shim_rwi_init(void)
{
	if (getenv("X86SIM_RWI_SOCKET"))
		_dyld_register_func_for_add_image(shim_rwi_added);
}

#if defined(__arm64__)
// x86Sim (Wave 23B Rank 1): opt-in direct in-process libvkmtl.dylib (X86SIM_DIRECT_VKMTL).
// Patches MTLCreateSystemDefaultDevice / MTLCopyAllDevices in Metal.framework (private shared-cache text
// mapping) to lazily dlopen libvkmtl.dylib and talk straight to the host mtlvk daemon over AF_UNIX,
// bypassing MTLSimDriver + darlingserver Mach IPC + metalhostd.
static int shim_direct_vkmtl_match(const char* list, const char* prog)
{
	if (!list || !*list || !prog || !*prog)
		return 0;
	if (!strcmp(prog, "metalhostd") || !strcmp(prog, "iosurfaced") || !strcmp(prog, "MTLCompilerService"))
		return 0;
	if (!strcmp(list, "1") || !strcmp(list, "all"))
		return 1;
	size_t n = strlen(prog);
	for (const char* s = list; *s; ) {
		const char* e = strchr(s, ',');
		size_t l = e ? (size_t) (e - s) : strlen(s);
		if (l == n && !strncmp(s, prog, n))
			return 1;
		if (!e)
			break;
		s = e + 1;
	}
	return 0;
}

static int shim_vkmtl_patch_entry(void* fn, void* ours)
{
	if (!fn || !ours)
		return 0;
	uintptr_t page = (uintptr_t) fn & ~(uintptr_t) 4095;
	if (mprotect((void*) page, 8192, PROT_READ | PROT_WRITE) != 0)
		return 0;
	uint32_t* w = (uint32_t*) fn;
	w[0] = 0x58000050u; // ldr x16, #8
	w[1] = 0xd61f0200u; // br x16
	memcpy(&w[2], &ours, sizeof(ours));
	mprotect((void*) page, 8192, PROT_READ | PROT_EXEC);
	sys_icache_invalidate(fn, 16);
	return 1;
}

static id (*shim_vkmtl_create_fn)(void);
static id (*shim_vkmtl_copy_all_fn)(void);
static pthread_once_t shim_vkmtl_load_once = PTHREAD_ONCE_INIT;

static void shim_vkmtl_load_dylib(void)
{
	const char* path = getenv("X86SIM_VKMTL_DYLIB");
	if (!path || !*path)
		return;
	void* h = dlopen(path, RTLD_NOW | RTLD_LOCAL);
	if (!h) {
		char b[512];
		int k = snprintf(b, sizeof b, "simshim: direct vkmtl dlopen(%s): %s\n", path, dlerror() ?: "failed");
		write(2, b, k);
		return;
	}
	void (*set_direct)(int) = (void (*)(int)) dlsym(h, "VKMTLSetDirectMode");
	if (set_direct)
		set_direct(1);
	shim_vkmtl_create_fn = (id (*)(void)) dlsym(h, "VKMTLCreateSystemDefaultDevice");
	shim_vkmtl_copy_all_fn = (id (*)(void)) dlsym(h, "VKMTLCopyAllDevices");
}

static id shim_vkmtl_tramp_create(void)
{
	pthread_once(&shim_vkmtl_load_once, shim_vkmtl_load_dylib);
	return shim_vkmtl_create_fn ? shim_vkmtl_create_fn() : nil;
}

static id shim_vkmtl_tramp_copy_all(void)
{
	pthread_once(&shim_vkmtl_load_once, shim_vkmtl_load_dylib);
	if (shim_vkmtl_copy_all_fn)
		return shim_vkmtl_copy_all_fn();
	Class arr = objc_getClass("NSArray");
	return arr ? ((id (*)(id, SEL)) objc_msgSend)(((id (*)(id, SEL)) objc_msgSend)((id) arr, sel_registerName("alloc")), sel_registerName("init")) : nil;
}

static int shim_vkmtl_try_hook(void)
{
	static atomic_int hooked;
	if (atomic_load_explicit(&hooked, memory_order_acquire))
		return 1;
	void* real_create = dlsym(RTLD_DEFAULT, "MTLCreateSystemDefaultDevice");
	if (!real_create)
		return 0;
	if (atomic_exchange_explicit(&hooked, 1, memory_order_acq_rel))
		return 1;
	void* real_all = dlsym(RTLD_DEFAULT, "MTLCopyAllDevices");
	int n = shim_vkmtl_patch_entry(real_create, (void*) shim_vkmtl_tramp_create);
	if (real_all)
		n += shim_vkmtl_patch_entry(real_all, (void*) shim_vkmtl_tramp_copy_all);
	char b[160];
	int k = snprintf(b, sizeof b, "simshim: direct vkmtl hooked %d Metal entry points in %s (pid %d)\n", n, getprogname(), (int) getpid());
	write(2, b, k);
	return 1;
}

static void shim_vkmtl_added(const struct mach_header* mh, intptr_t slide)
{
	(void) mh;
	(void) slide;
	shim_vkmtl_try_hook();
}

__attribute__((constructor)) static void shim_direct_vkmtl_init(void)
{
	const char* list = getenv("X86SIM_DIRECT_VKMTL");
	const char* dylib = getenv("X86SIM_VKMTL_DYLIB");
	if (!dylib || !*dylib || !shim_direct_vkmtl_match(list, getprogname()))
		return;
	if (!shim_vkmtl_try_hook())
		_dyld_register_func_for_add_image(shim_vkmtl_added);
}
#endif
