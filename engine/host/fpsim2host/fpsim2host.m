// x86Sim: stand-in for the Mac host's FileProvider simulator support service, com.apple.FileProvider.sim2host.
//
// In an iOS simulator, FileProvider (fileproviderd, its extensions, apps) sends the file operations a simulator process
// can't do itself to the host's fileproviderd: open by file id, openat/mkdirat/unlinkat/renameat on behalf of the
// extension, xattrs, dataless files... (+[FPDaemonConnection simulatorHostConnection], the NSXPCInterface from
// FPSimulatorSupportInterface()). There is no Mac here: this simulator job (x86sim-ctl boot: com.x86sim.fpsim2host,
// MachServices com.apple.FileProvider.sim2host; simshim keeps the connection a simulator one) does them in-process.
// Without it the On My iPhone extension failed "can't resolve did=... [78: Function not implemented]" and Files could
// not open any document.
//
// The calls are handled in -forwardInvocation: with the protocol's own method signatures, so argument types come from
// FileProvider itself. Every method's signature is logged at start (data/var/log/fpsim2host.log), and every call.
// All 16 methods are answered: open by id, openat/mkdirat/unlinkat/
// renameat, xattrs, package lookup (FileProvider's own fpfs_pkg_path_lookup on the path), directory entries
// (getattrlistbulk records), dataless files (SF_DATALESS + sparse logical size; materialize copies the content in and
// clears the flag), purgeable and sync-root marks (kept in xattrs), materialization handlers.
//
// Dataless faults: on a Mac the host kernel's upcall for a dataless item under a registered URL reaches the host's
// fileproviderd, which calls the simulator fileproviderd's FPSimulatorMaterializationHandler (materializeURL:withInfo:
// completionHandler:) and lets the faulting thread go on when it answers. Here Darling's open() faults (libsystem_kernel
// helper/misc/dataless.c) and sends the request (operation, pid, path) to the Unix socket /private/var/run/com.x86sim.nspace
// this job listens on; the handler of the deepest registered URL enclosing the path is called with an
// NSFileProvidingInfo as the host builds it (the faulting process's audit token, the kernel operation) and its answer
// (0 or an errno) goes back to the waiting open.
#import <Foundation/Foundation.h>
#include <objc/runtime.h>
#include <objc/message.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <sys/stat.h>
#include <sys/xattr.h>
#include <sys/mount.h>
#include <sys/attr.h>
#include <sys/ioccom.h>
int ffsctl(int, unsigned long, void*, unsigned int);   // sys/fsctl.h (not in the simulator SDKs)
#include <stdbool.h>
#include <ftw.h>
#include <stdio.h>

#include <dlfcn.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <signal.h>
// one file flag set / cleared as APFS does it (in the kernel, atomically): through FSIOC_CAS_BSDFLAGS, retried while
// another process changes the flags (fileproviderd sets UF_TRACKED with it on the same files). A plain fstat + fchflags
// could write back flags another process had just changed.
#ifndef FSIOC_CAS_BSDFLAGS
struct fsioc_cas_bsdflags { uint32_t expected_flags, new_flags, actual_flags; };
#define FSIOC_CAS_BSDFLAGS _IOWR('A', 20, struct fsioc_cas_bsdflags)
#endif
static int flagsUpdate(int fd, uint32_t set, uint32_t clear)
{
	for (int i = 0; i < 100; i++) {
		struct stat st;
		if (fstat(fd, &st) < 0) return -1;
		uint32_t want = (st.st_flags | set) & ~clear;
		if (want == st.st_flags) return 0;
		struct fsioc_cas_bsdflags cas = { st.st_flags, want, 0 };
		if (ffsctl(fd, FSIOC_CAS_BSDFLAGS, &cas, 0) < 0) return fchflags(fd, want);
		if (cas.actual_flags == st.st_flags) return 0;
	}
	errno = EAGAIN;
	return -1;
}

static NSXPCInterface* (*FPSimulatorSupportInterface)(void);   // FileProvider.framework, not in the SDK stubs
extern ssize_t fsgetpath(char* buf, size_t bufsize, fsid_t* fsid, uint64_t objid);
extern int renameatx_np(int fromfd, const char* from, int tofd, const char* to, unsigned int flags);
extern const char* _protocol_getMethodTypeEncoding(Protocol* p, SEL sel, BOOL required, BOOL instance);

static FILE* logf_;
static int log_verbose_;
#define LOG(...) do { if (logf_ && log_verbose_) { fprintf(logf_, __VA_ARGS__); fputc('\n', logf_); fflush(logf_); } } while (0)
#define LOG_ERR(...) do { if (logf_) { fprintf(logf_, __VA_ARGS__); fputc('\n', logf_); fflush(logf_); } } while (0)

static Protocol* proto;
static NSMutableDictionary* handlers;   // materialization handlers by path
static NSMutableDictionary* handlerOwners; // path -> NSValue(nonretained NSXPCConnection*) for cleanup on invalidation
// FileProvider.framework: package detection for a path (FileProvider's own code, as the Mac host runs it)
static int (*fpfs_pkg_path_lookup)(const char* path, const char* root, bool accept_demoted, bool* is_pkg, bool* is_demoted,
	uint64_t* type, unsigned detection);

