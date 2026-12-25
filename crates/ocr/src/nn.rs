//! Pure-Rust safe neural inference runtime and CTC sequence decoding for OCR models.
//!
//! Provides memory-bounded `f32` tensor operations required by modern `DBNet`, `CRNN`, `SVTR`,
//! and `ViT-CTC` models (`Conv2d`, `BatchNorm2d`, `LayerNorm`, activations, pooling, bilinear
//! resize, `Linear`, `BiLSTM`, `MultiHeadAttention`, `Softmax`), plus greedy and prefix beam
//! search `CTC` decoders with exact horizontal bounding box projection.

use std::collections::BTreeMap;

use rupdf_core::{CancelToken, Limits, Rect};

use crate::OcrError;
use crate::model::{ActivationKind, LayerSpec, ModelPartManifest, SafetensorsFile};

/// Default maximum `f32` elements allowed in a single intermediate tensor (derived from `Limits`).
fn max_tensor_elements(limits: &Limits) -> usize {
    (limits.max_bitmap / size_of::<f32>()).max(1024 * 1024)
}

/// Contiguous row-major `f32` tensor with validated dimensions.
#[derive(Debug, Clone, PartialEq)]
pub struct Tensor {
    shape: Vec<usize>,
    data: Vec<f32>,
}

impl Tensor {
    /// Creates a tensor from `shape` and flat row-major `data`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::TensorShape`] if the product of `shape` overflows or differs from
    /// `data.len()`.
    pub fn from_vec(shape: Vec<usize>, data: Vec<f32>) -> Result<Self, OcrError> {
        let expected = checked_product(&shape)?;
        if expected != data.len() {
            return Err(OcrError::TensorShape(format!(
                "shape {shape:?} expects {expected} elements, got {}",
                data.len()
            )));
        }
        Ok(Self { shape, data })
    }

    /// Allocates a zero-filled tensor bounded by `max_elements`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::LimitExceeded`] if the element count exceeds `max_elements`.
    pub fn zeros(shape: Vec<usize>, max_elements: usize) -> Result<Self, OcrError> {
        let count = checked_product(&shape)?;
        if count > max_elements {
            return Err(OcrError::LimitExceeded("neural tensor allocation"));
        }
        Ok(Self {
            shape,
            data: vec![0.0; count],
        })
    }

    /// Returns the dimension sizes.
    #[must_use]
    pub fn shape(&self) -> &[usize] {
        &self.shape
    }

    /// Returns the number of axes.
    #[must_use]
    pub fn ndim(&self) -> usize {
        self.shape.len()
    }

    /// Returns the total number of elements.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Returns `true` when the tensor contains zero elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Returns the flat row-major slice.
    #[must_use]
    pub fn as_slice(&self) -> &[f32] {
        &self.data
    }

    /// Returns the mutable flat row-major slice.
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [f32] {
        &mut self.data
    }

    /// Consumes the tensor and returns its backing buffer.
    #[must_use]
    pub fn into_vec(self) -> Vec<f32> {
        self.data
    }

    /// Returns a tensor with the same data viewed under `new_shape`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::TensorShape`] if `new_shape` has a different element count.
    pub fn reshape(self, new_shape: Vec<usize>) -> Result<Self, OcrError> {
        Self::from_vec(new_shape, self.data)
    }

    /// Elementwise addition of two identically shaped tensors (used by residual skip connections).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::TensorShape`] if shapes differ.
    pub fn add(&self, other: &Self) -> Result<Self, OcrError> {
        if self.shape != other.shape {
            return Err(OcrError::TensorShape(format!(
                "cannot add tensors of shapes {:?} and {:?}",
                self.shape, other.shape
            )));
        }
        let data = self
            .data
            .iter()
            .zip(&other.data)
            .map(|(&a, &b)| a + b)
            .collect();
        Ok(Self {
            shape: self.shape.clone(),
            data,
        })
    }
}

fn checked_product(shape: &[usize]) -> Result<usize, OcrError> {
    shape
        .iter()
        .try_fold(1_usize, |acc, &d| acc.checked_mul(d))
        .ok_or_else(|| OcrError::TensorShape(format!("tensor shape {shape:?} overflows usize")))
}

/// Parameters for [`conv2d`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conv2dParams {
    /// Vertical and horizontal stride `(sh, sw)`.
    pub stride: (usize, usize),
    /// Vertical and horizontal zero padding `(ph, pw)`.
    pub padding: (usize, usize),
    /// Vertical and horizontal kernel dilation `(dh, dw)`.
    pub dilation: (usize, usize),
    /// Number of channel groups (`1` for standard, `C_in` for depthwise).
    pub groups: usize,
}

impl Default for Conv2dParams {
    fn default() -> Self {
        Self {
            stride: (1, 1),
            padding: (0, 0),
            dilation: (1, 1),
            groups: 1,
        }
    }
}

/// Performs 2D convolution on `[N, C_in, H, W]` input with `[C_out, C_in / groups, kH, kW]` weights.
///
/// Supports arbitrary stride, padding, dilation, grouped convolution, and depthwise convolution.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] on invalid shapes or [`OcrError::LimitExceeded`] if the
/// output tensor exceeds `max_elements`.
pub fn conv2d(
    input: &Tensor,
    weight: &Tensor,
    bias: Option<&[f32]>,
    params: Conv2dParams,
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    let [n, c_in, h_in, w_in] = match *input.shape() {
        [n, c, h, w] => [n, c, h, w],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "conv2d input must be 4D [N,C,H,W], got {:?}",
                input.shape()
            )));
        }
    };
    let [c_out, c_per_group, kh, kw] = match *weight.shape() {
        [co, cg, kh, kw] => [co, cg, kh, kw],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "conv2d weight must be 4D [C_out,C_in/g,kH,kW], got {:?}",
                weight.shape()
            )));
        }
    };
    let (sh, sw) = params.stride;
    let (ph, pw) = params.padding;
    let (dh, dw) = params.dilation;
    let groups = params.groups;
    if sh == 0 || sw == 0 || dh == 0 || dw == 0 || kh == 0 || kw == 0 || groups == 0 {
        return Err(OcrError::TensorShape(
            "conv2d kernel, stride, dilation, and groups must be positive".into(),
        ));
    }
    if c_in % groups != 0 || c_out % groups != 0 || c_in / groups != c_per_group {
        return Err(OcrError::TensorShape(format!(
            "conv2d channel mismatch: c_in={c_in}, c_out={c_out}, groups={groups}, weight_c={c_per_group}"
        )));
    }
    if let Some(b) = bias
        && b.len() != c_out
    {
        return Err(OcrError::TensorShape(format!(
            "conv2d bias len {} != c_out {c_out}",
            b.len()
        )));
    }

    let eff_kh = (kh - 1) * dh + 1;
    let eff_kw = (kw - 1) * dw + 1;
    let padded_h = h_in + 2 * ph;
    let padded_w = w_in + 2 * pw;
    if padded_h < eff_kh || padded_w < eff_kw {
        return Err(OcrError::TensorShape(format!(
            "conv2d kernel {eff_kh}x{eff_kw} larger than padded input {padded_h}x{padded_w}"
        )));
    }
    let h_out = (padded_h - eff_kh) / sh + 1;
    let w_out = (padded_w - eff_kw) / sw + 1;
    let mut output = Tensor::zeros(vec![n, c_out, h_out, w_out], max_elements)?;

    let c_out_per_group = c_out / groups;
    let in_s = input.as_slice();
    let w_s = weight.as_slice();
    let out_s = output.as_mut_slice();

    for batch in 0..n {
        for oc in 0..c_out {
            let group = oc / c_out_per_group;
            let ic_start = group * c_per_group;
            let b_val = bias.map_or(0.0, |b| b[oc]);
            let out_base = (batch * c_out + oc) * h_out * w_out;

            for oy in 0..h_out {
                let in_y0 = (oy * sh) as isize - ph as isize;
                let out_row = out_base + oy * w_out;
                for ox in 0..w_out {
                    let in_x0 = (ox * sw) as isize - pw as isize;
                    let mut sum = b_val;
                    for ic_rel in 0..c_per_group {
                        let ic = ic_start + ic_rel;
                        let in_ch_base = (batch * c_in + ic) * h_in * w_in;
                        let w_ch_base = (oc * c_per_group + ic_rel) * kh * kw;
                        for ky in 0..kh {
                            let iy = in_y0 + (ky * dh) as isize;
                            if iy < 0 || iy >= h_in as isize {
                                continue;
                            }
                            let in_row = in_ch_base + (iy as usize) * w_in;
                            let w_row = w_ch_base + ky * kw;
                            for kx in 0..kw {
                                let ix = in_x0 + (kx * dw) as isize;
                                if ix >= 0 && ix < w_in as isize {
                                    sum += in_s[in_row + ix as usize] * w_s[w_row + kx];
                                }
                            }
                        }
                    }
                    out_s[out_row + ox] = sum;
                }
            }
        }
    }
    Ok(output)
}

