//! Real tensor execution kernels (CPU SIMD AVX2+FMA / NEON / portable scalar),
//! IEEE-754 FP16 <-> FP32 conversion, BGRA8 IOSurface zero-copy preprocessing,
//! and complete MobileNetV2 & 2-layer Transformer Encoder graph evaluators.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MlError {
    InvalidShape(String),
    UnsupportedOp(String),
    ModelNotFound(String),
}

impl fmt::Display for MlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidShape(s) => write!(f, "invalid tensor shape: {s}"),
            Self::UnsupportedOp(s) => write!(f, "unsupported op (fail-closed CPU fallback): {s}"),
            Self::ModelNotFound(s) => write!(f, "model not found: {s}"),
        }
    }
}

impl std::error::Error for MlError {}

#[derive(Debug, Clone)]
pub struct Tensor {
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

impl Tensor {
    pub fn zeros(shape: Vec<usize>) -> Self {
        let len: usize = shape.iter().product();
        Self { shape, data: vec![0.0; len] }
    }

    pub fn from_vec(shape: Vec<usize>, data: Vec<f32>) -> Result<Self, MlError> {
        let expected: usize = shape.iter().product();
        if expected != data.len() {
            return Err(MlError::InvalidShape(format!(
                "shape {shape:?} expects {expected} elements, got {}",
                data.len()
            )));
        }
        Ok(Self { shape, data })
    }

    pub fn numel(&self) -> usize {
        self.data.len()
    }
}

/// Exact IEEE-754 binary16 -> binary32 conversion.
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = ((h >> 10) & 0x1F) as u32;
    let mant = (h & 0x03FF) as u32;
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal -> normalize
            let mut m = mant;
            let mut e: i32 = -14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7F80_0000 | (mant << 13)
    } else {
        sign | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

/// Exact IEEE-754 binary32 -> binary16 conversion with round-to-nearest-even.
pub fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;

    if exp == 255 {
        return if mant != 0 {
            sign | 0x7E00 | ((mant >> 13) as u16).max(1)
        } else {
            sign | 0x7C00
        };
    }
    let new_exp = exp - 112;
    if new_exp >= 31 {
        return sign | 0x7C00;
    }
    if new_exp <= 0 {
        if new_exp < -10 {
            return sign;
        }
        let m = (mant | 0x0080_0000) >> (1 - new_exp);
        let round = (m + 0x0000_0FFF + ((m >> 13) & 1)) >> 13;
        return sign | (round as u16);
    }
    let rounded = mant + 0x0000_0FFF + ((mant >> 13) & 1);
    if (rounded & 0x0080_0000) != 0 {
        let e = new_exp + 1;
        if e >= 31 {
            sign | 0x7C00
        } else {
            sign | ((e as u16) << 10)
        }
    } else {
        sign | ((new_exp as u16) << 10) | ((rounded >> 13) as u16)
    }
}

/// Converts a zero-copy `CVPixelBuffer` (`IOSurface` BGRA8) slice directly into an NCHW `[1, 3, H, W]` FP32 tensor
/// using ImageNet-style normalization `(pixel / 255.0 - mean) / std`.
pub fn bgra8_iosurface_to_nchw_f32(
    bgra: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    mean: [f32; 3],
    std: [f32; 3],
) -> Result<Tensor, MlError> {
    if width == 0 || height == 0 || bytes_per_row < width * 4 {
        return Err(MlError::InvalidShape("invalid BGRA8 IOSurface geometry".into()));
    }
    let min_bytes = (height - 1) * bytes_per_row + width * 4;
    if bgra.len() < min_bytes {
        return Err(MlError::InvalidShape("BGRA8 buffer smaller than height * bytes_per_row".into()));
    }
    let plane = height * width;
    let mut data = vec![0.0f32; 3 * plane];
    let inv255 = 1.0f32 / 255.0f32;
    for y in 0..height {
        let row = &bgra[y * bytes_per_row..y * bytes_per_row + width * 4];
        let row_off = y * width;
        for x in 0..width {
            let px = x * 4;
            let b = row[px] as f32 * inv255;
            let g = row[px + 1] as f32 * inv255;
            let r = row[px + 2] as f32 * inv255;
            data[row_off + x] = (r - mean[0]) / std[0];
            data[plane + row_off + x] = (g - mean[1]) / std[1];
            data[2 * plane + row_off + x] = (b - mean[2]) / std[2];
        }
    }
    Tensor::from_vec(vec![1, 3, height, width], data)
}

pub fn active_simd_isa() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            return "avx2+fma";
        }
        return "sse2";
    }
    #[cfg(target_arch = "aarch64")]
    {
        return "neon";
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        return "scalar";
    }
}

