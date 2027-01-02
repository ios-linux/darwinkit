// Wave T (E3 / FEAT-T-A64): Deterministic unit test suite for a64native codec, dyld scanner/patcher,
// x86-64->aarch64 syscall LUT, Darwin trap dispatcher, 24 MHz cntpct scaling, and live aarch64 SUD+ASM trampoline.
#include "a64_insn_codec.h"
#include "dyld_cache_scanner.h"
#include "sud_trampoline.h"

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);          \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

#if defined(__aarch64__) && defined(__linux__)
#include <sys/mman.h>
#include <unistd.h>
#endif

static void test_insn_codec_and_patching() {
    using namespace a64native;
    CHECK(encode_mrs_tpidrro_el0(0) == 0xD53BD060u);
    CHECK(encode_mrs_tpidr_el0(9)   == 0xD53BD049u);
    CHECK(encode_msr_tpidr_el0(10)  == 0xD51BD04Au);
    CHECK(encode_mrs_cntpct_el0(1)  == 0xD53BE021u);
    CHECK(encode_mrs_cntvct_el0(2)  == 0xD53BE042u);
    CHECK(encode_mrs_cntfrq_el0(3)  == 0xD53BE003u);
    CHECK(encode_svc(0x80)          == 0xD4001001u);
    CHECK(encode_svc(0xFFFE)        == 0xD41FFFC1u);

    CHECK(classify_insn(encode_mrs_tpidrro_el0(4)) == SiteKind::MrsTpidrroEl0);
    CHECK(classify_insn(encode_mrs_tpidr_el0(5))   == SiteKind::MrsTpidrEl0);
    CHECK(classify_insn(encode_msr_tpidr_el0(6))   == SiteKind::MsrTpidrEl0);
    CHECK(classify_insn(kSvcDarwin0x80)            == SiteKind::SvcDarwin0x80);
    CHECK(classify_insn(kSvcDarling0xFFFE)         == SiteKind::SvcDarling0xFFFE);
    CHECK(classify_insn(encode_svc(0))             == SiteKind::SvcOther);

    uint32_t rep = 0;
    // DirectTpidrSwap: mrs tpidrro_el0 -> mrs tpidr_el0 (0-trap!), while BOTH mrs & msr tpidr_el0 -> BRK!
    CHECK(compute_patch_insn(encode_mrs_tpidrro_el0(7), PatchPolicy::DirectTpidrSwap, false, &rep));
    CHECK(rep == encode_mrs_tpidr_el0(7));

    CHECK(compute_patch_insn(encode_mrs_tpidr_el0(8), PatchPolicy::DirectTpidrSwap, false, &rep));
    CHECK(rep == encode_brk(static_cast<uint16_t>(kBrkMrsTpidrRead | 8)));

    CHECK(compute_patch_insn(encode_msr_tpidr_el0(9), PatchPolicy::DirectTpidrSwap, false, &rep));
    CHECK(rep == encode_brk(static_cast<uint16_t>(kBrkMsrTpidrWrite | 9)));

    // Timer patching is opt-in via patch_timers.
    CHECK(!compute_patch_insn(encode_mrs_cntpct_el0(0), PatchPolicy::DirectTpidrSwap, false, &rep));
    CHECK(compute_patch_insn(encode_mrs_cntpct_el0(0), PatchPolicy::DirectTpidrSwap, true, &rep));
    CHECK(rep == encode_brk(static_cast<uint16_t>(kBrkMrsCntpct | 0)));
}

