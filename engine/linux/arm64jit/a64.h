// libarm64jit: runs arm64 iOS-simulator processes inside Darling.
//
// The process is an x86_64 macOS program (host/arm64host) that Darling's mldr starts instead of an arm64-only Mach-O.
// It initializes normally with Darling's libSystem, then dlopens this ELF library through Darling's elfcalls and calls
// a64_host_main(). Guest and host share one identity-mapped address space: guest pointer == host pointer.
#pragma once
#include <cerrno>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>
#include <mutex>
#include <shared_mutex>
#include <memory>
#include <atomic>
#include <optional>
#include <dynarmic/interface/A64/a64.h>
#include <dynarmic/interface/A64/config.h>
#include <dynarmic/interface/exclusive_monitor.h>

namespace a64 {
using u64 = uint64_t;
using u32 = uint32_t;

// Darwin (x86_64 Darling) functions handed over by the Mach-O host program.
struct DarwinApi {
    uint32_t version;
    void *(*dlopen)(const char *, int);
    void *(*dlsym)(void *, const char *);
    int (*dladdr)(const void *, void *);  // Dl_info*
    int *(*error)(void);                  // __error
};
extern const DarwinApi *g_darwin;
void *dsym(const char *name);       // native Darwin symbol (no leading underscore), searched in the three host libraries
bool is_fast_fill(const void *fn);  // dsym's replacements for Darling's bzero/memset/memset_pattern (host.cpp)

// Native results of a guest->native call: rax, rdx, xmm0, xmm1.
struct NRet { u64 rax, rdx, xmm0, xmm1; };
// Calls a native SysV function: ints[0..5] in registers, ints[6..15] on the stack, fps[0..7] in xmm0-7, al = 8.
extern "C" void a64_ncall(const void *fn, const u64 *ints, const u64 *fps, NRet *ret);

struct GuestThread;
using Handler = void (*)(GuestThread &, u32 index);

// One per native thread that runs guest code: its own dynarmic Jit (guest state; a Jit is single-threaded) over the
// process-wide translation cache.
struct GuestThread final : Dynarmic::A64::UserCallbacks {
    std::unique_ptr<Dynarmic::A64::Jit> jit;
    // Perf 1e: jit's register storage (Jit::GetStatePointers), refreshed whenever jit is (re)created
    Dynarmic::A64::Jit::StatePointers st{};
    u64 stack_base = 0, stack_size = 0;
    // what pthread_get_stacksize_np answers on this thread: the stack size its creator asked for (pthread attr), else
    // stack_size. ensure_stack() grows the guest stack to a requested size above the 8 MB default (an app's thread
    // created with a 16 MB stack for a deep recursion overflowed at 8 MB).
    u64 stack_reported = 0;
    void ensure_stack(u64 requested);
    // PROT_NONE below stack_base (GitHub issue #2): a guest stack overflow faults instead of corrupting the next mapping.
    // Large enough that a frame of up to 1 MB without stack probes cannot step over it.
    static constexpr u64 kGuestStackGuard = 1ull << 20;
    bool in_stack_guard(u64 a) const { return stack_base && a < stack_base && a >= stack_base - kGuestStackGuard; }
    u64 tpidr = 0, tpidrro = 0;
    static constexpr int kGuestTsdSlots = 768;
    u64 *tsd = nullptr;  // the guest's TSD array (tpidrro_el0), see GuestThread()
    u64 *native_tsd = nullptr;
    // The reserved slots 1-9 (errno, MIG reply, QoS class, special reply port, semaphore cache, ...) are shared
    // state: both sides read and write them. Copied across at every guest<->native transition.
    void tsd_to_native() { if (native_tsd) memcpy(native_tsd + 1, tsd + 1, 9 * 8); }
    void tsd_from_native() { if (native_tsd) memcpy(tsd + 1, native_tsd + 1, 9 * 8); }
    void tsd_errno_to_native() { if (native_tsd) native_tsd[1] = tsd[1]; }
    void tsd_errno_from_native() { if (native_tsd) tsd[1] = native_tsd[1]; }
    bool *done = nullptr;   // the innermost call()'s completion flag; the exit stub sets it
    int depth = 0;          // nesting of call() on this thread (native -> guest -> native -> guest ...)
    u64 svc_count = 0;
    int32_t in_thunk = -1;  // thunk running on this thread (crash reports)
    std::atomic<uint32_t> sig_pending{0};  // async signals recorded by the native handler (signals.cpp)
    uint8_t sig_info[32][104];            // their Darwin siginfo
    // Synchronous guest signals (faults in guest code, brk/udf, abort): the faulting instruction and the exception
    // state for the handler's ucontext instead of the Jit's PC at delivery (signals.cpp)
    struct SyncSig { bool valid; u64 pc, far; uint32_t esr; };
    SyncSig sig_sync[32]{};
    // the guest's sigaltstack (SS_DISABLE when alt_size == 0) and the signals whose handler runs now (blocked: a
    // synchronous fault of one of them is fatal, as on XNU)
    u64 alt_sp = 0, alt_size = 0;
    uint32_t in_handler = 0;
    uint32_t blocked_faults = 0;  // Darwin SIGBUS / SIGSEGV bits the guest blocked (kept out of the Linux mask: h_sigmask)
    // Darling's thread suspension (SIGRTMIN, thread_suspend / task_suspend) deferred to a safe point (signals.cpp)
    bool native = false;                  // inside a thunk handler (not in a nested call())
    int tid = 0;
    std::atomic<int> susp_pending{0}, susp_at_safe{0}, susp_parked{0};
    std::atomic<int> in_runtime_lock{0};  // non-zero while holding internal runtime locks (never force-park)
    int susp_tries = 0;
    void *susp_timer = nullptr;
    bool susp_timer_valid = false;        // Linux glibc timer_create() returns timer_t == 0 == nullptr on first timer (darwinkit#33)
    void susp_safe_point();               // parks here if a suspension is pending
    // x86sim debug (gdbstub.cpp): parked by the debugger, what to do when resumed (continue / step / stay), why it stopped
    std::atomic<int> dbg_parked{0}, dbg_action{0};
    int dbg_reason = 0, dbg_sig = 0;
    u64 dbg_info[3]{};  // Mach exception type, code, subcode
    bool dbg_reported = false, dbg_step_pending = false;
    char last_objc_exception[512]{};  // PR #77 (#60): last thrown NSException / C++ exception summary on this thread
    size_t exc_stderr_logged = 0;     // Inv 151 (#60): bytes of guest fd 2 mirrored during exception unwind (cap 8 KiB)
    std::unique_ptr<Dynarmic::A64::Jit> dbg_aux;  // single steps inside a nested call (this Jit is in Run())