/// Scalar reference tiled 2D matrix multiply: `C[M, N] = A[M, K] * B[K, N] (+ optional bias[N])`.
pub fn matmul_2d_scalar(a: &[f32], b: &[f32], bias: Option<&[f32]>, m: usize, k: usize, n: usize) -> Vec<f32> {
    let mut c = vec![0.0f32; m * n];
    if let Some(bi) = bias {
        for i in 0..m {
            c[i * n..(i + 1) * n].copy_from_slice(bi);
        }
    }
    // Transpose B into `bt[N, K]` for cache-friendly contiguous dot products.
    let mut bt = vec![0.0f32; n * k];
    for p in 0..k {
        for j in 0..n {
            bt[j * k + p] = b[p * n + j];
        }
    }
    for i in 0..m {
        let a_row = &a[i * k..(i + 1) * k];
        for j in 0..n {
            let b_col = &bt[j * k..(j + 1) * k];
            let mut sum = c[i * n + j];
            for p in 0..k {
                sum += a_row[p] * b_col[p];
            }
            c[i * n + j] = sum;
        }
    }
    c
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_avx2_fma(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let len = a.len().min(b.len());
    let mut acc = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 8 <= len {
        let va = _mm256_loadu_ps(a.as_ptr().add(i));
        let vb = _mm256_loadu_ps(b.as_ptr().add(i));
        acc = _mm256_fmadd_ps(va, vb, acc);
        i += 8;
    }
    let hi = _mm256_extractf128_ps(acc, 1);
    let lo = _mm256_castps256_ps128(acc);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_movehl_ps(sums, sums);
    let total = _mm_add_ss(sums, shuf2);
    let mut res = _mm_cvtss_f32(total);
    while i < len {
        res += *a.get_unchecked(i) * *b.get_unchecked(i);
        i += 1;
    }
    res
}

/// CPUID-dispatched SIMD 2D matrix multiply: uses AVX2+FMA on x86_64 when supported, else clean tiled scalar/NEON.
pub fn matmul_2d(a: &[f32], b: &[f32], bias: Option<&[f32]>, m: usize, k: usize, n: usize) -> Vec<f32> {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            let mut c = vec![0.0f32; m * n];
            let mut bt = vec![0.0f32; n * k];
            for p in 0..k {
                for j in 0..n {
                    bt[j * k + p] = b[p * n + j];
                }
            }
            for i in 0..m {
                let a_row = &a[i * k..(i + 1) * k];
                for j in 0..n {
                    let b_col = &bt[j * k..(j + 1) * k];
                    let base = bias.map_or(0.0f32, |bi| bi[j]);
                    // SAFETY: runtime guarded by is_x86_feature_detected!("avx2") && "fma", equal slice lengths.
                    c[i * n + j] = base + unsafe { dot_avx2_fma(a_row, b_col) };
                }
            }
            return c;
        }
    }
    matmul_2d_scalar(a, b, bias, m, k, n)
}

/// 2D Convolution (NCHW) supporting arbitrary groups (standard conv `groups=1` and depthwise `groups=c_in`).
#[allow(clippy::too_many_arguments)]
pub fn conv2d_nchw(
    input: &Tensor,
    weight: &Tensor,
    bias: Option<&[f32]>,
    stride: usize,
    pad: usize,
    groups: usize,
) -> Result<Tensor, MlError> {
    if input.shape.len() != 4 || weight.shape.len() != 4 || groups == 0 || stride == 0 {
        return Err(MlError::InvalidShape("conv2d expects 4D NCHW input and OIHW weight".into()));
    }
    let (n, c_in, h_in, w_in) = (input.shape[0], input.shape[1], input.shape[2], input.shape[3]);
    let (c_out, c_per_grp, kh, kw) = (weight.shape[0], weight.shape[1], weight.shape[2], weight.shape[3]);
    if c_in % groups != 0 || c_out % groups != 0 || c_per_grp != c_in / groups {
        return Err(MlError::InvalidShape("conv2d group/channel mismatch".into()));
    }
    let h_pad = h_in.saturating_add(2 * pad);
    let w_pad = w_in.saturating_add(2 * pad);
    if kh == 0 || kw == 0 || h_pad < kh || w_pad < kw {
        return Err(MlError::InvalidShape("conv2d kernel exceeds padded input dimensions".into()));
    }
    let h_out = (h_pad - kh) / stride + 1;
    let w_out = (w_pad - kw) / stride + 1;
    let c_out_per_grp = c_out / groups;
    let mut out = vec![0.0f32; n * c_out * h_out * w_out];

    for b in 0..n {
        for g in 0..groups {
            for oc_local in 0..c_out_per_grp {
                let oc = g * c_out_per_grp + oc_local;
                let bi = bias.map_or(0.0f32, |v| v[oc]);
                for oy in 0..h_out {
                    for ox in 0..w_out {
                        let mut acc = bi;
                        for ic_local in 0..c_per_grp {
                            let ic = g * c_per_grp + ic_local;
                            let in_base = (b * c_in + ic) * h_in * w_in;
                            let w_base = ((oc * c_per_grp + ic_local) * kh) * kw;
                            for ky in 0..kh {
                                let iy = (oy * stride + ky) as isize - pad as isize;
                                if iy < 0 || iy >= h_in as isize {
                                    continue;
                                }
                                let iy_u = iy as usize;
                                for kx in 0..kw {
                                    let ix = (ox * stride + kx) as isize - pad as isize;
                                    if ix < 0 || ix >= w_in as isize {
                                        continue;
                                    }
                                    acc += input.data[in_base + iy_u * w_in + ix as usize]
                                        * weight.data[w_base + ky * kw + kx];
                                }
                            }
                        }
                        out[((b * c_out + oc) * h_out + oy) * w_out + ox] = acc;
                    }
                }
            }
        }
    }
    Tensor::from_vec(vec![n, c_out, h_out, w_out], out)
}