/// Applies 2D inference batch normalization over `[N, C, H, W]`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] if `input` is not 4D or parameter lengths do not equal `C`.
pub fn batch_norm_2d(
    input: &Tensor,
    gamma: &[f32],
    beta: &[f32],
    running_mean: &[f32],
    running_var: &[f32],
    eps: f32,
) -> Result<Tensor, OcrError> {
    let [n, c, h, w] = match *input.shape() {
        [n, c, h, w] => [n, c, h, w],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "batch_norm_2d expects 4D input, got {:?}",
                input.shape()
            )));
        }
    };
    if gamma.len() != c || beta.len() != c || running_mean.len() != c || running_var.len() != c {
        return Err(OcrError::TensorShape(format!(
            "batch_norm_2d parameter lengths must equal channels {c}"
        )));
    }
    let mut out = input.clone();
    let hw = h * w;
    let out_s = out.as_mut_slice();
    for ch in 0..c {
        let inv_std = (running_var[ch].max(0.0) + eps.max(1e-12)).sqrt().recip();
        let scale = gamma[ch] * inv_std;
        let shift = beta[ch] - running_mean[ch] * scale;
        for batch in 0..n {
            let start = (batch * c + ch) * hw;
            for v in &mut out_s[start..start + hw] {
                *v = *v * scale + shift;
            }
        }
    }
    Ok(out)
}

/// Applies layer normalization over the last dimension of `input`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] if `input` is empty or `gamma`/`beta` do not match the last
/// dimension.
pub fn layer_norm(
    input: &Tensor,
    gamma: &[f32],
    beta: &[f32],
    eps: f32,
) -> Result<Tensor, OcrError> {
    let Some(&dim) = input.shape().last() else {
        return Err(OcrError::TensorShape(
            "layer_norm requires at least 1D tensor".into(),
        ));
    };
    if dim == 0 || gamma.len() != dim || beta.len() != dim {
        return Err(OcrError::TensorShape(format!(
            "layer_norm last dim {dim} mismatches gamma/beta lengths"
        )));
    }
    let mut out = input.clone();
    let inv_n = (dim as f32).recip();
    for row in out.as_mut_slice().chunks_exact_mut(dim) {
        let mean: f32 = row.iter().copied().sum::<f32>() * inv_n;
        let var: f32 = row
            .iter()
            .map(|&x| {
                let d = x - mean;
                d * d
            })
            .sum::<f32>()
            * inv_n;
        let inv_std = (var + eps.max(1e-12)).sqrt().recip();
        for ((v, &g), &b) in row.iter_mut().zip(gamma).zip(beta) {
            *v = (*v - mean) * inv_std * g + b;
        }
    }
    Ok(out)
}

/// Applies an elementwise [`ActivationKind`] in place.
pub fn apply_activation_in_place(tensor: &mut Tensor, kind: ActivationKind) {
    for x in tensor.as_mut_slice() {
        *x = match kind {
            ActivationKind::Relu => x.max(0.0),
            ActivationKind::Silu => *x * sigmoid_scalar(*x),
            ActivationKind::HardSwish => *x * ((*x + 3.0).clamp(0.0, 6.0) / 6.0),
            ActivationKind::Gelu => gelu_scalar(*x),
            ActivationKind::Sigmoid => sigmoid_scalar(*x),
            ActivationKind::Tanh => x.tanh(),
        };
    }
}

#[inline]
fn sigmoid_scalar(x: f32) -> f32 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

#[inline]
fn gelu_scalar(x: f32) -> f32 {
    // Hendrycks & Gimpel tanh approximation (matches PyTorch `gelu(approximate='tanh')`).
    const SQRT_2_OVER_PI: f32 = 0.797_884_6;
    let inner = SQRT_2_OVER_PI * (x + 0.044_715 * x * x * x);
    0.5 * x * (1.0 + inner.tanh())
}

/// Performs 2D max pooling on `[N, C, H, W]`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] or [`OcrError::LimitExceeded`] on invalid shapes/sizes.
pub fn max_pool_2d(
    input: &Tensor,
    kernel: (usize, usize),
    stride: (usize, usize),
    padding: (usize, usize),
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    pool_2d(input, kernel, stride, padding, PoolOp::Max, max_elements)
}

/// Performs 2D average pooling on `[N, C, H, W]`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] or [`OcrError::LimitExceeded`] on invalid shapes/sizes.
pub fn avg_pool_2d(
    input: &Tensor,
    kernel: (usize, usize),
    stride: (usize, usize),
    padding: (usize, usize),
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    pool_2d(input, kernel, stride, padding, PoolOp::Avg, max_elements)
}

#[derive(Clone, Copy)]
enum PoolOp {
    Max,
    Avg,
}

fn pool_2d(
    input: &Tensor,
    kernel: (usize, usize),
    stride: (usize, usize),
    padding: (usize, usize),
    op: PoolOp,
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    let [n, c, h_in, w_in] = match *input.shape() {
        [n, c, h, w] => [n, c, h, w],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "pool2d expects 4D input, got {:?}",
                input.shape()
            )));
        }
    };
    let (kh, kw) = kernel;
    let (sh, sw) = stride;
    let (ph, pw) = padding;
    if kh == 0 || kw == 0 || sh == 0 || sw == 0 {
        return Err(OcrError::TensorShape(
            "pool2d kernel and stride must be positive".into(),
        ));
    }
    let padded_h = h_in + 2 * ph;
    let padded_w = w_in + 2 * pw;
    if padded_h < kh || padded_w < kw {
        return Err(OcrError::TensorShape(
            "pool2d kernel larger than padded input".into(),
        ));
    }
    let h_out = (padded_h - kh) / sh + 1;
    let w_out = (padded_w - kw) / sw + 1;
    let mut output = Tensor::zeros(vec![n, c, h_out, w_out], max_elements)?;
    let in_s = input.as_slice();
    let out_s = output.as_mut_slice();

    for batch in 0..n {
        for ch in 0..c {
            let in_base = (batch * c + ch) * h_in * w_in;
            let out_base = (batch * c + ch) * h_out * w_out;
            for oy in 0..h_out {
                let y0 = (oy * sh) as isize - ph as isize;
                for ox in 0..w_out {
                    let x0 = (ox * sw) as isize - pw as isize;
                    match op {
                        PoolOp::Max => {
                            let mut best = f32::NEG_INFINITY;
                            for ky in 0..kh {
                                let iy = y0 + ky as isize;
                                if iy < 0 || iy >= h_in as isize {
                                    continue;
                                }
                                let row = in_base + (iy as usize) * w_in;
                                for kx in 0..kw {
                                    let ix = x0 + kx as isize;
                                    if ix >= 0 && ix < w_in as isize {
                                        best = best.max(in_s[row + ix as usize]);
                                    }
                                }
                            }
                            out_s[out_base + oy * w_out + ox] =
                                if best.is_finite() { best } else { 0.0 };
                        }
                        PoolOp::Avg => {
                            let mut sum = 0.0_f32;
                            let mut count = 0_usize;
                            for ky in 0..kh {
                                let iy = y0 + ky as isize;
                                if iy < 0 || iy >= h_in as isize {
                                    continue;
                                }
                                let row = in_base + (iy as usize) * w_in;
                                for kx in 0..kw {
                                    let ix = x0 + kx as isize;
                                    if ix >= 0 && ix < w_in as isize {
                                        sum += in_s[row + ix as usize];
                                        count += 1;
                                    }
                                }
                            }
                            out_s[out_base + oy * w_out + ox] =
                                if count > 0 { sum / count as f32 } else { 0.0 };
                        }
                    }
                }
            }
        }
    }
    Ok(output)
}

