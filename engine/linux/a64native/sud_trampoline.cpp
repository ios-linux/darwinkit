// Wave T (E3 / FEAT-T-A64): Syscall User Dispatch (SUD) SIGSYS/SIGTRAP runtime,
// x86-64 -> aarch64 Linux syscall LUT for Darling `svc #0xfffe`, Darwin `svc #0x80` trap dispatcher,
// and patched `BRK` TLS/timer emulation.
#include "sud_trampoline.h"

#include <atomic>
#include <chrono>
#include <csignal>
#include <cstring>

#if defined(__linux__)
#include <cerrno>
#include <cstdio>
#include <fcntl.h>
#include <sys/auxv.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <ucontext.h>
#include <unistd.h>
#endif

extern "C" {
a64native::A64NativeThreadState g_a64native_threads[a64native::kMaxNativeThreads] = {};
}

namespace a64native {

namespace {

std::atomic<uint8_t> g_slot_lock[kMaxNativeThreads];

constexpr size_t kMaxBsdTraps = 640;
constexpr size_t kMaxMachTraps = 128;
DarwinTrapFn g_bsd_traps[kMaxBsdTraps] = {};
DarwinTrapFn g_mach_traps[kMaxMachTraps] = {};

struct SyscallLutEntry {
    int64_t x86_nr;
    int64_t aarch64_nr;
    const char* name;
};

// Complete x86-64 -> aarch64 Linux syscall translation table for Darling `svc #0xfffe`.
// Crucially fixes colliding numbers such as x86-64 202 (SYS_futex) -> aarch64 98 (NOT aarch64 202 = accept!).
constexpr SyscallLutEntry kX86ToA64Lut[] = {
    {0,   63,  "read"},
    {1,   64,  "write"},
    {2,   -1,  "open"},            // compat: openat(AT_FDCWD, path, flags, mode) -> aarch64 56
    {3,   57,  "close"},
    {4,   -1,  "stat"},            // compat: newfstatat(AT_FDCWD, ...) -> aarch64 79
    {5,   80,  "fstat"},
    {6,   -1,  "lstat"},           // compat: newfstatat(AT_FDCWD, ..., AT_SYMLINK_NOFOLLOW)
    {7,   -1,  "poll"},            // compat: ppoll -> aarch64 73
    {8,   62,  "lseek"},
    {9,   222, "mmap"},
    {10,  226, "mprotect"},
    {11,  215, "munmap"},
    {12,  214, "brk"},
    {13,  134, "rt_sigaction"},
    {14,  135, "rt_sigprocmask"},
    {15,  139, "rt_sigreturn"},
    {16,  29,  "ioctl"},
    {17,  67,  "pread64"},
    {18,  68,  "pwrite64"},
    {19,  65,  "readv"},
    {20,  66,  "writev"},
    {21,  -1,  "access"},          // compat: faccessat -> aarch64 48
    {22,  -1,  "pipe"},            // compat: pipe2 -> aarch64 59
    {24,  124, "sched_yield"},
    {25,  216, "mremap"},
    {26,  227, "msync"},
    {27,  232, "mincore"},
    {28,  233, "madvise"},
    {32,  23,  "dup"},
    {33,  -1,  "dup2"},            // compat: dup3 -> aarch64 24
    {35,  101, "nanosleep"},
    {39,  172, "getpid"},
    {40,  71,  "sendfile"},
    {41,  198, "socket"},
    {42,  203, "connect"},
    {43,  202, "accept"},
    {44,  206, "sendto"},
    {45,  207, "recvfrom"},
    {46,  211, "sendmsg"},
    {47,  212, "recvmsg"},
    {48,  210, "shutdown"},
    {49,  200, "bind"},
    {50,  201, "listen"},
    {51,  204, "getsockname"},
    {52,  205, "getpeername"},
    {53,  199, "socketpair"},
    {54,  208, "setsockopt"},
    {55,  209, "getsockopt"},
    {56,  220, "clone"},
    {59,  221, "execve"},
    {60,  93,  "exit"},
    {61,  260, "wait4"},
    {62,  129, "kill"},
    {63,  160, "uname"},
    {72,  25,  "fcntl"},
    {73,  32,  "flock"},
    {74,  82,  "fsync"},
    {75,  83,  "fdatasync"},
    {76,  45,  "truncate"},
    {77,  46,  "ftruncate"},
    {79,  17,  "getcwd"},
    {80,  49,  "chdir"},
    {81,  50,  "fchdir"},
    {89,  -1,  "readlink"},        // compat: readlinkat -> aarch64 78
    {91,  52,  "fchmod"},
    {93,  55,  "fchown"},
    {95,  166, "umask"},
    {96,  169, "gettimeofday"},
    {97,  163, "getrlimit"},
    {98,  165, "getrusage"},
    {99,  179, "sysinfo"},
    {102, 174, "getuid"},
    {104, 176, "getgid"},
    {105, 146, "setuid"},
    {106, 144, "setgid"},
    {107, 175, "geteuid"},
    {108, 177, "getegid"},
    {109, 154, "setpgid"},
    {110, 173, "getppid"},
    {112, 157, "setsid"},
    {131, 132, "sigaltstack"},
    {137, 43,  "statfs"},
    {138, 44,  "fstatfs"},
    {157, 167, "prctl"},
    {186, 178, "gettid"},
    {200, 130, "tkill"},
    {202, 98,  "futex"},           // CRITICAL: x86-64 futex(202) -> aarch64 futex(98) (NOT accept=202!)
    {203, 122, "sched_setaffinity"},
    {204, 123, "sched_getaffinity"},
    {217, 61,  "getdents64"},
    {218, 96,  "set_tid_address"},
    {221, 223, "fadvise64"},
    {228, 113, "clock_gettime"},
    {229, 114, "clock_getres"},
    {230, 115, "clock_nanosleep"},
    {231, 94,  "exit_group"},
    {232, -1,  "epoll_wait"},      // compat: epoll_pwait -> aarch64 22
    {233, 21,  "epoll_ctl"},
    {234, 131, "tgkill"},
    {257, 56,  "openat"},
    {258, 34,  "mkdirat"},
    {260, 54,  "fchownat"},
    {262, 79,  "newfstatat"},
    {263, 35,  "unlinkat"},
    {264, 38,  "renameat"},
    {265, 37,  "linkat"},
    {266, 36,  "symlinkat"},
    {267, 78,  "readlinkat"},
    {268, 53,  "fchmodat"},
    {269, 48,  "faccessat"},
    {270, 72,  "pselect6"},
    {271, 73,  "ppoll"},
    {273, 99,  "set_robust_list"},
    {274, 100, "get_robust_list"},
    {280, 88,  "utimensat"},
    {281, 22,  "epoll_pwait"},
    {285, 47,  "fallocate"},
    {286, 85,  "timerfd_settime"},
    {287, 86,  "timerfd_gettime"},
    {288, 242, "accept4"},
    {289, 74,  "signalfd4"},
    {290, 19,  "eventfd2"},
    {291, 20,  "epoll_create1"},
    {292, 24,  "dup3"},
    {293, 59,  "pipe2"},
    {294, 26,  "inotify_init1"},
    {295, 69,  "preadv"},
    {296, 70,  "pwritev"},
    {302, 261, "prlimit64"},
    {318, 278, "getrandom"},
    {319, 279, "memfd_create"},
    {332, 291, "statx"},
    {435, 435, "clone3"},
    {436, 436, "close_range"},
};

} // namespace

int64_t translate_x86_64_to_aarch64_syscall(int64_t x86_nr) {
    for (const auto& e : kX86ToA64Lut) {
        if (e.x86_nr == x86_nr) return e.aarch64_nr;
    }
    return -1;
}

const char* x86_64_syscall_name(int64_t x86_nr) {
    for (const auto& e : kX86ToA64Lut) {
        if (e.x86_nr == x86_nr) return e.name;
    }
    return "unknown";
}

bool register_darwin_bsd_trap(uint32_t bsd_nr, DarwinTrapFn fn) {
    if (bsd_nr >= kMaxBsdTraps) return false;
    g_bsd_traps[bsd_nr] = fn;
    return true;
}

bool register_darwin_mach_trap(uint32_t abs_mach_nr, DarwinTrapFn fn) {
    if (abs_mach_nr >= kMaxMachTraps) return false;
    g_mach_traps[abs_mach_nr] = fn;
    return true;
}

uint64_t read_host_cntpct() {
#if defined(__aarch64__) && (defined(__GNUC__) || defined(__clang__))
    uint64_t v = 0;
    asm volatile("mrs %0, cntpct_el0" : "=r"(v));
    return v;
#else
    const auto now = std::chrono::steady_clock::now().time_since_epoch();
    return static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(now).count());
#endif
}

