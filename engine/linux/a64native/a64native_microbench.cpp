// Wave T (E3 / FEAT-T-A64): Standalone ELF micro-runner for ubuntu-24.04-arm (with portable x86-64 fallback).
// Measures BOTH quantitative E3 go/no-go gates:
//   1. PR_SET_SYSCALL_USER_DISPATCH SIGSYS round-trip latency (with ASM tpidr_el0-swap trampoline): gate `< 3.0 us`
//   2. Bare-metal ARM64 compute+TLS loop vs emulated ARM64 dispatch-loop baseline: gate `>= 5.0x` speedup
#include "a64_insn_codec.h"
#include "sud_trampoline.h"

#include <algorithm>
#include <chrono>
#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#if defined(__linux__)
#include <sys/mman.h>
#include <unistd.h>
#endif

namespace {

inline double ns_to_us(double ns) { return ns / 1000.0; }

// Deterministic 64-bit mixing step executed identically in native ARM64 and emulated interpreter baseline.
// Guest kernel runs `iters` rounds of:
//   acc = (acc ^ (acc >> 17)) * 0x9E3779B97F4A7C15ULL + tls_val + i;
// On aarch64 we emit actual executable ARM64 machine code with a patched `mrs x3, tpidr_el0` inside the loop!
uint64_t run_emulated_arm64_kernel(uint64_t iters, uint64_t tls_val) {
    // Emulates an ARM64 block interpreter/JIT-dispatcher stepping instruction words & updating architectural regs.
    uint64_t regs[8] = {iters, tls_val, 0x123456789ABCDEF0ull, 0, 0x9E3779B97F4A7C15ull, 0, 0, 0};
    // Micro-bytecode of the 6-insn loop body (decode + execute each iteration):
    //   0: mrs  x3, tpidrro_el0   -> regs[3] = tls_val
    //   1: eor  x2, x2, x2, lsr 17
    //   2: mul  x2, x2, x4
    //   3: add  x2, x2, x3
    //   4: add  x2, x2, x5
    //   5: add  x5, x5, #1; subs x0, x0, #1; b.ne loop
    static constexpr uint32_t kLoopOps[6] = {
        a64native::encode_mrs_tpidrro_el0(3),
        0xCA424442u, // EOR X2, X2, X2, LSR #17
        0x9B047C42u, // MUL X2, X2, X4
        0x8B030042u, // ADD X2, X2, X3
        0x8B050042u, // ADD X2, X2, X5
        0xD1000400u, // SUBS X0, X0, #1 (paired with i++ & branch)
    };
    volatile uint32_t op_sink = 0;
    while (regs[0] > 0) {
        for (uint32_t pc = 0; pc < 6; ++pc) {
            const uint32_t op = kLoopOps[pc];
            switch (op >> 24) {
                case 0xD5: // MRS
                    regs[op & 31u] = tls_val;
                    break;
                case 0xCA: // EOR shifted
                    regs[2] ^= (regs[2] >> 17);
                    break;
                case 0x9B: // MUL
                    regs[2] *= regs[4];
                    break;
                case 0x8B: { // ADD reg
                    const uint32_t rm = (op >> 16) & 31u;
                    regs[2] += regs[rm];
                    break;
                }
                case 0xD1: // loop step
                    regs[5] += 1;
                    regs[0] -= 1;
                    break;
                default:
                    op_sink ^= op;
                    break;
            }
        }
    }
    (void)op_sink;
    return regs[2];
}

#if defined(__aarch64__) && defined(__linux__)
// Emits a standalone RWX guest page containing:
//   - Entry 0 (+0x00): Darwin `svc #0x80` getpid (x16 = 20) + Darling `svc #0xfffe` getpid (x8 = 39) -> returns x0 ^ x1
//   - Entry 1 (+0x40): Native ARM64 compute loop reading patched `mrs x3, tpidr_el0` (original `mrs x3, tpidrro_el0`)!
struct GuestCodePage {
    uint8_t* mem = nullptr;
    size_t len = 4096;
    void* sud_fn = nullptr;
    void* loop_fn = nullptr;
};

bool build_aarch64_guest_page(GuestCodePage* out) {
    // L3: strict W^X (mmap RW -> emit code -> flush icache -> mprotect RX; never RWX!).
    void* p = ::mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return false;
    auto* code = static_cast<uint32_t*>(p);

    // Entry 0 (+0x00): uint64_t sud_probe(uint64_t darwin_x16, uint64_t x86_nr)
    //   mov x16, x0          -> AA0003F0
    //   mov x9,  x1          -> AA0103E9
    //   svc #0x80            -> D4001001  (Darwin trap -> returns pid in x0)
    //   mov x10, x0          -> AA0003EA
    //   mov x8,  x9          -> AA0903E8
    //   svc #0xfffe          -> D41FFFC1  (Darling x86-64 syscall -> returns pid in x0)
    //   eor x0,  x0, x10     -> CA0A0000  (0 when both Darwin & Darling returned identical host pid!)
    //   ret                  -> D65F03C0
    code[0] = 0xAA0003F0u;
    code[1] = 0xAA0103E9u;
    code[2] = a64native::kSvcDarwin0x80;
    code[3] = 0xAA0003EAu;
    code[4] = 0xAA0903E8u;
    code[5] = a64native::kSvcDarling0xFFFE;
    code[6] = 0xCA0A0000u;
    code[7] = 0xD65F03C0u;

    // Entry 1 (+0x40 = code[16]): uint64_t native_loop(uint64_t iters, uint64_t unused)
    // Registers: x0 = iters, x2 = acc (0x123456789ABCDEF0), x3 = mrs tpidrro_el0 (patched -> mrs tpidr_el0!),
    //            x4 = 0x9E3779B97F4A7C15, x5 = i (0)
    uint32_t* l = code + 16;
    size_t k = 0;
    // Load x2 = 0x123456789ABCDEF0 via MOVZ/MOVK
    auto emit_movz = [](uint8_t rd, uint16_t imm, uint8_t hw) -> uint32_t {
        return 0xD2800000u | (static_cast<uint32_t>(hw & 3u) << 21) | (static_cast<uint32_t>(imm) << 5) | (rd & 31u);
    };
    auto emit_movk = [](uint8_t rd, uint16_t imm, uint8_t hw) -> uint32_t {
        return 0xF2800000u | (static_cast<uint32_t>(hw & 3u) << 21) | (static_cast<uint32_t>(imm) << 5) | (rd & 31u);
    };
    l[k++] = emit_movz(2, 0xDEF0u, 0);
    l[k++] = emit_movk(2, 0x9ABCu, 1);
    l[k++] = emit_movk(2, 0x5678u, 2);
    l[k++] = emit_movk(2, 0x1234u, 3);
    // Load x4 = 0x9E3779B97F4A7C15 via MOVZ/MOVK
    l[k++] = emit_movz(4, 0x7C15u, 0);
    l[k++] = emit_movk(4, 0x7F4Au, 1);
    l[k++] = emit_movk(4, 0x79B9u, 2);
    l[k++] = emit_movk(4, 0x9E37u, 3);
    l[k++] = emit_movz(5, 0x0000u, 0);
    l[k++] = 0xB4000120u; // cbz  x0, +9 insns (k=9 -> k=18 done)
    // Loop header (k == 10):
    // Emit original iOS `mrs x3, tpidrro_el0`, then patch it through `compute_patch_insn`!
    const uint32_t orig_tls = a64native::encode_mrs_tpidrro_el0(3);
    uint32_t patched_tls = orig_tls;
    (void)a64native::compute_patch_insn(orig_tls, a64native::PatchPolicy::DirectTpidrSwap, false, &patched_tls);
    l[k++] = patched_tls; // mrs x3, tpidr_el0 (0-trap!)
    l[k++] = 0xCA424442u; // eor x2, x2, x2, lsr #17  (shift=17 -> imm6=0x11 << 10 = 0x4400; rm=2 << 16 = 0x00020000)
    l[k++] = 0x9B047C42u; // mul x2, x2, x4
    l[k++] = 0x8B030042u; // add x2, x2, x3
    l[k++] = 0x8B050042u; // add x2, x2, x5
    l[k++] = 0x910004A5u; // add x5, x5, #1
    l[k++] = 0xF1000400u; // subs x0, x0, #1
    l[k++] = 0x54FFFF21u; // b.ne -7 insns (back to loop header)
    // Done (k == 18):
    l[k++] = 0xAA0203E0u; // mov x0, x2
    l[k++] = 0xD65F03C0u; // ret

    a64native::flush_icache_range(p, 4096);
    if (::mprotect(p, 4096, PROT_READ | PROT_EXEC) != 0) {
        ::munmap(p, 4096);
        return false;
    }
    out->mem = static_cast<uint8_t*>(p);
    out->sud_fn = code;
    out->loop_fn = l;
    return true;
}
#endif

} // namespace

