// a64hugecopy [--hot-only] MAP HP [PAD] [HOT_BYTES] (Speed 35 + Wave R E5):
// Builds the huge-page tmpfs copy HP of the shared relocated AOT image MAP (dynarmic a64_emit_x64.cpp
// HugeImageFd) in its own Linux process. Clears PR_SET_THP_DISABLE (inherited from guest processes on
// Linux 6.8 where file-backed MADV_COLLAPSE returns -EINVAL) so MADV_HUGEPAGE + MADV_COLLAPSE promote
// tmpfs shmem pages cleanly to 2 MB huge pages.
//
// Wave R (E5) `.hot.map` Copy Diet:
// When invoked with `--hot-only`, an explicit `HOT_BYTES` 4th argument, `X86SIM_A64_AOT_HOT_ONLY=1`,
// or when a `<MAP>.hot.meta` sidecar is present, copies ONLY the 2 MB-aligned hot prefix (~256 MB cap,
// configurable via `X86SIM_A64_HOT_MAP_MAX_MB`), saving >= 1.4 GB of tmpfs RAM on a 1.84 GB image while
// preserving 2 MB huge-page ITLB coverage for the hot code head!
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#define A64_TWO_MB (2ULL << 20)
#define A64_DEFAULT_HOT_MB 256ULL

static FILE *lg;

static void logf_(const char *fmt, const char *a, unsigned long long x, unsigned long long y) {
    if (!lg) return;
    fprintf(lg, "%ld pid %d: ", (long)time(NULL), getpid());
    fprintf(lg, fmt, a, x, y);
    fputc('\n', lg);
    fflush(lg);
}

static unsigned long long align_up_2mb(unsigned long long v) {
    return (v + A64_TWO_MB - 1ULL) & ~(A64_TWO_MB - 1ULL);
}

static unsigned long long parse_hot_meta_file(const char *meta_path) {
    FILE *f = fopen(meta_path, "r");
    if (!f) return 0;
    char buf[1024];
    size_t n = fread(buf, 1, sizeof buf - 1, f);
    fclose(f);
    buf[n] = '\0';
    const char *k = strstr(buf, "\"hot_bytes\"");
    if (!k) return 0;
    k = strchr(k, ':');
    if (!k) return 0;
    return strtoull(k + 1, NULL, 10);
}

static unsigned long long read_hot_meta_bytes(const char *map_path) {
    char meta_path[4200];
    // 1. Direct sidecar `<MAP>.hot.meta`
    snprintf(meta_path, sizeof meta_path, "%s.hot.meta", map_path);
    unsigned long long v = parse_hot_meta_file(meta_path);
    if (v > 0) return v;

    // 2. Relocated layout maps look like `<dir>/<uuid>-<build>.aot.<layout>.map` or `<dir>/<uuid>-<build>.<layout>.map`;
    //    `aot.rs` writes `<dir>/<uuid>-<build>.aot.hot.meta`! Check both patterns cleanly.
    const char *aot = strstr(map_path, ".aot.");
    if (aot) {
        size_t prefix_len = (size_t)(aot - map_path) + 4u;  // include ".aot"
        if (prefix_len + 10u < sizeof meta_path) {
            memcpy(meta_path, map_path, prefix_len);
            snprintf(meta_path + prefix_len, sizeof meta_path - prefix_len, ".hot.meta");
            v = parse_hot_meta_file(meta_path);
            if (v > 0) return v;
        }
    }
    const char *slash = strrchr(map_path, '/');
    const char *dot = strchr(slash ? slash + 1 : map_path, '.');
    if (dot) {
        size_t prefix_len = (size_t)(dot - map_path);
        if (prefix_len + 16u < sizeof meta_path) {
            memcpy(meta_path, map_path, prefix_len);
            snprintf(meta_path + prefix_len, sizeof meta_path - prefix_len, ".aot.hot.meta");
            v = parse_hot_meta_file(meta_path);
            if (v > 0) return v;
        }
    }
    return 0;
}

static int take_marker(const char *mk) {
    for (int tries = 0; tries < 2; tries++) {
        int k = open(mk, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0644);
        if (k >= 0) {
            char me[32];
            int n = snprintf(me, sizeof me, "%d", getpid());
            if (n <= 0 || write(k, me, (size_t)n) != n) {
                close(k);
                unlink(mk);
                return 0;
            }
            close(k);
            return 1;
        }
        char buf[32] = {0};
        int r = open(mk, O_RDONLY | O_CLOEXEC);
        ssize_t n = r >= 0 ? read(r, buf, sizeof buf - 1) : -1;
        if (r >= 0) close(r);
        pid_t owner = n > 0 ? (pid_t)atoi(buf) : 0;
        int alive = owner > 0 && (kill(owner, 0) == 0 || errno == EPERM);
        struct stat ks;
        if (alive && stat(mk, &ks) == 0 && time(NULL) - ks.st_mtime < 300) return 0;
        unlink(mk);
    }
    return 0;
}