// "@?<v@?@\"NSFileHandle\"@\"NSError\">" -> the block's own type string "v@?@@" (quotes, class names dropped)
static NSString* blockTypes(const char* ext) {
	const char* lt = strchr(ext, '<');
	if (!lt) return nil;
	NSMutableString* out = [NSMutableString string];
	int depth = 0;
	for (const char* p = lt + 1; *p; p++) {
		if (*p == '<') { depth++; continue; }
		if (*p == '>') { if (depth-- == 0) break; continue; }
		if (depth) continue;
		if (*p == '"') { p = strchr(p + 1, '"'); if (!p) break; continue; }
		if (isdigit((unsigned char) *p)) continue;
		[out appendFormat:@"%c", *p];
	}
	return out;
}

// the extended type at index i of a method (0 = return, 1 = self, 2 = _cmd, 3.. = arguments, i.e. NSInvocation index + 1)
static NSString* extArgType(SEL sel, NSUInteger argIndex) {
	const char* e = _protocol_getMethodTypeEncoding(proto, sel, YES, YES);
	if (!e) e = _protocol_getMethodTypeEncoding(proto, sel, NO, YES);
	if (!e) return nil;
	// walk: type, offset, type, offset...
	NSUInteger idx = 0;
	const char* p = e;
	while (*p) {
		const char* start = p;
		// one type: may contain "..." and <...>
		if (*p == '@' && p[1] == '?' && p[2] == '<') {
			int depth = 0;
			p += 2;
			do {
				if (*p == '<') depth++;
				else if (*p == '>') depth--;
				else if (*p == '"') {
					const char* q = strchr(p + 1, '"');
					if (!q) { p += strlen(p); break; }
					p = q;
				}
				if (*p) p++;
			} while (depth && *p);
		} else if (*p == '@' && p[1] == '"') {
			const char* q = strchr(p + 2, '"');
			if (!q) { p += strlen(p); } else { p = q + 1; }
		} else {
			while (*p && strchr("rnNoORV", *p)) p++;
			if (*p == '^') p++;
			if (*p == '{' || *p == '(' || *p == '[') {
				char open = *p, close = open == '{' ? '}' : open == '(' ? ')' : ']';
				int depth = 0;
				do { if (*p == open) depth++; else if (*p == close) depth--; p++; } while (depth && *p);
			} else if (*p) p++;
		}
		NSString* t = [[NSString alloc] initWithBytes:start length:p - start encoding:NSUTF8StringEncoding];
		while (isdigit((unsigned char) *p)) p++;
		if (idx == argIndex) return t;
		idx++;
	}
	return nil;
}

static NSError* posixError(int e) {
	return [NSError errorWithDomain:NSPOSIXErrorDomain code:e userInfo:nil];
}

static NSFileHandle* handle(int fd) {
	return fd < 0 ? nil : [[NSFileHandle alloc] initWithFileDescriptor:fd closeOnDealloc:YES];
}

static int rmTreeEntry(const char* path, const struct stat* sb, int flag, struct FTW* ftw) {
	return remove(path);
}

@interface NSInvocation (Private)
- (void)invokeUsingIMP:(IMP)imp;
@end

@interface Sim2Host : NSObject
@end

@implementation Sim2Host

- (NSMethodSignature*)methodSignatureForSelector:(SEL)sel {
	struct objc_method_description d = protocol_getMethodDescription(proto, sel, YES, YES);
	if (!d.types) d = protocol_getMethodDescription(proto, sel, NO, YES);
	if (d.types) return [NSMethodSignature signatureWithObjCTypes:d.types];
	return [super methodSignatureForSelector:sel];
}

- (BOOL)respondsToSelector:(SEL)sel {
	if (protocol_getMethodDescription(proto, sel, YES, YES).types || protocol_getMethodDescription(proto, sel, NO, YES).types)
		return YES;
	return [super respondsToSelector:sel];
}

// argument i (2.. = after self/_cmd) as an integer or an object
static long long intArg(NSInvocation* inv, NSUInteger i) {
	const char* t = [inv.methodSignature getArgumentTypeAtIndex:i];
	while (*t && strchr("rnNoORV", *t)) t++;
	NSUInteger size; NSGetSizeAndAlignment(t, &size, NULL);
	long long v = 0;
	if (size <= sizeof(v)) {
		[inv getArgument:&v atIndex:i];
		if (size == 4 && strchr("il", *t)) v = (int) v; // signed 32-bit
		else if (size == 4) v = (unsigned int) v;
		else if (size == 2 && *t == 's') v = (short) v;
		else if (size == 2) v = (unsigned short) v;
		else if (size == 1 && *t == 'c') v = (signed char) v;
		else if (size == 1) v = (unsigned char) v;
	}
	return v;
}
static id objArg(NSInvocation* inv, NSUInteger i) {
	__unsafe_unretained id o = nil;
	[inv getArgument:&o atIndex:i];
	return o;
}