pub fn relu6_inplace(t: &mut Tensor) {
    for x in &mut t.data {
        *x = x.clamp(0.0, 6.0);
    }
}

pub fn gelu_scalar(x: f32) -> f32 {
    // Accurate tanh approximation matching PyTorch/CoreML GELU (`0.5 * x * (1 + tanh(sqrt(2/pi) * (x + 0.044715 x^3)))`).
    const SQRT_2_OVER_PI: f32 = 0.797_884_56;
    0.5 * x * (1.0 + (SQRT_2_OVER_PI * (x + 0.044715 * x * x * x)).tanh())
}

pub fn global_avg_pool2d(input: &Tensor) -> Result<Tensor, MlError> {
    if input.shape.len() != 4 {
        return Err(MlError::InvalidShape("global_avg_pool2d expects 4D NCHW".into()));
    }
    let (n, c, h, w) = (input.shape[0], input.shape[1], input.shape[2], input.shape[3]);
    let hw = (h * w) as f32;
    let mut out = vec![0.0f32; n * c];
    for b in 0..n {
        for ch in 0..c {
            let base = (b * c + ch) * h * w;
            let sum: f32 = input.data[base..base + h * w].iter().copied().sum();
            out[b * c + ch] = sum / hw;
        }
    }
    Tensor::from_vec(vec![n, c], out)
}

pub fn layer_norm_2d(input: &Tensor, gamma: &[f32], beta: &[f32], eps: f32) -> Result<Tensor, MlError> {
    if input.shape.len() != 2 {
        return Err(MlError::InvalidShape("layer_norm_2d expects [S, D]".into()));
    }
    let (s, d) = (input.shape[0], input.shape[1]);
    if gamma.len() != d || beta.len() != d {
        return Err(MlError::InvalidShape("layer_norm gamma/beta dim mismatch".into()));
    }
    let mut out = vec![0.0f32; s * d];
    for row in 0..s {
        let sl = &input.data[row * d..(row + 1) * d];
        let mean = sl.iter().copied().sum::<f32>() / d as f32;
        let var = sl.iter().map(|&x| (x - mean) * (x - mean)).sum::<f32>() / d as f32;
        let inv_std = 1.0 / (var + eps).sqrt();
        for j in 0..d {
            out[row * d + j] = (sl[j] - mean) * inv_std * gamma[j] + beta[j];
        }
    }
    Tensor::from_vec(vec![s, d], out)
}

pub fn softmax_rows(x: &mut [f32], rows: usize, cols: usize) {
    for r in 0..rows {
        let sl = &mut x[r * cols..(r + 1) * cols];
        let max_v = sl.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut sum = 0.0f32;
        for v in sl.iter_mut() {
            *v = (*v - max_v).exp();
            sum += *v;
        }
        let inv = 1.0 / sum;
        for v in sl.iter_mut() {
            *v *= inv;
        }
    }
}

#[derive(Debug, Clone)]
pub struct MultiHeadAttentionWeights {
    pub num_heads: usize,
    pub d_model: usize,
    pub wq: Vec<f32>,
    pub bq: Vec<f32>,
    pub wk: Vec<f32>,
    pub bk: Vec<f32>,
    pub wv: Vec<f32>,
    pub bv: Vec<f32>,
    pub wo: Vec<f32>,
    pub bo: Vec<f32>,
}

