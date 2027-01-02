// libarm64jit: guest threads. Each native thread that runs guest code gets its own dynarmic Jit (guest registers) and an 8 MB guest stack; the translated code is shared by all threads of the process (shared_code below).
// Native code may call back into guest code on the same thread (qsort comparators, pthread_once, TSD destructors...):
// call() then runs a nested Jit::Run (re-entrant in our dynarmic fork) on a stack frame 128 bytes below the guest's
// current SP and restores the full guest state afterwards.
#include <dlfcn.h>
#include <exception>
#include <new>
#include <sys/personality.h>
#include "a64.h"
#include <atomic>
#include <algorithm>
#include <limits>
#include <mutex>
#include <unordered_map>
#include <map>
#include <thread>
#include <vector>
#include <cstring>
#include <csignal>
#include <pthread.h>
#include <sys/ioctl.h>
#include <sys/uio.h>
#include <malloc.h>
#include <sched.h>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <ctime>
#include <sys/mman.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <sys/prctl.h>
#include <asm/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace a64 {
extern bool g_step;

static Dynarmic::ExclusiveMonitor *monitor() {
    static auto *m = new Dynarmic::ExclusiveMonitor(64);
    return m;
}
static std::atomic<size_t> g_next_cpu{0};
static std::atomic<int> g_live_threads{0};  // GuestThreads alive (profiling)
// Perf 1: initial-exec (GuestThread::self() runs on every native call; 8 bytes of glibc's static TLS surplus)
static thread_local GuestThread *t_self __attribute__((tls_model("initial-exec")));
static thread_local struct Owner { GuestThread *t = nullptr; ~Owner() { delete t; } } t_owner;

// Darling's threads end without running the ELF's thread_local destructors: a native (Darling) TSD key with a
// destructor frees the thread's GuestThread (Jit, code cache, guest stack) when the thread exits. Before this every
// exited workqueue thread leaked ~20 MB.
// Guest pthread key destructors (guest function addresses; 0 = none), see h_key_create.
static std::atomic<u64> g_key_dtor[GuestThread::kGuestTsdSlots];
void set_guest_key_destructor(u64 key, u64 guest_dtor) {
    if (key < GuestThread::kGuestTsdSlots) g_key_dtor[key].store(guest_dtor);
}
// As libpthread's _pthread_tsd_cleanup: up to PTHREAD_DESTRUCTOR_ITERATIONS (4) passes over the keys, each value
// cleared before its destructor runs (a destructor may set values again). Slots 0-9 are the reserved shared ones.
void GuestThread::run_guest_tsd_destructors() {
    open_fault_signals();  // after libpthread's thread exit blocked every signal
    for (int pass = 0; pass < 4; pass++) {
        bool any = false;
        for (int k = 10; k < kGuestTsdSlots; k++) {
            const u64 v = tsd[k], d = g_key_dtor[k].load(std::memory_order_relaxed);
            if (!v || !d) continue;
            tsd[k] = 0;
            any = true;
            call(d, {v});
        }
        if (!any) break;
    }
}

static void destroy_guest_thread(void *p) {
    auto *t = (GuestThread *)p;
    if (t->depth == 0 && t_self == t) {
        t->run_guest_tsd_destructors();
        gh_thread_fini();
        t_self = nullptr; t_owner.t = nullptr; delete t;
    }
}
// X86SIM_A64_GSAMPLE=<exe name> (debug): a host thread samples the process's main guest thread (from dyld_sim start) every 5 ms (last
// block PC, LR and 6 frame-pointer frames, read with process_vm_readv) and logs the 15 most frequent stacks every 10 s.
// For "busy but nothing visible" loops that perf cannot attribute (JIT frames have no host unwind info).
// X86SIM_A64_GSAMPLE_ALL=1: every guest thread of the process is sampled, and only samples running guest code (not
// in a thunk) count: the busy worker thread instead of an idle main thread. =2: blocked threads too (lock holders).
static std::mutex g_gs_mu;
static std::vector<GuestThread *> g_gs_threads;
static int g_gs_all;  // 1: threads in guest code; 2: every thread (also blocked in a thunk: lock holders)
// Speed 33: sampled execution counts for AOT training (X86SIM_A64_COUNT=1). A host thread looks at every guest thread
// of the process every 4 ms; one running guest code (not in a native thunk) adds a hit to its current block PC. The
// totals go to <key>.<exe>.cnt next to the jitcache .bin every 20 s ("A64CNT1\0", u64 n, n x {u64 pc, u32 hits,
// u32 0}; merged with what the file held when this process started). tools/launcher's hot set weighs blocks by these
// hits (hot::load), so the image keeps the truly hot code first and hot_split_pct can separate hot from cold.
static bool cnt_on() {
    static const bool on = [] { const char *e = getenv("X86SIM_A64_COUNT"); return e && atoi(e) == 1; }();
    return on;
}
std::string jitcache_path();
static void count_start() {
    if (!cnt_on()) return;
    static std::once_flag once;
    std::call_once(once, [] {
        sigset_t all, old;
        sigfillset(&all);
        pthread_sigmask(SIG_SETMASK, &all, &old);
        std::thread([] {
            g_non_darling_thread = true;
            std::unordered_map<u64, u32> mine, base;
            std::string path;
            bool loaded = false, dirty = false;
            u64 ticks = 0;
            for (;;) {
                usleep(4000);
                {
                    std::lock_guard l(g_gs_mu);
                    for (GuestThread *c : g_gs_threads)
                        if (c->jit && c->in_thunk < 0) { const u64 pc = c->jit->GetPC(); if (pc) { mine[pc]++; dirty = true; } }
                }
                if (++ticks % 5000 || !dirty) continue;
                if (path.empty()) {
                    const std::string b = jitcache_path();
                    if (b.size() < 5) continue;
                    path = b.substr(0, b.size() - 4) + ".cnt";
                }
                if (!loaded) {
                    loaded = true;
                    if (FILE *f = fopen(path.c_str(), "rb")) {
                        char h[16]; u64 n = 0;
                        if (fread(h, 1, 16, f) == 16 && !memcmp(h, "A64CNT1", 8) && (memcpy(&n, h + 8, 8), n < (1u << 26)))
                            for (u64 i = 0; i < n; i++) { u64 e[2]; if (fread(e, 1, 16, f) != 16) break; base[e[0]] += (u32)e[1]; }
                        fclose(f);
                    }
                }
                dirty = false;
                std::unordered_map<u64, u32> all = base;
                for (auto &[pc, h] : mine) all[pc] += h;
                const std::string tmp = path + ".tmp." + std::to_string(getpid());
                FILE *f = fopen(tmp.c_str(), "wb");
                if (!f) continue;
                char h[16]{}; memcpy(h, "A64CNT1", 8); const u64 n = all.size(); memcpy(h + 8, &n, 8);
                fwrite(h, 1, 16, f);
                for (auto &[pc, k] : all) { u64 e[2]{pc, k}; fwrite(e, 1, 16, f); }
                if (fclose(f) != 0 || rename(tmp.c_str(), path.c_str()) != 0) unlink(tmp.c_str());
            }
        }).detach();
        pthread_sigmask(SIG_SETMASK, &old, nullptr);
    });
}
static void gsample_register(GuestThread *t) {
    if (!g_gs_all && !cnt_on()) return;
    std::lock_guard l(g_gs_mu); g_gs_threads.push_back(t);
}
void gsample_forget(GuestThread *t) {
    if (!g_gs_all && !cnt_on()) return;
    std::lock_guard l(g_gs_mu);
    g_gs_threads.erase(std::remove(g_gs_threads.begin(), g_gs_threads.end(), t), g_gs_threads.end());
}
void gsample_start(GuestThread *t) {
    if (cnt_on()) { gsample_register(t); count_start(); }
    const char *want = getenv("X86SIM_A64_GSAMPLE"), *exe = getenv("X86SIM_A64_EXE");
    if (!want || !exe) return;
    const char *b = strrchr(exe, '/');
    if (strcmp(want, b ? b + 1 : exe) != 0) return;
    sigset_t all, old;
    sigfillset(&all);
    pthread_sigmask(SIG_SETMASK, &all, &old);
    g_gs_all = getenv("X86SIM_A64_GSAMPLE_ALL") ? atoi(getenv("X86SIM_A64_GSAMPLE_ALL")) : 0;
    if (g_gs_all && !cnt_on()) gsample_register(t);
    std::thread([t]() mutable {
        g_non_darling_thread = true;
        auto rd = [](u64 a) -> u64 {
            u64 v = 0;
            return safe_read(a, &v, 8) ? v : 0;
        };
        std::map<std::vector<u64>, u32> counts;
        std::map<u64, u32> incl;
        u32 n = 0;
        const u32 period = getenv("X86SIM_A64_GSAMPLE_PERIOD") ? atoi(getenv("X86SIM_A64_GSAMPLE_PERIOD")) : 2000;
        const char *sk = getenv("X86SIM_A64_GSAMPLE_SKIP");  // a PC to leave out (the run loop's mach_msg wait)
        const bool skip_stubs = sk && !strcmp(sk, "stubs");  // Speed 33: every thread parked in the stub area
        const u64 skip = sk && !skip_stubs ? strtoull(sk, nullptr, 16) : 0;
        const bool trace = getenv("X86SIM_A64_GSAMPLE_TRACE") != nullptr;
        const int depth = getenv("X86SIM_A64_GSAMPLE_DEPTH") ? atoi(getenv("X86SIM_A64_GSAMPLE_DEPTH")) : 6;
        // logf skips the per-process log on this (non-Darling) thread: X86SIM_A64_GSAMPLE_OUT=<Linux path> writes
        // <path>.<pid> with glibc instead (a job's stderr is often gone)
        FILE *out = nullptr;
        if (const char *o = getenv("X86SIM_A64_GSAMPLE_OUT"))
            out = fopen((std::string(o) + "." + std::to_string(getpid())).c_str(), "a");
        timespec ts0; clock_gettime(CLOCK_MONOTONIC, &ts0);
        auto emit = [out, ts0](const char *line) {
            if (!out) { logf("%s", line); return; }
            timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
            fprintf(out, "%.2f %s\n", (ts.tv_sec - ts0.tv_sec) + (ts.tv_nsec - ts0.tv_nsec) / 1e9, line);
            fflush(out);
        };
        for (;;) {
            usleep(5000);
            std::unique_lock<std::mutex> lk(g_gs_mu, std::defer_lock);
            if (g_gs_all) {  // one sample: a thread in guest code, round robin from a random start
                lk.lock();
                GuestThread *pick = nullptr;
                const size_t m = g_gs_threads.size();
                for (size_t k = 0, r = m ? (size_t)random() % m : 0; k < m && !pick; k++) {
                    GuestThread *c = g_gs_threads[(r + k) % m];
                    // Speed 33: X86SIM_A64_GSAMPLE_SKIP also passes over a thread parked at that guest PC
                    if (c->jit && (c->in_thunk < 0 || g_gs_all == 2) && !(skip && c->jit->GetPC() == skip) &&
                        !(skip_stubs && c->jit->GetPC() >= 0x7f0000000000ull)) pick = c;
                }
                if (!pick) continue;
                t = pick;
            }
            if (!t->jit) continue;
            // a native call in progress is recorded as its thunk index (high marker) in front of the guest pc
            const int32_t th = t->in_thunk;
            std::vector<u64> st{th >= 0 ? 0xF000000000000000ull | (u32)th : 0, t->jit->GetPC(), t->x(30)};
            if (skip && st[0] == skip) continue;
            u64 fp = t->x(29);
            for (int k = 0; k < depth && fp > 0x10000 && !(fp & 7); k++) {
                st.push_back(rd(fp + 8));
                const u64 next = rd(fp);
                if (next <= fp) break;
                fp = next;
            }
            if (trace) {  // X86SIM_A64_GSAMPLE_TRACE=1: every sample with its CLOCK_REALTIME ns (lines up with simhid/ring)
                timespec tr; clock_gettime(CLOCK_REALTIME, &tr);
                char line[1024];
                int o = snprintf(line, sizeof line, "T %llu", (unsigned long long)tr.tv_sec * 1000000000ull + tr.tv_nsec);
                for (u64 a : st) {
                    // Speed 22: the thunk's number, not g_thunks[i].name: thunks are still added while this thread reads
                    // (vector reallocation: the sampler SIGSEGV'd SpringBoard). Names: the thunk table in the log.
                    if (a >> 60 == 0xF) o += snprintf(line + o, sizeof line - o > 0 ? sizeof line - o : 0, " [#%u]", (unsigned)(a & 0xffffffff));
                    else o += snprintf(line + o, sizeof line - o > 0 ? sizeof line - o : 0, " %#lx", (unsigned long)a);
                    if (o >= (int)sizeof line) break;
                }
                if (out) { fputs(line, out); fputc('\n', out); if (n % 200 == 0) fflush(out); }  // Speed 33: survives a kill
            }
            counts[st]++;
            for (size_t i = 0; i < st.size(); i++)
                if (std::find(st.begin(), st.begin() + i, st[i]) == st.begin() + i) incl[st[i]]++;
            if (++n % period) continue;
            std::vector<std::pair<u32, const std::vector<u64> *>> top;
            for (auto &[k, v] : counts) top.push_back({v, &k});
            std::sort(top.begin(), top.end(), [](auto &a, auto &b) { return a.first > b.first; });
            { char l[64]; snprintf(l, sizeof l, "gsample: %u samples", n); emit(l); }
            for (size_t i = 0; i < top.size() && i < 15; i++) {
                char line[1024];
                int o = snprintf(line, sizeof line, "gsample %4u:", top[i].first);
                for (u64 a : *top[i].second) {
                    if (o < 0 || (size_t)o >= sizeof line) break;
                    const size_t rem = sizeof line - (size_t)o;
                    if (a >> 60 == 0xF) {
                        const uint32_t idx = (uint32_t)(a & 0xffffffffu);
                        const char *tname = idx < g_thunks.size() ? g_thunks[idx].name.c_str() : "?";
                        o += snprintf(line + o, rem, " [%s]", tname);
                    } else if (a) {
                        o += snprintf(line + o, rem, " %#lx", (unsigned long)a);
                    }
                }
                emit(line);
            }
            counts.clear();
            // inclusive: every frame address with the samples it appears in (attribute to images offline)
            std::vector<std::pair<u32, u64>> inc;
            for (auto &[a, v] : incl) inc.push_back({v, a});
            std::sort(inc.rbegin(), inc.rend());
            for (size_t i = 0; i < inc.size() && i < 80; i++) {
                char l[64]; snprintf(l, sizeof l, "gsample incl %u %#lx", inc[i].first, (unsigned long)inc[i].second); emit(l);
            }
            incl.clear();
        }
    }).detach();
    pthread_sigmask(SIG_SETMASK, &old, nullptr);
}

