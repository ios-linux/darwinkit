//! Zero-Darling Tier-1 Metal Shader Compiler (`darwinkit-metalc`).
//!
//! Compiles standard Metal Shading Language (`.metal`) vertex, fragment, and compute shaders
//! directly to validated SPIR-V 1.3 and packs them inside spec-valid Apple `MTLB` containers with
//! `NAME`/`TYPE`/`HASH`/`OFFT`/`VERS`/`MDSZ`/`ENDT` tags and `DKSV` SPIR-V payloads (Seam A).

pub mod msl;
pub mod mtlb;
pub mod sha256;
pub mod spirv;

use msl::{parse_msl, CompileError};
use mtlb::{pack_mtlb, parse_mtlb, MtlbFunction, MtlbOptions};

/// Exit code returned by the CLI when a shader uses unsupported Tier-2 Metal features and should
/// fall back cleanly to Apple's `metal` toolchain / pooled `metal-worker`.
pub const EXIT_TIER2_FALLBACK: i32 = 42;

/// Compiles MSL source into a list of `MtlbFunction` units carrying validated SPIR-V 1.3 modules.
pub fn compile_msl_to_functions(
    source: &str,
    defines: &[(String, String)],
) -> Result<Vec<MtlbFunction>, CompileError> {
    let module = parse_msl(source, defines)?;
    let mut out = Vec::with_capacity(module.entries.len());
    for entry in &module.entries {
        let spirv_bytes = spirv::emit_entry_point(&module, entry)?;
        out.push(MtlbFunction {
            name: entry.name.clone(),
            stage: entry.stage,
            spirv_bytes,
        });
    }
    Ok(out)
}

/// Compiles MSL source directly into a spec-valid Apple `MTLB` library with `DKSV` SPIR-V payloads.
pub fn compile_msl_to_mtlb(
    source: &str,
    defines: &[(String, String)],
    opts: &MtlbOptions,
) -> Result<Vec<u8>, CompileError> {
    let funcs = compile_msl_to_functions(source, defines)?;
    pack_mtlb(&funcs, opts).map_err(CompileError::EmitError)
}

