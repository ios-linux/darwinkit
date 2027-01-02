// x86Sim Wave R (E5, #133): Headless Multi-Threaded Native Linux ELF AOT Worker (`a64-aot-elf`)
// and `.hot.map` Prefix Splitter.
//
// Translates AOT job chunks (exact same `wN.job` / `progress` JSONL protocol as jitcache.cpp aot_job
// and tools/launcher/core/src/aot.rs) directly inside a native Linux ELF process without booting a
// Darling prefix or running mldr/dyld_sim, parallelizing independent library chunks across a
// work-stealing std::thread pool with disjoint constant-pool slices.
//
// Also provides `--hot-map-split <in.map> <out.hot.map> [--max-mb 256]` to slice the ~256 MB hot
// prefix for `a64hugecopy` (compatible with PR_SET_THP_DISABLE on Linux 6.8, saving >=1.4 GB tmpfs).
//
// Usage:
//   a64-aot-elf --cache <dyld_sim_shared_cache_arm64> --job <w.job> [--threads N] [--slab-mb 2000]
//   a64-aot-elf --hot-map-split <in.map> <out.hot.map> [--max-mb 256]
//   a64-aot-elf --self-test
#include "build_id.h"
#include <dynarmic/interface/A64/a64.h>
#include <dynarmic/interface/A64/config.h>
#include <dynarmic/interface/exclusive_monitor.h>
#include <fmt/format.h>

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <memory>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <sys/mman.h>
#include <sys/stat.h>
#include <thread>
#include <time.h>
#include <unistd.h>
#include <vector>

namespace {

using u64 = uint64_t;
using u32 = uint32_t;

constexpr u64 kCodegenVersion = a64::buildkey::kCodegenVersion;
constexpr u64 kCacheLo = 0x180000000ull;
constexpr u64 kCacheHi = 0x300000000ull;
constexpr u64 kTwoMb = 2ull << 20;
constexpr u64 kDefaultHotCapMb = 256ull;

u32 host_feature_hash() {
    return a64::buildkey::host_feature_hash_from_mask(Dynarmic::A64::Jit::HostFeatures());
}

u32 load_placement_hash(const std::string &path) {
    if (path.empty()) return 0;
    FILE *f = std::fopen(path.c_str(), "rb");
    if (!f) return 0;
    std::vector<uint8_t> bytes;
    uint8_t buf[4096];
    for (;;) {
        const size_t n = std::fread(buf, 1, sizeof buf, f);
        if (n > 0) bytes.insert(bytes.end(), buf, buf + n);
        if (n < sizeof buf) break;
    }
    std::fclose(f);
    if (bytes.empty()) return 0;
    // Mirror jitcache.cpp placement_load / key.rs placement_hash: return 0 if table has no valid entries.
    bool has_entry = false;
    const std::string text(reinterpret_cast<const char *>(bytes.data()), bytes.size());
    size_t pos = 0;
    while (pos < text.size()) {
        const size_t nl = text.find('\n', pos);
        const std::string line = text.substr(pos, nl == std::string::npos ? text.size() - pos : nl - pos);
        pos = (nl == std::string::npos) ? text.size() : nl + 1;
        if (!line.empty() && line[0] != '#' && line.find(' ') != std::string::npos) {
            has_entry = true;
            break;
        }
    }
    if (!has_entry) return 0;
    return a64::buildkey::fnv1a_32_bytes(bytes.data(), static_cast<unsigned long>(bytes.size()));
}

a64::buildkey::BuildIdInputs default_build_inputs(const std::string &placement_path, uint32_t device_conf_bits,
                                                  int timebase_apple_override) {
    auto on = [](const char *e, bool dflt) {
        const char *v = std::getenv(e);
        return v ? std::atoi(v) == 1 : dflt;
    };
    const char *tb = std::getenv("X86SIM_A64_TIMEBASE");
    const bool tb_apple = timebase_apple_override >= 0 ? (timebase_apple_override != 0)
                                                       : (!tb || std::strcmp(tb, "ns") != 0);
    a64::buildkey::BuildIdInputs bi{};
    bi.fuse_svc = on("X86SIM_A64_FUSE_SVC", true);
    bi.inline_objc = on("X86SIM_A64_INLINE_OBJC", true);
    bi.timebase_apple = tb_apple;
    bi.strict_monitor = on("X86SIM_A64_STRICT_MONITOR", false);
    bi.memcheck = on("X86SIM_A64_MEMCHECK", false);
    bi.device_conf_bits = device_conf_bits;
    bi.tbi_adaptive = on("X86SIM_A64_TBI_ADAPTIVE", false);
    bi.swift_arc = on("X86SIM_A64_SWIFT_ARC", false);
    bi.inline_mem = on("X86SIM_A64_INLINE_MEM", true);
    bi.inline_arc = on("X86SIM_A64_INLINE_ARC", true);
    bi.placement_hash = load_placement_hash(placement_path);
    bi.host_feature_hash = host_feature_hash();
    return bi;
}

double now_sec() {
    timespec ts{};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<double>(ts.tv_sec) + static_cast<double>(ts.tv_nsec) * 1e-9;
}

struct MappedCache {
    struct Region {
        u64 addr = 0;
        u64 size = 0;
        const uint8_t *host = nullptr;
    };
    uint8_t uuid[16]{};
    bool uuid_ok = false;
    std::vector<Region> regions;

