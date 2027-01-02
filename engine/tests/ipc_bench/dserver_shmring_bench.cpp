// x86Sim Wave R (E6): Multi-process IPC Proof Benchmark comparing:
//   1) Baseline (`darlingserver` stock): AF_UNIX RPC + process_vm_readv/writev copyin/copyout
//      + 4x process_vm_{readv,writev} kqchan 16-byte state accesses per XPC wakeup.
//   2) Wave M2: Inline <= 2 KiB AF_UNIX RPC frames (automatic process_vm_{readv,writev} fallback
//      for > 2 KiB) + 16-byte memfd-backed kqchan atomic shared state.
//   3) dserver-shmring: Lock-free memfd SPSC ring buffer with blocking eventfd wakeup fallback
//      (Linux 6.6.x WSL2 compatible, ZERO busy-spinning honoring Rejected Ledger Inv 168!).
//
// Sweeps payload sizes {64, 256, 1024, 2048, 4096, 16384} bytes, checks exact payload integrity,
// enforces 0 stalls > 10 ms, and reports p50/p95/p99/max latency & E6 Go/No-Go gate (>=2x over M2).
#include "m2_inline_wire.h"

#include <algorithm>
#include <atomic>
#include <cassert>
#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <linux/memfd.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <vector>

namespace {

constexpr uint64_t kStallThresholdNs = 10'000'000ull;  // 10 ms strict WSL2/Linux gate

inline uint64_t now_ns() {
    timespec ts{};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1'000'000'000ull + static_cast<uint64_t>(ts.tv_nsec);
}

int create_memfd(const char *name, size_t size) {
    int fd = static_cast<int>(syscall(SYS_memfd_create, name, MFD_CLOEXEC));
    if (fd < 0) return -1;
    if (ftruncate(fd, static_cast<off_t>(size)) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

bool write_all(int fd, const void *buf, size_t n) {
    const auto *p = static_cast<const uint8_t *>(buf);
    while (n > 0) {
        const ssize_t w = write(fd, p, n);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) return false;
        p += w;
        n -= static_cast<size_t>(w);
    }
    return true;
}

bool read_all(int fd, void *buf, size_t n) {
    auto *p = static_cast<uint8_t *>(buf);
    while (n > 0) {
        const ssize_t r = read(fd, p, n);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) return false;
        p += r;
        n -= static_cast<size_t>(r);
    }
    return true;
}

struct LatencyStats {
    double p50_us = 0.0;
    double p95_us = 0.0;
    double p99_us = 0.0;
    double max_us = 0.0;
    double throughput_kops = 0.0;
    uint64_t stalls_gt_10ms = 0;
    bool integrity_ok = true;
};

LatencyStats summarize(std::vector<uint64_t> &samples, uint64_t total_ns, bool integrity_ok) {
    LatencyStats st{};
    st.integrity_ok = integrity_ok;
    if (samples.empty()) return st;
    for (uint64_t ns : samples) {
        if (ns > kStallThresholdNs) st.stalls_gt_10ms++;
    }
    std::sort(samples.begin(), samples.end());
    auto pct = [&](double q) {
        const size_t idx = std::min<size_t>(samples.size() - 1, static_cast<size_t>(q * static_cast<double>(samples.size())));
        return static_cast<double>(samples[idx]) / 1000.0;
    };
    st.p50_us = pct(0.50);
    st.p95_us = pct(0.95);
    st.p99_us = pct(0.99);
    st.max_us = static_cast<double>(samples.back()) / 1000.0;
    if (total_ns > 0) {
        st.throughput_kops = (static_cast<double>(samples.size()) / (static_cast<double>(total_ns) * 1e-9)) / 1000.0;
    }
    return st;
}

inline uint8_t pattern_byte(uint32_t seq, size_t idx) {
    return static_cast<uint8_t>((seq * 31u + static_cast<uint32_t>(idx) * 17u + 0x5au) & 0xffu);
}

void fill_pattern(uint8_t *buf, size_t len, uint32_t seq) {
    for (size_t i = 0; i < len; i++) buf[i] = pattern_byte(seq, i);
}

bool check_pattern(const uint8_t *buf, size_t len, uint32_t seq, uint8_t xor_mask) {
    for (size_t i = 0; i < len; i++) {
        if (buf[i] != static_cast<uint8_t>(pattern_byte(seq, i) ^ xor_mask)) return false;
    }
    return true;
}

// ---- Transport 1 & 2: Baseline (process_vm_*) vs Wave M2 (inline <= 2 KiB + kqchan memfd) -------

bool cross_vm_read(pid_t pid, uint64_t remote_addr, void *dst, size_t len) {
    iovec l{dst, len};
    iovec r{reinterpret_cast<void *>(static_cast<uintptr_t>(remote_addr)), len};
    return process_vm_readv(pid, &l, 1, &r, 1, 0) == static_cast<ssize_t>(len);
}

bool cross_vm_write(pid_t pid, uint64_t remote_addr, const void *src, size_t len) {
    iovec l{const_cast<void *>(src), len};
    iovec r{reinterpret_cast<void *>(static_cast<uintptr_t>(remote_addr)), len};
    return process_vm_writev(pid, &l, 1, &r, 1, 0) == static_cast<ssize_t>(len);
}

LatencyStats bench_socket_mode(size_t payload_bytes, uint32_t iters, bool wave_m2, bool verify) {
    int sv[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0) std::abort();

    // Shared memfd holding 16-byte kqchan state for Wave M2 (and client-owned VA for baseline kqchan).
    int kq_fd = create_memfd("kqchan_state", 4096);
    if (kq_fd < 0) std::abort();
    auto *kq_shm = static_cast<dserver_kqchan_mach_port_memfd_state_t *>(
        mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, kq_fd, 0));
    if (kq_shm == MAP_FAILED) std::abort();
    std::memset(kq_shm, 0, sizeof(*kq_shm));

