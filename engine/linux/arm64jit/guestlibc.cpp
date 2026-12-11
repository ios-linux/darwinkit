// Speed 6: arm64 versions of the hottest pure libsystem_platform exports, run as guest code under the JIT instead of
// an svc to Darling's x86 libsystem. An svc round trip costs ~40-60 ns (leaves the JIT's run loop, X86SIM_A64_SVCBENCH);
// these take ~10-15 ns for typical short strings. memmove/bzero hand sizes >= 256 bytes to the native function
// (the `svc #0` in their code is patched to that thunk). Preferences calls these ~50M times in a Settings open.
// Sources: tests/arm64/guestlibc/*.s (llvm-mc -triple=aarch64). X86SIM_A64_GUEST_LIBC=0 keeps every one native;
// X86SIM_A64_GUESTLIB_TEST=1 runs a randomized comparison against glibc and exits.
#include "a64.h"
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <sys/mman.h>

namespace a64 {

static const uint32_t kMemmove[] = {
    0xf104005fu, 0x54000422u, 0xaa0003e3u, 0xb40003c2u, 0xeb01007fu, 0x54000229u, 0x8b020024u, 0xeb04007fu,
    0x540001c2u, 0x8b020021u, 0x8b020063u, 0xf100205fu, 0x540000a3u, 0xf85f8c25u, 0xf81f8c65u, 0xd1002042u,
    0x17fffffbu, 0xb4000202u, 0x385ffc25u, 0x381ffc65u, 0xd1000442u, 0x17fffffcu, 0xf100205fu, 0x540000a3u,
    0xf8408425u, 0xf8008465u, 0xd1002042u, 0x17fffffbu, 0xb40000a2u, 0x38401425u, 0x38001465u, 0xd1000442u,
    0x17fffffcu, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u,
};
static const uint32_t kBzero[] = {
    0xf104003fu, 0x54000182u, 0xaa0003e3u, 0xf100203fu, 0x54000083u, 0xf800847fu, 0xd1002021u, 0x17fffffcu,
    0xb4000081u, 0x3800147fu, 0xd1000421u, 0x17fffffdu, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u,
};
static const uint32_t kStrcmp[] = {
    0xb200c3e6u, 0xb201c3e7u, 0x92402c04u, 0xf13fe09fu, 0x54000308u, 0x92402c24u, 0xf13fe09fu, 0x540002a8u,
    0xf9400002u, 0xf9400023u, 0xcb060044u, 0x8a220084u, 0x8a070084u, 0xca030045u, 0xaa0400a5u, 0xb5000085u,
    0x91002000u, 0x91002021u, 0x17fffff0u, 0xdac000a5u, 0xdac010a5u, 0x927d08a5u, 0x9ac52442u, 0x9ac52463u,
    0x12001c42u, 0x12001c63u, 0x4b030040u, 0xd65f03c0u, 0x38401402u, 0x38401423u, 0x7100045fu, 0x7a432040u,
    0x54fffc40u, 0x4b030040u, 0xd65f03c0u,
};
static const uint32_t kMemcmp[] = {
    0xf100205fu, 0x54000263u, 0xf9400004u, 0xf9400025u, 0xeb05009fu, 0x540000a1u, 0x91002000u, 0x91002021u,
    0xd1002042u, 0x17fffff7u, 0xca050086u, 0xdac000c6u, 0xdac010c6u, 0x927d08c6u, 0x9ac62484u, 0x9ac624a5u,
    0x12001c84u, 0x12001ca5u, 0x4b050080u, 0xd65f03c0u, 0xb4000102u, 0x38401404u, 0x38401425u, 0xd1000442u,
    0x6b05009fu, 0x54ffff60u, 0x4b050080u, 0xd65f03c0u, 0x52800000u, 0xd65f03c0u,
};
static const uint32_t kStrlen[] = {
    0xaa0003e1u, 0xf240083fu, 0x540000a0u, 0x39400022u, 0x340001c2u, 0x91000421u, 0x17fffffbu, 0xb200c3e4u,
    0xf9400022u, 0xcb040043u, 0x8a220063u, 0xf201c063u, 0x54000061u, 0x91002021u, 0x17fffffau, 0xdac00063u,
    0xdac01063u, 0x8b430c21u, 0xcb000020u, 0xd65f03c0u,
};

// Perf 15: the next hottest platform calls of a cold Settings launch (strncmp ~820K, memchr ~210K, strchr ~210K;
// strnlen) as byte loops (memchr scans 64 bytes, then hands the rest to the native function), and os_unfair_lock's uncontended paths
// (~2M lock/unlock calls): one exclusive pair on the lock word with the owner value libplatform uses (TSD slot 3, the
// thread's mach port, shared by the guest and native TSD); contention, waiters or a foreign owner go native (svc #0).
// Sources: tests/arm64/guestlibc/{strncmp,memchr,strchr,strnlen,unfair_lock,unfair_unlock}.s.
// X86SIM_A64_GUEST_LOCKS=0 keeps the lock functions native.
static const uint32_t kStrncmp[] = {0xb4000102u, 0x38401403u, 0x38401424u, 0x6b040065u, 0x540000c1u, 0x34000063u,
                                    0xf1000442u, 0x54ffff41u, 0x52800000u, 0xd65f03c0u, 0x2a0503e0u, 0xd65f03c0u};
static const uint32_t kMemchr[] = {0x12001c21u, 0xb4000182u, 0xd2800804u, 0x39400003u, 0x6b01007fu, 0x54000120u, 0x91000400u, 0xf1000442u, 0x540000a0u, 0xf1000484u, 0x54ffff21u, 0xd4000001u, 0xd65f03c0u, 0xd2800000u, 0xd65f03c0u};
static const uint32_t kStrchr[] = {0x12001c21u, 0x39400003u, 0x6b01007fu, 0x540000a0u, 0x34000063u,
                                   0x91000400u, 0x17fffffbu, 0xd2800000u, 0xd65f03c0u};
static const uint32_t kStrnlen[] = {0xaa0003e2u, 0xb40000c1u, 0x39400043u, 0x34000083u, 0x91000442u,
                                    0xf1000421u, 0x54ffff81u, 0xcb000040u, 0xd65f03c0u};
static const uint32_t kUnfairLock[] = {0xd53bd068u, 0xb9401909u, 0x885ffc0au, 0x3500008au, 0x880b7c09u,
                                       0x35ffffabu, 0xd65f03c0u, 0xd5033f5fu, 0xd4000001u, 0xd65f03c0u};
static const uint32_t kUnfairUnlock[] = {0xd53bd068u, 0xb9401909u, 0x885f7c0au, 0x6b09015fu, 0x54000081u, 0x880bfc1fu,
                                         0x35ffff8bu, 0xd65f03c0u, 0xd5033f5fu, 0xd4000001u, 0xd65f03c0u};

// Perf 18: libpthread's QoS encode/decode (SpringBoard ~280K calls), pure arithmetic as in Darling's libpthread qos.c
// (sources tests/arm64/guestlibc/qos_{encode,decode}.s; GUESTLIB_TEST compares them with the native functions).
static const uint32_t kQosEncode[] = {0x92681c48u, 0x528000c9u, 0x7100841fu, 0x54000220u, 0x528000a9u, 0x7100641fu, 0x540001c0u, 0x52800089u, 0x7100541fu, 0x54000160u, 0x52800069u, 0x7100441fu, 0x54000100u, 0x52800049u, 0x7100241fu, 0x540000a0u, 0x52800029u, 0x7100141fu, 0x54000040u, 0x14000008u, 0x11001d2au, 0x5280002bu, 0x1aca216bu, 0xaa0b0108u, 0x5100042cu, 0x12001d8cu, 0xaa0c0108u, 0xaa0803e0u, 0xd65f03c0u};
static const uint32_t kQosDecode[] = {0x52800009u, 0x5280000au, 0x52a4400eu, 0xea0e001fu, 0x54000161u, 0xf2721c1fu, 0x54000121u, 0xf278141fu, 0x540000e0u, 0x5308540bu, 0x5ac0016bu, 0x5ac0116bu, 0x11000569u, 0x13001c0au, 0x1100054au, 0xb4000062u, 0x92681c0cu, 0xf900004cu, 0xb4000041u, 0xb900002au, 0x71001d3fu, 0x54000082u, 0x100000adu, 0x386969a0u, 0xd65f03c0u, 0x52800000u, 0xd65f03c0u, 0x11090500u, 0x00211915u};

// Perf 18: os_unfair_recursive_lock lock/unlock (SpringBoard ~228K calls), as Darling's libplatform lock.c
// (sources tests/arm64/guestlibc/rec_{lock,unlock}.s); X86SIM_A64_GUEST_LOCKS=0 keeps them native too.
static const uint32_t kRecLock[] = {0xd53bd068u, 0xb9401909u, 0x885ffc0au, 0x3500008au, 0x880b7c09u, 0x35ffffabu, 0xd65f03c0u, 0xd5033f5fu, 0x3200014cu, 0x6b09019fu, 0x540000a1u, 0xb940040du, 0x110005adu, 0xb900040du, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u};
static const uint32_t kRecUnlock[] = {0xd53bd068u, 0xb9401909u, 0xb940040du, 0x3400010du, 0xb940000au, 0x3200014cu, 0x6b09019fu, 0x54000161u, 0x510005adu, 0xb900040du, 0xd65f03c0u, 0x885f7c0au, 0x6b09015fu, 0x54000081u, 0x880bfc1fu, 0x35ffff8bu, 0xd65f03c0u, 0xd5033f5fu, 0xd4000001u, 0xd65f03c0u};
// PR #73: os_unfair_recursive_lock_tryunlock4objc (86K+ SVC calls from _objc_sync_exit_kind):
// same uncontended fast path as kRecUnlock returning w0=1; waiters or non-owner go native (svc #0).
static const uint32_t kRecTryUnlock4Objc[] = {
    0xd53bd068u, 0xb9401909u, 0xb940040du, 0x3400012du, 0xb940000au, 0x3200014cu, 0x6b09019fu, 0x540001a1u,
    0x510005adu, 0xb900040du, 0x52800020u, 0xd65f03c0u, 0x885f7c0au, 0x6b09015fu, 0x540000a1u, 0x880bfc1fu,
    0x35ffff8bu, 0x52800020u, 0xd65f03c0u, 0xd5033f5fu, 0xd4000001u, 0xd65f03c0u,
};

// Perf 22: calls a SwiftUI navigation in Settings made natively ~10-35K times each: kdebug_trace/kdebug_is_enabled
// (tracing is never on: 0), os_unfair_lock_assert_owner (owned: return), pthread_main_np (guest TSD slot 766 flag)
// (sources tests/arm64/guestlibc/{kdebug_zero,assert_owner,main_np}.s)
static const uint32_t kKdebugZero[] = {0x52800000u, 0xd65f03c0u
};
static const uint32_t kAssertOwner[] = {0xd53bd068u, 0xb9401909u, 0xb940000au, 0x3200014au, 0x6b09015fu, 0x54000041u, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u
};
static const uint32_t kMainNp[] = {0xd53bd068u, 0xf94bf909u, 0xb4000089u, 0xf100053fu, 0x1a9f17e0u, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u
};
// PR #74: voucher_mach_msg fast paths (45,227 SVC calls in Qualification L3; VOUCHER_MACH_MSG_STATE_UNCHANGED = ~0ul).
// _voucher_mach_msg_revert(state): cmn x0, #1; b.ne 9f; ret; 9: svc #0; ret
static const uint32_t kVoucherRevert[] = {
    0xb100041fu, 0x54000041u, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u,
};
// _voucher_mach_msg_adopt(msg): ldr w8, [x0]; tst w8, #0x1f0000; b.ne 9f; mov x0, #-1; ret; 9: svc #0; ret
static const uint32_t kVoucherAdopt[] = {
    0xb9400008u, 0x7210111fu, 0x54000061u, 0x92800000u, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u,
};
// _voucher_mach_msg_clear(msg): ldr w8, [x0]; tst w8, #0x1f0000; b.ne 9f; ret; 9: svc #0; ret
static const uint32_t kVoucherClear[] = {
    0xb9400008u, 0x7210111fu, 0x54000041u, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u,
};
// Inv 160: _mach_msg_destroy(msg): fast no-op when msg == NULL or (!COMPLEX && remote==0 && local==0 && voucher==0).
// Leaves x0 intact and falls through to native mach_msg_destroy (`svc #slow; ret`) on any complex body or valid port.
//   cbz x0, +8; ldr w8, [x0]; tbnz w8, #31, +7; ldp w9, w10, [x0, #8]; ldr w11, [x0, #16];
//   orr w9, w9, w10; orr w9, w9, w11; cbnz w9, +2; ret; svc #0; ret
static const uint32_t kMachMsgDestroy[] = {
    0xb4000100u, 0xb9400008u, 0x37f800e8u, 0x29412809u, 0xb940100bu,
    0x2a0a0129u, 0x2a0b0129u, 0x35000049u, 0xd65f03c0u, 0xd4000001u, 0xd65f03c0u,
};
// Inv 160: _pthread_equal(a, b): cmp x0, x1; cset w0, eq; ret
static const uint32_t kPthreadEqual[] = {
    0xeb01001fu, 0x1a9f17e0u, 0xd65f03c0u,
};
// Inv 162: _mach_timebase_info(_trap)(info): when timebase_apple() is on, write {125, 3} and return KERN_SUCCESS (0).
// Matches handlers.cpp h_tb_info 1:1 without CallSVC or +0x4 dispatcher re-entry.
//   cbz x0, +16; mov w8, #125; mov w9, #3; stp w8, w9, [x0]; mov w0, #0; ret
static const uint32_t kMachTimebaseInfo[] = {
    0xb4000080u, 0x52800fa8u, 0x52800069u, 0x29002408u, 0x52800000u, 0xd65f03c0u,
};
// Inv 165: _mach_msg_priority_encode(override_qos, qos, relpri): branchless 15-insn guest stub
// matching Darling XNU osfmk/mach/message.h:235-280 (MACH_MSG_QOS_LAST = 6) 1:1 with zero CallSVC.
//   and w8, w0, #0xff; and w9, w1, #0xff; sub w10, w9, #1; cmp w10, #5;
//   sub w11, w2, #1; and w11, w11, #0xff; lsl w12, w9, #16; orr w12, w12, w11, lsl #8;
//   csel w0, w12, wzr, ls; sub w10, w8, #1; cmp w10, #5; lsl w11, w8, #20;
//   csel w11, w11, wzr, ls; orr w0, w0, w11; ret
static const uint32_t kMachMsgPriorityEncode[] = {
    0x12001c08u, 0x12001c29u, 0x5100052au, 0x7100155fu,
    0x5100044bu, 0x12001d6bu, 0x53103d2cu, 0x2a0b218cu,
    0x1a9f9180u, 0x5100050au, 0x7100155fu, 0x530c2d0bu,
    0x1a9f916bu, 0x2a0b0000u, 0xd65f03c0u,
};
// PR #79: 3-word [nop, svc #0, ret] stubs for inline x86-64 pthread_mutex fast paths in dynarmic.
// dynarmic covers [entry, entry+3] and falls back untouched to entry+4 (`svc #slow; ret`).
static const uint32_t kPthreadMutexStub[] = {0xd503201fu, 0xd4000001u, 0xd65f03c0u};

struct GuestFn { const char *name; const uint32_t *code; size_t n; };
static const GuestFn kFns[] = {
    {"__platform_memmove", kMemmove, sizeof kMemmove / 4}, {"__platform_memcpy", kMemmove, sizeof kMemmove / 4},
    {"__platform_bzero", kBzero, sizeof kBzero / 4},       {"__platform_strcmp", kStrcmp, sizeof kStrcmp / 4},
    {"__platform_memcmp", kMemcmp, sizeof kMemcmp / 4},     {"__platform_strlen", kStrlen, sizeof kStrlen / 4},
    {"__platform_strncmp", kStrncmp, sizeof kStrncmp / 4}, {"__platform_memchr", kMemchr, sizeof kMemchr / 4},
    {"__platform_strchr", kStrchr, sizeof kStrchr / 4},     {"__platform_strnlen", kStrnlen, sizeof kStrnlen / 4},
    {"_os_unfair_lock_lock", kUnfairLock, sizeof kUnfairLock / 4},
    {"_os_unfair_lock_lock_with_options", kUnfairLock, sizeof kUnfairLock / 4},
    {"_os_unfair_lock_trylock", kPthreadMutexStub, sizeof kPthreadMutexStub / 4},
    {"_os_unfair_lock_unlock", kUnfairUnlock, sizeof kUnfairUnlock / 4},
    {"__pthread_qos_class_encode", kQosEncode, sizeof kQosEncode / 4},
    {"__pthread_qos_class_decode", kQosDecode, sizeof kQosDecode / 4},
    {"_os_unfair_recursive_lock_lock_with_options", kRecLock, sizeof kRecLock / 4},
    {"_os_unfair_recursive_lock_trylock", kPthreadMutexStub, sizeof kPthreadMutexStub / 4},
    {"_os_unfair_recursive_lock_unlock", kRecUnlock, sizeof kRecUnlock / 4},
    {"_os_unfair_recursive_lock_tryunlock4objc", kRecTryUnlock4Objc, sizeof kRecTryUnlock4Objc / 4},
    {"_kdebug_trace", kKdebugZero, sizeof kKdebugZero / 4},
    {"_kdebug_is_enabled", kKdebugZero, sizeof kKdebugZero / 4},
    {"_os_unfair_lock_assert_owner", kAssertOwner, sizeof kAssertOwner / 4},
    {"_pthread_main_np", kMainNp, sizeof kMainNp / 4},
    {"_voucher_mach_msg_revert", kVoucherRevert, sizeof kVoucherRevert / 4},
    {"_voucher_mach_msg_adopt", kVoucherAdopt, sizeof kVoucherAdopt / 4},
    {"_voucher_mach_msg_clear", kVoucherClear, sizeof kVoucherClear / 4},
    {"_voucher_mach_msg_set", kKdebugZero, sizeof kKdebugZero / 4},
    {"_mach_msg_destroy", kMachMsgDestroy, sizeof kMachMsgDestroy / 4},
    {"_pthread_equal", kPthreadEqual, sizeof kPthreadEqual / 4},
    {"_mach_timebase_info", kMachTimebaseInfo, sizeof kMachTimebaseInfo / 4},
    {"_mach_timebase_info_trap", kMachTimebaseInfo, sizeof kMachTimebaseInfo / 4},
    {"_mach_msg_priority_encode", kMachMsgPriorityEncode, sizeof kMachMsgPriorityEncode / 4},
    {"_pthread_mutex_lock", kPthreadMutexStub, sizeof kPthreadMutexStub / 4},
    {"_pthread_mutex_unlock", kPthreadMutexStub, sizeof kPthreadMutexStub / 4},
    {"_pthread_mutex_trylock", kPthreadMutexStub, sizeof kPthreadMutexStub / 4},
    {"__platform_memset", kPthreadMutexStub, sizeof kPthreadMutexStub / 4},
};

static const GuestFn *find(const std::string &n) {
    static const bool on = !(getenv("X86SIM_A64_GUEST_LIBC") && atoi(getenv("X86SIM_A64_GUEST_LIBC")) == 0);
    if (!on) return nullptr;
    static const bool locks = !(getenv("X86SIM_A64_GUEST_LOCKS") && atoi(getenv("X86SIM_A64_GUEST_LOCKS")) == 0);
    if (!locks && (n.rfind("_os_unfair_", 0) == 0 || n.rfind("_pthread_mutex_", 0) == 0)) return nullptr;
    if (!timebase_apple() && (n == "_mach_timebase_info" || n == "_mach_timebase_info_trap")) return nullptr;
    for (const auto &f : kFns) if (n == f.name) return &f;
    return nullptr;
}

bool is_guest_libc_export(const std::string &n) { return find(n) != nullptr; }

// Copies the function to o (<= 64 words); `svc #0` becomes `svc #slow` (the native function's thunk).
size_t emit_guest_libc(const std::string &n, uint32_t *o, u32 slow) {
    const GuestFn *f = find(n);
    for (size_t i = 0; i < f->n; i++) o[i] = f->code[i] == 0xd4000001u ? 0xd4000001u | slow << 5 : f->code[i];
    return f->n;
}

// X86SIM_A64_SVCBENCH=n: time n calls of strlen through its svc thunk and as guest code, then exit.
// X86SIM_A64_GUESTLIB_TEST=1: compare each guest function with glibc on random inputs, then exit.
void svc_bench(GuestThread &t) {
    const char *e = getenv("X86SIM_A64_SVCBENCH");
    const bool test = getenv("X86SIM_A64_GUESTLIB_TEST") != nullptr;
    if (!e && !test) return;
    // bench(fn, arg, n): call fn(arg) n times
    static const uint32_t kLoop[] = {0xa9be53f3u, 0xa9017bf5u, 0xaa0003f3u, 0xaa0103f4u, 0xaa0203f5u, 0xaa1403e0u,
                                     0xd63f0260u, 0xf10006b5u, 0x54ffffa1u, 0xa9417bf5u, 0xa8c253f3u, 0xd65f03c0u};
    auto *page = (uint32_t *)mmap(nullptr, 0x10000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memcpy(page, kLoop, sizeof kLoop);
    u64 at[16]{};
    for (size_t k = 0; k < 15; k++) {
        const void *nat = dsym(kFns[k].name + 1);
        at[k] = (u64)(page + 64 * (k + 1));
        emit_guest_libc(kFns[k].name, page + 64 * (k + 1), nat ? add_thunk(kFns[k].name, h_generic, nat) : 0);
    }
    if (e) {
        const u64 n = strtoull(e, nullptr, 0);
        static const char str[] = "com.apple.springboard.preferences";  // 33 bytes
        u64 svc = 0;
        for (u32 i = 0, m = thunk_count(); i < m && !svc; i++) if (g_thunks[i].name == "__platform_strlen") svc = stub_code(i);
        for (u64 fn : {svc, at[5], svc, at[5]}) {
            timespec a, b;
            clock_gettime(CLOCK_MONOTONIC, &a);
            u64 args[3] = {fn, (u64)str, n};
            t.call((u64)page, args, 3);
            clock_gettime(CLOCK_MONOTONIC, &b);
            fprintf(stderr, "svcbench: %s strlen %.1f ns/call\n", fn == svc ? "svc" : "guest",
                    ((b.tv_sec - a.tv_sec) * 1e9 + (b.tv_nsec - a.tv_nsec)) / (double)n);
        }
    }
    if (test) {
        srandom(1);
        auto *buf = (unsigned char *)mmap(nullptr, 0x10000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        auto *ref = (unsigned char *)malloc(0x10000);
        int bad = 0, runs = 0;
        auto sgn = [](long v) { return v < 0 ? -1 : v > 0; };
        for (int it = 0; it < 20000; it++) {
            for (int i = 0; i < 0x10000; i++) buf[i] = (unsigned char)(random() % 4 ? 'a' + random() % 3 : 0);
            // strings end near page ends too (page-crossing guard)
            const u64 a = random() % 2 ? 0x1000 - 1 - random() % 24 : random() % 0xf000, b = random() % 2 ? 0x2000 - 1 - random() % 24 : random() % 0xf000;
            buf[0xffff] = 0;
            const size_t n = random() % 4 ? random() % 40 : random() % 600;
            runs++;
            {  // strlen
                u64 r = t.call(at[5], (u64[]){(u64)(buf + a)}, 1).rax;
                if (r != strlen((char *)buf + a)) { bad++; fprintf(stderr, "strlen mismatch at %#lx\n", (unsigned long)a); }
            }
            {  // strcmp: make b a near copy of a sometimes
                if (random() % 2) { size_t l = strlen((char *)buf + a); if (b + l + 1 < 0xffff && (b > a + l || b + l < a)) { memcpy(buf + b, buf + a, l + 1); if (l && random() % 2) buf[b + random() % l] ^= 1; } }
                long r = (int)t.call(at[3], (u64[]){(u64)(buf + a), (u64)(buf + b)}, 2).rax;
                if (sgn(r) != sgn(strcmp((char *)buf + a, (char *)buf + b))) { bad++; fprintf(stderr, "strcmp mismatch %#lx %#lx\n", (unsigned long)a, (unsigned long)b); }
            }
            if (a + n < 0x10000 && b + n < 0x10000) {  // memcmp
                long r = (int)t.call(at[4], (u64[]){(u64)(buf + a), (u64)(buf + b), n}, 3).rax;
                if (sgn(r) != sgn(memcmp(buf + a, buf + b, n))) { bad++; fprintf(stderr, "memcmp mismatch %#lx %#lx %zu\n", (unsigned long)a, (unsigned long)b, n); }
                // memmove (overlapping both ways) against glibc on a copy
                memcpy(ref, buf, 0x10000);
                memmove(ref + b, ref + a, n);
                u64 r2 = t.call(at[0], (u64[]){(u64)(buf + b), (u64)(buf + a), n}, 3).rax;
                if (r2 != (u64)(buf + b) || memcmp(ref, buf, 0x10000)) { bad++; fprintf(stderr, "memmove mismatch %#lx %#lx %zu\n", (unsigned long)b, (unsigned long)a, n); }
                memset(ref + a, 0, n);
                t.call(at[2], (u64[]){(u64)(buf + a), n}, 2);
                if (memcmp(ref, buf, 0x10000)) { bad++; fprintf(stderr, "bzero mismatch %#lx %zu\n", (unsigned long)a, n); }
            }
            {  // Perf 15: strncmp, memchr, strchr, strnlen
                const size_t m = random() % 48;
                long r = (int)t.call(at[6], (u64[]){(u64)(buf + a), (u64)(buf + b), m}, 3).rax;
                if (sgn(r) != sgn(strncmp((char *)buf + a, (char *)buf + b, m))) { bad++; fprintf(stderr, "strncmp mismatch %#lx %#lx %zu\n", (unsigned long)a, (unsigned long)b, m); }
                const int c = random() % 2 ? 'a' + random() % 3 : 0;
                if (a + n < 0x10000) {
                    u64 r2 = t.call(at[7], (u64[]){(u64)(buf + a), (u64)c, n}, 3).rax;
                    if (r2 != (u64)memchr(buf + a, c, n)) { bad++; fprintf(stderr, "memchr mismatch %#lx %d %zu\n", (unsigned long)a, c, n); }
                }
                u64 r3 = t.call(at[8], (u64[]){(u64)(buf + a), (u64)c}, 2).rax;
                if (r3 != (u64)strchr((char *)buf + a, c)) { bad++; fprintf(stderr, "strchr mismatch %#lx %d\n", (unsigned long)a, c); }
                u64 r4 = t.call(at[9], (u64[]){(u64)(buf + a), m}, 2).rax;
                if (r4 != strnlen((char *)buf + a, m)) { bad++; fprintf(stderr, "strnlen mismatch %#lx %zu\n", (unsigned long)a, m); }
            }
            {  // Perf 18: QoS encode/decode against Darling's native functions
                static auto *nenc = (u64 (*)(u32, int, u64))dsym("_pthread_qos_class_encode");
                static auto *ndec = (u32 (*)(u64, int *, u64 *))dsym("_pthread_qos_class_decode");
                static const u32 qcs[] = {0, 5, 9, 0x11, 0x15, 0x19, 0x21, 7, 0x40};
                const u32 qc = qcs[random() % 9];
                const int rel = (int)(random() % 24) - 20;
                const u64 fl = ((u64)random() << 32) ^ (u64)random();
                if (nenc) {
                    const u64 g = t.call(at[13], (u64[]){qc, (u64)(u32)rel, fl}, 3).rax, n = nenc(qc, rel, fl);
                    if (g != n) { bad++; fprintf(stderr, "qos_encode mismatch qc %#x rel %d flags %#lx: %#lx vs %#lx\n", qc, rel, (unsigned long)fl, (unsigned long)g, (unsigned long)n); }
                }
                if (ndec) {
                    u64 pp = random() % 2 ? (nenc ? nenc(qc, rel, fl) : 0) : (((u64)random() << 32) ^ (u64)random());
                    if (random() % 2) pp &= 0xffffffffull;
                    int gr = -99, nr = -99; u64 gf = 1, nf = 1;
                    const u32 g = (u32)t.call(at[14], (u64[]){pp, (u64)&gr, (u64)&gf}, 3).rax, n = ndec(pp, &nr, &nf);
                    if (g != n || gr != nr || gf != nf) { bad++; fprintf(stderr, "qos_decode mismatch pp %#lx: %#x/%d/%#lx vs %#x/%d/%#lx\n", (unsigned long)pp, g, gr, (unsigned long)gf, n, nr, (unsigned long)nf); }
                }
            }
            if (bad > 10) break;
        }
        fprintf(stderr, "guestlib test: %d iterations, %d mismatches (qos natives %s)\n", runs, bad,
                dsym("_pthread_qos_class_encode") && dsym("_pthread_qos_class_decode") ? "compared" : "NOT FOUND");
    }
    exit(0);
}

}  // namespace a64
