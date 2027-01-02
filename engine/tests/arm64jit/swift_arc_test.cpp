// Wave R (E4, #133) unit tests for swift_arc.h:
// Verifies exact 0x3 initial HeapObject refCounts, PureSwiftDealloc bit check (ObjC-bridged fallback),
// IsDeiniting / UseSlowRC / immortal / overflow / dealloc-zero fallbacks, bridge tag mask 0xE000000000000000,
// concurrent atomic retain/release integrity, and emit_replay_w0_fallback A64 instruction replay.
#include "swift_arc.h"

#include <array>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <thread>
#include <vector>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);          \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

namespace {

using namespace a64::swift_arc;

struct FakeHeapObject {
    uint64_t metadata = 0x1c1234560ull;
    uint64_t refCounts = kInitialRefCounts;  // MUST start at 0x3!
};

void test_initial_refcounts_and_retain_release_fast_path() {
    CHECK(initial_heap_refcounts() == 0x3ull);
    FakeHeapObject obj{};
    const uint64_t ptr = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&obj));

    // Nil is always a fast no-op.
    CHECK(try_swift_retain_word(0, false, nullptr) == ArcFastResult::FastNil);
    CHECK(try_swift_release_word(0, false, nullptr) == ArcFastResult::FastNil);
    CHECK(try_swift_retain_word(0, true, nullptr) == ArcFastResult::FastNil);
    CHECK(try_swift_release_word(0, true, nullptr) == ArcFastResult::FastNil);

    // Newly allocated object has StrongExtraRefCount == 0 -> releasing immediately MUST fall back to dealloc!
    CHECK(strong_extra_count(obj.refCounts) == 0);
    CHECK(try_swift_release_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackDealloc);
    CHECK(obj.refCounts == 0x3ull);

    // Retain increments StrongExtraRefCount by 1 (1ULL << 33), preserving PureSwiftDealloc & UnownedRC = 0x3.
    CHECK(try_swift_retain_word(ptr, false, &obj.refCounts) == ArcFastResult::FastHandled);
    CHECK(strong_extra_count(obj.refCounts) == 1);
    CHECK((obj.refCounts & 0xffffffffull) == 0x3ull);

    CHECK(try_swift_retain_word(ptr, true, &obj.refCounts) == ArcFastResult::FastHandled);
    CHECK(strong_extra_count(obj.refCounts) == 2);

    // Two fast releases return back to 0x3, third falls back for deinit/dealloc.
    CHECK(try_swift_release_word(ptr, true, &obj.refCounts) == ArcFastResult::FastHandled);
    CHECK(strong_extra_count(obj.refCounts) == 1);
    CHECK(try_swift_release_word(ptr, false, &obj.refCounts) == ArcFastResult::FastHandled);
    CHECK(obj.refCounts == 0x3ull);
    CHECK(try_swift_release_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackDealloc);
}

void test_fail_closed_edge_cases() {
    FakeHeapObject obj{};
    const uint64_t ptr = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&obj));

    // 1. PureSwiftDealloc == 0 (ObjC-bridged Swift class): MUST fall back!
    obj.refCounts = (1ull << 1) | kStrongExtraRefCountStep;  // bit 0 clear!
    CHECK(try_swift_retain_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackNotPureSwift);
    CHECK(try_swift_release_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackNotPureSwift);

    // 2. IsDeiniting == 1: MUST fall back!
    obj.refCounts = kInitialRefCounts | kIsDeinitingBit | kStrongExtraRefCountStep;
    CHECK(try_swift_retain_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackDeiniting);
    CHECK(try_swift_release_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackDeiniting);

    // 3. UseSlowRC == 1 (side table or immortal): MUST fall back!
    obj.refCounts = kInitialRefCounts | kUseSlowRCBit | kStrongExtraRefCountStep;
    CHECK(try_swift_retain_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackSlowOrImmortal);
    CHECK(try_swift_release_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackSlowOrImmortal);

    // 4. Immortal object (all bits set: bit 0 + bit 63 set): MUST fall back!
    obj.refCounts = ~0ull;
    CHECK(try_swift_retain_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackSlowOrImmortal);
    CHECK(try_swift_release_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackSlowOrImmortal);

    // 5. StrongExtraRefCount overflow into UseSlowRC (bit 63): MUST fall back without corrupting refCounts!
    obj.refCounts = kInitialRefCounts | kStrongExtraRefCountMask;
    const uint64_t before = obj.refCounts;
    CHECK(try_swift_retain_word(ptr, false, &obj.refCounts) == ArcFastResult::FallbackOverflow);
    CHECK(obj.refCounts == before);

    // 6. Tagged / bridge object tag bits [63:61] (0xE000000000000000): MUST fall back!
    obj.refCounts = kInitialRefCounts | kStrongExtraRefCountStep;
    CHECK(try_swift_retain_word(ptr | (1ull << 63), false, &obj.refCounts) == ArcFastResult::FallbackTagged);
    CHECK(try_swift_retain_word(ptr | (1ull << 62), true, &obj.refCounts) == ArcFastResult::FallbackTagged);
    CHECK(try_swift_retain_word(ptr | (1ull << 61), true, &obj.refCounts) == ArcFastResult::FallbackTagged);
    CHECK(try_swift_release_word(ptr | (1ull << 62), true, &obj.refCounts) == ArcFastResult::FallbackTagged);
}