// Input 3 (debug): X86SIM_A64_GBT=1: every guest thread of the process is registered, and a host thread dumps all of
// them on request: when <scratch>/gbt/req is newer than the last dump (tools/debug/gbt.sh touches it) or when gdb calls
// a64_gbt_dump(). Per thread: Linux tid, the thunk it is in (host call in progress: its native wait), the kernel's
// wchan and /proc syscall line, guest pc/lr/sp/fp, x0-x7, the mach message header at x0 for mach_msg thunks, and the
// guest frame-pointer chain (40 frames). Output: <scratch>/gbt/<exe>.<pid>.txt (appended), addresses raw plus where()
// for non-cache ones; tools/debug/gbt.sh symbolizes cache addresses with dscsym.py. Off: no registry, no thread.
// read once at load (after the a64-penv constructor, priority 101): a plain load in CallSVC
static const bool g_gbt_on = [] { const char *e = getenv("X86SIM_A64_GBT"); return e && atoi(e) == 1; }();
static bool gbt_on() { return g_gbt_on; }
struct GbtEnt { GuestThread *t; int tid; std::string proc; };  // proc: /proc/<pid>/task/<tid> as /proc sees it
static std::mutex g_gbt_mu;
static std::vector<GbtEnt> g_gbt_threads;
static void gbt_start();
static void gbt_register(GuestThread *t) {
    if (!gbt_on()) return;
    // Darling's container has its own pid namespace but sees the host's /proc: the thread's own entry, by readlink
    char ts[128] = "";
    const ssize_t n = readlink("/proc/thread-self", ts, sizeof ts - 1);
    ts[n > 0 ? n : 0] = 0;
    { std::lock_guard l(g_gbt_mu); g_gbt_threads.push_back({t, (int)syscall(SYS_gettid), n > 0 ? std::string("/proc/") + ts : ""}); }
    gbt_start();
}
static void gbt_forget(GuestThread *t) {
    if (!gbt_on()) return;
    std::lock_guard l(g_gbt_mu);
    g_gbt_threads.erase(std::remove_if(g_gbt_threads.begin(), g_gbt_threads.end(), [t](const GbtEnt &e) { return e.t == t; }), g_gbt_threads.end());
}
// guest memory that may be unmapped: fork-safe safe_read (process_vm_readv + /proc/self/mem fallback)
static bool gbt_rd(u64 a, void *buf, size_t n) {
    return safe_read(a & GuestThread::kTbi, buf, n);
}
static std::string gbt_procline(const std::string &proc, const char *what) {
    std::string r;
    if (proc.empty()) return r;
    if (FILE *f = fopen((proc + "/" + what).c_str(), "r")) { char b[256]; if (fgets(b, sizeof b, f)) r = b; fclose(f); }
    while (!r.empty() && (r.back() == '\n' || r.back() == ' ')) r.pop_back();
    return r;
}
static std::string gbt_dir() { return scratch_dir() + "/gbt"; }
extern "C" __attribute__((visibility("default"), used)) int a64_gbt_dump() {
    const char *exe = getenv("X86SIM_A64_EXE");
    const char *b = exe ? strrchr(exe, '/') : nullptr;
    b = b ? b + 1 : exe ? exe : "?";
    mkdir(gbt_dir().c_str(), 0755);
    const std::string fn = gbt_dir() + "/" + b + "." + std::to_string(getpid()) + ".txt";
    FILE *o = fopen(fn.c_str(), "a");
    if (!o) return -1;
    timespec ts; clock_gettime(CLOCK_REALTIME, &ts);
    std::lock_guard l(g_gbt_mu);
    fprintf(o, "=== gbt %s pid %d time %ld.%03ld threads %zu\n", b, (int)getpid(), (long)ts.tv_sec, ts.tv_nsec / 1000000, g_gbt_threads.size());
    const u32 nth = thunk_count();
    for (const GbtEnt &e : g_gbt_threads) {
        GuestThread *t = e.t;
        if (!t->jit) { fprintf(o, "--- tid %d: no jit\n", e.tid); continue; }
        const int32_t th = t->in_thunk;
        const char *thn = th >= 0 && (u32)th < nth ? g_thunks[th].name.c_str() : "";
        // depth 0: not inside a guest call at all (an idle workqueue thread parked in Darling); the registers are stale
        fprintf(o, "--- tid %d (%s) depth %d %s%s | wchan %s | syscall %s\n", e.tid, e.proc.c_str() + (e.proc.empty() ? 0 : 6), t->depth,
                t->depth == 0 ? "idle (no guest call)" : th >= 0 ? "in thunk " : "running guest", t->depth && th >= 0 ? thn : "",
                gbt_procline(e.proc, "wchan").c_str(), gbt_procline(e.proc, "syscall").c_str());
        if (t->depth == 0) continue;
        const u64 pc = t->jit->GetPC(), lr = t->x(30), sp = t->sp(), fp = t->x(29);
        // tsd[3]: the thread's Mach port name (an os_unfair_lock's owner field), tsd[0]: its pthread_t
        fprintf(o, "  pc %#lx lr %#lx sp %#lx fp %#lx port %#lx pthread %#lx\n  x0-7", (unsigned long)pc, (unsigned long)lr, (unsigned long)sp,
                (unsigned long)fp, t->tsd ? (unsigned long)t->tsd[3] : 0ul, t->tsd ? (unsigned long)t->tsd[0] : 0ul);
        for (int i = 0; i < 8; i++) fprintf(o, " %#lx", (unsigned long)t->x(i));
        fputc('\n', o);
        if (th >= 0 && strstr(thn, "mach_msg")) {
            u32 h[6];  // bits, size, remote, local, voucher, id
            if (gbt_rd(t->x(0), h, sizeof h))
                fprintf(o, "  msg bits %#x size %u remote %#x local %#x voucher %#x id %u (%#x)\n", h[0], h[1], h[2], h[3], h[4], h[5], h[5]);
        }
        auto fr = [&](int k, u64 a) {
            std::string w = a >= 0x180000000ull && a < 0x300000000ull ? "" : where(a);
            fprintf(o, "  #%-2d %#lx %s\n", k, (unsigned long)a, w.c_str());
        };
        fr(-1, pc); fr(0, lr);
        u64 f = fp;
        for (int k = 1; k < 40 && f > 0x10000 && !(f & 7); k++) {
            u64 two[2];
            if (!gbt_rd(f, two, sizeof two)) break;
            fr(k, two[1] & 0x0000ffffffffffffull);
            if (two[0] <= f) break;
            f = two[0];
        }
    }
    fclose(o);
    return 0;
}
// The process's Mach port space, written by the next guest thread to make a native call after a dump request (the
// dumper thread is not a Darling thread and cannot make Mach calls): every name with its type and, for receive rights,
// the queued message count, queue limit, send rights, send-once rights and port set. A message that stays queued on
// a port while the process waits is a lost wakeup.
static std::atomic<int> g_gbt_ports_req{0};
static void gbt_ports_dump() {
    using kr_t = int;
    static auto *task_self = (unsigned *)dsym("mach_task_self_");
    static auto *names = (kr_t (*)(unsigned, unsigned **, unsigned *, unsigned **, unsigned *))dsym("mach_port_names");
    static auto *attrs = (kr_t (*)(unsigned, unsigned, int, int *, unsigned *))dsym("mach_port_get_attributes");
    static auto *vmdealloc = (kr_t (*)(unsigned, uint64_t, uint64_t))dsym("vm_deallocate");
    if (!task_self || !names || !attrs) return;
    const char *exe = getenv("X86SIM_A64_EXE");
    const char *b = exe ? strrchr(exe, '/') : nullptr;
    b = b ? b + 1 : exe ? exe : "?";
    FILE *o = fopen((gbt_dir() + "/" + b + "." + std::to_string(getpid()) + ".ports.txt").c_str(), "a");
    if (!o) return;
    unsigned *nm = nullptr, *ty = nullptr, nn = 0, nt = 0;
    timespec ts; clock_gettime(CLOCK_REALTIME, &ts);
    const kr_t kr = names(*task_self, &nm, &nn, &ty, &nt);
    fprintf(o, "=== ports %s pid %d time %ld.%03ld kr %d names %u\n", b, (int)getpid(), (long)ts.tv_sec, ts.tv_nsec / 1000000, kr, nn);
    unsigned dead = 0;
    for (unsigned k = 0; kr == 0 && k < nn; k++) {
        const unsigned t = ty[k];
        if (t & 0x100000) { dead++; continue; }  // MACH_PORT_TYPE_DEAD_NAME: counted
        if (!(t & 0x20000)) continue;            // MACH_PORT_TYPE_RECEIVE only
        int st[10] = {}; unsigned cnt = 10;      // mach_port_status_t (MACH_PORT_RECEIVE_STATUS = 2)
        attrs(*task_self, nm[k], 2, st, &cnt);
        // pset, seqno, mscount, qlimit, msgcount, sorights, srights, pdrequest, nsrequest, flags
        fprintf(o, "%#x type %#x pset %#x qlimit %d msgs %d sorights %d srights %d flags %#x%s\n", nm[k], t, st[0], st[3], st[4],
                st[5], st[6] ? 1 : 0, st[9], st[4] ? "  <== queued" : "");
    }
    fprintf(o, "dead names %u\n", dead);
    // port sets and their members: a receive right in a set a thread waits on, with a message queued, while that
    // thread stays asleep, is a lost port-set wakeup
    static auto *setstat = (kr_t (*)(unsigned, unsigned, unsigned **, unsigned *))dsym("mach_port_get_set_status");
    for (unsigned k = 0; setstat && kr == 0 && k < nn; k++) {
        if (!(ty[k] & 0x80000)) continue;  // MACH_PORT_TYPE_PORT_SET
        unsigned *mem = nullptr, nmem = 0;
        if (setstat(*task_self, nm[k], &mem, &nmem) != 0) { fprintf(o, "set %#x: status failed\n", nm[k]); continue; }
        fprintf(o, "set %#x: %u members:", nm[k], nmem);
        for (unsigned j = 0; j < nmem; j++) {
            int st[10] = {}; unsigned cnt = 10;
            attrs(*task_self, mem[j], 2, st, &cnt);
            fprintf(o, " %#x%s", mem[j], st[4] ? "(queued)" : "");
        }
        fprintf(o, "\n");
        if (vmdealloc && mem) vmdealloc(*task_self, (uint64_t)mem, nmem * 4ull);
    }
    fclose(o);
    if (vmdealloc && nm) { vmdealloc(*task_self, (uint64_t)nm, nn * 4ull); vmdealloc(*task_self, (uint64_t)ty, nt * 4ull); }
}
static void gbt_svc_hook() {
    if (g_gbt_ports_req.load(std::memory_order_relaxed) && g_gbt_ports_req.exchange(0)) gbt_ports_dump();
}
static void gbt_start() {
    static std::once_flag once;
    std::call_once(once, [] {
        sigset_t all, old;
        sigfillset(&all);
        pthread_sigmask(SIG_SETMASK, &all, &old);
        std::thread([] {
            g_non_darling_thread = true;
            const std::string req = gbt_dir() + "/req";
            struct stat st;
            timespec last{};
            if (stat(req.c_str(), &st) == 0) last = st.st_mtim;  // only requests made after the start
            for (;;) {
                sleep(1);
                if (stat(req.c_str(), &st) != 0) continue;
                if (st.st_mtim.tv_sec == last.tv_sec && st.st_mtim.tv_nsec == last.tv_nsec) continue;
                last = st.st_mtim;
                a64_gbt_dump();
                g_gbt_ports_req = 1;
            }
        }).detach();
        pthread_sigmask(SIG_SETMASK, &old, nullptr);
    });
}

GuestThread &GuestThread::self() {
    if (!t_self) {
        t_owner.t = new GuestThread(); t_self = t_owner.t;
        gsample_register(t_self);
        gbt_register(t_self);
        static unsigned long key = [] {
            unsigned long k = 0;
            auto *create = (int (*)(unsigned long *, void (*)(void *)))dsym("pthread_key_create");
            if (create) create(&k, destroy_guest_thread);
            return k;
        }();
        static auto *setspec = (int (*)(unsigned long, const void *))dsym("pthread_setspecific");
        if (key && setspec) setspec(key, t_self);
    }
    return *t_self;
}

GuestThread *GuestThread::current() { return t_self; }