// call the completion block (the last argument) with the given values: objects for '@' slots in order, integers for
// the others (nums[i] for the i-th non-object slot, the last one repeated); an NSError slot gets err
static void replyv(NSInvocation* inv, NSArray* objs, const long long* nums, int nnums, NSError* err);
static void reply(NSInvocation* inv, NSArray* objs, long long num, NSError* err) {
	replyv(inv, objs, &num, 1, err);
}
// a call that answers only success or an error: r < 0 fails with errno
static void replyStatus(NSInvocation* inv, int r) {
	int e = errno;
	LOG("  -> %d errno %d", r, r < 0 ? e : 0);
	reply(inv, @[], 0, r < 0 ? posixError(e) : nil);
}
static void replyv(NSInvocation* inv, NSArray* objs, const long long* nums, int nnums, NSError* err) {
	NSUInteger last = inv.methodSignature.numberOfArguments - 1;
	id block = objArg(inv, last);
	if (!block) return;
	NSString* ext = extArgType(inv.selector, last + 1);
	NSString* bt = blockTypes(ext.UTF8String ?: "");
	if (!bt.length) { LOG("  no block type for %s", sel_getName(inv.selector)); return; }
	NSMethodSignature* bs = [NSMethodSignature signatureWithObjCTypes:bt.UTF8String];
	NSInvocation* bi = [NSInvocation invocationWithMethodSignature:bs];
	[bi setTarget:block];
	NSUInteger oi = 0, ni = 0;
	for (NSUInteger a = 1; a < bs.numberOfArguments; a++) {
		const char* t = [bs getArgumentTypeAtIndex:a];
		if (*t == '@') {
			// the last object slot that the extended type calls NSError gets the error
			id v = nil;
			BOOL isErr = a == bs.numberOfArguments - 1 && [ext containsString:@"NSError\">"];
			if (isErr) v = err;
			else if (oi < objs.count) { v = objs[oi] == (id) [NSNull null] ? nil : objs[oi]; oi++; }
			[bi setArgument:&v atIndex:a];
		} else {
			long long v = nums[ni < (NSUInteger) nnums ? ni : (NSUInteger) nnums - 1];
			ni++;
			[bi setArgument:&v atIndex:a];   // little-endian: the low bytes
		}
	}
	[bi retainArguments];
	struct Block_layout { void* isa; int flags, reserved; void (*invoke)(void); } * bl = (__bridge void*) block;
	[bi invokeUsingIMP:(IMP) bl->invoke];
}

