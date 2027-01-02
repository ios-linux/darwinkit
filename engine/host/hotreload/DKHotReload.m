// DarwinKit in-guest live hot-reload patch loader (`libDKHotReload.dylib`, E14 / #134).
//
// Injected into simulator app processes via `DYLD_INSERT_LIBRARIES` when running
// `darwinkit dev watch --hot-reload`. Starts a lightweight background control server on
// `DARWINKIT_HOTRELOAD_SOCK` (AF_UNIX, mode 0600) or `DARWINKIT_HOTRELOAD_PORT` (127.0.0.1 TCP).
//
// Wire protocol (newline-delimited commands):
//   PING                  -> PONG <pid> <patch_count>\n
//   STATUS                -> OK pid=<pid> patches=<n> last=<path>\n
//   PATCH <dylib_path>    -> OK <seq> <items_patched> <elapsed_ms>\n
//                         |  FALLBACK <reason>\n
//                         |  ERR <message>\n
//
// Security:
//   `PATCH <dylib_path>` rejects `..` path components, requires `.dylib`, canonicalizes both
//   the allowlisted directory (`DARWINKIT_HOTRELOAD_DIR`, default `/tmp/darwinkit-hotreload`)
//   and the target via `realpath()`, and refuses any file outside the allowlisted directory.
//
// Patch application:
//   - Swift `@_dynamicReplacement(for: ...)` replacements inside `__TEXT,__swift5_replace` are
//     applied automatically by the Swift runtime during `dlopen(path, RTLD_NOW | RTLD_GLOBAL)`.
//   - Objective-C classes defined inside the newly loaded Mach-O image (`__DATA_CONST,__objc_classlist`
//     or `__DATA,__objc_classlist`) are read directly as distinct `Class` pointers from the patch
//     image, verified for exact instance-size and ivar-layout equality against the existing live
//     `Class`, and patched onto both the live class and metaclass via `class_replaceMethod`.
//   - Finally, all live `UIWindow` / SwiftUI `UIHostingController` trees are invalidated on the
//     main queue and `DarwinKitHotReloadDidApplyNotification` is posted.

#import <Foundation/Foundation.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <mach-o/dyld.h>
#include <mach-o/getsect.h>
#include <mach-o/loader.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

static atomic_uint g_patch_seq = 0;
static char g_last_patch[PATH_MAX] = "";
static pthread_mutex_t g_state_lock = PTHREAD_MUTEX_INITIALIZER;
static NSString *const kDKHotReloadNotification = @"DarwinKitHotReloadDidApplyNotification";

static double dk_now_ms(void) {
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return (double)tv.tv_sec * 1000.0 + (double)tv.tv_usec / 1000.0;
}

static void dk_write_all(int fd, const char *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            return;
        }
        if (n == 0) return;
        off += (size_t)n;
    }
}

static void dk_send_line(int fd, const char *line) {
    dk_write_all(fd, line, strlen(line));
}

static bool dk_has_dylib_suffix(const char *path) {
    if (!path) return false;
    size_t len = strlen(path);
    return len >= 6 && strcmp(path + len - 6, ".dylib") == 0;
}

static bool dk_contains_dotdot_component(const char *path) {
    if (!path) return true;
    const char *p = path;
    while (*p) {
        while (*p == '/') p++;
        const char *start = p;
        while (*p && *p != '/') p++;
        size_t clen = (size_t)(p - start);
        if (clen == 2 && start[0] == '.' && start[1] == '.') {
            return true;
        }
    }
    return false;
}

