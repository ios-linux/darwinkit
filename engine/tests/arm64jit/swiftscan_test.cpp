// Wave O2 (E1, #125) unit tests for swiftscan_kinds.h:
// Verifies Swift 5/6/iOS 26/27 ABI metadata Kind IDs (Struct=0x200, Enum=0x201, Optional=0x202),
// multi-walk distinct-name auto-discovery, B5 OOB kind=2 safety, TypeAlias anti-poisoning + negative
// caching, HasImportInfo safety, and >=80% linear-scan elimination.
#include "swiftscan_kinds.h"

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);          \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

namespace {

using namespace a64::swiftscan;

struct FakeNode {
    uint64_t w0 = 0;      // child0 or StringRef.data
    uint64_t w1 = 0;      // child1 or StringRef.len
    uint16_t kind = 0;    // +16
    uint8_t payload = 0;  // +18
    uint8_t pad[5]{};
};
static_assert(sizeof(FakeNode) == 24);

struct FakeDescriptor {
    uint32_t flags = 0;      // +0
    int32_t parent_rel = 0;  // +4
    int32_t name_rel = 0;    // +8
    char name[48]{};         // +12
};

// 8-byte AnonymousContextDescriptor (kind=2) — reading +8 would be out-of-bounds!
struct FakeAnonDescriptor {
    uint32_t flags = 2u;     // kind = 2 (AnonymousContextDescriptor)
    int32_t parent_rel = 0;  // +4
};
static_assert(sizeof(FakeAnonDescriptor) == 8);

struct BoundedMemReader {
    uint64_t guard_base = 0;
    uint64_t guard_len = 0;

    void check_bounds(uint64_t a, uint64_t n) const {
        if (guard_base != 0 && a >= guard_base && a + n > guard_base + guard_len) {
            std::fprintf(stderr, "FATAL: OOB read at +%llu (len %llu) beyond %llu-byte descriptor!\n",
                         static_cast<unsigned long long>(a - guard_base), static_cast<unsigned long long>(n),
                         static_cast<unsigned long long>(guard_len));
            std::exit(2);
        }
    }
    uint8_t rd_u8(uint64_t a) const {
        check_bounds(a, 1);
        uint8_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 1);
        return v;
    }
    uint16_t rd_u16(uint64_t a) const {
        check_bounds(a, 2);
        uint16_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 2);
        return v;
    }
    uint32_t rd_u32(uint64_t a) const {
        check_bounds(a, 4);
        uint32_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 4);
        return v;
    }
    int32_t rd_s32(uint64_t a) const {
        check_bounds(a, 4);
        int32_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 4);
        return v;
    }
    uint64_t rd_u64(uint64_t a) const {
        check_bounds(a, 8);
        uint64_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 8);
        return v;
    }
    const char *ptr(uint64_t a) const {
        return reinterpret_cast<const char *>(static_cast<uintptr_t>(a));
    }
};

FakeDescriptor make_desc(uint32_t desc_kind, const char *name, bool has_import_info = false) {
    FakeDescriptor d{};
    d.flags = (desc_kind & 0x1fu) | (has_import_info ? kDescFlagHasImportInfo : 0u);
    d.name_rel = 4;  // offset from +8 to +12
    std::snprintf(d.name, sizeof d.name, "%s", name);
    return d;
}

void test_defaults_never_zero_and_abi_ids() {
    SwiftKindTable tbl;
    CHECK(tbl.kind_class.load() == kDefaultKindClass);
    CHECK(tbl.kind_struct.load() == kMetadataKindStruct);
    CHECK(tbl.kind_enum.load() == kMetadataKindEnum);
    CHECK(tbl.kind_optional.load() == kMetadataKindOptional);
    CHECK(tbl.kind_struct.load() != 0);
    CHECK(tbl.kind_enum.load() != 0);

    CHECK(tbl.is_nominal_kind(0x200u));
    CHECK(tbl.is_nominal_kind(0x201u));
    CHECK(tbl.is_nominal_kind(0x202u));
    CHECK(tbl.is_nominal_kind(kDefaultKindClass));
    CHECK(!tbl.is_nominal_kind(0u));

    tbl.apply_overrides("0", "0", "0", "0", "0");
    CHECK(tbl.kind_struct.load() == 0x200u);
    CHECK(tbl.kind_enum.load() == 0x201u);
    CHECK(tbl.kind_optional.load() == 0x202u);

    tbl.apply_overrides("0xd6", "59", "0x202", "104", "26");
    CHECK(tbl.is_nominal_kind(214u));
    CHECK(tbl.is_nominal_kind(59u));
    CHECK(tbl.is_nominal_kind(0x200u));
    CHECK(tbl.is_nominal_kind(0x201u));
}

