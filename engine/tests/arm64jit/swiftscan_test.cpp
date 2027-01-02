// Wave O2 (E1, #125) unit tests for swiftscan_kinds.h:
// Verifies Swift 5/6/iOS 26/27 ABI metadata Kind IDs (Struct=0x200, Enum=0x201, Optional=0x202),
// sound dynamic auto-discovery across shifted Demangle::Node::Kind ordinals, HasImportInfo safety,
// and >=80% linear-scan elimination on synthetic conformance tables.
#include "swiftscan_kinds.h"

#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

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

struct HostMemReader {
    uint8_t rd_u8(uint64_t a) const {
        uint8_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 1);
        return v;
    }
    uint16_t rd_u16(uint64_t a) const {
        uint16_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 2);
        return v;
    }
    uint32_t rd_u32(uint64_t a) const {
        uint32_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 4);
        return v;
    }
    int32_t rd_s32(uint64_t a) const {
        int32_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 4);
        return v;
    }
    uint64_t rd_u64(uint64_t a) const {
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
    assert(tbl.kind_class.load() == kDefaultKindClass);
    assert(tbl.kind_struct.load() == kMetadataKindStruct);
    assert(tbl.kind_enum.load() == kMetadataKindEnum);
    assert(tbl.kind_optional.load() == kMetadataKindOptional);
    assert(tbl.kind_struct.load() != 0);
    assert(tbl.kind_enum.load() != 0);

    // Swift 5/6/iOS 26/27 ABI metadata Kind IDs must always match out-of-the-box.
    assert(tbl.is_nominal_kind(0x200u));
    assert(tbl.is_nominal_kind(0x201u));
    assert(tbl.is_nominal_kind(0x202u));
    assert(tbl.is_nominal_kind(kDefaultKindClass));
    assert(!tbl.is_nominal_kind(0u));

    // Zero overrides must be rejected so kind_struct / kind_enum can NEVER regress to 0.
    tbl.apply_overrides("0", "0", "0", "0", "0");
    assert(tbl.kind_struct.load() == 0x200u);
    assert(tbl.kind_enum.load() == 0x201u);
    assert(tbl.kind_optional.load() == 0x202u);

    // Hex and decimal overrides work cleanly.
    tbl.apply_overrides("0xd6", "59", "0x202", "104", "26");
    assert(tbl.is_nominal_kind(214u));
    assert(tbl.is_nominal_kind(59u));
    assert(tbl.is_nominal_kind(0x200u));  // ABI IDs remain accepted too.
    assert(tbl.is_nominal_kind(0x201u));
}

void test_extract_node_name_and_abi_kinds() {
    SwiftKindTable tbl;
    HostMemReader mem;

    const char *struct_name = "ViewDimensions";
    FakeNode ident{};
    ident.w0 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(struct_name));
    ident.w1 = std::strlen(struct_name);
    ident.kind = kDefaultKindIdent;
    ident.payload = kPayloadText;

    FakeNode parent{};
    parent.w0 = 0x1000u;
    parent.w1 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&ident));
    parent.kind = kMetadataKindStruct;  // 0x200
    parent.payload = kPayloadTwoChildren;

    const Want w = extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&parent)), tbl, mem);
    assert(w.p != nullptr);
    assert(w.n == std::strlen(struct_name));
    assert(std::memcmp(w.p, struct_name, static_cast<size_t>(w.n)) == 0);

    // Also works for Enum (0x201) and Optional (0x202).
    parent.kind = kMetadataKindEnum;
    assert(extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&parent)), tbl, mem).p != nullptr);
    parent.kind = kMetadataKindOptional;
    assert(extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&parent)), tbl, mem).p != nullptr);
}