// Canonicalizes `raw_path` with `realpath()` and enforces that it:
//   1. has no `..` traversal components,
//   2. ends with `.dylib` both lexically and after symlink resolution,
//   3. resides strictly beneath the canonicalized allowlisted patch directory.
static bool dk_validate_patch_path(
    const char *raw_path,
    char *resolved_out,
    size_t resolved_sz,
    char *err_buf,
    size_t err_sz
) {
    if (!raw_path || raw_path[0] == '\0') {
        snprintf(err_buf, err_sz, "empty patch path");
        return false;
    }
    if (dk_contains_dotdot_component(raw_path)) {
        snprintf(err_buf, err_sz, "path traversal ('..') rejected");
        return false;
    }
    if (!dk_has_dylib_suffix(raw_path)) {
        snprintf(err_buf, err_sz, "patch path must have .dylib extension");
        return false;
    }

    const char *allow_dir = getenv("DARWINKIT_HOTRELOAD_DIR");
    if (!allow_dir || allow_dir[0] == '\0') {
        allow_dir = "/tmp/darwinkit-hotreload";
    }
    char resolved_allow[PATH_MAX];
    if (!realpath(allow_dir, resolved_allow)) {
        snprintf(err_buf, err_sz, "allowlisted patch directory unavailable: %s", strerror(errno));
        return false;
    }
    size_t allow_len = strlen(resolved_allow);
    while (allow_len > 1 && resolved_allow[allow_len - 1] == '/') {
        resolved_allow[--allow_len] = '\0';
    }
    if (allow_len <= 1) {
        snprintf(err_buf, err_sz, "refusing overly broad patch directory root '/'");
        return false;
    }

    char resolved_patch[PATH_MAX];
    if (!realpath(raw_path, resolved_patch)) {
        snprintf(err_buf, err_sz, "unreadable patch dylib: %s", strerror(errno));
        return false;
    }
    if (!dk_has_dylib_suffix(resolved_patch)) {
        snprintf(err_buf, err_sz, "resolved patch target must have .dylib extension");
        return false;
    }
    if (strncmp(resolved_patch, resolved_allow, allow_len) != 0 ||
        resolved_patch[allow_len] != '/') {
        snprintf(err_buf, err_sz, "patch path outside allowlisted directory");
        return false;
    }
    if (strlen(resolved_patch) + 1 > resolved_sz) {
        snprintf(err_buf, err_sz, "resolved patch path exceeds buffer");
        return false;
    }
    memcpy(resolved_out, resolved_patch, strlen(resolved_patch) + 1);
    return true;
}

// Recursively invalidates a UIView / SwiftUI _UIHostingView subtree on the main thread.
static void dk_refresh_view_tree(id view, int depth) {
    if (!view || depth > 48) return;
    SEL selSetNeedsLayout = sel_registerName("setNeedsLayout");
    SEL selLayoutIfNeeded = sel_registerName("layoutIfNeeded");
    SEL selSetNeedsDisplay = sel_registerName("setNeedsDisplay");
    SEL selInvalidateIntrinsic = sel_registerName("invalidateIntrinsicContentSize");
    SEL selSubviews = sel_registerName("subviews");

    if ([view respondsToSelector:selInvalidateIntrinsic]) {
        ((void (*)(id, SEL))objc_msgSend)(view, selInvalidateIntrinsic);
    }
    if ([view respondsToSelector:selSetNeedsLayout]) {
        ((void (*)(id, SEL))objc_msgSend)(view, selSetNeedsLayout);
    }
    if ([view respondsToSelector:selSetNeedsDisplay]) {
        ((void (*)(id, SEL))objc_msgSend)(view, selSetNeedsDisplay);
    }
    if ([view respondsToSelector:selSubviews]) {
        NSArray *subs = ((id (*)(id, SEL))objc_msgSend)(view, selSubviews);
        if ([subs isKindOfClass:[NSArray class]]) {
            for (id sub in subs) {
                dk_refresh_view_tree(sub, depth + 1);
            }
        }
    }
    if (depth == 0 && [view respondsToSelector:selLayoutIfNeeded]) {
        ((void (*)(id, SEL))objc_msgSend)(view, selLayoutIfNeeded);
    }
}

static void dk_refresh_controller(id vc, int depth) {
    if (!vc || depth > 24) return;
    SEL selViewIfLoaded = sel_registerName("viewIfLoaded");
    SEL selSetNeedsUpdateConstraints = sel_registerName("updateViewConstraints");
    SEL selChildVCs = sel_registerName("childViewControllers");
    SEL selPresented = sel_registerName("presentedViewController");

    if ([vc respondsToSelector:selViewIfLoaded]) {
        id v = ((id (*)(id, SEL))objc_msgSend)(vc, selViewIfLoaded);
        if (v) {
            dk_refresh_view_tree(v, 0);
        }
    }
    if ([vc respondsToSelector:selSetNeedsUpdateConstraints]) {
        ((void (*)(id, SEL))objc_msgSend)(vc, selSetNeedsUpdateConstraints);
    }
    if ([vc respondsToSelector:selChildVCs]) {
        NSArray *kids = ((id (*)(id, SEL))objc_msgSend)(vc, selChildVCs);
        if ([kids isKindOfClass:[NSArray class]]) {
            for (id kid in kids) {
                dk_refresh_controller(kid, depth + 1);
            }
        }
    }
    if ([vc respondsToSelector:selPresented]) {
        id presented = ((id (*)(id, SEL))objc_msgSend)(vc, selPresented);
        if (presented && presented != vc) {
            dk_refresh_controller(presented, depth + 1);
        }
    }
}