void test_extract_node_name_and_anon_desc_no_oob() {
    SwiftKindTable tbl;
    BoundedMemReader mem;

    const char *struct_name = "ViewDimensions";
    FakeNode ident{};
    ident.w0 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(struct_name));
    ident.w1 = std::strlen(struct_name);
    ident.kind = kDefaultKindIdent;
    ident.payload = kPayloadText;

    FakeNode parent{};
    parent.w0 = 0x1000u;
    parent.w1 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&ident));
    parent.kind = kMetadataKindStruct;
    parent.payload = kPayloadTwoChildren;

    const Want w = extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&parent)), tbl, mem);
    CHECK(w.p != nullptr);
    CHECK(w.n == std::strlen(struct_name));
    CHECK(std::memcmp(w.p, struct_name, static_cast<size_t>(w.n)) == 0);

    // B5 regression: 8-byte AnonymousContextDescriptor (kind=2) MUST NOT read td + 8!
    FakeAnonDescriptor anon{};
    BoundedMemReader strict_mem{};
    strict_mem.guard_base = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&anon));
    strict_mem.guard_len = sizeof(FakeAnonDescriptor);
    CHECK(descriptor_may_match(strict_mem.guard_base, w, strict_mem));
}

void test_multi_walk_discovery_and_typealias_anti_poisoning() {
    SwiftKindTable tbl;
    BoundedMemReader mem;

    constexpr uint16_t kFutureStruct = 217u;
    constexpr uint16_t kFutureEnum = 61u;
    constexpr uint16_t kFutureOpt = 151u;
    constexpr uint16_t kFutureIdent = 106u;
    constexpr uint16_t kTypeAliasKind = 230u;
    constexpr uint16_t kProtoKind = 170u;

    // B5 regression: a TypeAlias sharing a name with a Struct on walk 1 MUST NOT promote on walk 1!
    const uint64_t h1 = fnv1a_name_hash("AliasA", 6);
    const uint64_t h2 = fnv1a_name_hash("AliasB", 6);
    const uint64_t h3 = fnv1a_name_hash("AliasC", 6);
    auto dr_ta1 = tbl.observe_walk_evidence(kTypeAliasKind, kFutureIdent, h1, 0, 1, 0, 0);
    CHECK(!dr_ta1.newly_discovered);
    CHECK(!tbl.is_nominal_kind(kTypeAliasKind));
    // Walk 2 matches an Enum -> ambiguous -> negatively cached immediately!
    auto dr_ta2 = tbl.observe_walk_evidence(kTypeAliasKind, kFutureIdent, h2, 0, 0, 1, 0);
    CHECK(!dr_ta2.newly_discovered);
    CHECK(tbl.is_rejected(kTypeAliasKind));
    CHECK(tbl.already_known(kTypeAliasKind));

    // Real shifted Struct kind promotes ONLY after 3 distinct struct names with other_hits==0!
    CHECK(!tbl.observe_walk_evidence(kFutureStruct, kFutureIdent, h1, 0, 2, 0, 0).newly_discovered);
    CHECK(!tbl.observe_walk_evidence(kFutureStruct, kFutureIdent, h1, 0, 2, 0, 0).newly_discovered);  // duplicate name does NOT count!
    CHECK(!tbl.observe_walk_evidence(kFutureStruct, kFutureIdent, h2, 0, 1, 0, 0).newly_discovered);
    auto dr_s = tbl.observe_walk_evidence(kFutureStruct, kFutureIdent, h3, 0, 3, 0, 0);
    CHECK(dr_s.newly_discovered && dr_s.role == DiscoveredRole::Struct && dr_s.node_kind == kFutureStruct);
    CHECK(tbl.is_nominal_kind(kFutureStruct));
    CHECK(tbl.is_ident_kind(kFutureIdent));

    // Once Struct slot is pinned, a second candidate (e.g. TypeAlias hitting 3 structs) MUST NOT overwrite it!
    constexpr uint16_t kSecondStructLike = 231u;
    CHECK(!tbl.observe_walk_evidence(kSecondStructLike, kFutureIdent, h1, 0, 1, 0, 0).newly_discovered);
    CHECK(!tbl.observe_walk_evidence(kSecondStructLike, kFutureIdent, h2, 0, 1, 0, 0).newly_discovered);
    CHECK(!tbl.observe_walk_evidence(kSecondStructLike, kFutureIdent, h3, 0, 1, 0, 0).newly_discovered);
    CHECK(tbl.is_rejected(kSecondStructLike));
    CHECK(tbl.dyn_kind_struct.load() == kFutureStruct);

    // Discover Enum and Optional (each requiring 3 distinct names).
    for (uint64_t h : {h1, h2}) CHECK(!tbl.observe_walk_evidence(kFutureEnum, kFutureIdent, h, 0, 0, 1, 0).newly_discovered);
    auto dr_e = tbl.observe_walk_evidence(kFutureEnum, kFutureIdent, h3, 0, 0, 1, 0);
    CHECK(dr_e.newly_discovered && dr_e.role == DiscoveredRole::Enum);

    for (uint64_t h : {h1, h2}) CHECK(!tbl.observe_walk_evidence(kFutureOpt, kFutureIdent, h, 0, 0, 1, 0).newly_discovered);
    auto dr_o = tbl.observe_walk_evidence(kFutureOpt, kFutureIdent, h3, 0, 0, 1, 0);
    CHECK(dr_o.newly_discovered && dr_o.role == DiscoveredRole::Optional);

    // Protocol kind hitting other_hits > 0 is immediately rejected (negatively cached).
    CHECK(!tbl.observe_walk_evidence(kProtoKind, kFutureIdent, h1, 0, 1, 0, 1).newly_discovered);
    CHECK(tbl.is_rejected(kProtoKind));
    (void)mem;
}

