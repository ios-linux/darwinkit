// xtool#15/#16: a com.apple.product-type.metal-library target (Organic Maps' shaders_metal shape), embedded by the app
#include <metal_stdlib>
using namespace metal;

struct VOut { float4 position [[position]]; float2 uv; };

vertex VOut quad_vertex(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    return VOut{float4(p * 2.0f - 1.0f, 0.0f, 1.0f), p};
}

fragment float4 quad_fragment(VOut in [[stage_in]], texture2d<float> tex [[texture(0)]], sampler s [[sampler(0)]]) {
    return tex.sample(s, in.uv);
}