static void test_dyld_cache_scanner_and_gate() {
    using namespace a64native;
    auto buf = build_synthetic_dyld_cache(24, true);
    const auto r = scan_and_optionally_patch_buffer(buf.data(), buf.size(), true, PatchPolicy::DirectTpidrSwap, true, 2000);
    CHECK(r.valid_header);
    CHECK(r.exec_mappings == 1);
    CHECK(r.mrs_tpidrro_el0 == 24);
    CHECK(r.mrs_tpidr_el0 == 12);
    CHECK(r.msr_tpidr_el0 == 8);
    CHECK(r.svc_darwin_0x80 == 6);
    CHECK(r.svc_darling_0xfffe == 5);
    CHECK(r.mrs_cntpct_el0 == 4);
    CHECK(r.unique_patch_pages_4k == 24);
    CHECK(r.e3_page_gate_pass);

    // Verify non-executable __DATA decoy page was NOT modified!
    const size_t data_off = 0x1000u + 24u * 4096u;
    uint32_t d0 = 0, d1 = 0, d2 = 0;
    std::memcpy(&d0, buf.data() + data_off + 0, 4);
    std::memcpy(&d1, buf.data() + data_off + 4, 4);
    std::memcpy(&d2, buf.data() + data_off + 8, 4);
    CHECK(d0 == encode_mrs_tpidrro_el0(0));
    CHECK(d1 == encode_mrs_tpidr_el0(1));
    CHECK(d2 == encode_msr_tpidr_el0(2));

    // Verify gate FAILS when unique patched pages >= page_gate_limit.
    auto buf2 = build_synthetic_dyld_cache(16, false);
    const auto r_fail = scan_and_optionally_patch_buffer(buf2.data(), buf2.size(), false, PatchPolicy::DirectTpidrSwap, false, 10);
    CHECK(r_fail.valid_header);
    CHECK(r_fail.unique_patch_pages_4k == 16);
    CHECK(!r_fail.e3_page_gate_pass);
}

static void test_syscall_lut_and_darwin_traps() {
    using namespace a64native;
    // P2-14 critical check: x86-64 futex (202) MUST translate to aarch64 futex (98), NEVER accept (202)!
    CHECK(translate_x86_64_to_aarch64_syscall(202) == 98);
    CHECK(translate_x86_64_to_aarch64_syscall(43)  == 202); // accept
    CHECK(translate_x86_64_to_aarch64_syscall(0)   == 63);  // read
    CHECK(translate_x86_64_to_aarch64_syscall(1)   == 64);  // write
    CHECK(translate_x86_64_to_aarch64_syscall(9)   == 222); // mmap
    CHECK(translate_x86_64_to_aarch64_syscall(39)  == 172); // getpid
    CHECK(translate_x86_64_to_aarch64_syscall(186) == 178); // gettid
    CHECK(translate_x86_64_to_aarch64_syscall(228) == 113); // clock_gettime
    CHECK(translate_x86_64_to_aarch64_syscall(318) == 278); // getrandom
    CHECK(translate_x86_64_to_aarch64_syscall(319) == 279); // memfd_create
    CHECK(translate_x86_64_to_aarch64_syscall(2)   == -1);  // open -> compat openat
    CHECK(translate_x86_64_to_aarch64_syscall(232) == -1);  // epoll_wait -> compat epoll_pwait

    auto* slot = allocate_thread_slot(0x11112222ull, 0x33334444ull);
    CHECK(slot != nullptr);
    const uint64_t args[6] = {0x9999AAAAull, 0, 0, 0, 0, 0};
    // Fast trap 0x80000000 (_thread_set_tsd_base) updates slot->guest_tpidrro_el0.
    const auto tsd_res = dispatch_darwin_trap(static_cast<int64_t>(0x80000000ull), args, slot);
    CHECK(tsd_res.x0 == 0 && !tsd_res.carry_err);
    CHECK(slot->guest_tpidrro_el0 == 0x9999AAAAull);

    // Mach trap -89 (mach_timebase_info) writes 125/3 for 24 MHz.
    struct { uint32_t numer; uint32_t denom; } tb{0, 0};
    const uint64_t tb_args[6] = {static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&tb)), 0, 0, 0, 0, 0};
    const auto tb_res = dispatch_darwin_trap(-89, tb_args, slot);
    CHECK(tb_res.x0 == 0 && tb.numer == 125u && tb.denom == 3u);

    // Emulate patched BRK instructions for tpidr_el0 read + write + cntpct scaling.
    uint64_t regs[31] = {};
    slot->host_cntfrq_hz = 1000000000ull; // 1 GHz
    CHECK(emulate_patched_brk(encode_brk(static_cast<uint16_t>(kBrkMrsTpidrRead | 5)), regs, slot, 0));
    CHECK(regs[5] == 0x33334444ull);
    regs[6] = 0x55556666ull;
    CHECK(emulate_patched_brk(encode_brk(static_cast<uint16_t>(kBrkMsrTpidrWrite | 6)), regs, slot, 0));
    CHECK(slot->guest_tpidr_el0 == 0x55556666ull);
    CHECK(emulate_patched_brk(encode_brk(static_cast<uint16_t>(kBrkMrsCntpct | 7)), regs, slot, 1000000000ull));
    CHECK(regs[7] == kAppleTimebaseHz);
    CHECK(emulate_patched_brk(encode_brk(static_cast<uint16_t>(kBrkMrsCntfrq | 8)), regs, slot, 0));
    CHECK(regs[8] == kAppleTimebaseHz);
    release_thread_slot(slot);
}