int main(int argc, char** argv) {
    bool json = false;
    std::string out_path;
    uint64_t sud_iters = 10000;
    uint64_t loop_iters = 2000000;
    for (int i = 1; i < argc; ++i) {
        const std::string arg = argv[i];
        if (arg == "--json") json = true;
        else if (arg == "--out" && i + 1 < argc) out_path = argv[++i];
        else if (arg == "--sud-iters" && i + 1 < argc) sud_iters = std::strtoull(argv[++i], nullptr, 10);
        else if (arg == "--loop-iters" && i + 1 < argc) loop_iters = std::strtoull(argv[++i], nullptr, 10);
        else if (arg == "--help" || arg == "-h") {
            std::printf("Usage: a64native_microbench [--json] [--out FILE] [--sud-iters N] [--loop-iters N]\n");
            return 0;
        }
    }
    auto emit_text = [&](const std::string& text) {
        std::fwrite(text.data(), 1, text.size(), stdout);
        if (!out_path.empty()) {
            if (FILE* f = std::fopen(out_path.c_str(), "wb")) {
                std::fwrite(text.data(), 1, text.size(), f);
                std::fclose(f);
            }
        }
    };

    const uint64_t guest_tls = 0x0000123400005678ull;

    // Measure emulated baseline loop (portable across x86_64 and aarch64).
    const auto emu_t0 = std::chrono::steady_clock::now();
    const uint64_t emu_checksum = run_emulated_arm64_kernel(loop_iters, guest_tls);
    const auto emu_t1 = std::chrono::steady_clock::now();
    const double emu_ns = static_cast<double>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(emu_t1 - emu_t0).count());