/// Performs adaptive 2D average pooling on `[N, C, H, W]` to `(out_h, out_w)`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] or [`OcrError::LimitExceeded`] on invalid dimensions.
pub fn adaptive_avg_pool_2d(
    input: &Tensor,
    output_size: (usize, usize),
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    let [n, c, h_in, w_in] = match *input.shape() {
        [n, c, h, w] => [n, c, h, w],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "adaptive_avg_pool_2d expects 4D input, got {:?}",
                input.shape()
            )));
        }
    };
    let (out_h, out_w) = output_size;
    if out_h == 0 || out_w == 0 || h_in == 0 || w_in == 0 {
        return Err(OcrError::TensorShape(
            "adaptive_avg_pool_2d requires non-zero spatial dims".into(),
        ));
    }
    let mut output = Tensor::zeros(vec![n, c, out_h, out_w], max_elements)?;
    let in_s = input.as_slice();
    let out_s = output.as_mut_slice();

    for batch in 0..n {
        for ch in 0..c {
            let in_base = (batch * c + ch) * h_in * w_in;
            let out_base = (batch * c + ch) * out_h * out_w;
            for oy in 0..out_h {
                let iy0 = (oy * h_in) / out_h;
                let iy1 = ((oy + 1) * h_in).div_ceil(out_h).max(iy0 + 1).min(h_in);
                for ox in 0..out_w {
                    let ix0 = (ox * w_in) / out_w;
                    let ix1 = ((ox + 1) * w_in).div_ceil(out_w).max(ix0 + 1).min(w_in);
                    let mut sum = 0.0_f32;
                    for iy in iy0..iy1 {
                        let row = in_base + iy * w_in;
                        for ix in ix0..ix1 {
                            sum += in_s[row + ix];
                        }
                    }
                    let count = ((iy1 - iy0) * (ix1 - ix0)) as f32;
                    out_s[out_base + oy * out_w + ox] = sum / count;
                }
            }
        }
    }
    Ok(output)
}

/// Bilinearly resizes a `[N, C, H, W]` tensor to `[N, C, out_h, out_w]` using half-pixel centers.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] or [`OcrError::LimitExceeded`] on invalid dimensions.
pub fn bilinear_resize(
    input: &Tensor,
    out_h: usize,
    out_w: usize,
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    let [n, c, h_in, w_in] = match *input.shape() {
        [n, c, h, w] => [n, c, h, w],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "bilinear_resize expects 4D input, got {:?}",
                input.shape()
            )));
        }
    };
    if out_h == 0 || out_w == 0 || h_in == 0 || w_in == 0 {
        return Err(OcrError::TensorShape(
            "bilinear_resize requires positive dimensions".into(),
        ));
    }
    let mut output = Tensor::zeros(vec![n, c, out_h, out_w], max_elements)?;
    let in_s = input.as_slice();
    let out_s = output.as_mut_slice();
    let scale_y = h_in as f32 / out_h as f32;
    let scale_x = w_in as f32 / out_w as f32;

    for oy in 0..out_h {
        let src_y = ((oy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (h_in - 1) as f32);
        let y0 = src_y.floor() as usize;
        let y1 = (y0 + 1).min(h_in - 1);
        let wy = src_y - y0 as f32;
        for ox in 0..out_w {
            let src_x = ((ox as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (w_in - 1) as f32);
            let x0 = src_x.floor() as usize;
            let x1 = (x0 + 1).min(w_in - 1);
            let wx = src_x - x0 as f32;

            let w00 = (1.0 - wy) * (1.0 - wx);
            let w01 = (1.0 - wy) * wx;
            let w10 = wy * (1.0 - wx);
            let w11 = wy * wx;

            for batch in 0..n {
                for ch in 0..c {
                    let in_base = (batch * c + ch) * h_in * w_in;
                    let out_base = (batch * c + ch) * out_h * out_w;
                    let val = in_s[in_base + y0 * w_in + x0] * w00
                        + in_s[in_base + y0 * w_in + x1] * w01
                        + in_s[in_base + y1 * w_in + x0] * w10
                        + in_s[in_base + y1 * w_in + x1] * w11;
                    out_s[out_base + oy * out_w + ox] = val;
                }
            }
        }
    }
    Ok(output)
}

/// Converts a 4D feature map `[1, C, H, W]` into a sequence `[W, C * H]` for `CRNN` / `SVTR`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] if `input` does not have shape `[1, C, H, W]`.
pub fn flatten_to_sequence(input: &Tensor, max_elements: usize) -> Result<Tensor, OcrError> {
    let [1, c, h, w] = *input.shape() else {
        return Err(OcrError::TensorShape(format!(
            "flatten_to_sequence expects [1, C, H, W], got {:?}",
            input.shape()
        )));
    };
    let feat = c.checked_mul(h).ok_or_else(|| {
        OcrError::TensorShape("flatten_to_sequence feature count overflow".into())
    })?;
    let mut out = Tensor::zeros(vec![w, feat], max_elements)?;
    let in_s = input.as_slice();
    let out_s = out.as_mut_slice();
    for t in 0..w {
        let row_base = t * feat;
        for ch in 0..c {
            for y in 0..h {
                out_s[row_base + ch * h + y] = in_s[(ch * h + y) * w + t];
            }
        }
    }
    Ok(out)
}

/// Linear projection `y = x * W^T + b` applied across all leading dimensions of `input`.
///
/// `weight` must have shape `[Out, In]` and optional `bias` length `Out`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] or [`OcrError::LimitExceeded`] on mismatched dimensions.
pub fn linear(
    input: &Tensor,
    weight: &Tensor,
    bias: Option<&[f32]>,
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    let [out_dim, in_dim] = match *weight.shape() {
        [o, i] => [o, i],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "linear weight must be 2D [Out, In], got {:?}",
                weight.shape()
            )));
        }
    };
    let Some(&last) = input.shape().last() else {
        return Err(OcrError::TensorShape(
            "linear requires at least 1D input".into(),
        ));
    };
    if last != in_dim {
        return Err(OcrError::TensorShape(format!(
            "linear input last dim {last} != weight in_dim {in_dim}"
        )));
    }
    if let Some(b) = bias
        && b.len() != out_dim
    {
        return Err(OcrError::TensorShape(format!(
            "linear bias len {} != out_dim {out_dim}",
            b.len()
        )));
    }
    let mut out_shape = input.shape().to_vec();
    if let Some(slot) = out_shape.last_mut() {
        *slot = out_dim;
    }
    let rows = input.len().checked_div(in_dim).unwrap_or(0);
    let mut output = Tensor::zeros(out_shape, max_elements)?;
    let in_s = input.as_slice();
    let w_s = weight.as_slice();
    let out_s = output.as_mut_slice();

    for r in 0..rows {
        let x = &in_s[r * in_dim..(r + 1) * in_dim];
        let y = &mut out_s[r * out_dim..(r + 1) * out_dim];
        for o in 0..out_dim {
            let w_row = &w_s[o * in_dim..(o + 1) * in_dim];
            let mut acc = bias.map_or(0.0, |b| b[o]);
            for (&xv, &wv) in x.iter().zip(w_row) {
                acc += xv * wv;
            }
            y[o] = acc;
        }
    }
    Ok(output)
}

