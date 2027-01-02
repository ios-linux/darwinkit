// Wave T (E3 / FEAT-T-A64): Static scanner & in-place binary patcher for Apple `dyld_sim_shared_cache_arm64`.
// Scans every executable mapping (and sibling `.01`/`.02`/etc. subcaches) for:
//   - mrs tpidrro_el0
//   - BOTH mrs tpidr_el0 (reads) AND msr tpidr_el0 (writes)
//   - svc #0x80 (Darwin) and svc #0xfffe (Darling x86-64 Linux)
//   - mrs cntpct_el0 / cntvct_el0 / cntfrq_el0
// Reports exact unique 4 KiB and 16 KiB page counts and enforces the E3 `< 2,000` unique-page gate.
#include "dyld_cache_scanner.h"

#include <algorithm>
#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <string>
#include <unordered_set>
#include <vector>

namespace a64native {

namespace {

inline uint32_t rd_u32(const uint8_t* p) {
    uint32_t v = 0;
    std::memcpy(&v, p, 4);
    return v;
}

inline uint64_t rd_u64(const uint8_t* p) {
    uint64_t v = 0;
    std::memcpy(&v, p, 8);
    return v;
}

inline void wr_u32(uint8_t* p, uint32_t v) {
    std::memcpy(p, &v, 4);
}

bool parse_dyld_mappings(const uint8_t* data, size_t len, std::string* magic_out,
                         std::vector<DyldMappingInfo>* mappings_out, uint32_t* subcache_count_out) {
    if (!data || len < 0x20u) return false;
    if (std::memcmp(data, "dyld_v1", 7) != 0) return false;
    if (magic_out) {
        size_t n = 0;
        while (n < 16u && data[n] != 0) ++n;
        magic_out->assign(reinterpret_cast<const char*>(data), n);
    }
    const uint32_t mapping_offset = rd_u32(data + 0x10u);
    const uint32_t mapping_count = rd_u32(data + 0x14u);
    if (mapping_count == 0 || mapping_count > 1024u) return false;
    const uint64_t table_end = static_cast<uint64_t>(mapping_offset) + static_cast<uint64_t>(mapping_count) * 32ull;
    if (table_end > len) return false;

    mappings_out->clear();
    mappings_out->reserve(mapping_count);
    for (uint32_t i = 0; i < mapping_count; ++i) {
        const uint8_t* m = data + mapping_offset + static_cast<size_t>(i) * 32u;
        DyldMappingInfo info{};
        info.address = rd_u64(m + 0);
        info.size = rd_u64(m + 8);
        info.file_offset = rd_u64(m + 16);
        info.max_prot = rd_u32(m + 24);
        info.init_prot = rd_u32(m + 28);
        mappings_out->push_back(info);
    }
    if (subcache_count_out) {
        // Apple dyld_cache_header subCacheArrayCount lives at 0x1C4 when mappingOffset >= 0x1C8.
        if (mapping_offset >= 0x1C8u && len >= 0x1C8u) {
            *subcache_count_out = rd_u32(data + 0x1C4u);
        } else {
            *subcache_count_out = 0;
        }
    }
    return true;
}

void scan_single_cache_image(uint8_t* data, size_t len, bool apply_patch, PatchPolicy policy, bool patch_timers,
                             DyldScanReport* report, std::unordered_set<uint64_t>* tls_pages_4k,
                             std::unordered_set<uint64_t>* tls_pages_16k,
                             std::unordered_set<uint64_t>* patch_pages_4k,
                             std::unordered_set<uint64_t>* patch_pages_16k, uint32_t* subcache_count_out) {
    std::string magic;
    std::vector<DyldMappingInfo> mappings;
    if (!parse_dyld_mappings(data, len, &magic, &mappings, subcache_count_out)) return;

    if (!report->valid_header) {
        report->valid_header = true;
        report->magic = magic;
    }
    report->subcaches_scanned += 1;

    constexpr uint32_t kVmProtExecute = 0x4u;
    for (const auto& m : mappings) {
        if ((m.init_prot & kVmProtExecute) == 0) continue;
        if (m.file_offset >= len) continue;
        const uint64_t avail = std::min<uint64_t>(m.size, len - m.file_offset);
        const uint64_t aligned = avail & ~3ull;
        if (aligned == 0) continue;

        report->exec_mappings += 1;
        report->exec_bytes += aligned;
        report->total_insns += aligned / 4ull;

        for (uint64_t off = 0; off < aligned; off += 4ull) {
            const uint64_t foff = m.file_offset + off;
            const uint64_t va = m.address + off;
            const uint32_t insn = rd_u32(data + foff);
            const SiteKind kind = classify_insn(insn);
            if (kind == SiteKind::None) continue;

            bool is_tls = false;
            switch (kind) {
                case SiteKind::MrsTpidrroEl0:
                    report->mrs_tpidrro_el0 += 1;
                    is_tls = true;
                    break;
                case SiteKind::MrsTpidrEl0:
                    report->mrs_tpidr_el0 += 1;
                    is_tls = true;
                    break;
                case SiteKind::MsrTpidrEl0:
                    report->msr_tpidr_el0 += 1;
                    is_tls = true;
                    break;
                case SiteKind::SvcDarwin0x80:
                    report->svc_darwin_0x80 += 1;
                    break;
                case SiteKind::SvcDarling0xFFFE:
                    report->svc_darling_0xfffe += 1;
                    break;
                case SiteKind::SvcOther:
                    report->svc_other += 1;
                    break;
                case SiteKind::MrsCntpctEl0:
                    report->mrs_cntpct_el0 += 1;
                    break;
                case SiteKind::MrsCntvctEl0:
                    report->mrs_cntvct_el0 += 1;
                    break;
                case SiteKind::MrsCntfrqEl0:
                    report->mrs_cntfrq_el0 += 1;
                    break;
                case SiteKind::None:
                    break;
            }
            if (is_tls) {
                tls_pages_4k->insert(va >> 12);
                tls_pages_16k->insert(va >> 14);
            }

            uint32_t replacement = 0;
            if (compute_patch_insn(insn, policy, patch_timers, &replacement)) {
                patch_pages_4k->insert(va >> 12);
                patch_pages_16k->insert(va >> 14);
                report->patched_insns += 1;
                if (apply_patch) {
                    wr_u32(data + foff, replacement);
                }
                if (report->patches.size() < 262144u) {
                    report->patches.push_back(PatchRecord{foff, va, insn, replacement, kind});
                }
            }
        }
    }
}

bool read_file_bytes(const std::string& path, std::vector<uint8_t>* out) {
    std::ifstream f(path, std::ios::binary | std::ios::ate);
    if (!f) return false;
    const std::streampos sz = f.tellg();
    if (sz <= 0) return false;
    out->resize(static_cast<size_t>(sz));
    f.seekg(0, std::ios::beg);
    return static_cast<bool>(f.read(reinterpret_cast<char*>(out->data()), sz));
}

bool write_file_bytes(const std::string& path, const std::vector<uint8_t>& buf) {
    std::ofstream f(path, std::ios::binary | std::ios::trunc);
    if (!f) return false;
    f.write(reinterpret_cast<const char*>(buf.data()), static_cast<std::streamsize>(buf.size()));
    return static_cast<bool>(f);
}

} // namespace

DyldScanReport scan_and_optionally_patch_buffer(uint8_t* data, size_t len, bool apply_patch, PatchPolicy policy,
                                                bool patch_timers, uint64_t page_gate_limit) {
    DyldScanReport report{};
    report.page_gate_limit = page_gate_limit;
    std::unordered_set<uint64_t> tls_4k, tls_16k, patch_4k, patch_16k;
    uint32_t subcaches = 0;
    scan_single_cache_image(data, len, apply_patch, policy, patch_timers, &report, &tls_4k, &tls_16k, &patch_4k,
                            &patch_16k, &subcaches);
    report.unique_tls_pages_4k = tls_4k.size();
    report.unique_tls_pages_16k = tls_16k.size();
    report.unique_patch_pages_4k = patch_4k.size();
    report.unique_patch_pages_16k = patch_16k.size();
    report.e3_page_gate_pass = report.valid_header && (report.unique_patch_pages_4k < page_gate_limit);
    return report;
}

DyldScanReport scan_dyld_cache_file(const std::string& path, const std::string& patch_out_path, PatchPolicy policy,
                                    bool patch_timers, uint64_t page_gate_limit) {
    DyldScanReport report{};
    report.page_gate_limit = page_gate_limit;

    std::vector<uint8_t> main_buf;
    if (!read_file_bytes(path, &main_buf)) return report;

    std::unordered_set<uint64_t> tls_4k, tls_16k, patch_4k, patch_16k;
    uint32_t declared_subcaches = 0;
    const bool apply_patch = !patch_out_path.empty();
    scan_single_cache_image(main_buf.data(), main_buf.size(), apply_patch, policy, patch_timers, &report, &tls_4k,
                            &tls_16k, &patch_4k, &patch_16k, &declared_subcaches);
    if (apply_patch && report.valid_header) {
        (void)write_file_bytes(patch_out_path, main_buf);
    }

    // Also scan sibling `.01`, `.02`, ... split subcaches if present on disk.
    const uint32_t probe_limit = declared_subcaches > 0 ? std::min<uint32_t>(declared_subcaches, 64u) : 16u;
    for (uint32_t idx = 1; idx <= probe_limit; ++idx) {
        char suffix[16];
        std::snprintf(suffix, sizeof(suffix), ".%02u", idx);
        const std::string sub_path = path + suffix;
        std::vector<uint8_t> sub_buf;
        if (!read_file_bytes(sub_path, &sub_buf)) {
            if (declared_subcaches == 0) break;
            continue;
        }
        uint32_t ignored = 0;
        scan_single_cache_image(sub_buf.data(), sub_buf.size(), apply_patch, policy, patch_timers, &report, &tls_4k,
                                &tls_16k, &patch_4k, &patch_16k, &ignored);
        if (apply_patch) {
            (void)write_file_bytes(patch_out_path + suffix, sub_buf);
        }
    }

    report.unique_tls_pages_4k = tls_4k.size();
    report.unique_tls_pages_16k = tls_16k.size();
    report.unique_patch_pages_4k = patch_4k.size();
    report.unique_patch_pages_16k = patch_16k.size();
    report.e3_page_gate_pass = report.valid_header && (report.unique_patch_pages_4k < page_gate_limit);
    return report;
}

// Builds a minimal valid synthetic `dyld_sim_shared_cache_arm64` buffer for unit & CLI self-tests.
std::vector<uint8_t> build_synthetic_dyld_cache(uint32_t exec_pages_4k, bool include_data_decoy) {
    const uint32_t mapping_offset = 0x100u;
    const uint32_t mapping_count = include_data_decoy ? 2u : 1u;
    const uint64_t text_file_off = 0x1000u;
    const uint64_t text_size = static_cast<uint64_t>(exec_pages_4k) * 4096ull;
    const uint64_t data_file_off = text_file_off + text_size;
    const uint64_t data_size = include_data_decoy ? 4096ull : 0ull;

    std::vector<uint8_t> buf(static_cast<size_t>(data_file_off + data_size), 0u);
    std::memcpy(buf.data(), "dyld_v1   arm64", 15);
    wr_u32(buf.data() + 0x10u, mapping_offset);
    wr_u32(buf.data() + 0x14u, mapping_count);

    // Mapping 0: __TEXT (r-x = 5)
    uint8_t* m0 = buf.data() + mapping_offset;
    const uint64_t text_va = 0x180000000ull;
    std::memcpy(m0 + 0, &text_va, 8);
    std::memcpy(m0 + 8, &text_size, 8);
    std::memcpy(m0 + 16, &text_file_off, 8);
    wr_u32(m0 + 24, 5u);
    wr_u32(m0 + 28, 5u);

    if (include_data_decoy) {
        // Mapping 1: __DATA (rw- = 3, NOT executable — decoys here must NOT be counted or patched!)
        uint8_t* m1 = m0 + 32;
        const uint64_t data_va = text_va + text_size;
        std::memcpy(m1 + 0, &data_va, 8);
        std::memcpy(m1 + 8, &data_size, 8);
        std::memcpy(m1 + 16, &data_file_off, 8);
        wr_u32(m1 + 24, 3u);
        wr_u32(m1 + 28, 3u);
        wr_u32(buf.data() + data_file_off + 0, encode_mrs_tpidrro_el0(0));
        wr_u32(buf.data() + data_file_off + 4, encode_mrs_tpidr_el0(1));
        wr_u32(buf.data() + data_file_off + 8, encode_msr_tpidr_el0(2));
    }

    // Populate executable pages with representative TLS, SVC, and timer instructions.
    for (uint32_t p = 0; p < exec_pages_4k; ++p) {
        uint8_t* pg = buf.data() + text_file_off + static_cast<size_t>(p) * 4096u;
        wr_u32(pg + 0, encode_mrs_tpidrro_el0(static_cast<uint8_t>(p & 15u)));
        if (p % 2u == 0u) wr_u32(pg + 4, encode_mrs_tpidr_el0(8));
        if (p % 3u == 0u) wr_u32(pg + 8, encode_msr_tpidr_el0(9));
        if (p % 4u == 0u) wr_u32(pg + 12, kSvcDarwin0x80);
        if (p % 5u == 0u) wr_u32(pg + 16, kSvcDarling0xFFFE);
        if (p % 6u == 0u) wr_u32(pg + 20, encode_mrs_cntpct_el0(0));
    }
    return buf;
}

} // namespace a64native