uint64_t read_host_cntfrq() {
#if defined(__aarch64__) && (defined(__GNUC__) || defined(__clang__))
    uint64_t v = 0;
    asm volatile("mrs %0, cntfrq_el0" : "=r"(v));
    return v ? v : kAppleTimebaseHz;
#else
    return 1000000000ull; // steady_clock nanoseconds = 1 GHz
#endif
}

DarwinTrapResult dispatch_darwin_trap(int64_t x16, const uint64_t args[6], A64NativeThreadState* slot) {
    DarwinTrapResult r{};
    if (slot) slot->darwin_syscalls += 1;

    // ARM64 Apple fast traps (x16 == 0x80000000..0x80000003).
    const uint64_t ux16 = static_cast<uint64_t>(x16);
    if (ux16 == 0x80000000ull) {
        // _thread_set_tsd_base(args[0]) -> updates guest_tpidrro_el0; ASM trampoline reloads HW TPIDR_EL0 on return!
        if (slot) slot->guest_tpidrro_el0 = args[0];
        r.x0 = 0;
        return r;
    }
    if (ux16 == 0x80000003ull) {
        // mach_absolute_time() fast trap -> 24 MHz scaled counter.
        const uint64_t freq = (slot && slot->host_cntfrq_hz) ? slot->host_cntfrq_hz : read_host_cntfrq();
        r.x0 = static_cast<int64_t>(scale_cntpct_to_24mhz(read_host_cntpct(), freq));
        return r;
    }

    // Negative x16: Mach traps.
    if (x16 < 0) {
        const uint64_t abs_nr = static_cast<uint64_t>(-x16);
        if (abs_nr < kMaxMachTraps && g_mach_traps[abs_nr]) {
            return g_mach_traps[abs_nr](x16, args, slot);
        }
        switch (x16) {
            case -27: // thread_self_trap
                r.x0 = 0x103;
                return r;
            case -28: // task_self_trap
                r.x0 = 0x203;
                return r;
            case -29: // host_self_trap
                r.x0 = 0x303;
                return r;
            case -89: // mach_timebase_info(numer=125, denom=3 -> 24 MHz ticks to ns: 1000/24 = 125/3)
                if (args[0] != 0) {
                    struct Timebase { uint32_t numer; uint32_t denom; };
                    Timebase tb{125u, 3u};
                    std::memcpy(reinterpret_cast<void*>(static_cast<uintptr_t>(args[0])), &tb, sizeof(tb));
                }
                r.x0 = 0;
                return r;
            default:
                r.x0 = -4; // KERN_INVALID_ARGUMENT / unimplemented Mach trap
                return r;
        }
    }

    // Positive x16: Darwin BSD syscalls.
    const uint64_t bsd_nr = static_cast<uint64_t>(x16);
    if (bsd_nr < kMaxBsdTraps && g_bsd_traps[bsd_nr]) {
        return g_bsd_traps[bsd_nr](x16, args, slot);
    }

    switch (bsd_nr) {
        case 20: // getpid
#if defined(__linux__)
            r.x0 = static_cast<int64_t>(::getpid());
#else
            r.x0 = 1000;
#endif
            return r;
        case 24: // getuid
#if defined(__linux__)
            r.x0 = static_cast<int64_t>(::getuid());
#else
            r.x0 = 501;
#endif
            return r;
        case 43: // getegid
#if defined(__linux__)
            r.x0 = static_cast<int64_t>(::getegid());
#else
            r.x0 = 20;
#endif
            return r;
        case 327: // issetugid
            r.x0 = 0;
            return r;
        case 372: // thread_selfid
#if defined(__linux__)
            r.x0 = static_cast<int64_t>(::syscall(SYS_gettid));
#else
            r.x0 = 1;
#endif
            return r;
        default:
            r.x0 = 78; // Darwin ENOSYS
            r.carry_err = true;
            return r;
    }
}