void test_scan_elimination_and_import_info_safety() {
    SwiftKindTable tbl;
    BoundedMemReader mem;

    std::vector<FakeDescriptor> descs;
    descs.reserve(10000);
    for (int i = 0; i < 9998; i++) {
        char nm[32];
        std::snprintf(nm, sizeof nm, "SwiftUIType_%05d", i);
        descs.push_back(make_desc((i & 1) ? kDescKindStruct : kDescKindEnum, nm, false));
    }
    descs.push_back(make_desc(kDescKindStruct, "TargetStruct", false));
    descs.push_back(make_desc(kDescKindStruct, "CBridgedAlias", true));

    const char *want_str = "TargetStruct";
    FakeNode ident{};
    ident.w0 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(want_str));
    ident.w1 = std::strlen(want_str);
    ident.kind = kDefaultKindIdent;
    ident.payload = kPayloadText;

    FakeNode node{};
    node.w0 = 0x3000u;
    node.w1 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&ident));
    node.kind = kMetadataKindStruct;
    node.payload = kPayloadTwoChildren;

    const Want w = extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&node)), tbl, mem);
    CHECK(w.p != nullptr);

    size_t passed_to_matcher = 0;
    for (const auto &d : descs) {
        if (descriptor_may_match(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&d)), w, mem)) {
            passed_to_matcher++;
        }
    }
    CHECK(passed_to_matcher == 2);
}

}  // namespace

int main() {
    test_defaults_never_zero_and_abi_ids();
    test_extract_node_name_and_anon_desc_no_oob();
    test_multi_walk_discovery_and_typealias_anti_poisoning();
    test_scan_elimination_and_import_info_safety();
    std::printf("swiftscan_test: PASS (all 4 suites)\n");
    return 0;
}