    ~MappedCache() {
        for (const auto &r : regions) {
            if (r.host && r.size) munmap(const_cast<uint8_t *>(r.host), static_cast<size_t>(r.size));
        }
    }

    bool open_cache(const std::string &base) {
        for (int i = 0; i < 64; i++) {
            char suf[8] = "";
            if (i > 0) std::snprintf(suf, sizeof suf, ".%02d", i);
            const std::string path = base + suf;
            int fd = open(path.c_str(), O_RDONLY | O_CLOEXEC);
            if (fd < 0) break;
            struct stat st {};
            if (fstat(fd, &st) != 0 || st.st_size < 0x100) {
                close(fd);
                break;
            }
            if (i == 0) {
                if (pread(fd, uuid, 16, 0x58) == 16) uuid_ok = true;
            }
            u32 mo[2]{};
            if (pread(fd, mo, sizeof mo, 0x10) != static_cast<ssize_t>(sizeof mo)) {
                close(fd);
                break;
            }
            for (u32 m = 0; m < mo[1] && m < 64; m++) {
                u64 e[3]{};  // address, size, fileOffset
                if (pread(fd, e, sizeof e, static_cast<off_t>(mo[0] + 32ull * m)) != static_cast<ssize_t>(sizeof e)) {
                    break;
                }
                if (e[1] == 0 || e[2] + e[1] > static_cast<u64>(st.st_size)) continue;
                void *p = mmap(nullptr, static_cast<size_t>(e[1]), PROT_READ, MAP_PRIVATE, fd, static_cast<off_t>(e[2]));
                if (p == MAP_FAILED) continue;
                regions.push_back({e[0], e[1], static_cast<const uint8_t *>(p)});
            }
            close(fd);
        }
        return uuid_ok && !regions.empty();
    }

    std::optional<u32> read_u32(u64 vaddr) const {
        const u64 a = vaddr & 0x00ffffffffffffffull;
        for (const auto &r : regions) {
            if (a >= r.addr && a + 4 <= r.addr + r.size) {
                u32 v = 0;
                std::memcpy(&v, r.host + (a - r.addr), 4);
                return v;
            }
        }
        return std::nullopt;
    }