static void dk_trigger_ui_redraw(uint32_t seq, const char *patch_path) {
    NSString *pathStr = patch_path ? [NSString stringWithUTF8String:patch_path] : @"";
    dispatch_sync(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            NSDictionary *info = @{
                @"sequence": @(seq),
                @"path": pathStr ?: @"",
            };
            [[NSNotificationCenter defaultCenter] postNotificationName:kDKHotReloadNotification
                                                                object:nil
                                                              userInfo:info];

            Class appCls = objc_getClass("UIApplication");
            if (!appCls) return;
            SEL selShared = sel_registerName("sharedApplication");
            if (![appCls respondsToSelector:selShared]) return;
            id app = ((id (*)(id, SEL))objc_msgSend)(appCls, selShared);
            if (!app) return;

            NSMutableArray *allWindows = [NSMutableArray array];
            SEL selScenes = sel_registerName("connectedScenes");
            SEL selWindows = sel_registerName("windows");
            if ([app respondsToSelector:selScenes]) {
                NSSet *scenes = ((id (*)(id, SEL))objc_msgSend)(app, selScenes);
                if ([scenes isKindOfClass:[NSSet class]]) {
                    for (id scene in scenes) {
                        if ([scene respondsToSelector:selWindows]) {
                            NSArray *ws = ((id (*)(id, SEL))objc_msgSend)(scene, selWindows);
                            if ([ws isKindOfClass:[NSArray class]]) {
                                [allWindows addObjectsFromArray:ws];
                            }
                        }
                    }
                }
            }
            if (allWindows.count == 0 && [app respondsToSelector:selWindows]) {
                NSArray *ws = ((id (*)(id, SEL))objc_msgSend)(app, selWindows);
                if ([ws isKindOfClass:[NSArray class]]) {
                    [allWindows addObjectsFromArray:ws];
                }
            }

            SEL selRootVC = sel_registerName("rootViewController");
            for (id win in allWindows) {
                dk_refresh_view_tree(win, 0);
                if ([win respondsToSelector:selRootVC]) {
                    id rootVC = ((id (*)(id, SEL))objc_msgSend)(win, selRootVC);
                    if (rootVC) {
                        dk_refresh_controller(rootVC, 0);
                    }
                }
            }
        }
    });
}

// Finds the 64-bit Mach-O header for the newly `dlopen`'d patch image (searching newest first).
static const struct mach_header_64 *dk_find_loaded_image_header(const char *resolved_path) {
    uint32_t count = _dyld_image_count();
    for (uint32_t idx = count; idx > 0; idx--) {
        uint32_t i = idx - 1;
        const char *img_name = _dyld_get_image_name(i);
        if (!img_name) continue;
        bool matched = (strcmp(img_name, resolved_path) == 0);
        if (!matched) {
            char img_real[PATH_MAX];
            if (realpath(img_name, img_real) && strcmp(img_real, resolved_path) == 0) {
                matched = true;
            }
        }
        if (matched) {
            const struct mach_header *hdr = _dyld_get_image_header(i);
            if (hdr && hdr->magic == MH_MAGIC_64) {
                return (const struct mach_header_64 *)hdr;
            }
        }
    }
    return NULL;
}

