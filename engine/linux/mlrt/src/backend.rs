//! Runtime hardware backend selector (ONNX Runtime `dlopen` / Windows DirectML `LoadLibraryW` /
//! Vulkan Compute `dlopen` / CPU SIMD AVX2+FMA / NEON) + fail-closed model registry.

use crate::tensor::{
    active_simd_isa, build_mobilenetv2_model, build_transformer_2layer_model,
    build_unsupported_custom_model, GraphModel, MlError, Tensor,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    CpuSimd = 1,
    OnnxRuntime = 2,
    VulkanCompute = 3,
    DirectMl = 4,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CpuSimd => "cpu-simd",
            Self::OnnxRuntime => "onnx-runtime",
            Self::VulkanCompute => "vulkan-compute",
            Self::DirectMl => "directml",
        }
    }

    pub fn id(self) -> u32 {
        self as u32
    }
}

#[derive(Debug, Clone)]
pub struct BackendProbe {
    pub onnx_runtime_available: bool,
    pub vulkan_available: bool,
    pub directml_available: bool,
    pub llama_cpp_available: bool,
    pub simd_isa: &'static str,
    pub selected: BackendKind,
}

#[cfg(unix)]
pub(crate) fn probe_dynamic_symbol(lib_names: &[&str], symbol: &str) -> bool {
    use std::ffi::CString;
    let Ok(sym_c) = CString::new(symbol) else {
        return false;
    };
    for &lib in lib_names {
        let Ok(lib_c) = CString::new(lib) else {
            continue;
        };
        unsafe {
            let handle = libc::dlopen(lib_c.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if !handle.is_null() {
                let ptr = libc::dlsym(handle, sym_c.as_ptr());
                libc::dlclose(handle);
                if !ptr.is_null() {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(windows)]
pub(crate) fn probe_dynamic_symbol(lib_names: &[&str], symbol: &str) -> bool {
    use std::ffi::{c_char, c_void, CString};
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }
    let Ok(sym_c) = CString::new(symbol) else {
        return false;
    };
    for &lib in lib_names {
        let wide: Vec<u16> = lib.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let h = LoadLibraryW(wide.as_ptr());
            if !h.is_null() {
                let p = GetProcAddress(h, sym_c.as_ptr());
                let _ = FreeLibrary(h);
                if !p.is_null() {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn probe_dynamic_symbol(_lib_names: &[&str], _symbol: &str) -> bool {
    false
}

impl BackendProbe {
    pub fn detect() -> Self {
        #[cfg(unix)]
        let (onnx, vulkan, directml, llama) = (
            probe_dynamic_symbol(
                &["libonnxruntime.so", "libonnxruntime.so.1", "libonnxruntime.dylib"],
                "OrtGetApiBase",
            ),
            probe_dynamic_symbol(&["libvulkan.so.1", "libvulkan.so"], "vkCreateInstance"),
            false,
            probe_dynamic_symbol(&["libllama.so", "libllama.so.0", "libllama.dylib"], "llama_backend_init"),
        );

        #[cfg(windows)]
        let (onnx, vulkan, directml, llama) = (
            probe_dynamic_symbol(&["onnxruntime.dll"], "OrtGetApiBase"),
            probe_dynamic_symbol(&["vulkan-1.dll"], "vkCreateInstance"),
            probe_dynamic_symbol(&["DirectML.dll"], "DMLCreateDevice"),
            probe_dynamic_symbol(&["llama.dll"], "llama_backend_init"),
        );

        #[cfg(not(any(unix, windows)))]
        let (onnx, vulkan, directml, llama) = (false, false, false, false);

        let override_env = std::env::var("X86SIM_ML_BACKEND").unwrap_or_else(|_| "auto".into());
        let selected = match override_env.to_ascii_lowercase().as_str() {
            "cpu" | "cpu-simd" => BackendKind::CpuSimd,
            "onnx" | "onnxruntime" if onnx => BackendKind::OnnxRuntime,
            "directml" if directml => BackendKind::DirectMl,
            "vulkan" if vulkan => BackendKind::VulkanCompute,
            _ => {
                if directml {
                    BackendKind::DirectMl
                } else if onnx {
                    BackendKind::OnnxRuntime
                } else if vulkan {
                    BackendKind::VulkanCompute
                } else {
                    BackendKind::CpuSimd
                }
            }
        };

        Self {
            onnx_runtime_available: onnx,
            vulkan_available: vulkan,
            directml_available: directml,
            llama_cpp_available: llama,
            simd_isa: active_simd_isa(),
            selected,
        }
    }

    pub fn caps_mask(&self) -> u32 {
        let mut mask = 0b111u32; // bit 0: zero-copy memfd, bit 1: fp16, bit 2: bgra8 iosurface
        if self.llama_cpp_available {
            mask |= 1 << 3;
        }
        if self.onnx_runtime_available {
            mask |= 1 << 4;
        }
        if self.directml_available {
            mask |= 1 << 5;
        }
        if self.vulkan_available {
            mask |= 1 << 6;
        }
        mask
    }
}

pub struct MlEngine {
    pub probe: BackendProbe,
    next_id: AtomicU32,
    models: HashMap<u32, GraphModel>,
}

impl MlEngine {
    pub fn new() -> Self {
        Self {
            probe: BackendProbe::detect(),
            next_id: AtomicU32::new(1),
            models: HashMap::new(),
        }
    }

    /// Loads a model by spec (`builtin:mobilenetv2`, `builtin:transformer2l`, `builtin:unsupported_custom`,
    /// or fails closed with `Err(MlError::UnsupportedOp)` for unknown `.mlmodelc` packages so the guest falls back to CPU CoreML!).
    pub fn load_model(&mut self, spec: &str) -> Result<(u32, usize, usize), MlError> {
        let model = match spec.trim() {
            "builtin:mobilenetv2" => build_mobilenetv2_model(),
            "builtin:transformer2l" => build_transformer_2layer_model(),
            "builtin:unsupported_custom" => {
                // Fail-closed immediately on load when graph contains an unsupported CoreML op!
                let m = build_unsupported_custom_model();
                for op in &m.ops {
                    if let crate::tensor::GraphOp::UnsupportedCustom(name) = op {
                        return Err(MlError::UnsupportedOp(name.clone()));
                    }
                }
                m
            }
            other => {
                // Fail-closed for arbitrary proprietary .mlmodelc directories not yet converted to GraphModel/ONNX.
                return Err(MlError::UnsupportedOp(format!(
                    "model '{other}' requires unsupported CoreML MIL ops (falling back to Apple CPU CoreML)"
                )));
            }
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.models.insert(id, model);
        Ok((id, 1, 1))
    }

    pub fn load_custom_graph(&mut self, model: GraphModel) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.models.insert(id, model);
        id
    }

    pub fn unload_model(&mut self, model_id: u32) -> bool {
        self.models.remove(&model_id).is_some()
    }

    pub fn infer(&self, model_id: u32, input: &Tensor) -> Result<Tensor, MlError> {
        let model = self
            .models
            .get(&model_id)
            .ok_or_else(|| MlError::ModelNotFound(format!("model_id {model_id}")))?;
        model.run(input)
    }
}

impl Default for MlEngine {
    fn default() -> Self {
        Self::new()
    }
}