    GuestThread();
    void reset_after_unwind();  // after a longjmp out of call() (pthread_exit)
    void run_guest_tsd_destructors();  // at thread exit (jit.cpp)
    Dynarmic::A64::UserConfig cfg;
    ~GuestThread() override;
    static GuestThread &self();     // the calling native thread's GuestThread (created on first use)
    static GuestThread *current();  // null if this thread has none

    // Runs guest code at pc with integer args x0..x7 and fp args d0..d7 until it returns to the exit stub.
    // Nested calls (from a native callee of guest code) save and restore the full guest state.
    NRet call(u64 pc, const u64 *ints, int nints, const u64 *fps = nullptr, int nfps = 0);
    u64 call(u64 pc, std::initializer_list<u64> args) { std::vector<u64> v(args); return call(pc, v.data(), (int)v.size()).rax; }

    // Perf 1e: direct reads/writes of the Jit's state (same semantics as GetRegister & co: index 31 is SP)
    u64 x(int i) { return i == 31 ? *st.sp : st.reg[i]; }
    void set_x(int i, u64 v) { if (i == 31) *st.sp = v; else st.reg[i] = v; }
    u64 d(int i) { return st.vec[2 * i]; }
    void set_d(int i, u64 bits) { st.vec[2 * i] = bits; st.vec[2 * i + 1] = 0; }
    u64 sp() { return *st.sp; }
    u64 stack_slot(int i) { return *(u64 *)(sp() + 8 * i); }