void test_dynamic_auto_discovery_ios27_and_future_shift() {
    SwiftKindTable tbl;
    HostMemReader mem;

    // Simulate a future iOS 28.x shift: Struct=217, Enum=61, Optional=151, Ident=106.
    constexpr uint16_t kFutureStruct = 217u;
    constexpr uint16_t kFutureEnum = 61u;
    constexpr uint16_t kFutureOpt = 151u;
    constexpr uint16_t kFutureIdent = 106u;

    const char *s_name = "NavigationSplitView";
    FakeNode ident{};
    ident.w0 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(s_name));
    ident.w1 = std::strlen(s_name);
    ident.kind = kFutureIdent;
    ident.payload = kPayloadText;

    FakeNode s_node{};
    s_node.w0 = 0x2000u;
    s_node.w1 = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&ident));
    s_node.kind = kFutureStruct;
    s_node.payload = kPayloadTwoChildren;

    // Before discovery: miss on strict mode, hit on any_kind mode.
    assert(extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&s_node)), tbl, mem).p == nullptr);
    uint16_t c1k = 0;
    const Want any = extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&s_node)), tbl, mem, true, &c1k);
    assert(any.p != nullptr && c1k == kFutureIdent);

    // First walk sees exclusive struct matches (0 class, 3 struct, 0 enum, 0 other) -> promoted!
    auto dr = tbl.observe_walk_evidence(kFutureStruct, c1k, 0, 3, 0, 0);
    assert(dr.newly_discovered && dr.role == DiscoveredRole::Struct && dr.node_kind == kFutureStruct);
    assert(tbl.is_nominal_kind(kFutureStruct));
    assert(tbl.is_ident_kind(kFutureIdent));
    assert(extract_node_name(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&s_node)), tbl, mem).p != nullptr);

    // Discover Enum and Optional.
    auto dr_enum = tbl.observe_walk_evidence(kFutureEnum, kFutureIdent, 0, 0, 2, 0);
    assert(dr_enum.newly_discovered && dr_enum.role == DiscoveredRole::Enum);
    auto dr_opt = tbl.observe_walk_evidence(kFutureOpt, kFutureIdent, 0, 0, 1, 0);
    assert(dr_opt.newly_discovered && dr_opt.role == DiscoveredRole::Optional);
    assert(tbl.is_nominal_kind(kFutureEnum));
    assert(tbl.is_nominal_kind(kFutureOpt));

    // Soundness guard: an ambiguous / non-nominal kind (e.g. TypeAlias matching both struct & enum or non-nominal)
    // MUST NOT be promoted!
    constexpr uint16_t kTypeAliasKind = 230u;
    auto dr_amb = tbl.observe_walk_evidence(kTypeAliasKind, kFutureIdent, 1, 2, 0, 0);
    assert(!dr_amb.newly_discovered && !tbl.is_nominal_kind(kTypeAliasKind));
    constexpr uint16_t kProtoKind = 170u;
    auto dr_other = tbl.observe_walk_evidence(kProtoKind, kFutureIdent, 0, 1, 0, 1);
    assert(!dr_other.newly_discovered && !tbl.is_nominal_kind(kProtoKind));

    // Probe via swift_getTypeByMangledNameInContext metadata confirmation.
    auto dr_probe = tbl.register_from_metadata_probe(218u, kFutureIdent, kMetadataKindStruct);
    assert(dr_probe.newly_discovered && dr_probe.role == DiscoveredRole::Struct && tbl.is_nominal_kind(218u));
}

void test_scan_elimination_and_import_info_safety() {
    SwiftKindTable tbl;
    HostMemReader mem;

    // Build 10,000 synthetic conformance descriptors: 9,998 unrelated structs/enums, 1 exact match, 1 HasImportInfo.
    std::vector<FakeDescriptor> descs;
    descs.reserve(10000);
    for (int i = 0; i < 9998; i++) {
        char nm[32];
        std::snprintf(nm, sizeof nm, "SwiftUIType_%05d", i);
        descs.push_back(make_desc((i & 1) ? kDescKindStruct : kDescKindEnum, nm, false));
    }
    descs.push_back(make_desc(kDescKindStruct, "TargetStruct", false));
    descs.push_back(make_desc(kDescKindStruct, "CBridgedAlias", true));  // HasImportInfo -> MUST pass matcher!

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
    assert(w.p != nullptr);

    size_t passed_to_matcher = 0;
    for (const auto &d : descs) {
        if (descriptor_may_match(static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&d)), w, mem)) {
            passed_to_matcher++;
        }
    }
    // Only TargetStruct + HasImportInfo CBridgedAlias should reach guest matcher -> 99.98% eliminated (>80% gate!).
    assert(passed_to_matcher == 2);
}

}  // namespace

int main() {
    test_defaults_never_zero_and_abi_ids();
    test_extract_node_name_and_abi_kinds();
    test_dynamic_auto_discovery_ios27_and_future_shift();
    test_scan_elimination_and_import_info_safety();
    std::printf("swiftscan_test: PASS (all 4 suites)\n");
    return 0;
}
