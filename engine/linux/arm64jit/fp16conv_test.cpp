// fp16conv_test: the integer half conversions of fp16.cpp against clang's _Float16 casts (libgcc soft-fp), bit for bit.
// Build and run (same compiler as libarm64jit, about 20 s on 20 threads):
//   clang++ -O2 -std=c++17 -pthread linux/arm64jit/fp16conv_test.cpp -o "$X86SIM_SCRATCH/fp16conv_test" && "$X86SIM_SCRATCH/fp16conv_test"
#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <random>
#include <thread>
#include <vector>

#include "fp16conv.h"
namespace t = fp16conv;

static uint32_t fbits(float f) { uint32_t u; memcpy(&u, &f, 4); return u; }
static uint16_t ref_f2h(float x) { _Float16 h = (_Float16)x; uint16_t u; memcpy(&u, &h, 2); return u; }
static uint16_t ref_d2h(double x) { _Float16 h = (_Float16)x; uint16_t u; memcpy(&u, &h, 2); return u; }
static float ref_h2f(uint16_t h) { _Float16 f; memcpy(&f, &h, 2); return (float)f; }
static double dfrom(uint64_t u) { double d; memcpy(&d, &u, 8); return d; }

static std::atomic<uint64_t> bad{0};
static void report(const char *what, uint64_t in, unsigned got, unsigned want) {
    if (bad.fetch_add(1) < 20) printf("MISMATCH %s input %#llx: got %#x want %#x\n", what, (unsigned long long)in, got, want);
}

int main() {
    // 1. every half -> float
    for (uint32_t h = 0; h < 65536; h++) {
        const uint32_t a = fbits(t::h2f((uint16_t)h)), b = fbits(ref_h2f((uint16_t)h));
        if (a != b) report("h2f", h, a, b);
    }
    printf("h2f: all 65536 halves done, mismatches %llu\n", (unsigned long long)bad.load());
    // 2. every float -> half
    const unsigned nt = std::max(1u, std::thread::hardware_concurrency());
    std::vector<std::thread> th;
    for (unsigned k = 0; k < nt; k++)
        th.emplace_back([k, nt] {
            const uint64_t lo = (1ull << 32) * k / nt, hi = (1ull << 32) * (k + 1) / nt;
            for (uint64_t u = lo; u < hi; u++) {
                float f; const uint32_t v = (uint32_t)u; memcpy(&f, &v, 4);
                const uint16_t a = t::f2h(f), b = ref_f2h(f);
                if (a != b) report("f2h", u, a, b);
            }
        });
    for (auto &x : th) x.join();
    printf("f2h: all 2^32 floats done, mismatches %llu\n", (unsigned long long)bad.load());
    // 3. double -> half: each half and each midpoint between neighbouring halves (exact in double), their
    // neighbours up to 4 double ulps away, both signs; specials; then random doubles
    uint64_t n = 0;
    auto chk = [&](double x) {
        n++;
        const uint16_t a = t::d2h_rn(x), b = ref_d2h(x);
        uint64_t u; memcpy(&u, &x, 8);
        if (a != b) report("d2h", u, a, b);
    };
    auto around = [&](double x) {
        double up = x, dn = x;
        chk(x); chk(-x);
        for (int i = 0; i < 4; i++) { up = std::nextafter(up, INFINITY); dn = std::nextafter(dn, -INFINITY); chk(up); chk(dn); chk(-up); chk(-dn); }
    };
    for (uint32_t h = 0; h < 0x7c00; h++) {
        const double v = ref_h2f((uint16_t)h), w = ref_h2f((uint16_t)(h + 1));
        around(v);
        around((v + w) / 2);  // exact: one more bit than a half
    }
    around(65504.0); around(65520.0); around(65536.0); around(std::ldexp(1.0, -25)); around(std::ldexp(1.0, -24));
    around(std::ldexp(3.0, -26)); around(std::ldexp(1.0, -14)); around(std::ldexp(1.0, -15));
    for (double v : {0.0, (double)INFINITY, std::ldexp(1.0, -1074), std::ldexp(1.0, -1022), 1e300, 1e-300}) around(v);
    chk(NAN); chk(-NAN);
    std::mt19937_64 r(12345);
    for (int i = 0; i < 4096; i++) chk(dfrom(0x7ff0000000000000ull | (r() & 0xfffffffffffffull) | 1));  // NaNs
    for (int i = 0; i < 4096; i++) chk(dfrom(0xfff0000000000000ull | (r() & 0xfffffffffffffull) | 1));
    printf("d2h: %llu chosen doubles done, mismatches %llu\n", (unsigned long long)n, (unsigned long long)bad.load());
    th.clear();
    std::atomic<uint64_t> rn{0};
    for (unsigned k = 0; k < nt; k++)
        th.emplace_back([k, &rn] {
            std::mt19937_64 g(777 + k);
            uint64_t c = 0;
            for (int i = 0; i < 40000000; i++) {
                uint64_t u;
                if (i & 1) {  // exponent in the half range and around it (2^-30 .. 2^17), any mantissa
                    const uint64_t e = 1023 - 30 + (g() % 48);
                    u = (g() & 0x8000000000000000ull) | (e << 52) | (g() & 0xfffffffffffffull);
                } else u = g();  // any double
                const double x = dfrom(u);
                const uint16_t a = t::d2h_rn(x), b = ref_d2h(x);
                if (a != b) report("d2h random", u, a, b);
                c++;
            }
            rn += c;
        });
    for (auto &x : th) x.join();
    printf("d2h: %llu random doubles done, mismatches %llu\n", (unsigned long long)rn.load(), (unsigned long long)bad.load());
    printf(bad.load() ? "FAIL\n" : "PASS\n");
    return bad.load() ? 1 : 0;
}