    // Client-side payload buffer (known address inherited across fork for process_vm_readv/writev fallback).
    std::vector<uint8_t> client_buf(std::max<size_t>(payload_bytes, 64));
    dserver_kqchan_mach_port_memfd_state_t client_kq{};
    const uint64_t client_buf_va = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(client_buf.data()));
    const uint64_t client_kq_va = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&client_kq));
    const pid_t parent_pid = getpid();
    // B7: Ubuntu 24.04 defaults to kernel.yama.ptrace_scope=1, which blocks child->parent
    // process_vm_{readv,writev} with EPERM unless PR_SET_PTRACER_ANY is granted before fork()!
#ifdef PR_SET_PTRACER
    (void)prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0);
#endif

    const pid_t child = fork();
    if (child < 0) std::abort();
    if (child == 0) {
        // Server process
        close(sv[0]);
        std::vector<uint8_t> scratch(std::max<size_t>(payload_bytes, 64));
        for (uint32_t i = 0; i < iters; i++) {
            dserver_rpc_mach_msg_m2_hdr_t req{};
            if (!read_all(sv[1], &req, sizeof req)) _exit(1);

            const bool use_inline = wave_m2 && ((req.flags & DSERVER_M2_FLAG_INLINE_REQ) != 0) &&
                                    req.send_size <= DSERVER_M2_INLINE_MAX;
            if (use_inline) {
                if (req.send_size > 0 && !read_all(sv[1], scratch.data(), req.send_size)) _exit(2);
            } else {
                if (!cross_vm_read(parent_pid, req.remote_addr, scratch.data(), req.send_size)) _exit(3);
            }

            // Simulate server touching payload (XOR 0x11 so verify proves end-to-end data transfer).
            if (verify) {
                for (size_t b = 0; b < req.send_size; b++) scratch[b] ^= 0x11u;
            } else if (req.send_size > 0) {
                scratch[0] ^= 0x11u;
            }

            // Simulate kqchan armed/thread/seq wakeup update:
            if (wave_m2) {
                // Wave M2: 0 syscalls (atomic memfd shared state).
                uint32_t armed = 1u;
                if (__atomic_compare_exchange_n(&kq_shm->armed, &armed, 0u, false, __ATOMIC_ACQ_REL, __ATOMIC_RELAXED)) {
                    __atomic_fetch_add(&kq_shm->sequence, 1ull, __ATOMIC_RELEASE);
                }
            } else {
                // Baseline darlingserver kqchan.cpp:726-793: 4 separate cross-process syscalls!
                uint32_t armed = 0, thr = 0;
                uint64_t seq_v = 0;
                (void)cross_vm_read(parent_pid, client_kq_va, &armed, sizeof armed);
                (void)cross_vm_read(parent_pid, client_kq_va + 4, &thr, sizeof thr);
                seq_v = i + 1;
                (void)cross_vm_write(parent_pid, client_kq_va + 8, &seq_v, sizeof seq_v);
                armed = 0;
                (void)cross_vm_write(parent_pid, client_kq_va, &armed, sizeof armed);
            }

            dserver_rpc_mach_msg_m2_hdr_t rep = req;
            rep.mach_ret = 0;
            const bool reply_inline = wave_m2 && dserver_m2_can_inline(req.rcv_size, req.flags);
            if (reply_inline) {
                rep.flags |= DSERVER_M2_FLAG_INLINE_REP;
                if (!write_all(sv[1], &rep, sizeof rep)) _exit(4);
                if (req.rcv_size > 0 && !write_all(sv[1], scratch.data(), req.rcv_size)) _exit(5);
            } else {
                rep.flags &= ~DSERVER_M2_FLAG_INLINE_REP;
                if (!cross_vm_write(parent_pid, req.remote_addr, scratch.data(), req.rcv_size)) _exit(6);
                if (!write_all(sv[1], &rep, sizeof rep)) _exit(7);
            }
        }
        close(sv[1]);
        _exit(0);
    }

    // Client process
    close(sv[1]);
    std::vector<uint64_t> lat;
    lat.reserve(iters);
    bool ok = true;

    const uint64_t wall0 = now_ns();
    for (uint32_t i = 0; i < iters; i++) {
        if (verify) fill_pattern(client_buf.data(), payload_bytes, i);
        else client_buf[0] = static_cast<uint8_t>(i & 0xffu);

        if (wave_m2) {
            __atomic_store_n(&kq_shm->thread_port, 7u, __ATOMIC_RELAXED);
            __atomic_store_n(&kq_shm->armed, 1u, __ATOMIC_RELEASE);
        } else {
            client_kq.armed = 1u;
            client_kq.thread_port = 7u;
        }

        const uint64_t t0 = now_ns();
        dserver_rpc_mach_msg_m2_hdr_t req{};
        req.version = DSERVER_M2_WIRE_VERSION;
        req.remote_addr = client_buf_va;
        req.send_size = static_cast<uint32_t>(payload_bytes);
        req.rcv_size = static_cast<uint32_t>(payload_bytes);
        req.seq = i;
        const bool send_inline = wave_m2 && dserver_m2_can_inline(req.send_size, 0u);
        if (send_inline) req.flags |= DSERVER_M2_FLAG_INLINE_REQ;
        if (wave_m2) req.flags |= DSERVER_M2_FLAG_KQCHAN_SHM;

        if (!write_all(sv[0], &req, sizeof req)) { ok = false; break; }
        if (send_inline && !write_all(sv[0], client_buf.data(), payload_bytes)) { ok = false; break; }

        dserver_rpc_mach_msg_m2_hdr_t rep{};
        if (!read_all(sv[0], &rep, sizeof rep)) { ok = false; break; }
        if ((rep.flags & DSERVER_M2_FLAG_INLINE_REP) != 0) {
            if (!read_all(sv[0], client_buf.data(), payload_bytes)) { ok = false; break; }
        }
        const uint64_t t1 = now_ns();
        lat.push_back(t1 - t0);

        if (rep.seq != i || rep.mach_ret != 0) ok = false;
        if (verify && !check_pattern(client_buf.data(), payload_bytes, i, 0x11u)) ok = false;
    }
    const uint64_t wall1 = now_ns();

    close(sv[0]);
    int status = 0;
    waitpid(child, &status, 0);
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) ok = false;
    munmap(kq_shm, 4096);
    close(kq_fd);
    return summarize(lat, wall1 - wall0, ok);
}

