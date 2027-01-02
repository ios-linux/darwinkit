// x86Sim Wave O2 (E1, #125): Swift nominal type Kind IDs and sound dynamic auto-discovery for
// _searchConformancesByMangledTypeName (swiftscan.cpp).
//
// Keeps pure, dependency-free kind-resolution and node-matching logic in a standalone header so
// both libarm64jit (swiftscan.cpp) and host C++ unit tests (engine/tests/arm64jit/swiftscan_test.cpp)
// exercise the exact same implementation.
#pragma once

#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <unordered_map>
#include <unordered_set>

namespace a64::swiftscan {

// Swift 5/6 / iOS 26/27 ABI MetadataKind values (swift/ABI/MetadataValues.h).
constexpr uint16_t kMetadataKindClass = 0x0000u;
constexpr uint16_t kMetadataKindStruct = 0x0200u;
constexpr uint16_t kMetadataKindEnum = 0x0201u;
constexpr uint16_t kMetadataKindOptional = 0x0202u;

// Swift ABI ContextDescriptorKind (low 5 bits of TypeContextDescriptor::Flags).
constexpr uint32_t kDescKindClass = 16u;
constexpr uint32_t kDescKindStruct = 17u;
constexpr uint32_t kDescKindEnum = 18u;
constexpr uint32_t kDescFlagHasImportInfo = 1u << 18;

// Demangle::Node::PayloadKind (swift/Demangling/Demangle.h).
constexpr uint8_t kPayloadTwoChildren = 2u;
constexpr uint8_t kPayloadText = 3u;
constexpr uint8_t kPayloadManyChildren = 5u;

// iOS 27.x libswiftCore Demangle::Node::Kind defaults (shifted +1 relative to Swift 6.2).
// Struct and Enum also initialize to the Swift 5/6/iOS 26/27 ABI MetadataKind IDs (0x200 / 0x201 / 0x202)
// so g_kind_struct / g_kind_enum are NEVER 0, and dynamic auto-discovery promotes the live runtime's
// exact Demangle::Node::Kind ordinals on the first verified conformance walk or mangled-type probe.
constexpr uint16_t kDefaultKindIdent = 104u;
constexpr uint16_t kDefaultKindClass = 26u;
constexpr uint16_t kDefaultKindStruct = kMetadataKindStruct;      // 0x200
constexpr uint16_t kDefaultKindEnum = kMetadataKindEnum;          // 0x201
constexpr uint16_t kDefaultKindOptional = kMetadataKindOptional;  // 0x202

struct Want {
    const char *p = nullptr;
    uint64_t n = 0;
};

enum class DiscoveredRole : uint8_t {
    None = 0,
    Class = 1,
    Struct = 2,
    Enum = 3,
    Optional = 4,
};

struct DiscoveryResult {
    DiscoveredRole role = DiscoveredRole::None;
    uint16_t node_kind = 0;
    uint16_t ident_kind = 0;
    bool newly_discovered = false;
};

struct KindEvidence {
    uint64_t class_hits = 0;
    uint64_t struct_hits = 0;
    uint64_t enum_hits = 0;
    uint64_t other_hits = 0;
    uint64_t walks = 0;
    uint32_t empty_walks = 0;
    uint16_t consistent_ident_kind = 0;
    bool ident_mismatch = false;
    // Track up to 4 distinct nominal name hashes so promotion requires >=3 distinct names (never single-walk!).
    uint64_t distinct_names[4]{};
    uint32_t distinct_count = 0;
};

constexpr uint32_t kMinConfirmDistinctNames = 3u;
constexpr uint32_t kDescKindProtocol = 3u;

inline constexpr uint64_t fnv1a_name_hash(const char *p, uint64_t n) {
    uint64_t h = 14695981039346656037ull;
    for (uint64_t i = 0; i < n; i++) {
        h = (h ^ static_cast<uint8_t>(p[i])) * 1099511628211ull;
    }
    return h;
}

// Thread-safe Swift kind registry: lock-free atomic reads on the hot path, mutex-guarded evidence
// updates only on uncached/undiscovered Demangle::Node::Kind values.
class SwiftKindTable {
public:
    SwiftKindTable() = default;

