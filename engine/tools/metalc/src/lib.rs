//! Zero-Darling Tier-1 Metal Shader Compiler (`darwinkit-metalc`).
//!
//! Compiles standard Metal Shading Language (`.metal`) vertex, fragment, and compute shaders
//! directly to SPIR-V 1.3 and packs them inside spec-valid Apple `MTLB` containers with
//! `FUNC`/`NAME`/`TYPE`/`HASH`/`OFFT`/`VERS`/`MDSZ`/`ENDT` tags and `DKSV` SPIR-V payloads.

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

    #[test]
    fn seam_a_exact_mtlb_tags_and_dksv_envelope_round_trip() {
        let bytes = compile_msl_to_mtlb(SAMPLE_COMPUTE_MSL, &[], &MtlbOptions::default())
            .expect("Tier-1 compute shader compiles");

        // Verify raw MTLB header magic and layout.
        assert!(bytes.len() > MTLB_HEADER_SIZE);
        assert_eq!(&bytes[0..4], &MTLB_MAGIC);
        assert_eq!(u16::from_le_bytes(bytes[6..8].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(bytes[16..24].try_into().unwrap()), bytes.len() as u64);

        let parsed = parse_mtlb(&bytes).expect("round-trip MTLB parse succeeds");
        assert_eq!(parsed.functions.len(), 1);
        let f = &parsed.functions[0];
        assert_eq!(f.func_index, Some(0));
        assert_eq!(f.name, "vadd");
        assert_eq!(f.stage, ShaderStage::Compute);
        // Verify exact required Apple MTLB function-list tags are present in order.
        assert_eq!(
            f.raw_tags,
            vec![*b"FUNC", *b"NAME", *b"TYPE", *b"HASH", *b"OFFT", *b"VERS", *b"MDSZ", *b"ENDT"]
        );

        // Verify exact Seam A DKSV envelope byte layout at bitcode_offset + OFFT.bitcode.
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

        // Validate SPIR-V word framing independently.
        let words = spirv::validate_spirv_bytes(spirv).expect("SPIR-V binary structurally valid");
        assert_eq!(words[0], 0x0723_0203);
        assert_eq!(f.dksv.entry_name, "vadd");
        assert_eq!(f.dksv.spirv_bytes, spirv);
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
        for (idx, func) in parsed.functions.iter().enumerate() {
            assert_eq!(func.func_index, Some(idx as u32));
            assert_eq!(&func.dksv.spirv_bytes[0..4], &SPIRV_MAGIC_LE);
            spirv::validate_spirv_bytes(&func.dksv.spirv_bytes).unwrap();
        }
    }

    #[test]
    fn tier2_features_trigger_clean_fallback_error() {
        let fconst_msl = r#"
            #include <metal_stdlib>
            using namespace metal;
            constant float fc_scale [[function_constant(0)]];
            kernel void fconst(device float* y [[buffer(0)]], uint i [[thread_position_in_grid]]) {
                y[i] = fc_scale;
            }
        "#;
        let err = compile_msl_to_mtlb(fconst_msl, &[], &MtlbOptions::default()).unwrap_err();
        assert!(matches!(err, CompileError::Tier2Required { .. }), "{err}");

        let ray_msl = r#"
            using namespace metal;
            kernel void rt(raytracing::acceleration_structure<> a [[buffer(0)]]) {}
        "#;
        let err2 = compile_msl_to_mtlb(ray_msl, &[], &MtlbOptions::default()).unwrap_err();
        assert!(matches!(err2, CompileError::Tier2Required { .. }), "{err2}");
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