// Verifies that `new_cls` from the patch Mach-O has identical instance size and ivar layout
// (count, names, offsets, type encodings) to `live_cls`. Returns false on any mismatch.
static bool dk_verify_ivar_layout(
    Class live_cls,
    Class new_cls,
    const char *cname,
    char *fallback_buf,
    size_t fallback_sz
) {
    size_t live_size = class_getInstanceSize(live_cls);
    size_t new_size = class_getInstanceSize(new_cls);
    if (live_size != new_size) {
        snprintf(fallback_buf, fallback_sz, "instance_size_changed:%s:%zu->%zu",
                 cname, live_size, new_size);
        return false;
    }

    unsigned int live_count = 0;
    unsigned int new_count = 0;
    Ivar *live_ivars = class_copyIvarList(live_cls, &live_count);
    Ivar *new_ivars = class_copyIvarList(new_cls, &new_count);
    if (live_count != new_count) {
        free(live_ivars);
        free(new_ivars);
        snprintf(fallback_buf, fallback_sz, "ivar_count_changed:%s:%u->%u",
                 cname, live_count, new_count);
        return false;
    }

    for (unsigned int k = 0; k < live_count; k++) {
        const char *lname = ivar_getName(live_ivars[k]);
        const char *nname = ivar_getName(new_ivars[k]);
        ptrdiff_t loff = ivar_getOffset(live_ivars[k]);
        ptrdiff_t noff = ivar_getOffset(new_ivars[k]);
        const char *ltype = ivar_getTypeEncoding(live_ivars[k]);
        const char *ntype = ivar_getTypeEncoding(new_ivars[k]);
        if (!lname || !nname || strcmp(lname, nname) != 0 || loff != noff ||
            !ltype || !ntype || strcmp(ltype, ntype) != 0) {
            snprintf(fallback_buf, fallback_sz, "ivar_layout_changed:%s:%s",
                     cname, lname ? lname : "?");
            free(live_ivars);
            free(new_ivars);
            return false;
        }
    }

    free(live_ivars);
    free(new_ivars);
    return true;
}

static void dk_copy_methods_onto(Class target_cls, Class source_cls) {
    if (!target_cls || !source_cls || target_cls == source_cls) return;
    unsigned int mcount = 0;
    Method *methods = class_copyMethodList(source_cls, &mcount);
    if (!methods) return;
    for (unsigned int m = 0; m < mcount; m++) {
        SEL sel = method_getName(methods[m]);
        IMP imp = method_getImplementation(methods[m]);
        const char *enc = method_getTypeEncoding(methods[m]);
        if (sel && imp && enc) {
            class_replaceMethod(target_cls, sel, imp, enc);
        }
    }
    free(methods);
}

// Reads the newly loaded Mach-O's `__objc_classlist` section to obtain the NEW `Class` structs
// (distinct from `objc_getClass(cname)`), verifies ivar/instance-size compatibility, and replaces
// instance + class methods on each live class with the new IMPs from the patch image.
// Also counts Swift `__swift5_replace` metadata registered automatically during `dlopen`.
// Returns >= 0 (patched classes/replacements) on success, or -1 if a layout incompatibility
// requires a full rebuild (writing reason into `fallback_buf`).
static int dk_replace_objc_methods(const char *resolved_path, char *fallback_buf, size_t fallback_sz) {
    const struct mach_header_64 *mh = dk_find_loaded_image_header(resolved_path);
    if (!mh) {
        return 0;
    }

    int patched_items = 0;

    // Count Swift dynamic replacement records already activated by the Swift runtime on dlopen.
    unsigned long swift_rep_size = 0;
    const uint8_t *swift_rep = getsectiondata(mh, "__TEXT", "__swift5_replace", &swift_rep_size);
    if (swift_rep && swift_rep_size > 0) {
        patched_items += 1;
    }
    unsigned long swift_rep2_size = 0;
    const uint8_t *swift_rep2 = getsectiondata(mh, "__TEXT", "__swift5_replac2", &swift_rep2_size);
    if (swift_rep2 && swift_rep2_size > 0) {
        patched_items += 1;
    }

    // Locate NEW Objective-C Class pointers in the newly dlopen'd Mach-O image.
    unsigned long sect_size = 0;
    const uint8_t *sect_data = getsectiondata(mh, "__DATA_CONST", "__objc_classlist", &sect_size);
    if (!sect_data || sect_size == 0) {
        sect_data = getsectiondata(mh, "__DATA", "__objc_classlist", &sect_size);
    }
    if (!sect_data || sect_size < sizeof(Class)) {
        return patched_items;
    }

    size_t class_count = sect_size / sizeof(Class);
    const __unsafe_unretained Class *new_classes =
        (const __unsafe_unretained Class *)(const void *)sect_data;

    // First pass: validate ivar layouts for all classes in the patch image before mutating any IMPs.
    for (size_t i = 0; i < class_count; i++) {
        Class new_cls = new_classes[i];
        if (!new_cls) continue;
        const char *cname = class_getName(new_cls);
        if (!cname) continue;
        Class live_cls = objc_getClass(cname);
        if (!live_cls || live_cls == new_cls) continue;
        if (!dk_verify_ivar_layout(live_cls, new_cls, cname, fallback_buf, fallback_sz)) {
            return -1;
        }
    }

    // Second pass: replace both instance methods and metaclass (class) methods using NEW IMPs.
    for (size_t i = 0; i < class_count; i++) {
        Class new_cls = new_classes[i];
        if (!new_cls) continue;
        const char *cname = class_getName(new_cls);
        if (!cname) continue;
        Class live_cls = objc_getClass(cname);
        if (!live_cls || live_cls == new_cls) continue;

        dk_copy_methods_onto(live_cls, new_cls);
        dk_copy_methods_onto(object_getClass((id)live_cls), object_getClass((id)new_cls));
        patched_items++;
    }

    return patched_items;
}