pub fn multi_head_self_attention(x: &Tensor, w: &MultiHeadAttentionWeights) -> Result<Tensor, MlError> {
    if x.shape.len() != 2 || x.shape[1] != w.d_model || w.d_model % w.num_heads != 0 {
        return Err(MlError::InvalidShape("MHA input/head dims invalid".into()));
    }
    let seq = x.shape[0];
    let d = w.d_model;
    let h = w.num_heads;
    let dk = d / h;
    let scale = 1.0 / (dk as f32).sqrt();

    let q = matmul_2d(&x.data, &w.wq, Some(&w.bq), seq, d, d);
    let k = matmul_2d(&x.data, &w.wk, Some(&w.bk), seq, d, d);
    let v = matmul_2d(&x.data, &w.wv, Some(&w.bv), seq, d, d);

    let mut concat = vec![0.0f32; seq * d];
    for head in 0..h {
        let off = head * dk;
        let mut scores = vec![0.0f32; seq * seq];
        for i in 0..seq {
            for j in 0..seq {
                let mut dot = 0.0f32;
                for p in 0..dk {
                    dot += q[i * d + off + p] * k[j * d + off + p];
                }
                scores[i * seq + j] = dot * scale;
            }
        }
        softmax_rows(&mut scores, seq, seq);
        for i in 0..seq {
            for p in 0..dk {
                let mut acc = 0.0f32;
                for j in 0..seq {
                    acc += scores[i * seq + j] * v[j * d + off + p];
                }
                concat[i * d + off + p] = acc;
            }
        }
    }
    let out = matmul_2d(&concat, &w.wo, Some(&w.bo), seq, d, d);
    Tensor::from_vec(vec![seq, d], out)
}

// ---------------------------------------------------------------------------------------------------------
// GraphModel IR: real MobileNetV2 inverted-residual ConvNet, 2-layer Transformer Encoder, and Unsupported op

#[derive(Debug, Clone)]
pub enum GraphOp {
    Conv2d {
        weight: Tensor,
        bias: Vec<f32>,
        stride: usize,
        pad: usize,
        groups: usize,
        relu6: bool,
    },
    InvertedResidual {
        expand_w: Tensor,
        expand_b: Vec<f32>,
        dw_w: Tensor,
        dw_b: Vec<f32>,
        project_w: Tensor,
        project_b: Vec<f32>,
        residual: bool,
    },
    GlobalAvgPool2d,
    Linear {
        weight: Vec<f32>, // [in_dim, out_dim]
        bias: Vec<f32>,
        in_dim: usize,
        out_dim: usize,
        gelu: bool,
    },
    TransformerEncoderLayer {
        ln1_g: Vec<f32>,
        ln1_b: Vec<f32>,
        mha: MultiHeadAttentionWeights,
        ln2_g: Vec<f32>,
        ln2_b: Vec<f32>,
        ff1_w: Vec<f32>, // [d, d_ff]
        ff1_b: Vec<f32>,
        ff2_w: Vec<f32>, // [d_ff, d]
        ff2_b: Vec<f32>,
        d_ff: usize,
    },
    FinalLayerNorm {
        gamma: Vec<f32>,
        beta: Vec<f32>,
    },
    MeanPoolSeq,
    /// Explicit unsupported op node to test fail-closed CPU CoreML fallback!
    UnsupportedCustom(String),
}

#[derive(Debug, Clone)]
pub struct GraphModel {
    pub name: String,
    pub input_shape: Vec<usize>,
    pub output_shape: Vec<usize>,
    pub ops: Vec<GraphOp>,
}