    // Non-zero defaults: never regress to 0.
    std::atomic<uint16_t> kind_ident{kDefaultKindIdent};
    std::atomic<uint16_t> kind_class{kDefaultKindClass};
    std::atomic<uint16_t> kind_struct{kDefaultKindStruct};
    std::atomic<uint16_t> kind_enum{kDefaultKindEnum};
    std::atomic<uint16_t> kind_optional{kDefaultKindOptional};

    // Dynamically discovered live-runtime Demangle::Node::Kind ordinals (e.g., iOS 26/27/28+ shifts).
    std::atomic<uint16_t> dyn_kind_ident{0};
    std::atomic<uint16_t> dyn_kind_class{0};
    std::atomic<uint16_t> dyn_kind_struct{0};
    std::atomic<uint16_t> dyn_kind_enum{0};
    std::atomic<uint16_t> dyn_kind_optional{0};

    // Address of swift_getTypeByMangledNameInContext (if resolved from libswiftCore) for diagnostics.
    std::atomic<uint64_t> mangled_ctx_sym{0};

    static uint16_t parse_kind_override(const char *s) {
        if (!s || !*s) return 0;
        char *end = nullptr;
        const unsigned long v = std::strtoul(s, &end, 0);
        if (end == s || *end != '\0' || v == 0 || v > 0xfffful) return 0;
        return static_cast<uint16_t>(v);
    }

    // Applies optional env overrides (never allows overriding to 0).
    void apply_overrides(const char *s_struct, const char *s_enum, const char *s_opt,
                         const char *s_ident, const char *s_class) {
        if (uint16_t v = parse_kind_override(s_struct)) {
            kind_struct.store(v, std::memory_order_release);
            dyn_kind_struct.store(v, std::memory_order_release);
        }
        if (uint16_t v = parse_kind_override(s_enum)) {
            kind_enum.store(v, std::memory_order_release);
            dyn_kind_enum.store(v, std::memory_order_release);
        }
        if (uint16_t v = parse_kind_override(s_opt)) {
            kind_optional.store(v, std::memory_order_release);
            dyn_kind_optional.store(v, std::memory_order_release);
        }
        if (uint16_t v = parse_kind_override(s_ident)) {
            kind_ident.store(v, std::memory_order_release);
            dyn_kind_ident.store(v, std::memory_order_release);
        }
        if (uint16_t v = parse_kind_override(s_class)) {
            kind_class.store(v, std::memory_order_release);
            dyn_kind_class.store(v, std::memory_order_release);
        }
    }

    bool is_ident_kind(uint16_t k) const {
        if (k == 0) return false;
        if (k == kind_ident.load(std::memory_order_acquire)) return true;
        const uint16_t dyn = dyn_kind_ident.load(std::memory_order_acquire);
        return dyn != 0 && k == dyn;
    }

    bool is_nominal_kind(uint16_t k) const {
        if (k == 0) return false;
        if (k == kMetadataKindStruct || k == kMetadataKindEnum || k == kMetadataKindOptional) return true;
        if (k == kind_class.load(std::memory_order_acquire) ||
            k == kind_struct.load(std::memory_order_acquire) ||
            k == kind_enum.load(std::memory_order_acquire) ||
            k == kind_optional.load(std::memory_order_acquire)) {
            return true;
        }
        const uint16_t dc = dyn_kind_class.load(std::memory_order_acquire);
        const uint16_t ds = dyn_kind_struct.load(std::memory_order_acquire);
        const uint16_t de = dyn_kind_enum.load(std::memory_order_acquire);
        const uint16_t dop = dyn_kind_optional.load(std::memory_order_acquire);
        return (dc != 0 && k == dc) || (ds != 0 && k == ds) || (de != 0 && k == de) || (dop != 0 && k == dop);
    }