bool emulate_patched_brk(uint32_t insn, uint64_t regs[31], A64NativeThreadState* slot, uint64_t host_cntpct) {
    uint16_t imm = 0;
    if (!is_brk(insn, &imm)) return false;
    const uint16_t kind = imm & kBrkKindMask;
    const uint8_t rt = static_cast<uint8_t>(imm & kBrkRegMask);
    const uint64_t freq = (slot && slot->host_cntfrq_hz) ? slot->host_cntfrq_hz : read_host_cntfrq();

    auto write_reg = [&](uint64_t val) {
        if (rt < 31u) regs[rt] = val;
    };
    auto read_reg = [&]() -> uint64_t {
        return rt < 31u ? regs[rt] : 0ull;
    };

    switch (kind) {
        case kBrkMrsTpidrro:
            write_reg(slot ? slot->guest_tpidrro_el0 : 0ull);
            break;
        case kBrkMrsTpidrRead:
            write_reg(slot ? slot->guest_tpidr_el0 : 0ull);
            break;
        case kBrkMsrTpidrWrite:
            if (slot) slot->guest_tpidr_el0 = read_reg();
            break;
        case kBrkMrsCntpct:
        case kBrkMrsCntvct:
            write_reg(scale_cntpct_to_24mhz(host_cntpct, freq));
            break;
        case kBrkMrsCntfrq:
            write_reg(kAppleTimebaseHz);
            break;
        default:
            return false;
    }
    if (slot) slot->brk_emulations += 1;
    return true;
}