#ifndef A64NATIVE_LIBRARY_ONLY
static void print_report(const a64native::DyldScanReport& r, bool json) {
    if (json) {
        std::printf(
            "{\"valid_header\":%s,\"magic\":\"%s\",\"subcaches_scanned\":%u,\"exec_mappings\":%u,"
            "\"exec_bytes\":%" PRIu64 ",\"total_insns\":%" PRIu64 ","
            "\"mrs_tpidrro_el0\":%" PRIu64 ",\"mrs_tpidr_el0\":%" PRIu64 ",\"msr_tpidr_el0\":%" PRIu64 ","
            "\"svc_darwin_0x80\":%" PRIu64 ",\"svc_darling_0xfffe\":%" PRIu64 ",\"svc_other\":%" PRIu64 ","
            "\"mrs_cntpct_el0\":%" PRIu64 ",\"mrs_cntvct_el0\":%" PRIu64 ",\"mrs_cntfrq_el0\":%" PRIu64 ","
            "\"patched_insns\":%" PRIu64 ",\"unique_tls_pages_4k\":%" PRIu64 ",\"unique_tls_pages_16k\":%" PRIu64 ","
            "\"unique_patch_pages_4k\":%" PRIu64 ",\"unique_patch_pages_16k\":%" PRIu64 ","
            "\"page_gate_limit\":%" PRIu64 ",\"e3_page_gate_pass\":%s}\n",
            r.valid_header ? "true" : "false", r.magic.c_str(), r.subcaches_scanned, r.exec_mappings, r.exec_bytes,
            r.total_insns, r.mrs_tpidrro_el0, r.mrs_tpidr_el0, r.msr_tpidr_el0, r.svc_darwin_0x80, r.svc_darling_0xfffe,
            r.svc_other, r.mrs_cntpct_el0, r.mrs_cntvct_el0, r.mrs_cntfrq_el0, r.patched_insns, r.unique_tls_pages_4k,
            r.unique_tls_pages_16k, r.unique_patch_pages_4k, r.unique_patch_pages_16k, r.page_gate_limit,
            r.e3_page_gate_pass ? "true" : "false");
    } else {
        std::printf(
            "a64native_dyld_scan: magic='%s' subcaches=%u exec_mappings=%u exec_bytes=%" PRIu64 "\n"
            "  TLS:    mrs_tpidrro_el0=%" PRIu64 " mrs_tpidr_el0(R)=%" PRIu64 " msr_tpidr_el0(W)=%" PRIu64 "\n"
            "  SVC:    svc#0x80=%" PRIu64 " svc#0xfffe=%" PRIu64 " svc_other=%" PRIu64 "\n"
            "  Timers: cntpct=%" PRIu64 " cntvct=%" PRIu64 " cntfrq=%" PRIu64 "\n"
            "  Pages:  unique_patch_4k=%" PRIu64 " unique_patch_16k=%" PRIu64 " gate(<%" PRIu64 ")=%s\n",
            r.magic.c_str(), r.subcaches_scanned, r.exec_mappings, r.exec_bytes, r.mrs_tpidrro_el0, r.mrs_tpidr_el0,
            r.msr_tpidr_el0, r.svc_darwin_0x80, r.svc_darling_0xfffe, r.svc_other, r.mrs_cntpct_el0, r.mrs_cntvct_el0,
            r.mrs_cntfrq_el0, r.unique_patch_pages_4k, r.unique_patch_pages_16k, r.page_gate_limit,
            r.e3_page_gate_pass ? "PASS" : "FAIL");
    }
}

