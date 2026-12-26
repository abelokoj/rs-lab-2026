//! Local OCR model registry, SHA-256 verification, `Safetensors` reader, and architecture manifest.
//!
//! Models are loaded strictly from local directories or caller-supplied in-memory bytes. This
//! module never performs network access or downloads weights automatically.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::{fmt, io};

use rupdf_codec::crypto::sha256;
use rupdf_core::Limits;
use serde_json::Value;

use crate::{LanguageSpec, OcrError};

/// Maximum JSON header size accepted in a `Safetensors` file (64 MiB).
const MAX_SAFETENSORS_HEADER_BYTES: usize = 64 * 1024 * 1024;
/// Maximum JSON manifest file size (4 MiB).
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// Supported manifest schema version.
pub const SUPPORTED_MANIFEST_VERSION: u32 = 1;

/// Data type of a tensor stored in a `Safetensors` archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TensorDType {
    /// 32-bit IEEE 754 floating point (`F32`).
    F32,
    /// 16-bit IEEE 754 floating point (`F16`).
    F16,
    /// 16-bit brain floating point (`BF16`).
    BF16,
    /// 64-bit IEEE 754 floating point (`F64`).
    F64,
    /// Signed 32-bit integer (`I32`).
    I32,
    /// Signed 64-bit integer (`I64`).
    I64,
    /// Unsigned 8-bit integer (`U8`).
    U8,
}

impl TensorDType {
    /// Returns the `Safetensors` type tag string.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::F32 => "F32",
            Self::F16 => "F16",
            Self::BF16 => "BF16",
            Self::F64 => "F64",
            Self::I32 => "I32",
            Self::I64 => "I64",
            Self::U8 => "U8",
        }
    }

    /// Returns the number of bytes per element.
    #[must_use]
    pub const fn byte_size(self) -> usize {
        match self {
            Self::F32 | Self::I32 => 4,
            Self::F16 | Self::BF16 => 2,
            Self::F64 | Self::I64 => 8,
            Self::U8 => 1,
        }
    }

    fn from_tag(tag: &str) -> Result<Self, OcrError> {
        match tag {
            "F32" => Ok(Self::F32),
            "F16" => Ok(Self::F16),
            "BF16" => Ok(Self::BF16),
            "F64" => Ok(Self::F64),
            "I32" => Ok(Self::I32),
            "I64" => Ok(Self::I64),
            "U8" => Ok(Self::U8),
            other => Err(OcrError::InvalidModelFormat(format!(
                "unsupported safetensors dtype {other:?}"
            ))),
        }
    }
}

/// Metadata for one tensor inside a [`SafetensorsFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TensorInfo {
    /// Element storage type.
    pub dtype: TensorDType,
    /// Dimension sizes from outermost to innermost.
    pub shape: Vec<usize>,
    /// Byte start offset within the tensor payload region.
    pub start: usize,
    /// Byte end offset (exclusive) within the tensor payload region.
    pub end: usize,
}

impl TensorInfo {
    /// Returns the total number of elements described by `shape`, or `None` on overflow.
    #[must_use]
    pub fn element_count(&self) -> Option<usize> {
        self.shape
            .iter()
            .try_fold(1_usize, |acc, &dim| acc.checked_mul(dim))
    }
}

/// Pure-Rust validated `Safetensors` binary weight container.
#[derive(Debug, Clone)]
pub struct SafetensorsFile {
    data: Arc<[u8]>,
    payload_offset: usize,
    metadata: BTreeMap<String, String>,
    tensors: BTreeMap<String, TensorInfo>,
}

