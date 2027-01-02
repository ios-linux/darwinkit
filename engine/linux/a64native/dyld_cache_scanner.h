// Wave T (E3 / FEAT-T-A64): Shared public API for `dyld_sim_shared_cache_arm64` scanner & binary patcher.
#pragma once

#include "a64_insn_codec.h"

#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

namespace a64native {

struct DyldMappingInfo {
    uint64_t address = 0;
    uint64_t size = 0;
    uint64_t file_offset = 0;
    uint32_t max_prot = 0;
    uint32_t init_prot = 0;
};

struct PatchRecord {
    uint64_t file_offset = 0;
    uint64_t vm_addr = 0;
    uint32_t old_insn = 0;
    uint32_t new_insn = 0;
    SiteKind kind = SiteKind::None;
};

struct DyldScanReport {
    bool valid_header = false;
    std::string magic;
    uint32_t subcaches_scanned = 0;
    uint32_t exec_mappings = 0;
    uint64_t exec_bytes = 0;
    uint64_t total_insns = 0;

    uint64_t mrs_tpidrro_el0 = 0;
    uint64_t mrs_tpidr_el0 = 0;
    uint64_t msr_tpidr_el0 = 0;
    uint64_t svc_darwin_0x80 = 0;
    uint64_t svc_darling_0xfffe = 0;
    uint64_t svc_other = 0;
    uint64_t mrs_cntpct_el0 = 0;
    uint64_t mrs_cntvct_el0 = 0;
    uint64_t mrs_cntfrq_el0 = 0;

    uint64_t patched_insns = 0;
    uint64_t unique_tls_pages_4k = 0;
    uint64_t unique_tls_pages_16k = 0;
    uint64_t unique_patch_pages_4k = 0;
    uint64_t unique_patch_pages_16k = 0;
    uint64_t page_gate_limit = 2000;
    bool e3_page_gate_pass = false;

    std::vector<PatchRecord> patches;
};

DyldScanReport scan_and_optionally_patch_buffer(uint8_t* data, size_t len, bool apply_patch, PatchPolicy policy,
                                                bool patch_timers, uint64_t page_gate_limit);
DyldScanReport scan_dyld_cache_file(const std::string& path, const std::string& patch_out_path, PatchPolicy policy,
                                    bool patch_timers, uint64_t page_gate_limit);
std::vector<uint8_t> build_synthetic_dyld_cache(uint32_t exec_pages_4k, bool include_data_decoy);

} // namespace a64native