/// Weights for one direction of an LSTM layer (gate order `[i, f, g, o]`, `PyTorch` convention).
#[derive(Debug, Clone)]
pub struct LstmDirectionWeights {
    /// Input-to-hidden matrix `[4 * hidden, input_dim]`.
    pub weight_ih: Tensor,
    /// Hidden-to-hidden matrix `[4 * hidden, hidden]`.
    pub weight_hh: Tensor,
    /// Optional input bias `[4 * hidden]`.
    pub bias_ih: Option<Vec<f32>>,
    /// Optional hidden bias `[4 * hidden]`.
    pub bias_hh: Option<Vec<f32>>,
}

/// Weights for a bidirectional LSTM layer.
#[derive(Debug, Clone)]
pub struct BiLstmWeights {
    /// Forward-pass LSTM weights.
    pub forward: LstmDirectionWeights,
    /// Backward-pass LSTM weights.
    pub backward: LstmDirectionWeights,
}

/// Runs a bidirectional LSTM over sequence `[T, In]`, returning `[T, 2 * Hidden]`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] or [`OcrError::LimitExceeded`] on invalid shapes.
pub fn bi_lstm(
    input: &Tensor,
    weights: &BiLstmWeights,
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    let [steps, in_dim] = match *input.shape() {
        [t, d] => [t, d],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "bi_lstm expects 2D [T, In], got {:?}",
                input.shape()
            )));
        }
    };
    let hidden = validate_lstm_weights(&weights.forward, in_dim)?;
    let hidden_bwd = validate_lstm_weights(&weights.backward, in_dim)?;
    if hidden != hidden_bwd {
        return Err(OcrError::TensorShape(format!(
            "bi_lstm forward hidden {hidden} != backward hidden {hidden_bwd}"
        )));
    }
    let out_dim = hidden
        .checked_mul(2)
        .ok_or_else(|| OcrError::TensorShape("bi_lstm output dim overflow".into()))?;
    let mut output = Tensor::zeros(vec![steps, out_dim], max_elements)?;
    if steps == 0 {
        return Ok(output);
    }

    let fwd = run_lstm_direction(
        input.as_slice(),
        steps,
        in_dim,
        hidden,
        &weights.forward,
        false,
    );
    let bwd = run_lstm_direction(
        input.as_slice(),
        steps,
        in_dim,
        hidden,
        &weights.backward,
        true,
    );

    let out_s = output.as_mut_slice();
    for t in 0..steps {
        out_s[t * out_dim..t * out_dim + hidden]
            .copy_from_slice(&fwd[t * hidden..(t + 1) * hidden]);
        out_s[t * out_dim + hidden..(t + 1) * out_dim]
            .copy_from_slice(&bwd[t * hidden..(t + 1) * hidden]);
    }
    Ok(output)
}

fn validate_lstm_weights(w: &LstmDirectionWeights, in_dim: usize) -> Result<usize, OcrError> {
    let [ih_rows, ih_cols] = match *w.weight_ih.shape() {
        [r, c] => [r, c],
        _ => {
            return Err(OcrError::TensorShape(
                "LSTM weight_ih must be 2D [4*H, In]".into(),
            ));
        }
    };
    let [hh_rows, hh_cols] = match *w.weight_hh.shape() {
        [r, c] => [r, c],
        _ => {
            return Err(OcrError::TensorShape(
                "LSTM weight_hh must be 2D [4*H, H]".into(),
            ));
        }
    };
    if ih_cols != in_dim || ih_rows == 0 || ih_rows % 4 != 0 {
        return Err(OcrError::TensorShape(format!(
            "LSTM weight_ih shape [{ih_rows}, {ih_cols}] invalid for input dim {in_dim}"
        )));
    }
    let hidden = ih_rows / 4;
    if hh_rows != ih_rows || hh_cols != hidden {
        return Err(OcrError::TensorShape(format!(
            "LSTM weight_hh shape [{hh_rows}, {hh_cols}] invalid for hidden {hidden}"
        )));
    }
    if let Some(b) = &w.bias_ih
        && b.len() != ih_rows
    {
        return Err(OcrError::TensorShape("LSTM bias_ih length mismatch".into()));
    }
    if let Some(b) = &w.bias_hh
        && b.len() != ih_rows
    {
        return Err(OcrError::TensorShape("LSTM bias_hh length mismatch".into()));
    }
    Ok(hidden)
}

fn run_lstm_direction(
    input: &[f32],
    steps: usize,
    in_dim: usize,
    hidden: usize,
    w: &LstmDirectionWeights,
    reverse: bool,
) -> Vec<f32> {
    let gates_len = 4 * hidden;
    let w_ih = w.weight_ih.as_slice();
    let w_hh = w.weight_hh.as_slice();
    let mut h_prev = vec![0.0_f32; hidden];
    let mut c_prev = vec![0.0_f32; hidden];
    let mut gates = vec![0.0_f32; gates_len];
    let mut all_h = vec![0.0_f32; steps * hidden];

    for step_idx in 0..steps {
        let t = if reverse {
            steps - 1 - step_idx
        } else {
            step_idx
        };
        let x = &input[t * in_dim..(t + 1) * in_dim];
        for g in 0..gates_len {
            let mut acc =
                w.bias_ih.as_ref().map_or(0.0, |b| b[g]) + w.bias_hh.as_ref().map_or(0.0, |b| b[g]);
            let ih_row = &w_ih[g * in_dim..(g + 1) * in_dim];
            for (&xv, &wv) in x.iter().zip(ih_row) {
                acc += xv * wv;
            }
            let hh_row = &w_hh[g * hidden..(g + 1) * hidden];
            for (&hv, &wv) in h_prev.iter().zip(hh_row) {
                acc += hv * wv;
            }
            gates[g] = acc;
        }
        for i in 0..hidden {
            let i_gate = sigmoid_scalar(gates[i]);
            let f_gate = sigmoid_scalar(gates[hidden + i]);
            let g_gate = gates[2 * hidden + i].tanh();
            let o_gate = sigmoid_scalar(gates[3 * hidden + i]);
            let c_new = f_gate * c_prev[i] + i_gate * g_gate;
            let h_new = o_gate * c_new.tanh();
            c_prev[i] = c_new;
            h_prev[i] = h_new;
        }
        all_h[t * hidden..(t + 1) * hidden].copy_from_slice(&h_prev);
    }
    all_h
}