impl SafetensorsFile {
    /// Parses and validates a `Safetensors` binary buffer without copying tensor payloads.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidModelFormat`] if the header, offsets, or tensor sizes are
    /// invalid or truncated.
    pub fn parse(data: Arc<[u8]>) -> Result<Self, OcrError> {
        let len_bytes: [u8; 8] =
            data.get(..8)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(
                        "safetensors buffer shorter than 8-byte header".into(),
                    )
                })?;
        let header_len_u64 = u64::from_le_bytes(len_bytes);
        let header_len = usize::try_from(header_len_u64).map_err(|_| {
            OcrError::InvalidModelFormat("safetensors header length overflows usize".into())
        })?;
        if header_len == 0 || header_len > MAX_SAFETENSORS_HEADER_BYTES {
            return Err(OcrError::InvalidModelFormat(format!(
                "safetensors header length {header_len} out of range"
            )));
        }
        let payload_offset = 8_usize.checked_add(header_len).ok_or_else(|| {
            OcrError::InvalidModelFormat("safetensors payload offset overflow".into())
        })?;
        let header_slice = data.get(8..payload_offset).ok_or_else(|| {
            OcrError::InvalidModelFormat("safetensors header extends past end of file".into())
        })?;
        let payload_len = data.len() - payload_offset;

        let root: Value = serde_json::from_slice(header_slice).map_err(|err| {
            OcrError::InvalidModelFormat(format!("malformed safetensors JSON header: {err}"))
        })?;
        let entries = root.as_object().ok_or_else(|| {
            OcrError::InvalidModelFormat("safetensors header root must be a JSON object".into())
        })?;

        let mut metadata = BTreeMap::new();
        let mut tensors = BTreeMap::new();

        for (key, value) in entries {
            if key == "__metadata__" {
                if let Some(meta_obj) = value.as_object() {
                    for (mk, mv) in meta_obj {
                        if let Some(ms) = mv.as_str() {
                            metadata.insert(mk.clone(), ms.to_owned());
                        }
                    }
                }
                continue;
            }
            let obj = value.as_object().ok_or_else(|| {
                OcrError::InvalidModelFormat(format!("tensor {key:?} entry must be an object"))
            })?;
            let dtype_tag = obj.get("dtype").and_then(Value::as_str).ok_or_else(|| {
                OcrError::InvalidModelFormat(format!("tensor {key:?} missing string dtype"))
            })?;
            let dtype = TensorDType::from_tag(dtype_tag)?;

            let shape_arr = obj.get("shape").and_then(Value::as_array).ok_or_else(|| {
                OcrError::InvalidModelFormat(format!("tensor {key:?} missing shape array"))
            })?;
            let mut shape = Vec::with_capacity(shape_arr.len());
            for dim_val in shape_arr {
                let dim_u64 = dim_val.as_u64().ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!(
                        "tensor {key:?} has non-integer shape dimension"
                    ))
                })?;
                let dim = usize::try_from(dim_u64).map_err(|_| {
                    OcrError::InvalidModelFormat(format!("tensor {key:?} dimension overflow"))
                })?;
                shape.push(dim);
            }

            let offsets = obj
                .get("data_offsets")
                .and_then(Value::as_array)
                .filter(|arr| arr.len() == 2)
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!(
                        "tensor {key:?} missing 2-element data_offsets"
                    ))
                })?;
            let start = offsets[0]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!("tensor {key:?} invalid start offset"))
                })?;
            let end = offsets[1]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!("tensor {key:?} invalid end offset"))
                })?;
            if start > end || end > payload_len {
                return Err(OcrError::InvalidModelFormat(format!(
                    "tensor {key:?} offsets [{start}, {end}] exceed payload length {payload_len}"
                )));
            }

            let info = TensorInfo {
                dtype,
                shape,
                start,
                end,
            };
            let expected_bytes = info
                .element_count()
                .and_then(|n| n.checked_mul(dtype.byte_size()))
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!("tensor {key:?} byte size overflow"))
                })?;
            if end - start != expected_bytes {
                return Err(OcrError::InvalidModelFormat(format!(
                    "tensor {key:?} byte span {} does not match shape/dtype size {expected_bytes}",
                    end - start
                )));
            }
            tensors.insert(key.clone(), info);
        }

        Ok(Self {
            data,
            payload_offset,
            metadata,
            tensors,
        })
    }

    /// Returns the optional string key-value metadata stored under `__metadata__`.
    #[must_use]
    pub const fn metadata(&self) -> &BTreeMap<String, String> {
        &self.metadata
    }

    /// Returns the number of tensors in this file.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tensors.len()
    }

    /// Returns `true` when the file stores no tensors.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tensors.is_empty()
    }

    /// Returns metadata for tensor `name`, if present.
    #[must_use]
    pub fn info(&self, name: &str) -> Option<&TensorInfo> {
        self.tensors.get(name)
    }

    /// Returns an iterator over all tensor names in deterministic sorted order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tensors.keys().map(String::as_str)
    }

    /// Returns the raw little-endian bytes for tensor `name`, if present.
    #[must_use]
    pub fn raw_bytes(&self, name: &str) -> Option<&[u8]> {
        let info = self.tensors.get(name)?;
        let abs_start = self.payload_offset.checked_add(info.start)?;
        let abs_end = self.payload_offset.checked_add(info.end)?;
        self.data.get(abs_start..abs_end)
    }

    /// Decodes tensor `name` into a contiguous `Vec<f32>` along with its shape.
    ///
    /// Supports `F32`, `F16`, `BF16`, `F64`, `I32`, `I64`, and `U8`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidModelFormat`] if the tensor is missing, or
    /// [`OcrError::LimitExceeded`] if it has more than `max_elements` elements.
    pub fn tensor_f32(
        &self,
        name: &str,
        max_elements: usize,
    ) -> Result<(Vec<usize>, Vec<f32>), OcrError> {
        let info = self.tensors.get(name).ok_or_else(|| {
            OcrError::InvalidModelFormat(format!("missing tensor {name:?} in safetensors file"))
        })?;
        let count = info
            .element_count()
            .filter(|&n| n <= max_elements)
            .ok_or(OcrError::LimitExceeded("tensor element limit"))?;
        let raw = self.raw_bytes(name).ok_or_else(|| {
            OcrError::InvalidModelFormat(format!("tensor {name:?} bytes out of bounds"))
        })?;

        let mut values = Vec::with_capacity(count);
        match info.dtype {
            TensorDType::F32 => {
                for chunk in raw.as_chunks::<4>().0 {
                    values.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
            TensorDType::F16 => {
                for chunk in raw.as_chunks::<2>().0 {
                    values.push(f16_to_f32(u16::from_le_bytes([chunk[0], chunk[1]])));
                }
            }
            TensorDType::BF16 => {
                for chunk in raw.as_chunks::<2>().0 {
                    values.push(bf16_to_f32(u16::from_le_bytes([chunk[0], chunk[1]])));
                }
            }
            TensorDType::F64 => {
                for chunk in raw.as_chunks::<8>().0 {
                    let v = f64::from_le_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6],
                        chunk[7],
                    ]);
                    values.push(v as f32);
                }
            }
            TensorDType::I32 => {
                for chunk in raw.as_chunks::<4>().0 {
                    values
                        .push(i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f32);
                }
            }
            TensorDType::I64 => {
                for chunk in raw.as_chunks::<8>().0 {
                    let v = i64::from_le_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6],
                        chunk[7],
                    ]);
                    values.push(v as f32);
                }
            }
            TensorDType::U8 => {
                values.extend(raw.iter().map(|&b| f32::from(b)));
            }
        }
        Ok((info.shape.clone(), values))
    }
}

/// One tensor entry to serialize into a `Safetensors` archive.
#[derive(Debug, Clone)]
pub struct SafetensorsEntry<'a> {
    /// Tensor name.
    pub name: &'a str,
    /// Element storage type.
    pub dtype: TensorDType,
    /// Dimension sizes.
    pub shape: &'a [usize],
    /// Contiguous little-endian payload bytes matching `shape` and `dtype`.
    pub bytes: &'a [u8],
}

/// Serializes tensors and optional string metadata into the standard `Safetensors` binary format.
///
/// # Errors
///
/// Returns [`OcrError::InvalidModelFormat`] if a tensor's byte length does not match its shape
/// and dtype.
pub fn serialize_safetensors(
    entries: &[SafetensorsEntry<'_>],
    metadata: &BTreeMap<String, String>,
) -> Result<Vec<u8>, OcrError> {
    let mut header = serde_json::Map::new();
    if !metadata.is_empty() {
        let mut meta_map = serde_json::Map::new();
        for (k, v) in metadata {
            meta_map.insert(k.clone(), Value::String(v.clone()));
        }
        header.insert("__metadata__".to_owned(), Value::Object(meta_map));
    }

    let mut payload = Vec::new();
    for entry in entries {
        let count = entry
            .shape
            .iter()
            .try_fold(1_usize, |acc, &d| acc.checked_mul(d))
            .ok_or_else(|| {
                OcrError::InvalidModelFormat(format!("tensor {:?} shape overflow", entry.name))
            })?;
        let expected = count.checked_mul(entry.dtype.byte_size()).ok_or_else(|| {
            OcrError::InvalidModelFormat(format!("tensor {:?} byte size overflow", entry.name))
        })?;
        if entry.bytes.len() != expected {
            return Err(OcrError::InvalidModelFormat(format!(
                "tensor {:?} payload length {} != expected {expected}",
                entry.name,
                entry.bytes.len()
            )));
        }
        let start = payload.len();
        payload.extend_from_slice(entry.bytes);
        let end = payload.len();

        let mut obj = serde_json::Map::new();
        obj.insert(
            "dtype".to_owned(),
            Value::String(entry.dtype.tag().to_owned()),
        );
        obj.insert(
            "shape".to_owned(),
            Value::Array(entry.shape.iter().map(|&d| Value::from(d as u64)).collect()),
        );
        obj.insert(
            "data_offsets".to_owned(),
            Value::Array(vec![Value::from(start as u64), Value::from(end as u64)]),
        );
        header.insert(entry.name.to_owned(), Value::Object(obj));
    }

    let header_bytes = serde_json::to_vec(&Value::Object(header)).map_err(|err| {
        OcrError::InvalidModelFormat(format!("failed to encode safetensors header: {err}"))
    })?;
    let mut out = Vec::with_capacity(8 + header_bytes.len() + payload.len());
    out.extend_from_slice(&(header_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&header_bytes);
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Converts an IEEE 754 binary16 (`F16`) bit pattern to `f32`.
#[must_use]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from((bits >> 15) & 1);
    let exp = u32::from((bits >> 10) & 0x1F);
    let frac = u32::from(bits & 0x03FF);

    let out_bits = if exp == 0 {
        if frac == 0 {
            sign << 31
        } else {
            let mut m = frac;
            let mut e = 113_u32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            (sign << 31) | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        if frac == 0 {
            (sign << 31) | 0x7F80_0000
        } else {
            (sign << 31) | 0x7FC0_0000 | (frac << 13)
        }
    } else {
        (sign << 31) | ((exp + 112) << 23) | (frac << 13)
    };
    f32::from_bits(out_bits)
}

/// Converts a `bfloat16` (`BF16`) bit pattern to `f32`.
#[must_use]
pub const fn bf16_to_f32(bits: u16) -> f32 {
    f32::from_bits((bits as u32) << 16)
}

/// Computes lowercase hexadecimal SHA-256 of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256(data);
    let mut hex = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 0x0F)]));
    }
    hex
}

