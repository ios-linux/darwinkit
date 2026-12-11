// x86Sim: thread_suspend / thread_get_state / thread_resume of busy threads in a tight loop, as JavaScriptCore's GC does
// (WTF::Thread::suspend, getRegisters, resume microseconds apart). The translator parks a thread that runs translated
// code only at its next safe point, after thread_suspend has returned: a resume must never be lost, and a resumed
// thread must run again. Each target counts in a loop (mode "spin": pure translated code; "mixed": with syscalls and
// mach calls between, so suspensions land in native code too); the suspender checks after every resume that the target
// moves on within LIMIT ms.
// Targets by index % 3: spin, mixed, waiter (blocks in semaphore_timedwait, a mach trap, as JSC's mutator threads
// often are). Rounds by MODE: 0 suspend + get_state + resume, 1 suspend + resume at once (the resume can come before
// the target parks), 2 both alternating, 3 all targets suspended, then their states, then all resumed (as JSC).
// Usage: suspstress.sim [seconds=20] [targets=3] [limit_ms=3000] [mode=2]. Prints "suspstress: N rounds, M stalls";
// exit 0 = none.
#include <mach/mach.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

#define MAXT 8
static _Atomic unsigned long counter[MAXT];
static mach_port_t ports[MAXT];
static _Atomic int stop;

static double now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec + ts.tv_nsec / 1e9;
}

static const char *kind(int i) { return i % 3 == 0 ? "spin" : i % 3 == 1 ? "mixed" : "waiter"; }

static void *target(void *arg) {
    long i = (long)arg;
    ports[i] = mach_thread_self();
    volatile unsigned long x = 0;
    semaphore_t sem;
    semaphore_create(mach_task_self(), &sem, SYNC_POLICY_FIFO, 0);
    while (!atomic_load(&stop)) {
        if (i % 3 == 2) {
            mach_timespec_t ts = {0, 200000};
            semaphore_timedwait(sem, ts);
            atomic_fetch_add(&counter[i], 1);
            continue;
        }
        for (int k = 0; k < 2000; k++) x = x * 6364136223846793005ul + 1442695040888963407ul;
        if (i % 3 == 1) {  // mixed: native code between the loops
            getpid();
            mach_port_t p = mach_thread_self();
            mach_port_deallocate(mach_task_self(), p);
        }
        atomic_fetch_add(&counter[i], 1);
    }
    return NULL;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    double secs = argc > 1 ? atof(argv[1]) : 20;
    int n = argc > 2 ? atoi(argv[2]) : 3;
    double limit = (argc > 3 ? atoi(argv[3]) : 3000) / 1000.0;
    int mode = argc > 4 ? atoi(argv[4]) : 2;
    if (n < 1 || n > MAXT) n = 3;
    pthread_t th[MAXT];
    for (long i = 0; i < n; i++) pthread_create(&th[i], NULL, target, (void *)i);
    for (int i = 0; i < n; i++) while (!ports[i]) usleep(1000);
    unsigned long rounds = 0, stalls = 0, errors = 0;
    double t0 = now(), last_report = t0;
    while (now() - t0 < secs) {
        const int m = mode == 2 ? (int)(rounds / n) % 2 : mode;
        kern_return_t kr[MAXT] = {0}, kg[MAXT] = {0}, kres[MAXT] = {0};
        arm_thread_state64_t st;
        mach_msg_type_number_t cnt;
        if (m == 3) {
            for (int i = 0; i < n; i++) kr[i] = thread_suspend(ports[i]);
            for (int i = 0; i < n; i++) { cnt = ARM_THREAD_STATE64_COUNT; kg[i] = thread_get_state(ports[i], ARM_THREAD_STATE64, (thread_state_t)&st, &cnt); }
            for (int i = 0; i < n; i++) kres[i] = thread_resume(ports[i]);
        } else {
            for (int i = 0; i < n; i++) {
                kr[i] = thread_suspend(ports[i]);
                if (m == 0) { cnt = ARM_THREAD_STATE64_COUNT; kg[i] = thread_get_state(ports[i], ARM_THREAD_STATE64, (thread_state_t)&st, &cnt); }
                kres[i] = thread_resume(ports[i]);
            }
        }
        for (int i = 0; i < n; i++) {
            if ((kr[i] || kg[i] || kres[i]) && errors++ < 5) printf("suspstress: target %d: suspend %d get_state %d resume %d\n", i, kr[i], kg[i], kres[i]);
            rounds++;
        }
        // every target must move on after its resume (not parked for good)
        if ((rounds / n) % 64 == 0) {
            for (int i = 0; i < n; i++) {
                unsigned long c = atomic_load(&counter[i]);
                double w = now();
                while (atomic_load(&counter[i]) == c && now() - w < limit) usleep(200);
                if (atomic_load(&counter[i]) == c) {
                    stalls++;
                    printf("suspstress: STALL target %d (%s) after %lu rounds: no progress for %.0f ms after its resume\n", i,
                           kind(i), rounds, limit * 1000);
                    struct thread_basic_info bi;
                    mach_msg_type_number_t bc = THREAD_BASIC_INFO_COUNT;
                    if (thread_info(ports[i], THREAD_BASIC_INFO, (thread_info_t)&bi, &bc) == 0)
                        printf("suspstress:   suspend_count %d run_state %d\n", bi.suspend_count, bi.run_state);
                    goto done;
                }
            }
        }
        if (now() - last_report > 5) {
            last_report = now();
            printf("suspstress: %lu rounds (%.0f/s)\n", rounds, rounds / (now() - t0));
        }
    }
done:
    printf("suspstress: %lu rounds, %lu stalls, %lu errors\n", rounds, stalls, errors);
    if (stalls) _exit(1);  // a parked thread would keep the process from exiting cleanly
    atomic_store(&stop, 1);
    for (int i = 0; i < n; i++) pthread_join(th[i], NULL);
    return errors ? 2 : 0;
}