/// Weights for multi-head scaled dot-product self-attention.
#[derive(Debug, Clone)]
pub struct MultiHeadAttentionWeights {
    /// Number of heads (must evenly divide embedding dimension `D`).
    pub num_heads: usize,
    /// Query projection `[D, D]`.
    pub w_q: Tensor,
    /// Key projection `[D, D]`.
    pub w_k: Tensor,
    /// Value projection `[D, D]`.
    pub w_v: Tensor,
    /// Output projection `[D, D]`.
    pub w_o: Tensor,
    /// Optional query bias `[D]`.
    pub b_q: Option<Vec<f32>>,
    /// Optional key bias `[D]`.
    pub b_k: Option<Vec<f32>>,
    /// Optional value bias `[D]`.
    pub b_v: Option<Vec<f32>>,
    /// Optional output bias `[D]`.
    pub b_o: Option<Vec<f32>>,
}

/// Runs multi-head self-attention on `[T, D] -> [T, D]`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] or [`OcrError::LimitExceeded`] on incompatible dimensions.
pub fn multi_head_attention(
    input: &Tensor,
    weights: &MultiHeadAttentionWeights,
    max_elements: usize,
) -> Result<Tensor, OcrError> {
    let [steps, dim] = match *input.shape() {
        [t, d] => [t, d],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "multi_head_attention expects 2D [T, D], got {:?}",
                input.shape()
            )));
        }
    };
    if weights.num_heads == 0 || dim == 0 || dim % weights.num_heads != 0 {
        return Err(OcrError::TensorShape(format!(
            "embedding dim {dim} is not divisible by {} heads",
            weights.num_heads
        )));
    }
    let head_dim = dim / weights.num_heads;
    let q = linear(input, &weights.w_q, weights.b_q.as_deref(), max_elements)?;
    let k = linear(input, &weights.w_k, weights.b_k.as_deref(), max_elements)?;
    let v = linear(input, &weights.w_v, weights.b_v.as_deref(), max_elements)?;

    let mut context = Tensor::zeros(vec![steps, dim], max_elements)?;
    let q_s = q.as_slice();
    let k_s = k.as_slice();
    let v_s = v.as_slice();
    let ctx_s = context.as_mut_slice();
    let scale = (head_dim as f32).sqrt().recip();
    let mut scores = vec![0.0_f32; steps];

    for head in 0..weights.num_heads {
        let offset = head * head_dim;
        for ti in 0..steps {
            let qi = &q_s[ti * dim + offset..ti * dim + offset + head_dim];
            let mut max_score = f32::NEG_INFINITY;
            for (tj, score_slot) in scores.iter_mut().enumerate() {
                let kj = &k_s[tj * dim + offset..tj * dim + offset + head_dim];
                let dot: f32 = qi.iter().zip(kj).map(|(&a, &b)| a * b).sum();
                let s = dot * scale;
                max_score = max_score.max(s);
                *score_slot = s;
            }
            let mut exp_sum = 0.0_f32;
            for s in &mut scores {
                *s = (*s - max_score).exp();
                exp_sum += *s;
            }
            let inv_sum = if exp_sum > 0.0 { exp_sum.recip() } else { 0.0 };
            let out_slice = &mut ctx_s[ti * dim + offset..ti * dim + offset + head_dim];
            for (tj, &w_attn) in scores.iter().enumerate() {
                let prob = w_attn * inv_sum;
                let vj = &v_s[tj * dim + offset..tj * dim + offset + head_dim];
                for (dst, &vv) in out_slice.iter_mut().zip(vj) {
                    *dst += prob * vv;
                }
            }
        }
    }
    linear(&context, &weights.w_o, weights.b_o.as_deref(), max_elements)
}

/// Applies numerically stable softmax across the last dimension of `input`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] if `input` is 0D or has a zero last dimension.
pub fn softmax_last_dim(input: &Tensor) -> Result<Tensor, OcrError> {
    let Some(&dim) = input.shape().last().filter(|&&d| d > 0) else {
        return Err(OcrError::TensorShape(
            "softmax requires a non-empty last dimension".into(),
        ));
    };
    let mut out = input.clone();
    for row in out.as_mut_slice().chunks_exact_mut(dim) {
        let max_v = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut sum = 0.0_f32;
        for v in row.iter_mut() {
            *v = (*v - max_v).exp();
            sum += *v;
        }
        let inv = if sum > 0.0 { sum.recip() } else { 0.0 };
        for v in row.iter_mut() {
            *v *= inv;
        }
    }
    Ok(out)
}

/// Applies numerically stable log-softmax across the last dimension of `input`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] if `input` is 0D or has a zero last dimension.
pub fn log_softmax_last_dim(input: &Tensor) -> Result<Tensor, OcrError> {
    let Some(&dim) = input.shape().last().filter(|&&d| d > 0) else {
        return Err(OcrError::TensorShape(
            "log_softmax requires a non-empty last dimension".into(),
        ));
    };
    let mut out = input.clone();
    for row in out.as_mut_slice().chunks_exact_mut(dim) {
        let max_v = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let sum_exp: f32 = row.iter().map(|&v| (v - max_v).exp()).sum();
        let log_norm = max_v + sum_exp.ln();
        for v in row.iter_mut() {
            *v -= log_norm;
        }
    }
    Ok(out)
}

/// Executes a declarative [`ModelPartManifest`] with weights from a [`SafetensorsFile`].
///
/// Checks `cancel` between every layer and bounds intermediate tensors using `limits`.
///
/// # Errors
///
/// Returns [`OcrError::Cancelled`], [`OcrError::LimitExceeded`], [`OcrError::InvalidModelFormat`],
/// or [`OcrError::TensorShape`].
pub fn run_manifest_graph(
    input: Tensor,
    part: &ModelPartManifest,
    weights: &SafetensorsFile,
    limits: &Limits,
    cancel: &CancelToken,
) -> Result<Tensor, OcrError> {
    let max_elems = max_tensor_elements(limits);
    run_layers(input, &part.layers, weights, max_elems, cancel)
}