/// Verifies that `data` matches `expected_hex` (case-insensitive 64-character SHA-256 hex digest).
///
/// # Errors
///
/// Returns [`OcrError::ChecksumMismatch`] when the computed digest does not match `expected_hex`.
pub fn verify_sha256(data: &[u8], expected_hex: &str, asset_name: &str) -> Result<(), OcrError> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = sha256_hex(data);
    if expected.len() != 64 || expected != actual {
        return Err(OcrError::ChecksumMismatch {
            path: asset_name.to_owned(),
            expected,
            actual,
        });
    }
    Ok(())
}

/// Activation function kind referenced by a [`LayerSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ActivationKind {
    /// Rectified linear unit (`max(0, x)`).
    Relu,
    /// Sigmoid linear unit (`x * sigmoid(x)`).
    Silu,
    /// `MobileNetV3` hard-swish (`x * clamp(x + 3, 0, 6) / 6`).
    HardSwish,
    /// Gaussian error linear unit (`GELU`).
    Gelu,
    /// Logistic sigmoid (`1 / (1 + exp(-x))`).
    Sigmoid,
    /// Hyperbolic tangent.
    Tanh,
}

impl ActivationKind {
    fn from_name(name: &str) -> Result<Self, OcrError> {
        match name.to_ascii_lowercase().as_str() {
            "relu" => Ok(Self::Relu),
            "silu" | "swish" => Ok(Self::Silu),
            "hardswish" | "hard_swish" | "hswish" => Ok(Self::HardSwish),
            "gelu" => Ok(Self::Gelu),
            "sigmoid" => Ok(Self::Sigmoid),
            "tanh" => Ok(Self::Tanh),
            other => Err(OcrError::InvalidModelFormat(format!(
                "unknown activation {other:?}"
            ))),
        }
    }
}

/// One layer in a declarative OCR detector or recognizer graph.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum LayerSpec {
    /// 2D convolution (`[N, C_in, H, W] -> [N, C_out, H_out, W_out]`).
    Conv2d {
        /// Weight tensor name (`[C_out, C_in / groups, kH, kW]`).
        weight: String,
        /// Optional bias tensor name (`[C_out]`).
        bias: Option<String>,
        /// Vertical and horizontal stride `(sh, sw)`.
        stride: (usize, usize),
        /// Vertical and horizontal zero-padding `(ph, pw)`.
        padding: (usize, usize),
        /// Vertical and horizontal dilation `(dh, dw)`.
        dilation: (usize, usize),
        /// Number of convolution groups (`1` for standard, `C_in` for depthwise).
        groups: usize,
    },
    /// 2D batch normalization in inference mode.
    BatchNorm2d {
        /// Scale tensor (`gamma`, `[C]`).
        weight: String,
        /// Shift tensor (`beta`, `[C]`).
        bias: String,
        /// Running mean tensor (`[C]`).
        running_mean: String,
        /// Running variance tensor (`[C]`).
        running_var: String,
        /// Numerical stability constant.
        eps: f32,
    },
    /// Layer normalization over the last dimension.
    LayerNorm {
        /// Scale tensor (`gamma`, `[D]`).
        weight: String,
        /// Shift tensor (`beta`, `[D]`).
        bias: String,
        /// Numerical stability constant.
        eps: f32,
    },
    /// Elementwise nonlinearity.
    Activation(ActivationKind),
    /// 2D max pooling.
    MaxPool2d {
        /// Window height and width `(kh, kw)`.
        kernel: (usize, usize),
        /// Vertical and horizontal stride `(sh, sw)`.
        stride: (usize, usize),
        /// Vertical and horizontal padding `(ph, pw)`.
        padding: (usize, usize),
    },
    /// 2D average pooling.
    AvgPool2d {
        /// Window height and width `(kh, kw)`.
        kernel: (usize, usize),
        /// Vertical and horizontal stride `(sh, sw)`.
        stride: (usize, usize),
        /// Vertical and horizontal padding `(ph, pw)`.
        padding: (usize, usize),
    },
    /// Adaptive 2D average pooling to fixed `(out_h, out_w)`.
    AdaptiveAvgPool2d {
        /// Target output height and width `(out_h, out_w)`.
        output_size: (usize, usize),
    },
    /// Bilinear spatial resize (factor or fixed size).
    BilinearResize {
        /// Target output height (when `Some`, overrides `scale_y`).
        out_height: Option<usize>,
        /// Target output width (when `Some`, overrides `scale_x`).
        out_width: Option<usize>,
        /// Vertical scale multiplier when `out_height` is `None`.
        scale_y: f32,
        /// Horizontal scale multiplier when `out_width` is `None`.
        scale_x: f32,
    },
    /// Collapses a `[1, C, H, W]` feature map into a `[W, C * H]` sequence for CRNN / SVTR heads.
    FlattenToSequence,
    /// Fully connected linear projection on the last axis.
    Linear {
        /// Weight tensor (`[Out, In]`).
        weight: String,
        /// Optional bias tensor (`[Out]`).
        bias: Option<String>,
    },
    /// Bidirectional LSTM over `[T, In] -> [T, 2 * Hidden]`.
    BiLstm {
        /// Forward input-to-hidden weights (`[4 * H, In]`).
        weight_ih_fwd: String,
        /// Forward hidden-to-hidden weights (`[4 * H, H]`).
        weight_hh_fwd: String,
        /// Optional forward input bias (`[4 * H]`).
        bias_ih_fwd: Option<String>,
        /// Optional forward hidden bias (`[4 * H]`).
        bias_hh_fwd: Option<String>,
        /// Backward input-to-hidden weights (`[4 * H, In]`).
        weight_ih_bwd: String,
        /// Backward hidden-to-hidden weights (`[4 * H, H]`).
        weight_hh_bwd: String,
        /// Optional backward input bias (`[4 * H]`).
        bias_ih_bwd: Option<String>,
        /// Optional backward hidden bias (`[4 * H]`).
        bias_hh_bwd: Option<String>,
    },
    /// Multi-head self-attention over `[T, D] -> [T, D]`.
    MultiHeadAttention {
        /// Number of attention heads (must divide `D`).
        num_heads: usize,
        /// Query projection weight (`[D, D]`).
        w_q: String,
        /// Key projection weight (`[D, D]`).
        w_k: String,
        /// Value projection weight (`[D, D]`).
        w_v: String,
        /// Output projection weight (`[D, D]`).
        w_o: String,
        /// Optional query bias (`[D]`).
        b_q: Option<String>,
        /// Optional key bias (`[D]`).
        b_k: Option<String>,
        /// Optional value bias (`[D]`).
        b_v: Option<String>,
        /// Optional output bias (`[D]`).
        b_o: Option<String>,
    },
    /// Residual block adding the input tensor to the output of `branch`.
    Residual {
        /// Sub-layers executed on the residual branch.
        branch: Vec<Self>,
    },
}