    // Sound online auto-discovery from complete linear conformance walks (B5 hardened).
    // A candidate Demangle::Node::Kind is promoted ONLY when:
    //   1) Not already negatively cached (rejected) or already known,
    //   2) other_hits == 0 (never matched a Protocol descriptor of the same name),
    //   3) exclusively one nominal ContextDescriptorKind (16=Class, 17=Struct, 18=Enum),
    //   4) >= kMinConfirmDistinctNames (3) DISTINCT matching nominal names observed across walks,
    //   5) consistent child1_ident_kind across all confirming walks, AND
    //   6) NEVER overwrites an already-pinned/discovered nominal slot (prevents TypeAlias poisoning!).
    // Non-nominal/ambiguous kinds are negatively cached immediately so misses never trigger repeated 346K scans.
    DiscoveryResult observe_walk_evidence(uint16_t node_kind, uint16_t child1_ident_kind, uint64_t name_hash,
                                          uint64_t class_hits, uint64_t struct_hits,
                                          uint64_t enum_hits, uint64_t other_hits) {
        if (node_kind == 0) return {};

        std::lock_guard<std::mutex> lk(mu_);
        if (rejected_.count(node_kind) != 0) return {};

        KindEvidence &ev = evidence_[node_kind];
        ev.class_hits += class_hits;
        ev.struct_hits += struct_hits;
        ev.enum_hits += enum_hits;
        ev.other_hits += other_hits;
        ev.walks++;

        const uint64_t total_nominal = class_hits + struct_hits + enum_hits;
        if (total_nominal == 0 && other_hits == 0) {
            ev.empty_walks++;
            if (ev.empty_walks >= kMinConfirmDistinctNames) rejected_.insert(node_kind);
            return {};
        }

        if (child1_ident_kind != 0) {
            if (ev.consistent_ident_kind == 0) ev.consistent_ident_kind = child1_ident_kind;
            else if (ev.consistent_ident_kind != child1_ident_kind) ev.ident_mismatch = true;
        }

        const int active_buckets = (ev.class_hits > 0 ? 1 : 0) + (ev.struct_hits > 0 ? 1 : 0) + (ev.enum_hits > 0 ? 1 : 0);
        if (ev.other_hits != 0 || active_buckets > 1 || ev.ident_mismatch) {
            rejected_.insert(node_kind);
            return {};
        }
        if (active_buckets != 1) return {};

        if (name_hash != 0 && ev.distinct_count < 4u) {
            bool seen = false;
            for (uint32_t i = 0; i < ev.distinct_count; i++) {
                if (ev.distinct_names[i] == name_hash) {
                    seen = true;
                    break;
                }
            }
            if (!seen) ev.distinct_names[ev.distinct_count++] = name_hash;
        }
        if (ev.distinct_count < kMinConfirmDistinctNames) return {};

        const uint16_t cur_dyn_ident = dyn_kind_ident.load(std::memory_order_relaxed);
        if (child1_ident_kind != 0 && !is_ident_kind(child1_ident_kind)) {
            if (cur_dyn_ident == 0) {
                dyn_kind_ident.store(child1_ident_kind, std::memory_order_release);
            } else if (cur_dyn_ident != child1_ident_kind) {
                rejected_.insert(node_kind);
                return {};
            }
        }

        if (ev.struct_hits > 0) {
            const uint16_t prev = dyn_kind_struct.load(std::memory_order_relaxed);
            if (prev != 0 && prev != node_kind) {
                rejected_.insert(node_kind);
                return {};
            }
            const bool fresh = prev != node_kind;
            dyn_kind_struct.store(node_kind, std::memory_order_release);
            return {DiscoveredRole::Struct, node_kind, child1_ident_kind, fresh};
        }
        if (ev.enum_hits > 0) {
            const uint16_t prev_enum = dyn_kind_enum.load(std::memory_order_relaxed);
            if (prev_enum == 0 || prev_enum == node_kind) {
                const bool fresh = prev_enum != node_kind;
                dyn_kind_enum.store(node_kind, std::memory_order_release);
                return {DiscoveredRole::Enum, node_kind, child1_ident_kind, fresh};
            }
            const uint16_t prev_opt = dyn_kind_optional.load(std::memory_order_relaxed);
            if (prev_opt != 0 && prev_opt != node_kind) {
                rejected_.insert(node_kind);
                return {};
            }
            const bool fresh = prev_opt != node_kind;
            dyn_kind_optional.store(node_kind, std::memory_order_release);
            return {DiscoveredRole::Optional, node_kind, child1_ident_kind, fresh};
        }
        if (ev.class_hits > 0) {
            const uint16_t prev = dyn_kind_class.load(std::memory_order_relaxed);
            if (prev != 0 && prev != node_kind) {
                rejected_.insert(node_kind);
                return {};
            }
            const bool fresh = prev != node_kind;
            dyn_kind_class.store(node_kind, std::memory_order_release);
            return {DiscoveredRole::Class, node_kind, child1_ident_kind, fresh};
        }
        return {};
    }