int main(int argc, char** argv) {
    bool json = false;
    bool self_test = false;
    bool patch_timers = false;
    uint64_t page_gate = 2000;
    a64native::PatchPolicy policy = a64native::PatchPolicy::DirectTpidrSwap;
    std::string input_path;
    std::string patch_out;

    for (int i = 1; i < argc; ++i) {
        const std::string arg = argv[i];
        if (arg == "--json") json = true;
        else if (arg == "--self-test") self_test = true;
        else if (arg == "--patch-timers") patch_timers = true;
        else if (arg == "--trap-all") policy = a64native::PatchPolicy::TrapAll;
        else if (arg == "--page-gate" && i + 1 < argc) page_gate = std::strtoull(argv[++i], nullptr, 10);
        else if (arg == "--patch-out" && i + 1 < argc) patch_out = argv[++i];
        else if (arg == "--help" || arg == "-h") {
            std::printf("Usage: a64native_dyld_scan [--self-test] [--json] [--patch-out PATH] [--patch-timers] [--trap-all] [--page-gate N] <dyld_shared_cache>\n");
            return 0;
        } else if (input_path.empty()) {
            input_path = arg;
        }
    }

    if (self_test) {
        auto buf = a64native::build_synthetic_dyld_cache(12, true);
        const auto r = a64native::scan_and_optionally_patch_buffer(buf.data(), buf.size(), true, policy, true, page_gate);
        print_report(r, json);
        const bool ok = r.valid_header && r.mrs_tpidrro_el0 == 12 && r.mrs_tpidr_el0 == 6 && r.msr_tpidr_el0 == 4 &&
                        r.svc_darwin_0x80 == 3 && r.svc_darling_0xfffe == 3 && r.mrs_cntpct_el0 == 2 &&
                        r.unique_patch_pages_4k == 12 && r.e3_page_gate_pass;
        return ok ? 0 : 1;
    }

    if (input_path.empty()) {
        std::fprintf(stderr, "error: missing dyld shared cache path (or pass --self-test)\n");
        return 2;
    }

    const auto r = a64native::scan_dyld_cache_file(input_path, patch_out, policy, patch_timers, page_gate);
    print_report(r, json);
    return r.valid_header ? (r.e3_page_gate_pass ? 0 : 3) : 1;
}
#endif