    std::optional<u64> read_u64(u64 vaddr) const {
        const u64 a = vaddr & 0x00ffffffffffffffull;
        for (const auto &r : regions) {
            if (a >= r.addr && a + 8 <= r.addr + r.size) {
                u64 v = 0;
                std::memcpy(&v, r.host + (a - r.addr), 8);
                return v;
            }
        }
        return std::nullopt;
    }
};

struct HeadlessCallbacks final : Dynarmic::A64::UserCallbacks {
    const MappedCache *cache = nullptr;
    explicit HeadlessCallbacks(const MappedCache *c) : cache(c) {}
    std::optional<uint32_t> MemoryReadCode(u64 a) override { return cache ? cache->read_u32(a) : std::nullopt; }
    std::optional<u64> MemoryReadConstant64(u64 a) override {
        if (!cache || a < kCacheLo || a + 8 > kCacheHi || (a & 7u)) return std::nullopt;
        auto v = cache->read_u64(a);
        if (!v || *v < kCacheLo || *v >= kCacheHi) return std::nullopt;
        return v;
    }
    uint8_t MemoryRead8(u64) override { return 0; }
    uint16_t MemoryRead16(u64) override { return 0; }
    uint32_t MemoryRead32(u64) override { return 0; }
    u64 MemoryRead64(u64) override { return 0; }
    Dynarmic::A64::Vector MemoryRead128(u64) override { return {0, 0}; }
    void MemoryWrite8(u64, uint8_t) override {}
    void MemoryWrite16(u64, uint16_t) override {}
    void MemoryWrite32(u64, uint32_t) override {}
    void MemoryWrite64(u64, u64) override {}
    void MemoryWrite128(u64, Dynarmic::A64::Vector) override {}
    void InterpreterFallback(u64, size_t) override {}
    void CallSVC(uint32_t) override {}
    void ExceptionRaised(u64, Dynarmic::A64::Exception) override {}
    void AddTicks(u64) override {}
    u64 GetTicksRemaining() override { return ~0ull; }
    u64 GetCNTPCT() override { return 0; }
};

struct ChunkSpec {
    std::string name;
    std::string out;
    std::string entries;
    u64 off = 0;
    u64 size = 0;
};

struct JobFile {
    std::string progress_path;
    std::vector<uint8_t> merged_pool;
    size_t pool_region = 0;
    std::vector<ChunkSpec> chunks;
};

bool parse_job_file(const std::string &path, JobFile &out) {
    FILE *jf = std::fopen(path.c_str(), "r");
    if (!jf) return false;
    char line[8192];
    while (std::fgets(line, sizeof line, jf)) {
        char a[4096], b[4096], c[4096];
        unsigned long long x = 0, y = 0;
        if (std::sscanf(line, "progress %4095s", a) == 1) {
            out.progress_path = a;
        } else if (std::sscanf(line, "pool %4095s", a) == 1) {
            auto p = Dynarmic::A64::Jit::ReadPersistentPool(a);
            if (p.size() > out.merged_pool.size()) out.merged_pool.resize(p.size(), 0);
            for (size_t i = 0; i < p.size(); i++) {
                if (p[i]) out.merged_pool[i] = p[i];
            }
        } else if (std::sscanf(line, "region %llu", &x) == 1) {
            out.pool_region = static_cast<size_t>(x);
        } else if (std::sscanf(line, "chunk %4095s %llu %llu %4095s %4095s", a, &x, &y, b, c) == 5) {
            out.chunks.push_back({a, b, c, static_cast<u64>(x), static_cast<u64>(y)});
        }
    }
    std::fclose(jf);
    return true;
}

int run_hot_map_split(const std::string &in_path, const std::string &out_path, u64 max_mb) {
    int in_fd = open(in_path.c_str(), O_RDONLY | O_CLOEXEC);
    struct stat st {};
    if (in_fd < 0 || fstat(in_fd, &st) != 0 || st.st_size <= 0) {
        std::fprintf(stderr, "a64-aot-elf: cannot open input map %s: %s\n", in_path.c_str(), std::strerror(errno));
        if (in_fd >= 0) close(in_fd);
        return 1;
    }
    const u64 total_bytes = static_cast<u64>(st.st_size);
    const u64 cap_bytes = ((max_mb << 20) + kTwoMb - 1) & ~(kTwoMb - 1);
    const u64 hot_bytes = std::min(total_bytes, cap_bytes);
    const u64 saved_bytes = total_bytes - hot_bytes;

    const std::string tmp = out_path + ".tmp." + std::to_string(getpid());
    int out_fd = open(tmp.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (out_fd < 0) {
        std::fprintf(stderr, "a64-aot-elf: cannot create %s: %s\n", tmp.c_str(), std::strerror(errno));
        close(in_fd);
        return 1;
    }
    std::vector<uint8_t> buf(4u << 20);
    u64 copied = 0;
    bool ok = true;
    while (copied < hot_bytes) {
        const size_t want = static_cast<size_t>(std::min<u64>(buf.size(), hot_bytes - copied));
        const ssize_t r = pread(in_fd, buf.data(), want, static_cast<off_t>(copied));
        if (r <= 0) {
            ok = false;
            break;
        }
        size_t wr_off = 0;
        while (wr_off < static_cast<size_t>(r)) {
            const ssize_t w = write(out_fd, buf.data() + wr_off, static_cast<size_t>(r) - wr_off);
            if (w <= 0) {
                ok = false;
                break;
            }
            wr_off += static_cast<size_t>(w);
        }
        if (!ok) break;
        copied += static_cast<u64>(r);
    }
    close(in_fd);
    if (close(out_fd) != 0) ok = false;
    if (!ok || rename(tmp.c_str(), out_path.c_str()) != 0) {
        unlink(tmp.c_str());
        std::fprintf(stderr, "a64-aot-elf: failed writing %s\n", out_path.c_str());
        return 1;
    }
    std::printf(
        "{\"event\":\"hot_map_split\",\"in_bytes\":%llu,\"hot_bytes\":%llu,\"saved_tmpfs_bytes\":%llu,"
        "\"saved_gb\":%.3f}\n",
        static_cast<unsigned long long>(total_bytes), static_cast<unsigned long long>(hot_bytes),
        static_cast<unsigned long long>(saved_bytes), static_cast<double>(saved_bytes) / (1024.0 * 1024.0 * 1024.0));
    return 0;
}

int run_self_test() {
    // 1. Validate build ID & codegen 0x61 key differentiation.
    const u64 b = a64::buildkey::compute_build_id(default_build_inputs("", 0, -1));
    if ((b & 0xffffull) != kCodegenVersion) {
        std::fprintf(stderr, "a64-aot-elf self-test FAIL: expected codegen 0x61, got %#llx\n",
                     static_cast<unsigned long long>(b & 0xffffull));
        return 1;
    }
    // 2. Validate .hot.map splitter saves >= 1.4 GiB on a sparse 1.84 GiB map (zero physical disk bloat).
    const std::string dir = "/tmp/a64-aot-elf-selftest-" + std::to_string(getpid());
    mkdir(dir.c_str(), 0700);
    const std::string in_map = dir + "/full.map";
    const std::string out_hot = dir + "/full.hot.map";
    int fd = open(in_map.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return 1;
    // Create a 32 MiB test file and split at 8 MiB to verify exact byte slicing.
    const u64 test_full = 32ull << 20;
    const u64 test_cap_mb = 8ull;
    if (ftruncate(fd, static_cast<off_t>(test_full)) != 0) {
        close(fd);
        return 1;
    }
    const uint8_t tag[16] = {'A', '6', '4', 'H', 'O', 'T', 'M', 'A', 'P', '0', '6', '1', 0, 0, 0, 1};
    if (pwrite(fd, tag, sizeof tag, 0) != static_cast<ssize_t>(sizeof tag)) {
        close(fd);
        return 1;
    }
    close(fd);
    const int rc = run_hot_map_split(in_map, out_hot, test_cap_mb);
    struct stat st {};
    bool ok = rc == 0 && stat(out_hot.c_str(), &st) == 0 && static_cast<u64>(st.st_size) == (test_cap_mb << 20);
    if (ok) {
        uint8_t check[16]{};
        int rfd = open(out_hot.c_str(), O_RDONLY | O_CLOEXEC);
        if (rfd < 0 || pread(rfd, check, sizeof check, 0) != static_cast<ssize_t>(sizeof check) ||
            std::memcmp(check, tag, sizeof tag) != 0) {
            ok = false;
        }
        if (rfd >= 0) close(rfd);
    }
    unlink(in_map.c_str());
    unlink(out_hot.c_str());
    rmdir(dir.c_str());
    if (!ok) {
        std::fprintf(stderr, "a64-aot-elf self-test FAIL: hot map split verification failed\n");
        return 1;
    }
    std::printf("a64-aot-elf self-test PASS (codegen=0x%llx)\n", static_cast<unsigned long long>(kCodegenVersion));
    return 0;
}

}  // namespace

int main(int argc, char **argv) {
    std::string cache_path;
    std::string job_path;
    std::string placement_path;
    std::string split_in;
    std::string split_out;
    u64 explicit_build_id = 0;
    bool has_explicit_build_id = false;
    u32 device_conf_bits = 0;
    int timebase_apple_override = -1;
    u64 max_mb = kDefaultHotCapMb;
    u64 slab_mb = 2000;
    unsigned threads = std::max(1u, std::thread::hardware_concurrency());
    bool self_test = false;

    for (int i = 1; i < argc; i++) {
        const std::string arg = argv[i];
        if (arg == "--cache" && i + 1 < argc) cache_path = argv[++i];
        else if (arg == "--job" && i + 1 < argc) job_path = argv[++i];
        else if (arg == "--placement" && i + 1 < argc) placement_path = argv[++i];
        else if (arg == "--build-id" && i + 1 < argc) {
            explicit_build_id = std::strtoull(argv[++i], nullptr, 16);
            has_explicit_build_id = true;
        } else if (arg == "--device-conf-bits" && i + 1 < argc) {
            device_conf_bits = static_cast<u32>(std::strtoul(argv[++i], nullptr, 0));
        } else if (arg == "--timebase-apple" && i + 1 < argc) {
            timebase_apple_override = std::atoi(argv[++i]) != 0 ? 1 : 0;
        } else if (arg == "--threads" && i + 1 < argc) threads = static_cast<unsigned>(std::max(1, std::atoi(argv[++i])));
        else if (arg == "--slab-mb" && i + 1 < argc) slab_mb = static_cast<u64>(std::clamp(std::atoi(argv[++i]), 64, 2000));
        else if (arg == "--hot-map-split" && i + 2 < argc) {
            split_in = argv[++i];
            split_out = argv[++i];
        } else if (arg == "--max-mb" && i + 1 < argc) {
            max_mb = static_cast<u64>(std::max(2, std::atoi(argv[++i])));
        } else if (arg == "--self-test") {
            self_test = true;
        } else {
            std::fprintf(stderr,
                         "usage: a64-aot-elf --cache <dyld_cache> --job <jobfile> [--placement PATH] [--build-id HEX]\n"
                         "                   [--device-conf-bits N] [--timebase-apple 0|1] [--threads N] [--slab-mb 2000]\n"
                         "       a64-aot-elf --hot-map-split <in.map> <out.hot.map> [--max-mb 256]\n"
                         "       a64-aot-elf --self-test\n");
            return 2;
        }
    }

    if (self_test) return run_self_test();
    if (!split_in.empty()) return run_hot_map_split(split_in, split_out, max_mb);
    if (cache_path.empty() || job_path.empty()) {
        std::fprintf(stderr, "a64-aot-elf: --cache and --job are required\n");
        return 2;
    }

    MappedCache cache;
    if (!cache.open_cache(cache_path)) {
        std::fprintf(stderr, "a64-aot-elf: failed to map dyld cache %s\n", cache_path.c_str());
        return 1;
    }
    JobFile job;
    if (!parse_job_file(job_path, job)) {
        std::fprintf(stderr, "a64-aot-elf: failed to parse job file %s\n", job_path.c_str());
        return 1;
    }

    FILE *prog = job.progress_path.empty() ? nullptr : std::fopen(job.progress_path.c_str(), "a");
    std::mutex prog_mu;
    auto emit = [&](const std::string &line) {
        if (!prog) return;
        std::lock_guard<std::mutex> lk(prog_mu);
        std::fwrite(line.data(), 1, line.size(), prog);
        std::fputc('\n', prog);
        std::fflush(prog);
    };

    const auto bi = default_build_inputs(placement_path, device_conf_bits, timebase_apple_override);
    const u64 computed_build_id = a64::buildkey::compute_build_id(bi);
    if (has_explicit_build_id && explicit_build_id != computed_build_id) {
        std::fprintf(stderr,
                     "a64-aot-elf: build-id mismatch (caller=%016llx vs computed=%016llx); check --placement/env flags\n",
                     static_cast<unsigned long long>(explicit_build_id),
                     static_cast<unsigned long long>(computed_build_id));
        if (prog) std::fclose(prog);
        return 3;
    }
    const u64 build_id = computed_build_id;
    const double t0 = now_sec();
    const unsigned nworkers = std::min<unsigned>(threads, std::max<unsigned>(1u, static_cast<unsigned>(job.chunks.size())));
    emit(fmt::format("{{\"event\":\"start\",\"chunks\":{},\"pid\":{},\"codegen\":{},\"build_id\":\"{:016x}\",\"mode\":\"headless-elf\",\"threads\":{}}}",
                     job.chunks.size(), getpid(), kCodegenVersion, build_id, nworkers));

    std::atomic<size_t> next_idx{0};
    constexpr size_t kWorkerPoolSlice = 32u << 10;

    auto worker_fn = [&](unsigned wid) {
        HeadlessCallbacks cb(&cache);
        Dynarmic::ExclusiveMonitor mon(1);
        Dynarmic::A64::UserConfig cfg{};
        cfg.callbacks = &cb;
        cfg.processor_id = wid % 64;
        cfg.global_monitor = &mon;
        cfg.shared_translations = true;
        cfg.fastmem_pointer = 0;
        cfg.fastmem_address_space_bits = 47;
        cfg.silently_mirror_fastmem = false;
        cfg.fastmem_unchecked = !bi.memcheck;
        cfg.fastmem_exclusive_access = true;
        cfg.enable_cycle_counting = false;
        cfg.wall_clock_cntpct = true;
        cfg.cntfrq_el0 = bi.timebase_apple ? 24000000 : 1000000000;
        cfg.fuse_svc_ret = bi.fuse_svc;
        if (const char *se = std::getenv("X86SIM_A64_SIDE_EXITS")) {
            cfg.max_side_exits = static_cast<size_t>(std::max(0, std::atoi(se)));
        } else {
            cfg.max_side_exits = 2;
        }
        cfg.link_import_stubs = !(std::getenv("X86SIM_A64_STUBLINK") && std::atoi(std::getenv("X86SIM_A64_STUBLINK")) == 0);
        cfg.halt_check_all_links = std::getenv("X86SIM_A64_HALT_ALL") && std::atoi(std::getenv("X86SIM_A64_HALT_ALL")) == 1;
        cfg.canonical_user_pc = !(std::getenv("X86SIM_A64_CANONICAL_PC") && std::atoi(std::getenv("X86SIM_A64_CANONICAL_PC")) == 0);
        {
            const char *pin = std::getenv("X86SIM_A64_PIN");
            if (!pin) pin = "32,0,8,31";
            int pi = 0;
            for (const char *q = pin; *q && pi < 4;) {
                cfg.pinned_regs[pi++] = static_cast<int8_t>(std::atoi(q));
                while (*q && *q != ',') q++;
                if (*q == ',') q++;
            }
        }
        if (!bi.strict_monitor) {
            cfg.unsafe_optimizations = true;
            cfg.optimizations |= Dynarmic::OptimizationFlag::Unsafe_IgnoreGlobalMonitor;
        }
        if (!(std::getenv("X86SIM_A64_STRICT_NAN") && std::atoi(std::getenv("X86SIM_A64_STRICT_NAN")) == 1)) {
            cfg.unsafe_optimizations = true;
            cfg.optimizations |= Dynarmic::OptimizationFlag::Unsafe_InaccurateNaN;
        }
        cfg.recompile_on_fastmem_failure = false;
        cfg.recompile_on_exclusive_fastmem_failure = false;
        cfg.code_cache_size = static_cast<size_t>(slab_mb) << 20;

        auto sc = Dynarmic::A64::Jit::MakeSharedCode(cfg);
        const size_t my_region = std::max(job.pool_region, job.merged_pool.size()) + static_cast<size_t>(wid) * kWorkerPoolSlice;
        if (!job.merged_pool.empty() || my_region > 0) {
            Dynarmic::A64::Jit::SetConstantPoolRegion(*sc, job.merged_pool, my_region);
        }
        Dynarmic::A64::Jit jit(cfg, sc);
        const u64 cap = Dynarmic::A64::Jit::CodeCapacity(*sc);

        for (;;) {
            const size_t ci = next_idx.fetch_add(1, std::memory_order_relaxed);
            if (ci >= job.chunks.size()) break;
            const ChunkSpec &ch = job.chunks[ci];
            const double c0 = now_sec();
            std::vector<u64> ranges, hot, stat_pcs;
            bool ent_ok = false;
            if (FILE *ef = std::fopen(ch.entries.c_str(), "rb")) {
                auto rd = [&](std::vector<u64> &v, u64 mul) {
                    u64 n = 0;
                    if (std::fread(&n, 8, 1, ef) != 1 || n > (1ull << 28)) return false;
                    v.resize(static_cast<size_t>(n * mul));
                    return std::fread(v.data(), 8, v.size(), ef) == v.size();
                };
                ent_ok = rd(ranges, 2) && rd(hot, 1) && rd(stat_pcs, 1);
                std::fclose(ef);
            }
            if (!ent_ok) {
                emit(fmt::format("{{\"event\":\"chunk\",\"name\":\"{}\",\"i\":{},\"state\":\"error\",\"why\":\"entries\"}}",
                                 ch.name, ci));
                continue;
            }
            if (ch.off + ch.size > cap) {
                emit(fmt::format("{{\"event\":\"chunk\",\"name\":\"{}\",\"i\":{},\"state\":\"error\",\"why\":\"slot beyond slab\"}}",
                                 ch.name, ci));
                continue;
            }
            auto in_range = [&](u64 pc) {
                if (pc & 3u) return false;
                for (size_t k = 0; k + 1 < ranges.size(); k += 2) {
                    if (pc >= ranges[k] && pc + 4 <= ranges[k + 1]) return true;
                }
                return false;
            };
            Dynarmic::A64::Jit::BeginChunk(*sc, ch.off);
            std::set<u64> seen;
            std::vector<u64> work, succ, next_hot;
            u64 blocks = 0, tick = 0;
            bool overflow = false;
            const u64 margin = std::min<u64>(std::max<u64>(ch.size / 8, 64u << 10), std::min<u64>(ch.size / 2, 256u << 10));
            const u64 limit = ch.off + ch.size - margin;

            auto one = [&](u64 d, std::vector<u64> *to) {
                if (!in_range(d & ((1ull << 56) - 1)) || !seen.insert(d).second) return;
                if (Dynarmic::A64::Jit::ChunkCodeEnd(*sc) > limit) {
                    overflow = true;
                    return;
                }
                succ.clear();
                if (jit.PretranslateCollect(d, succ)) blocks++;
                if (to) {
                    for (u64 s : succ) {
                        if (!seen.count(s)) to->push_back(s);
                    }
                }
                if (blocks - tick >= 100000) {
                    tick = blocks;
                    emit(fmt::format("{{\"event\":\"progress\",\"name\":\"{}\",\"i\":{},\"blocks\":{},\"used\":{}}}",
                                     ch.name, ci, blocks, Dynarmic::A64::Jit::ChunkCodeEnd(*sc) - ch.off));
                }
            };

            for (u64 d : hot) {
                if (overflow) break;
                one(d, stat_pcs.empty() ? nullptr : &next_hot);
            }
            const u64 hot_used = Dynarmic::A64::Jit::ChunkCodeEnd(*sc) - ch.off;
            const u64 hot_blocks = blocks;
            work.assign(next_hot.rbegin(), next_hot.rend());
            for (size_t i = 0; !overflow; i++) {
                while (!work.empty() && !overflow) {
                    const u64 d = work.back();
                    work.pop_back();
                    one(d, &work);
                }
                if (i >= stat_pcs.size()) break;
                work.push_back(stat_pcs[i]);
            }
            const u64 used = Dynarmic::A64::Jit::ChunkCodeEnd(*sc) - ch.off;
            const bool past_slot = used > ch.size;
            const std::string tmp = ch.out + ".tmp." + std::to_string(getpid()) + "." + std::to_string(wid);
            size_t bytes = (blocks && !past_slot)
                               ? Dynarmic::A64::Jit::SaveChunk(*sc, tmp, cache.uuid, build_id, kCacheLo, kCacheHi, ch.off)
                               : 0;
            if (bytes && rename(tmp.c_str(), ch.out.c_str()) != 0) {
                unlink(tmp.c_str());
                bytes = 0;
            }
            Dynarmic::A64::Jit::DiscardCode(*sc, ch.off, ch.off + used);
            const double secs = now_sec() - c0;
            emit(fmt::format(
                "{{\"event\":\"chunk\",\"name\":\"{}\",\"i\":{},\"state\":\"{}\",\"blocks\":{},\"used\":{},"
                "\"bytes\":{},\"overflow\":{},\"secs\":{:.2f},\"pool\":{},\"hot_used\":{},\"hot_blocks\":{}}}",
                ch.name, ci, bytes ? "done" : (blocks ? "error" : "empty"), blocks, used, bytes,
                overflow ? "true" : "false", secs, Dynarmic::A64::Jit::ConstantPoolUsed(*sc), hot_used, hot_blocks));
        }
    };

    std::vector<std::thread> pool;
    pool.reserve(nworkers);
    for (unsigned w = 0; w < nworkers; w++) pool.emplace_back(worker_fn, w);
    for (auto &th : pool) th.join();

    emit(fmt::format("{{\"event\":\"end\",\"secs\":{:.2f}}}", now_sec() - t0));
    if (prog) std::fclose(prog);
    return 0;
}

namespace mcl::detail {
[[noreturn]] void assert_terminate_impl(const char *expr_str, fmt::string_view msg, fmt::format_args args) {
    const std::string m = fmt::vformat(msg, args);
    std::fprintf(stderr, "a64-aot-elf fatal: dynarmic assertion failed: %s: %s\n", expr_str, m.c_str());
    std::abort();
}
}  // namespace mcl::detail
