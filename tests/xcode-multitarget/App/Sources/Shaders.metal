// xtool#15: compiled by the Xcode build's Metal phase into MultiApp.app/default.metallib
#include <metal_stdlib>
using namespace metal;

kernel void double_values(device float *values [[buffer(0)]], uint id [[thread_position_in_grid]]) {
    values[id] = values[id] * 2.0f;
}

vertex float4 passthrough_vertex(uint vid [[vertex_id]], constant float4 *positions [[buffer(0)]]) {
    return positions[vid];
}
