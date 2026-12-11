// Build: xcrun -sdk iphonesimulator clang -target arm64-apple-ios17.0-simulator -O1 -o gheapzero.sim gheapzero.c
// Run: tests/arm64/run.sh tests/arm64/gheapzero.sim   (PASS / FAIL)
// The native guest heap (linux/arm64jit/gheap.cpp) zeroes small blocks on free, as Apple's libmalloc does; since
// RAM 15 it gives a freed block's whole interior pages back instead of memsetting them (they must still read as
// zero), and a large calloc relies on its fresh mapping instead of a memset. Checks, for sizes of every class from 4 KB
// to 32 KB and a few large ones: a block filled, freed and allocated again is all zero; calloc is all zero; and the
// interior pages of a freed small block are no longer resident (mincore, which answers per 16 KB guest page: only
// guest pages wholly inside the block, past its header, are checked).
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

// The heap is called through volatile pointers: the compiler knows malloc's semantics (fresh memory is
// indeterminate, a store before free is dead) and otherwise folds these checks away (an -O1 build looped forever).
static void *(*volatile xmalloc)(size_t) = malloc;
static void *(*volatile xcalloc)(size_t, size_t) = calloc;
static void (*volatile xfree)(void *) = free;
static inline void keep(void *p) { __asm__ volatile("" : : "r"(p) : "memory"); }

static int all_zero(const unsigned char *p, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (p[i]) return 0;
    return 1;
}

int main(void) {
    int bad = 0;
    setvbuf(stdout, NULL, _IONBF, 0);
    const uintptr_t pg = 16384;  // mincore answers per 16 KB guest page (getpagesize() says 4096 here)
    static const size_t small[] = {4096, 5000, 6144, 7168, 8192, 10240, 12288, 14336, 16384, 20480, 24576, 28672, 32768};
    for (unsigned k = 0; k < sizeof small / sizeof *small; k++) {
        size_t n = small[k];
        for (int round = 0; round < 3; round++) {
            unsigned char *p = xmalloc(n);
            memset(p, 0xab, n);
            keep(p);
            xfree(p);
            unsigned char *q = xmalloc(n);  // same thread, same class: the block just freed (cache is LIFO)
            if (!all_zero(q, n)) { printf("FAIL malloc(%zu) after free: not zero (round %d)\n", n, round); bad++; }
            memset(q, 0xcd, n);
            keep(q);
            xfree(q);
            unsigned char *c = xcalloc(1, n);
            if (!all_zero(c, n)) { printf("FAIL calloc(1, %zu): not zero\n", n); bad++; }
            xfree(c);
        }
        // a freed block's interior pages: not resident any more (the header page and partial end pages may be)
        unsigned char *p = xmalloc(n);
        memset(p, 0x5a, n);
        keep(p);
        const uintptr_t a = (uintptr_t)p;  // taken before the free (a freed pointer's value is indeterminate)
        xfree(p);
        uintptr_t lo = (a + 16 + pg - 1) & ~(pg - 1), hi = (a + n) & ~(pg - 1);
        if (hi > lo) {
            unsigned char vec[16] = {0};
            size_t pages = (hi - lo) / pg;
            if (pages > sizeof vec) pages = sizeof vec;
            if (mincore((void *)lo, pages * pg, (void *)vec) == 0) {
                int res = 0;
                for (size_t i = 0; i < pages; i++) res += vec[i] & 1;
                if (res) { printf("FAIL free(%zu-byte block): %d of %zu interior pages still resident\n", n, res, pages); bad++; }
            }
        }
        unsigned char *again = xmalloc(n);  // the released pages fault in as zero
        if (!all_zero(again, n)) { printf("FAIL malloc(%zu) after release: not zero\n", n); bad++; }
        xfree(again);
    }
    static const size_t large[] = {32769, 65536, 340 * 1024, 4 << 20};
    for (unsigned k = 0; k < sizeof large / sizeof *large; k++) {
        size_t n = large[k];
        for (int round = 0; round < 3; round++) {
            unsigned char *p = xmalloc(n);
            memset(p, 0xab, n);
            keep(p);
            xfree(p);
            unsigned char *c = xcalloc(n / 16, 16);
            if (!all_zero(c, n)) { printf("FAIL calloc(%zu, 16) (large): not zero\n", n / 16); bad++; }
            xfree(c);
        }
    }
    printf(bad ? "FAIL (%d)\n" : "PASS\n", bad);
    return bad != 0;
}