// Stage 3: one translation cache per process, shared by every guest thread (dynarmic's shared_translations: the
// code reads tpidr/tpidrro and the exclusive-monitor slot from the running thread's JitState). The code calls these
// process-wide callbacks, which forward to the calling thread's GuestThread. X86SIM_A64_SHARED=0: one cache per
// thread (stage 2). Shared code is never freed while the process runs (threads blocked in native calls return
// into it), so the cache is a large reservation: only the code actually emitted is resident.
namespace {
// Speed 9: libswift_Concurrency's dispatch executor (the swift_task_enqueueGlobalWithDeadline path) converts a
// deadline from ns to mach ticks with Apple silicon's timebase inlined (ns * 3 / 125). Our guest timebase is 1/1 (mach
// time counts ns, like Darling's), so every Swift sleep (Task.sleep, Clock.sleep, ...) fired at once: Settings'
// search-field task spun its main thread (~10k wakeups/s, ~90% of a core while idle) and its placeholder crossfade
// never settled. The two words that pick the conversion branch read as "mov x21, x8; b <join>" (deadline unchanged).
// Only when the original words are there (iOS 27.0 24A434 cache); guest memory is not written (MemoryReadCode, like
// swiftconf), so the AOT builder sees the same code. X86SIM_A64_SWIFT_TIMEBASE=0 turns it off (rebuild the image).
constexpr u64 kSwiftDeadlineConv = 0x1c156d4ac;
std::optional<uint32_t> swift_timebase_read_code(u64 a) {
    if (a != kSwiftDeadlineConv && a != kSwiftDeadlineConv + 4) return std::nullopt;
    static const bool ok = [] {
        const char *e = getenv("X86SIM_A64_SWIFT_TIMEBASE");
        if (e && atoi(e) == 0) return false;
        if (timebase_apple()) return false;  // the guest's timebase is 125/3: the inlined conversion is right
        // cmp x8, x9 ; b.lo (x*3 first) ; ... and the join branch both conversions take (b -> 0x1c156d3bc)
        const bool match = GuestThread::rd<uint32_t>(kSwiftDeadlineConv) == 0xeb09011fu &&
                           GuestThread::rd<uint32_t>(kSwiftDeadlineConv + 4) == 0x54000663u &&
                           GuestThread::rd<uint32_t>(0x1c156d4d8) == 0x17ffffb9u;
        if (!match) logf("swift timebase: libswift_Concurrency deadline conversion not found; Task.sleep stays early");
        return match;
    }();
    if (!ok) return std::nullopt;
    return a == kSwiftDeadlineConv ? 0xaa0803f5u /* mov x21, x8 */ : 0x17ffffc3u /* b 0x1c156d3bc */;
}

// Speed 30 debug: X86SIM_A64_AGDL=1 (27.2 24B8117 cache addresses; needs X86SIM_A64_LIVE_ONLY=1 for the process,
// the image holds these blocks translated): AG::Graph::Context::set_deadline(ctx, deadline) logs the deadline relative
// to now; passed_deadline_slow's "passed" exit logs the overshoot. The replaced words are emulated in the handler.
constexpr u64 kAgSetDeadline = 0x1c95106b4, kAgPassed = 0x1c95111f4, kAgPassed2 = 0x1c9511208;
constexpr u64 kAgCancel = 0x1c950c654, kAgCancelApi = 0x1c952c850;  // UpdateStack::cancel, AGGraphCancelUpdate
std::optional<uint32_t> agdl_read_code(u64 a) {
    if (a == kAgCancel || a == kAgCancelApi) {
        static const bool on = getenv("X86SIM_A64_AGDL") && GuestThread::rd<uint32_t>(kAgCancel) == 0xa9bf7bfdu &&
                               GuestThread::rd<uint32_t>(kAgCancelApi) == 0xa9bf7bfdu;
        if (!on) return std::nullopt;
        return 0xD4000001u | (kAgDlCancelSvc << 5);
    }
    if (a == kAgPassed2) {
        static const bool on = getenv("X86SIM_A64_AGDL") && GuestThread::rd<uint32_t>(kAgPassed2) == 0x52800020u;
        if (!on) return std::nullopt;
        return 0xD4000001u | (kAgDlPassedSvc << 5);
    }
    if (a != kAgSetDeadline && a != kAgPassed) return std::nullopt;
    static const bool on = getenv("X86SIM_A64_AGDL") && GuestThread::rd<uint32_t>(kAgSetDeadline) == 0xf9401c08u &&
                           GuestThread::rd<uint32_t>(kAgPassed) == 0x52800020u;
    if (!on) return std::nullopt;
    return 0xD4000001u | ((a == kAgSetDeadline ? kAgDlSetSvc : kAgDlPassedSvc) << 5);
}

// Speed 31 debug: X86SIM_A64_AGOUT=<attribute id, hex> (27.2 24B8117 addresses; with X86SIM_A64_LIVE_ONLY for the
// process): AGGraphSetOutputValue / AGGraphGetOutputValue log when AttributeGraph's current attribute (top frame of
// the thread's UpdateStack: pthread key at 0x22e74c980, frames as in the Speed 30 abort dump) is that attribute
// (0 = every call, first 2000). The replaced first instructions are emulated in the handlers.
constexpr u64 kAgSetOut = 0x1c952c490, kAgGetOut = 0x1c952c91c, kAgKeyVar = 0x22e74c980;
constexpr u64 kAgOutRing = 1 << 16;
struct AgOutEv { u64 frame = 0, value = 0, type = 0, lr = 0; u32 tid = 0; bool set = false, ret = false; uint8_t result = 0; u32 f0 = 0, f1 = 0, v0 = 0, f1a = 0, v0a = 0; u64 val = 0; };
AgOutEv g_agout_ring[kAgOutRing];
std::atomic<u64> g_agout_n{0};
constexpr u64 kAgTableVar = 0x22e74c908;
struct AgOutRet { u64 lr; u32 attr; u32 before[8]; u64 ring; };
thread_local std::vector<AgOutRet> t_agout_ret;
void agout_node(u32 attr, u32 *w) {
    const u64 base = GuestThread::rd<u64>(kAgTableVar);
    for (int i = 0; i < 8; i++) w[i] = base ? GuestThread::rd<u32>(base + attr + 4 * i) : 0;
}
void agout_ret_h(GuestThread &t, u32) {
    if (t_agout_ret.empty()) die("agout: return thunk without a pending set");
    AgOutRet r = t_agout_ret.back();
    t_agout_ret.pop_back();
    u32 w[8];
    agout_node(r.attr, w);
    const u64 base = GuestThread::rd<u64>(kAgTableVar);
    u64 val[2] = {};
    if (base && w[2]) { val[0] = GuestThread::rd<u64>(base + w[2]); val[1] = GuestThread::rd<u64>(base + w[2] + 8); }
    if (r.ring != ~0ull) {  // the abort dump shows it (ring mode: the failing attribute is not known in advance)
        AgOutEv &e = g_agout_ring[r.ring & (kAgOutRing - 1)];
        e.ret = true; e.result = (uint8_t)t.x(0); e.f0 = r.before[0]; e.f1 = r.before[1]; e.v0 = r.before[2]; e.f1a = w[1]; e.v0a = w[2]; e.val = val[0];
    }
    static const u64 want = strtoull(getenv("X86SIM_A64_AGOUT"), nullptr, 16);
    if (want > 1) logf("agout: set returned %lu for attr %#x: node before %08x %08x %08x %08x %08x %08x, after %08x %08x %08x %08x %08x %08x"
         " (flags word +4: %#x -> %#x, value offset +8: %#x -> %#x), value %016lx %016lx, table %#lx",
         (unsigned long)(t.x(0) & 0xff), r.attr, r.before[0], r.before[1], r.before[2], r.before[3], r.before[4], r.before[5],
         w[0], w[1], w[2], w[3], w[4], w[5], r.before[1], w[1], r.before[2], w[2], (unsigned long)val[0], (unsigned long)val[1],
         (unsigned long)base);
    t.set_x(30, r.lr);  // the thunk's "ret" goes back to the caller
}
void agout_arm_return(GuestThread &t, u32 attr, u64 ring) {
    static const u32 thunk = add_thunk("x86sim_agout_ret", agout_ret_h);
    AgOutRet r{t.x(30), attr, {}, ring};
    agout_node(attr, r.before);
    t_agout_ret.push_back(r);
    t.set_x(30, stub_code(thunk));
}
std::optional<uint32_t> agout_read_code(u64 a) {
    if (a != kAgSetOut && a != kAgGetOut) return std::nullopt;
    static const bool on = getenv("X86SIM_A64_AGOUT") && GuestThread::rd<uint32_t>(kAgSetOut) == 0xd10203ffu &&
                           GuestThread::rd<uint32_t>(kAgGetOut) == 0xa9be4ff4u;
    if (!on) return std::nullopt;
    return 0xD4000001u | ((a == kAgSetOut ? kAgOutSetSvc : kAgOutGetSvc) << 5);
}

// Speed 35 debug: X86SIM_A64_AGCHK=1 (27.2 24B8117; with X86SIM_A64_LIVE_ONLY for the process). After the rule runs,
// AG::Graph::UpdateStack::update reloads the node's flags through x28 (= [table base 0x22e74c908] + attribute id,
// computed before the rule; 0x1c950bf90) and aborts "failed to set an initial value" when bit 4 is clear and the value
// type is not empty (0x1c950c138 -> 0x1c950c4b8 -> 0x1c950c628). The SVC replaces that load (ldr w8, [x28, #4]) and
// logs when the cached pointer no longer equals the current base + id, or bit 4 is clear, with both views' flags.
constexpr u64 kAgChkPc = 0x1c950c134;
std::optional<uint32_t> agchk_read_code(u64 a) {
    if (a != kAgChkPc) return std::nullopt;
    static const bool on = getenv("X86SIM_A64_AGCHK") && atoi(getenv("X86SIM_A64_AGCHK")) == 1 && GuestThread::rd<uint32_t>(kAgChkPc) == 0xb9400788u;
    if (!on) return std::nullopt;
    return 0xD4000001u | (kAgChkSvc << 5);
}

// Platforms 1 debug: X86SIM_A64_BLWATCH=<addr>[,<addr>...] (guest addresses of "bl" / "b" instructions, hex): each is read
// by the JIT as "svc #kBlWatchSvc"; the handler logs the call (target, x0-x2, lr) and makes it. "+<hex>": an offset
// from the main executable's load address; "<image file name>+<hex>": from that image's (resolved once it is mapped). Translations with the
// substitution are not meant to be kept: run with X86SIM_A64_JITCACHE=0 X86SIM_A64_AOT=0 (ASLR is always off in the
// simulator; a dylib's address can still vary with what was mapped before it: use "<image>+<hex>").
static const std::vector<u64> &blwatch_sites() {
    static const std::vector<u64> v = [] {
        std::vector<u64> r;
        // "+<offset>": from the main executable's load address (its first mapping in /proc/self/maps)
        u64 exe_base = 0;
        if (const char *exe = getenv("X86SIM_A64_EXE")) {
            const char *bn = strrchr(exe, '/');
            bn = bn ? bn + 1 : exe;
            if (FILE *f = fopen("/proc/self/maps", "r")) {
                char line[1024];
                while (!exe_base && fgets(line, sizeof line, f)) {
                    char *nl = strchr(line, '\n');
                    if (nl) *nl = 0;
                    const char *sl = strrchr(line, '/');
                    if (sl && !strcmp(sl + 1, bn)) exe_base = strtoull(line, nullptr, 16);
                }
                fclose(f);
            }
        }
        if (const char *e = getenv("X86SIM_A64_BLWATCH"))
            for (const char *q = e; *q;) {
                const char *comma = strchr(q, ',');
                if (!comma) comma = q + strlen(q);
                const bool rel = *q == '+';
                const char *h = rel ? q + 1 : q;
                char *end; u64 a = strtoull(h, &end, 16);
                if (end == comma && end != h) r.push_back(rel ? exe_base + a : a);   // else "<image>+<hex>": blwatch_named
                q = *comma ? comma + 1 : comma;
            }
        if (!r.empty()) logf("blwatch: %zu sites (main executable at %#lx)", r.size(), (unsigned long)exe_base);
        return r;
    }();
    return v;
}
// "<image>+<hex>" sites (a dylib's file name, e.g. H264SW.videocodec+156a88): resolved against /proc/self/maps the
// first time a translation runs after that image is mapped (dylibs load after the main executable, wherever mmap put
// them: no randomization, but the order of earlier mappings varies)
static std::vector<std::pair<std::string, u64>> g_bw_named;  // still unresolved
static std::vector<u64> g_bw_named_sites;
static std::mutex g_bw_mu;
static bool blwatch_named_init() {
    static const bool any = [] {
        const char *e = getenv("X86SIM_A64_BLWATCH");
        for (const char *q = e ? e : ""; *q;) {
            const char *plus = strchr(q, '+'), *comma = strchr(q, ',');
            if (!comma) comma = q + strlen(q);
            if (plus && plus > q && plus < comma) g_bw_named.push_back({std::string(q, plus), strtoull(plus + 1, nullptr, 16)});
            q = *comma ? comma + 1 : comma;
        }
        return !g_bw_named.empty();
    }();
    return any;
}
static void blwatch_named_resolve() {
    std::lock_guard<std::mutex> l(g_bw_mu);
    if (g_bw_named.empty()) return;
    FILE *f = fopen("/proc/self/maps", "r");
    if (!f) return;
    char line[1024];
    while (fgets(line, sizeof line, f) && !g_bw_named.empty()) {
        char *nl = strchr(line, '\n');
        if (nl) *nl = 0;
        const char *sl = strrchr(line, '/');
        if (!sl) continue;
        for (size_t i = 0; i < g_bw_named.size();) {
            if (!strcmp(sl + 1, g_bw_named[i].first.c_str())) {
                const u64 site = strtoull(line, nullptr, 16) + g_bw_named[i].second;
                logf("blwatch: %s+%#lx at %#lx", g_bw_named[i].first.c_str(), (unsigned long)g_bw_named[i].second, (unsigned long)site);
                g_bw_named_sites.push_back(site);
                g_bw_named.erase(g_bw_named.begin() + i);
            } else i++;
        }
    }
    fclose(f);
}
std::optional<uint32_t> blwatch_read_code(u64 a) {
    for (u64 w : blwatch_sites())
        if (w == a) return 0xD4000001u | (kBlWatchSvc << 5);
    if (blwatch_named_init()) {
        static std::atomic<u32> calls{0};
        if ((calls.fetch_add(1, std::memory_order_relaxed) & 4095) == 0) {
            bool need = false;
            { std::lock_guard l(g_bw_mu); need = !g_bw_named.empty(); }
            if (need) blwatch_named_resolve();
        }
        std::lock_guard l(g_bw_mu);
        for (u64 w : g_bw_named_sites)
            if (w == a) return 0xD4000001u | (kBlWatchSvc << 5);
    }
    return std::nullopt;
}

// Guest code words for the translator. The first read of each page on a thread checks that it is readable: a jump
// to unmapped memory (a NULL or freed function pointer) gives no word, and dynarmic's block raises NoExecuteFault
// there (ExceptionRaised: SIGSEGV for the guest) instead of the translator faulting in libarm64jit (fatal).
}  // namespace
// Fork-safe, async-signal-safe process-local memory read/write helper.
// Uses typed process_vm_readv/writev (all 6 args in registers; never variadic syscall(), where
// passing 32-bit `0` as the 7th arg on stack leaves garbage in upper 32 bits of flags -> EINVAL).
// Inside a PID namespace or after setuid/caps drop where process_vm_readv returns ESRCH/EPERM/ENOSYS,
// latches per-PID fallback to /proc/self/mem with VMA permission verification (PROCMAP_QUERY on
// Linux >= 6.11, /proc/self/maps scan on older kernels). Never caches /proc FDs across calls because
// guest daemons (launchd_sim, etc.) close all inherited FDs at startup.
namespace {
struct ProcmapQueryAbi {
    uint64_t size, query_flags, query_addr, vma_start, vma_end, vma_flags, vma_page_size, vma_offset, inode;
    uint32_t dev_major, dev_minor, vma_name_size, build_id_size;
    uint64_t vma_name_addr, build_id_addr;
};
static_assert(sizeof(ProcmapQueryAbi) == 104);
constexpr unsigned long kJitProcmapQuery = 0xc0686611ul;

std::atomic<pid_t> g_vm_readv_blocked_pid{0};
std::atomic<bool> g_procmap_unsupported{false};

int open_cloexec(const char *path, int flags) {
    int fd;
    do { fd = open(path, flags | O_CLOEXEC); } while (fd < 0 && errno == EINTR);
    return fd;
}

// Returns +1 if [addr, addr+len) is fully covered by VMAs (writing intersected r/w/x flags to
// `flags_out`), 0 if any gap exists, -1 if PROCMAP_QUERY is unavailable on this kernel.
int procmap_vma_flags(u64 addr, size_t len, uint64_t &flags_out) {
    if (g_procmap_unsupported.load(std::memory_order_relaxed)) return -1;
    const int mfd = open_cloexec("/proc/self/maps", O_RDONLY);
    if (mfd < 0) return -1;
    u64 cur = addr;
    const u64 end = addr + len;
    uint64_t perms = ~0ull;
    int rc = 1;
    while (cur < end) {
        ProcmapQueryAbi q{};
        q.size = sizeof q;
        q.query_addr = cur;
        int r;
        do { r = ioctl(mfd, kJitProcmapQuery, &q); } while (r < 0 && errno == EINTR);
        if (r != 0) {
            if (errno == ENOENT) { rc = 0; break; }
            if (errno == ENOTTY || errno == EINVAL || errno == ENOSYS || errno == EOPNOTSUPP)
                g_procmap_unsupported.store(true, std::memory_order_relaxed);
            rc = -1;
            break;
        }
        if (cur < q.vma_start || q.vma_end <= cur) { rc = 0; break; }
        perms &= q.vma_flags;
        cur = q.vma_end;
    }
    close(mfd);
    if (rc == 1) flags_out = perms;
    return rc;
}

// Async-signal-safe, fork-safe /proc/self/maps fallback for kernels < 6.11 without PROCMAP_QUERY
// (e.g. Ubuntu 24.04 kernel 6.8, WSL2 6.6): verifies that [addr, addr+len) is completely covered
// by contiguous VMAs and outputs the intersection of their r/w/x bits (0x01=r, 0x02=w, 0x04=x).
bool maps_range_perms(u64 addr, size_t len, uint8_t &perms_out) {
    const int fd = open_cloexec("/proc/self/maps", O_RDONLY);
    if (fd < 0) return false;
    u64 cur = addr;
    const u64 end = addr + len;
    uint8_t perms = 0x07;
    char buf[4096];
    char line[512];
    size_t lpos = 0;
    auto parse_hex = [](const char *&p, const char *e, u64 &out) -> bool {
        u64 v = 0;
        const char *start = p;
        while (p < e) {
            char c = *p;
            u64 d;
            if (c >= '0' && c <= '9') d = c - '0';
            else if (c >= 'a' && c <= 'f') d = 10 + (c - 'a');
            else if (c >= 'A' && c <= 'F') d = 10 + (c - 'A');
            else break;
            v = (v << 4) | d;
            ++p;
        }
        out = v;
        return p > start;
    };
    bool done = false;
    for (;;) {
        const ssize_t r = read(fd, buf, sizeof buf);
        if (r < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (r == 0) break;
        for (ssize_t i = 0; i < r && !done; ++i) {
            const char c = buf[i];
            if (c == '\n') {
                if (lpos > 0) {
                    const char *p = line, *e = line + lpos;
                    u64 lo = 0, hi = 0;
                    if (parse_hex(p, e, lo) && p < e && *p == '-' && (++p, parse_hex(p, e, hi)) &&
                        p + 4 < e && *p == ' ') {
                        const uint8_t vma_p = static_cast<uint8_t>((p[1] == 'r' ? 0x01 : 0) |
                                                                   (p[2] == 'w' ? 0x02 : 0) |
                                                                   (p[3] == 'x' ? 0x04 : 0));
                        if (lo > cur) {
                            done = true;  // gap before cur
                        } else if (hi > cur) {
                            perms &= vma_p;
                            if (hi >= end) {
                                cur = end;
                                done = true;
                            } else {
                                cur = hi;
                            }
                        }
                    }
                }
                lpos = 0;
            } else if (lpos < sizeof line) {
                line[lpos++] = c;
            }
        }
        if (done) break;
    }
    close(fd);
    if (cur < end) return false;
    perms_out = perms;
    return true;
}

bool query_range_perms(u64 addr, size_t len, uint8_t &perms_out) {
    uint64_t vma_flags = 0;
    const int pm = procmap_vma_flags(addr, len, vma_flags);
    if (pm == 0) return false;
    if (pm == 1) {
        perms_out = static_cast<uint8_t>(vma_flags & 0x07);
        return true;
    }
    return maps_range_perms(addr, len, perms_out);
}

bool pread_proc_mem(u64 addr, void *buf, size_t n) {
    const int fd = open_cloexec("/proc/self/mem", O_RDONLY);
    if (fd < 0) return false;
    size_t done = 0;
    int saved_err = 0;
    while (done < n) {
        const ssize_t r = pread(fd, static_cast<char *>(buf) + done, n - done,
                                static_cast<off_t>(addr + done));
        if (r > 0) {
            done += static_cast<size_t>(r);
            continue;
        }
        if (r < 0 && errno == EINTR) continue;
        saved_err = (r < 0) ? errno : EFAULT;
        break;
    }
    close(fd);
    if (done != n) {
        errno = saved_err ? saved_err : EFAULT;
        return false;
    }
    return true;
}

bool pwrite_proc_mem(u64 addr, const void *buf, size_t n) {
    const int fd = open_cloexec("/proc/self/mem", O_RDWR);
    if (fd < 0) return false;
    size_t done = 0;
    int saved_err = 0;
    while (done < n) {
        const ssize_t r = pwrite(fd, static_cast<const char *>(buf) + done, n - done,
                                 static_cast<off_t>(addr + done));
        if (r > 0) {
            done += static_cast<size_t>(r);
            continue;
        }
        if (r < 0 && errno == EINTR) continue;
        saved_err = (r < 0) ? errno : EFAULT;
        break;
    }
    close(fd);
    if (done != n) {
        errno = saved_err ? saved_err : EFAULT;
        return false;
    }
    return true;
}
}  // namespace

bool safe_read(u64 addr, void *buf, size_t n) {
    if (!n) return true;
    if (!addr || n > static_cast<size_t>(std::numeric_limits<off_t>::max()) ||
        addr > static_cast<u64>(std::numeric_limits<off_t>::max()) - n) {
        errno = EFAULT;
        return false;
    }
    const pid_t pid = static_cast<pid_t>(syscall(SYS_getpid));
    if (__builtin_expect(g_vm_readv_blocked_pid.load(std::memory_order_relaxed) != pid, 1)) {
        iovec l{buf, n}, r{reinterpret_cast<void *>(addr), n};
        const ssize_t k = process_vm_readv(pid, &l, 1, &r, 1, 0);
        if (k == static_cast<ssize_t>(n)) return true;
        if (k >= 0) {
            errno = EFAULT;
            return false;
        }
        if (errno != ESRCH && errno != EPERM && errno != ENOSYS) return false;
        g_vm_readv_blocked_pid.store(pid, std::memory_order_relaxed);
    }
    // /proc/self/mem pread bypasses PROT_NONE via FOLL_FORCE; require verified readable VMA first.
    uint8_t perms = 0;
    if (!query_range_perms(addr, n, perms) || !(perms & /*PROCMAP_QUERY_VMA_READABLE=*/0x01)) {
        errno = EFAULT;
        return false;
    }
    return pread_proc_mem(addr, buf, n);
}

bool safe_write(u64 addr, const void *buf, size_t n) {
    if (!n) return true;
    if (!addr || n > static_cast<size_t>(std::numeric_limits<off_t>::max()) ||
        addr > static_cast<u64>(std::numeric_limits<off_t>::max()) - n) {
        errno = EFAULT;
        return false;
    }
    const pid_t pid = static_cast<pid_t>(syscall(SYS_getpid));
    if (__builtin_expect(g_vm_readv_blocked_pid.load(std::memory_order_relaxed) != pid, 1)) {
        iovec l{const_cast<void *>(buf), n}, r{reinterpret_cast<void *>(addr), n};
        const ssize_t k = process_vm_writev(pid, &l, 1, &r, 1, 0);
        if (k == static_cast<ssize_t>(n)) return true;
        if (k >= 0) {
            errno = EFAULT;
            return false;
        }
        if (errno != ESRCH && errno != EPERM && errno != ENOSYS) return false;
        g_vm_readv_blocked_pid.store(pid, std::memory_order_relaxed);
    }
    // /proc/self/mem pwrite bypasses PROT_READ/PROT_NONE via FOLL_FORCE; require verified writable VMA first.
    uint8_t perms = 0;
    if (!query_range_perms(addr, n, perms) || !(perms & /*PROCMAP_QUERY_VMA_WRITABLE=*/0x02)) {
        errno = EFAULT;
        return false;
    }
    return pwrite_proc_mem(addr, buf, n);
}

// Mapped but not readable (an execute-only page: a protection key, see host.cpp on_fault) is read directly, as before.
static std::atomic<u64> g_code_unmap_gen{1};
void guest_code_invalidate_unmap() { g_code_unmap_gen.fetch_add(1, std::memory_order_release); }
static constexpr size_t kCodePageCacheSize = 8;  // power of 2: avoids thrashing on cross-page blocks
static thread_local u64 t_code_pages[kCodePageCacheSize] __attribute__((tls_model("initial-exec"))) = {
    ~0ull, ~0ull, ~0ull, ~0ull, ~0ull, ~0ull, ~0ull, ~0ull};
static thread_local u64 t_code_gen __attribute__((tls_model("initial-exec"))) = 0;
static bool code_unmapped(u64 a) {
    unsigned char v;
    return mincore(reinterpret_cast<void *>(a & GuestThread::kTbi & ~0xfffull), 1, &v) != 0 && errno == ENOMEM;
}
std::optional<uint32_t> guest_code_word(u64 a) {
    const u64 ua = a & GuestThread::kTbi;
    const u64 p = ua >> 12;
    const u64 gen = g_code_unmap_gen.load(std::memory_order_acquire);
    if (__builtin_expect(gen != t_code_gen, 0)) {
        for (size_t i = 0; i < kCodePageCacheSize; i++) t_code_pages[i] = ~0ull;
        t_code_gen = gen;
    }
    const bool single_page = (ua & 0xfffull) <= 0xffcull;
    if (__builtin_expect(!single_page || t_code_pages[p & (kCodePageCacheSize - 1)] != p, 0)) {
        if (!ua) return std::nullopt;
        uint32_t w = 0;
        const pid_t pid = static_cast<pid_t>(syscall(SYS_getpid));
        bool blocked = g_vm_readv_blocked_pid.load(std::memory_order_relaxed) == pid;
        if (!blocked) {
            iovec l{&w, 4}, r{reinterpret_cast<void *>(ua), 4};
            const ssize_t k = process_vm_readv(pid, &l, 1, &r, 1, 0);
            if (k == 4) {
                if (single_page) t_code_pages[p & (kCodePageCacheSize - 1)] = p;
                return w;
            }
            if (k < 0 && (errno == ESRCH || errno == EPERM || errno == ENOSYS)) {
                g_vm_readv_blocked_pid.store(pid, std::memory_order_relaxed);
                blocked = true;
            } else {
                if (code_unmapped(ua)) return std::nullopt;
                if (!single_page && code_unmapped(ua + 3)) return std::nullopt;
                return GuestThread::rd<uint32_t>(ua);
            }
        }
        // PID-namespace / non-dumpable fallback: verify covering VMA(s) have R or X, then read via /proc/self/mem.
        uint8_t perms = 0;
        if (!query_range_perms(ua, 4, perms) || !(perms & /*R|X=*/0x05)) return std::nullopt;
        if (!pread_proc_mem(ua, &w, 4)) return std::nullopt;
        if (single_page && (perms & /*R=*/0x01)) {
            t_code_pages[p & (kCodePageCacheSize - 1)] = p;
        }
        return w;
    }
    return GuestThread::rd<uint32_t>(ua);
}
namespace {

struct Forward final : Dynarmic::A64::UserCallbacks {
    static GuestThread &T() { return *t_self; }
    std::optional<uint32_t> MemoryReadCode(u64 a) override {
        if (__builtin_expect(g_dbg_nbp.load(std::memory_order_relaxed) != 0, 0))
            if (auto w = dbg_read_code(a)) return w;
        // lldb's image list notifier is a "ret" only the code fetch has (gdbstub.cpp), also before lldb set any
        // breakpoint: a process started under the debugger (X86SIM_A64_DEBUG=wait, x86sim debug --launch) reached it
        // from dyld's first image list change with none set and ran its header padding (EXC_BAD_INSTRUCTION, udf)
        if (__builtin_expect((a & GuestThread::kTbi) == dbg_notifier(), 0) && a) return 0xD65F03C0u;
        if (auto w = swiftconf_read_code(a)) return w;
        if (auto w = dyld_scan_read_code(a)) return w;
        if (auto w = swifttype_read_code(a)) return w;
        if (auto w = swift_arc_read_code(a)) return w;
        if (auto w = swift_timebase_read_code(a)) return w;
        if (auto w = agdl_read_code(a)) return w;
        if (auto w = astc_read_code(a)) return w;
        if (auto w = lzfse_read_code(a)) return w;
        if (auto w = dyldapi_read_code(a)) return w;
        if (auto w = objc_exc_read_code(a)) return w;
        if (auto w = agout_read_code(a)) return w;
        if (auto w = agchk_read_code(a)) return w;
        if (__builtin_expect(!blwatch_sites().empty() || blwatch_named_init(), 0))
            if (auto w = blwatch_read_code(a)) return w;
        tbi_note_masked_code_fetch(a);
        return guest_code_word(a);
    }
    uint8_t MemoryRead8(u64 a) override { return GuestThread::rd<uint8_t>(a); }
    uint16_t MemoryRead16(u64 a) override { return GuestThread::rd<uint16_t>(a); }
    uint32_t MemoryRead32(u64 a) override { return GuestThread::rd<uint32_t>(a); }
    u64 MemoryRead64(u64 a) override { return GuestThread::rd<u64>(a); }
    // Speed 17: an import stub's GOT slot, for the guarded direct link (A64StubLinkPass). Only slots and targets in
    // the persisted window (shared cache + placed images: fixed per cache key), read without faulting. Unbound
    // slots (chained-fixup encodings in the AOT builder's unbound placed images) fall outside the window.
    std::optional<u64> MemoryReadConstant64(u64 a) override {
        constexpr u64 lo = 0x180000000ull, hi = 0x300000000ull;  // jitcache.cpp kCacheLo / kCacheHi
        if (a < lo || a + 8 > hi || (a & 7)) return std::nullopt;
        u64 v = 0;
        if (!safe_read(a, &v, 8)) return std::nullopt;
        if (v < lo || v >= hi) return std::nullopt;
        return v;
    }
    Dynarmic::A64::Vector MemoryRead128(u64 a) override { return GuestThread::rd<Dynarmic::A64::Vector>(a); }
    void MemoryWrite8(u64 a, uint8_t v) override { GuestThread::wr(a, v); }
    void MemoryWrite16(u64 a, uint16_t v) override { GuestThread::wr(a, v); }
    void MemoryWrite32(u64 a, uint32_t v) override { GuestThread::wr(a, v); }
    void MemoryWrite64(u64 a, u64 v) override { GuestThread::wr(a, v); }
    void MemoryWrite128(u64 a, Dynarmic::A64::Vector v) override { GuestThread::wr(a, v); }
    bool MemoryWriteExclusive8(u64 a, uint8_t v, uint8_t e) override { return T().MemoryWriteExclusive8(a, v, e); }
    bool MemoryWriteExclusive16(u64 a, uint16_t v, uint16_t e) override { return T().MemoryWriteExclusive16(a, v, e); }
    bool MemoryWriteExclusive32(u64 a, uint32_t v, uint32_t e) override { return T().MemoryWriteExclusive32(a, v, e); }
    bool MemoryWriteExclusive64(u64 a, u64 v, u64 e) override { return T().MemoryWriteExclusive64(a, v, e); }
    bool MemoryWriteExclusive128(u64 a, Dynarmic::A64::Vector v, Dynarmic::A64::Vector e) override { return T().MemoryWriteExclusive128(a, v, e); }
    void InterpreterFallback(u64 pc, size_t n) override { T().InterpreterFallback(pc, n); }
    void CallSVC(uint32_t swi) override { T().CallSVC(swi); }
    void ExceptionRaised(u64 pc, Dynarmic::A64::Exception e) override { T().ExceptionRaised(pc, e); }
    void InstructionCacheOperationRaised(Dynarmic::A64::InstructionCacheOperation op, u64 value) override {
        T().InstructionCacheOperationRaised(op, value);
    }
    void AddTicks(u64) override {}
    u64 GetTicksRemaining() override { return ~0ull; }
    u64 GetCNTPCT() override { return T().GetCNTPCT(); }
};
}

static bool shared_translations() {
    static const bool on = !(getenv("X86SIM_A64_SHARED") && atoi(getenv("X86SIM_A64_SHARED")) == 0);
    return on;
}

// Speed 6 (shared AOT image): translated code embeds the code cache address, the FastDispatch table (mapped after the
// code cache), the callbacks object and the inline objc counters. All of them sit at fixed addresses so the relocated
// image is byte-identical in every process: the code cache at kNoAslrCodeBase when ASLR is off (launchd_sim's
// children; the library's own address still differs by executable), else 1 GB below this library (rel32 reach to it
// < 2 GB), and the rest in a fixed data page 2 MB below the code cache.
constexpr u64 kNoAslrCodeBase = 0x7fffa0000000ull;
// Speed 18: the shared code cache holds the AOT image plus room for this process's own translations. Default 768 MB;
// with a larger image, image + 384 MB. RAM 13: up to 2000 MB (was 1344: rel32 reach of libarm64jit and glibc for the
// prelude's near host calls). Every host call now goes through a stub page 4 MB below the cache (host_call_stubs), so
// the cache needs reach only to that page and FixedData. X86SIM_A64_CODECACHE_MB overrides.
constexpr u64 kMaxCodeCacheMb = 2000;
static u64 code_cache_mb() {
    static const u64 mb = []() -> u64 {
        if (const char *e = getenv("X86SIM_A64_CODECACHE_MB")) { const int v = atoi(e); if (v >= 64) return std::min<u64>(v, kMaxCodeCacheMb); }
        const u64 img = jitcache_image_code_bytes() >> 20;
        return std::clamp<u64>(img + 384, 768, kMaxCodeCacheMb);
    }();
    return mb;
}
// Shared translations never free code, so a full cache aborted the process ("shared code cache full"): with a large
// image (1.7 GB after training on many apps) Safari, Maps or Photos with accessibility on ran out of the ~260 MB left.
// The cache's prelude and constant pool sit at its start, and every host call goes through the stub page, so a second
// region right below (under the stub page and FixedData) is within rel32 reach of all a block needs: the cache goes on
// there when full (BlockOfCode::SwitchToOverflow). Only address space until then (PROT_NONE, no commit). Blocks there
// link to blocks in the cache only within rel32 reach (else through fast dispatch). The AOT builders lay out their
// chunks in the main cache only: none there. X86SIM_A64_CODECACHE_OVERFLOW_MB=N overrides (0: none).
constexpr u64 kOverflowMb = 2016;
static u64 code_cache_overflow_mb() {
    if (getenv("X86SIM_A64_AOT_BUILD") || getenv("X86SIM_A64_AOT_JOB")) return 0;
    if (const char *e = getenv("X86SIM_A64_CODECACHE_OVERFLOW_MB")) return std::min<u64>(std::max(atoi(e), 0), kOverflowMb);
    return kOverflowMb;
}
static u64 code_cache_base() {
    static const u64 base = []() -> u64 {
        // the cache ends where the 768 MB one always ended (kNoAslrCodeBase + 768 MB) and grows downwards
        if (personality(0xffffffff) & ADDR_NO_RANDOMIZE) return kNoAslrCodeBase + (768ull << 20) - (code_cache_mb() << 20);
        Dl_info di{};
        // below libarm64jit, as close as fits (builders use slabs of up to kMaxCodeCacheMb)
        return dladdr((void *)&code_cache_base, &di) && di.dli_fbase
                   ? ((u64)di.dli_fbase - std::max<u64>(1ull << 30, (code_cache_mb() << 20) + (64ull << 20))) & ~0xfffffull : 0;
    }();
    return base;
}
FixedData &fixed_data() {
    static FixedData *fd = [] {
        void *p = MAP_FAILED;
        if (const u64 b = code_cache_base())
            p = mmap((void *)(b - 0x200000), sizeof(FixedData), PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
        if (p == MAP_FAILED) p = mmap(nullptr, sizeof(FixedData), PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        return new (p) FixedData();
    }();
    return *fd;
}

// RAM 13: host-call stubs (16 bytes each, 64K of them) at a fixed address 4 MB below the code cache, filled as the
// emitter needs them (the prelude first, in the same order in every process, so the prelude bytes stay shareable).
static void host_call_stubs() {
    constexpr size_t kBytes = 1u << 20;
    const u64 b = code_cache_base();
    if (!b || (getenv("X86SIM_A64_HOSTSTUBS") && atoi(getenv("X86SIM_A64_HOSTSTUBS")) == 0)) return;
    void *p = mmap((void *)(b - 0x400000), kBytes, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (p == MAP_FAILED) { logf("hoststubs: %#llx taken", (unsigned long long)(b - 0x400000)); return; }
    prctl(0x53564d41 /* PR_SET_VMA */, 0 /* ANON_NAME */, (unsigned long)p, kBytes, (unsigned long)"a64:hoststubs");
    Dynarmic::A64::Jit::SetHostCallStubs(p, kBytes);
}

static Dynarmic::A64::Jit::SharedCode *g_shared_code;  // for memlog from host threads (never freed)
static std::shared_ptr<Dynarmic::A64::Jit::SharedCode> shared_code(const Dynarmic::A64::UserConfig &thread_cfg) {
    static std::shared_ptr<Dynarmic::A64::Jit::SharedCode> code = [&] {
        static_assert(sizeof(Forward) <= sizeof(FixedData::callbacks));
        Dynarmic::A64::UserConfig c = thread_cfg;
        c.callbacks = new (fixed_data().callbacks) Forward;
        c.shared_translations = true;
        c.tpidr_el0 = nullptr; c.tpidrro_el0 = nullptr;
        // Shared BlockLinking uses atomic 8-byte patch heads (see EmitSharedPatchSite). Required for
        // boot-to-home: with linking off, SpringBoard livelocks in the dispatcher (billions of
        // lookups, idle black). X86SIM_A64_LINK=0 disables linking for experiments.
        // Fastmem fault "recompile" Invalidates/Unpatches from the SIGSEGV handler — even with
        // shared_mutex held that still patches live code; redirect the fault via FakeCall only
        // (recompile_on_*_failure = false). FastDispatch stays (16-byte atomic data). RSB: see below.
        if (getenv("X86SIM_A64_LINK") && atoi(getenv("X86SIM_A64_LINK")) == 0) {
            c.optimizations &= ~Dynarmic::OptimizationFlag::BlockLinking;
        }
        // Speed 25: a pop checks the shared invalidate generation (A64JitState::rsb_gen): after another thread's
        // Invalidate/ClearCache this thread's entries are dropped and the return goes through FastDispatch. On by default
        // (X86SIM_A64_RSB=0: off, experiments only; code-shaping: PushRSB and the pop terminal are in the image).
        if (getenv("X86SIM_A64_RSB") && atoi(getenv("X86SIM_A64_RSB")) == 0) {
            c.optimizations &= ~Dynarmic::OptimizationFlag::ReturnStackBuffer;
        }
        // Speed 29 (experiments): X86SIM_A64_OPT_KEEP=<hex mask> keeps only these Dynarmic::OptimizationFlag bits (with
        // X86SIM_A64_LIVE_ONLY for the process: image code was translated with the defaults).
        if (const char *e = getenv("X86SIM_A64_OPT_KEEP"))
            c.optimizations = Dynarmic::OptimizationFlag((u32)c.optimizations & (u32)strtoul(e, nullptr, 16));
        // X86SIM_A64_SAFE=1: also drop FastDispatch (narrows shared races further for experiments).
        if (getenv("X86SIM_A64_SAFE") && atoi(getenv("X86SIM_A64_SAFE")) == 1) {
            c.optimizations &= ~Dynarmic::OptimizationFlag::FastDispatch;
            c.optimizations &= ~Dynarmic::OptimizationFlag::ReturnStackBuffer;
        }
        // X86SIM_A64_FASTDISPATCH=0: drop FastDispatch only (keep other SAFE-independent opts).
        if (getenv("X86SIM_A64_FASTDISPATCH") && atoi(getenv("X86SIM_A64_FASTDISPATCH")) == 0) {
            c.optimizations &= ~Dynarmic::OptimizationFlag::FastDispatch;
        }
        // Speed 20: LDXR/STXR without the process-wide monitor: STXR is a lock cmpxchg against the value its LDXR
        // read, with a reservation private to the thread (QEMU user-mode semantics; only ABA differs from real LL/SC).
        // The global monitor took a spinlock and scanned all 64 slots on every STXR: objc retain/release were ~1/3 of
        // SpringBoard's CPU on a tap. X86SIM_A64_STRICT_MONITOR=1 restores it (a code-shaping flag: key bit 19).
        if (!strict_monitor()) {
            c.unsafe_optimizations = true;
            c.optimizations |= Dynarmic::OptimizationFlag::Unsafe_IgnoreGlobalMonitor;
        }
        // Inv 169 Wave D: skip ARM default-NaN canonicalization / payload propagation on x86-64 SSE/AVX
        // FP ops (matches Rosetta 2 / QEMU user-mode; isnan() semantics preserved). Opt-out: X86SIM_A64_STRICT_NAN=1.
        if (!(getenv("X86SIM_A64_STRICT_NAN") && atoi(getenv("X86SIM_A64_STRICT_NAN")) == 1)) {
            c.unsafe_optimizations = true;
            c.optimizations |= Dynarmic::OptimizationFlag::Unsafe_InaccurateNaN;
        }
        c.recompile_on_fastmem_failure = tbi_adaptive_enabled() && !shared_translations();
        c.recompile_on_exclusive_fastmem_failure = false;
        // Per process (reserved; only emitted pages are resident). Stage 2's per-thread 8 MB is too small here.
        // Speed 8: 384 MB (was 256): the AOT image with MTLCompilerService and iconservicesagent holds ~230 MB of
        // code, and SpringBoard's own new code no longer fit ("shared code cache full").
        // Speed 12: 768 MB. The image trained on SpringBoard after home, Settings sub-pages, the keyboard and the stock
        // apps holds ~380 MB of code and filled 384 MB (SpringBoard aborted in a loop).
        c.code_cache_size = (size_t)code_cache_mb() << 20;
        if (const u64 b = code_cache_base()) {
            Dynarmic::A64::Jit::SetCodeCacheAddress(b);
            if (const u64 ov = code_cache_overflow_mb()) Dynarmic::A64::Jit::SetCodeCacheOverflow(b - (8ull << 20), (size_t)ov << 20);
            Dynarmic::A64::Jit::SetNoticeHook([](const char *line) { logf("%s", line); });
            // Inv 170 (E2): enable RIP-relative invalidate_gen only when FixedData landed at its
            // deterministic code_cache_base() - 0x200000 address (shared-AOT & rel32 safe).
            if (reinterpret_cast<u64>(&fixed_data()) == b - 0x200000) {
                c.external_invalidate_gen = &fixed_data().invalidate_gen;
                c.external_fast_dispatch_table_ptr = &fixed_data().fast_dispatch_table_ptr;
            }
        }
        host_call_stubs();
        auto sc = Dynarmic::A64::Jit::MakeSharedCode(c);
        jitcache_set_shared(sc);
        g_shared_code = sc.get();
        jitcache_try_load(*sc);
        return sc;
    }();
    return code;
}

bool memcheck() {
    static const bool v = getenv("X86SIM_A64_MEMCHECK") && atoi(getenv("X86SIM_A64_MEMCHECK")) == 1;
    return v;
}

static std::unique_ptr<Dynarmic::A64::Jit> make_jit(const Dynarmic::A64::UserConfig &cfg) {
    if (shared_translations()) return std::make_unique<Dynarmic::A64::Jit>(cfg, shared_code(cfg));
    return std::make_unique<Dynarmic::A64::Jit>(cfg);
}

std::unique_ptr<Dynarmic::A64::Jit> dbg_make_jit(GuestThread &t) { return make_jit(t.cfg); }

GuestThread::GuestThread() {
    open_fault_signals();
    // The guest has its own TSD (tpidrro_el0): slots 0-9 (pthread_self, errno, mach thread self, ...) are copied from
    // Darling's native TSD (the gs base on x86_64); keys 10+ are the guest's alone. Sharing the native array let
    // Darling's own libobjc/libdispatch destructors free guest values at thread exit (SIGABRT in every daemon).
    // Guest key destructors run at thread exit (run_guest_tsd_destructors).
    unsigned long gs = 0;
    syscall(SYS_arch_prctl, ARCH_GET_GS, &gs);
    tsd = (u64 *)calloc(kGuestTsdSlots, 8);
    native_tsd = (u64 *)gs;
    if (gs) memcpy(tsd, (void *)gs, 10 * 8);
    {  // Perf 22: guest TSD slot 766 = 1 on the main thread, 2 elsewhere (pthread_main_np's guest code; 0: ask natively)
        static auto *main_np = (void *(*)())dsym("pthread_main_thread_np");
        if (gs && main_np) tsd[766] = tsd[0] == (u64)main_np() ? 1 : 2;
        // PR #79: guest TSD slot 765 = pthread_threadid_np (Darling's gs:[-8] thread_id for inline pthread_mutex).
        static auto *tid_np = (int (*)(void *, uint64_t *))dsym("pthread_threadid_np");
        if (tid_np) {
            uint64_t tid = 0;
            if (tid_np(nullptr, &tid) == 0) tsd[kSelfTidSlot] = tid;
        }
    }
    tpidrro = (u64)tsd;
    Dynarmic::A64::UserConfig &c = cfg;
    c.callbacks = this;
    c.processor_id = g_next_cpu++ % 64;
    c.global_monitor = monitor();
    c.fastmem_pointer = 0;               // identity mapping: guest address == host address
    c.fastmem_address_space_bits = 47;   // x86-64 user space
    c.silently_mirror_fastmem = false;
    c.fastmem_exclusive_access = true;
    // RAM 3: no inline address check: an address above 47 bits (a top-byte tag) is non-canonical and faults into the
    // fastmem handler, which calls the callback (drops the tag). X86SIM_A64_MEMCHECK=1: the old mov/shr 47/jnz +
    // stub per access (code-shaping: key bit 20).
    c.fastmem_unchecked = !memcheck();
    c.enable_cycle_counting = false;
    c.wall_clock_cntpct = true;
    c.cntfrq_el0 = timebase_apple() ? 24000000 : 1000000000;  // ns like Darling's mach time (1/1), or 24 MHz (125/3)
    c.tpidr_el0 = &tpidr;
    c.tpidrro_el0 = &tpidrro;
    // Hybrid svc;ret (frontend) / Inv 148: a thunk block ends in FastDispatchHint instead of PopRSBHint, avoiding
    // ReturnFromRunCode on every libsystem thunk (~17.8K/s exits saved). Opt-out with X86SIM_A64_FUSE_SVC=0.
    c.fuse_svc_ret = !(getenv("X86SIM_A64_FUSE_SVC") && atoi(getenv("X86SIM_A64_FUSE_SVC")) == 0);
    // Translate 1 (2026-11-25): X86SIM_A64_SIDE_EXITS=N: a conditional branch is a side exit and the block goes on, up
    // to N per block (dynarmic's TranslationOptions::max_side_exits; tests/arm64/sidexit.c). Off by default: on an
    // iPhone 18 Pro boot without the cache, -14% blocks but more instructions translated twice (the code after an
    // exit is reached on its own too): CPU and translation time within noise of off.
    // Translate 2 (2026-11-25): tiered translation: a block runs in dynarmic's small A64 interpreter (a64_interp.cpp:
    // integer code, loads/stores, branches) its first N times and is translated after that. Most of what a process
    // translates while starting runs a few times. X86SIM_A64_INTERP=N (0: off) overrides globally. Default 2 for
    // daemons/system apps (preserves cold-boot speed); user .app/ bundles default to X86SIM_A64_INTERP_APP (default 1)
    // to halve first-interaction burst warmup without hurting cold daemon boot.
    c.interpret_threshold = [] {
        if (const char *e = getenv("X86SIM_A64_INTERP")) return (size_t)std::max(0, atoi(e));
        const char *exe = getenv("X86SIM_A64_EXE");
        // X86SIM_A64_EXE is a Linux host path (e.g. .../RuntimeRoot/Applications/Maps.app/Maps for system apps,
        // .../Containers/Bundle/Application/<UUID>/Foo.app/Foo for installed 3rd-party apps).
        const bool user_app = exe && strstr(exe, "/Containers/Bundle/Application/") && !strstr(exe, ".appex/");
        const bool interactive_ui = exe && (strstr(exe, "/Preferences") || strstr(exe, "/SpringBoard") ||
                                            strstr(exe, "/kbd") || strstr(exe, "/InputUI"));
        if (user_app || interactive_ui) {
            const char *ae = getenv("X86SIM_A64_INTERP_APP");
            return ae ? (size_t)std::max(0, atoi(ae)) : (size_t)1;
        }
        return (size_t)2;
    }();
    // Inv 171 (F1-P0-2): cold-deferred forward-only side exits (offset > 0, never backward loop
    // back-edges) emit straight-line hot fallthrough with a single not-taken jCC to the deferred tail,
    // keeping X19..X28/X1..X7 live across nil/bounds guards. Default 2; opt-out X86SIM_A64_SIDE_EXITS=0.
    c.max_side_exits = [] { const char *e = getenv("X86SIM_A64_SIDE_EXITS"); return e ? (size_t)std::max(0, atoi(e)) : (size_t)2; }();
    // Speed 17: guarded direct links for import stubs (X86SIM_A64_STUBLINK=0: off)
    c.link_import_stubs = !(getenv("X86SIM_A64_STUBLINK") && atoi(getenv("X86SIM_A64_STUBLINK")) == 0);
    // Perf 9: forward block links skip the halt check (X86SIM_A64_HALT_ALL=1: every link checks; code-shaping, debug only)
    c.halt_check_all_links = getenv("X86SIM_A64_HALT_ALL") && atoi(getenv("X86SIM_A64_HALT_ALL")) == 1;
    // Inv 174 (J2): iOS Simulator guest PCs are canonical Linux x86-64 userland addresses (< 2^48, top byte 0).
    c.canonical_user_pc = !(getenv("X86SIM_A64_CANONICAL_PC") && atoi(getenv("X86SIM_A64_CANONICAL_PC")) == 0);
    // Perf 14 / Inv 169 Wave D: guest registers kept in r12/r13/r14/rbp across blocks
    // (X86SIM_A64_PIN="32,0,8,31": NZCV, x0, x8, sp; up to 4; "-1": none; code-shaping).
    {
        const char *pin = getenv("X86SIM_A64_PIN");
        if (!pin) pin = "32,0,8,31";  // NZCV (32), x0 (0), x8 (8), SP (31) in r12/r13/r14/rbp
        int i = 0;
        for (const char *q = pin; *q && i < 4;) {
            c.pinned_regs[i++] = (int8_t)atoi(q);
            while (*q && *q != ',') q++;
            if (*q == ',') q++;
        }
    }
    // Perf 8: the stub dylibs' svc thunk blocks are persisted (same code in every process: stub_code_hash)
    if (stub_fixed_address("/usr/lib/system/libsystem_kernel.dylib")) {
        c.persist_svc_lo = kStubBase;
        c.persist_svc_hi = kStubBase + 3 * kStubSlot;
    }
    if (!(getenv("X86SIM_A64_INLINE_MEM") && atoi(getenv("X86SIM_A64_INLINE_MEM")) == 0)) {
        c.inline_platform_memmove = stub_platform_memmove();
        c.inline_platform_memcpy = stub_platform_memcpy();
        c.inline_platform_bzero = stub_platform_bzero();
    }
    if (!(getenv("X86SIM_A64_GUEST_LOCKS") && atoi(getenv("X86SIM_A64_GUEST_LOCKS")) == 0) &&
        !(getenv("X86SIM_A64_INLINE_ARC") && atoi(getenv("X86SIM_A64_INLINE_ARC")) == 0)) {
        c.inline_pthread_mutex_lock = stub_pthread_mutex_lock();
        c.inline_pthread_mutex_unlock = stub_pthread_mutex_unlock();
        c.inline_pthread_mutex_trylock = stub_pthread_mutex_trylock();
    }
    native_objc_configure_jit(c);
    inline_hooks_configure_jit(c);
    c.dyld_main_sdk_ptr = dyldapi_main_sdk_ptr();
    // Per-thread caches (X86SIM_A64_SHARED=0): a full cache is cleared, which also drops its block metadata (in
    // glibc malloc, ~3x the code). 16 MB bounds a thread at ~60 MB.
    const int cc_mb = std::clamp(getenv("X86SIM_A64_CODECACHE_MB") ? atoi(getenv("X86SIM_A64_CODECACHE_MB")) : 16, 1, 2000);
    c.code_cache_size = (size_t)cc_mb << 20;
    static const bool rss_debug = getenv("X86SIM_A64_RSS") != nullptr;
    auto rss = [] { long v = 0; if (FILE *f = fopen("/proc/self/statm", "r")) { long a, b, c2; if (fscanf(f, "%ld %ld %ld", &a, &b, &c2) == 3) v = (b - c2) * 4; fclose(f); } return v; };
    long before = rss_debug ? rss() : 0;
    jit = make_jit(c);
    st = jit->GetStatePointers();
    if (rss_debug) { struct mallinfo2 mi = mallinfo2(); logf("new Jit: anon RSS +%ld kB; glibc mmapped %zu MB in %zu blocks, arena %zu MB", rss() - before, mi.hblkhd >> 20, mi.hblks, mi.arena >> 20); }
    g_live_threads++;
    stack_size = 8u << 20;
    // GitHub issue #2: a PROT_NONE guard below the stack. Without one, a guest recursion that ran off the bottom kept
    // writing into whatever mapping lay below (another thread's guest stack, JIT metadata, malloc arenas): backboardd
    // died of the corruption later and elsewhere (Xbyak "offset is too big" in EmitX64::Patch, a jump to a data page,
    // guest pc 0x2). Now the first store below the stack faults and is reported as a guest stack overflow (host.cpp).
    void *stk = mmap(nullptr, kGuestStackGuard + stack_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (stk == MAP_FAILED || mprotect((char *)stk + kGuestStackGuard, stack_size, PROT_READ | PROT_WRITE) != 0) die("cannot allocate a guest stack");
    stack_base = (u64)stk + kGuestStackGuard;
    stack_reported = stack_size;
    susp_thread_init(*this);
}
// A thread created with an explicit stack size (pthread_attr_setstacksize, NSThread.stackSize): guest code gets at
// least that much stack, as on Apple (the 8 MB default stays the minimum: x86Sim's own nested calls also use it).
// Only before the thread runs guest code (depth 0); the old stack is replaced, not copied.
void GuestThread::ensure_stack(u64 requested) {
    if (!requested) return;
    stack_reported = requested;
    const u64 want = (requested + 0xffff) & ~0xffffull;
    if (want <= stack_size || depth != 0) return;
    void *stk = mmap(nullptr, kGuestStackGuard + want, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (stk == MAP_FAILED || mprotect((char *)stk + kGuestStackGuard, want, PROT_READ | PROT_WRITE) != 0) {
        logf("ensure_stack: cannot map a %llu MB guest stack, keeping %llu MB", (unsigned long long)(want >> 20), (unsigned long long)(stack_size >> 20));
        if (stk != MAP_FAILED) munmap(stk, kGuestStackGuard + want);
        return;
    }
    munmap((void *)(stack_base - kGuestStackGuard), kGuestStackGuard + stack_size);
    stack_base = (u64)stk + kGuestStackGuard;
    stack_size = want;
}
// After a longjmp out of call() (pthread_exit) the Jit still counts as executing: its state is abandoned (leaked,
// destroying it could assert) and the thread gets a fresh one for whatever guest code still runs on it (TSD
// destructors at thread exit).
void GuestThread::reset_after_unwind() {
    depth = 0; done = nullptr; in_thunk = -1; native = false;
    (void)jit.release();
    jit = make_jit(cfg);
    st = jit->GetStatePointers();
}
GuestThread::~GuestThread() { gbt_forget(this); susp_thread_fini(*this); gsample_forget(this); g_live_threads--; munmap((void *)(stack_base - kGuestStackGuard), kGuestStackGuard + stack_size); free(tsd); }

NRet GuestThread::call(u64 pc, const u64 *ints, int nints, const u64 *fps, int nfps) {
    struct Saved {
        std::array<u64, 31> r; u64 sp, pc; std::array<Dynarmic::A64::Vector, 32> v; u32 pstate, fpcr, fpsr;
    } saved;
    const bool nested = depth > 0;
    if (nested) {
        saved.r = jit->GetRegisters(); saved.sp = jit->GetSP(); saved.pc = jit->GetPC(); saved.v = jit->GetVectors();
        saved.pstate = jit->GetPstate(); saved.fpcr = jit->GetFpcr(); saved.fpsr = jit->GetFpsr();
    }
    for (int i = 0; i < nints && i < 8; i++) jit->SetRegister(i, ints[i]);
    for (int i = 0; i < nfps; i++) jit->SetVector(i, {fps[i], 0});
    jit->SetRegister(30, g_exit_stub);
    jit->SetSP(nested ? ((saved.sp - 128) & ~15ull) : ((stack_base + stack_size - 64) & ~15ull));
    for (int i = 8; i < nints; i++) wr<u64>(jit->GetSP() + 8 * (i - 8), ints[i]);  // 9th+ arguments: stack slots
    jit->SetPC(pc);
    bool finished = false;
    bool *outer_done = done;
    done = &finished;
    depth++;
    const bool outer_native = native;
    native = false;
    // X86SIM_A64_EXEC_LOCK=1: one process-wide mutex around every Run (bisect: cache/linking race vs
    // per-thread state leak). Shared-mode only; huge slowdown, for experiments.
    static std::mutex *exec_lock = []() -> std::mutex * {
        if (!(getenv("X86SIM_A64_EXEC_LOCK") && atoi(getenv("X86SIM_A64_EXEC_LOCK")) == 1)) return nullptr;
        return new std::mutex;
    }();
    if (g_step && depth == 1) while (!finished) jit->Step();
    else while (!finished) {
        // x86sim debug: parks here while the debugger has the process stopped; steps (gdbstub.cpp)
        if (__builtin_expect(g_dbg_on.load(std::memory_order_relaxed) != 0, 0)) {
            dbg_point(*this, 0);
            if (finished) break;
        }
        if (exec_lock) {
            std::lock_guard<std::mutex> g(*exec_lock);
            jit->Run();
        } else {
            jit->Run();
        }
        if (sig_pending.load(std::memory_order_relaxed)) deliver_signals(*this);
        susp_safe_point();
    }
    native = outer_native;
    depth--;
    done = outer_done;
    NRet r{jit->GetRegister(0), jit->GetRegister(1), jit->GetVector(0)[0], jit->GetVector(1)[0]};
    if (nested) {
        jit->SetRegisters(saved.r); jit->SetSP(saved.sp); jit->SetPC(saved.pc); jit->SetVectors(saved.v);
        jit->SetPstate(saved.pstate); jit->SetFpcr(saved.fpcr); jit->SetFpsr(saved.fpsr);
    }
    return r;
}

bool GuestThread::MemoryWriteExclusive128(u64 a, Dynarmic::A64::Vector v, Dynarmic::A64::Vector e) {
    unsigned __int128 ev = ((unsigned __int128)e[1] << 64) | e[0], nv = ((unsigned __int128)v[1] << 64) | v[0];
    return __atomic_compare_exchange_n((unsigned __int128 *)(a & kTbi), &ev, nv, false, 5, 5);
}

bool g_count_thunks = getenv("X86SIM_A64_STATS") != nullptr;
u64 g_thunk_counts[0x10000];

// X86SIM_A64_PROFILE=1: every 10 s a line in the process log: wall and process CPU time since start, time spent
// translating (shared cache), blocks, guest instructions and x86 bytes emitted, dispatcher lookups, live threads.
static const bool g_profile = getenv("X86SIM_A64_PROFILE") != nullptr;
static void profile_tick() {
    static const u64 start = [] { timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return (u64)t.tv_sec * 1000000000ull + t.tv_nsec; }();
    static std::atomic<u64> last{0};
    timespec t; clock_gettime(CLOCK_MONOTONIC, &t);
    const u64 now = (u64)t.tv_sec * 1000000000ull + t.tv_nsec;
    u64 prev = last.load();
    if (now - prev < 10000000000ull || !last.compare_exchange_strong(prev, now)) return;
    timespec c; clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &c);
    Dynarmic::A64::Jit::SharedStats st{};
    if (shared_translations() && g_shared_code) st = Dynarmic::A64::Jit::GetSharedStats(*g_shared_code);
    logf("profile: wall %.1fs cpu %.1fs translate %.1fs blocks %llu insns %llu code %.1f MB lookups %llu threads %d"
         " | getblock %llu thunk %llu l0 %llu probe %llu lf %llu | fastmem faults %llu checked %llu | interp blocks %llu insns %llu unsupported %llu",
         (now - start) / 1e9, c.tv_sec + c.tv_nsec / 1e9, st.translate_ns / 1e9, (unsigned long long)st.blocks,
         (unsigned long long)st.guest_instructions, st.code_bytes / 1048576.0, (unsigned long long)st.lookups, g_live_threads.load(),
         (unsigned long long)st.getblock, (unsigned long long)st.thunk, (unsigned long long)st.l0_hits,
         (unsigned long long)st.probe_hits, (unsigned long long)st.lf_hits, (unsigned long long)st.fastmem_faults,
         (unsigned long long)st.checked_retranslations, (unsigned long long)st.interp_blocks, (unsigned long long)st.interp_insns,
         (unsigned long long)st.interp_unsupported);
    if (const std::string bc = Dynarmic::A64::Jit::BlockCountHistogram(); !bc.empty()) logf("profile: %s", bc.c_str());
    std::string top;
    for (const auto &[n, pc] : Dynarmic::A64::Jit::TopThunkTargets(12)) {
        const std::string w = where(pc);
        char b[160];
        if (!w.empty() && w != "cache")
            snprintf(b, sizeof b, " %#llx(%s):%llu", (unsigned long long)pc, w.c_str(), (unsigned long long)n);
        else
            snprintf(b, sizeof b, " %#llx:%llu", (unsigned long long)pc, (unsigned long long)n);
        top += b;
    }
    if (!top.empty()) logf("profile: dispatcher lookups by pc:%s", top.c_str());
    top.clear();
    for (const auto &[n, ra] : Dynarmic::A64::Jit::TopThunkTargets(8, true)) {
        char b[48];
        snprintf(b, sizeof b, " %#llx:%llu", (unsigned long long)ra, (unsigned long long)n);
        top += b;
    }
    if (!top.empty()) logf("profile: dispatcher lookups by emitted call site:%s", top.c_str());
}

// x86sim debug (gdbstub.cpp): drops the translations of [addr, addr + len) for every thread, from any thread.
void for_each_guest_thread(void (*fn)(GuestThread *, void *), void *arg);
void dbg_invalidate(u64 addr, u64 len) {
    if (!len) return;
    if (shared_translations() && g_shared_code) {
        // any Jit over the shared code: the shared path only takes the shared mutex and the emitter
        struct A { u64 a, n; bool done; } x{addr, len, false};
        RuntimeLockGuard rlg;
        std::lock_guard<std::mutex> l(dbg_threads_mutex());
        for_each_guest_thread([](GuestThread *t, void *p) {
            auto *x = (A *)p;
            if (!x->done && t->jit) { t->jit->InvalidateCacheRange(x->a, x->n); x->done = true; }
        }, &x);
        return;
    }
    u64 r[2] = {addr, len};
    RuntimeLockGuard rlg;
    std::lock_guard<std::mutex> l(dbg_threads_mutex());
    for_each_guest_thread([](GuestThread *t, void *p) {
        auto *x = (u64 *)p;
        if (t->jit) t->jit->InvalidateCacheRange(x[0], x[1]);
    }, r);
}

// RAM 4 (host.cpp file trim): fn(arg) under the shared emitter lock; false when there is no shared cache (yet).
bool with_shared_code_lock(void (*fn)(void *), void *arg) {
    if (!shared_translations() || !g_shared_code) return false;
    RuntimeLockGuard rlg;
    Dynarmic::A64::Jit::WithSharedLock(*g_shared_code, fn, arg);
    return true;
}

// Called from host.cpp memlog_once (the periodic MEMLOG thread; with_save: the SIGUSR1 thread). Any thread.
void memlog_shared_stats(bool with_save) {
    // g_shared_code is set when the first GuestThread's Jit is made, so a thread with a GuestThread always has it
    if (!shared_translations() || !g_shared_code) return;
    auto st = Dynarmic::A64::Jit::GetSharedStats(*g_shared_code);
    logf("memlog: shared blocks %llu insns %llu code %.1f MB translate %.1fs lookups %llu threads %d overflow %.1f/%llu MB",
         (unsigned long long)st.blocks, (unsigned long long)st.guest_instructions, st.code_bytes / 1048576.0,
         st.translate_ns / 1e9, (unsigned long long)st.lookups, g_live_threads.load(),
         Dynarmic::A64::Jit::OverflowUsed(*g_shared_code) / 1048576.0, (unsigned long long)(Dynarmic::A64::Jit::OverflowSize(*g_shared_code) >> 20));
    logf("memlog: maps (MB) %s", Dynarmic::A64::Jit::GetMemoryReport(*g_shared_code).c_str());
    if (!with_save) return;  // RAM 3: the periodic MEMLOG thread: the maps line only
    native_objc_stats();
    swift_arc_stats();
    dyldapi_stats();
    jitcache_save_if_shared();
}

void GuestThread::CallSVC(uint32_t swi) {
    const u64 pc0 = *st.pc;  // svc+4 (Perf 1e: direct)
    // Perf 17: every special svc is >= kMaxThunks (0xff00); a thunk call skips their ~15 compares
    if (__builtin_expect(swi < 0xff00u, 1)) goto thunk_call;
    if (swi == kExitSvc) { *done = true; jit->HaltExecution(); return; }
    if (swi == kDbgSvc) { dbg_svc(*this, pc0 - 4); return; }
    if (swi == kSwiftConfSvc) { swiftconf_step(*this); return; }
    if (swi == kSwiftConfVerifySvc) { swiftconf_verify(*this); return; }
    if (swi == kDyldScanSvcA || swi == kDyldScanSvcB) { dyld_scan_step(*this, swi == kDyldScanSvcB); return; }
    if (swi == kDyldFindSvc) { dyld_find_step(*this); return; }
    if (swi == kSwiftTypeSvc) { swifttype_step(*this); return; }
    if (swi >= kSwiftBridgeReleaseSvc && swi <= kSwiftRetainSvc) { swift_arc_step(*this, swi); return; }
    if (swi == kAstcSvc) { astc_step(*this); return; }
    if (swi == kLzfseSvcA || swi == kLzfseSvcB) { lzfse_step(*this, swi == kLzfseSvcB); return; }
    if (swi >= kLzfseSvcDestroy && swi <= kLzfseSvcInit) { lzfse_stream_step(*this, swi); return; }
    if ((swi >= kDyldApiGetSegSvc && swi <= kDyldApiHdrAtSvc) || swi == kDyldApiProgSdkAtLeastSvc || swi == kDyldApiGetProgSdkVerSvc) { dyldapi_step(*this, swi); return; }
    if (swi == kObjcExcThrowSvc) { objc_exc_step(*this, false); return; }
    if (swi == kObjcExcRethrowSvc) { objc_exc_step(*this, true); return; }
    if (swi == kCxaThrowSvc) { cxa_throw_step(*this); return; }
    if (swi == kBlWatchSvc) {  // X86SIM_A64_BLWATCH: the original b / bl at svc's address, logged and made
        const u64 site = pc0 - 4;
        const u32 insn = rd<u32>(site);
        const bool link = (insn & 0xfc000000u) == 0x94000000u, br = (insn & 0xfc000000u) == 0x14000000u;
        if (!link && !br) die("blwatch: %#lx is not a b/bl (%08x)", (unsigned long)site, insn);
        int64_t off = (int64_t)(insn & 0x3ffffff) << 38 >> 36;
        const u64 target = site + off;
        logf("blwatch %#lx %s %#lx x0 %#lx x1 %#lx x2 %#lx lr %#lx tid %ld", (unsigned long)site, link ? "bl" : "b",
             (unsigned long)target, (unsigned long)x(0), (unsigned long)x(1), (unsigned long)x(2), (unsigned long)x(30),
             (long)syscall(SYS_gettid));
        if (link) set_x(30, site + 4);
        jit->SetPC(target);
        return;
    }
    if (swi == kAgChkSvc) {  // ldr w8, [x28, #4] + the check above
        const u64 node = x(28), base = rd<u64>(kAgTableVar);
        const u32 attr = rd<u32>(x(27) - 8), f_old = rd<u32>(node + 4), f_cur = base ? rd<u32>(base + attr + 4) : 0;
        set_x(8, f_old);
        static std::atomic<u64> n{0}, moved{0}, clear{0};
        const bool mv = base + attr != node, cl = !(f_old & 0x10);
        if (mv) moved++;
        if (cl) clear++;
        // the abort path: bit 4 clear and the value type's size (value witness table +0x40 of [type +8]) non-zero
        const u64 meta = cl ? rd<u64>(x(21) + 8) : 0, vsize = meta ? rd<u64>(rd<u64>(meta - 8) + 0x40) : 0;
        if (cl && vsize) {
            const u64 base_at = node - attr;
            logf("agchk: ABORT PATH attr %#x size %lu: flags via x28 %#x (base then %#lx), via base now %#x (base now %#lx), words then %08x %08x %08x now %08x %08x %08x",
                 attr, (unsigned long)vsize, f_old, (unsigned long)base_at, f_cur, (unsigned long)base, rd<u32>(node), rd<u32>(node + 4), rd<u32>(node + 8),
                 base ? rd<u32>(base + attr) : 0, f_cur, base ? rd<u32>(base + attr + 8) : 0);
        }
        if (mv && n++ < 100)
            logf("agchk: attr %#x node(x28) %#lx flags %#x | base now %#lx node now %#lx flags %#x | %s%s (moved %lu, bit4-clear %lu)", attr,
                 (unsigned long)node, f_old, (unsigned long)base, (unsigned long)(base + attr), f_cur, mv ? "TABLE MOVED " : "",
                 cl ? "BIT4 CLEAR" : "", (unsigned long)moved.load(), (unsigned long)clear.load());
        return;
    }
    if (swi == kAgOutSetSvc || swi == kAgOutGetSvc) {
        static const u64 want = strtoull(getenv("X86SIM_A64_AGOUT"), nullptr, 16);
        auto rdv = [](u64 a, void *buf, size_t n) { return safe_read(a, buf, n); };
        u64 key = 0, top = ~0ull, st = 0, w[14] = {};
        rdv(kAgKeyVar, &key, 8);
        if (key < kGuestTsdSlots) st = tsd[key] & ~1ull;
        if (st && rdv(st, w, sizeof w) && w[13] && w[13] < 4096) {
            u64 buf = w[12] ? w[12] : st + 32, fr = 0;
            if (rdv(buf + 8 * (w[13] - 1), &fr, 8)) top = fr;
        }
        u64 ring_i;
        {  // ring of the last 64K events for agout_dump (the failing attribute is not known in advance)
            ring_i = g_agout_n++;
            AgOutEv ev;
            ev.frame = top; ev.value = swi == kAgOutSetSvc ? x(0) : 0; ev.type = x(swi == kAgOutSetSvc ? 1 : 0); ev.lr = x(30);
            ev.tid = (u32)gettid(); ev.set = swi == kAgOutSetSvc;
            g_agout_ring[ring_i & (kAgOutRing - 1)] = ev;
        }
        static std::atomic<int> n{0};
        if (want != 1 && ((u32)top == (u32)want || (!want && n < 2000)) && n++ < 20000) {
            if (swi == kAgOutSetSvc) logf("agout: set attr %#x flags %#x value %#lx type %#lx lr %#lx", (unsigned)top, (unsigned)(top >> 32),
                                          (unsigned long)x(0), (unsigned long)x(1), (unsigned long)x(30));
            else logf("agout: get attr %#x flags %#x type %#lx lr %#lx", (unsigned)top, (unsigned)(top >> 32), (unsigned long)x(0), (unsigned long)x(30));
        }
        // Speed 32: for the wanted attribute, also look at its node right after AGGraphSetOutputValue returns (return
        // thunk: the original LR is kept per thread). Node = [AG table base 0x22e74c908] + attribute id (as the set path
        // computes it); +4 is the flags word the set tests (0xc0), +8 the value's table offset.
        if (swi == kAgOutSetSvc && top != ~0ull && (want == 1 || (u32)top == (u32)want)) agout_arm_return(*this, (u32)top, ring_i);
        if (swi == kAgOutSetSvc) jit->SetSP(sp() - 128);  // sub sp, sp, #128
        else {                                              // stp x20, x19, [sp, #-32]!
            const u64 nsp = sp() - 32;
            *(u64 *)nsp = x(20); *(u64 *)(nsp + 8) = x(19);
            jit->SetSP(nsp);
        }
        return;
    }
    if (swi == kAgDlCancelSvc) {  // stp x29, x30, [sp, #-16]!
        const u64 nsp = sp() - 16;
        *(u64 *)nsp = x(29); *(u64 *)(nsp + 8) = x(30);
        jit->SetSP(nsp);
        static std::atomic<int> n{0};
        if (n++ < 200) {
            u64 fp = x(29), lrs[6] = {};
            for (int k = 0; k < 6 && fp > 0x1000 && fp < 0x800000000000ull; k++) { lrs[k] = *(u64 *)(fp + 8); fp = *(u64 *)fp; }
            logf("agdl: %s from lr %#lx; callers %#lx %#lx %#lx %#lx %#lx %#lx", pc0 - 4 == 0x1c950c654 ? "UpdateStack::cancel" : "AGGraphCancelUpdate",
                 (unsigned long)x(30), (unsigned long)lrs[0], (unsigned long)lrs[1], (unsigned long)lrs[2], (unsigned long)lrs[3],
                 (unsigned long)lrs[4], (unsigned long)lrs[5]);
        }
        return;
    }
    if (swi == kAgDlSetSvc || swi == kAgDlPassedSvc) {
        const u64 now = GetCNTPCT();  // mach ticks (24 MHz with the Apple timebase)
        const double tick_ms = timebase_apple() ? 1.0 / 24000.0 : 1e-6;
        if (swi == kAgDlSetSvc) {
            const u64 d = x(1), old = rd<u64>(x(0) + 56);
            set_x(8, old);  // ldr x8, [x0, #56]
            static std::atomic<int> n{0};
            if (d != old && n++ < 400) {
                if (d == ~0ull) logf("agdl: set_deadline none (ctx %#lx)", (unsigned long)x(0));
                else logf("agdl: set_deadline in %.2f ms (ctx %#lx lr %#lx)", ((double)d - (double)now) * tick_ms,
                          (unsigned long)x(0), (unsigned long)x(30));
            }
        } else {
            const u64 d = rd<u64>(x(19) + 392);
            set_x(0, 1);  // mov w0, #1
            static std::atomic<int> n{0};
            if (n++ < 400) logf("agdl: deadline passed by %.2f ms (graph %#lx)", ((double)now - (double)d) * tick_ms, (unsigned long)x(19));
        }
        return;
    }
    if (swi == kLinuxSvc) {  // our in-simulator code's escape to a Linux syscall (x8 = x86_64 number, x0-x5 args)
        susp_safe_point();
        const bool outer_native = native;
        native = true;
        susp_at_safe.store(1, std::memory_order_release);
        errno = 0;
        const long r = syscall((long)x(8), x(0), x(1), x(2), x(3), x(4), x(5));
        const int err = errno;
        susp_at_safe.store(0, std::memory_order_release);
        native = outer_native;
        // Return raw Linux -errno on error so guest shims (fseventsd, openurl) see -4 (-EINTR)
        // instead of glibc's collapsed -1.
        set_x(0, (r == -1 && err != 0) ? (u64)(long)(-err) : (u64)r);
        susp_safe_point();
    } else {
    thunk_call:
        svc_count++;
        if (g_profile && (svc_count & 1023) == 0) profile_tick();
        if (swi >= thunk_count()) die("svc #%u at %#lx: no such thunk", swi, (unsigned long)jit->GetPC() - 4);
        if (g_count_thunks) __atomic_fetch_add(&g_thunk_counts[swi], 1, __ATOMIC_RELAXED);
        if (g_trace) {
            const std::string &nm = g_thunks[swi].name;
            bool path = nm.find("open") != std::string::npos || nm.find("stat") != std::string::npos ||
                        nm.find("access") != std::string::npos || nm.find("getattr") != std::string::npos ||
                        nm.find("readlink") != std::string::npos || nm.find("realpath") != std::string::npos ||
                        nm.find("unlink") != std::string::npos || nm.find("rename") != std::string::npos ||
                        nm.find("mkdir") != std::string::npos || nm.find("rmdir") != std::string::npos ||
                        nm == "_truncate" || nm.find("chmod") != std::string::npos;
            // a user-space pointer, not a small int or AT_FDCWD (-2: 0xfffffffe) taken for a string
            auto uptr = [](u64 v) { return v > 0x10000 && v < 0x800000000000ull && v != 0xfffffffeull; };
            // the *at forms (openat, faccessat, ...; not the stat family) take the path second
            const bool at_form = path && nm.find("at") != std::string::npos && nm.find("stat") == std::string::npos;
            // the string through process_vm_readv: a pointer-looking value that isn't a mapped string (a call whose
            // name matched but takes no path) faults there with EFAULT, not here (it killed the traced process)
            auto str = [](u64 p, char (&b)[201]) {
                size_t len = 200;
                if (!safe_read(p, b, len)) {
                    len = 0x1000 - (p & 0xfff) < 200 ? 0x1000 - (p & 0xfff) : 200;
                    if (!safe_read(p, b, len)) { b[0] = 0; return false; }
                }
                b[len] = 0;
                return len > 0;
            };
            char sb[201];
            if (at_form && uptr(x(1)) && str(x(1), sb))
                logf("-> %s(%#lx, \"%s\", %#lx)", nm.c_str(), (unsigned long)x(0), sb, (unsigned long)x(2));
            else if (at_form)
                logf("-> %s(%#lx, %#lx, %#lx)", nm.c_str(), (unsigned long)x(0), (unsigned long)x(1), (unsigned long)x(2));
            else if (path && uptr(x(0)) && str(x(0), sb)) logf("-> %s(\"%s\", %#lx, %#lx)", nm.c_str(), sb, (unsigned long)x(1), (unsigned long)x(2));
            else logf("-> %s(%#lx, %#lx, %#lx)", nm.c_str(), (unsigned long)x(0), (unsigned long)x(1), (unsigned long)x(2));
        }
        // X86SIM_A64_SVC_TIME=1: accumulate rdtsc around the handler body (excludes dispatcher).
        static const bool svc_time = getenv("X86SIM_A64_SVC_TIME") != nullptr;
        static std::atomic<u64> svc_cycles{0}, svc_timed{0};
        u64 t0 = 0;
        if (svc_time) t0 = __builtin_ia32_rdtsc();
        // Speed 30 debug: X86SIM_A64_THUNK_HIST=sub1,sub2: calls of thunks whose name contains one of the substrings,
        // by (name, lr, caller's lr, x0 low bits for timer arms), the top 20 every 4096 calls
        static const char *th = getenv("X86SIM_A64_THUNK_HIST");
        if (th) {
            static const std::vector<std::string> th_subs = [] {
                std::vector<std::string> out;
                for (std::string l = std::string(th) + ","; !l.empty();) {
                    const size_t p = l.find(',');
                    std::string sub = l.substr(0, p);
                    l = l.substr(p + 1);
                    if (!sub.empty()) out.push_back(std::move(sub));
                }
                return out;
            }();
            const std::string &nm = g_thunks[swi].name;
            bool hit = false;
            for (const auto &sub : th_subs) {
                if (nm.find(sub) != std::string::npos) { hit = true; break; }
            }
            if (hit) {
                static std::mutex hm;
                static std::unordered_map<std::string, u64> hist;
                static u64 total = 0;
                const u64 fp = x(29);
                const u64 lr2 = fp > 0x10000 && fp < 0x800000000000ull ? rd<u64>(fp + 8) : 0;
                char key[160];
                snprintf(key, sizeof key, "%s lr=%#lx lr2=%#lx", nm.c_str(), (unsigned long)x(30), (unsigned long)lr2);
                std::lock_guard<std::mutex> g(hm);
                hist[key]++;
                if ((++total & 4095) == 0) {
                    std::vector<std::pair<u64, std::string>> v;
                    for (auto &e : hist) v.push_back({e.second, e.first});
                    std::sort(v.rbegin(), v.rend());
                    timespec tn; clock_gettime(CLOCK_MONOTONIC, &tn);
                    logf("thunkhist t=%lld total=%llu", (long long)tn.tv_sec, (unsigned long long)total);
                    for (size_t k = 0; k < v.size() && k < 20; k++) logf("thunkhist %llu %s", (unsigned long long)v[k].first, v[k].second.c_str());
                    hist.clear();
                }
            }
        }
        susp_safe_point();  // registers are in the Jit at an svc
        if (__builtin_expect(tbi_adaptive_enabled(), 0)) tbi_adaptive_drain(*this);
        if (__builtin_expect(g_dbg_on.load(std::memory_order_relaxed) != 0, 0)) dbg_point(*this, 1);
        if (gbt_on()) gbt_svc_hook();
        int32_t outer_thunk = in_thunk; in_thunk = (int32_t)swi;
        native = true;
        const TsdMode tm = g_thunks[swi].tsd_mode;
        if (tm == TsdMode::Full) tsd_to_native();
        else if (tm == TsdMode::ErrnoOnly) tsd_errno_to_native();
        // Speed 29: X86SIM_A64_MSG_STATS=1: mach_msg* thunk calls and wall time inside them (blocking receives
        // included), logged cumulatively every 512 calls with a CLOCK_MONOTONIC stamp (diff lines around a tap)
        static const bool msg_stats = getenv("X86SIM_A64_MSG_STATS") != nullptr;
        const bool is_msg = msg_stats && g_thunks[swi].name.find("mach_msg") != std::string::npos;
        timespec m0{};
        u64 mh = 0, mopt = 0, mlr = 0; u32 msid = ~0u;
        if (is_msg) {
            clock_gettime(CLOCK_MONOTONIC, &m0);
            const std::string &nm = g_thunks[swi].name;
            if ((nm == "_mach_msg" || nm == "_mach_msg_overwrite") && x(0) > 0x10000) { mh = x(0); mopt = x(1); }
            mlr = x(30);
            if (mh && (mopt & 1)) msid = rd<u32>(mh + 20);
        }
        g_thunks[swi].fn(*this, swi);
        if (is_msg) {
            static std::atomic<u64> n_msg{0}, ns_msg{0};
            timespec m1;
            clock_gettime(CLOCK_MONOTONIC, &m1);
            const u64 dt = (u64)((m1.tv_sec - m0.tv_sec) * 1000000000ll + (m1.tv_nsec - m0.tv_nsec));
            const u64 n = n_msg.fetch_add(1) + 1, ns = ns_msg.fetch_add(dt) + dt;
            // Speed 30: histogram of (sent msgh_id, received msgh_id, guest caller), top entries every 8192 calls
            {
                u32 rid = ~0u;
                if (mh && (mopt & 2) && (u32)x(0) == 0) rid = rd<u32>(mh + 20);
                static std::mutex hm;
                static std::unordered_map<std::string, u64> hist;
                char key[96];
                snprintf(key, sizeof key, "send=%d recv=%d lr=%#lx thr=%s", (int)msid, (int)rid, (unsigned long)mlr,
                         (mopt & 2) && (u32)x(0) == 0x10004003 ? "timeout" : "");
                std::lock_guard<std::mutex> g(hm);
                hist[key]++;
                if ((n & 8191) == 0) {
                    std::vector<std::pair<u64, std::string>> v;
                    for (auto &e : hist) v.push_back({e.second, e.first});
                    std::sort(v.rbegin(), v.rend());
                    for (size_t k = 0; k < v.size() && k < 15; k++) logf("msghist %llu %s", (unsigned long long)v[k].first, v[k].second.c_str());
                    hist.clear();
                }
            }
            if ((n & 511) == 0)
                logf("msgstats t=%lld.%03lld n=%llu inside_ms=%llu", (long long)m1.tv_sec, (long long)m1.tv_nsec / 1000000,
                     (unsigned long long)n, (unsigned long long)(ns / 1000000));
        }
        native = false;
        if (tm == TsdMode::Full) tsd_from_native();
        else if (tm == TsdMode::ErrnoOnly) tsd_errno_from_native();
        in_thunk = outer_thunk;
        susp_safe_point();
        if (__builtin_expect(g_dbg_on.load(std::memory_order_relaxed) != 0, 0)) dbg_point(*this, 2);
        if (svc_time) {
            u64 dt = __builtin_ia32_rdtsc() - t0;
            u64 n = svc_timed.fetch_add(1, std::memory_order_relaxed) + 1;
            u64 sum = svc_cycles.fetch_add(dt, std::memory_order_relaxed) + dt;
            if ((n & 0xfffff) == 0)
                logf("svc timing: %llu calls, avg %.1f cycles (handler+tsd only)",
                     (unsigned long long)n, (double)sum / (double)n);
        }
        if (g_trace) logf("<- %s = %#lx", g_thunks[swi].name.c_str(), (unsigned long)x(0));
    }

    // X86SIM_A64_SKIP_RET=1: when the handler did not redirect and the thunk is "svc; ret", return to X30 here
    // and skip the ret block. Outermost CallSVC only (a nested one runs inside call(), which restores the PC).
    // Reads X30 after the handler. Off by default.
    static const bool skip_ret = getenv("X86SIM_A64_SKIP_RET") && atoi(getenv("X86SIM_A64_SKIP_RET")) == 1;
    if (skip_ret && in_thunk < 0 && jit->GetPC() == pc0 && rd<u32>(pc0) == 0xD65F03C0u) jit->SetPC(x(30));
}

std::optional<uint32_t> GuestThread::MemoryReadCode(u64 a) {
    if (__builtin_expect(g_dbg_nbp.load(std::memory_order_relaxed) != 0, 0))
        if (auto w = dbg_read_code(a)) return w;
    if (__builtin_expect((a & GuestThread::kTbi) == dbg_notifier(), 0) && a) return 0xD65F03C0u;  // see Forward
    tbi_note_masked_code_fetch(a);
    return guest_code_word(a);
}

bool fp16_interpret(GuestThread &t, u32 insn);
void GuestThread::InterpreterFallback(u64 pc, size_t n) {
    // FEAT_FP16 SIMD (fp16.cpp): execute and continue after it
    u64 at = pc;
    for (size_t k = 0; k < n && fp16_interpret(*this, rd<uint32_t>(at)); k++) at += 4;
    if (at != pc) { jit->SetPC(at); return; }
    // udf (permanently undefined, 0x0000xxxx), or an encoding dynarmic does not implement: SIGILL for the guest's
    // handler as on XNU (ILL_ILLTRP); without one, udf dies by SIGILL after the report, anything else aborts (x86Sim gap)
    const uint32_t insn = guest_code_word(pc).value_or(0);
    if (g_dbg_on.load()) dbg_exception(*this, pc, 4, 2 /* EXC_BAD_INSTRUCTION */, 1, insn);
    if (guest_sync_signal(*this, 4, 2, pc, pc, pc, 1u << 25)) return;
    logf("unimplemented instruction %08x at %#lx lr %#lx sp %#lx x0 %#lx x16 %#lx x17 %#lx", rd<uint32_t>(pc), (unsigned long)pc,
         (unsigned long)x(30), (unsigned long)sp(), (unsigned long)x(0), (unsigned long)x(16), (unsigned long)x(17));
    if (FILE *m = fopen("/proc/self/maps", "r")) {
        char line[512];
        while (fgets(line, sizeof line, m)) {
            unsigned long lo, hi;
            if (sscanf(line, "%lx-%lx", &lo, &hi) == 2 && pc >= lo && pc < hi) logf("  in %s", line);
        }
        fclose(m);
    }
    if ((insn >> 16) == 0) { guest_backtrace(*this); die_with_signal(SIGILL, true); }
    abort();
}

// "file+offset" of a guest address outside the shared cache (from /proc/self/maps), for crash reports.
static std::mutex g_stub_syms_mu;
static std::map<std::string, std::vector<std::pair<u64, std::string>>> g_stub_syms;  // file name -> sorted (offset, export)
void register_stub_symbols(const std::string &file, std::vector<std::pair<u64, std::string>> fn) {
    std::sort(fn.begin(), fn.end());
    std::lock_guard<std::mutex> l(g_stub_syms_mu);
    g_stub_syms[file] = std::move(fn);
}
static std::string stub_symbol(const char *path, u64 off) {  // "/memfd:libsystem_kernel.dylib (deleted)"
    if (strncmp(path, "/memfd:", 7) != 0) return "";
    std::string file(path + 7);
    if (auto sp = file.find(" (deleted)"); sp != std::string::npos) file.resize(sp);
    std::lock_guard<std::mutex> l(g_stub_syms_mu);
    auto it = g_stub_syms.find(file);
    if (it == g_stub_syms.end()) return "";
    auto &v = it->second;
    auto u = std::upper_bound(v.begin(), v.end(), std::make_pair(off, std::string("\xff")));
    if (u == v.begin()) return "";
    --u;
    char b[300]; snprintf(b, sizeof b, " (%s+%#lx)", u->second.c_str(), (unsigned long)(off - u->first));
    return b;
}
std::string where(u64 a) {
    if (a >= 0x180000000ull && a < kStubBase) return "cache";
    std::string r;
    if (FILE *m = fopen("/proc/self/maps", "r")) {
        char line[768];
        while (fgets(line, sizeof line, m)) {
            unsigned long lo, hi, off; char path[600] = "";
            if (sscanf(line, "%lx-%lx %*s %lx %*s %*s %599[^\n]", &lo, &hi, &off, path) >= 3 && a >= lo && a < hi) {
                char b[700]; snprintf(b, sizeof b, "%s+%#lx", path[0] ? path : "anon", a - lo + off); r = b;
                r += stub_symbol(path, a - lo + off);
                break;
            }
        }
        fclose(m);
    }
    return r;
}

void guest_backtrace(GuestThread &t) {
    std::vector<std::pair<u64, std::string>> imgs;
    a64_image_list(imgs);
    std::sort(imgs.begin(), imgs.end(), [](const auto &a, const auto &b) { return a.first < b.first; });
    auto fmt_where = [&](u64 addr) -> std::string {
        std::string w = where(addr);
        if (w == "cache" && !imgs.empty()) {
            const u64 ca = addr & GuestThread::kTbi;
            auto it = std::upper_bound(imgs.begin(), imgs.end(), ca,
                                       [](u64 v, const auto &p) { return v < (p.first & GuestThread::kTbi); });
            if (it != imgs.begin()) {
                --it;
                const u64 base = it->first & GuestThread::kTbi;
                if (ca >= base && ca - base < (64ull << 20)) {
                    const char *name = strrchr(it->second.c_str(), '/');
                    name = name ? name + 1 : it->second.c_str();
                    char b[256];
                    snprintf(b, sizeof b, "cache (%s+%#lx)", name, (unsigned long)(ca - base));
                    return b;
                }
            }
        }
        return w;
    };
    u64 fp = t.x(29);
    logf("  lr %#lx %s", (unsigned long)t.x(30), fmt_where(t.x(30)).c_str());
    // x86Sim: deep enough to reach main (x86sim test names a crash's frame as Xcode does: the main executable's)
    for (int k = 0; k < 128 && fp > 0x10000 && !(fp & 7); k++) {
        u64 frame[2]{};
        if (!safe_read(fp & GuestThread::kTbi, frame, sizeof frame)) break;
        const u64 next = frame[0], ret = frame[1];
        logf("  #%d %#lx %s", k, (unsigned long)ret, fmt_where(ret).c_str());
        if (next <= fp) break;
        fp = next;
    }
}

void GuestThread::InstructionCacheOperationRaised(Dynarmic::A64::InstructionCacheOperation op, u64 value) {
    // Guest IC IVAU / IALLU after writing instructions (dyld, objc, fishhook). Default dynarmic callback is a
    // no-op; per-thread 8 MB caches masked that by evacuating on full, but the shared cache never frees.
    using Op = Dynarmic::A64::InstructionCacheOperation;
    if (!jit) return;
    static const bool iclog = getenv("X86SIM_A64_ICLOG") != nullptr;
    static const bool ivau_clear = getenv("X86SIM_A64_IVAU_CLEAR") && atoi(getenv("X86SIM_A64_IVAU_CLEAR")) == 1;
    if (iclog) {
        const char *name = "?";
        switch (op) {
        case Op::InvalidateByVAToPoU: name = "IVAU"; break;
        case Op::InvalidateAllToPoU: name = "IALLU"; break;
        case Op::InvalidateAllToPoUInnerSharable: name = "IALLUIS"; break;
        }
        logf("IC %s value=%#lx", name, (unsigned long)value);
    }
    switch (op) {
    case Op::InvalidateByVAToPoU:
        // X86SIM_A64_IVAU_CLEAR=1: treat every line invalidate as a full ClearCache (bisect SMC races).
        if (ivau_clear) {
            jit->ClearCache();
        } else {
            // One cache line; invalidate a 64-byte window covering the VA.
            jit->InvalidateCacheRange(value & ~u64(63), 64);
        }
        break;
    case Op::InvalidateAllToPoU:
    case Op::InvalidateAllToPoUInnerSharable:
        jit->ClearCache();
        break;
    }
}

void GuestThread::ExceptionRaised(u64 pc, Dynarmic::A64::Exception e) {
    using E = Dynarmic::A64::Exception;
    // hints (spin loops: YIELD, WFE in os_unfair_lock/dispatch): continue at the next instruction
    if (e == E::Yield || e == E::WaitForEvent || e == E::WaitForInterrupt) { sched_yield(); return; }
    if (e == E::SendEvent || e == E::SendEventLocal) return;
    const bool nx = e == E::NoExecuteFault;
    uint32_t insn = nx ? 0 : guest_code_word(pc).value_or(0);
    // FEAT_FP16 scalar GPR<->half (SCVTF/UCVTF h,w): dynarmic raises UnallocatedEncoding; interpret and continue.
    if (e == E::UnallocatedEncoding && fp16_interpret(*this, insn)) {
        jit->SetPC(pc + 4);
        return;
    }
    // A jump to memory that was not readable when the block was translated: the block (not persistable: a host call)
    // is dropped; if the code is there now (mapped since), run it, else it is a fault of the guest at that pc.
    if (nx) {
        jit->InvalidateCacheRange(pc, 4);
        if (!code_unmapped(pc)) { jit->SetPC(pc); return; }
        insn = 0;
    }
    // brk #0xf... (Swift/clang traps, __builtin_trap): SIGTRAP; udf / unallocated: SIGILL (ILL_ILLTRP, as XNU); a jump
    // to unmapped memory: SIGSEGV at that pc. The guest's handler runs when the block returns, with this pc (signals.cpp).
    const int dsig = e == E::Breakpoint ? 5 : nx ? 11 : 4, dcode = e == E::Breakpoint ? 0 : 2;
    const uint32_t esr = e == E::Breakpoint ? (0x3Cu << 26 | 1u << 25 | (insn >> 5 & 0xffff))   // BRK64
                         : nx ? (0x20u << 26 | 1u << 25 | 0x07)                                   // instruction abort
                              : (0x00u << 26 | 1u << 25);                                         // unknown
    // the debugger first (EXC_BREAKPOINT for brk: Swift / clang traps; EXC_BAD_ACCESS; EXC_BAD_INSTRUCTION)
    if (g_dbg_on.load())
        dbg_exception(*this, pc, dsig, dsig == 5 ? 6 : dsig == 11 ? 1 : 2, dsig == 5 ? 1 : dsig == 11 ? 1 : 1, dsig == 5 ? insn : pc);
    if (guest_sync_signal(*this, dsig, dcode, pc, pc, pc, esr)) return;
    // no guest handler: report like a crash with the guest registers, then die by that signal (as XNU's default action)
    logf("guest exception %d at pc %#lx %s (insn %08x) lr %#lx sp %#lx%s", (int)e, (unsigned long)pc, where(pc).c_str(), insn,
         (unsigned long)x(30), (unsigned long)sp(), nx ? ": jump to unmapped memory" : "");
    for (int i = 0; i < 31; i += 4)
        logf("  x%-2d %016lx x%-2d %016lx x%-2d %016lx x%-2d %016lx", i, (unsigned long)x(i), i + 1,
             (unsigned long)(i + 1 < 31 ? x(i + 1) : 0), i + 2, (unsigned long)(i + 2 < 31 ? x(i + 2) : 0), i + 3,
             (unsigned long)(i + 3 < 31 ? x(i + 3) : 0));
    guest_backtrace(*this);
    die_with_signal(dsig == 5 ? SIGTRAP : dsig == 11 ? SIGSEGV : SIGILL);
}

u64 GuestThread::GetCNTPCT() {
    timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
    const u64 ns = ts.tv_sec * 1000000000ull + ts.tv_nsec;
    return timebase_apple() ? tb_ns_to_ticks(ns) : ns;
}

bool g_trace;
// The translator's own fatal messages (die(), dynarmic's assertions, an uncaught C++ exception) go to the process's
// a64 log too, as "translator fatal: ...": stderr of a launchd job is gone, so a phone's abort loop showed only
// SIGABRT and a backtrace. app_logs / app_state take that line as the abort reason (appstate.rs abort_line).
static void log_fatal(const char *msg) { logf("translator fatal: %s", msg); }
void die(const char *fmt, ...) {
    char buf[900];
    va_list ap; va_start(ap, fmt);
    vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    log_fatal(buf);
    abort();
}
// libstdc++'s default handler prints "terminate called after throwing ..." to stderr only (xbyak's code-size errors,
// a std::bad_alloc in the translator)
__attribute__((constructor)) static void fatal_terminate_handler() {
    std::set_terminate([] {
        char buf[600] = "std::terminate";
        if (std::exception_ptr e = std::current_exception()) {
            try { std::rethrow_exception(e); }
            catch (const std::exception &x) { snprintf(buf, sizeof buf, "uncaught exception: %s", x.what()); }
            catch (...) { snprintf(buf, sizeof buf, "uncaught exception"); }
        }
        log_fatal(buf);
        abort();
    });
}
thread_local bool g_non_darling_thread = false;
thread_local bool g_log_linux_path = false;
void logf(const char *fmt, ...) {
    char buf[1024];
    va_list ap; va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof buf - 1, fmt, ap);
    va_end(ap);
    if (n < 0) return;
    if (n > (int)sizeof buf - 2) n = sizeof buf - 2;
    buf[n++] = '\n';
    if (write(2, "arm64host: ", 11) < 0 || write(2, buf, n) < 0) {}
    // X86SIM_A64_LOG=<Darwin dir>: also append to <dir>/<exe>.<pid>.log (simulator jobs' stderr is often gone)
    // (opened for every line: daemons close all fds at start, a kept fd would end up in another file)
    // a char array, not std::string: lines logged during exit (after static destructors) went to a file named by
    // the freed string's bytes in the cwd
    static char path[512];
    static std::once_flag path_once;
    // the log file's Linux path (/proc/self/fd of the first Darling open), for g_log_linux_path threads
    static char lpath[512];
    static std::atomic<bool> lpath_set{false};
    if (!g_non_darling_thread) {
        std::call_once(path_once, [] {
            if (const char *dir = getenv("X86SIM_A64_LOG")) {
                static auto *dmkdir = (int (*)(const char *, int))dsym("mkdir");
                const char *exe = getenv("X86SIM_A64_EXE");
                const char *b = exe ? strrchr(exe, '/') : nullptr;
                if (dmkdir) dmkdir(dir, 0777);
                snprintf(path, sizeof path, "%s/%s.%d.log", dir, b ? b + 1 : "guest", (int)getpid());
            }
        });
    }
    if (path[0] && !g_non_darling_thread) {  // Darling's open/write abort on a thread Darling does not know
        static auto *dopen = (int (*)(const char *, int, ...))dsym("open");
        static auto *dwrite = (long (*)(int, const void *, size_t))dsym("write");
        static auto *dclose = (int (*)(int))dsym("close");
        int fd = dopen ? dopen(path, 0x1000209 /* O_WRONLY|O_APPEND|O_CREAT|O_CLOEXEC */, 0644) : -1;
        if (fd >= 0) {
            if (!lpath_set.load(std::memory_order_acquire)) {
                static std::atomic_flag once = ATOMIC_FLAG_INIT;
                char l[32];
                snprintf(l, sizeof l, "/proc/self/fd/%d", fd);
                if (!once.test_and_set()) {
                    ssize_t k = readlink(l, lpath, sizeof lpath - 1);
                    if (k > 0 && lpath[0] == '/') { lpath[k] = 0; lpath_set.store(true, std::memory_order_release); }
                }
            }
            dwrite(fd, buf, n);
            dclose(fd);
        }
    } else if (g_log_linux_path && lpath_set.load(std::memory_order_acquire)) {  // plain Linux calls, no Darling
        int fd = open(lpath, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0644);
        if (fd >= 0) { if (write(fd, buf, n) < 0) {} close(fd); }
    }
}

// Native -> guest entry (from a64_tramp_entry). Frame: ints[8], fps[8], result[4].
extern "C" void a64_enter_guest(u64 pc, u64 *frame) {
    GuestThread &t = GuestThread::self();
    t.tsd_from_native();
    NRet r = t.call(pc, frame, 8, frame + 8, 8);
    t.tsd_to_native();
    frame[16] = r.rax; frame[17] = r.rdx; frame[18] = r.xmm0; frame[19] = r.xmm1;
}

}  // namespace a64

namespace a64 {
// Speed 31 debug (X86SIM_A64_AGOUT): the recorded output-value gets/sets of one attribute (abort dump, handlers.cpp)
void agout_dump(u32 attr) {
    const u64 n = g_agout_n.load(), lo = n > kAgOutRing ? n - kAgOutRing : 0;
    int shown = 0;
    for (u64 i = lo; i < n; i++) {
        const AgOutEv &e = g_agout_ring[i & (kAgOutRing - 1)];
        if ((u32)e.frame != attr) continue;
        if (shown++ < 200)
        {
            logf("agout dump #%llu: %s attr %#x flags %#x value %#lx type %#lx lr %#lx tid %u", (unsigned long long)(i - lo), e.set ? "set" : "get",
                 (unsigned)e.frame, (unsigned)(e.frame >> 32), (unsigned long)e.value, (unsigned long)e.type, (unsigned long)e.lr, e.tid);
            if (e.ret)  // Speed 32: the node right after the set returned
                logf("agout dump #%llu:   returned %u; node info %08x, flags word +4 %#x -> %#x, value offset +8 %#x -> %#x, value[0] %016lx",
                     (unsigned long long)(i - lo), e.result, e.f0, e.f1, e.f1a, e.v0, e.v0a, (unsigned long)e.val);
            else if (e.set) logf("agout dump #%llu:   (the set has not returned)", (unsigned long long)(i - lo));
        }
    }
    logf("agout dump: %d events for attr %#x in the last %llu", shown, attr, (unsigned long long)(n - lo));
    // Speed 33: the same node now (at the abort), next to the after-set state above: flags word +4, value offset +8,
    // the value's first words, and the table base (a remap moves base: then the node read here is the new copy)
    u32 w[8];
    agout_node(attr, w);
    const u64 base = GuestThread::rd<u64>(kAgTableVar);
    u64 v0 = 0, v1 = 0;
    if (base && w[2]) { v0 = GuestThread::rd<u64>(base + w[2]); v1 = GuestThread::rd<u64>(base + w[2] + 8); }
    logf("agout dump: node at abort: %08x %08x %08x %08x %08x %08x %08x %08x (flags word +4 %#x, value offset +8 %#x), value %016lx %016lx, table %#lx",
         w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7], w[1], w[2], (unsigned long)v0, (unsigned long)v1, (unsigned long)base);
}
}  // namespace a64

// dynarmic's ASSERT / ASSERT_MSG / UNREACHABLE (mcl) print to stderr only, then std::terminate: this definition
// replaces mcl's (its assert.o then never comes out of libmcl.a) and logs the message as a translator fatal line.
#include <fmt/format.h>
namespace mcl::detail {
[[noreturn]] void assert_terminate_impl(const char *expr_str, fmt::string_view msg, fmt::format_args args) {
    const std::string m = fmt::vformat(msg, args);
    a64::logf("translator fatal: dynarmic assertion failed: %s: %s", expr_str, m.c_str());
    std::abort();
}
}  // namespace mcl::detail