- (void)forwardInvocation:(NSInvocation*)inv {
	SEL sel = inv.selector;
	const char* name = sel_getName(sel);
	NSUInteger n = inv.methodSignature.numberOfArguments;
	NSMutableString* args = [NSMutableString string];
	for (NSUInteger i = 2; i + 1 < n; i++) {
		const char* t = [inv.methodSignature getArgumentTypeAtIndex:i];
		if (*t == '@') [args appendFormat:@" %@", objArg(inv, i)];
		else [args appendFormat:@" %lld", intArg(inv, i)];
	}
	LOG("%s%s", name, args.UTF8String);

	if (!strcmp(name, "sim_requestProtocolVersion:completionHandler:")) {
		// the host's protocol version: the iOS 27.2 runtime's fileproviderd asks for 2, and Apple's Mac (Xcode 27.2,
		// macOS 27) speaks it: its fileproviderd opens the items it tracks with sim_openByID here (Apple's
		// com.apple.FileProvider debug log shows the calls from fpfs_openfdbyhandle); with 1 it opens
		// /.vol/<fsid>/<object id> itself (Darling resolves those too). A client speaking an older one gets its own;
		// X86SIM_FP_HOSTVERSION overrides
		long long v = intArg(inv, 2);
		if (getenv("X86SIM_FP_HOSTVERSION")) v = atoll(getenv("X86SIM_FP_HOSTVERSION"));
		else if (v > 2) v = 2;
		reply(inv, @[], v, nil);
		LOG("  -> version %lld", v);
		return;
	}
	if (!strcmp(name, "sim_openByID:device:oflag:completionHandler:")) {
		uint64_t objid = (uint64_t) intArg(inv, 2);
		fsid_t fsid = { { (int32_t) intArg(inv, 3), 0 } };
		int oflag = (int) intArg(inv, 4);
		char path[PATH_MAX];
		ssize_t r = fsgetpath(path, sizeof(path), &fsid, objid);
		if (r < 0) { int e = errno; LOG("  -> fsgetpath errno %d", e); reply(inv, @[[NSNull null]], 0, posixError(e)); return; }
		int fd = open(path, oflag | O_CLOEXEC);
		int e = errno;
		LOG("  -> %s fd %d errno %d", path, fd, fd < 0 ? e : 0);
		reply(inv, @[handle(fd) ?: [NSNull null]], 0, fd < 0 ? posixError(e) : nil);
		return;
	}
	if (!strcmp(name, "sim_openAt:path:flags:permissions:completionHandler:")) {
		NSFileHandle* dir = objArg(inv, 2);
		NSString* path = objArg(inv, 3);
		if (!path.length) { reply(inv, @[[NSNull null]], 0, posixError(EINVAL)); return; }
		int fd = openat(dir ? dir.fileDescriptor : AT_FDCWD, path.fileSystemRepresentation, (int) intArg(inv, 4) | O_CLOEXEC, (int) intArg(inv, 5));
		int e = errno;
		LOG("  -> fd %d errno %d", fd, fd < 0 ? e : 0);
		reply(inv, @[handle(fd) ?: [NSNull null]], 0, fd < 0 ? posixError(e) : nil);
		return;
	}
	if (!strcmp(name, "sim_mkdirAt:path:permissions:completionHandler:")) {
		NSFileHandle* dir = objArg(inv, 2);
		NSString* path = objArg(inv, 3);
		if (!path.length) { errno = EINVAL; replyStatus(inv, -1); return; }
		int r = mkdirat(dir ? dir.fileDescriptor : AT_FDCWD, path.fileSystemRepresentation, (mode_t) intArg(inv, 4));
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_unlinkAt:path:flag:recursive:completionHandler:")) {
		NSFileHandle* dir = objArg(inv, 2);
		NSString* path = objArg(inv, 3);
		if (!path.length) { errno = EINVAL; replyStatus(inv, -1); return; }
		int flag = (int) intArg(inv, 4);
		BOOL recursive = intArg(inv, 5) != 0;
		int r;
		if (recursive) {
			char full[PATH_MAX];
			const char* rel = path.fileSystemRepresentation;
			if (dir && rel[0] != '/') {
				char dpath[PATH_MAX];
				dpath[0] = '\0';
				if (fcntl(dir.fileDescriptor, F_GETPATH, dpath) < 0 || !dpath[0]) {
					replyStatus(inv, -1);
					return;
				}
				int w = snprintf(full, sizeof(full), "%s/%s", dpath, rel);
				if (w < 0 || (size_t)w >= sizeof(full)) { errno = ENAMETOOLONG; replyStatus(inv, -1); return; }
			} else {
				int w = snprintf(full, sizeof(full), "%s", rel);
				if (w < 0 || (size_t)w >= sizeof(full)) { errno = ENAMETOOLONG; replyStatus(inv, -1); return; }
			}
			r = nftw(full, rmTreeEntry, 32, FTW_DEPTH | FTW_PHYS);
		} else
			r = unlinkat(dir ? dir.fileDescriptor : AT_FDCWD, path.fileSystemRepresentation, flag);
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_renameAt:from:tofd:to:flags:completionHandler:")) {
		NSFileHandle* fromDir = objArg(inv, 2);
		NSString* from = objArg(inv, 3);
		NSFileHandle* toDir = objArg(inv, 4);
		NSString* to = objArg(inv, 5);
		if (!from.length || !to.length) { errno = EINVAL; replyStatus(inv, -1); return; }
		int r = renameatx_np(fromDir ? fromDir.fileDescriptor : AT_FDCWD, from.fileSystemRepresentation,
			toDir ? toDir.fileDescriptor : AT_FDCWD, to.fileSystemRepresentation, (unsigned) intArg(inv, 6));
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_setOrClearXattr:data:onFile:completionHandler:")) {
		NSString* xname = objArg(inv, 2);
		NSData* data = objArg(inv, 3);
		NSFileHandle* fh = objArg(inv, 4);
		if (!fh) { errno = EBADF; replyStatus(inv, -1); return; }
		if (!xname.length) { errno = EINVAL; replyStatus(inv, -1); return; }
		int r = data ? fsetxattr(fh.fileDescriptor, xname.UTF8String, data.bytes, data.length, 0, 0)
			: fremovexattr(fh.fileDescriptor, xname.UTF8String, 0);
		if (r < 0 && !data && errno == ENOATTR) r = 0;   // removing an absent xattr is done
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_pkgLookup:name:acceptDemotedPkg:detection:completionHandler:")) {
		// (isPackage, isDemoted, type, error) for name in dir (or dir itself). The Mac's fileproviderd runs FileProvider's
		// own package detection on the host path (bundle bit, registered package extensions); so do we, with the same
		// function the framework uses for paths (fpfs_pkg_path_lookup: no host round trip).
		NSFileHandle* dir = objArg(inv, 2);
		NSString* pname = objArg(inv, 3);
		BOOL accept = intArg(inv, 4) != 0;
		unsigned detection = (unsigned) intArg(inv, 5);
		char dpath[PATH_MAX] = "", full[PATH_MAX];
		if (dir && fcntl(dir.fileDescriptor, F_GETPATH, dpath) < 0) {
			int e = errno;
			long long nums[3] = { 0, 0, 0 };
			replyv(inv, @[], nums, 3, posixError(e));
			return;
		}
		if (pname.length) snprintf(full, sizeof(full), "%s%s%s", dpath, dpath[0] ? "/" : "", pname.fileSystemRepresentation);
		else snprintf(full, sizeof(full), "%s", dpath);
		bool isPkg = false, demoted = false;
		uint64_t type = 0;
		int r = fpfs_pkg_path_lookup ? fpfs_pkg_path_lookup(full, NULL, accept, &isPkg, &demoted, &type, detection) : 0;
		int e = errno;
		// x86Sim: a Mac's fileproviderd also takes directories whose extension LaunchServices registers as a package
		// type (.app, .bundle, ...) for packages, bundle bit or not; Linux file systems never carry the bundle bit,
		// and FileProvider's own lookup (detection 0, as LocalStorage asks) answered "plain directory" for them.
		// Use lstat() so symlinks to .app/.bundle are not misclassified as packages, and support empty pname.
		NSString* lookupExt = pname.length ? pname.pathExtension : (@(full)).pathExtension;
		struct stat st;
		if (r == 0 && !isPkg && lookupExt.length && lstat(full, &st) == 0 && S_ISDIR(st.st_mode)) {
			Class ut = NSClassFromString(@"UTType");
			// the type of a directory with this extension (app -> com.apple.application-bundle, bundle -> com.apple.bundle)
			id dirType = ut ? ((id (*)(id, SEL, id)) objc_msgSend)(ut, sel_getUid("typeWithIdentifier:"), @"public.directory") : nil;
			id t = dirType ? ((id (*)(id, SEL, id, id)) objc_msgSend)(ut, sel_getUid("typeWithFilenameExtension:conformingToType:"), lookupExt, dirType) : nil;
			id pkg = ut ? ((id (*)(id, SEL, id)) objc_msgSend)(ut, sel_getUid("typeWithIdentifier:"), @"com.apple.package") : nil;
			if (t && pkg && ((BOOL (*)(id, SEL, id)) objc_msgSend)(t, sel_getUid("conformsToType:"), pkg)) isPkg = true;
			LOG("  pkgLookup: %s by extension: type %s -> package %d", full, [[t description] UTF8String] ?: "nil", isPkg);
		}
		long long nums[3] = { isPkg, demoted, (long long) type };
		replyv(inv, @[], nums, 3, r < 0 ? posixError(e) : nil);
		LOG("  -> %s: package %d demoted %d type %llu (r %d errno %d)", full, isPkg, demoted, (unsigned long long) type, r, r < 0 ? e : 0);
		return;
	}
	if (!strcmp(name, "sim_makeDatalessFileAt:type:documentSize:entryCount:completionHandler:")) {
		// APFS makes the item dataless: SF_DATALESS, the logical size, no data; reading it faults the provider in to
		// materialize it. Here: the flag (Darling keeps BSD flags per file; its open() faults on it, see the top) and,
		// for a file, a sparse file of the logical size (truncate to 0 first so existing blocks are released).
		NSFileHandle* fh = objArg(inv, 2);
		if (!fh) { errno = EBADF; replyStatus(inv, -1); return; }
		long long size = intArg(inv, 4);
		struct stat st;
		int r = fstat(fh.fileDescriptor, &st);
		if (r == 0 && S_ISREG(st.st_mode) && size >= 0) {
			if (st.st_blocks > 0 || st.st_size > 0) r = ftruncate(fh.fileDescriptor, 0);
			if (r == 0 && size > 0) r = ftruncate(fh.fileDescriptor, size);
		}
		if (r == 0) r = flagsUpdate(fh.fileDescriptor, SF_DATALESS, 0);
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_unsetDatalessBitAt:completionHandler:")) {
		NSFileHandle* fh = objArg(inv, 2);
		if (!fh) { errno = EBADF; replyStatus(inv, -1); return; }
		struct stat st;
		int r = fstat(fh.fileDescriptor, &st);
		if (r == 0 && (st.st_flags & SF_DATALESS)) r = flagsUpdate(fh.fileDescriptor, 0, SF_DATALESS);
		// (an evicted file's dataless decmpfs header goes with the flag, as APFS drops it: Darling's purge fsctl)
		if (r == 0 && S_ISREG(st.st_mode)) fremovexattr(fh.fileDescriptor, "com.apple.decmpfs", 0);
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_materializeFile:from:size:completionHandler:")) {
		// the provider's downloaded content (from) becomes the dataless file's data (APFS swaps the extents in);
		// here it is copied and the dataless flag cleared. An extent swap leaves the file's times alone (and its
		// modification date is what Files shows): they are put back after the copy, to the nanosecond (Darling's
		// write generation count, ATTR_CMN_GEN_COUNT, is made from the modification time).
		NSFileHandle* dst = objArg(inv, 2);
		NSFileHandle* src = objArg(inv, 3);
		if (!dst || !src) { reply(inv, @[], 0, posixError(EBADF)); return; }
		long long size = intArg(inv, 4);
		int r = 0, e = 0;
		struct stat st0;
		bool have0 = fstat(dst.fileDescriptor, &st0) == 0;
		char buf[65536];
		off_t off = 0;
		while (r == 0 && (size < 0 || off < size)) {
			size_t want = sizeof(buf);
			if (size >= 0 && (long long) want > size - off) want = (size_t) (size - off);
			ssize_t n;
			do {
				n = pread(src.fileDescriptor, buf, want, off);
			} while (n < 0 && errno == EINTR);
			if (n < 0) { r = -1; e = errno; break; }
			if (n == 0) break;
			size_t written = 0;
			while (written < (size_t)n) {
				ssize_t w;
				do {
					w = pwrite(dst.fileDescriptor, buf + written, (size_t)n - written, off + (off_t)written);
				} while (w < 0 && errno == EINTR);
				if (w < 0) { r = -1; e = errno; break; }
				if (w == 0) { r = -1; e = EIO; break; }
				written += (size_t)w;
			}
			if (r == 0) off += n;
		}
		// (the dataless file already has its logical size: a truncate to it changed nothing, but the Mac reports a
		// truncate as a change of the file at once, host/fseventsd only at the close)
		struct stat stw;
		if (r == 0 && !(fstat(dst.fileDescriptor, &stw) == 0 && stw.st_size == off)) {
			if (ftruncate(dst.fileDescriptor, off) < 0) { r = -1; e = errno; }
		}
		struct stat st;
		if (r == 0 && fstat(dst.fileDescriptor, &st) == 0 && (st.st_flags & SF_DATALESS)) {
			if (flagsUpdate(dst.fileDescriptor, 0, SF_DATALESS) < 0) { r = -1; e = errno; }
		}
		if (r == 0) fremovexattr(dst.fileDescriptor, "com.apple.decmpfs", 0);   // (see sim_unsetDatalessBitAt)
		if (r == 0 && have0) {
			struct timespec ts[2] = { st0.st_atimespec, st0.st_mtimespec };
			futimens(dst.fileDescriptor, ts);
		}
		LOG("  -> %lld bytes, %d errno %d", (long long) off, r, r < 0 ? e : 0);
		reply(inv, @[], 0, r < 0 ? posixError(e ? e : EIO) : nil);
		return;
	}
	if (!strcmp(name, "sim_markPurgeable:flags:syncRoot:completionHandler:")) {
		// APFS purgeable marking (the system may delete the file's data under storage pressure). Nothing purges here;
		// the mark and its sync root (the domain root's file id) are kept in an xattr that Darling reads back as APFS
		// reports them (its helper/misc/purgeable.h: getattrlist EF_IS_PURGEABLE, the purgeable flags / info fsctls):
		// fileproviderd takes the eviction urgency of a file it materialized from them, and without them refused to
		// evict any (nonEvictable -2008, "content policy prevention")
		NSFileHandle* fh = objArg(inv, 2);
		if (!fh) { errno = EBADF; replyStatus(inv, -1); return; }
		uint64_t mark[2] = { (uint64_t) intArg(inv, 3), (uint64_t) intArg(inv, 4) };
		int r = mark[0] ? fsetxattr(fh.fileDescriptor, "com.apple.x86sim.purgeable", mark, sizeof(mark), 0, 0)
			: fremovexattr(fh.fileDescriptor, "com.apple.x86sim.purgeable", 0);
		if (r < 0 && !mark[0] && errno == ENOATTR) r = 0;
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_setSyncRoot:flags:completionHandler:")) {
		// APFS marks the directory a File Provider sync root. Darling's fsctl answers "no enclosing sync root" for
		// every item (misc/fsctl.c); the mark is kept in an xattr.
		NSFileHandle* fh = objArg(inv, 2);
		if (!fh) { errno = EBADF; replyStatus(inv, -1); return; }
		int flags = (int) intArg(inv, 3);
		int r = fsetxattr(fh.fileDescriptor, "com.apple.x86sim.syncroot", &flags, sizeof(flags), 0, 0);
		replyStatus(inv, r);
		return;
	}
	if (!strcmp(name, "sim_registerMaterializationHandler:forURL:completionHandler:")) {
		// the host calls the handler when something reads a dataless item under the URL (nspaceServe)
		id handler = objArg(inv, 2);
		NSURL* url = objArg(inv, 3);
		NSXPCConnection* curConn = [NSXPCConnection currentConnection];
		NSUInteger count = 0;
		@synchronized (handlers) {
			if (url.path.length && handler) {
				handlers[url.path] = handler;
				if (curConn) handlerOwners[url.path] = [NSValue valueWithNonretainedObject:curConn];
			}
			count = handlers.count;
		}
		LOG("  -> registered (%lu)", (unsigned long) count);
		reply(inv, @[], 0, nil);
		return;
	}
	if (!strcmp(name, "sim_unregisterMaterializationHandlerForURL:completionHandler:")) {
		NSURL* url = objArg(inv, 2);
		NSUInteger count = 0;
		@synchronized (handlers) {
			if (url.path.length) {
				[handlers removeObjectForKey:url.path];
				[handlerOwners removeObjectForKey:url.path];
			}
			count = handlers.count;
		}
		LOG("  -> unregistered (%lu)", (unsigned long) count);
		reply(inv, @[], 0, nil);
		return;
	}
	if (!strcmp(name, "sim_dirEntryHelper:completionHandler:")) {
		// the next directory entries of the directory, as getattrlistbulk records (FileProvider's fpfs_fgetdirentries
		// reads up to 32 KB of length-prefixed records and parses each with ATTR_CMN_RETURNED_ATTRS), and their count.
		// The descriptor is shared with the client's, so successive calls continue where the last one stopped.
		NSFileHandle* fh = objArg(inv, 2);
		if (!fh) { reply(inv, @[[NSNull null]], 0, posixError(EBADF)); return; }
		struct attrlist al = { ATTR_BIT_MAP_COUNT, 0,
			ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_NAME | ATTR_CMN_DEVID | ATTR_CMN_FSID | ATTR_CMN_OBJTYPE | ATTR_CMN_CRTIME |
			ATTR_CMN_MODTIME | ATTR_CMN_CHGTIME | ATTR_CMN_ACCTIME | ATTR_CMN_OWNERID | ATTR_CMN_GRPID |
			ATTR_CMN_ACCESSMASK | ATTR_CMN_FLAGS | ATTR_CMN_GEN_COUNT | ATTR_CMN_DOCUMENT_ID | ATTR_CMN_FILEID |
			ATTR_CMN_PARENTID | ATTR_CMN_ADDEDTIME,
			0, ATTR_DIR_LINKCOUNT | ATTR_DIR_ENTRYCOUNT, ATTR_FILE_LINKCOUNT | ATTR_FILE_TOTALSIZE | ATTR_FILE_ALLOCSIZE |
			ATTR_FILE_DATALENGTH, ATTR_CMNEXT_LINKID };
		NSMutableData* d = [NSMutableData dataWithLength:0x8000];
		int n = getattrlistbulk(fh.fileDescriptor, &al, d.mutableBytes, d.length, FSOPT_PACK_INVAL_ATTRS | FSOPT_ATTR_CMN_EXTENDED);
		int e = errno;
		if (n < 0) { reply(inv, @[[NSNull null]], 0, posixError(e)); LOG("  -> errno %d", e); return; }
		// the records' total length (bounds-checked against d.length)
		size_t used = 0;
		for (int i = 0; i < n; i++) {
			if (used + sizeof(uint32_t) > d.length) break;
			uint32_t recLen = 0;
			memcpy(&recLen, (const char*)d.bytes + used, sizeof(recLen));
			if (recLen < sizeof(uint32_t) || recLen > d.length - used) break;
			used += recLen;
		}
		d.length = used;
		reply(inv, @[d], n, nil);
		LOG("  -> %d entries, %zu bytes", n, used);
		return;
	}
	// anything else: not supported here
	LOG("  -> ENOTSUP (not implemented)");
	reply(inv, @[], 0, posixError(ENOTSUP));
}
@end