static void test_cntpct_24mhz_scaling() {
    using namespace a64native;
    CHECK(scale_cntpct_to_24mhz(24000000ull, 24000000ull) == 24000000ull);
    CHECK(scale_cntpct_to_24mhz(25000000ull, 25000000ull) == 24000000ull);
    CHECK(scale_cntpct_to_24mhz(50000000ull, 50000000ull) == 24000000ull);
    CHECK(scale_cntpct_to_24mhz(62500000ull, 62500000ull) == 24000000ull);
    CHECK(scale_cntpct_to_24mhz(1000000000ull, 1000000000ull) == 24000000ull);
    // 10 years of 1 GHz ticks (~3.15e17) must not overflow 64-bit math!
    const uint64_t ten_years_sec = 10ull * 365ull * 86400ull;
    CHECK(scale_cntpct_to_24mhz(ten_years_sec * 1000000000ull, 1000000000ull) == ten_years_sec * 24000000ull);
}

#if defined(__aarch64__) && defined(__linux__)
static void test_live_aarch64_sud_and_brk_trampoline() {
    using namespace a64native;
    // L3: strict W^X (mmap RW -> write -> flush icache -> mprotect RX).
    void* p = ::mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    auto* c = static_cast<uint32_t*>(p);
    // Guest routine:
    //   mrs x1, tpidr_el0          (reads guest_tpidrro_el0 directly!)
    //   brk #(kBrkMrsTpidrRead|2)  (reads shadow guest_tpidr_el0 into x2 via SIGTRAP ASM swap!)
    //   mov x16, #20               (Darwin getpid via SIGSYS ASM swap!)
    //   svc #0x80
    //   eor x0, x0, x1
    //   eor x0, x0, x2
    //   ret
    c[0] = encode_mrs_tpidr_el0(1);
    c[1] = encode_brk(static_cast<uint16_t>(kBrkMrsTpidrRead | 2));
    c[2] = 0xD2800290u; // movz x16, #20
    c[3] = kSvcDarwin0x80;
    c[4] = 0xCA010000u; // eor x0, x0, x1
    c[5] = 0xCA020000u; // eor x0, x0, x2
    c[6] = 0xD65F03C0u; // ret
    flush_icache_range(p, 4096);
    CHECK(::mprotect(p, 4096, PROT_READ | PROT_EXEC) == 0);

    const uint64_t g_ro = 0x0000CAFE00001234ull;
    const uint64_t g_rw = 0x0000BEEF00005678ull;
    auto* slot = allocate_thread_slot(g_ro, g_rw);
    CHECK(slot != nullptr);
    const int rc = install_sud_and_signal_handlers(0, 0, slot);
    if (rc == 0) {
        const uint64_t got = a64native_enter_guest(p, 0, 0, slot);
        const uint64_t expect = static_cast<uint64_t>(::getpid()) ^ g_ro ^ g_rw;
        CHECK(got == expect);
        CHECK(slot->darwin_syscalls == 1);
        CHECK(slot->brk_emulations == 1);
        (void)disable_sud_for_current_thread();
    }
    release_thread_slot(slot);
    ::munmap(p, 4096);
}
#endif

int main() {
    test_insn_codec_and_patching();
    test_dyld_cache_scanner_and_gate();
    test_syscall_lut_and_darwin_traps();
    test_cntpct_24mhz_scaling();
#if defined(__aarch64__) && defined(__linux__)
    test_live_aarch64_sud_and_brk_trampoline();
#endif
    std::printf("a64native_test: ALL PASS\n");
    return 0;
}