A64NativeThreadState* allocate_thread_slot(uint64_t guest_tpidrro_el0, uint64_t guest_tpidr_el0) {
    for (size_t i = 0; i < kMaxNativeThreads; ++i) {
        uint8_t expected = 0;
        if (g_slot_lock[i].compare_exchange_strong(expected, 1, std::memory_order_acq_rel)) {
            auto& s = g_a64native_threads[i];
            std::memset(&s, 0, sizeof(s));
            s.guest_tpidrro_el0 = guest_tpidrro_el0;
            s.guest_tpidr_el0 = guest_tpidr_el0;
            s.host_cntfrq_hz = read_host_cntfrq();
            s.sud_selector = kSudAllow;
            s.in_guest = 0;
            s.active = 1;
            return &s;
        }
    }
    return nullptr;
}

void release_thread_slot(A64NativeThreadState* slot) {
    if (!slot) return;
    const ptrdiff_t idx = slot - g_a64native_threads;
    if (idx < 0 || static_cast<size_t>(idx) >= kMaxNativeThreads) return;
    slot->active = 0;
    slot->in_guest = 0;
    slot->sud_selector = kSudAllow;
    g_slot_lock[static_cast<size_t>(idx)].store(0, std::memory_order_release);
}

int install_sud_and_signal_handlers(uintptr_t allow_start, size_t allow_len, A64NativeThreadState* slot) {
#if defined(__aarch64__) && defined(__linux__)
    if (!slot) return -EINVAL;
    // Automatically resolve the `[vdso]` range when caller passes (0, 0) so `__kernel_rt_sigreturn`
    // inside vDSO always bypasses PR_SET_SYSCALL_USER_DISPATCH cleanly!
    if (allow_start == 0 && allow_len == 0) {
        if (FILE* fp = std::fopen("/proc/self/maps", "r")) {
            char line[512];
            while (std::fgets(line, sizeof(line), fp)) {
                if (std::strstr(line, "[vdso]")) {
                    unsigned long lo = 0, hi = 0;
                    if (std::sscanf(line, "%lx-%lx", &lo, &hi) == 2 && hi > lo) {
                        allow_start = static_cast<uintptr_t>(lo);
                        allow_len = static_cast<size_t>(hi - lo);
                    }
                    break;
                }
            }
            std::fclose(fp);
        }
        if (allow_start == 0) {
            const unsigned long ehdr = ::getauxval(AT_SYSINFO_EHDR);
            if (ehdr != 0) {
                allow_start = static_cast<uintptr_t>(ehdr);
                allow_len = 65536u;
            }
        }
    }

    struct sigaction sa_sys{};
    sa_sys.sa_flags = SA_SIGINFO | SA_NODEFER;
    sa_sys.sa_sigaction = reinterpret_cast<void (*)(int, siginfo_t*, void*)>(&a64native_sigsys_entry);
    sigemptyset(&sa_sys.sa_mask);
    if (::sigaction(SIGSYS, &sa_sys, nullptr) != 0) return -errno;

    struct sigaction sa_trap{};
    sa_trap.sa_flags = SA_SIGINFO | SA_NODEFER;
    sa_trap.sa_sigaction = reinterpret_cast<void (*)(int, siginfo_t*, void*)>(&a64native_sigtrap_entry);
    sigemptyset(&sa_trap.sa_mask);
    if (::sigaction(SIGTRAP, &sa_trap, nullptr) != 0) return -errno;

    slot->sud_selector = kSudAllow;
    const long rc = ::prctl(kPrSetSyscallUserDispatch, kPrSysDispatchOn, allow_start, allow_len,
                            const_cast<uint8_t*>(&slot->sud_selector));
    if (rc != 0) return -errno;
    return 0;
#else
    (void)allow_start;
    (void)allow_len;
    (void)slot;
    return -38; // ENOSYS outside Linux aarch64
#endif
}