fn run_layers(
    mut current: Tensor,
    layers: &[LayerSpec],
    weights: &SafetensorsFile,
    max_elems: usize,
    cancel: &CancelToken,
) -> Result<Tensor, OcrError> {
    for layer in layers {
        cancel.check()?;
        current = match layer {
            LayerSpec::Conv2d {
                weight,
                bias,
                stride,
                padding,
                dilation,
                groups,
            } => {
                let w = load_tensor(weights, weight, max_elems)?;
                let b = load_opt_vec(weights, bias.as_deref(), max_elems)?;
                conv2d(
                    &current,
                    &w,
                    b.as_deref(),
                    Conv2dParams {
                        stride: *stride,
                        padding: *padding,
                        dilation: *dilation,
                        groups: *groups,
                    },
                    max_elems,
                )?
            }
            LayerSpec::BatchNorm2d {
                weight,
                bias,
                running_mean,
                running_var,
                eps,
            } => {
                let (_, g) = weights.tensor_f32(weight, max_elems)?;
                let (_, b) = weights.tensor_f32(bias, max_elems)?;
                let (_, m) = weights.tensor_f32(running_mean, max_elems)?;
                let (_, v) = weights.tensor_f32(running_var, max_elems)?;
                batch_norm_2d(&current, &g, &b, &m, &v, *eps)?
            }
            LayerSpec::LayerNorm { weight, bias, eps } => {
                let (_, g) = weights.tensor_f32(weight, max_elems)?;
                let (_, b) = weights.tensor_f32(bias, max_elems)?;
                layer_norm(&current, &g, &b, *eps)?
            }
            LayerSpec::Activation(kind) => {
                apply_activation_in_place(&mut current, *kind);
                current
            }
            LayerSpec::MaxPool2d {
                kernel,
                stride,
                padding,
            } => max_pool_2d(&current, *kernel, *stride, *padding, max_elems)?,
            LayerSpec::AvgPool2d {
                kernel,
                stride,
                padding,
            } => avg_pool_2d(&current, *kernel, *stride, *padding, max_elems)?,
            LayerSpec::AdaptiveAvgPool2d { output_size } => {
                adaptive_avg_pool_2d(&current, *output_size, max_elems)?
            }
            LayerSpec::BilinearResize {
                out_height,
                out_width,
                scale_y,
                scale_x,
            } => {
                let [_, _, h_in, w_in] = match *current.shape() {
                    [n, c, h, w] => [n, c, h, w],
                    _ => {
                        return Err(OcrError::TensorShape(
                            "BilinearResize expects 4D tensor".into(),
                        ));
                    }
                };
                let target_h = out_height
                    .unwrap_or_else(|| ((h_in as f32) * *scale_y).round().max(1.0) as usize);
                let target_w = out_width
                    .unwrap_or_else(|| ((w_in as f32) * *scale_x).round().max(1.0) as usize);
                bilinear_resize(&current, target_h, target_w, max_elems)?
            }
            LayerSpec::FlattenToSequence => flatten_to_sequence(&current, max_elems)?,
            LayerSpec::Linear { weight, bias } => {
                let w = load_tensor(weights, weight, max_elems)?;
                let b = load_opt_vec(weights, bias.as_deref(), max_elems)?;
                linear(&current, &w, b.as_deref(), max_elems)?
            }
            LayerSpec::BiLstm {
                weight_ih_fwd,
                weight_hh_fwd,
                bias_ih_fwd,
                bias_hh_fwd,
                weight_ih_bwd,
                weight_hh_bwd,
                bias_ih_bwd,
                bias_hh_bwd,
            } => {
                let w = BiLstmWeights {
                    forward: LstmDirectionWeights {
                        weight_ih: load_tensor(weights, weight_ih_fwd, max_elems)?,
                        weight_hh: load_tensor(weights, weight_hh_fwd, max_elems)?,
                        bias_ih: load_opt_vec(weights, bias_ih_fwd.as_deref(), max_elems)?,
                        bias_hh: load_opt_vec(weights, bias_hh_fwd.as_deref(), max_elems)?,
                    },
                    backward: LstmDirectionWeights {
                        weight_ih: load_tensor(weights, weight_ih_bwd, max_elems)?,
                        weight_hh: load_tensor(weights, weight_hh_bwd, max_elems)?,
                        bias_ih: load_opt_vec(weights, bias_ih_bwd.as_deref(), max_elems)?,
                        bias_hh: load_opt_vec(weights, bias_hh_bwd.as_deref(), max_elems)?,
                    },
                };
                bi_lstm(&current, &w, max_elems)?
            }
            LayerSpec::MultiHeadAttention {
                num_heads,
                w_q,
                w_k,
                w_v,
                w_o,
                b_q,
                b_k,
                b_v,
                b_o,
            } => {
                let w = MultiHeadAttentionWeights {
                    num_heads: *num_heads,
                    w_q: load_tensor(weights, w_q, max_elems)?,
                    w_k: load_tensor(weights, w_k, max_elems)?,
                    w_v: load_tensor(weights, w_v, max_elems)?,
                    w_o: load_tensor(weights, w_o, max_elems)?,
                    b_q: load_opt_vec(weights, b_q.as_deref(), max_elems)?,
                    b_k: load_opt_vec(weights, b_k.as_deref(), max_elems)?,
                    b_v: load_opt_vec(weights, b_v.as_deref(), max_elems)?,
                    b_o: load_opt_vec(weights, b_o.as_deref(), max_elems)?,
                };
                multi_head_attention(&current, &w, max_elems)?
            }
            LayerSpec::Residual { branch } => {
                let skip = current.clone();
                let delta = run_layers(current, branch, weights, max_elems, cancel)?;
                skip.add(&delta)?
            }
        };
    }
    Ok(current)
}

fn load_tensor(
    weights: &SafetensorsFile,
    name: &str,
    max_elems: usize,
) -> Result<Tensor, OcrError> {
    let (shape, data) = weights.tensor_f32(name, max_elems)?;
    Tensor::from_vec(shape, data)
}

fn load_opt_vec(
    weights: &SafetensorsFile,
    name: Option<&str>,
    max_elems: usize,
) -> Result<Option<Vec<f32>>, OcrError> {
    match name {
        Some(n) => Ok(Some(weights.tensor_f32(n, max_elems)?.1)),
        None => Ok(None),
    }
}

/// Strategy used for `CTC` sequence decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CtcDecodeMode {
    /// Fast argmax per timestep with standard blank/repeat collapse.
    #[default]
    Greedy,
    /// Prefix beam search tracking blank and non-blank log probabilities.
    BeamSearch {
        /// Number of highest-scoring prefixes retained at each timestep (clamped to `1..=64`).
        beam_width: usize,
    },
}

/// One decoded character token with its projected bounding box and probability.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedChar {
    /// Emitted token text (normally one character).
    pub text: String,
    /// First timestep (inclusive) aligned to this symbol.
    pub start_step: usize,
    /// Last timestep (exclusive) aligned to this symbol.
    pub end_step: usize,
    /// Bounding rectangle projected onto the line coordinate space.
    pub bounds: Rect,
    /// Calibrated probability in `[0.0, 1.0]`.
    pub confidence: f32,
}

/// One decoded word grouped from consecutive non-whitespace [`DecodedChar`]s.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedWord {
    /// UTF-8 word text.
    pub text: String,
    /// Tight bounding box enclosing all characters in the word.
    pub bounds: Rect,
    /// Mean confidence of the word's characters in `[0.0, 1.0]`.
    pub confidence: f32,
    /// Individual characters belonging to this word.
    pub chars: Vec<DecodedChar>,
}

/// Result of `CTC` decoding a single text line.
#[derive(Debug, Clone, PartialEq)]
pub struct CtcDecodedLine {
    /// Full decoded line string.
    pub text: String,
    /// Decoded words with horizontal boxes projected onto `line_rect`.
    pub words: Vec<DecodedWord>,
    /// All decoded tokens (including spaces).
    pub chars: Vec<DecodedChar>,
    /// Overall line confidence in `[0.0, 1.0]`.
    pub confidence: f32,
}

/// Runs greedy `CTC` decoding on `[T, V]` logits and projects character/word boxes onto `line_rect`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] if `logits` is not 2D or `alphabet` does not cover the
/// vocabulary dimension.
pub fn ctc_greedy_decode(
    logits: &Tensor,
    alphabet: &[String],
    blank_index: usize,
    line_rect: Rect,
) -> Result<CtcDecodedLine, OcrError> {
    let (steps, vocab) = validate_ctc_inputs(logits, alphabet, blank_index)?;
    let probs = softmax_last_dim(logits)?;
    let p_slice = probs.as_slice();

    let mut raw_tokens: Vec<(usize, usize, usize, f32)> = Vec::new();
    let mut prev_class: Option<usize> = None;

    for t in 0..steps {
        let row = &p_slice[t * vocab..(t + 1) * vocab];
        let mut best_c = 0_usize;
        let mut best_p = -1.0_f32;
        for (c, &p) in row.iter().enumerate() {
            if p > best_p {
                best_p = p;
                best_c = c;
            }
        }
        if best_c == blank_index {
            prev_class = Some(blank_index);
            continue;
        }
        if prev_class == Some(best_c) {
            if let Some(last) = raw_tokens.last_mut() {
                last.2 = t + 1;
                last.3 = last.3.max(best_p);
            }
        } else {
            raw_tokens.push((best_c, t, t + 1, best_p));
            prev_class = Some(best_c);
        }
    }

    Ok(project_ctc_tokens(&raw_tokens, steps, alphabet, line_rect))
}