static void dk_handle_command(int client_fd, const char *raw_line) {
    char line[4096];
    size_t len = strlen(raw_line);
    while (len > 0 && (raw_line[len - 1] == '\n' || raw_line[len - 1] == '\r')) {
        len--;
    }
    if (len >= sizeof(line)) {
        dk_send_line(client_fd, "ERR command too long\n");
        return;
    }
    memcpy(line, raw_line, len);
    line[len] = '\0';

    if (strcmp(line, "PING") == 0) {
        char resp[128];
        snprintf(resp, sizeof(resp), "PONG %d %u\n", (int)getpid(), atomic_load(&g_patch_seq));
        dk_send_line(client_fd, resp);
        return;
    }

    if (strcmp(line, "STATUS") == 0) {
        char resp[PATH_MAX + 128];
        pthread_mutex_lock(&g_state_lock);
        snprintf(resp, sizeof(resp), "OK pid=%d patches=%u last=%s\n",
                 (int)getpid(), atomic_load(&g_patch_seq), g_last_patch);
        pthread_mutex_unlock(&g_state_lock);
        dk_send_line(client_fd, resp);
        return;
    }

    const char *patch_path = NULL;
    if (strncmp(line, "PATCH ", 6) == 0) {
        patch_path = line + 6;
    } else if (line[0] == '{') {
        @autoreleasepool {
            NSData *data = [NSData dataWithBytes:line length:len];
            NSDictionary *obj = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
            if ([obj isKindOfClass:[NSDictionary class]] && [obj[@"path"] isKindOfClass:[NSString class]]) {
                NSString *p = obj[@"path"];
                const char *utf8 = p.UTF8String;
                if (utf8 && utf8[0] != '\0') {
                    strncpy(line, utf8, sizeof(line) - 1);
                    line[sizeof(line) - 1] = '\0';
                    patch_path = line;
                }
            }
        }
    }

    if (!patch_path || patch_path[0] == '\0') {
        dk_send_line(client_fd, "ERR unknown command (expected PING, STATUS, or PATCH <path>)\n");
        return;
    }

    char resolved_path[PATH_MAX];
    char val_err[256] = "";
    if (!dk_validate_patch_path(patch_path, resolved_path, sizeof(resolved_path), val_err, sizeof(val_err))) {
        char resp[384];
        snprintf(resp, sizeof(resp), "ERR %s\n", val_err);
        dk_send_line(client_fd, resp);
        return;
    }

    if (access(resolved_path, R_OK) != 0) {
        char resp[512];
        snprintf(resp, sizeof(resp), "ERR unreadable patch dylib: %s\n", strerror(errno));
        dk_send_line(client_fd, resp);
        return;
    }

    double t0 = dk_now_ms();
    dlerror(); // clear stale error
    void *handle = dlopen(resolved_path, RTLD_NOW | RTLD_GLOBAL);
    if (!handle) {
        const char *err = dlerror();
        char resp[1024];
        snprintf(resp, sizeof(resp), "ERR dlopen: %s\n", err ? err : "unknown error");
        dk_send_line(client_fd, resp);
        return;
    }

    char fallback_reason[256] = "";
    int patched_items = dk_replace_objc_methods(resolved_path, fallback_reason, sizeof(fallback_reason));
    if (patched_items < 0) {
        char resp[384];
        snprintf(resp, sizeof(resp), "FALLBACK %s\n", fallback_reason);
        dk_send_line(client_fd, resp);
        return;
    }

    uint32_t seq = atomic_fetch_add(&g_patch_seq, 1) + 1;
    pthread_mutex_lock(&g_state_lock);
    strncpy(g_last_patch, resolved_path, sizeof(g_last_patch) - 1);
    g_last_patch[sizeof(g_last_patch) - 1] = '\0';
    pthread_mutex_unlock(&g_state_lock);

    dk_trigger_ui_redraw(seq, resolved_path);
    double elapsed_ms = dk_now_ms() - t0;

    char resp[256];
    snprintf(resp, sizeof(resp), "OK %u %d %.1f\n", seq, patched_items, elapsed_ms);
    dk_send_line(client_fd, resp);
}