/// Manifest section describing either a detector or a recognizer neural network.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelPartManifest {
    /// Relative path to the `Safetensors` weights file inside the model source.
    pub weights_file: String,
    /// Optional expected lowercase SHA-256 hex digest of `weights_file`.
    pub sha256: Option<String>,
    /// Expected input image height in pixels.
    pub input_height: u32,
    /// Optional fixed input image width (when `None`, width scales proportionally with aspect).
    pub input_width: Option<u32>,
    /// Number of input channels (`1` for grayscale, `3` for RGB).
    pub input_channels: usize,
    /// Per-channel normalization mean applied after scaling pixels to `[0, 1]`.
    pub mean: [f32; 3],
    /// Per-channel normalization standard deviation.
    pub std: [f32; 3],
    /// Probability threshold for `DBNet` detector binarization (ignored for recognizers).
    pub det_threshold: f32,
    /// Unclip ratio expanding detected text boxes outward (`DBNet` postprocessing).
    pub det_unclip_ratio: f32,
    /// CTC vocabulary tokens (index `blank_index` represents the CTC blank).
    pub alphabet: Vec<String>,
    /// Index of the CTC blank symbol within logits.
    pub blank_index: usize,
    /// Ordered layers executed sequentially.
    pub layers: Vec<LayerSpec>,
}

/// Architecture manifest describing an installed OCR model bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelManifest {
    /// Manifest format version (must equal [`SUPPORTED_MANIFEST_VERSION`]).
    pub schema_version: u32,
    /// Human-readable model identifier (for example `"ppocr-v4-latin"`).
    pub name: String,
    /// License identifier (SPDX, e.g. `"Apache-2.0"` or `"MIT"`).
    pub license: String,
    /// Supported language or script tags (e.g. `["eng", "deu", "latin"]`).
    pub languages: Vec<String>,
    /// Optional `DBNet`-style text detector network; when `None`, layout segmentation finds lines.
    pub detector: Option<ModelPartManifest>,
    /// Sequence text recognizer network (`CRNN` / `SVTR` / `ViT-CTC`).
    pub recognizer: ModelPartManifest,
}

impl ModelManifest {
    /// Parses a [`ModelManifest`] from UTF-8 JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidModelFormat`] if required fields are missing or malformed.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, OcrError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(OcrError::LimitExceeded("model manifest size"));
        }
        let root: Value = serde_json::from_slice(bytes)
            .map_err(|err| OcrError::InvalidModelFormat(format!("invalid manifest JSON: {err}")))?;
        let obj = root.as_object().ok_or_else(|| {
            OcrError::InvalidModelFormat("manifest root must be a JSON object".into())
        })?;
        let schema_version = obj
            .get("schema_version")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(SUPPORTED_MANIFEST_VERSION);
        if schema_version != SUPPORTED_MANIFEST_VERSION {
            return Err(OcrError::InvalidModelFormat(format!(
                "unsupported manifest schema_version {schema_version}"
            )));
        }
        let name = req_str(obj, "name")?;
        let license = obj
            .get("license")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let languages = obj
            .get("languages")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let detector = match obj.get("detector") {
            Some(Value::Null) | None => None,
            Some(val) => Some(parse_part_manifest(val, "detector")?),
        };
        let recognizer_val = obj.get("recognizer").ok_or_else(|| {
            OcrError::InvalidModelFormat("manifest missing required 'recognizer' section".into())
        })?;
        let recognizer = parse_part_manifest(recognizer_val, "recognizer")?;
        Ok(Self {
            schema_version,
            name,
            license,
            languages,
            detector,
            recognizer,
        })
    }
}

fn req_str(obj: &serde_json::Map<String, Value>, field: &str) -> Result<String, OcrError> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| OcrError::InvalidModelFormat(format!("missing string field {field:?}")))
}

fn opt_str(obj: &serde_json::Map<String, Value>, field: &str) -> Option<String> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_pair(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    default: (usize, usize),
) -> Result<(usize, usize), OcrError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            let v = n
                .as_u64()
                .and_then(|x| usize::try_from(x).ok())
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!("field {field:?} must be an integer"))
                })?;
            Ok((v, v))
        }
        Some(Value::Array(arr)) if arr.len() == 2 => {
            let a = arr[0]
                .as_u64()
                .and_then(|x| usize::try_from(x).ok())
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!("field {field:?}[0] must be integer"))
                })?;
            let b = arr[1]
                .as_u64()
                .and_then(|x| usize::try_from(x).ok())
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(format!("field {field:?}[1] must be integer"))
                })?;
            Ok((a, b))
        }
        _ => Err(OcrError::InvalidModelFormat(format!(
            "field {field:?} must be an integer or 2-element array"
        ))),
    }
}

fn parse_f32_triple(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    default: [f32; 3],
) -> [f32; 3] {
    let Some(arr) = obj.get(field).and_then(Value::as_array) else {
        return default;
    };
    if arr.len() == 1 {
        let v = arr[0].as_f64().unwrap_or(f64::from(default[0])) as f32;
        return [v, v, v];
    }
    if arr.len() >= 3 {
        return [
            arr[0].as_f64().unwrap_or(f64::from(default[0])) as f32,
            arr[1].as_f64().unwrap_or(f64::from(default[1])) as f32,
            arr[2].as_f64().unwrap_or(f64::from(default[2])) as f32,
        ];
    }
    default
}

