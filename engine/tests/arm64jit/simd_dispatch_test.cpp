// Wave R (#133) unit tests for runtime CPUID-gated SIMD dispatch (simd_dispatch.h / simd_kernels.cpp):
// Verifies bit-exact equivalence between runtime-dispatched AVX2+F16C / AVX-512 kernels and
// scalar reference across unaligned tails, all 65536 FP16 values, BGRA/RGBA swizzles, and diff counts.
#include "simd_dispatch.h"

#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <vector>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);          \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

namespace {

using namespace a64::simd;

void test_pixel_copy_and_swizzle() {
    for (size_t n : {0u, 1u, 7u, 8u, 15u, 16u, 33u, 129u}) {
        std::vector<uint8_t> src(n * 4u);
        for (size_t i = 0; i < src.size(); i++) src[i] = static_cast<uint8_t>((i * 37u + 13u) & 0xffu);

        std::vector<uint8_t> got(n * 4u, 0xaa), ref(n * 4u, 0xaa);
        copy_pixels_rgba32(got.data(), src.data(), n, false);
        copy_pixels_rgba32_scalar(ref.data(), src.data(), n, false);
        CHECK(got == ref);

        copy_pixels_rgba32(got.data(), src.data(), n, true);
        copy_pixels_rgba32_scalar(ref.data(), src.data(), n, true);
        CHECK(got == ref);
    }
}

void test_fp16_batch_conversions() {
    std::vector<uint16_t> h_in(65536);
    for (uint32_t i = 0; i < 65536; i++) h_in[i] = static_cast<uint16_t>(i);

    std::vector<float> f_got(65536), f_ref(65536);
    batch_f16_to_f32(f_got.data(), h_in.data(), h_in.size());
    batch_f16_to_f32_scalar(f_ref.data(), h_in.data(), h_in.size());
    for (size_t i = 0; i < 65536; i++) {
        uint32_t a = 0, b = 0;
        std::memcpy(&a, &f_got[i], 4);
        std::memcpy(&b, &f_ref[i], 4);
        if (std::isnan(f_ref[i])) {
            CHECK(std::isnan(f_got[i]));
        } else {
            CHECK(a == b);
        }
    }

    // Round-trip non-NaN floats back to half and verify exact bit match with scalar.
    std::vector<float> sample_f;
    for (int i = -2000; i <= 2000; i++) sample_f.push_back(static_cast<float>(i) * 0.125f);
    sample_f.push_back(0.0f);
    sample_f.push_back(-0.0f);
    sample_f.push_back(65504.0f);
    sample_f.push_back(65520.0f);
    sample_f.push_back(1e-7f);
    sample_f.push_back(INFINITY);
    sample_f.push_back(-INFINITY);

    std::vector<uint16_t> h_got(sample_f.size()), h_ref(sample_f.size());
    batch_f32_to_f16(h_got.data(), sample_f.data(), sample_f.size());
    batch_f32_to_f16_scalar(h_ref.data(), sample_f.data(), sample_f.size());
    CHECK(h_got == h_ref);
}

void test_count_bytes_diff_gt() {
    for (size_t n : {0u, 1u, 31u, 32u, 63u, 64u, 131u, 4099u}) {
        std::vector<uint8_t> a(n), b(n);
        for (size_t i = 0; i < n; i++) {
            a[i] = static_cast<uint8_t>((i * 29u) & 0xffu);
            b[i] = static_cast<uint8_t>((i * 29u + (i % 5u)) & 0xffu);
        }
        for (uint8_t tol : {uint8_t{0}, uint8_t{1}, uint8_t{2}, uint8_t{3}, uint8_t{4}}) {
            const size_t got = count_bytes_diff_gt(a.data(), b.data(), n, tol);
            const size_t ref = count_bytes_diff_gt_scalar(a.data(), b.data(), n, tol);
            CHECK(got == ref);
        }
    }
}

}  // namespace

int main() {
    const auto tier = active_tier();
    test_pixel_copy_and_swizzle();
    test_fp16_batch_conversions();
    test_count_bytes_diff_gt();
    std::printf("simd_dispatch_test: PASS (active_tier=%s)\n", tier_name(tier));
    return 0;
}