// ---- dataless faults (see the top): the request and its answer, as libsystem_kernel's helper/misc/dataless.c sends them
#define NSPACE_SOCKET "/private/var/run/com.x86sim.nspace"
#define NSPACE_MAGIC 0x3150534eu // "NSP1"
struct nspace_request { uint32_t magic, op; int32_t pid; uint32_t reserved; char path[1024]; };
struct nspace_reply { uint32_t magic; int32_t error; };

// the handler registered for the deepest URL enclosing path
static id handlerFor(NSString* path, NSString** root) {
	id best = nil;
	NSString* bestKey = nil;
	@synchronized (handlers) {
		for (NSString* key in handlers) {
			if (!([path isEqualToString:key] || [path hasPrefix:[key stringByAppendingString:@"/"]])) continue;
			if (!bestKey || key.length > bestKey.length) { bestKey = key; best = handlers[key]; }
		}
	}
	if (root) *root = bestKey;
	return best;
}

// an NSError as the errno the faulting open fails with
static int errnoFor(NSError* e) {
	for (NSError* x = e; x; x = x.userInfo[NSUnderlyingErrorKey])
		if ([x.domain isEqualToString:NSPOSIXErrorDomain] && x.code > 0) return (int) x.code;
	return EIO;
}

static void write_all_eintr(int fd, const void* data, size_t len) {
	const uint8_t* p = (const uint8_t*)data;
	while (len > 0) {
		ssize_t w = write(fd, p, len);
		if (w < 0) {
			if (errno == EINTR) continue;
			return;
		}
		if (w == 0) return;
		p += (size_t)w;
		len -= (size_t)w;
	}
}