fn parse_part_manifest(val: &Value, section: &str) -> Result<ModelPartManifest, OcrError> {
    let obj = val.as_object().ok_or_else(|| {
        OcrError::InvalidModelFormat(format!("{section} section must be an object"))
    })?;
    let weights_file = req_str(obj, "weights_file")?;
    let sha256 = opt_str(obj, "sha256");
    let input_height = obj
        .get("input_height")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(32);
    let input_width = obj
        .get("input_width")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0);
    let input_channels = obj
        .get("input_channels")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&c| c == 1 || c == 3)
        .unwrap_or(1);
    let mean = parse_f32_triple(obj, "mean", [0.5, 0.5, 0.5]);
    let std = parse_f32_triple(obj, "std", [0.5, 0.5, 0.5]);
    let det_threshold = obj
        .get("det_threshold")
        .and_then(Value::as_f64)
        .map_or(0.3, |v| (v as f32).clamp(0.01, 0.99));
    let det_unclip_ratio = obj
        .get("det_unclip_ratio")
        .and_then(Value::as_f64)
        .map_or(1.5, |v| (v as f32).clamp(1.0, 4.0));
    let alphabet = obj
        .get("alphabet")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let blank_index = obj
        .get("blank_index")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let layers_arr = obj.get("layers").and_then(Value::as_array).ok_or_else(|| {
        OcrError::InvalidModelFormat(format!("{section} section missing 'layers' array"))
    })?;
    let mut layers = Vec::with_capacity(layers_arr.len());
    for layer_val in layers_arr {
        layers.push(parse_layer_spec(layer_val, 0)?);
    }
    Ok(ModelPartManifest {
        weights_file,
        sha256,
        input_height,
        input_width,
        input_channels,
        mean,
        std,
        det_threshold,
        det_unclip_ratio,
        alphabet,
        blank_index,
        layers,
    })
}

fn parse_layer_spec(val: &Value, depth: usize) -> Result<LayerSpec, OcrError> {
    if depth > 16 {
        return Err(OcrError::LimitExceeded("model layer nesting depth"));
    }
    let obj = val
        .as_object()
        .ok_or_else(|| OcrError::InvalidModelFormat("layer entry must be a JSON object".into()))?;
    let kind = req_str(obj, "type")?;
    match kind.to_ascii_lowercase().as_str() {
        "conv2d" => Ok(LayerSpec::Conv2d {
            weight: req_str(obj, "weight")?,
            bias: opt_str(obj, "bias"),
            stride: parse_pair(obj, "stride", (1, 1))?,
            padding: parse_pair(obj, "padding", (0, 0))?,
            dilation: parse_pair(obj, "dilation", (1, 1))?,
            groups: obj
                .get("groups")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&g| g > 0)
                .unwrap_or(1),
        }),
        "batchnorm2d" | "batch_norm_2d" => Ok(LayerSpec::BatchNorm2d {
            weight: req_str(obj, "weight")?,
            bias: req_str(obj, "bias")?,
            running_mean: req_str(obj, "running_mean")?,
            running_var: req_str(obj, "running_var")?,
            eps: obj
                .get("eps")
                .and_then(Value::as_f64)
                .map_or(1e-5, |v| v as f32),
        }),
        "layernorm" | "layer_norm" => Ok(LayerSpec::LayerNorm {
            weight: req_str(obj, "weight")?,
            bias: req_str(obj, "bias")?,
            eps: obj
                .get("eps")
                .and_then(Value::as_f64)
                .map_or(1e-5, |v| v as f32),
        }),
        "activation" => {
            let name = req_str(obj, "kind")?;
            Ok(LayerSpec::Activation(ActivationKind::from_name(&name)?))
        }
        "relu" | "silu" | "hardswish" | "hard_swish" | "gelu" | "sigmoid" | "tanh" => {
            Ok(LayerSpec::Activation(ActivationKind::from_name(&kind)?))
        }
        "maxpool2d" | "max_pool_2d" => {
            let kernel = parse_pair(obj, "kernel", (2, 2))?;
            let stride = parse_pair(obj, "stride", kernel)?;
            let padding = parse_pair(obj, "padding", (0, 0))?;
            Ok(LayerSpec::MaxPool2d {
                kernel,
                stride,
                padding,
            })
        }
        "avgpool2d" | "avg_pool_2d" => {
            let kernel = parse_pair(obj, "kernel", (2, 2))?;
            let stride = parse_pair(obj, "stride", kernel)?;
            let padding = parse_pair(obj, "padding", (0, 0))?;
            Ok(LayerSpec::AvgPool2d {
                kernel,
                stride,
                padding,
            })
        }
        "adaptiveavgpool2d" | "adaptive_avg_pool_2d" => Ok(LayerSpec::AdaptiveAvgPool2d {
            output_size: parse_pair(obj, "output_size", (1, 1))?,
        }),
        "bilinearresize" | "bilinear_resize" => Ok(LayerSpec::BilinearResize {
            out_height: obj
                .get("out_height")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok()),
            out_width: obj
                .get("out_width")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok()),
            scale_y: obj
                .get("scale_y")
                .and_then(Value::as_f64)
                .map_or(1.0, |v| v as f32),
            scale_x: obj
                .get("scale_x")
                .and_then(Value::as_f64)
                .map_or(1.0, |v| v as f32),
        }),
        "flattentosequence" | "flatten_to_sequence" => Ok(LayerSpec::FlattenToSequence),
        "linear" => Ok(LayerSpec::Linear {
            weight: req_str(obj, "weight")?,
            bias: opt_str(obj, "bias"),
        }),
        "bilstm" | "bi_lstm" => Ok(LayerSpec::BiLstm {
            weight_ih_fwd: req_str(obj, "weight_ih_fwd")?,
            weight_hh_fwd: req_str(obj, "weight_hh_fwd")?,
            bias_ih_fwd: opt_str(obj, "bias_ih_fwd"),
            bias_hh_fwd: opt_str(obj, "bias_hh_fwd"),
            weight_ih_bwd: req_str(obj, "weight_ih_bwd")?,
            weight_hh_bwd: req_str(obj, "weight_hh_bwd")?,
            bias_ih_bwd: opt_str(obj, "bias_ih_bwd"),
            bias_hh_bwd: opt_str(obj, "bias_hh_bwd"),
        }),
        "multiheadattention" | "multi_head_attention" => Ok(LayerSpec::MultiHeadAttention {
            num_heads: obj
                .get("num_heads")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&h| h > 0)
                .ok_or_else(|| {
                    OcrError::InvalidModelFormat(
                        "multi_head_attention requires positive integer num_heads".into(),
                    )
                })?,
            w_q: req_str(obj, "w_q")?,
            w_k: req_str(obj, "w_k")?,
            w_v: req_str(obj, "w_v")?,
            w_o: req_str(obj, "w_o")?,
            b_q: opt_str(obj, "b_q"),
            b_k: opt_str(obj, "b_k"),
            b_v: opt_str(obj, "b_v"),
            b_o: opt_str(obj, "b_o"),
        }),
        "residual" => {
            let branch_arr = obj.get("branch").and_then(Value::as_array).ok_or_else(|| {
                OcrError::InvalidModelFormat("residual layer missing 'branch' array".into())
            })?;
            let mut branch = Vec::with_capacity(branch_arr.len());
            for child in branch_arr {
                branch.push(parse_layer_spec(child, depth + 1)?);
            }
            Ok(LayerSpec::Residual { branch })
        }
        other => Err(OcrError::InvalidModelFormat(format!(
            "unsupported layer type {other:?}"
        ))),
    }
}