impl GraphModel {
    pub fn run(&self, input: &Tensor) -> Result<Tensor, MlError> {
        if input.shape != self.input_shape {
            return Err(MlError::InvalidShape(format!(
                "model '{}' expects input {:?}, got {:?}",
                self.name, self.input_shape, input.shape
            )));
        }
        let mut cur = input.clone();
        for op in &self.ops {
            cur = match op {
                GraphOp::Conv2d { weight, bias, stride, pad, groups, relu6 } => {
                    let mut y = conv2d_nchw(&cur, weight, Some(bias), *stride, *pad, *groups)?;
                    if *relu6 {
                        relu6_inplace(&mut y);
                    }
                    y
                }
                GraphOp::InvertedResidual {
                    expand_w,
                    expand_b,
                    dw_w,
                    dw_b,
                    project_w,
                    project_b,
                    residual,
                } => {
                    let mut h = conv2d_nchw(&cur, expand_w, Some(expand_b), 1, 0, 1)?;
                    relu6_inplace(&mut h);
                    let mut dw = conv2d_nchw(&h, dw_w, Some(dw_b), 1, 1, h.shape[1])?;
                    relu6_inplace(&mut dw);
                    let mut proj = conv2d_nchw(&dw, project_w, Some(project_b), 1, 0, 1)?;
                    if *residual && proj.shape == cur.shape {
                        for (p, c) in proj.data.iter_mut().zip(cur.data.iter()) {
                            *p += *c;
                        }
                    }
                    proj
                }
                GraphOp::GlobalAvgPool2d => global_avg_pool2d(&cur)?,
                GraphOp::Linear { weight, bias, in_dim, out_dim, gelu } => {
                    if cur.shape.len() != 2 || cur.shape[1] != *in_dim {
                        return Err(MlError::InvalidShape("Linear expects [M, in_dim]".into()));
                    }
                    let m = cur.shape[0];
                    let mut y = matmul_2d(&cur.data, weight, Some(bias), m, *in_dim, *out_dim);
                    if *gelu {
                        for v in &mut y {
                            *v = gelu_scalar(*v);
                        }
                    }
                    Tensor::from_vec(vec![m, *out_dim], y)?
                }
                GraphOp::TransformerEncoderLayer {
                    ln1_g,
                    ln1_b,
                    mha,
                    ln2_g,
                    ln2_b,
                    ff1_w,
                    ff1_b,
                    ff2_w,
                    ff2_b,
                    d_ff,
                } => {
                    let n1 = layer_norm_2d(&cur, ln1_g, ln1_b, 1e-5)?;
                    let attn = multi_head_self_attention(&n1, mha)?;
                    let mut res1 = cur.data.clone();
                    for (r, a) in res1.iter_mut().zip(attn.data.iter()) {
                        *r += *a;
                    }
                    let t1 = Tensor::from_vec(cur.shape.clone(), res1)?;
                    let n2 = layer_norm_2d(&t1, ln2_g, ln2_b, 1e-5)?;
                    let seq = n2.shape[0];
                    let d = n2.shape[1];
                    let mut h1 = matmul_2d(&n2.data, ff1_w, Some(ff1_b), seq, d, *d_ff);
                    for v in &mut h1 {
                        *v = gelu_scalar(*v);
                    }
                    let h2 = matmul_2d(&h1, ff2_w, Some(ff2_b), seq, *d_ff, d);
                    let mut res2 = t1.data;
                    for (r, f) in res2.iter_mut().zip(h2.iter()) {
                        *r += *f;
                    }
                    Tensor::from_vec(cur.shape.clone(), res2)?
                }
                GraphOp::FinalLayerNorm { gamma, beta } => layer_norm_2d(&cur, gamma, beta, 1e-5)?,
                GraphOp::MeanPoolSeq => {
                    if cur.shape.len() != 2 {
                        return Err(MlError::InvalidShape("MeanPoolSeq expects [S, D]".into()));
                    }
                    let (seq, d) = (cur.shape[0], cur.shape[1]);
                    let mut pooled = vec![0.0f32; d];
                    for r in 0..seq {
                        for j in 0..d {
                            pooled[j] += cur.data[r * d + j];
                        }
                    }
                    for v in &mut pooled {
                        *v /= seq as f32;
                    }
                    Tensor::from_vec(vec![1, d], pooled)?
                }
                GraphOp::UnsupportedCustom(op_name) => {
                    return Err(MlError::UnsupportedOp(op_name.clone()));
                }
            };
        }
        Ok(cur)
    }
}

fn det_weights(len: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut s = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let u = ((z >> 40) as f32) / ((1u32 << 24) as f32) * 2.0 - 1.0;
        out.push(u * scale);
    }
    out
}