static void nspaceServe(int fd) {
	struct nspace_request req;
	size_t got = 0;
	while (got < sizeof(req)) {
		ssize_t n = read(fd, (char*) &req + got, sizeof(req) - got);
		if (n < 0 && errno == EINTR) continue;
		if (n <= 0) { close(fd); return; }
		got += n;
	}
	req.path[sizeof(req.path) - 1] = 0;
	__block int answered = 0;
	void (^answer)(int) = ^(int e) {
		if (__sync_lock_test_and_set(&answered, 1)) return;
		struct nspace_reply rep = { NSPACE_MAGIC, e };
		write_all_eintr(fd, &rep, sizeof(rep));
		close(fd);
	};
	NSString* path = @(req.path);
	NSString* root = nil;
	id handler = req.magic == NSPACE_MAGIC ? handlerFor(path, &root) : nil;
	LOG("%.3f fault op %#x pid %d %s -> handler %s", CFAbsoluteTimeGetCurrent(), req.op, req.pid, req.path, root.UTF8String ?: "(none)");
	if (!handler) { answer(ETIMEDOUT); return; }   // nobody resolves it: as XNU with no resolver
	// Bound faulting open() waits so a dropped handler reply never leaks fd or hangs callers forever.
	dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 120 * NSEC_PER_SEC),
		dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{ answer(ETIMEDOUT); });
	// NSFileProvidingInfo (Foundation): the reader is the faulting process (its audit token: pid in val[5]), the
	// options and operation as the host passes them (Apple's fileproviderd logs "options: --------m (0x40000000)",
	// "kernelOperation: 0x1001" for an app listing a dataless root)
	Class infoC = NSClassFromString(@"NSFileProvidingInfo"), kmiC = NSClassFromString(@"NSFileProviderKernelMaterializationInfo");
	id kmi = ((id (*)(id, SEL, unsigned)) objc_msgSend)(kmiC, sel_registerName("kernelMaterializationInfoWithOperation:"), req.op);
	audit_token_t tok;
	memset(&tok, 0, sizeof(tok));
	tok.val[1] = tok.val[3] = getuid();
	tok.val[2] = tok.val[4] = getgid();
	tok.val[5] = (unsigned) req.pid;
	id info = ((id (*)(id, SEL, id, NSUInteger, audit_token_t, id)) objc_msgSend)(infoC,
		sel_registerName("infoWithReaderID:options:auditToken:kernelMaterializationInfo:"), [NSUUID UUID].UUIDString,
		(NSUInteger) 0x40000000, tok, kmi);
	if (!info) { answer(EIO); return; }
	id proxy = [handler respondsToSelector:@selector(remoteObjectProxyWithErrorHandler:)]
		? [handler remoteObjectProxyWithErrorHandler:^(NSError* err) {
			LOG("fault %s: handler unreachable: %s", req.path, err.description.UTF8String);
			answer(EIO);
		}] : handler;
	NSURL* url = [NSURL fileURLWithPath:path];
	((void (*)(id, SEL, id, id, id)) objc_msgSend)(proxy, sel_registerName("materializeURL:withInfo:completionHandler:"), url, info,
		^(id response, NSError* err) {
			NSError* e = err ?: (response ? ((id (*)(id, SEL)) objc_msgSend)(response, sel_registerName("error")) : nil);
			LOG("%.3f fault %s -> %s", CFAbsoluteTimeGetCurrent(), req.path, e ? e.description.UTF8String : "materialized");
			answer(e ? errnoFor(e) : 0);
		});
}