void test_concurrent_atomic_retain_release() {
    FakeHeapObject obj{};
    const uint64_t ptr = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&obj));
    // Give 1000 extra strong refs upfront so concurrent releases never drop to 0.
    obj.refCounts = kInitialRefCounts + 1000ull * kStrongExtraRefCountStep;

    std::vector<std::thread> threads;
    for (int t = 0; t < 4; t++) {
        threads.emplace_back([&] {
            for (int i = 0; i < 10000; i++) {
                while (!is_fast_handled(try_swift_retain_word(ptr, false, &obj.refCounts))) {}
                while (!is_fast_handled(try_swift_release_word(ptr, false, &obj.refCounts))) {}
            }
        });
    }
    for (auto &th : threads) th.join();
    CHECK(strong_extra_count(obj.refCounts) == 1000ull);
    CHECK((obj.refCounts & 0xffffffffull) == 0x3ull);
}

struct MockGuestState {
    std::array<uint64_t, 31> regs{};
    uint64_t sp_val = 0;
    uint64_t pc_val = 0;
    std::array<uint64_t, 32> mem{};

    uint64_t x(int r) const { return regs[static_cast<size_t>(r)]; }
    void set_x(int r, uint64_t v) { regs[static_cast<size_t>(r)] = v; }
    uint64_t sp() const { return sp_val; }
    void set_sp(uint64_t v) { sp_val = v; }
    uint64_t rd64(uint64_t a) const {
        uint64_t v = 0;
        std::memcpy(&v, reinterpret_cast<const void *>(static_cast<uintptr_t>(a)), 8);
        return v;
    }
    void wr64(uint64_t a, uint64_t v) {
        std::memcpy(reinterpret_cast<void *>(static_cast<uintptr_t>(a)), &v, 8);
    }
    void set_pc(uint64_t pc) { pc_val = pc; }
};

void test_emit_replay_w0_fallback() {
    MockGuestState st{};
    const uint64_t entry = 0x1c1500000ull;
    st.sp_val = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(&st.mem[16]));

    // 1. cbz x0, +0x20 (0xb4000100)
    CHECK(swift_arc_w0_supported(0xb4000100u));
    st.regs[0] = 0;
    CHECK(emit_replay_w0_fallback(st, entry, 0xb4000100u));
    CHECK(st.pc_val == entry + 0x20);
    st.regs[0] = 0x1234;
    CHECK(emit_replay_w0_fallback(st, entry, 0xb4000100u));
    CHECK(st.pc_val == entry + 4);

    // 2. tbnz x0, #63, +0x18 (b5=1, op=1, b40=31, imm14=6, rt=0 -> 0xb7f800c0)
    const uint32_t tbnz_bit63 = 0xb7f800c0u;
    CHECK(swift_arc_w0_supported(tbnz_bit63));
    st.regs[0] = 1ull << 63;
    CHECK(emit_replay_w0_fallback(st, entry, tbnz_bit63));
    CHECK(st.pc_val == entry + 0x18);
    st.regs[0] = 0x4000;
    CHECK(emit_replay_w0_fallback(st, entry, tbnz_bit63));
    CHECK(st.pc_val == entry + 4);

    // 3. stp x29, x30, [sp, #-16]! (0xa9bf7bfdu)
    CHECK(swift_arc_w0_supported(0xa9bf7bfdu));
    st.regs[29] = 0xaaaa;
    st.regs[30] = 0xbbbb;
    const uint64_t sp0 = st.sp_val;
    CHECK(emit_replay_w0_fallback(st, entry, 0xa9bf7bfdu));
    CHECK(st.sp_val == sp0 - 16);
    CHECK(st.rd64(st.sp_val) == 0xaaaa && st.rd64(st.sp_val + 8) == 0xbbbb);
    CHECK(st.pc_val == entry + 4);

    // 4. pacibsp (0xd503237fu)
    CHECK(swift_arc_w0_supported(0xd503237fu));
    CHECK(emit_replay_w0_fallback(st, entry, 0xd503237fu));
    CHECK(st.pc_val == entry + 4);

    // 5. Unsupported instruction (e.g., udf #0) fails closed.
    CHECK(!swift_arc_w0_supported(0x00000000u));
    CHECK(!emit_replay_w0_fallback(st, entry, 0x00000000u));
}

}  // namespace

int main() {
    test_initial_refcounts_and_retain_release_fast_path();
    test_fail_closed_edge_cases();
    test_concurrent_atomic_retain_release();
    test_emit_replay_w0_fallback();
    std::printf("swift_arc_test: PASS (all 4 suites)\n");
    return 0;
}
