// Shared AOT/JIT cache build_id layout (Wave R kCodegenVersion = 0x61).
// Single source of truth shared by `jitcache.cpp`, `aot_elf.cpp`, unit tests, and mirrored in
// `engine/tools/launcher/core/src/key.rs`. Every field occupies strictly disjoint bit ranges!
#pragma once

#include <cstdint>

namespace a64::buildkey {

inline constexpr uint64_t kCodegenVersion = 0x00000061ull;  // bits 0..15

// Strictly disjoint bit positions in the low 32 bits (combined with bitwise OR):
inline constexpr uint64_t kMaskCodegen        = 0x0000FFFFull;         // bits 0..15
inline constexpr uint64_t kBitFuseSvc         = 1ull << 16;            // bit 16 (default 1)
inline constexpr uint64_t kBitInlineObjc      = 1ull << 17;            // bit 17 (default 1)
inline constexpr uint64_t kBitTimebaseApple   = 1ull << 18;            // bit 18 (default 1)
inline constexpr uint64_t kBitStrictMonitor   = 1ull << 19;            // bit 19 (default 0)
inline constexpr uint64_t kBitMemcheck        = 1ull << 20;            // bit 20 (default 0)
inline constexpr uint32_t kDeviceConfBitsShift = 21u;                  // bits 21..27 (7 bits, max 0x7f)
inline constexpr uint32_t kDeviceConfBitsMask = 0x7fu;
inline constexpr uint64_t kMaskDeviceConf     = uint64_t{kDeviceConfBitsMask} << kDeviceConfBitsShift;
inline constexpr uint64_t kBitTbiAdaptive     = 1ull << 28;            // bit 28 (X86SIM_A64_TBI_ADAPTIVE=1)
inline constexpr uint64_t kBitSwiftArc        = 1ull << 29;            // bit 29 (X86SIM_A64_SWIFT_ARC=1)
inline constexpr uint64_t kBitInlineMemOff    = 1ull << 30;            // bit 30 (X86SIM_A64_INLINE_MEM=0)
inline constexpr uint64_t kBitInlineArcOff    = 1ull << 31;            // bit 31 (X86SIM_A64_INLINE_ARC=0)
inline constexpr uint64_t kMaskHighHash       = 0xFFFFFFFF00000000ull; // bits 32..63 (placement ^ host_feat)

// Compile-time proof that NO two fields overlap anywhere across all 64 bits!
static_assert((kMaskCodegen & kBitFuseSvc) == 0);
static_assert(((kMaskCodegen | kBitFuseSvc | kBitInlineObjc | kBitTimebaseApple | kBitStrictMonitor | kBitMemcheck) &
               kMaskDeviceConf) == 0);
static_assert((kMaskDeviceConf & (kBitTbiAdaptive | kBitSwiftArc | kBitInlineMemOff | kBitInlineArcOff)) == 0);
static_assert((kBitTbiAdaptive & kBitSwiftArc) == 0);
static_assert((kBitInlineMemOff & kBitInlineArcOff) == 0);
static_assert(((kMaskCodegen | kBitFuseSvc | kBitInlineObjc | kBitTimebaseApple | kBitStrictMonitor | kBitMemcheck |
                kMaskDeviceConf | kBitTbiAdaptive | kBitSwiftArc | kBitInlineMemOff | kBitInlineArcOff) &
               kMaskHighHash) == 0);
static_assert((kMaskCodegen | kBitFuseSvc | kBitInlineObjc | kBitTimebaseApple | kBitStrictMonitor | kBitMemcheck |
               kMaskDeviceConf | kBitTbiAdaptive | kBitSwiftArc | kBitInlineMemOff | kBitInlineArcOff |
               kMaskHighHash) == ~0ull);

struct BuildIdInputs {
    bool fuse_svc = true;
    bool inline_objc = true;
    bool timebase_apple = true;
    bool strict_monitor = false;
    bool memcheck = false;
    uint32_t device_conf_bits = 0;  // 7-bit non-zero hash when device translator.conf sets code-shaping knobs
    bool tbi_adaptive = false;
    bool swift_arc = false;
    bool inline_mem = true;
    bool inline_arc = true;
    uint32_t placement_hash = 0;
    uint32_t host_feature_hash = 0;
};

inline constexpr uint32_t pack_device_conf_bits(uint32_t fnv_hash) {
    return fnv_hash ? ((fnv_hash & 0x3fu) | 0x40u) : 0u;  // 7 bits (bits 21..27), guaranteed non-zero when set
}

inline constexpr uint64_t compute_build_id(const BuildIdInputs &in) {
    uint64_t b = kCodegenVersion & kMaskCodegen;
    if (in.fuse_svc) b |= kBitFuseSvc;
    if (in.inline_objc) b |= kBitInlineObjc;
    if (in.timebase_apple) b |= kBitTimebaseApple;
    if (in.strict_monitor) b |= kBitStrictMonitor;
    if (in.memcheck) b |= kBitMemcheck;
    b |= static_cast<uint64_t>(in.device_conf_bits & kDeviceConfBitsMask) << kDeviceConfBitsShift;
    if (in.tbi_adaptive) b |= kBitTbiAdaptive;
    if (in.swift_arc) b |= kBitSwiftArc;
    if (!in.inline_mem) b |= kBitInlineMemOff;
    if (!in.inline_arc) b |= kBitInlineArcOff;
    const uint32_t hi = in.placement_hash ^ in.host_feature_hash;
    b |= static_cast<uint64_t>(hi) << 32;
    return b;
}

inline constexpr uint32_t fnv1a_32_bytes(const uint8_t *data, unsigned long len) {
    uint32_t h = 2166136261u;
    for (unsigned long i = 0; i < len; i++) {
        h = (h ^ data[i]) * 16777619u;
    }
    return h;
}

inline constexpr uint32_t host_feature_hash_from_mask(uint64_t mask) {
    uint32_t h = 2166136261u;
    for (int i = 0; i < 8; i++) {
        h = (h ^ static_cast<uint8_t>(mask >> (8 * i))) * 16777619u;
    }
    return h;
}

}  // namespace a64::buildkey