static void nspaceListen(void) {
	signal(SIGPIPE, SIG_IGN);   // a waiter that gave up closed its end
	int s = socket(AF_UNIX, SOCK_STREAM, 0);
	struct sockaddr_un sun = { .sun_family = AF_UNIX };
	strlcpy(sun.sun_path, NSPACE_SOCKET, sizeof(sun.sun_path));
	unlink(NSPACE_SOCKET);
	if (s < 0 || bind(s, (struct sockaddr*) &sun, sizeof(sun)) < 0 || listen(s, 32) < 0) {
		LOG_ERR("fpsim2host: no dataless fault socket %s (errno %d)", NSPACE_SOCKET, errno);
		if (s >= 0) close(s);
		return;
	}
	chmod(NSPACE_SOCKET, 0666);
	fcntl(s, F_SETFD, FD_CLOEXEC);
	static dispatch_source_t src;
	src = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, s, 0, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0));
	dispatch_source_set_event_handler(src, ^{
		// Darling's accept() crashes with a NULL address buffer.
		struct sockaddr_un peer;
		socklen_t plen = sizeof(peer);
		int c = accept(s, (struct sockaddr*)&peer, &plen);
		if (c < 0) return;
		fcntl(c, F_SETFD, FD_CLOEXEC);
		dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{ nspaceServe(c); });
	});
	dispatch_resume(src);
	LOG_ERR("fpsim2host: dataless faults on %s", NSPACE_SOCKET);
}