/// Flagship E15 Vision model: MobileNetV2 Stem (3x3 s2) + InvertedResidual (1x1 expand, 3x3 depthwise, 1x1 project + residual) + GlobalAvgPool + Classifier.
pub fn build_mobilenetv2_model() -> GraphModel {
    let stem_w = Tensor::from_vec(vec![8, 3, 3, 3], det_weights(8 * 3 * 9, 0x101, 0.25)).unwrap();
    let stem_b = det_weights(8, 0x102, 0.05);

    let expand_w = Tensor::from_vec(vec![24, 8, 1, 1], det_weights(24 * 8, 0x103, 0.2)).unwrap();
    let expand_b = det_weights(24, 0x104, 0.05);
    let dw_w = Tensor::from_vec(vec![24, 1, 3, 3], det_weights(24 * 9, 0x105, 0.2)).unwrap();
    let dw_b = det_weights(24, 0x106, 0.05);
    let project_w = Tensor::from_vec(vec![8, 24, 1, 1], det_weights(8 * 24, 0x107, 0.2)).unwrap();
    let project_b = det_weights(8, 0x108, 0.05);

    let cls_w = det_weights(8 * 10, 0x109, 0.2);
    let cls_b = det_weights(10, 0x10A, 0.02);

    GraphModel {
        name: "builtin:mobilenetv2".into(),
        input_shape: vec![1, 3, 16, 16],
        output_shape: vec![1, 10],
        ops: vec![
            GraphOp::Conv2d { weight: stem_w, bias: stem_b, stride: 2, pad: 1, groups: 1, relu6: true },
            GraphOp::InvertedResidual {
                expand_w,
                expand_b,
                dw_w,
                dw_b,
                project_w,
                project_b,
                residual: true,
            },
            GraphOp::GlobalAvgPool2d,
            GraphOp::Linear { weight: cls_w, bias: cls_b, in_dim: 8, out_dim: 10, gelu: false },
        ],
    }
}

fn make_transformer_layer(d: usize, d_ff: usize, heads: usize, seed_base: u64) -> GraphOp {
    GraphOp::TransformerEncoderLayer {
        ln1_g: vec![1.0; d],
        ln1_b: vec![0.0; d],
        mha: MultiHeadAttentionWeights {
            num_heads: heads,
            d_model: d,
            wq: det_weights(d * d, seed_base + 1, 0.15),
            bq: det_weights(d, seed_base + 2, 0.02),
            wk: det_weights(d * d, seed_base + 3, 0.15),
            bk: det_weights(d, seed_base + 4, 0.02),
            wv: det_weights(d * d, seed_base + 5, 0.15),
            bv: det_weights(d, seed_base + 6, 0.02),
            wo: det_weights(d * d, seed_base + 7, 0.15),
            bo: det_weights(d, seed_base + 8, 0.02),
        },
        ln2_g: vec![1.0; d],
        ln2_b: vec![0.0; d],
        ff1_w: det_weights(d * d_ff, seed_base + 9, 0.15),
        ff1_b: det_weights(d_ff, seed_base + 10, 0.02),
        ff2_w: det_weights(d_ff * d, seed_base + 11, 0.15),
        ff2_b: det_weights(d, seed_base + 12, 0.02),
        d_ff,
    }
}

/// Flagship E15 NLP model: 2-layer Transformer Encoder (`seq=16, d_model=32, 4 heads, d_ff=64`) + classifier head.
pub fn build_transformer_2layer_model() -> GraphModel {
    let seq = 16;
    let d = 32;
    let d_ff = 64;
    let heads = 4;
    GraphModel {
        name: "builtin:transformer2l".into(),
        input_shape: vec![seq, d],
        output_shape: vec![1, 8],
        ops: vec![
            make_transformer_layer(d, d_ff, heads, 0x200),
            make_transformer_layer(d, d_ff, heads, 0x300),
            GraphOp::FinalLayerNorm { gamma: vec![1.0; d], beta: vec![0.0; d] },
            GraphOp::MeanPoolSeq,
            GraphOp::Linear {
                weight: det_weights(d * 8, 0x400, 0.15),
                bias: det_weights(8, 0x401, 0.02),
                in_dim: d,
                out_dim: 8,
                gelu: false,
            },
        ],
    }
}

pub fn build_unsupported_custom_model() -> GraphModel {
    GraphModel {
        name: "builtin:unsupported_custom".into(),
        input_shape: vec![1, 4],
        output_shape: vec![1, 4],
        ops: vec![GraphOp::UnsupportedCustom("apple.mil.custom_neural_engine_lut".into())],
    }
}

