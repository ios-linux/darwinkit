// Wave R (E16): libFuzzer + CI-safe standalone smoke harness for simfb multi-surface compositor.
// libFuzzer build:
//   clang -std=c11 -O1 -g -DFUZZING_BUILD_MODE_UNSAFE_FOR_PRODUCTION -fsanitize=fuzzer,address,undefined engine/tests/fuzz/fuzz_simfb.c -lm -o fuzz_simfb
// Standalone smoke build:
//   cc -std=c11 -O2 -Wall -Wextra -Werror engine/tests/fuzz/fuzz_simfb.c -lm -o fuzz_simfb && ./fuzz_simfb --smoke
#include "../../host/simfb/swap_composite.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static uint32_t read_u32_le(const uint8_t *p, size_t len, size_t *off) {
    if (*off + 4u > len) return 0u;
    uint32_t v = (uint32_t)p[*off] | ((uint32_t)p[*off + 1u] << 8) |
                 ((uint32_t)p[*off + 2u] << 16) | ((uint32_t)p[*off + 3u] << 24);
    *off += 4u;
    return v;
}

static double read_f64_le(const uint8_t *p, size_t len, size_t *off) {
    if (*off + 8u > len) return 0.0;
    double d = 0.0;
    memcpy(&d, p + *off, 8u);
    *off += 8u;
    return d;
}

int LLVMFuzzerTestOneInput(const uint8_t *data, size_t size) {
    if (!data || size < 16u) return 0;
    size_t off = 0;

    // 1. Fuzz fourcc, dimension sanitization, and stride alignment helpers.
    uint32_t fourcc = read_u32_le(data, size, &off);
    enum simfb_pixfmt fmt0 = simfb_pixfmt_from_fourcc(fourcc);
    double raw_w = read_f64_le(data, size, &off);
    double raw_h = read_f64_le(data, size, &off);
    uint32_t san_w = simfb_sanitize_dim(raw_w, 32u);
    uint32_t san_h = simfb_sanitize_dim(raw_h, 32u);
    uint32_t st256 = simfb_align_stride_256(san_w);
    (void)simfb_composite_stride(san_w, san_w, st256);

    // 2. Keep allocation bounded (<= 64x64) while fuzzing all edge-case rects, formats & multi-layer paths.
    uint32_t fb_w = (san_w % 64u) + 1u;
    uint32_t fb_h = (san_h % 64u) + 1u;
    uint32_t fb_stride = simfb_align_stride_256(fb_w);
    if (fb_stride == 0u) return 0;

    uint32_t nlayers = (off < size) ? ((uint32_t)data[off++] % 5u) + 1u : 1u;
    struct simfb_layer_pixels layers[5];
    uint8_t *bufs[5] = {NULL, NULL, NULL, NULL, NULL};

    for (uint32_t i = 0; i < nlayers; i++) {
        uint32_t lw = (off < size) ? ((uint32_t)data[off++] % 48u) + 1u : 8u;
        uint32_t lh = (off < size) ? ((uint32_t)data[off++] % 48u) + 1u : 8u;
        uint32_t lstride = lw * 4u + ((off < size) ? ((uint32_t)(data[off++] & 3u) * 4u) : 0u);
        size_t lbytes = (size_t)lstride * (size_t)lh;
        bufs[i] = (uint8_t *)malloc(lbytes ? lbytes : 4u);
        if (!bufs[i]) goto cleanup;
        for (size_t k = 0; k < lbytes; k++) {
            bufs[i][k] = data[(off + k) % size];
        }
        enum simfb_pixfmt lfmt = (i == 0) ? fmt0 : (enum simfb_pixfmt)((off < size ? data[off++] : i) & 3u);
        struct simfb_rect src = {
            read_f64_le(data, size, &off),
            read_f64_le(data, size, &off),
            read_f64_le(data, size, &off),
            read_f64_le(data, size, &off),
        };
        struct simfb_rect dst = {
            read_f64_le(data, size, &off),
            read_f64_le(data, size, &off),
            read_f64_le(data, size, &off),
            read_f64_le(data, size, &off),
        };
        (void)simfb_is_single_fast_path(lw, lh, fb_w, fb_h, lfmt, src, dst);
        layers[i].pixels = bufs[i];
        layers[i].width = lw;
        layers[i].height = lh;
        layers[i].stride = lstride;
        layers[i].fmt = lfmt;
        layers[i].src = src;
        layers[i].dst = dst;
    }

    uint8_t *out = (uint8_t *)malloc((size_t)fb_stride * (size_t)fb_h);
    if (out) {
        (void)simfb_composite_layers(out, fb_w, fb_h, fb_stride, layers, nlayers);
        free(out);
    }

cleanup:
    for (uint32_t i = 0; i < 5u; i++) free(bufs[i]);
    return 0;
}

#ifndef FUZZING_BUILD_MODE_UNSAFE_FOR_PRODUCTION
static uint64_t splitmix64(uint64_t *s) {
    uint64_t z = (*s += 0x9e3779b97f4a7c15ULL);
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
    return z ^ (z >> 31);
}

int main(int argc, char **argv) {
    size_t iters = 2000u;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--smoke") == 0) iters = 1500u;
        else if (strcmp(argv[i], "--iters") == 0 && i + 1 < argc) {
            long n = atol(argv[++i]);
            if (n > 0) iters = (size_t)n;
        }
    }
    uint8_t buf[256];
    uint64_t seed = 0x51a0f00dULL;
    // Edge-case corpus: all-zero, all-0xFF (NaNs!), alternating bytes, then deterministic PRNG mutations.
    memset(buf, 0x00, sizeof buf);
    LLVMFuzzerTestOneInput(buf, sizeof buf);
    memset(buf, 0xff, sizeof buf);
    LLVMFuzzerTestOneInput(buf, sizeof buf);
    for (size_t it = 0; it < iters; it++) {
        size_t len = 16u + (size_t)(splitmix64(&seed) % (sizeof(buf) - 16u));
        for (size_t k = 0; k < len; k += 8u) {
            uint64_t w = splitmix64(&seed);
            size_t cp = len - k < 8u ? len - k : 8u;
            memcpy(buf + k, &w, cp);
        }
        LLVMFuzzerTestOneInput(buf, len);
    }
    printf("fuzz_simfb: PASS (%zu smoke inputs, 0 crashes)\n", iters + 2u);
    return 0;
}
#endif