@interface Delegate : NSObject <NSXPCListenerDelegate>
@end
@implementation Delegate
- (BOOL)listener:(NSXPCListener*)listener shouldAcceptNewConnection:(NSXPCConnection*)c {
	c.exportedInterface = FPSimulatorSupportInterface();
	c.exportedObject = [Sim2Host new];
	NSValue* connKey = [NSValue valueWithNonretainedObject:c];
	c.invalidationHandler = ^{
		@synchronized (handlers) {
			NSMutableArray* stale = [NSMutableArray array];
			for (NSString* path in handlerOwners) {
				if ([handlerOwners[path] isEqual:connKey]) [stale addObject:path];
			}
			for (NSString* path in stale) {
				[handlers removeObjectForKey:path];
				[handlerOwners removeObjectForKey:path];
			}
		}
	};
	LOG("connection from pid %d", c.processIdentifier);
	[c resume];
	return YES;
}
@end

int main(int argc, char** argv) {
	@autoreleasepool {
		const char* home = getenv("HOME");
		char p[1024];
		snprintf(p, sizeof(p), "%s/var/log/fpsim2host.log", home ? home : "/tmp");
		logf_ = fopen(p, "a");
		const char* vlog = getenv("X86SIM_FP_LOG");
		log_verbose_ = (vlog && *vlog && strcmp(vlog, "0") != 0) ? 1 : 0;
		void* fp = dlopen("/System/Library/Frameworks/FileProvider.framework/FileProvider", RTLD_NOW);
		dlopen("/System/Library/Frameworks/UniformTypeIdentifiers.framework/UniformTypeIdentifiers", RTLD_NOW); // x86Sim: UTType (pkgLookup)
		FPSimulatorSupportInterface = fp ? dlsym(fp, "FPSimulatorSupportInterface") : NULL;
		fpfs_pkg_path_lookup = fp ? dlsym(fp, "fpfs_pkg_path_lookup") : NULL;
		handlers = [NSMutableDictionary new];
		handlerOwners = [NSMutableDictionary new];
		if (!FPSimulatorSupportInterface) { LOG_ERR("fpsim2host: no FPSimulatorSupportInterface (%s)", dlerror()); return 1; }
		NSXPCInterface* iface = FPSimulatorSupportInterface();
		proto = iface.protocol;
		LOG("fpsim2host: protocol %s", proto ? protocol_getName(proto) : "(none)");
		unsigned cnt = 0;
		struct objc_method_description* m = protocol_copyMethodDescriptionList(proto, YES, YES, &cnt);
		for (unsigned i = 0; i < cnt; i++)
			LOG("  %s %s", sel_getName(m[i].name), _protocol_getMethodTypeEncoding(proto, m[i].name, YES, YES) ?: m[i].types);
		free(m);
		static Delegate* d;
		d = [Delegate new];
		// initWithMachServiceName: is marked unavailable on iOS in the SDK; the runtime has it
		NSXPCListener* l = ((id (*)(id, SEL, id)) objc_msgSend)([NSXPCListener alloc], sel_registerName("initWithMachServiceName:"), @"com.apple.FileProvider.sim2host");
		l.delegate = d;
		[l resume];
		nspaceListen();
		[[NSRunLoop mainRunLoop] run];
	}
	return 0;
}