/// Validates that a model asset path is strictly relative and free of directory traversal.
fn validate_relative_asset(relative_path: &str) -> Result<PathBuf, OcrError> {
    if relative_path.is_empty() || relative_path.contains('\0') {
        return Err(OcrError::InvalidModelFormat(
            "empty or NUL asset path in model manifest".into(),
        ));
    }
    let path = Path::new(relative_path);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(OcrError::InvalidModelFormat(format!(
                    "model asset path {relative_path:?} escapes model root"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(OcrError::InvalidModelFormat(format!(
            "invalid model asset path {relative_path:?}"
        )));
    }
    Ok(clean)
}

/// Local read-only storage backend supplying OCR manifest and `Safetensors` files.
///
/// Implementations must never perform network downloads.
pub trait ModelSource: Send + Sync {
    /// Reads `relative_path` if present, refusing files larger than `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::LimitExceeded`] if the asset exceeds `max_bytes`,
    /// [`OcrError::InvalidModelFormat`] on invalid relative paths, or [`OcrError::Io`] on I/O errors.
    fn read_asset(
        &self,
        relative_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, OcrError>;

    /// Returns a human-readable location label for diagnostics and [`OcrError::ModelNotInstalled`].
    fn location(&self) -> PathBuf;
}

impl fmt::Debug for dyn ModelSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ModelSource")
            .field(&self.location())
            .finish()
    }
}

/// Reads OCR model assets from a local filesystem directory.
#[derive(Debug, Clone)]
pub struct DirectoryModelSource {
    root: PathBuf,
}

impl DirectoryModelSource {
    /// Creates a model source backed by local directory `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Returns the root directory path.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl ModelSource for DirectoryModelSource {
    fn read_asset(
        &self,
        relative_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, OcrError> {
        let rel = validate_relative_asset(relative_path)?;
        let full = self.root.join(rel);
        let file = match File::open(&full) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(OcrError::Io(err)),
        };
        if let Ok(meta) = file.metadata()
            && meta.len() > max_bytes as u64
        {
            return Err(OcrError::LimitExceeded("model file size"));
        }
        let mut buf = Vec::new();
        let mut limited = file.take((max_bytes as u64).saturating_add(1));
        limited.read_to_end(&mut buf)?;
        if buf.len() > max_bytes {
            return Err(OcrError::LimitExceeded("model file size"));
        }
        Ok(Some(buf))
    }

    fn location(&self) -> PathBuf {
        self.root.clone()
    }
}

/// In-memory OCR model source for embedded weights and unit tests.
#[derive(Debug, Clone, Default)]
pub struct MemoryModelSource {
    label: String,
    assets: BTreeMap<String, Arc<[u8]>>,
}

impl MemoryModelSource {
    /// Creates an empty in-memory model source with a descriptive `label`.
    #[must_use]
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            assets: BTreeMap::new(),
        }
    }

    /// Inserts a named asset (using forward-slash relative paths such as `"eng/manifest.json"`).
    pub fn insert(&mut self, relative_path: impl Into<String>, bytes: impl Into<Arc<[u8]>>) {
        let normalized = relative_path.into().replace('\\', "/");
        self.assets.insert(normalized, bytes.into());
    }
}

impl ModelSource for MemoryModelSource {
    fn read_asset(
        &self,
        relative_path: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, OcrError> {
        let rel = validate_relative_asset(relative_path)?;
        let key = rel.to_string_lossy().replace('\\', "/");
        let Some(bytes) = self.assets.get(&key) else {
            return Ok(None);
        };
        if bytes.len() > max_bytes {
            return Err(OcrError::LimitExceeded("model file size"));
        }
        Ok(Some(bytes.as_ref().to_vec()))
    }

    fn location(&self) -> PathBuf {
        PathBuf::from(format!("memory://{}", self.label))
    }
}

/// Verified loaded OCR model bundle ready for inference.
#[derive(Debug, Clone)]
pub struct LoadedModelBundle {
    /// Parsed architecture manifest.
    pub manifest: ModelManifest,
    /// Verified `Safetensors` weights for the optional text detector.
    pub detector_weights: Option<SafetensorsFile>,
    /// Verified `Safetensors` weights for the sequence recognizer.
    pub recognizer_weights: SafetensorsFile,
}

/// Policy controlling whether SHA-256 checksums in model manifests are required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChecksumPolicy {
    /// Verify `sha256` whenever present in the manifest; allow omitted digests.
    #[default]
    VerifyIfPresent,
    /// Require every weights file in the manifest to declare and match a valid `sha256` digest.
    RequireAll,
}

/// Ordered registry of local [`ModelSource`]s searched for OCR models.
#[derive(Debug, Clone, Default)]
pub struct ModelStore {
    sources: Vec<Arc<dyn ModelSource>>,
    checksum_policy: ChecksumPolicy,
}

impl ModelStore {
    /// Creates an empty model store with no search directories.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a store pre-populated with standard local search paths (`RUPDF_OCR_DATA` env var
    /// if set, plus a local `./ocr-models` fallback). Never performs network I/O.
    #[must_use]
    pub fn with_default_paths() -> Self {
        let mut store = Self::new();
        if let Some(env_dir) = std::env::var_os("RUPDF_OCR_DATA")
            && !env_dir.is_empty()
        {
            store.add_directory(PathBuf::from(env_dir));
        }
        store.add_directory(PathBuf::from("ocr-models"));
        store
    }

    /// Configures how SHA-256 digests in manifests are checked.
    #[must_use]
    pub const fn with_checksum_policy(mut self, policy: ChecksumPolicy) -> Self {
        self.checksum_policy = policy;
        self
    }

    /// Appends a local directory to the model search list.
    pub fn add_directory(&mut self, dir: impl Into<PathBuf>) {
        self.sources.push(Arc::new(DirectoryModelSource::new(dir)));
    }

    /// Appends a custom [`ModelSource`] to the search list.
    pub fn add_source(&mut self, source: Arc<dyn ModelSource>) {
        self.sources.push(source);
    }