    // Top-byte-ignore: Darwin arm64 code dereferences pointers with tag bits in the top byte (Swift's _StringObject
    // discriminator). Fastmem sends addresses above 47 bits to these slow-path callbacks, which drop the top byte.
    static constexpr u64 kTbi = 0x00ffffffffffffffull;
    template <typename T> static T rd(u64 a) { T v; __builtin_memcpy(&v, (void *)(a & kTbi), sizeof v); return v; }
    template <typename T> static void wr(u64 a, T v) { __builtin_memcpy((void *)(a & kTbi), &v, sizeof v); }
    std::optional<uint32_t> MemoryReadCode(u64 a) override;
    uint8_t MemoryRead8(u64 a) override { return rd<uint8_t>(a); }
    uint16_t MemoryRead16(u64 a) override { return rd<uint16_t>(a); }
    uint32_t MemoryRead32(u64 a) override { return rd<uint32_t>(a); }
    u64 MemoryRead64(u64 a) override { return rd<u64>(a); }
    Dynarmic::A64::Vector MemoryRead128(u64 a) override { return rd<Dynarmic::A64::Vector>(a); }
    void MemoryWrite8(u64 a, uint8_t v) override { wr(a, v); }
    void MemoryWrite16(u64 a, uint16_t v) override { wr(a, v); }
    void MemoryWrite32(u64 a, uint32_t v) override { wr(a, v); }
    void MemoryWrite64(u64 a, u64 v) override { wr(a, v); }
    void MemoryWrite128(u64 a, Dynarmic::A64::Vector v) override { wr(a, v); }
    bool MemoryWriteExclusive8(u64 a, uint8_t v, uint8_t e) override { return __atomic_compare_exchange_n((uint8_t *)(a & kTbi), &e, v, false, 5, 5); }
    bool MemoryWriteExclusive16(u64 a, uint16_t v, uint16_t e) override { return __atomic_compare_exchange_n((uint16_t *)(a & kTbi), &e, v, false, 5, 5); }
    bool MemoryWriteExclusive32(u64 a, uint32_t v, uint32_t e) override { return __atomic_compare_exchange_n((uint32_t *)(a & kTbi), &e, v, false, 5, 5); }
    bool MemoryWriteExclusive64(u64 a, u64 v, u64 e) override { return __atomic_compare_exchange_n((u64 *)(a & kTbi), &e, v, false, 5, 5); }
    bool MemoryWriteExclusive128(u64 a, Dynarmic::A64::Vector v, Dynarmic::A64::Vector e) override;
    void InterpreterFallback(u64 pc, size_t n) override;
    void CallSVC(uint32_t swi) override;
    void ExceptionRaised(u64 pc, Dynarmic::A64::Exception e) override;
    void InstructionCacheOperationRaised(Dynarmic::A64::InstructionCacheOperation op, u64 value) override;
    void AddTicks(u64) override {}
    u64 GetTicksRemaining() override { return ~0ull; }
    u64 GetCNTPCT() override;
};

// ---- the svc boundary -------------------------------------------------------------------------------------------
// Guest code reaches native code through 8-byte stubs "svc #i; ret". Thunk i has a handler and a native target.
// x86Sim Inv 173 (H3-2b): selective TSD slot 1..9 sync per thunk (fail-closed default: Full).
enum class TsdMode : uint8_t { Full = 0, ErrnoOnly = 1, None = 2 };

struct Thunk {
    std::string name;
    Handler fn;
    const void *native = nullptr;  // target of the generic handlers
    int nfixed = 0;                // variadic: number of fixed arguments
    TsdMode tsd_mode = TsdMode::Full;
};
extern std::vector<Thunk> g_thunks;
constexpr u32 kExitSvc = 0xffff;
// "svc #0xfffe": a Linux syscall for our own arm64 shims (host/simfb's futex wake): x8 = x86_64 syscall number,
// x0-x5 arguments, result (or -errno) in x0. The runtime's code never uses svc immediates this high.
constexpr u32 kLinuxSvc = 0xfffe;
// "svc #0xfffd": Swift conformance scan step (swiftconf.cpp), substituted by MemoryReadCode, never in memory.
constexpr u32 kSwiftConfSvc = 0xfffd;
// "svc #0xfff9": Speed 29 verify mode of the conformance filter (X86SIM_A64_SWIFT_CONF_VERIFY), at the match sites.
constexpr u32 kSwiftConfVerifySvc = 0xfff9;
// Speed 30 debug (X86SIM_A64_AGDL=1, iOS 27.2 24B8117 only): AttributeGraph deadline probes, jit.cpp
constexpr u32 kAgDlSetSvc = 0xfff1, kAgDlPassedSvc = 0xfff2, kAgDlCancelSvc = 0xfff3;
// Speed 31 debug (X86SIM_A64_AGOUT=<attribute id hex>, 27.2 24B8117): AGGraphSetOutputValue / AGGraphGetOutputValue probes
constexpr u32 kAgOutSetSvc = 0xfff4, kAgOutGetSvc = 0xfff5;
// Speed 35 debug (X86SIM_A64_AGCHK=1): AG::Graph::UpdateStack::update's post-rule flags load (27.2 0x1c950c134)
constexpr u32 kAgChkSvc = 0xffd0;
// Platforms 1 debug: X86SIM_A64_BLWATCH sites (jit.cpp), substituted by MemoryReadCode
constexpr u32 kBlWatchSvc = 0xffcf;
// "svc #0xffce": a debugger breakpoint (gdbstub.cpp), substituted by MemoryReadCode, never in memory
constexpr u32 kDbgSvc = 0xffce;
// "svc #0xffcd".."#0xffca": Wave R (E4) gated Swift ARC fast paths (swift_arc.cpp, X86SIM_A64_SWIFT_ARC=1)
constexpr u32 kSwiftRetainSvc = 0xffcd, kSwiftReleaseSvc = 0xffcc,
              kSwiftBridgeRetainSvc = 0xffcb, kSwiftBridgeReleaseSvc = 0xffca;
extern std::atomic<int> g_dbg_on;   // a debugger is attached (or awaited): threads check the safe points
extern std::atomic<int> g_dbg_nbp;  // breakpoints set: the code fetch looks them up
std::optional<uint32_t> dbg_read_code(u64 a);
u64 dbg_notifier();  // lldb's image list notifier address (gdbstub.cpp), 0 if none
bool dbg_bp_active(u64 a);
void dbg_set_notifier(u64 a);
std::unique_ptr<Dynarmic::A64::Jit> dbg_make_jit(GuestThread &t);  // jit.cpp
void dbg_svc(GuestThread &t, u64 addr);
void dbg_point(GuestThread &t, int where);  // 0: call() loop, 1: thunk entry, 2: thunk return, 3: exception
void dbg_exception(GuestThread &t, u64 pc, int sig, u64 metype, u64 code, u64 sub);
void dbg_init_from_env();
bool dbg_check_request();
bool prof_check_request();  // x86sim profile (prof.cpp)
bool prof_active();
void dbg_exiting(int linux_sig);
void dbg_exit_code(int status);
bool dbg_started();
std::mutex &dbg_threads_mutex();
// Prevents susp_handler's 2 s timeout from force-parking this thread while it holds an internal
// runtime lock (e.g. dbg_threads_mutex or Dynarmic's shared emitter mutex), avoiding AB-BA deadlocks.
struct RuntimeLockGuard {
    GuestThread *t;
    RuntimeLockGuard() : t(GuestThread::current()) {
        if (t) t->in_runtime_lock.fetch_add(1, std::memory_order_acq_rel);
    }
    ~RuntimeLockGuard() {
        if (t) t->in_runtime_lock.fetch_sub(1, std::memory_order_acq_rel);
    }
    RuntimeLockGuard(const RuntimeLockGuard &) = delete;
    RuntimeLockGuard &operator=(const RuntimeLockGuard &) = delete;
};
void agout_dump(u32 attr);
// "svc #0xfffc": Swift type-by-name conformance walk step (swiftscan.cpp), substituted by MemoryReadCode.
constexpr u32 kSwiftTypeSvc = 0xfffc;
// "svc #0xfffb" / "#0xfffa": dyld_sim's loaded-loader scans (dyldsim.cpp), substituted by MemoryReadCode.
constexpr u32 kDyldScanSvcA = 0xfffb, kDyldScanSvcB = 0xfffa;
std::optional<u32> dyld_scan_read_code(u64 a);
// "svc #0xfff8": dyld_sim's findImageMappedAt loader scan (dyldsim.cpp), substituted by MemoryReadCode.
constexpr u32 kDyldFindSvc = 0xfff8;
// "svc #0xfff0": Speed 31, entry of libate's at_encoder_decompress_texels (astc.cpp), substituted by MemoryReadCode.
constexpr u32 kAstcSvc = 0xfff0;
// "svc #0xffef" / "#0xffee": Speed 32, entries of libcompression's compression_decode_buffer / lzfse_decode_buffer
// (lzfse.cpp), substituted by MemoryReadCode.
constexpr u32 kLzfseSvcA = 0xffef, kLzfseSvcB = 0xffee;
// "svc #0xffed".."#0xffea": compression_stream_init / _reinit / _process / _destroy (lzfse.cpp)
constexpr u32 kLzfseSvcInit = 0xffed, kLzfseSvcReinit = 0xffec, kLzfseSvcProc = 0xffeb, kLzfseSvcDestroy = 0xffea;
// "svc #0xffe9".."#0xffe5", "#0xffe3".."#0xffe2": native libdyld.dylib Mach-O segment/unwind/section/SDK cache (dyldapi.cpp)
constexpr u32 kDyldApiHdrAtSvc = 0xffe9, kDyldApiPathAtSvc = 0xffe8, kDyldApiUnwindSvc = 0xffe7,
              kDyldApiGetSectSvc = 0xffe6, kDyldApiGetSegSvc = 0xffe5,
              kDyldApiProgSdkAtLeastSvc = 0xffe3, kDyldApiGetProgSdkVerSvc = 0xffe2;
// "svc #0xffe4" / "#0xffe1" / "#0xffe0": PR #77 / Inv 149 / Inv 151 (#60) _objc_exception_{throw,rethrow} & ___cxa_throw capture (objc.cpp)
constexpr u32 kObjcExcThrowSvc = 0xffe4, kObjcExcRethrowSvc = 0xffe1, kCxaThrowSvc = 0xffe0;
std::optional<u32> objc_exc_read_code(u64 a);
void objc_exc_step(GuestThread &t, bool is_rethrow);
void cxa_throw_step(GuestThread &t);
void dump_crash_info();
void a64_image_list(std::vector<std::pair<u64, std::string>> &out);
void dyldapi_prepare(const std::string &cache_path);
void dyldapi_install(GuestThread &t);
const u64 *dyldapi_main_sdk_ptr();
std::optional<u32> dyldapi_read_code(u64 a);
void dyldapi_step(GuestThread &t, u32 swi);
void dyldapi_stats();
extern std::atomic<u64> g_dyld_image_gen;
void a64_raw_image_entries(u64 &gen, u32 &count, u64 &arr_ptr, u64 &main_mh, u64 &dyld_mh);
void lzfse_prepare(const std::string &cache_path);
std::optional<u32> lzfse_read_code(u64 a);
void astc_prepare(const std::string &cache_path);
std::optional<u32> astc_read_code(u64 a);
extern u64 g_exit_stub;  // "svc #0xffff": LR of every native->guest call

u32 add_thunk(const std::string &name, Handler fn, const void *native = nullptr, int nfixed = 0);
u64 stub_code(u32 index);              // guest address of thunk i's "svc #i; ret" in the shared stub page
void emit_stub(uint32_t *at, u32 index);  // writes "svc #index; ret" at a guest address
void boundary_init();
void dyld_sim_patches(u64 slide);  // dyldsim.cpp: native shortcuts in dyld_sim (after mapping, before it runs)
void dyld_scan_step(GuestThread &t, bool loop_b);
void dyld_find_step(GuestThread &t);
void astc_step(GuestThread &t);
void lzfse_step(GuestThread &t, bool lzfse_entry);
void lzfse_stream_step(GuestThread &t, u32 swi);
std::optional<u32> swiftconf_read_code(u64 a);  // swiftconf.cpp: svc substituted at the Swift conformance step
void swiftconf_step(GuestThread &t);
void swiftconf_verify(GuestThread &t);
std::optional<u32> swifttype_read_code(u64 a);  // swiftscan.cpp: svc at the type-by-name conformance walk
void swifttype_step(GuestThread &t);
void swiftscan_prepare(const std::string &cache_path);
void swift_arc_prepare(const std::string &cache_path);
std::optional<u32> swift_arc_read_code(u64 a);
void swift_arc_step(GuestThread &t, u32 swi);
void swift_arc_stats();
void tbi_init();
void tbi_stats_dump();
bool tbi_adaptive_enabled();
void tbi_adaptive_drain(GuestThread &t);
bool tbi_should_mask_pc(u64 guest_pc);
void tbi_note_masked_code_fetch(u64 guest_pc);
u32 device_conf_key_bits();  // host.cpp: hash of <device>/translator.conf's code-shaping settings, 0 without
const std::string &scratch_dir();  // jitcache.cpp: $X86SIM_SCRATCH, else <real user home>/scratch/x86sim
const std::string &jitcache_cache_file();  // jitcache.cpp: the main dyld cache file
u32 swift_text_word(u64 a);  // swiftscan.cpp: a code word of the cache, read from its file
u64 swift_text_find(const u32 *words, const u32 *mask, size_t n);  // swiftscan.cpp: code pattern in libswiftCore
void svc_bench(GuestThread &t);  // X86SIM_A64_SVCBENCH=n / X86SIM_A64_GUESTLIB_TEST=1 (guestlibc.cpp)
bool is_guest_libc_export(const std::string &n);
size_t emit_guest_libc(const std::string &n, uint32_t *o, u32 slow);  // guestlibc.cpp
uint32_t thunk_count();                // acquire-load of published thunk count (see add_thunk)

bool memcheck();            // X86SIM_A64_MEMCHECK=1: inline address check per guest access (RAM 3; jit.cpp)
bool strict_monitor();      // X86SIM_A64_STRICT_MONITOR=1: dynarmic's global exclusive monitor (handlers.cpp)
bool timebase_apple();       // X86SIM_A64_TIMEBASE=apple: guest mach time at 24 MHz (handlers.cpp)
void tb_convert_qos_changes(void *list, int n);  // kevent_qos_s timer changes: guest ticks -> ns (handlers.cpp)
u64 tb_ns_to_ticks(u64 ns);
void gsample_start(GuestThread *t);
void gsample_forget(GuestThread *t);  // X86SIM_A64_GSAMPLE (jit.cpp)
// Strict parser for X86SIM_SPAWN_UID (non-empty ASCII decimal in [0, UINT32_MAX]; rejects whitespace/signs/overflow).
inline bool parse_spawn_uid(const char *su, uint32_t &out) {
    if (!su || *su < '0' || *su > '9') return false;
    errno = 0;
    char *end = nullptr;
    const unsigned long long v = std::strtoull(su, &end, 10);
    if (errno == ERANGE || end == su || *end != '\0' || v > UINT32_MAX) return false;
    out = static_cast<uint32_t>(v);
    return true;
}

// Generic handlers: integer/pointer/fp arguments straight through (x0-x7 -> rdi..r9 + stack, d0-d7 -> xmm0-7).
void h_generic(GuestThread &t, u32 i);
void h_generic_bool(GuestThread &t, u32 i);  // bool result: zero-extend al
void h_variadic(GuestThread &t, u32 i);      // fixed args in registers, the rest from guest stack slots
void h_noop(GuestThread &t, u32 i);           // leaves every register as it is (___chkstk_darwin)
void h_zero(GuestThread &t, u32 i);           // returns 0 (__libkernel_init and friends: native side is initialized)
void h_missing(GuestThread &t, u32 i);        // not provided by Darling: logs once, returns -1/ENOSYS
// "svc #0x80": the guest's own XNU system call (x16 = number), never a thunk's stub: add_thunk keeps number 0x80 for
// h_xnu_syscall (handlers.cpp).
constexpr u32 kXnuSvc = 0x80;
void h_xnu_syscall(GuestThread &t, u32 i);
// Fork-safe, async-signal-safe process-local memory read/write (jit.cpp): uses process_vm_readv/writev with
// SYS_getpid and falls back to /proc/self/mem when PID-namespace / non-dumpable returns ESRCH/EPERM/ENOSYS.
bool safe_read(u64 addr, void *buf, size_t n);
bool safe_write(u64 addr, const void *buf, size_t n);

// Native -> guest: a native function pointer that runs guest function pc on the calling thread's Jit.
const void *guest_callable(u64 pc);
u64 guest_of_callable(const void *native);  // inverse (0 if not a trampoline)
extern "C" void a64_tramp_entry();           // callconv.S

void h_sigaction(GuestThread &t, u32 i);  // signals.cpp
void h_platform_sigaction(GuestThread &t, u32 i);
void h_sigaltstack(GuestThread &t, u32 i);
void h_sigmask(GuestThread &t, u32 i);
void h_disable_threadsignal(GuestThread &t, u32 i);
void open_fault_signals();  // SIGSEGV / SIGBUS unblocked on this Linux thread (see h_sigmask)
void deliver_signals(GuestThread &t);
// Guest handlers for synchronous signals (signals.cpp). Darwin signal numbers.
bool guest_sig_action_set(int dsig);       // a handler or SIG_IGN
// host.cpp: after the guest's sigaction() of a signal whose Linux handler is libarm64jit's (SIGSEGV, SIGBUS: on_fault;
// SIGABRT: on_abrt; SIGUSR1: on_usr1), puts it back over the sigexc_handler Darling's sigaction() installed.
void retake_host_signal(int dsig);
bool guest_sig_handled(GuestThread &t, int dsig);  // a handler that may run now (not blocked by its own handler)
// Records a synchronous signal for the handler (pc: the faulting instruction) and halts the Jit: delivered when Run()
// returns. False if the guest has no handler that may run now.
bool guest_sync_signal(GuestThread &t, int dsig, int dcode, u64 addr, u64 pc, u64 far, uint32_t esr);
// A fault in guest code (JIT block: pinned registers loaded from host_ctx) or in a thunk's native code: runs the
// guest's handler now, from the Linux SIGSEGV/SIGBUS handler, on the interrupted stack.
// 0: no handler that may run; 1: it returned with the context unchanged (retry the access); 2: it changed the context
// (now in the Jit state; translated code must leave Run(), see host.cpp).
// need_alt: a guest stack overflow (only an SA_ONSTACK handler with a sigaltstack can run).
int guest_fault_now(GuestThread &t, int dsig, int dcode, u64 addr, u64 pc, uint32_t esr, void *host_ctx, bool in_jit, bool need_alt);
u64 guest_fault_pc(GuestThread &t, u64 block_pc, u64 addr, bool write);  // the access in the block that faulted
bool in_elf_code(u64 rip);
std::optional<uint32_t> guest_code_word(u64 a);  // jit.cpp: a code word, nullopt if not readable
// host.cpp: the default action of a signal; core: as abort() did (else no core dump, as the SIGKILL it replaces)
[[noreturn]] void die_with_signal(int linux_sig, bool core = false);  // libarm64jit, dynarmic, glibc, libstdc++ (signals.cpp)
void susp_thread_init(GuestThread &t);  // signals.cpp: suspension wrapper, timer, port registry
void susp_thread_fini(GuestThread &t);
void h_thread_get_state(GuestThread &t, u32 i);
void h_thread_set_state(GuestThread &t, u32 i);
void h_thread_get_register_pointer_values(GuestThread &t, u32 i);
// Special handlers for libsystem functions (handlers.cpp). Returns null if the export needs no special handling.
Handler special_handler(const std::string &name, int *nfixed, const char **native_name);
bool special_needs_native(const std::string &name);
bool is_guest_code_export(const std::string &name);  // setjmp family: emitted as arm64 code in the stub dylib
size_t emit_guest_code(const std::string &name, uint32_t *out, u32 slow_thunk);  // arm64 code for those, returns instruction count

// ---- stub dylibs ------------------------------------------------------------------------------------------------
// path: a real copy of the file as Darling sees it (/Volumes/SystemRoot<jitcache dir>/stubs/<name>),
// the answer to F_GETPATH on fd; empty if it could not be written
// Perf 8: fixed addresses of the libsystem stub dylibs (host.cpp stub_fixed_address): the top 1 MB of the cache window
// (tools/launcher/core/src/placement.rs places files below it), so their blocks are in the image and the cache's import
// stubs link to them there. Their code is the same in every process (stub_code_hash checks it, jitcache.cpp).
constexpr u64 kStubBase = 0x2FFF00000ull, kStubSlot = 0x40000ull;
u64 stub_code_hash();
u64 stub_fixed_address(const char *install);  // 0: anywhere (X86SIM_A64_STUB_FIXED=0)
u64 stub_platform_memmove();
u64 stub_platform_memcpy();
u64 stub_platform_bzero();
u64 stub_pthread_mutex_lock();
u64 stub_pthread_mutex_unlock();
u64 stub_pthread_mutex_trylock();
void inline_hook_register(u64 entry_pc, u64 slow_pc, Dynarmic::A64::UserConfig::InlineHookKind kind, u32 aux_w0 = 0);
void inline_hooks_configure_jit(Dynarmic::A64::UserConfig &c);
void *gheap_thread_cache();  // Perf 16: this thread's gheap Cache (guest-code malloc fast paths)
bool gheap_zeroes();
void gheap_set_default_zone(u64 z);
constexpr int kSelfTidSlot = 765;  // PR #79: guest TSD slot holding pthread_threadid_np (inline pthread_mutex)
constexpr int kHeapTsdSlot = 767;  // guest TSD slot holding gheap_thread_cache() (set by the native malloc handlers)
struct StubLib { std::string install_name; int fd = -1; size_t size = 0; std::string path; };
// Builds the arm64 stub dylib for one host library (exports from the cache placeholder's export trie).
StubLib build_stub_dylib(const std::string &install_name, const std::vector<std::string> &exports);
// Scoped shared-cache mapping session: keeps the dyld shared cache subfiles mapped across all startup
// `cache_exports` / `cache_read_words` / `cache_iter_image_paths` / `cache_read_const_mappings` calls and
// unmaps everything cleanly on scope exit (before `dyld_sim` reserves 0x1C0000000).
struct CacheSession {
    explicit CacheSession(const std::string &cache_path);
    ~CacheSession();
    CacheSession(const CacheSession &) = delete;
    CacheSession &operator=(const CacheSession &) = delete;
};
// addrs (optional): each export's unslid address (the cache is mapped at its fixed address), ~0 for re-exports.
// An image not in the cache is fatal unless `optional` (then: no exports, text_lo / text_hi left as they were).
std::vector<std::string> cache_exports(const std::string &cache_path, const std::string &image, std::vector<u64> *addrs = nullptr,
                                       u64 *text_lo = nullptr, u64 *text_hi = nullptr, bool optional = false);
// Reads `count` 32-bit words at each virtual address in `addrs` from the dyld shared cache files on disk.
void cache_read_words(const std::string &cache_path, const std::vector<u64> &addrs, size_t count,
                      std::vector<u32> &out, std::vector<uint8_t> &ok);
// Iterates every image install path in the dyld shared cache directly from the mapped header (zero per-image pread).
bool cache_iter_image_paths(const std::string &cache_path, void (*cb)(const char *path, void *ctx), void *ctx);
// Reads up to `max_n` CONST_DATA (flags & 4) mappings from the shared cache subfiles; returns count written.
int cache_read_const_mappings(const std::string &cache_path, u64 *lo, u64 *hi, int max_n);
// Native malloc (malloc.cpp): replaces libsystem_malloc's exports in the mapped cache with thunks to Darling's malloc.
void native_malloc_prepare(const std::string &cache_path);  // before dyld_sim maps the cache: reads the exports
void native_malloc_install(GuestThread &t);  // from ___libkernel_init: patches the mapped cache text & invalidates JIT/AOT
// Native / inline objc_msgSend (objc.cpp).
void native_objc_prepare(const std::string &cache_path);
void native_objc_install(GuestThread &t);
void objc_cache_gc_guard(GuestThread &t);
void sim_service_patches(GuestThread &t);
extern std::atomic<bool> g_stub_guard_armed;
void jitcache_save_on_exit();
// RAM 6: held shared by every guest call that can make memory writable or map over it (mprotect, vm_protect, mmap,
// vm_map, vm_remap, vm_allocate); exclusive while the file trim drops clean pages of the dyld cache's writable-max
// (read-only now) mappings, so no write can land between its pagemap check and the MADV_DONTNEED.
extern std::shared_mutex g_cache_prot_mu;
extern std::atomic<u64> g_cache_prot_gen;
extern std::mutex g_text_patch_mu;  // RAM 4: held while libarm64jit patches guest __TEXT (host.cpp file trim)
extern thread_local bool g_non_darling_thread;  // logf: stderr only (plain std::thread, e.g. the cache saver)
extern thread_local bool g_log_linux_path;      // with it: logf also to the log file, by plain Linux calls
// Speed 6: state that translated code addresses, at a fixed address (jit.cpp; shared AOT image).
struct FixedData {
    alignas(64) unsigned char callbacks[256];  // the shared code's UserCallbacks object
    alignas(64) u64 objc_hits = 0, objc_misses = 0;
    // x86Sim Inv 170 (E2): fixed-address SharedCode::invalidate_gen for RIP-relative 1-load checks
    // in PopRSBHint, EmitObjcCallSiteIC, and EmitInlineObjCMsgSend (within rel32 reach of code cache).
    alignas(64) u64 invalidate_gen = 0;
    // x86Sim Inv 173 (H2-3b): fixed-address fast_dispatch_table.data() pointer for 7-byte RIP-relative
    // loads in EmitInlineFastDispatch & EmitInlineObjCMsgSend (zero FastDispatchTable AOT relocs).
    alignas(8) void* fast_dispatch_table_ptr = nullptr;
};
FixedData &fixed_data();
void native_objc_configure_jit(Dynarmic::A64::UserConfig &c);  // wire inline_* into a new Jit's config
void native_objc_stats();  // hits/misses into the process log
// Persistent JIT cache (dyld shared-cache translations). Keyed by cache UUID + build id.
void jitcache_prepare(const std::string &cache_path, const std::string &exe);  // read UUID; call before first Jit
// Speed 14: fixed placement of non-cache Mach-Os (dylibs, bundles, app executables) in the free top of the cache
// window, from <jitcache dir>/placement.txt, so their translations can be persisted by address like the cache's.
struct Placement { u64 addr, slot, fsize, mtime; std::string key; };
const Placement *placement_find(const char *path, int fd = -1);  // entry whose key matches `path` (or app/<LC_UUID>/<rel> via `fd`)
bool placement_claim(const Placement *p, int fd);   // file matches (size, mtime or LC_UUID) and the slot is unused here
void jitcache_set_shared(const std::shared_ptr<Dynarmic::A64::Jit::SharedCode> &sp);
void jitcache_try_load(Dynarmic::A64::Jit::SharedCode &shared);
u64 jitcache_image_code_bytes();  // Speed 18: code size of the image this process will load (0: none)
void jitcache_try_save(Dynarmic::A64::Jit::SharedCode &shared, const std::string &to = "");
void jitcache_aot_build(GuestThread &t);  // X86SIM_A64_AOT_BUILD=1: union of training .bins -> .aot
void jitcache_save_if_shared();  // no-op when SHARED=0 or no live shared code
u64 reserve_aligned(u64 size, u64 mask);  // guest-VM range [12 GB, 63 GB), PROT_NONE
// gheap.cpp
void gheap_set_native(void (*nfree)(void *), size_t (*nsize)(const void *));
void gheap_fork_lock();    // x86Sim: around fork() (gheap.cpp)
void jit_fork_lock();      // x86Sim: around fork() (jitcache.cpp)
void jit_fork_unlock();
void gheap_fork_unlock();
void gh_thread_fini();
void guest_code_invalidate_unmap();
void *gh_malloc(size_t); void *gh_calloc(size_t, size_t); void *gh_realloc(void *, size_t); void gh_free(void *);
void *gh_memalign(size_t align, size_t size); size_t gh_size(const void *); size_t gh_good_size(size_t);
void ax_euid_prepare(const std::string &cache, const std::string &exe);  // handlers.cpp: non-root euid for libAccessibility & fileproviderd
int stub_fd_for_path(const char *path);  // open() redirect: a dup of the stub dylib's fd, or -1
const char *stub_path_for_fd(int fd);    // F_GETPATH for a stub dylib open on fd (its real copy), or nullptr

void set_guest_key_destructor(u64 key, u64 guest_dtor);  // pthread keys (handlers.cpp, jit.cpp)

// misc
void guest_backtrace(GuestThread &t);  // frame-pointer chain to the log (jit.cpp)
void register_stub_symbols(const std::string &file, std::vector<std::pair<u64, std::string>> fn);  // stub dylib exports
std::string where(u64 guest_addr);  // file+offset (non-cache) or "cache"
[[noreturn]] void die(const char *fmt, ...);
void logf(const char *fmt, ...);
extern bool g_trace;
std::string guest_format(const char *fmt, const u64 *slot);  // printf with Apple arm64 vararg slots

}  // namespace a64