int disable_sud_for_current_thread() {
#if defined(__aarch64__) && defined(__linux__)
    const long rc = ::prctl(kPrSetSyscallUserDispatch, kPrSysDispatchOff, 0ul, 0ul, 0ul);
    return rc == 0 ? 0 : -errno;
#else
    return 0;
#endif
}

} // namespace a64native

#if defined(__aarch64__) && defined(__linux__)
namespace {

// Execute Darling `svc #0xfffe` x86-64 Linux syscall on native aarch64 Linux host.
int64_t execute_darling_x86_64_syscall(int64_t x86_nr, const uint64_t a[6], a64native::A64NativeThreadState* slot) {
    if (slot) slot->darling_syscalls += 1;
    // Compatibility shims for x86-64 syscalls removed on aarch64 generic ABI.
    if (x86_nr == 2) { // open(path, flags, mode) -> openat(AT_FDCWD, path, flags, mode)
        long r = ::syscall(SYS_openat, AT_FDCWD, a[0], a[1], a[2]);
        return r < 0 ? -static_cast<int64_t>(errno) : static_cast<int64_t>(r);
    }
    if (x86_nr == 232) { // epoll_wait(epfd, events, max, timeout) -> epoll_pwait(..., NULL, 0)
        long r = ::syscall(SYS_epoll_pwait, a[0], a[1], a[2], a[3], nullptr, 0);
        return r < 0 ? -static_cast<int64_t>(errno) : static_cast<int64_t>(r);
    }
    const int64_t a64_nr = a64native::translate_x86_64_to_aarch64_syscall(x86_nr);
    if (a64_nr < 0) return -ENOSYS;
    long r = ::syscall(a64_nr, a[0], a[1], a[2], a[3], a[4], a[5]);
    return r < 0 ? -static_cast<int64_t>(errno) : static_cast<int64_t>(r);
}

} // namespace
#endif