    /// Returns all configured local search locations in priority order.
    #[must_use]
    pub fn search_paths(&self) -> Vec<PathBuf> {
        self.sources.iter().map(|s| s.location()).collect()
    }

    /// Loads and verifies the model bundle matching `language`.
    ///
    /// Searches for `<canonical>.manifest.json`, `<canonical>/manifest.json`, and script-family
    /// fallbacks (`<script>.manifest.json`, `<script>/manifest.json`) across all configured local
    /// sources.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::ModelNotInstalled`] when no local source provides a matching manifest,
    /// [`OcrError::ChecksumMismatch`] if a `Safetensors` file fails SHA-256 verification, or
    /// [`OcrError::InvalidModelFormat`] if the manifest or weights are corrupt.
    pub fn load_bundle(
        &self,
        language: &LanguageSpec,
        limits: &Limits,
    ) -> Result<LoadedModelBundle, OcrError> {
        let mut bundles = self.load_bundles(language, limits)?;
        if !bundles.is_empty() {
            return Ok(bundles.swap_remove(0).1);
        }
        Err(OcrError::ModelNotInstalled {
            language: language.canonical_string(),
            search_paths: self.search_paths(),
        })
    }

    /// Loads and verifies all model bundles needed to evaluate `language` (such as `eng+deu`).
    ///
    /// If a combined multi-language bundle explicitly covering every requested language exists,
    /// returns that single bundle; otherwise loads an individual bundle for each language in
    /// `language.languages()`, returning [`OcrError::ModelNotInstalled`] naming any missing
    /// language rather than silently dropping it.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::ModelNotInstalled`] if any requested language lacks an installed bundle,
    /// [`OcrError::ChecksumMismatch`] on SHA-256 mismatch, or [`OcrError::InvalidModelFormat`] on
    /// corrupt manifests or weights.
    pub fn load_bundles(
        &self,
        language: &LanguageSpec,
        limits: &Limits,
    ) -> Result<Vec<(crate::lang::LanguageCode, LoadedModelBundle)>, OcrError> {
        let langs = language.languages();
        if langs.len() <= 1 {
            let primary = language.primary();
            let single = self.load_single_language_bundle(primary, limits)?;
            return Ok(vec![(primary.clone(), single)]);
        }

        let max_weights = limits.max_decoded_stream.max(64 * 1024 * 1024);
        let combined = language.canonical_string();
        let combined_candidates = [
            (format!("{combined}.manifest.json"), String::new()),
            (format!("{combined}/manifest.json"), format!("{combined}/")),
            ("manifest.json".to_owned(), String::new()),
        ];

        for source in &self.sources {
            for (manifest_path, prefix) in &combined_candidates {
                let Some(manifest_bytes) = source.read_asset(manifest_path, MAX_MANIFEST_BYTES)?
                else {
                    continue;
                };
                let manifest = ModelManifest::from_json_bytes(&manifest_bytes)?;
                if !manifest_supports_all_languages(&manifest, language) {
                    continue;
                }
                let bundle =
                    self.instantiate_bundle(source.as_ref(), prefix, manifest, max_weights)?;
                return Ok(vec![(language.primary().clone(), bundle)]);
            }
        }

        let mut loaded = Vec::with_capacity(langs.len());
        for lang_code in langs {
            let bundle = self.load_single_language_bundle(lang_code, limits)?;
            loaded.push((lang_code.clone(), bundle));
        }
        Ok(loaded)
    }

    fn load_single_language_bundle(
        &self,
        lang: &crate::lang::LanguageCode,
        limits: &Limits,
    ) -> Result<LoadedModelBundle, OcrError> {
        let candidates = single_language_manifest_candidates(lang);
        let max_weights = limits.max_decoded_stream.max(64 * 1024 * 1024);

        for source in &self.sources {
            for (manifest_path, prefix, check_lang) in &candidates {
                let Some(manifest_bytes) = source.read_asset(manifest_path, MAX_MANIFEST_BYTES)?
                else {
                    continue;
                };
                let manifest = ModelManifest::from_json_bytes(&manifest_bytes)?;
                if *check_lang && !manifest_supports_single_language(&manifest, lang) {
                    continue;
                }
                return self.instantiate_bundle(source.as_ref(), prefix, manifest, max_weights);
            }
        }

        Err(OcrError::ModelNotInstalled {
            language: lang.canonical().to_owned(),
            search_paths: self.search_paths(),
        })
    }

    fn instantiate_bundle(
        &self,
        source: &dyn ModelSource,
        prefix: &str,
        manifest: ModelManifest,
        max_weights: usize,
    ) -> Result<LoadedModelBundle, OcrError> {
        let detector_weights = match &manifest.detector {
            Some(det) => Some(load_part_weights(
                source,
                prefix,
                det,
                max_weights,
                self.checksum_policy,
            )?),
            None => None,
        };
        let recognizer_weights = load_part_weights(
            source,
            prefix,
            &manifest.recognizer,
            max_weights,
            self.checksum_policy,
        )?;
        Ok(LoadedModelBundle {
            manifest,
            detector_weights,
            recognizer_weights,
        })
    }
}

fn single_language_manifest_candidates(
    lang: &crate::lang::LanguageCode,
) -> Vec<(String, String, bool)> {
    let code = lang.canonical();
    let family = lang.script().model_family();
    let mut out = vec![
        (format!("{code}.manifest.json"), String::new(), false),
        (format!("{code}/manifest.json"), format!("{code}/"), false),
    ];
    if family != code {
        out.push((format!("{family}.manifest.json"), String::new(), true));
        out.push((
            format!("{family}/manifest.json"),
            format!("{family}/"),
            true,
        ));
    }
    out.push(("manifest.json".to_owned(), String::new(), true));
    out
}

fn manifest_supports_single_language(
    manifest: &ModelManifest,
    req_lang: &crate::lang::LanguageCode,
) -> bool {
    if manifest.languages.is_empty() {
        return true;
    }
    let canonical = req_lang.canonical();
    let bcp47 = req_lang.bcp47();
    let family = req_lang.script().model_family();
    manifest.languages.iter().any(|entry| {
        entry.eq_ignore_ascii_case(canonical)
            || entry.eq_ignore_ascii_case(bcp47)
            || entry.eq_ignore_ascii_case(family)
            || LanguageSpec::parse(entry).is_ok_and(|parsed| {
                parsed
                    .languages()
                    .iter()
                    .any(|p| p.canonical() == canonical)
            })
    })
}

fn manifest_supports_all_languages(manifest: &ModelManifest, language: &LanguageSpec) -> bool {
    if manifest.languages.is_empty() {
        return true;
    }
    language
        .languages()
        .iter()
        .all(|req| manifest_supports_single_language(manifest, req))
}