// ---- Transport 3: dserver-shmring (memfd SPSC ring + eventfd fallback, ZERO busy-spinning!) -----

bool ring_push(dserver_shmring_lane_t *lane, int wake_efd, int space_efd, const dserver_shmring_pair_t *pair,
               const dserver_shmring_msg_hdr_t &hdr, const uint8_t *payload) {
    const uint32_t rec_len = sizeof(dserver_shmring_msg_hdr_t) + dserver_m2_align8(hdr.payload_len);
    for (;;) {
        const uint32_t head = __atomic_load_n(&lane->head, __ATOMIC_RELAXED);
        const uint32_t tail = __atomic_load_n(&lane->tail, __ATOMIC_ACQUIRE);
        if (DSERVER_SHMRING_CAPACITY - (head - tail) >= rec_len) {
            const uint32_t mask = DSERVER_SHMRING_CAPACITY - 1u;
            const uint32_t pos = head & mask;
            // Write header (handles wrap cleanly)
            const auto *hb = reinterpret_cast<const uint8_t *>(&hdr);
            for (size_t k = 0; k < sizeof(hdr); k++) lane->data[(pos + k) & mask] = hb[k];
            const uint32_t pstart = (pos + static_cast<uint32_t>(sizeof(hdr))) & mask;
            const uint32_t first = std::min<uint32_t>(hdr.payload_len, DSERVER_SHMRING_CAPACITY - pstart);
            if (first > 0) std::memcpy(&lane->data[pstart], payload, first);
            if (hdr.payload_len > first) std::memcpy(&lane->data[0], payload + first, hdr.payload_len - first);

            // SEQ_CST release + Dekker load of consumer_sleeping prevents ARM64 lost-wakeup hangs!
            __atomic_store_n(&lane->head, head + rec_len, __ATOMIC_SEQ_CST);
            if (__atomic_load_n(&lane->consumer_sleeping, __ATOMIC_SEQ_CST) != 0u) {
                uint64_t one = 1;
                if (write(wake_efd, &one, sizeof one) < 0 && errno != EAGAIN) return false;
            }
            return true;
        }
        if (__atomic_load_n(&pair->closed, __ATOMIC_ACQUIRE) != 0u) return false;
        __atomic_store_n(&lane->producer_sleeping, 1u, __ATOMIC_SEQ_CST);
        const uint32_t tail2 = __atomic_load_n(&lane->tail, __ATOMIC_SEQ_CST);
        if (DSERVER_SHMRING_CAPACITY - (head - tail2) >= rec_len) {
            __atomic_store_n(&lane->producer_sleeping, 0u, __ATOMIC_RELAXED);
            continue;
        }
        uint64_t cnt = 0;
        while (read(space_efd, &cnt, sizeof cnt) < 0 && errno == EINTR) {}
        __atomic_store_n(&lane->producer_sleeping, 0u, __ATOMIC_RELAXED);
    }
}