/// Runs prefix beam search `CTC` decoding on `[T, V]` logits and projects character/word boxes
/// onto `line_rect`.
///
/// # Errors
///
/// Returns [`OcrError::TensorShape`] if `logits` is not 2D or `alphabet` does not cover the
/// vocabulary dimension.
pub fn ctc_beam_search_decode(
    logits: &Tensor,
    alphabet: &[String],
    blank_index: usize,
    beam_width: usize,
    line_rect: Rect,
) -> Result<CtcDecodedLine, OcrError> {
    let (steps, vocab) = validate_ctc_inputs(logits, alphabet, blank_index)?;
    let beam_width = beam_width.clamp(1, 64);
    if beam_width == 1 {
        return ctc_greedy_decode(logits, alphabet, blank_index, line_rect);
    }

    let log_probs = log_softmax_last_dim(logits)?;
    let lp_slice = log_probs.as_slice();
    let top_k = (beam_width * 2).max(8).min(vocab);

    #[derive(Clone)]
    struct BeamState {
        log_p_blank: f64,
        log_p_non_blank: f64,
        spans: Vec<(usize, usize, f32)>,
    }

    impl BeamState {
        fn total(&self) -> f64 {
            log_add_exp(self.log_p_blank, self.log_p_non_blank)
        }
    }

    let mut beams: BTreeMap<Vec<usize>, BeamState> = BTreeMap::new();
    beams.insert(
        Vec::new(),
        BeamState {
            log_p_blank: 0.0,
            log_p_non_blank: f64::NEG_INFINITY,
            spans: Vec::new(),
        },
    );

    let mut candidates: Vec<(usize, f64)> = Vec::with_capacity(vocab);

    for t in 0..steps {
        let row = &lp_slice[t * vocab..(t + 1) * vocab];
        candidates.clear();
        for (c, &lp) in row.iter().enumerate() {
            candidates.push((c, f64::from(lp)));
        }
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        candidates.truncate(top_k);
        if !candidates.iter().any(|&(c, _)| c == blank_index) {
            candidates.push((blank_index, f64::from(row[blank_index])));
        }

        let mut next: BTreeMap<Vec<usize>, BeamState> = BTreeMap::new();
        for (prefix, state) in &beams {
            let p_total = state.total();
            let last_char = prefix.last().copied();

            for &(c, lp) in &candidates {
                let prob_c = lp.exp() as f32;
                if c == blank_index {
                    let entry = next.entry(prefix.clone()).or_insert_with(|| BeamState {
                        log_p_blank: f64::NEG_INFINITY,
                        log_p_non_blank: f64::NEG_INFINITY,
                        spans: state.spans.clone(),
                    });
                    entry.log_p_blank = log_add_exp(entry.log_p_blank, p_total + lp);
                } else if Some(c) == last_char {
                    // Case 1: extending the same repeated emission without a separating blank.
                    if state.log_p_non_blank.is_finite() {
                        let score = state.log_p_non_blank + lp;
                        let entry = next.entry(prefix.clone()).or_insert_with(|| {
                            let mut spans = state.spans.clone();
                            if let Some(last) = spans.last_mut() {
                                last.1 = t + 1;
                                last.2 = last.2.max(prob_c);
                            }
                            BeamState {
                                log_p_blank: f64::NEG_INFINITY,
                                log_p_non_blank: f64::NEG_INFINITY,
                                spans,
                            }
                        });
                        if score > entry.log_p_non_blank {
                            let mut spans = state.spans.clone();
                            if let Some(last) = spans.last_mut() {
                                last.1 = t + 1;
                                last.2 = last.2.max(prob_c);
                            }
                            entry.spans = spans;
                        }
                        entry.log_p_non_blank = log_add_exp(entry.log_p_non_blank, score);
                    }
                    // Case 2: new repeated symbol separated by a previous blank.
                    if state.log_p_blank.is_finite() {
                        let score = state.log_p_blank + lp;
                        let mut ext = prefix.clone();
                        ext.push(c);
                        let entry = next.entry(ext).or_insert_with(|| {
                            let mut spans = state.spans.clone();
                            spans.push((t, t + 1, prob_c));
                            BeamState {
                                log_p_blank: f64::NEG_INFINITY,
                                log_p_non_blank: f64::NEG_INFINITY,
                                spans,
                            }
                        });
                        if score > entry.log_p_non_blank {
                            let mut spans = state.spans.clone();
                            spans.push((t, t + 1, prob_c));
                            entry.spans = spans;
                        }
                        entry.log_p_non_blank = log_add_exp(entry.log_p_non_blank, score);
                    }
                } else {
                    let score = p_total + lp;
                    let mut ext = prefix.clone();
                    ext.push(c);
                    let entry = next.entry(ext).or_insert_with(|| {
                        let mut spans = state.spans.clone();
                        spans.push((t, t + 1, prob_c));
                        BeamState {
                            log_p_blank: f64::NEG_INFINITY,
                            log_p_non_blank: f64::NEG_INFINITY,
                            spans,
                        }
                    });
                    if score > entry.log_p_non_blank {
                        let mut spans = state.spans.clone();
                        spans.push((t, t + 1, prob_c));
                        entry.spans = spans;
                    }
                    entry.log_p_non_blank = log_add_exp(entry.log_p_non_blank, score);
                }
            }
        }

        let mut ranked: Vec<(Vec<usize>, BeamState)> = next.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total().total_cmp(&a.1.total()));
        ranked.truncate(beam_width);
        beams = ranked.into_iter().collect();
    }

    let best = beams
        .into_iter()
        .max_by(|a, b| a.1.total().total_cmp(&b.1.total()));

    let raw_tokens: Vec<(usize, usize, usize, f32)> = match best {
        Some((prefix, state)) => prefix
            .into_iter()
            .zip(state.spans)
            .map(|(c, (s, e, p))| (c, s, e, p))
            .collect(),
        None => Vec::new(),
    };
    Ok(project_ctc_tokens(&raw_tokens, steps, alphabet, line_rect))
}

fn validate_ctc_inputs(
    logits: &Tensor,
    alphabet: &[String],
    blank_index: usize,
) -> Result<(usize, usize), OcrError> {
    let [steps, vocab] = match *logits.shape() {
        [t, v] => [t, v],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "CTC logits must be 2D [T, V], got {:?}",
                logits.shape()
            )));
        }
    };
    if vocab == 0 || blank_index >= vocab || alphabet.len() < vocab {
        return Err(OcrError::TensorShape(format!(
            "invalid CTC vocab={vocab}, blank_index={blank_index}, alphabet_len={}",
            alphabet.len()
        )));
    }
    Ok((steps, vocab))
}

fn log_add_exp(a: f64, b: f64) -> f64 {
    if a.is_infinite() && a.is_sign_negative() {
        return b;
    }
    if b.is_infinite() && b.is_sign_negative() {
        return a;
    }
    let m = a.max(b);
    m + ((a - m).exp() + (b - m).exp()).ln()
}