#if defined(__aarch64__) && defined(__linux__)
    GuestCodePage page{};
    if (!build_aarch64_guest_page(&page)) {
        std::fprintf(stderr, "a64native_microbench: mmap RWX guest page failed\n");
        return 1;
    }

    auto* slot = a64native::allocate_thread_slot(guest_tls, 0xCAFEBABEull);
    if (!slot) {
        ::munmap(page.mem, page.len);
        return 1;
    }

    // Allow syscalls everywhere EXCEPT the guest page by passing a dummy narrow allow region around libc?
    // Actually SUD takes ONE allowed range `[off, off+len)` and blocks everything outside when selector==1;
    // since our ASM trampoline flips `slot->sud_selector = 0` before entering C and `1` only inside guest,
    // an empty allow range `(0, 0)` cleanly intercepts EVERY guest `svc` while letting host C syscalls run freely!
    const int sud_rc = a64native::install_sud_and_signal_handlers(0, 0, slot);
    double sud_median_us = 0.0;
    double sud_p95_us = 0.0;
    bool sud_supported = (sud_rc == 0);
    bool sud_correct = false;
    bool sud_gate_pass = false;

    if (sud_supported) {
        // Warmup
        uint64_t xor_acc = 0;
        for (uint64_t i = 0; i < 64; ++i) {
            xor_acc |= a64native_enter_guest(page.sud_fn, 20 /*Darwin getpid*/, 39 /*x86_64 getpid*/, slot);
        }
        std::vector<double> samples_ns;
        samples_ns.reserve(static_cast<size_t>(sud_iters));
        for (uint64_t i = 0; i < sud_iters; ++i) {
            const auto t0 = std::chrono::steady_clock::now();
            xor_acc |= a64native_enter_guest(page.sud_fn, 20, 39, slot);
            const auto t1 = std::chrono::steady_clock::now();
            // Each guest call performs 2 SVCs (#0x80 and #0xfffe), so divide by 2 for per-SUD-trap latency.
            samples_ns.push_back(static_cast<double>(
                std::chrono::duration_cast<std::chrono::nanoseconds>(t1 - t0).count()) * 0.5);
        }
        std::sort(samples_ns.begin(), samples_ns.end());
        sud_median_us = ns_to_us(samples_ns[samples_ns.size() / 2]);
        sud_p95_us = ns_to_us(samples_ns[(samples_ns.size() * 95) / 100]);
        sud_correct = (xor_acc == 0) && (slot->darwin_syscalls >= sud_iters) && (slot->darling_syscalls >= sud_iters);
        sud_gate_pass = sud_correct && (sud_median_us < 3.0);
    }

    // Native ARM64 loop (0-trap patched mrs tpidr_el0).
    const auto nat_t0 = std::chrono::steady_clock::now();
    const uint64_t nat_checksum = a64native_enter_guest(page.loop_fn, loop_iters, 0, slot);
    const auto nat_t1 = std::chrono::steady_clock::now();
    const double nat_ns = static_cast<double>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(nat_t1 - nat_t0).count());

    (void)a64native::disable_sud_for_current_thread();
    a64native::release_thread_slot(slot);
    ::munmap(page.mem, page.len);

    const bool checksum_match = (nat_checksum == emu_checksum);
    const double speedup = nat_ns > 0.0 ? (emu_ns / nat_ns) : 0.0;
    const bool speedup_gate_pass = checksum_match && (speedup >= 5.0);

    if (json) {
        char buf[1024];
        std::snprintf(
            buf, sizeof(buf),
            "{\"arch\":\"aarch64\",\"sud_supported\":%s,\"sud_correct\":%s,"
            "\"sud_median_us\":%.3f,\"sud_p95_us\":%.3f,\"sud_gate_lt_3us\":%s,"
            "\"loop_iters\":%" PRIu64 ",\"emu_ms\":%.3f,\"native_ms\":%.3f,"
            "\"speedup_x\":%.2f,\"checksum_match\":%s,\"speedup_gate_ge_5x\":%s}\n",
            sud_supported ? "true" : "false", sud_correct ? "true" : "false", sud_median_us, sud_p95_us,
            sud_gate_pass ? "true" : "false", loop_iters, emu_ns / 1e6, nat_ns / 1e6, speedup,
            checksum_match ? "true" : "false", speedup_gate_pass ? "true" : "false");
        emit_text(buf);
    } else {
        char buf[1024];
        std::snprintf(
            buf, sizeof(buf),
            "a64native_microbench (aarch64):\n"
            "  SUD round-trip: supported=%s correct=%s median=%.3f us p95=%.3f us (gate <3.0 us: %s)\n"
            "  Native vs Emu:  emu=%.3f ms native=%.3f ms speedup=%.2fx checksum=%s (gate >=5.0x: %s)\n",
            sud_supported ? "yes" : "no", sud_correct ? "yes" : "no", sud_median_us, sud_p95_us,
            sud_gate_pass ? "PASS" : "FAIL", emu_ns / 1e6, nat_ns / 1e6, speedup,
            checksum_match ? "MATCH" : "MISMATCH", speedup_gate_pass ? "PASS" : "FAIL");
        emit_text(buf);
    }
    return (checksum_match && (!sud_supported || sud_correct)) ? 0 : 1;