/// Links one or more compiled `.air`/`.metallib` `MTLB`+`DKSV` files into a single multi-function
/// `MTLB` container.
pub fn link_mtlb_archives(inputs: &[Vec<u8>], opts: &MtlbOptions) -> Result<Vec<u8>, String> {
    let mut all = Vec::new();
    for (idx, bytes) in inputs.iter().enumerate() {
        let parsed = parse_mtlb(bytes)
            .map_err(|e| format!("failed parsing input archive #{idx}: {e}"))?;
        for func in parsed.functions {
            all.push(MtlbFunction {
                name: func.name,
                stage: func.stage,
                spirv_bytes: func.dksv.spirv_bytes,
            });
        }
    }
    pack_mtlb(&all, opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mtlb::{
        decode_dksv_envelope, encode_dksv_envelope, ShaderStage, DKSV_MAGIC, DKSV_VERSION,
        MTLB_HEADER_SIZE, MTLB_MAGIC, SPIRV_MAGIC_LE,
    };

    const SAMPLE_COMPUTE_MSL: &str = r#"
        #include <metal_stdlib>
        using namespace metal;

        kernel void vadd(device const float* a [[buffer(0)]],
                         device const float* b [[buffer(1)]],
                         device float* c [[buffer(2)]],
                         uint i [[thread_position_in_grid]]) {
            c[i] = a[i] + b[i];
        }
    "#;

    const SAMPLE_RENDER_MSL: &str = r#"
        #include <metal_stdlib>
        using namespace metal;

        struct VOut {
            float4 pos [[position]];
            float4 color;
            float2 uv;
        };

        struct QIn {
            float2 pos [[attribute(0)]];
            float2 uv [[attribute(1)]];
        };

        struct Xf {
            float2 scale;
            float2 offset;
        };

        vertex VOut quad_vs(QIn in [[stage_in]], constant Xf& xf [[buffer(1)]]) {
            VOut o;
            o.pos = float4(in.pos * xf.scale + xf.offset, 0.0, 1.0);
            o.color = float4(1.0);
            o.uv = in.uv;
            return o;
        }

        fragment float4 tex_fs(VOut in [[stage_in]],
                               texture2d<float> t [[texture(0)]],
                               sampler s [[sampler(0)]],
                               constant float4& tint [[buffer(0)]]) {
            return t.sample(s, in.uv) * tint;
        }
    "#;

    fn extract_instructions(spirv: &[u8]) -> Vec<(u16, Vec<u32>)> {
        let words = spirv::validate_spirv_bytes(spirv).expect("valid SPIR-V");
        let mut out = Vec::new();
        let mut i = 5;
        while i < words.len() {
            let count = (words[i] >> 16) as usize;
            let op = (words[i] & 0xffff) as u16;
            out.push((op, words[i + 1..i + count].to_vec()));
            i += count;
        }
        out
    }

    #[test]
    fn seam_a_exact_mtlb_tags_and_dksv_envelope_round_trip() {
        let bytes = compile_msl_to_mtlb(SAMPLE_COMPUTE_MSL, &[], &MtlbOptions::default())
            .expect("Tier-1 compute shader compiles");

        assert!(bytes.len() > MTLB_HEADER_SIZE);
        assert_eq!(&bytes[0..4], &MTLB_MAGIC);
        assert_eq!(u16::from_le_bytes(bytes[6..8].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(bytes[16..24].try_into().unwrap()), bytes.len() as u64);

        let parsed = parse_mtlb(&bytes).expect("round-trip MTLB parse succeeds");
        assert_eq!(parsed.functions.len(), 1);
        let f = &parsed.functions[0];
        assert_eq!(f.name, "vadd");
        assert_eq!(f.stage, ShaderStage::Compute);
        // Exact Apple MTLB function-list tag order aligned with M7's parser.
        assert_eq!(
            f.raw_tags,
            vec![*b"NAME", *b"TYPE", *b"HASH", *b"OFFT", *b"VERS", *b"MDSZ", *b"ENDT"]
        );

        let env_start = (parsed.bitcode_offset + f.bitcode_offset) as usize;
        let env_end = env_start + f.payload_size as usize;
        let env = &bytes[env_start..env_end];
        assert_eq!(&env[0..4], &DKSV_MAGIC);
        assert_eq!(u32::from_le_bytes(env[4..8].try_into().unwrap()), DKSV_VERSION);
        let entry_len = u32::from_le_bytes(env[8..12].try_into().unwrap()) as usize;
        assert_eq!(entry_len, "vadd".len());
        assert_eq!(env[12], ShaderStage::Compute as u8);
        assert_eq!(&env[13..16], &[0, 0, 0]);
        let spirv_len = u32::from_le_bytes(env[16..20].try_into().unwrap()) as usize;
        assert!(spirv_len >= 20 && spirv_len % 4 == 0);
        assert_eq!(&env[20..20 + entry_len], b"vadd");
        let spirv = &env[20 + entry_len..20 + entry_len + spirv_len];
        assert_eq!(&spirv[0..4], &SPIRV_MAGIC_LE);
        assert_eq!(20 + entry_len + spirv_len, env.len());

        let words = spirv::validate_spirv_bytes(spirv).expect("SPIR-V binary structurally valid");
        assert_eq!(words[0], 0x0723_0203);
        assert_eq!(f.dksv.entry_name, "vadd");
        assert_eq!(f.dksv.spirv_bytes, spirv);
    }

    #[test]
    fn spirv_spec_fragcoord_bool_consts_std140_alignment_signed_ops_and_vector_extract() {
        // 1. Fragment [[position]] MUST be BuiltIn FragCoord (15), NEVER BuiltIn Position (0).
        let render = compile_msl_to_functions(SAMPLE_RENDER_MSL, &[]).unwrap();
        let frag_insns = extract_instructions(&render[1].spirv_bytes);
        let frag_builtins: Vec<u32> = frag_insns
            .iter()
            .filter(|(op, ops)| *op == 71 && ops.len() >= 3 && ops[1] == 11)
            .map(|(_, ops)| ops[2])
            .collect();
        assert!(frag_builtins.contains(&15), "Fragment must use BuiltIn FragCoord (15): {frag_builtins:?}");
        assert!(!frag_builtins.contains(&0), "Fragment must NOT use BuiltIn Position (0): {frag_builtins:?}");
        // Fragment sample emits OpImageSampleImplicitLod (87).
        assert!(frag_insns.iter().any(|(op, _)| *op == 87));

        // 2. OpConstantTrue (41) / OpConstantFalse (42) + std140 aligned struct offsets (0, 8, 16)
        //    + signed OpSLessThan (177) & OpSDiv (135) + OpLogicalNot (168) + vector type cast.
        let msl = r#"
            #include <metal_stdlib>
            using namespace metal;
            struct AlignedUniforms {
                float a;
                float2 b;
                float3 c;
                float d;
            };
            kernel void math_spec(device const int* inp [[buffer(0)]],
                                  device int* outp [[buffer(1)]],
                                  constant AlignedUniforms& u [[buffer(2)]],
                                  texture2d<float> tex [[texture(0)]],
                                  sampler smp [[sampler(0)]],
                                  uint2 g [[thread_position_in_grid]]) {
                bool flag = true;
                bool off = false;
                bool inv = !flag;
                int x = inp[g.x];
                if (x < 0) {
                    outp[g.x] = x / -2;
                }
                if (inv) {
                    float2 uv = float2(g);
                    float4 s = tex.sample(smp, uv, level(0.0));
                    float unused_f = u.a + u.b.x + u.c.z + u.d + s.x;
                }
                if (off) {
                    outp[g.x] = -x;
                }
            }
        "#;
        let funcs = compile_msl_to_functions(msl, &[]).expect("spec test shader compiles");
        let insns = extract_instructions(&funcs[0].spirv_bytes);
        // OpConstantTrue (41) & OpConstantFalse (42) emitted for bools, OpLogicalNot (168) for `!flag`, OpSNegate (126) for `-x`.
        assert!(insns.iter().any(|(op, _)| *op == 41), "missing OpConstantTrue (41)");
        assert!(insns.iter().any(|(op, _)| *op == 42), "missing OpConstantFalse (42)");
        assert!(insns.iter().any(|(op, _)| *op == 168), "missing OpLogicalNot (168)");
        assert!(insns.iter().any(|(op, _)| *op == 126), "missing OpSNegate (126)");
        // Signed comparison OpSLessThan (177) and signed division OpSDiv (135).
        assert!(insns.iter().any(|(op, _)| *op == 177), "missing OpSLessThan (177)");
        assert!(insns.iter().any(|(op, _)| *op == 135), "missing OpSDiv (135)");
        // Compute shader texture.sample emits OpImageSampleExplicitLod (88), NEVER ImplicitLod (87).
        assert!(insns.iter().any(|(op, _)| *op == 88), "missing OpImageSampleExplicitLod (88)");
        assert!(!insns.iter().any(|(op, _)| *op == 87), "compute shader must not emit ImplicitLod (87)");
        // Member offsets for `float a; float2 b; float3 c; float d;` MUST be aligned: 0, 8, 16, 32 (sizeof(float3)==16).
        let mut offsets: Vec<(u32, u32)> = insns
            .iter()
            .filter(|(op, ops)| *op == 72 && ops.len() >= 4 && ops[2] == 35)
            .map(|(_, ops)| (ops[1], ops[3]))
            .collect();
        offsets.retain(|(m, off)| (*m == 1 && *off == 8) || (*m == 2 && *off == 16) || (*m == 3 && *off == 32));
        assert!(offsets.contains(&(1, 8)), "float2 after float must align to offset 8: {offsets:?}");
        assert!(offsets.contains(&(2, 16)), "float3 after float2 must align to offset 16: {offsets:?}");
        assert!(offsets.contains(&(3, 32)), "float after float3 (sizeof==16) must align to offset 32: {offsets:?}");
        // float2(uint2) emits OpConvertUToF (112) after extracting UInt component.
        assert!(insns.iter().any(|(op, _)| *op == 112), "missing OpConvertUToF (112)");
    }

    #[test]
    fn multi_function_render_and_link_packing_round_trip() {
        let render_mtlb =
            compile_msl_to_mtlb(SAMPLE_RENDER_MSL, &[], &MtlbOptions::for_sdk("iphonesimulator"))
                .expect("vertex + fragment shader compiles");
        let compute_mtlb =
            compile_msl_to_mtlb(SAMPLE_COMPUTE_MSL, &[], &MtlbOptions::for_sdk("iphonesimulator"))
                .expect("compute shader compiles");

        let linked = link_mtlb_archives(
            &[render_mtlb, compute_mtlb],
            &MtlbOptions::for_sdk("iphonesimulator"),
        )
        .expect("multi-archive metallib link succeeds");

        let parsed = parse_mtlb(&linked).expect("linked MTLB parses cleanly");
        assert_eq!(parsed.functions.len(), 3);
        assert_eq!(parsed.functions[0].name, "quad_vs");
        assert_eq!(parsed.functions[0].stage, ShaderStage::Vertex);
        assert_eq!(parsed.functions[1].name, "tex_fs");
        assert_eq!(parsed.functions[1].stage, ShaderStage::Fragment);
        assert_eq!(parsed.functions[2].name, "vadd");
        assert_eq!(parsed.functions[2].stage, ShaderStage::Compute);
        for func in &parsed.functions {
            assert_eq!(&func.dksv.spirv_bytes[0..4], &SPIRV_MAGIC_LE);
            spirv::validate_spirv_bytes(&func.dksv.spirv_bytes).unwrap();
        }
    }

    #[test]
    fn unsupported_tier2_features_never_miscompile_and_return_tier2_fallback() {
        let cases: &[(&str, &str)] = &[
            (
                "function_constant",
                "using namespace metal; constant float fc [[function_constant(0)]]; kernel void k(device float* y [[buffer(0)]], uint i [[thread_position_in_grid]]) { y[i] = fc; }",
            ),
            (
                "for_loop",
                "using namespace metal; kernel void k(device float* y [[buffer(0)]], uint i [[thread_position_in_grid]]) { for (uint j = 0; j < 4; j = j + 1) { y[i] = 1.0; } }",
            ),
            (
                "ternary",
                "using namespace metal; kernel void k(device float* y [[buffer(0)]], uint i [[thread_position_in_grid]]) { y[i] = (i < 4) ? 1.0 : 0.0; }",
            ),
            (
                "float4x4",
                "using namespace metal; struct M { float4x4 mvp; }; kernel void k(constant M& m [[buffer(0)]]) {}",
            ),
            (
                "builtin_sin",
                "using namespace metal; kernel void k(device float* y [[buffer(0)]], uint i [[thread_position_in_grid]]) { y[i] = sin(y[i]); }",
            ),
            (
                "tex_read",
                "using namespace metal; kernel void k(texture2d<float> t [[texture(0)]], device float4* o [[buffer(0)]], uint2 g [[thread_position_in_grid]]) { o[g.x] = t.read(g); }",
            ),
            (
                "bang_on_int",
                "using namespace metal; kernel void k(device int* a [[buffer(0)]], uint i [[thread_position_in_grid]]) { if (!a[i]) { a[i] = 1; } }",
            ),
            (
                "device_struct_buffer",
                "using namespace metal; struct P { float x; }; kernel void k(device P* a [[buffer(0)]], uint i [[thread_position_in_grid]]) {}",
            ),
            (
                "hex_literal",
                "using namespace metal; kernel void k(device uint* a [[buffer(0)]], uint i [[thread_position_in_grid]]) { a[i] = 0xFF; }",
            ),
            (
                "scientific_literal",
                "using namespace metal; kernel void k(device float* a [[buffer(0)]], uint i [[thread_position_in_grid]]) { a[i] = 1e-5f; }",
            ),
            (
                "invalid_swizzle",
                "using namespace metal; kernel void k(device float2* a [[buffer(0)]], device float* b [[buffer(1)]], uint i [[thread_position_in_grid]]) { b[i] = a[i].z; }",
            ),
            (
                "float_bitwise",
                "using namespace metal; kernel void k(device float* a [[buffer(0)]], uint i [[thread_position_in_grid]]) { a[i] = a[i] & 1.0; }",
            ),
            (
                "half_device_buffer",
                "using namespace metal; kernel void k(device half* a [[buffer(0)]], uint i [[thread_position_in_grid]]) { a[i] = a[i]; }",
            ),
            (
                "bool_uniform_struct",
                "using namespace metal; struct U { bool enabled; }; kernel void k(constant U& u [[buffer(0)]], device uint* o [[buffer(1)]], uint i [[thread_position_in_grid]]) { if (u.enabled) { o[i] = 1; } }",
            ),
            (
                "half_stage_in",
                "using namespace metal; struct V { float4 pos [[position]]; half4 c; }; fragment float4 f(V in [[stage_in]]) { return float4(1.0); }",
            ),
        ];
        for (name, src) in cases {
            let err = compile_msl_to_mtlb(src, &[], &MtlbOptions::default()).unwrap_err();
            assert!(
                matches!(err, CompileError::Tier2Required { .. }),
                "case '{name}' expected Tier2Required (exit 42), got {err:?}"
            );
        }

        // Identifiers containing `mesh` or `object` as variable names (NOT stage qualifiers) MUST NOT falsely trigger Tier-2!
        let var_named_mesh = r#"
            // UTF-8 comment: café 🚀
            using namespace metal;
            kernel void k(device const float* mesh_buf [[buffer(0)]],
                          device float* object_out [[buffer(1)]],
                          uint i [[thread_position_in_grid]]) {
                float object = mesh_buf[i];
                object_out[i] = object + 1.0;
            }
        "#;
        assert!(compile_msl_to_mtlb(var_named_mesh, &[], &MtlbOptions::default()).is_ok());

        // C/MSL operator precedence: `a | b & c` MUST parse as `a | (b & c)` (BitAnd binds tighter than BitOr).
        let prec_src = r#"
            using namespace metal;
            kernel void prec(device const uint* a [[buffer(0)]],
                             device const uint* b [[buffer(1)]],
                             device const uint* c [[buffer(2)]],
                             device uint* outp [[buffer(3)]],
                             uint i [[thread_position_in_grid]]) {
                outp[i] = a[i] | b[i] & c[i];
            }
        "#;
        let parsed_mod = crate::msl::parse_msl(prec_src, &[]).expect("precedence shader parses");
        match &parsed_mod.entries[0].body[0] {
            crate::msl::Stmt::Assign {
                value:
                    crate::msl::Expr::Binary {
                        op: crate::msl::BinOp::BitOr,
                        rhs,
                        ..
                    },
                ..
            } => {
                assert!(
                    matches!(
                        rhs.as_ref(),
                        crate::msl::Expr::Binary {
                            op: crate::msl::BinOp::BitAnd,
                            ..
                        }
                    ),
                    "expected BitAnd nested under BitOr for `a | b & c`, got {rhs:?}"
                );
            }
            other => panic!("unexpected AST for `a | b & c`: {other:?}"),
        }
        assert!(compile_msl_to_mtlb(prec_src, &[], &MtlbOptions::default()).is_ok());
    }

    #[test]
    fn probe_style_saxpy_and_tri_shaders_compile_to_valid_spirv_mtlb() {
        let msl = r#"
            #include <metal_stdlib>
            using namespace metal;
            struct Params { float scale; float bias; uint count; };
            kernel void saxpy_bytes(device const float* x [[buffer(0)]],
                                    device float* y [[buffer(1)]],
                                    constant Params& p [[buffer(2)]],
                                    uint i [[thread_position_in_grid]]) {
                if (i < p.count) y[i] = p.scale * x[i] + p.bias;
            }
            struct VOut { float4 pos [[position]]; float4 color; float2 uv; };
            vertex VOut tri_vs(uint vid [[vertex_id]],
                               constant float4* pos [[buffer(0)]],
                               constant float4* col [[buffer(1)]]) {
                VOut o;
                o.pos = float4(pos[vid].xyz, 1.0);
                o.color = col[vid];
                o.uv = float2(0.0);
                return o;
            }
            fragment float4 color_fs(VOut in [[stage_in]]) { return in.color; }
            fragment float4 solid_fs(VOut in [[stage_in]], constant float4& c [[buffer(0)]]) { return c; }
        "#;
        let mtlb = compile_msl_to_mtlb(msl, &[], &MtlbOptions::for_sdk("iphonesimulator"))
            .expect("probe shaders compile cleanly");
        let parsed = parse_mtlb(&mtlb).expect("probe MTLB parses cleanly");
        assert_eq!(parsed.functions.len(), 4);
        assert_eq!(
            parsed.functions.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["saxpy_bytes", "tri_vs", "color_fs", "solid_fs"]
        );
        for f in &parsed.functions {
            spirv::validate_spirv_bytes(&f.dksv.spirv_bytes).unwrap();
        }
    }

    #[test]
    fn hash_tampering_and_bad_dksv_are_rejected() {
        let mut bytes = compile_msl_to_mtlb(SAMPLE_COMPUTE_MSL, &[], &MtlbOptions::default()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        let err = parse_mtlb(&bytes).unwrap_err();
        assert!(err.contains("HASH mismatch"), "{err}");

        let bad_env = encode_dksv_envelope("bad", ShaderStage::Compute, &[1, 2, 3, 4]);
        assert!(bad_env.is_err());

        let mut valid_spv = vec![0u8; 20];
        valid_spv[0..4].copy_from_slice(&SPIRV_MAGIC_LE);
        let env = encode_dksv_envelope("main_cs", ShaderStage::Compute, &valid_spv).unwrap();
        let dec = decode_dksv_envelope(&env).unwrap();
        assert_eq!(dec.entry_name, "main_cs");
        assert_eq!(dec.stage, ShaderStage::Compute);
    }
}
