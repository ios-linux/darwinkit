//! Wave T (E15 / FEAT-T-ML): CoreML / Vision / FoundationModels host inference runtime.

pub mod backend;
pub mod mmhost_llm;
pub mod proto;
pub mod server;
pub mod tensor;

#[derive(Debug, Clone)]
pub struct AccuracyReport {
    pub model_name: &'static str,
    pub max_abs_err: f64,
    pub simd_isa: &'static str,
    pub avg_ms: f64,
    pub pass_lt_1e3: bool,
}

/// Runs deterministic MobileNetV2 & 2-layer Transformer accuracy + latency checks against FP64 golden references.
pub fn run_accuracy_and_speed_suite(iters: usize) -> Vec<AccuracyReport> {
    use std::time::Instant;
    let iters = iters.max(1);

    let mn = tensor::build_mobilenetv2_model();
    let mn_in_data: Vec<f32> = (0..(1 * 3 * 16 * 16))
        .map(|i| ((i % 29) as f32 - 14.0) * 0.07)
        .collect();
    let mn_in = tensor::Tensor::from_vec(mn.input_shape.clone(), mn_in_data).unwrap();
    let mn_golden = tensor::evaluate_graph_golden_f64(&mn, &mn_in).unwrap();
    let t0 = Instant::now();
    let mut mn_out = mn.run(&mn_in).unwrap();
    for _ in 1..iters {
        mn_out = mn.run(&mn_in).unwrap();
    }
    let mn_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    let mn_err = mn_out
        .data
        .iter()
        .zip(mn_golden.iter())
        .map(|(&a, &b)| ((a as f64) - b).abs())
        .fold(0.0f64, f64::max);

    let tr = tensor::build_transformer_2layer_model();
    let tr_in_data: Vec<f32> = (0..(16 * 32))
        .map(|i| ((i % 23) as f32 - 11.0) * 0.09)
        .collect();
    let tr_in = tensor::Tensor::from_vec(tr.input_shape.clone(), tr_in_data).unwrap();
    let tr_golden = tensor::evaluate_graph_golden_f64(&tr, &tr_in).unwrap();
    let t1 = Instant::now();
    let mut tr_out = tr.run(&tr_in).unwrap();
    for _ in 1..iters {
        tr_out = tr.run(&tr_in).unwrap();
    }
    let tr_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    let tr_err = tr_out
        .data
        .iter()
        .zip(tr_golden.iter())
        .map(|(&a, &b)| ((a as f64) - b).abs())
        .fold(0.0f64, f64::max);

    let isa = tensor::active_simd_isa();
    vec![
        AccuracyReport {
            model_name: "mobilenetv2",
            max_abs_err: mn_err,
            simd_isa: isa,
            avg_ms: mn_ms,
            pass_lt_1e3: mn_err < 1e-3,
        },
        AccuracyReport {
            model_name: "transformer2l",
            max_abs_err: tr_err,
            simd_isa: isa,
            avg_ms: tr_ms,
            pass_lt_1e3: tr_err < 1e-3,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MlEngine;
    use crate::mmhost_llm::{
        decode_xpc_frame, encode_xpc_frame, GenerableField, GenerableSchema, GenerableType,
        MmhostLlmAdapter, XpcFrameKind, XpcValue,
    };
    use crate::proto::{
        encode_model_load_req, SimmlBufKind, SimmlDType, SimmlHeader, SimmlInferReqHeader,
        SimmlInferRespHeader, SimmlModelLoadResp, SimmlOp, SimmlStatus, SimmlTensorDesc,
        SIMML_MAGIC, SIMML_PROTO_VERSION,
    };
    use crate::tensor::{
        bgra8_iosurface_to_nchw_f32, f16_to_f32, f32_to_f16, matmul_2d, matmul_2d_scalar, MlError,
    };

    #[test]
    fn tcp_loopback_inline_infer_roundtrip() {
        use crate::server::tcp_transport::{handle_connection, recv_frame, send_frame};
        use crate::server::ServerState;
        use std::net::{TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let state = Arc::new(Mutex::new(ServerState::new()));
        let srv = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                handle_connection(stream, state);
            }
        });

        let mut client = TcpStream::connect(addr).expect("connect loopback");
        let lreq = encode_model_load_req(2, "builtin:mobilenetv2");
        let lhdr = SimmlHeader {
            magic: SIMML_MAGIC,
            version: SIMML_PROTO_VERSION,
            op: SimmlOp::ModelLoad as u16,
            seq: 1,
            payload_len: lreq.len() as u32,
            status: 0,
        };
        send_frame(&mut client, &lhdr, &lreq).expect("send load");
        let (lrh, lbody) = recv_frame(&mut client).expect("recv load");
        assert_eq!(SimmlStatus::from_i32(lrh.status), SimmlStatus::Ok);
        let lresp = SimmlModelLoadResp::decode(&lbody).expect("load resp");

        let input_vals: Vec<f32> = (0..(3 * 16 * 16)).map(|i| ((i % 29) as f32 - 14.0) * 0.07).collect();
        let mut raw_in = Vec::with_capacity(input_vals.len() * 4);
        for &v in &input_vals {
            raw_in.extend_from_slice(&v.to_le_bytes());
        }
        let in_desc = SimmlTensorDesc {
            kind: SimmlBufKind::Inline as u32,
            dtype: SimmlDType::Fp32 as u32,
            arena_id: 0,
            ndim: 4,
            offset: 0,
            byte_len: raw_in.len() as u64,
            shape: [1, 3, 16, 16],
            strides: [768, 256, 16, 1],
        };
        let out_desc = SimmlTensorDesc {
            kind: SimmlBufKind::Inline as u32,
            dtype: SimmlDType::Fp32 as u32,
            arena_id: 0,
            ndim: 2,
            offset: 0,
            byte_len: 10 * 4,
            shape: [1, 10, 0, 0],
            strides: [10, 1, 0, 0],
        };
        let ireq = SimmlInferReqHeader { model_id: lresp.model_id, num_inputs: 1, num_outputs: 1, flags: 0 };
        let mut ipayload = Vec::new();
        ipayload.extend_from_slice(&ireq.encode());
        ipayload.extend_from_slice(&in_desc.encode());
        ipayload.extend_from_slice(&out_desc.encode());
        ipayload.extend_from_slice(&raw_in);
        let ihdr = SimmlHeader {
            magic: SIMML_MAGIC,
            version: SIMML_PROTO_VERSION,
            op: SimmlOp::Infer as u16,
            seq: 2,
            payload_len: ipayload.len() as u32,
            status: 0,
        };
        send_frame(&mut client, &ihdr, &ipayload).expect("send infer");
        let (irh, ibody) = recv_frame(&mut client).expect("recv infer");
        assert_eq!(SimmlStatus::from_i32(irh.status), SimmlStatus::Ok);
        let iresp = SimmlInferRespHeader::decode(&ibody).expect("infer resp hdr");
        assert_eq!(iresp.inline_bytes, 40);
        let got: Vec<f32> = ibody[16..56]
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let mn = tensor::build_mobilenetv2_model();
        let golden = tensor::evaluate_graph_golden_f64(
            &mn,
            &tensor::Tensor::from_vec(vec![1, 3, 16, 16], input_vals).unwrap(),
        )
        .unwrap();
        let err = got
            .iter()
            .zip(golden.iter())
            .map(|(&a, &b)| ((a as f64) - b).abs())
            .fold(0.0f64, f64::max);
        assert!(err < 1e-3, "tcp inline inference max_abs_err={err}");

        drop(client);
        srv.join().expect("server thread");
    }

    #[test]
    fn mobilenetv2_and_transformer2l_accuracy_below_1e3() {
        let reports = run_accuracy_and_speed_suite(2);
        assert_eq!(reports.len(), 2);
        for r in &reports {
            assert!(
                r.max_abs_err < 1e-3,
                "model {} exceeded accuracy gate: max_abs_err={}",
                r.model_name,
                r.max_abs_err
            );
            assert!(r.pass_lt_1e3);
        }
    }

    #[test]
    fn simd_matmul_matches_scalar_reference() {
        let (m, k, n) = (17, 37, 19);
        let a: Vec<f32> = (0..m * k).map(|i| ((i % 13) as f32 - 6.0) * 0.25).collect();
        let b: Vec<f32> = (0..k * n).map(|i| ((i % 11) as f32 - 5.0) * 0.2).collect();
        let bias: Vec<f32> = (0..n).map(|i| i as f32 * 0.05).collect();
        let simd = matmul_2d(&a, &b, Some(&bias), m, k, n);
        let scalar = matmul_2d_scalar(&a, &b, Some(&bias), m, k, n);
        let max_err = simd
            .iter()
            .zip(scalar.iter())
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max);
        assert!(max_err < 1e-4, "simd vs scalar matmul mismatch: {max_err}");
    }

    #[test]
    fn fp16_and_bgra8_iosurface_conversions() {
        for &val in &[0.0f32, -0.0, 1.0, -2.5, 0.0005, 65504.0, f32::INFINITY] {
            let h = f32_to_f16(val);
            let back = f16_to_f32(h);
            if val.is_finite() {
                assert!((back - val).abs() <= val.abs() * 2e-3 + 1e-5);
            } else {
                assert!(back.is_infinite());
            }
        }
        // 2x2 BGRA8 image with 16-byte row stride (8 bytes padding per row!)
        let mut bgra = vec![0u8; 2 * 16];
        // Pixel (0,0): B=255, G=0, R=128, A=255
        bgra[0..4].copy_from_slice(&[255, 0, 128, 255]);
        let t = bgra8_iosurface_to_nchw_f32(&bgra, 2, 2, 16, [0.0, 0.0, 0.0], [1.0, 1.0, 1.0]).unwrap();
        assert_eq!(t.shape, vec![1, 3, 2, 2]);
        assert!((t.data[0] - 128.0 / 255.0).abs() < 1e-5); // R channel
        assert!((t.data[4] - 0.0).abs() < 1e-5); // G channel
        assert!((t.data[8] - 1.0).abs() < 1e-5); // B channel
    }

    #[test]
    fn fail_closed_unsupported_op_triggers_cpu_fallback() {
        let mut engine = MlEngine::new();
        let err = engine.load_model("builtin:unsupported_custom").unwrap_err();
        assert!(matches!(err, MlError::UnsupportedOp(_)));
        let err2 = engine.load_model("/tmp/unknown_proprietary.mlmodelc").unwrap_err();
        assert!(matches!(err2, MlError::UnsupportedOp(_)));
    }

    #[test]
    fn mmhost_xpcwire_and_generable_gbnf_validation() {
        let obj = XpcValue::Dict(vec![
            ("method".into(), XpcValue::Str("generate".into())),
            ("max_tokens".into(), XpcValue::Int64(128)),
            ("stream".into(), XpcValue::Bool(false)),
            ("payload".into(), XpcValue::Data(vec![1, 2, 3, 4])),
        ]);
        let wire = encode_xpc_frame(XpcFrameKind::Request, 42, &obj);
        let (kind, id, dec) = decode_xpc_frame(&wire).expect("valid xpcwire frame");
        assert_eq!(kind, XpcFrameKind::Request);
        assert_eq!(id, 42);
        assert_eq!(dec, obj);

        let schema = GenerableSchema {
            struct_name: "WeatherSummary".into(),
            fields: vec![
                GenerableField { name: "city".into(), ty: GenerableType::String },
                GenerableField { name: "temp_c".into(), ty: GenerableType::Integer },
                GenerableField { name: "pressure".into(), ty: GenerableType::Number },
                GenerableField {
                    name: "condition".into(),
                    ty: GenerableType::Enum(vec!["sunny".into(), "cloudy".into(), "rain".into()]),
                },
                GenerableField { name: "alerts".into(), ty: GenerableType::StringArray },
            ],
        };
        let gbnf = schema.compile_gbnf();
        assert!(gbnf.contains("root ::="));
        assert!(gbnf.contains("\"sunny\""));

        // M3: test multi-byte UTF-8 JSON strings + scientific notation numbers!
        let good = r#"{"city":"東京 Café 🚀","temp_c":22,"pressure":1.01325e+3,"condition":"sunny","alerts":["UV"]}"#;
        assert!(schema.validate_json(good).is_ok());

        let good_neg_exp = r#"{"city":"Zürich","temp_c":-5,"pressure":-2.5E-4,"condition":"cloudy","alerts":[]}"#;
        assert!(schema.validate_json(good_neg_exp).is_ok());

        let bad_enum = r#"{"city":"Cupertino","temp_c":22,"pressure":101.3,"condition":"blizzard","alerts":[]}"#;
        assert!(schema.validate_json(bad_enum).is_err());

        // M4: conv2d_nchw must reject kernel > padded input without underflow panic!
        let tiny_in = tensor::Tensor::zeros(vec![1, 1, 1, 1]);
        let big_w = tensor::Tensor::zeros(vec![1, 1, 3, 3]);
        assert!(matches!(
            tensor::conv2d_nchw(&tiny_in, &big_w, None, 1, 0, 1),
            Err(MlError::InvalidShape(_))
        ));

        // Without local GGUF model & libllama, adapter must fail closed with ErrModelNotReady!
        let probe = backend::BackendProbe::detect();
        assert_eq!(probe.selected, backend::BackendKind::CpuSimd);
        let llm = MmhostLlmAdapter::from_probe(&probe);
        if !llm.is_ready() {
            assert_eq!(llm.generate_structured("hi", Some(&schema)), Err(SimmlStatus::ErrModelNotReady));
        }
    }

    #[cfg(unix)]
    #[test]
    fn mapped_arena_rejects_short_fd_and_handles_unaligned_offset() {
        use crate::server::MappedArena;
        use std::io::Write;
        use std::os::unix::io::IntoRawFd;

        let path = std::env::temp_dir().join(format!("mlrt_h6_guard_{}.bin", std::process::id()));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            let mut data = vec![0u8; 8192];
            data[4100..4108].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
            f.write_all(&data).unwrap();
        }
        // Short-FD SIGBUS guard: requesting 16384 bytes from an 8192-byte file MUST fail!
        let f_short = std::fs::File::open(&path).unwrap();
        let fd_short = f_short.into_raw_fd();
        let res = MappedArena::map_fd(fd_short, 16384, 0, false);
        assert!(res.is_err());
        unsafe { libc::close(fd_short) };

        // Unaligned offset (4100 = 4096 + 4) read-only mapping MUST succeed and read exact bytes!
        let f_ok = std::fs::File::open(&path).unwrap();
        let arena = MappedArena::map_fd(f_ok.into_raw_fd(), 8, 4100, false).expect("unaligned ro map");
        let got = arena.read_slice(0, 8).expect("slice");
        assert_eq!(u64::from_le_bytes(got.try_into().unwrap()), 0x1122_3344_5566_7788u64);
        drop(arena);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn unix_scm_rights_memfd_zero_copy_infer_roundtrip() {
        use crate::proto::SimmlArenaRegReq;
        use crate::server::unix_transport::{handle_connection, recv_frame_with_fd, send_frame_with_fd};
        use crate::server::ServerState;
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, Mutex};

        let (mut client, server_stream) = UnixStream::pair().expect("socketpair");
        let state = Arc::new(Mutex::new(ServerState::new()));
        let srv = std::thread::spawn(move || handle_connection(server_stream, state));

        // 1. Create a shared backing file/memfd (1 MiB) and mmap it MAP_SHARED on client side.
        let arena_len = 1024 * 1024usize;
        let tmp_path = std::env::temp_dir().join(format!("mlrt_test_arena_{}.shm", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)
            .expect("open shm");
        file.set_len(arena_len as u64).expect("ftruncate");
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                arena_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);

        // 2. Register arena via SCM_RIGHTS!
        let reg = SimmlArenaRegReq { arena_id: 7, flags: 0, fd_offset: 0, byte_len: arena_len as u64 };
        let hdr = SimmlHeader {
            magic: SIMML_MAGIC,
            version: SIMML_PROTO_VERSION,
            op: SimmlOp::ArenaRegister as u16,
            seq: 1,
            payload_len: 24,
            status: 0,
        };
        send_frame_with_fd(&client, &hdr, &reg.encode(), Some(fd)).expect("send arena reg");
        let (rh, _, _) = recv_frame_with_fd(&mut client).expect("recv arena reg");
        assert_eq!(SimmlStatus::from_i32(rh.status), SimmlStatus::Ok);

        // 3. Load builtin:mobilenetv2
        let lreq = encode_model_load_req(2, "builtin:mobilenetv2");
        let lhdr = SimmlHeader {
            magic: SIMML_MAGIC,
            version: SIMML_PROTO_VERSION,
            op: SimmlOp::ModelLoad as u16,
            seq: 2,
            payload_len: lreq.len() as u32,
            status: 0,
        };
        send_frame_with_fd(&client, &lhdr, &lreq, None).expect("send load");
        let (lrh, lbody, _) = recv_frame_with_fd(&mut client).expect("recv load");
        assert_eq!(SimmlStatus::from_i32(lrh.status), SimmlStatus::Ok);
        let lresp = SimmlModelLoadResp::decode(&lbody).expect("load resp");

        // 4. Write input tensor [1, 3, 16, 16] FP32 directly into shared arena at offset 0!
        let input_elems = 3 * 16 * 16;
        let input_bytes = input_elems * 4;
        let input_vals: Vec<f32> = (0..input_elems).map(|i| ((i % 29) as f32 - 14.0) * 0.07).collect();
        unsafe {
            let dst = std::slice::from_raw_parts_mut(base as *mut f32, input_elems);
            dst.copy_from_slice(&input_vals);
        }

        let in_desc = SimmlTensorDesc {
            kind: SimmlBufKind::Arena as u32,
            dtype: SimmlDType::Fp32 as u32,
            arena_id: 7,
            ndim: 4,
            offset: 0,
            byte_len: input_bytes as u64,
            shape: [1, 3, 16, 16],
            strides: [768, 256, 16, 1],
        };
        let out_off = 4096u64;
        let out_desc = SimmlTensorDesc {
            kind: SimmlBufKind::Arena as u32,
            dtype: SimmlDType::Fp32 as u32,
            arena_id: 7,
            ndim: 2,
            offset: out_off,
            byte_len: 10 * 4,
            shape: [1, 10, 0, 0],
            strides: [10, 1, 0, 0],
        };
        let ireq = SimmlInferReqHeader { model_id: lresp.model_id, num_inputs: 1, num_outputs: 1, flags: 0 };
        let mut ipayload = Vec::new();
        ipayload.extend_from_slice(&ireq.encode());
        ipayload.extend_from_slice(&in_desc.encode());
        ipayload.extend_from_slice(&out_desc.encode());

        let ihdr = SimmlHeader {
            magic: SIMML_MAGIC,
            version: SIMML_PROTO_VERSION,
            op: SimmlOp::Infer as u16,
            seq: 3,
            payload_len: ipayload.len() as u32,
            status: 0,
        };
        send_frame_with_fd(&client, &ihdr, &ipayload, None).expect("send infer");
        let (irh, _, _) = recv_frame_with_fd(&mut client).expect("recv infer");
        assert_eq!(SimmlStatus::from_i32(irh.status), SimmlStatus::Ok);

        // 5. Read zero-copy output directly out of shared arena and compare against FP64 golden!
        let got: Vec<f32> = unsafe {
            std::slice::from_raw_parts((base as *const u8).add(out_off as usize) as *const f32, 10).to_vec()
        };
        let mn = tensor::build_mobilenetv2_model();
        let golden = tensor::evaluate_graph_golden_f64(
            &mn,
            &tensor::Tensor::from_vec(vec![1, 3, 16, 16], input_vals).unwrap(),
        )
        .unwrap();
        let err = got
            .iter()
            .zip(golden.iter())
            .map(|(&a, &b)| ((a as f64) - b).abs())
            .fold(0.0f64, f64::max);
        assert!(err < 1e-3, "zero-copy memfd inference max_abs_err={err}");

        drop(client);
        srv.join().expect("server thread");
        unsafe { libc::munmap(base, arena_len) };
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
    }
}