bool ring_pop(dserver_shmring_lane_t *lane, int wake_efd, int space_efd, const dserver_shmring_pair_t *pair,
              dserver_shmring_msg_hdr_t &hdr, std::vector<uint8_t> &payload_out) {
    for (;;) {
        const uint32_t tail = __atomic_load_n(&lane->tail, __ATOMIC_RELAXED);
        const uint32_t head = __atomic_load_n(&lane->head, __ATOMIC_ACQUIRE);
        if (head - tail >= sizeof(dserver_shmring_msg_hdr_t)) {
            const uint32_t mask = DSERVER_SHMRING_CAPACITY - 1u;
            const uint32_t pos = tail & mask;
            auto *hb = reinterpret_cast<uint8_t *>(&hdr);
            for (size_t k = 0; k < sizeof(hdr); k++) hb[k] = lane->data[(pos + k) & mask];
            const uint32_t rec_len = sizeof(dserver_shmring_msg_hdr_t) + dserver_m2_align8(hdr.payload_len);
            if (payload_out.size() < hdr.payload_len) payload_out.resize(hdr.payload_len);
            const uint32_t pstart = (pos + static_cast<uint32_t>(sizeof(hdr))) & mask;
            const uint32_t first = std::min<uint32_t>(hdr.payload_len, DSERVER_SHMRING_CAPACITY - pstart);
            if (first > 0) std::memcpy(payload_out.data(), &lane->data[pstart], first);
            if (hdr.payload_len > first) std::memcpy(payload_out.data() + first, &lane->data[0], hdr.payload_len - first);

            __atomic_store_n(&lane->tail, tail + rec_len, __ATOMIC_SEQ_CST);
            if (__atomic_load_n(&lane->producer_sleeping, __ATOMIC_SEQ_CST) != 0u) {
                uint64_t one = 1;
                if (write(space_efd, &one, sizeof one) < 0 && errno != EAGAIN) return false;
            }
            return true;
        }
        if (__atomic_load_n(&pair->closed, __ATOMIC_ACQUIRE) != 0u) return false;
        // Strict ZERO busy-spin: sleep directly in blocking eventfd read (compatible with WSL2 6.6.x).
        __atomic_store_n(&lane->consumer_sleeping, 1u, __ATOMIC_SEQ_CST);
        const uint32_t head2 = __atomic_load_n(&lane->head, __ATOMIC_SEQ_CST);
        if (head2 - tail >= sizeof(dserver_shmring_msg_hdr_t)) {
            __atomic_store_n(&lane->consumer_sleeping, 0u, __ATOMIC_RELAXED);
            continue;
        }
        uint64_t cnt = 0;
        while (read(wake_efd, &cnt, sizeof cnt) < 0 && errno == EINTR) {}
        __atomic_store_n(&lane->consumer_sleeping, 0u, __ATOMIC_RELAXED);
    }
}