fn load_part_weights(
    source: &dyn ModelSource,
    prefix: &str,
    part: &ModelPartManifest,
    max_bytes: usize,
    policy: ChecksumPolicy,
) -> Result<SafetensorsFile, OcrError> {
    let rel_path = if prefix.is_empty() {
        part.weights_file.clone()
    } else {
        format!("{prefix}{}", part.weights_file)
    };
    let bytes = source
        .read_asset(&rel_path, max_bytes)?
        .or(if !prefix.is_empty() {
            source.read_asset(&part.weights_file, max_bytes)?
        } else {
            None
        })
        .ok_or_else(|| {
            OcrError::InvalidModelFormat(format!(
                "weights file {rel_path:?} referenced by manifest was not found"
            ))
        })?;

    match (&part.sha256, policy) {
        (Some(expected), _) => verify_sha256(&bytes, expected, &rel_path)?,
        (None, ChecksumPolicy::RequireAll) => {
            return Err(OcrError::InvalidModelFormat(format!(
                "weights file {rel_path:?} is missing required sha256 digest"
            )));
        }
        (None, ChecksumPolicy::VerifyIfPresent) => {}
    }
    SafetensorsFile::parse(Arc::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safetensors_round_trip_f32_f16_bf16() {
        let f32_vals: [f32; 4] = [1.5, -2.25, 0.0, 42.0];
        let f32_bytes: Vec<u8> = f32_vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        // F16: 1.0 = 0x3C00, -2.0 = 0xC000, 0.5 = 0x3800, smallest subnormal 2^-24 = 0x0001.
        let f16_bits: [u16; 4] = [0x3C00, 0xC000, 0x3800, 0x0001];
        let f16_bytes: Vec<u8> = f16_bits.iter().flat_map(|v| v.to_le_bytes()).collect();
        // BF16: 1.0 = 0x3F80, -3.5 = 0xC060.
        let bf16_bits: [u16; 2] = [0x3F80, 0xC060];
        let bf16_bytes: Vec<u8> = bf16_bits.iter().flat_map(|v| v.to_le_bytes()).collect();

        let mut meta = BTreeMap::new();
        meta.insert("format".to_owned(), "rupdf-ocr-test".to_owned());

        let blob = serialize_safetensors(
            &[
                SafetensorsEntry {
                    name: "w32",
                    dtype: TensorDType::F32,
                    shape: &[2, 2],
                    bytes: &f32_bytes,
                },
                SafetensorsEntry {
                    name: "w16",
                    dtype: TensorDType::F16,
                    shape: &[4],
                    bytes: &f16_bytes,
                },
                SafetensorsEntry {
                    name: "wbf16",
                    dtype: TensorDType::BF16,
                    shape: &[2],
                    bytes: &bf16_bytes,
                },
            ],
            &meta,
        )
        .expect("serializes");

        let parsed = SafetensorsFile::parse(Arc::from(blob)).expect("parses");
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            parsed.metadata().get("format").map(String::as_str),
            Some("rupdf-ocr-test")
        );

        let (s32, v32) = parsed.tensor_f32("w32", 64).expect("w32");
        assert_eq!(s32, vec![2, 2]);
        assert_eq!(v32, f32_vals);

        let (_, v16) = parsed.tensor_f32("w16", 64).expect("w16");
        assert!((v16[0] - 1.0).abs() < 1e-6);
        assert!((v16[1] + 2.0).abs() < 1e-6);
        assert!((v16[2] - 0.5).abs() < 1e-6);
        assert!((v16[3] - 2.0_f32.powi(-24)).abs() < 1e-10);

        let (_, vbf) = parsed.tensor_f32("wbf16", 64).expect("wbf16");
        assert!((vbf[0] - 1.0).abs() < 1e-6);
        assert!((vbf[1] + 3.5).abs() < 1e-6);
    }

    #[test]
    fn model_store_verifies_sha256_and_reports_missing_language() {
        let mut store = ModelStore::new();
        store.add_directory("/nonexistent/rupdf-ocr-models");
        let missing = store
            .load_bundle(
                &LanguageSpec::parse("jpn").expect("jpn"),
                &Limits::default(),
            )
            .expect_err("must report missing");
        assert!(matches!(
            missing,
            OcrError::ModelNotInstalled { ref language, ref search_paths }
                if language == "jpn" && search_paths.len() == 1
        ));

        let weights_bytes = serialize_safetensors(
            &[SafetensorsEntry {
                name: "fc.w",
                dtype: TensorDType::F32,
                shape: &[2, 1],
                bytes: &[0_u8; 8],
            }],
            &BTreeMap::new(),
        )
        .expect("weights");
        let digest = sha256_hex(&weights_bytes);
        let manifest_json = format!(
            r#"{{
                "schema_version": 1,
                "name": "tiny-test",
                "license": "Apache-2.0",
                "languages": ["eng"],
                "recognizer": {{
                    "weights_file": "rec.safetensors",
                    "sha256": "{digest}",
                    "input_height": 8,
                    "input_channels": 1,
                    "alphabet": ["", "A"],
                    "blank_index": 0,
                    "layers": [
                        {{"type": "flatten_to_sequence"}},
                        {{"type": "linear", "weight": "fc.w"}}
                    ]
                }}
            }}"#
        );

        let mut mem = MemoryModelSource::new("unit-test");
        mem.insert("eng/manifest.json", manifest_json.into_bytes());
        mem.insert("eng/rec.safetensors", weights_bytes);

        let mut store = ModelStore::new().with_checksum_policy(ChecksumPolicy::RequireAll);
        store.add_source(Arc::new(mem));
        let bundle = store
            .load_bundle(&LanguageSpec::english(), &Limits::default())
            .expect("loads verified bundle");
        assert_eq!(bundle.manifest.name, "tiny-test");
        assert_eq!(bundle.recognizer_weights.len(), 1);
    }

    #[test]
    fn rejects_checksum_mismatch_and_path_traversal() {
        let weights_bytes = serialize_safetensors(&[], &BTreeMap::new()).expect("empty");
        let bad_manifest = r#"{
            "schema_version": 1,
            "name": "tampered",
            "recognizer": {
                "weights_file": "rec.safetensors",
                "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
                "layers": []
            }
        }"#;
        let mut mem = MemoryModelSource::new("bad");
        mem.insert("eng.manifest.json", bad_manifest.as_bytes().to_vec());
        mem.insert("rec.safetensors", weights_bytes);
        let mut store = ModelStore::new();
        store.add_source(Arc::new(mem));
        let err = store
            .load_bundle(&LanguageSpec::english(), &Limits::default())
            .expect_err("checksum must fail");
        assert!(matches!(err, OcrError::ChecksumMismatch { .. }));

        assert!(validate_relative_asset("../secret.safetensors").is_err());
        assert!(validate_relative_asset("/etc/passwd").is_err());
    }
}
