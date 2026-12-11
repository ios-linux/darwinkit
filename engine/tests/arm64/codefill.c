// Translated code past the code cache's end. Shared translations never free code, so a process whose own code
// outgrows the cache (a large AOT image leaves little of it) used to abort with "shared code cache full"; now new
// code goes on in the overflow region below the cache. This writes NFN distinct functions of NINS instructions each
// (adds with distinct immediates and rotates, which constant folding cannot merge, then ret), runs each 3 times (past
// the interpreter tier) on NT threads, and checks every result. Then NLD functions translated after those load
// through a top-byte-tagged pointer (a host fault the translator's handler resolves: it must know the overflow region
// as translated code). Run with a small cache so the overflow region is used:
//   X86SIM_A64_CODECACHE_MB=64 tests/arm64/run.sh tests/arm64/codefill.sim      (exit 0, "codefill: ok")
// and X86SIM_A64_CODECACHE_OVERFLOW_MB=0 for the old abort, which with X86SIM_A64_LOG=/private/var/tmp/x86sim-a64 leaves
// "translator fatal: dynarmic assertion failed: ... shared code cache full" in <prefix>/private/var/tmp/x86sim-a64/
// codefill.sim.<pid>.log (where a phone's app_logs / app_state look). Argument: number of functions (default 100000).
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>
#include <pthread.h>
#include <sys/mman.h>
#include <libkern/OSCacheControl.h>

#define NINS 256  // instructions per function (one block each: no branch before the ret)
#define NT 4
#define NLD 2000

typedef uint64_t (*fn_t)(uint64_t);
static uint32_t *code;
static long nfn;
static long bad;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;

static uint32_t imm_of(long f, int i) { return (uint32_t)((f * 7 + i * 13) & 0xfff); }

static uint64_t expected(long f, uint64_t x) {
    for (int i = 0; i < NINS - 1; i++) x = i & 1 ? x >> 1 | x << 63 : x + imm_of(f, i);
    return x;
}

static void *worker(void *arg) {
    const long id = (long)arg;
    long my_bad = 0;
    for (int round = 0; round < 3; round++) {
        for (long f = id; f < nfn; f += NT) {
            fn_t fn = (fn_t)(void *)(code + f * NINS);
            const uint64_t x = (uint64_t)f * 1000003u + round;
            if (fn(x) != expected(f, x)) my_bad++;
        }
    }
    pthread_mutex_lock(&mu);
    bad += my_bad;
    pthread_mutex_unlock(&mu);
    return NULL;
}

int main(int argc, char **argv) {
    nfn = argc > 1 ? atol(argv[1]) : 100000;
    const size_t bytes = (size_t)nfn * NINS * 4;
    code = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
    if (code == MAP_FAILED) { perror("mmap"); return 2; }
    for (long f = 0; f < nfn; f++) {
        uint32_t *p = code + f * NINS;
        for (int i = 0; i < NINS - 1; i++)
            p[i] = i & 1 ? 0x93c00400u : 0x91000000u | imm_of(f, i) << 10;  // ror x0, x0, #1 / add x0, x0, #imm
        p[NINS - 1] = 0xd65f03c0u;  // ret
    }
    if (mprotect(code, bytes, PROT_READ | PROT_EXEC) != 0) { perror("mprotect"); return 2; }
    sys_icache_invalidate(code, bytes);
    pthread_t t[NT];
    for (long i = 0; i < NT; i++) pthread_create(&t[i], NULL, worker, (void *)i);
    for (int i = 0; i < NT; i++) pthread_join(t[i], NULL);
    // tagged loads: ldr x0, [x0]; ret
    static volatile uint64_t cell = 0x1234567887654321ull;
    uint32_t *ld = mmap(NULL, NLD * 8, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
    if (ld == MAP_FAILED) { perror("mmap"); return 2; }
    for (int i = 0; i < NLD; i++) { ld[2 * i] = 0xf9400000u; ld[2 * i + 1] = 0xd65f03c0u; }
    mprotect(ld, NLD * 8, PROT_READ | PROT_EXEC);
    sys_icache_invalidate(ld, NLD * 8);
    const uint64_t tagged = (uint64_t)(uintptr_t)&cell | 0x5600000000000000ull;
    long ld_bad = 0;
    for (int round = 0; round < 3; round++)
        for (int i = 0; i < NLD; i++) ld_bad += ((fn_t)(void *)(ld + 2 * i))(tagged) != cell;
    bad += ld_bad;
    printf("codefill: %ld functions x %d instructions, %d tagged loads, %ld wrong results: %s\n", nfn, NINS, NLD, bad, bad ? "FAIL" : "ok");
    return bad ? 1 : 0;
}