LatencyStats bench_shmring(size_t payload_bytes, uint32_t iters, bool verify) {
    const size_t sz = (sizeof(dserver_shmring_pair_t) + 4095u) & ~4095u;
    int mfd = create_memfd("dserver_shmring", sz);
    if (mfd < 0) std::abort();
    auto *pair = static_cast<dserver_shmring_pair_t *>(mmap(nullptr, sz, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0));
    if (pair == MAP_FAILED) std::abort();
    std::memset(pair, 0, sizeof(*pair));
    pair->magic = DSERVER_SHMRING_MAGIC;
    pair->version = DSERVER_M2_WIRE_VERSION;
    pair->capacity = DSERVER_SHMRING_CAPACITY;

    // 4 blocking eventfds (stock Linux 6.6.x WSL2 compatible; zero io_uring 6.7+ requirement).
    int c2s_wake = eventfd(0, EFD_CLOEXEC);
    int c2s_space = eventfd(0, EFD_CLOEXEC);
    int s2c_wake = eventfd(0, EFD_CLOEXEC);
    int s2c_space = eventfd(0, EFD_CLOEXEC);
    if (c2s_wake < 0 || c2s_space < 0 || s2c_wake < 0 || s2c_space < 0) std::abort();

    const pid_t child = fork();
    if (child < 0) std::abort();
    if (child == 0) {
        std::vector<uint8_t> buf(std::max<size_t>(payload_bytes, 64));
        for (uint32_t i = 0; i < iters; i++) {
            dserver_shmring_msg_hdr_t req{};
            if (!ring_pop(&pair->c2s, c2s_wake, c2s_space, pair, req, buf)) _exit(1);
            if (verify) {
                for (size_t b = 0; b < req.payload_len; b++) buf[b] ^= 0x11u;
            } else if (req.payload_len > 0) {
                buf[0] ^= 0x11u;
            }
            dserver_shmring_msg_hdr_t rep = req;
            rep.status = 0;
            if (!ring_push(&pair->s2c, s2c_wake, s2c_space, pair, rep, buf.data())) _exit(2);
        }
        _exit(0);
    }

    std::vector<uint8_t> tx(std::max<size_t>(payload_bytes, 64));
    std::vector<uint8_t> rx(std::max<size_t>(payload_bytes, 64));
    std::vector<uint64_t> lat;
    lat.reserve(iters);
    bool ok = true;

    const uint64_t wall0 = now_ns();
    for (uint32_t i = 0; i < iters; i++) {
        if (verify) fill_pattern(tx.data(), payload_bytes, i);
        else tx[0] = static_cast<uint8_t>(i & 0xffu);

        const uint64_t t0 = now_ns();
        dserver_shmring_msg_hdr_t req{static_cast<uint32_t>(payload_bytes), i, 0u, 0};
        if (!ring_push(&pair->c2s, c2s_wake, c2s_space, pair, req, tx.data())) { ok = false; break; }
        dserver_shmring_msg_hdr_t rep{};
        if (!ring_pop(&pair->s2c, s2c_wake, s2c_space, pair, rep, rx)) { ok = false; break; }
        const uint64_t t1 = now_ns();
        lat.push_back(t1 - t0);

        if (rep.seq != i || rep.status != 0 || rep.payload_len != payload_bytes) ok = false;
        if (verify && !check_pattern(rx.data(), payload_bytes, i, 0x11u)) ok = false;
    }
    const uint64_t wall1 = now_ns();

    __atomic_store_n(&pair->closed, 1u, __ATOMIC_SEQ_CST);
    uint64_t one = 1;
    if (write(c2s_wake, &one, sizeof one) < 0) {}
    int status = 0;
    waitpid(child, &status, 0);
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) ok = false;

    close(c2s_wake);
    close(c2s_space);
    close(s2c_wake);
    close(s2c_space);
    munmap(pair, sz);
    close(mfd);
    return summarize(lat, wall1 - wall0, ok);
}

}  // namespace

