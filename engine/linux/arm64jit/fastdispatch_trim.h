// The shared emitter owns one FastDispatch table for its lifetime. The address
// is only a hint: never discard pages using an unverified earlier mapping.
#pragma once

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace a64 {

// Manual Linux 6.11+ PROCMAP_QUERY ABI (104 bytes) so Ubuntu 24.04 (6.8 UAPI headers) still activates fast-path ioctl.
struct FastDispatchProcmapQuery {
    uint64_t size;
    uint64_t query_flags;
    uint64_t query_addr;
    uint64_t vma_start;
    uint64_t vma_end;
    uint64_t vma_flags;
    uint64_t vma_page_size;
    uint64_t vma_offset;
    uint64_t inode;
    uint32_t dev_major;
    uint32_t dev_minor;
    uint32_t vma_name_size;
    uint32_t build_id_size;
    uint64_t vma_name_addr;
    uint64_t build_id_addr;
};
static_assert(sizeof(FastDispatchProcmapQuery) == 104);

struct FastDispatchTrim {
    static constexpr char name[] = "[anon:a64:fastdispatch]";
    static constexpr unsigned long kProcmapQuery = 0xc0686611ul;
    static constexpr uint64_t kVmaReadable = 0x01;
    static constexpr uint64_t kVmaWritable = 0x02;
    unsigned long lo = 0, hi = 0;
    long cached_pid = 0;

    // Finds the FastDispatch table mapping(s) outside the shared emitter lock (so /proc/self/maps I/O
    // never stalls active JIT threads) and returns them into `out`. Uses PROCMAP_QUERY on Linux 6.11+.
    template <typename Vec>
    void find(FILE *maps, Vec &out) {
        out.clear();
        const long pid = syscall(SYS_getpid);
        if (pid != cached_pid) {
            lo = hi = 0;
            cached_pid = pid;
        }
        if (lo) {
            FastDispatchProcmapQuery q{};
            char label[sizeof name]{};
            q.size = sizeof q;
            q.query_addr = lo;
            q.vma_name_addr = reinterpret_cast<uint64_t>(label);
            q.vma_name_size = sizeof label;
            if (ioctl(fileno(maps), kProcmapQuery, &q) == 0 &&
                q.vma_start == lo && q.vma_end == hi && !q.inode &&
                q.vma_flags == (kVmaReadable | kVmaWritable) &&
                q.vma_name_size == sizeof name && memcmp(label, name, sizeof name) == 0) {
                out.emplace_back(lo, hi);
                return;
            }
        }
        lo = hi = 0;
        int found = 0;
        char *line = nullptr;
        size_t capacity = 0;
        while (getline(&line, &capacity, maps) >= 0) {
            if (!strstr(line, name)) continue;
            unsigned long a, b;
            int path = 0;
            if (sscanf(line, "%lx-%lx rw-p %*s %*s 0 %n", &a, &b, &path) != 2 || !path || a >= b) continue;
            line[strcspn(line, "\n")] = 0;
            if (strcmp(line + path, name) != 0) continue;
            out.emplace_back(a, b);
            lo = a;
            hi = b;
            found++;
        }
        free(line);
        if (found != 1 || ferror(maps)) lo = hi = 0;
    }
};
}  // namespace a64
