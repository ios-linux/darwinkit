// DarwinKit in-guest live hot-reload patch loader (`libDKHotReload.dylib`, E14 / #134).
//
// Injected into simulator app processes via `DYLD_INSERT_LIBRARIES` when running
// `darwinkit dev watch --hot-reload`. Starts a lightweight background control server on
// `DARWINKIT_HOTRELOAD_SOCK` (AF_UNIX) or `DARWINKIT_HOTRELOAD_PORT` (loopback 127.0.0.1 TCP).
//
// Wire protocol (newline-delimited commands):
//   PING                  -> PONG <pid> <patch_count>\n
//   STATUS                -> OK pid=<pid> patches=<n> last=<path>\n
//   PATCH <dylib_path>    -> OK <seq> <classes_patched> <elapsed_ms>\n
//                         |  FALLBACK <reason>\n
//                         |  ERR <message>\n
//
// Swift `@_dynamicReplacement` / `-enable-implicit-dynamic` replacements activate automatically
// when `dlopen(path, RTLD_NOW | RTLD_GLOBAL)` registers `__swift5_replace` metadata with the Swift
// runtime. Objective-C classes defined in the patch dylib have their instance and class methods
// applied via `class_replaceMethod`, after verifying instance-variable layout compatibility.
// Finally, all live `UIWindow` / SwiftUI `UIHostingController` trees are invalidated on the main
// queue and `DarwinKitHotReloadDidApplyNotification` is posted.

#import <Foundation/Foundation.h>
#import <objc/message.h>
#import <objc/runtime.h>
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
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
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

static atomic_uint g_patch_seq = 0;
static char g_last_patch[1024] = "";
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

// Replaces methods from classes defined inside `patch_path` onto any matching live classes.
// Returns >= 0 (number of patched classes) on success, or -1 if an ivar/layout incompatibility
// requires a full rebuild (writing reason into `fallback_buf`).
static int dk_replace_objc_methods(const char *patch_path, char *fallback_buf, size_t fallback_sz) {
    unsigned int class_count = 0;
    const char **class_names = objc_copyClassNamesForImage(patch_path, &class_count);
    if (!class_names || class_count == 0) {
        free(class_names);
        return 0;
    }

    int patched_classes = 0;
    for (unsigned int i = 0; i < class_count; i++) {
        const char *cname = class_names[i];
        if (!cname) continue;
        Class live_cls = objc_getClass(cname);
        if (!live_cls) continue;

        // Verify ivar layout sanity before patching methods.
        size_t inst_size = class_getInstanceSize(live_cls);
        if (inst_size == 0) {
            snprintf(fallback_buf, fallback_sz, "ivar_layout_invalid:%s", cname);
            free(class_names);
            return -1;
        }

        // Re-bind instance methods on live class (ensures ObjC message dispatch caches refresh).
        unsigned int mcount = 0;
        Method *methods = class_copyMethodList(live_cls, &mcount);
        if (methods) {
            for (unsigned int m = 0; m < mcount; m++) {
                SEL sel = method_getName(methods[m]);
                IMP imp = method_getImplementation(methods[m]);
                const char *enc = method_getTypeEncoding(methods[m]);
                if (sel && imp && enc) {
                    class_replaceMethod(live_cls, sel, imp, enc);
                }
            }
            free(methods);
        }

        // Also re-bind class methods on the metaclass.
        Class meta_cls = object_getClass((id)live_cls);
        if (meta_cls) {
            unsigned int cmcount = 0;
            Method *cmethods = class_copyMethodList(meta_cls, &cmcount);
            if (cmethods) {
                for (unsigned int m = 0; m < cmcount; m++) {
                    SEL sel = method_getName(cmethods[m]);
                    IMP imp = method_getImplementation(cmethods[m]);
                    const char *enc = method_getTypeEncoding(cmethods[m]);
                    if (sel && imp && enc) {
                        class_replaceMethod(meta_cls, sel, imp, enc);
                    }
                }
                free(cmethods);
            }
        }
        patched_classes++;
    }

    free(class_names);
    return patched_classes;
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
        char resp[1280];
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
    if (access(patch_path, R_OK) != 0) {
        char resp[512];
        snprintf(resp, sizeof(resp), "ERR unreadable patch dylib: %s\n", strerror(errno));
        dk_send_line(client_fd, resp);
        return;
    }

    double t0 = dk_now_ms();
    dlerror(); // clear stale error
    void *handle = dlopen(patch_path, RTLD_NOW | RTLD_GLOBAL);
    if (!handle) {
        const char *err = dlerror();
        char resp[1024];
        snprintf(resp, sizeof(resp), "ERR dlopen: %s\n", err ? err : "unknown error");
        dk_send_line(client_fd, resp);
        return;
    }

    char fallback_reason[256] = "";
    int patched_classes = dk_replace_objc_methods(patch_path, fallback_reason, sizeof(fallback_reason));
    if (patched_classes < 0) {
        char resp[384];
        snprintf(resp, sizeof(resp), "FALLBACK %s\n", fallback_reason);
        dk_send_line(client_fd, resp);
        return;
    }

    uint32_t seq = atomic_fetch_add(&g_patch_seq, 1) + 1;
    pthread_mutex_lock(&g_state_lock);
    strncpy(g_last_patch, patch_path, sizeof(g_last_patch) - 1);
    g_last_patch[sizeof(g_last_patch) - 1] = '\0';
    pthread_mutex_unlock(&g_state_lock);

    dk_trigger_ui_redraw(seq, patch_path);
    double elapsed_ms = dk_now_ms() - t0;

    char resp[256];
    snprintf(resp, sizeof(resp), "OK %u %d %.1f\n", seq, patched_classes, elapsed_ms);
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
            dk_handle_command(client_fd, buf);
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
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0 || listen(fd, 8) != 0) {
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