fn project_ctc_tokens(
    tokens: &[(usize, usize, usize, f32)],
    steps: usize,
    alphabet: &[String],
    line_rect: Rect,
) -> CtcDecodedLine {
    let total_steps = steps.max(1) as f32;
    let width = line_rect.width();
    let mut chars = Vec::with_capacity(tokens.len());
    let mut full_text = String::new();

    for &(class_idx, start_step, end_step, confidence) in tokens {
        let Some(token) = alphabet.get(class_idx) else {
            continue;
        };
        if token.is_empty() {
            continue;
        }
        let x0 = line_rect.x0 + (start_step as f32 / total_steps) * width;
        let x1 = line_rect.x0 + (end_step as f32 / total_steps) * width;
        let x1 = x1.max(x0 + (width / total_steps).min(1.0));
        full_text.push_str(token);
        chars.push(DecodedChar {
            text: token.clone(),
            start_step,
            end_step,
            bounds: Rect::new(x0, line_rect.y0, x1.min(line_rect.x1), line_rect.y1),
            confidence: confidence.clamp(0.0, 1.0),
        });
    }

    // Group non-whitespace tokens into words, preserving exact character boxes.
    let mut words = Vec::new();
    let mut cur_chars: Vec<DecodedChar> = Vec::new();
    let flush_word = |buf: &mut Vec<DecodedChar>, out: &mut Vec<DecodedWord>| {
        if buf.is_empty() {
            return;
        }
        let text: String = buf.iter().map(|c| c.text.as_str()).collect();
        let bounds = buf
            .iter()
            .fold(Rect::INVALID, |acc, c| acc.enclose(c.bounds));
        let conf = buf.iter().map(|c| c.confidence).sum::<f32>() / buf.len() as f32;
        out.push(DecodedWord {
            text,
            bounds,
            confidence: conf,
            chars: std::mem::take(buf),
        });
    };

    for ch in &chars {
        if ch.text.chars().all(char::is_whitespace) {
            flush_word(&mut cur_chars, &mut words);
        } else {
            cur_chars.push(ch.clone());
        }
    }
    flush_word(&mut cur_chars, &mut words);

    let line_conf = if chars.is_empty() {
        0.0
    } else {
        chars.iter().map(|c| c.confidence).sum::<f32>() / chars.len() as f32
    };

    CtcDecodedLine {
        text: full_text,
        words,
        chars,
        confidence: line_conf,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conv2d_and_batchnorm_produce_exact_values() {
        // 1x1x3x3 image with 1x1x2x2 identity sum kernel.
        let x = Tensor::from_vec(
            vec![1, 1, 3, 3],
            vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0],
        )
        .expect("input");
        let w = Tensor::from_vec(vec![1, 1, 2, 2], vec![1.0, 1.0, 1.0, 1.0]).expect("kernel");
        let y = conv2d(&x, &w, Some(&[1.0]), Conv2dParams::default(), 1024).expect("conv");
        assert_eq!(y.shape(), &[1, 1, 2, 2]);
        assert_eq!(y.as_slice(), &[13.0, 17.0, 25.0, 29.0]);

        let bn = batch_norm_2d(&y, &[2.0], &[1.0], &[21.0], &[4.0], 0.0).expect("bn");
        // (x - 21) / 2 * 2 + 1 = x - 20
        assert_eq!(bn.as_slice(), &[-7.0, -3.0, 5.0, 9.0]);
    }

    #[test]
    fn depthwise_conv2d_and_pooling_and_resize_work() {
        let x = Tensor::from_vec(
            vec![1, 2, 2, 2],
            vec![1.0, 2.0, 3.0, 4.0, 10.0, 20.0, 30.0, 40.0],
        )
        .expect("input");
        let w = Tensor::from_vec(vec![2, 1, 1, 1], vec![2.0, 0.5]).expect("dw");
        let dw = conv2d(
            &x,
            &w,
            None,
            Conv2dParams {
                groups: 2,
                ..Conv2dParams::default()
            },
            1024,
        )
        .expect("depthwise");
        assert_eq!(dw.as_slice(), &[2.0, 4.0, 6.0, 8.0, 5.0, 10.0, 15.0, 20.0]);

        let mp = max_pool_2d(&x, (2, 2), (2, 2), (0, 0), 1024).expect("maxpool");
        assert_eq!(mp.as_slice(), &[4.0, 40.0]);

        let ap = avg_pool_2d(&x, (2, 2), (2, 2), (0, 0), 1024).expect("avgpool");
        assert_eq!(ap.as_slice(), &[2.5, 25.0]);

        let up = bilinear_resize(&ap, 2, 2, 1024).expect("resize");
        assert_eq!(up.shape(), &[1, 2, 2, 2]);
        assert!((up.as_slice()[0] - 2.5).abs() < 1e-5);
        assert!((up.as_slice()[4] - 25.0).abs() < 1e-5);
    }

    #[test]
    fn bilstm_and_multihead_attention_and_layernorm_run() {
        let seq = Tensor::from_vec(vec![3, 2], vec![1.0, 0.0, 0.0, 1.0, 1.0, 1.0]).expect("seq");
        let dir = LstmDirectionWeights {
            weight_ih: Tensor::from_vec(vec![8, 2], vec![0.25; 16]).expect("w_ih"),
            weight_hh: Tensor::from_vec(vec![8, 2], vec![0.1; 16]).expect("w_hh"),
            bias_ih: Some(vec![0.0; 8]),
            bias_hh: Some(vec![0.0; 8]),
        };
        let bi = bi_lstm(
            &seq,
            &BiLstmWeights {
                forward: dir.clone(),
                backward: dir,
            },
            1024,
        )
        .expect("bilstm");
        assert_eq!(bi.shape(), &[3, 4]);
        assert!(bi.as_slice().iter().all(|v| v.is_finite() && *v > 0.0));

        let eye = Tensor::from_vec(
            vec![4, 4],
            vec![
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ],
        )
        .expect("eye");
        let mha = multi_head_attention(
            &bi,
            &MultiHeadAttentionWeights {
                num_heads: 2,
                w_q: eye.clone(),
                w_k: eye.clone(),
                w_v: eye.clone(),
                w_o: eye,
                b_q: None,
                b_k: None,
                b_v: None,
                b_o: None,
            },
            1024,
        )
        .expect("mha");
        assert_eq!(mha.shape(), &[3, 4]);

        let ln = layer_norm(&mha, &[1.0; 4], &[0.0; 4], 1e-5).expect("ln");
        let row0_mean: f32 = ln.as_slice()[..4].iter().sum::<f32>() / 4.0;
        assert!(row0_mean.abs() < 1e-5);
    }

    #[test]
    fn ctc_greedy_and_beam_decode_project_word_boxes() {
        // Alphabet: 0=blank, 1="H", 2="I", 3=" ", 4="O", 5="K"
        let alphabet: Vec<String> = ["", "H", "I", " ", "O", "K"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        // Sequence: H, H, blank, I, blank, ' ', O, K, blank, K -> "HI OKK"
        let classes = [1_usize, 1, 0, 2, 0, 3, 4, 5, 0, 5];
        let mut data = vec![-5.0_f32; classes.len() * alphabet.len()];
        for (t, &c) in classes.iter().enumerate() {
            data[t * alphabet.len() + c] = 8.0;
        }
        let logits = Tensor::from_vec(vec![classes.len(), alphabet.len()], data).expect("logits");
        let line_rect = Rect::new(10.0, 20.0, 110.0, 40.0);

        let greedy = ctc_greedy_decode(&logits, &alphabet, 0, line_rect).expect("greedy");
        assert_eq!(greedy.text, "HI OKK");
        assert_eq!(greedy.words.len(), 2);
        assert_eq!(greedy.words[0].text, "HI");
        assert_eq!(greedy.words[1].text, "OKK");
        assert!(greedy.words[0].bounds.x0 >= 10.0 && greedy.words[0].bounds.x1 < 55.0);
        assert!(greedy.words[1].bounds.x0 >= 65.0 && greedy.words[1].bounds.x1 <= 110.0);

        let beam =
            ctc_beam_search_decode(&logits, &alphabet, 0, 5, line_rect).expect("beam search");
        assert_eq!(beam.text, "HI OKK");
        assert_eq!(beam.words.len(), 2);
        assert_eq!(beam.words[0].text, "HI");
        assert_eq!(beam.words[1].text, "OKK");
    }
}