#else
    // Portable x86_64 host mode: runs emulated kernel + direct C++ native baseline to verify checksum & CLI JSON.
    const auto nat_t0 = std::chrono::steady_clock::now();
    uint64_t acc = 0x123456789ABCDEF0ull;
    for (uint64_t i = 0; i < loop_iters; ++i) {
        acc ^= (acc >> 17);
        acc *= 0x9E3779B97F4A7C15ull;
        acc += guest_tls;
        acc += i;
    }
    const auto nat_t1 = std::chrono::steady_clock::now();
    const double nat_ns = static_cast<double>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(nat_t1 - nat_t0).count());
    const bool checksum_match = (acc == emu_checksum);
    const double speedup = nat_ns > 0.0 ? (emu_ns / nat_ns) : 0.0;
    if (json) {
        char buf[512];
        std::snprintf(
            buf, sizeof(buf),
            "{\"arch\":\"non-aarch64\",\"sud_supported\":false,\"loop_iters\":%" PRIu64 ","
            "\"emu_ms\":%.3f,\"native_ms\":%.3f,\"speedup_x\":%.2f,\"checksum_match\":%s}\n",
            loop_iters, emu_ns / 1e6, nat_ns / 1e6, speedup, checksum_match ? "true" : "false");
        emit_text(buf);
    } else {
        char buf[512];
        std::snprintf(
            buf, sizeof(buf),
            "a64native_microbench (non-aarch64 portable check): speedup=%.2fx checksum=%s (run on ubuntu-24.04-arm for live SUD <3us gate)\n",
            speedup, checksum_match ? "MATCH" : "MISMATCH");
        emit_text(buf);
    }
    return checksum_match ? 0 : 1;
#endif
}