extern "C" void a64native_sigsys_c_handler(int sig, void* siginfo_ptr, void* ucontext_ptr,
                                           a64native::A64NativeThreadState* slot) {
    (void)sig;
    (void)siginfo_ptr;
#if defined(__aarch64__) && defined(__linux__)
    auto* uc = static_cast<ucontext_t*>(ucontext_ptr);
    if (!uc) return;
    if (slot) slot->sud_traps += 1;

    // On aarch64, PC points to the instruction AFTER `svc #imm`, and kernel SUD ignores `svc #imm`
    // (always passing x8 as si_syscall). We MUST decode *(uint32_t*)(pc - 4) to tell Darwin `svc #0x80`
    // apart from Darling `svc #0xfffe`!
    const uintptr_t svc_pc = static_cast<uintptr_t>(uc->uc_mcontext.pc) - 4u;
    const uint32_t insn = *reinterpret_cast<const uint32_t*>(svc_pc);

    uint64_t args[6] = {
        uc->uc_mcontext.regs[0], uc->uc_mcontext.regs[1], uc->uc_mcontext.regs[2],
        uc->uc_mcontext.regs[3], uc->uc_mcontext.regs[4], uc->uc_mcontext.regs[5],
    };

    if (insn == a64native::kSvcDarwin0x80) {
        const int64_t x16 = static_cast<int64_t>(uc->uc_mcontext.regs[16]);
        const auto res = a64native::dispatch_darwin_trap(x16, args, slot);
        uc->uc_mcontext.regs[0] = static_cast<uint64_t>(res.x0);
        uc->uc_mcontext.regs[1] = static_cast<uint64_t>(res.x1);
        constexpr uint64_t kPstateCarry = 1ull << 29;
        if (res.carry_err) uc->uc_mcontext.pstate |= kPstateCarry;
        else uc->uc_mcontext.pstate &= ~kPstateCarry;
        return;
    }

    if (insn == a64native::kSvcDarling0xFFFE) {
        const int64_t x86_nr = static_cast<int64_t>(uc->uc_mcontext.regs[8]);
        uc->uc_mcontext.regs[0] = static_cast<uint64_t>(execute_darling_x86_64_syscall(x86_nr, args, slot));
        return;
    }

    // Native Linux aarch64 `svc #0` originating inside guest range: forward directly on host.
    const long nr = static_cast<long>(uc->uc_mcontext.regs[8]);
    const long r = ::syscall(nr, args[0], args[1], args[2], args[3], args[4], args[5]);
    uc->uc_mcontext.regs[0] = static_cast<uint64_t>(r < 0 ? -errno : r);
#else
    (void)ucontext_ptr;
    (void)slot;
#endif
}

extern "C" void a64native_sigtrap_c_handler(int sig, void* siginfo_ptr, void* ucontext_ptr,
                                            a64native::A64NativeThreadState* slot) {
    (void)sig;
    (void)siginfo_ptr;
#if defined(__aarch64__) && defined(__linux__)
    auto* uc = static_cast<ucontext_t*>(ucontext_ptr);
    if (!uc) return;
    const uintptr_t pc = static_cast<uintptr_t>(uc->uc_mcontext.pc);
    const uint32_t insn = *reinterpret_cast<const uint32_t*>(pc);
    uint64_t regs[31];
    std::memcpy(regs, uc->uc_mcontext.regs, sizeof(regs));
    if (a64native::emulate_patched_brk(insn, regs, slot, a64native::read_host_cntpct())) {
        std::memcpy(uc->uc_mcontext.regs, regs, sizeof(regs));
        uc->uc_mcontext.pc += 4u;
    }
#else
    (void)ucontext_ptr;
    (void)slot;
#endif
}