    bool is_rejected(uint16_t node_kind) const {
        std::lock_guard<std::mutex> lk(mu_);
        return rejected_.count(node_kind) != 0;
    }

    bool already_known(uint16_t node_kind) const { return is_nominal_kind(node_kind) || is_rejected(node_kind); }

private:
    mutable std::mutex mu_;
    std::unordered_map<uint16_t, KindEvidence> evidence_;
    std::unordered_set<uint16_t> rejected_;
};

// Pure node name extractor shared by swiftscan.cpp and unit tests.
// MemReader must provide: u8 rd_u8(u64), u16 rd_u16(u64), u64 rd_u64(u64), const char *ptr(u64).
template <typename MemReader>
inline Want extract_node_name(uint64_t node, const SwiftKindTable &kinds, const MemReader &mem,
                              bool any_kind = false, uint16_t *out_child1_kind = nullptr) {
    if (!node) return {};
    if (mem.rd_u8(node + 18) != kPayloadTwoChildren) return {};
    const uint16_t k = mem.rd_u16(node + 16);
    if (!any_kind && !kinds.is_nominal_kind(k)) return {};
    const uint64_t name = mem.rd_u64(node + 8);
    if (!name || mem.rd_u8(name + 18) != kPayloadText) return {};
    const uint16_t ck = mem.rd_u16(name + 16);
    if (out_child1_kind) *out_child1_kind = ck;
    if (!any_kind && !kinds.is_ident_kind(ck)) return {};
    const uint64_t len = mem.rd_u64(name + 8);
    if (!len || len > 4096) return {};
    const uint64_t str_addr = mem.rd_u64(name);
    if (!str_addr) return {};
    return {mem.ptr(str_addr), len};
}

// Pure descriptor matcher: returns false ONLY when _contextDescriptorMatchesMangling(td, node)
// is guaranteed to return false.
template <typename MemReader>
inline bool descriptor_may_match(uint64_t td, const Want &w, const MemReader &mem) {
    if (!w.p) return true;
    const uint32_t flags = mem.rd_u32(td);
    const uint32_t kind = flags & 0x1fu;
    if (kind < kDescKindClass || kind > kDescKindEnum) return true;
    if (flags & kDescFlagHasImportInfo) return true;
    const int32_t rel = mem.rd_s32(td + 8);
    if (!rel) return true;
    const char *name = mem.ptr(td + 8 + static_cast<int64_t>(rel));
    if (!name) return true;
    return std::strncmp(name, w.p, static_cast<size_t>(w.n)) == 0 && name[w.n] == '\0';
}

}  // namespace a64::swiftscan