static void dk_serve_client(int client_fd) {
    struct timeval tv;
    tv.tv_sec = 5;
    tv.tv_usec = 0;
    setsockopt(client_fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    setsockopt(client_fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

    char buf[4096];
    size_t used = 0;
    while (used + 1 < sizeof(buf)) {
        ssize_t n = read(client_fd, buf + used, sizeof(buf) - 1 - used);
        if (n < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (n == 0) break;
        used += (size_t)n;
        buf[used] = '\0';
        char *nl = strchr(buf, '\n');
        if (nl) {
            *nl = '\0';
            @autoreleasepool {
                dk_handle_command(client_fd, buf);
            }
            break;
        }
    }
    close(client_fd);
}

static void *dk_accept_loop(void *arg) {
    int listen_fd = *(int *)arg;
    free(arg);
    for (;;) {
        int client = accept(listen_fd, NULL, NULL);
        if (client < 0) {
            if (errno == EINTR) continue;
            if (errno == EBADF || errno == EINVAL) break;
            usleep(10000);
            continue;
        }
        dk_serve_client(client);
    }
    close(listen_fd);
    return NULL;
}

static void dk_spawn_listener(int listen_fd) {
    int *arg = (int *)malloc(sizeof(int));
    if (!arg) {
        close(listen_fd);
        return;
    }
    *arg = listen_fd;
    pthread_t tid;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    if (pthread_create(&tid, &attr, dk_accept_loop, arg) != 0) {
        free(arg);
        close(listen_fd);
    }
    pthread_attr_destroy(&attr);
}

static void dk_start_unix_listener(const char *sock_path) {
    struct sockaddr_un addr;
    if (!sock_path || sock_path[0] == '\0' || strlen(sock_path) >= sizeof(addr.sun_path)) {
        return;
    }
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return;
    unlink(sock_path);
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, sock_path, sizeof(addr.sun_path) - 1);
    mode_t old_mask = umask(0077);
    int rc = bind(fd, (struct sockaddr *)&addr, sizeof(addr));
    umask(old_mask);
    if (rc != 0) {
        close(fd);
        return;
    }
    chmod(sock_path, 0600);
    if (listen(fd, 8) != 0) {
        unlink(sock_path);
        close(fd);
        return;
    }
    dk_spawn_listener(fd);
}

static void dk_start_tcp_listener(int port) {
    if (port <= 0 || port > 65535) return;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons((uint16_t)port);
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0 || listen(fd, 8) != 0) {
        close(fd);
        return;
    }
    dk_spawn_listener(fd);
}

__attribute__((constructor))
static void dk_hotreload_init(void) {
    signal(SIGPIPE, SIG_IGN);
    const char *sock = getenv("DARWINKIT_HOTRELOAD_SOCK");
    if (sock && sock[0] != '\0') {
        dk_start_unix_listener(sock);
    }
    const char *port_str = getenv("DARWINKIT_HOTRELOAD_PORT");
    if (port_str && port_str[0] != '\0') {
        int port = atoi(port_str);
        if (port > 0) {
            dk_start_tcp_listener(port);
        }
    }
}