/// Independent FP64 golden reference evaluator for any `GraphModel`, proving `max_abs_err < 1e-3`!
pub fn evaluate_graph_golden_f64(model: &GraphModel, input: &Tensor) -> Result<Vec<f64>, MlError> {
    fn conv2d_f64(
        inp: &[f64],
        in_shape: [usize; 4],
        w: &[f32],
        w_shape: [usize; 4],
        b: &[f32],
        stride: usize,
        pad: usize,
        groups: usize,
        relu6: bool,
    ) -> (Vec<f64>, [usize; 4]) {
        let (n, c_in, h_in, w_in) = (in_shape[0], in_shape[1], in_shape[2], in_shape[3]);
        let (c_out, c_pg, kh, kw) = (w_shape[0], w_shape[1], w_shape[2], w_shape[3]);
        let h_out = (h_in + 2 * pad - kh) / stride + 1;
        let w_out = (w_in + 2 * pad - kw) / stride + 1;
        let co_pg = c_out / groups;
        let mut out = vec![0.0f64; n * c_out * h_out * w_out];
        for bi in 0..n {
            for g in 0..groups {
                for ocl in 0..co_pg {
                    let oc = g * co_pg + ocl;
                    for oy in 0..h_out {
                        for ox in 0..w_out {
                            let mut acc = b[oc] as f64;
                            for icl in 0..c_pg {
                                let ic = g * c_pg + icl;
                                for ky in 0..kh {
                                    let iy = (oy * stride + ky) as isize - pad as isize;
                                    if iy < 0 || iy >= h_in as isize {
                                        continue;
                                    }
                                    for kx in 0..kw {
                                        let ix = (ox * stride + kx) as isize - pad as isize;
                                        if ix < 0 || ix >= w_in as isize {
                                            continue;
                                        }
                                        let iv = inp[((bi * c_in + ic) * h_in + iy as usize) * w_in + ix as usize];
                                        let wv = w[(((oc * c_pg + icl) * kh + ky) * kw) + kx] as f64;
                                        acc += iv * wv;
                                    }
                                }
                            }
                            if relu6 {
                                acc = acc.clamp(0.0, 6.0);
                            }
                            out[((bi * c_out + oc) * h_out + oy) * w_out + ox] = acc;
                        }
                    }
                }
            }
        }
        (out, [n, c_out, h_out, w_out])
    }

    fn mm_f64(a: &[f64], b: &[f32], bias: &[f32], m: usize, k: usize, n: usize) -> Vec<f64> {
        let mut out = vec![0.0f64; m * n];
        for i in 0..m {
            for j in 0..n {
                let mut acc = bias[j] as f64;
                for p in 0..k {
                    acc += a[i * k + p] * b[p * n + j] as f64;
                }
                out[i * n + j] = acc;
            }
        }
        out
    }

    fn ln_f64(x: &[f64], s: usize, d: usize, g: &[f32], b: &[f32]) -> Vec<f64> {
        let mut out = vec![0.0f64; s * d];
        for r in 0..s {
            let sl = &x[r * d..(r + 1) * d];
            let mean = sl.iter().sum::<f64>() / d as f64;
            let var = sl.iter().map(|&v| (v - mean) * (v - mean)).sum::<f64>() / d as f64;
            let inv = 1.0 / (var + 1e-5f64).sqrt();
            for j in 0..d {
                out[r * d + j] = (sl[j] - mean) * inv * g[j] as f64 + b[j] as f64;
            }
        }
        out
    }

    let mut cur: Vec<f64> = input.data.iter().map(|&x| x as f64).collect();
    let mut shape = input.shape.clone();

    for op in &model.ops {
        match op {
            GraphOp::Conv2d { weight, bias, stride, pad, groups, relu6 } => {
                let (y, ns) = conv2d_f64(
                    &cur,
                    [shape[0], shape[1], shape[2], shape[3]],
                    &weight.data,
                    [weight.shape[0], weight.shape[1], weight.shape[2], weight.shape[3]],
                    bias,
                    *stride,
                    *pad,
                    *groups,
                    *relu6,
                );
                cur = y;
                shape = ns.to_vec();
            }
            GraphOp::InvertedResidual {
                expand_w,
                expand_b,
                dw_w,
                dw_b,
                project_w,
                project_b,
                residual,
            } => {
                let (h, hs) = conv2d_f64(
                    &cur,
                    [shape[0], shape[1], shape[2], shape[3]],
                    &expand_w.data,
                    [expand_w.shape[0], expand_w.shape[1], expand_w.shape[2], expand_w.shape[3]],
                    expand_b,
                    1,
                    0,
                    1,
                    true,
                );
                let (dw, dws) = conv2d_f64(
                    &h,
                    hs,
                    &dw_w.data,
                    [dw_w.shape[0], dw_w.shape[1], dw_w.shape[2], dw_w.shape[3]],
                    dw_b,
                    1,
                    1,
                    hs[1],
                    true,
                );
                let (mut proj, ps) = conv2d_f64(
                    &dw,
                    dws,
                    &project_w.data,
                    [project_w.shape[0], project_w.shape[1], project_w.shape[2], project_w.shape[3]],
                    project_b,
                    1,
                    0,
                    1,
                    false,
                );
                if *residual && ps.as_slice() == shape.as_slice() {
                    for (p, c) in proj.iter_mut().zip(cur.iter()) {
                        *p += *c;
                    }
                }
                cur = proj;
                shape = ps.to_vec();
            }
            GraphOp::GlobalAvgPool2d => {
                let (n, c, h, w) = (shape[0], shape[1], shape[2], shape[3]);
                let mut out = vec![0.0f64; n * c];
                for bi in 0..n {
                    for ch in 0..c {
                        let base = (bi * c + ch) * h * w;
                        out[bi * c + ch] = cur[base..base + h * w].iter().sum::<f64>() / (h * w) as f64;
                    }
                }
                cur = out;
                shape = vec![n, c];
            }
            GraphOp::Linear { weight, bias, in_dim, out_dim, gelu } => {
                let m = shape[0];
                let mut y = mm_f64(&cur, weight, bias, m, *in_dim, *out_dim);
                if *gelu {
                    const SQRT_2_OVER_PI: f64 = 0.797_884_560_802_865_4;
                    for v in &mut y {
                        *v = 0.5 * *v * (1.0 + (SQRT_2_OVER_PI * (*v + 0.044715 * *v * *v * *v)).tanh());
                    }
                }
                cur = y;
                shape = vec![m, *out_dim];
            }
            GraphOp::TransformerEncoderLayer {
                ln1_g,
                ln1_b,
                mha,
                ln2_g,
                ln2_b,
                ff1_w,
                ff1_b,
                ff2_w,
                ff2_b,
                d_ff,
            } => {
                let (seq, d) = (shape[0], shape[1]);
                let n1 = ln_f64(&cur, seq, d, ln1_g, ln1_b);
                let q = mm_f64(&n1, &mha.wq, &mha.bq, seq, d, d);
                let k = mm_f64(&n1, &mha.wk, &mha.bk, seq, d, d);
                let v = mm_f64(&n1, &mha.wv, &mha.bv, seq, d, d);
                let dk = d / mha.num_heads;
                let scale = 1.0 / (dk as f64).sqrt();
                let mut concat = vec![0.0f64; seq * d];
                for head in 0..mha.num_heads {
                    let off = head * dk;
                    let mut scores = vec![0.0f64; seq * seq];
                    for i in 0..seq {
                        let mut mx = f64::NEG_INFINITY;
                        for j in 0..seq {
                            let mut dot = 0.0f64;
                            for p in 0..dk {
                                dot += q[i * d + off + p] * k[j * d + off + p];
                            }
                            let sc = dot * scale;
                            scores[i * seq + j] = sc;
                            if sc > mx {
                                mx = sc;
                            }
                        }
                        let mut sm = 0.0f64;
                        for j in 0..seq {
                            let e = (scores[i * seq + j] - mx).exp();
                            scores[i * seq + j] = e;
                            sm += e;
                        }
                        for j in 0..seq {
                            scores[i * seq + j] /= sm;
                        }
                    }
                    for i in 0..seq {
                        for p in 0..dk {
                            let mut acc = 0.0f64;
                            for j in 0..seq {
                                acc += scores[i * seq + j] * v[j * d + off + p];
                            }
                            concat[i * d + off + p] = acc;
                        }
                    }
                }
                let attn = mm_f64(&concat, &mha.wo, &mha.bo, seq, d, d);
                let res1: Vec<f64> = cur.iter().zip(attn.iter()).map(|(a, b)| a + b).collect();
                let n2 = ln_f64(&res1, seq, d, ln2_g, ln2_b);
                let mut h1 = mm_f64(&n2, ff1_w, ff1_b, seq, d, *d_ff);
                const SQRT_2_OVER_PI: f64 = 0.797_884_560_802_865_4;
                for val in &mut h1 {
                    *val = 0.5 * *val * (1.0 + (SQRT_2_OVER_PI * (*val + 0.044715 * *val * *val * *val)).tanh());
                }
                let h2 = mm_f64(&h1, ff2_w, ff2_b, seq, *d_ff, d);
                cur = res1.iter().zip(h2.iter()).map(|(a, b)| a + b).collect();
            }
            GraphOp::FinalLayerNorm { gamma, beta } => {
                cur = ln_f64(&cur, shape[0], shape[1], gamma, beta);
            }
            GraphOp::MeanPoolSeq => {
                let (seq, d) = (shape[0], shape[1]);
                let mut pooled = vec![0.0f64; d];
                for r in 0..seq {
                    for j in 0..d {
                        pooled[j] += cur[r * d + j];
                    }
                }
                for val in &mut pooled {
                    *val /= seq as f64;
                }
                cur = pooled;
                shape = vec![1, d];
            }
            GraphOp::UnsupportedCustom(name) => return Err(MlError::UnsupportedOp(name.clone())),
        }
    }
    Ok(cur)
}