int main(int argc, char **argv) {
    uint32_t iters = 5000;
    bool json_out = false;
    bool verify = false;
    for (int i = 1; i < argc; i++) {
        if (std::strcmp(argv[i], "--iters") == 0 && i + 1 < argc) {
            iters = static_cast<uint32_t>(std::max(10, std::atoi(argv[++i])));
        } else if (std::strcmp(argv[i], "--smoke") == 0) {
            iters = 300;
        } else if (std::strcmp(argv[i], "--json") == 0) {
            json_out = true;
        } else if (std::strcmp(argv[i], "--verify") == 0) {
            verify = true;
        } else {
            std::fprintf(stderr, "usage: dserver_shmring_bench [--iters N] [--smoke] [--verify] [--json]\n");
            return 2;
        }
    }

    const size_t sizes[] = {64, 256, 1024, 2048, 4096, 16384};
    bool all_ok = true;
    uint64_t total_stalls = 0;
    uint64_t shm_stalls = 0;

    if (json_out) std::printf("{\"iters\":%u,\"results\":[", iters);
    else {
        std::printf("%-7s | %-22s | %-22s | %-22s | %-11s | %s\n",
                    "Bytes", "Baseline p50/p99 (us)", "WaveM2 p50/p99 (us)", "ShmRing p50/p99 (us)",
                    "M2/Base", "Shm/M2 (Gate)");
        std::printf("--------+------------------------+------------------------+------------------------+-------------+--------------\n");
    }

    for (size_t si = 0; si < sizeof(sizes) / sizeof(sizes[0]); si++) {
        const size_t sz = sizes[si];
        const LatencyStats base = bench_socket_mode(sz, iters, /*wave_m2=*/false, verify);
        const LatencyStats m2 = bench_socket_mode(sz, iters, /*wave_m2=*/true, verify);
        const LatencyStats shm = bench_shmring(sz, iters, verify);

        const double m2_speedup = m2.p50_us > 0.0 ? base.p50_us / m2.p50_us : 0.0;
        const double shm_p50_ratio = shm.p50_us > 0.0 ? m2.p50_us / shm.p50_us : 0.0;
        const double shm_p99_ratio = shm.p99_us > 0.0 ? m2.p99_us / shm.p99_us : 0.0;
        const bool shm_go = shm_p50_ratio >= 2.0 && shm_p99_ratio >= 2.0 && shm.stalls_gt_10ms == 0;

        total_stalls += base.stalls_gt_10ms + m2.stalls_gt_10ms + shm.stalls_gt_10ms;
        shm_stalls += shm.stalls_gt_10ms;
        if (!base.integrity_ok || !m2.integrity_ok || !shm.integrity_ok) all_ok = false;

        if (json_out) {
            std::printf(
                "%s{\"bytes\":%zu,\"baseline\":{\"p50_us\":%.2f,\"p99_us\":%.2f,\"stalls_gt_10ms\":%llu},"
                "\"wave_m2\":{\"p50_us\":%.2f,\"p99_us\":%.2f,\"stalls_gt_10ms\":%llu,\"speedup_vs_base\":%.2f},"
                "\"shmring\":{\"p50_us\":%.2f,\"p99_us\":%.2f,\"stalls_gt_10ms\":%llu,\"speedup_vs_m2\":%.2f,\"e6_go\":%s}}",
                si ? "," : "", sz, base.p50_us, base.p99_us, static_cast<unsigned long long>(base.stalls_gt_10ms),
                m2.p50_us, m2.p99_us, static_cast<unsigned long long>(m2.stalls_gt_10ms), m2_speedup,
                shm.p50_us, shm.p99_us, static_cast<unsigned long long>(shm.stalls_gt_10ms), shm_p50_ratio,
                shm_go ? "true" : "false");
        } else {
            std::printf("%-7zu | %8.2f / %8.2f    | %8.2f / %8.2f    | %8.2f / %8.2f    | %9.2fx  | %.2fx (%s)\n",
                        sz, base.p50_us, base.p99_us, m2.p50_us, m2.p99_us, shm.p50_us, shm.p99_us,
                        m2_speedup, shm_p50_ratio, shm_go ? "GO" : "M2-WIN");
        }
    }

    if (json_out) {
        std::printf("],\"integrity_ok\":%s,\"shm_stalls_gt_10ms\":%llu,\"total_stalls_gt_10ms\":%llu}\n",
                    all_ok ? "true" : "false", static_cast<unsigned long long>(shm_stalls),
                    static_cast<unsigned long long>(total_stalls));
    } else {
        std::printf("\nE6 Summary: integrity=%s shm_stalls_gt_10ms=%llu total_stalls_gt_10ms=%llu\n",
                    all_ok ? "PASS" : "FAIL", static_cast<unsigned long long>(shm_stalls),
                    static_cast<unsigned long long>(total_stalls));
    }
    // L4: gate exit code on integrity + shmring 0-stall invariant (so noisy runners don't flake on slow baseline arm).
    return (all_ok && shm_stalls == 0) ? 0 : 1;
}