static void write_hp_meta(const char *hp, unsigned long long hot_bytes, unsigned long long total_bytes,
                          unsigned long long pad, unsigned long long pmd_kb, unsigned long long msec) {
    char mp[4220];
    snprintf(mp, sizeof mp, "%s.meta", hp);
    FILE *f = fopen(mp, "w");
    if (!f) return;
    unsigned long long saved = total_bytes > hot_bytes ? (total_bytes - hot_bytes) : 0ULL;
    fprintf(f,
            "{\"hot_bytes\":%llu,\"total_bytes\":%llu,\"pad_bytes\":%llu,\"saved_tmpfs_bytes\":%llu,"
            "\"pmd_mb\":%llu,\"copy_ms\":%llu}\n",
            hot_bytes, total_bytes, pad, saved, pmd_kb >> 10, msec);
    fclose(f);
}

int main(int argc, char **argv) {
    int argi = 1;
    int hot_only = 0;
    if (argi < argc && strcmp(argv[argi], "--hot-only") == 0) {
        hot_only = 1;
        argi++;
    }
    int rem = argc - argi;
    if (rem < 2 || rem > 4) {
        fprintf(stderr, "usage: a64hugecopy [--hot-only] MAP HP [PAD] [HOT_BYTES]\n");
        return 2;
    }
    const char *map = argv[argi];
    const char *hp = argv[argi + 1];
    const unsigned long long pad = rem >= 3 ? strtoull(argv[argi + 2], NULL, 10) : 0ULL;
    unsigned long long hot_limit = rem >= 4 ? strtoull(argv[argi + 3], NULL, 10) : 0ULL;

    const char *env_hot = getenv("X86SIM_A64_AOT_HOT_ONLY");
    if (env_hot && atoi(env_hot) == 1) hot_only = 1;
    if (hot_limit > 0ULL) hot_only = 1;

    // Read sidecar `.hot.meta` budget (from `<MAP>.hot.meta` or `<uuid>-<build>.aot.hot.meta`).
    // IMPORTANT (H2 SIGBUS safety): NEVER silently truncate `HP` when invoked by legacy HugeImageFd
    // without explicit `--hot-only`, `HOT_BYTES`, or `X86SIM_A64_AOT_HOT_ONLY=1`!
    // In legacy full-image mode, `hot_bytes` only restricts MADV_HUGEPAGE/MADV_COLLAPSE to the hot prefix
    // while preserving full `total_src + pad` file length so cold blocks never SIGBUS.
    unsigned long long sidecar = read_hot_meta_bytes(map);
    if (hot_only && hot_limit == 0ULL) {
        if (sidecar > 0ULL) {
            hot_limit = sidecar;
        } else {
            const char *env_mb = getenv("X86SIM_A64_HOT_MAP_MAX_MB");
            unsigned long long cap_mb = env_mb && atol(env_mb) > 0 ? (unsigned long long)atol(env_mb) : A64_DEFAULT_HOT_MB;
            hot_limit = cap_mb << 20;
        }
    }

    // Guests run with PR_SET_THP_DISABLE (host.cpp, RAM 1), which a child inherits: it also kept this copy off
    // 2 MB pages (and made file-backed MADV_COLLAPSE return -EINVAL on Linux 6.8). Clear it here so tmpfs
    // huge-page promotion succeeds cleanly on kernel 6.8+.
    prctl(PR_SET_THP_DISABLE, 0, 0, 0, 0);

    char dir[4096], mk[4200], small[4200], tmp[4200], lp[4200];
    snprintf(dir, sizeof dir, "%s", hp);
    char *sl = strrchr(dir, '/');
    if (!sl) return 2;
    *sl = 0;
    const char *base = sl + 1 - dir + hp;
    snprintf(lp, sizeof lp, "%s/a64hugecopy.log", dir);
    lg = fopen(lp, "a");
    snprintf(mk, sizeof mk, "%s.building", hp);
    snprintf(small, sizeof small, "%s.small", hp);
    snprintf(tmp, sizeof tmp, "%s.tmp.%d", hp, getpid());

    int mfd = open(map, O_RDONLY | O_CLOEXEC);
    struct stat ms, hs;
    if (mfd < 0 || fstat(mfd, &ms) != 0 || ms.st_size <= 0) {
        logf_("no map %s%llu%llu", map, 0, 0);
        if (mfd >= 0) close(mfd);
        return 1;
    }
    const unsigned long long total_src = (unsigned long long)ms.st_size;
    unsigned long long hot_src = total_src;
    if (hot_only && hot_limit > 0ULL && hot_limit < total_src) {
        unsigned long long aligned = align_up_2mb(hot_limit);
        hot_src = aligned < total_src ? aligned : total_src;
    } else if (!hot_only && sidecar > 0ULL && sidecar < total_src) {
        unsigned long long aligned = align_up_2mb(sidecar);
        hot_src = aligned < total_src ? aligned : total_src;
    }
    // Only truncate output HP to `hot_src + pad` when caller explicitly opted into split `.hot.map` mode!
    const unsigned long long copy_src = hot_only ? hot_src : total_src;
    const unsigned long long len = copy_src + pad;
    const unsigned long long huge_len = hot_src + pad;
    if (access(small, F_OK) == 0) {
        close(mfd);
        return 0;
    }
    if (stat(hp, &hs) == 0 && (unsigned long long)hs.st_size == len) {
        close(mfd);
        return 0;
    }

    // detach: libarm64jit waits for this process (a clone child without SIGCHLD); the copy runs in a grandchild
    pid_t c = fork();
    if (c < 0) {
        close(mfd);
        return 1;
    }
    if (c > 0) _exit(0);
    setsid();
    if (nice(10) == -1) {}
    if (!take_marker(mk)) {
        close(mfd);
        return 0;
    }

    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);

    // drop older layouts' copies (mapped ones stay alive until their processes exit)
    DIR *dp = opendir(dir);
    if (dp) {
        struct dirent *de;
        while ((de = readdir(dp))) {
            const char *n = de->d_name;
            if (strcmp(n, ".") && strcmp(n, "..") && strncmp(n, base, strlen(base)) && strstr(n, ".map"))
                unlinkat(dirfd(dp), n, 0);
        }
        closedir(dp);
    }

    int ok = 0;
    unsigned long long pmd_kb = 0, done = 0;
    int w = open(tmp, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (w >= 0 && ftruncate(w, (off_t)len) == 0) {
        unsigned char *m = mmap(NULL, (size_t)len, PROT_READ | PROT_WRITE, MAP_SHARED, w, 0);
        if (m != MAP_FAILED) {
            madvise(m, (size_t)huge_len, MADV_HUGEPAGE);
            if (len > huge_len) {
                madvise(m + huge_len, (size_t)(len - huge_len), MADV_NOHUGEPAGE);
            }
            done = pad;
            while (done < len) {
                size_t want = (size_t)(len - done < (64ULL << 20) ? len - done : (64ULL << 20));
                ssize_t n = pread(mfd, m + done, want, (off_t)(done - pad));
                if (n <= 0) break;
                done += (unsigned long long)n;
            }
            ok = done == len;
#ifdef MADV_COLLAPSE
            if (ok) madvise(m, (size_t)huge_len, MADV_COLLAPSE);
#endif
            if (ok) {
                FILE *sm = fopen("/proc/self/smaps", "r");
                char line[512];
                int in = 0;
                while (sm && fgets(line, sizeof line, sm)) {
                    unsigned long a, b;
                    if (sscanf(line, "%lx-%lx ", &a, &b) == 2) in = a == (unsigned long)m;
                    else if (in && sscanf(line, "ShmemPmdMapped: %lu", &a) == 1) pmd_kb = a;
                }
                if (sm) fclose(sm);
                if (pmd_kb * 1024ULL * 2ULL < huge_len) {
                    ok = 0;
                    int s = open(small, O_WRONLY | O_CREAT | O_CLOEXEC, 0644);
                    if (s >= 0) close(s);
                }
            }
            munmap(m, (size_t)len);
        }
    }
    if (w >= 0) close(w);
    close(mfd);
    if (ok && link(tmp, hp) != 0 && errno != EEXIST) ok = 0;
    unlink(tmp);
    unlink(mk);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    unsigned long long msec =
        (unsigned long long)((t1.tv_sec - t0.tv_sec) * 1000LL + (t1.tv_nsec - t0.tv_nsec) / 1000000LL);
    if (ok) {
        write_hp_meta(hp, copy_src, total_src, pad, pmd_kb, msec);
        logf_("copied %s: %llu MB on 2 MB pages, %llu ms", hp, pmd_kb >> 10, msec);
        if (copy_src < total_src) {
            logf_("hot-map diet %s: copied %llu MB of %llu MB", hp, copy_src >> 20, total_src >> 20);
        }
    } else {
        logf_("no copy %s (copied %llu bytes, mostly small pages or failed), %llu ms", hp, done, msec);
    }
    return ok ? 0 : 1;
}
