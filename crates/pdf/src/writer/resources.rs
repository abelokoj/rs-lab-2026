//! Shared, deduplicated PDF resources: color spaces, functions, graphics states, images,
//! shadings, patterns, layers, and output intents.

use std::collections::HashMap;

use rupdf_codec::crypto::sha256;
use rupdf_codec::image::encode::jpeg as encode_jpeg;
use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_codec::{CcittParams, encode_ccitt_g4, encode_flate};
use rupdf_color::{
    ColorParams, ColorSpace, ColorSpaceKind, Converter, IccProfile, IccSpace, IccVersion,
};
use rupdf_core::{CancelToken, Diagnostics, Limits, Matrix, Point, Rect};
use rupdf_display::{
    BlendMode, ColorFunction, EncodedImage, EncodedKind, Image, ImageKind, ImageRequest,
    Interpolation, MeshPart, Raster, RasterSamples, Shading, ShadingKind,
};

use super::conformance::WriterConformanceState;
use super::error::WritePdfError;
use super::objects::{
    FLATE_LEVEL, Target, f32_array, matrix_array, pack, pack_rows, real32, rect_array,
};
use super::options::{ImageCompression, OutputIntentSpec, PdfWriteOptions};
use crate::syntax::object::int;
use crate::syntax::{Dict, ObjRef, Object, PdfString, PdfVersion, Stream};

/// Default samples for 1-D functions (axial/radial gradients, separations, transfer functions).
const SAMPLES_1D: usize = 256;

/// Default grid per axis for 2-D Type 1 function shadings.
const SAMPLES_2D: usize = 64;

/// Minimum pixel count for `ImageCompression::Auto` to try JPEG encoding.
const AUTO_JPEG_MIN_PIXELS: u64 = 64 * 64;

/// Maximum colorants supported in a `DeviceN` space (ISO 32000-2).
const MAX_DEVICEN_COLORANTS: usize = 32;

/// Where the 16 points of a PDF Type 7 tensor-product patch live in a 4x4 grid.
const PATCH_ORDER: [usize; 16] = [0, 1, 2, 3, 7, 11, 15, 14, 13, 12, 8, 4, 5, 6, 10, 9];

/// How a color space is referenced from a content stream or image dictionary.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum ColorSpaceRef {
    /// Built-in device color space name (`DeviceGray`, `DeviceRGB`, `DeviceCMYK`).
    Device(&'static str),
    /// Indirect color space array/stream object placed in `/Resources /ColorSpace`.
    Indirect(ObjRef),
}

impl ColorSpaceRef {
    /// Converts this reference to a PDF [`Object`] usable inside an image/shading/group dict.
    pub(super) fn to_object(&self) -> Object {
        match *self {
            Self::Device(name) => Object::name(name),
            Self::Indirect(id) => Object::Reference(id),
        }
    }
}

/// Parameters defining an `/ExtGState` dictionary, deduplicated across the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct ExtGStateSpec {
    pub(super) fill_alpha: Option<u32>,
    pub(super) stroke_alpha: Option<u32>,
    pub(super) blend_mode: Option<BlendMode>,
    pub(super) overprint_fill: Option<bool>,
    pub(super) overprint_stroke: Option<bool>,
    pub(super) overprint_mode: Option<u8>,
    pub(super) soft_mask: Option<ObjRef>,
    pub(super) clear_soft_mask: bool,
    pub(super) text_knockout: Option<bool>,
}

impl ExtGStateSpec {
    /// Quantizes an `f32` opacity into canonical `u32` bits (`-0.0` normalized to `0.0`).
    pub(super) fn quantize(alpha: f32) -> u32 {
        let clamped = alpha.clamp(0.0, 1.0);
        if clamped == 0.0 {
            0.0_f32.to_bits()
        } else {
            clamped.to_bits()
        }
    }
}

/// Document-wide resource store providing content-addressed deduplication and conformance tracking.
pub(super) struct ResourceStore {
    allows_jpx: bool,
    icc_version: IccVersion,
    image_compression: ImageCompression,
    pass_through_images: bool,
    limits: Limits,
    cancel: CancelToken,
    diagnostics: Diagnostics,
    /// Tracked conformance state updated as resources are emitted.
    pub(super) conformance: WriterConformanceState,
    /// Color spaces keyed by [`ColorSpace`] equality (digest-based).
    color_spaces: HashMap<ColorSpace, ColorSpaceRef>,
    /// Embedded ICC profile streams keyed by SHA-256 of raw profile bytes.
    icc_streams: HashMap<[u8; 32], ObjRef>,
    /// Sampled functions keyed by SHA-256 of their canonical specification + bytes.
    functions: HashMap<[u8; 32], ObjRef>,
    /// Extended graphics states keyed by [`ExtGStateSpec`].
    ext_gstates: HashMap<ExtGStateSpec, ObjRef>,
    /// Images keyed by `(Image::id(), is_stencil)` for instant reuse of cloned `Image` handles.
    images_by_id: HashMap<(usize, bool), ObjRef>,
    /// Images keyed by SHA-256 of their encoded representation for cross-instance deduplication.
    images_by_hash: HashMap<[u8; 32], ObjRef>,
    /// Kept alive so `Image::id()` pointer addresses cannot be reused while writing.
    kept_images: Vec<Image>,
    /// Shadings keyed by SHA-256 of their encoded dict + stream.
    shadings: HashMap<[u8; 32], ObjRef>,
    /// Tiling patterns keyed by SHA-256 of their dict + content stream.
    patterns: HashMap<[u8; 32], ObjRef>,
    /// Optional content groups (layers) in first-seen order: `(name, ObjRef)`.
    layers: Vec<(String, ObjRef)>,
    layer_index: HashMap<String, usize>,
}

impl ResourceStore {
    /// Creates a new resource store governed by `options` and resolved `version`.
    pub(super) fn new(options: &PdfWriteOptions, version: PdfVersion) -> Self {
        let allows_jpx = version >= PdfVersion::new(1, 5)
            && options.conformance.is_none_or(|c| c.allows_jpeg2000());
        Self {
            allows_jpx,
            icc_version: options.effective_icc_version(),
            image_compression: options.image_compression,
            pass_through_images: options.pass_through_images,
            limits: options.limits,
            cancel: options.cancel.clone(),
            diagnostics: options.diagnostics.clone(),
            conformance: WriterConformanceState::default(),
            color_spaces: HashMap::new(),
            icc_streams: HashMap::new(),
            functions: HashMap::new(),
            ext_gstates: HashMap::new(),
            images_by_id: HashMap::new(),
            images_by_hash: HashMap::new(),
            kept_images: Vec::new(),
            shadings: HashMap::new(),
            patterns: HashMap::new(),
            layers: Vec::new(),
            layer_index: HashMap::new(),
        }
    }

    pub(super) fn diagnostics(&self) -> &Diagnostics {
        &self.diagnostics
    }

    pub(super) fn cancel(&self) -> &CancelToken {
        &self.cancel
    }

    /// Returns all created OCG layers in deterministic creation order.
    pub(super) fn layers(&self) -> &[(String, ObjRef)] {
        &self.layers
    }

    /// Emits or reuses an optional content group (`/Type /OCG`) for `name`.
    pub(super) fn layer<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        name: &str,
    ) -> Result<ObjRef, WritePdfError> {
        if let Some(&idx) = self.layer_index.get(name) {
            return Ok(self.layers[idx].1);
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("OCG"));
        dict.set("Name", PdfString::from_text(name));
        let id = target.add(dict)?;
        let idx = self.layers.len();
        self.layers.push((name.to_owned(), id));
        self.layer_index.insert(name.to_owned(), idx);
        Ok(id)
    }

    /// Emits or reuses a PDF color space for `space`.
    pub(super) fn color_space<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        space: &ColorSpace,
    ) -> Result<ColorSpaceRef, WritePdfError> {
        if let Some(existing) = self.color_spaces.get(space) {
            return Ok(existing.clone());
        }
        let result = match space.kind() {
            ColorSpaceKind::Gray => {
                self.conformance.uses_device_gray = true;
                ColorSpaceRef::Device("DeviceGray")
            }
            ColorSpaceKind::Rgb | ColorSpaceKind::Bgr => {
                self.conformance.uses_device_rgb = true;
                ColorSpaceRef::Device("DeviceRGB")
            }
            ColorSpaceKind::Cmyk => {
                self.conformance.uses_device_cmyk = true;
                ColorSpaceRef::Device("DeviceCMYK")
            }
            ColorSpaceKind::CalGray => {
                let Some(cie) = space.cie_parameters() else {
                    self.conformance.uses_device_gray = true;
                    return Ok(ColorSpaceRef::Device("DeviceGray"));
                };
                let mut dict = Dict::new();
                dict.set("WhitePoint", f32_array(&cie.white));
                if cie.black != [0.0; 3] {
                    dict.set("BlackPoint", f32_array(&cie.black));
                }
                if (cie.gamma[0] - 1.0).abs() > 1e-6 {
                    dict.set("Gamma", real32(cie.gamma[0]));
                }
                let arr = vec![Object::name("CalGray"), dict.into()];
                ColorSpaceRef::Indirect(target.add(arr)?)
            }
            ColorSpaceKind::CalRgb => {
                let Some(cie) = space.cie_parameters() else {
                    self.conformance.uses_device_rgb = true;
                    return Ok(ColorSpaceRef::Device("DeviceRGB"));
                };
                let mut dict = Dict::new();
                dict.set("WhitePoint", f32_array(&cie.white));
                if cie.black != [0.0; 3] {
                    dict.set("BlackPoint", f32_array(&cie.black));
                }
                if cie.gamma != [1.0; 3] {
                    dict.set("Gamma", f32_array(&cie.gamma));
                }
                let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
                if cie.matrix != identity {
                    dict.set("Matrix", f32_array(&cie.matrix));
                }
                let arr = vec![Object::name("CalRGB"), dict.into()];
                ColorSpaceRef::Indirect(target.add(arr)?)
            }
            ColorSpaceKind::Lab => {
                let Some(cie) = space.cie_parameters() else {
                    self.conformance.uses_device_rgb = true;
                    return Ok(ColorSpaceRef::Device("DeviceRGB"));
                };
                let mut dict = Dict::new();
                dict.set("WhitePoint", f32_array(&cie.white));
                if cie.black != [0.0; 3] {
                    dict.set("BlackPoint", f32_array(&cie.black));
                }
                if cie.range != [-100.0, 100.0, -100.0, 100.0] {
                    dict.set("Range", f32_array(&cie.range));
                }
                let arr = vec![Object::name("Lab"), dict.into()];
                ColorSpaceRef::Indirect(target.add(arr)?)
            }
            ColorSpaceKind::Icc => {
                let profile_bytes = space
                    .icc_profile()
                    .map(|p| p.data().to_vec())
                    .or_else(|| space.to_icc(self.icc_version))
                    .ok_or(WritePdfError::InvalidInput(
                        "ICC color space has no profile",
                    ))?;
                let stream_ref =
                    self.embed_icc_stream(target, &profile_bytes, space.components())?;
                let arr = vec![Object::name("ICCBased"), Object::Reference(stream_ref)];
                ColorSpaceRef::Indirect(target.add(arr)?)
            }
            ColorSpaceKind::Indexed => {
                let base = space
                    .base()
                    .ok_or(WritePdfError::InvalidInput("indexed space missing base"))?;
                let (high, table) = space
                    .palette()
                    .ok_or(WritePdfError::InvalidInput("indexed space missing palette"))?;
                let base_ref = self.color_space(target, base)?;
                let needed = (usize::from(high) + 1) * base.components();
                let mut padded = Vec::with_capacity(needed);
                if table.len() >= needed {
                    padded.extend_from_slice(&table[..needed]);
                } else {
                    padded.extend_from_slice(table);
                    padded.resize(needed, 0);
                }
                let table_obj = if padded.len() <= 768 {
                    Object::String(PdfString::new_hex(padded))
                } else {
                    let stream = pack(Dict::new(), padded);
                    Object::Reference(target.add(stream)?)
                };
                let arr = vec![
                    Object::name("Indexed"),
                    base_ref.to_object(),
                    Object::Int(i64::from(high)),
                    table_obj,
                ];
                ColorSpaceRef::Indirect(target.add(arr)?)
            }
            ColorSpaceKind::Separation => {
                let name = space.colorants().first().map_or("None", String::as_str);
                let alternate = space.base().ok_or(WritePdfError::InvalidInput(
                    "separation space missing alternate",
                ))?;
                let alt_ref = self.color_space(target, alternate)?;
                let tint_ref = self.tint_function(target, space, alternate)?;
                let arr = vec![
                    Object::name("Separation"),
                    Object::name(name),
                    alt_ref.to_object(),
                    Object::Reference(tint_ref),
                ];
                ColorSpaceRef::Indirect(target.add(arr)?)
            }
            ColorSpaceKind::DeviceN => {
                let colorants = space.colorants();
                if colorants.is_empty() || colorants.len() > MAX_DEVICEN_COLORANTS {
                    return Err(WritePdfError::LimitExceeded("DeviceN colorant count"));
                }
                let alternate = space.base().ok_or(WritePdfError::InvalidInput(
                    "DeviceN space missing alternate",
                ))?;
                let alt_ref = self.color_space(target, alternate)?;
                let tint_ref = self.tint_function(target, space, alternate)?;
                let names_arr: Vec<Object> = colorants.iter().map(Object::name).collect();
                let mut arr = vec![
                    Object::name("DeviceN"),
                    names_arr.into(),
                    alt_ref.to_object(),
                    Object::Reference(tint_ref),
                ];
                if let Some(attrs) = space.attributes() {
                    let mut attr_dict = Dict::new();
                    if attrs.n_channel {
                        attr_dict.set("Subtype", Object::name("NChannel"));
                    }
                    if let Some(proc_info) = &attrs.process {
                        let proc_cs = self.color_space(target, &proc_info.space)?;
                        let mut proc_dict = Dict::new();
                        proc_dict.set("ColorSpace", proc_cs.to_object());
                        let comps: Vec<Object> = proc_info.names.iter().map(Object::name).collect();
                        proc_dict.set("Components", comps);
                        attr_dict.set("Process", proc_dict);
                    }
                    if !attrs.colorants.is_empty() {
                        let mut col_dict = Dict::new();
                        for (cname, cspace) in &attrs.colorants {
                            let cref = self.color_space(target, cspace)?;
                            col_dict.set(cname, cref.to_object());
                        }
                        attr_dict.set("Colorants", col_dict);
                    }
                    if !attr_dict.is_empty() {
                        arr.push(attr_dict.into());
                    }
                }
                ColorSpaceRef::Indirect(target.add(arr)?)
            }
            _ => {
                self.conformance.uses_device_rgb = true;
                ColorSpaceRef::Device("DeviceRGB")
            }
        };
        self.color_spaces.insert(space.clone(), result.clone());
        Ok(result)
    }

    /// Embeds an ICC profile stream (deduplicated by SHA-256) and returns its reference.
    pub(super) fn embed_icc_stream<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        bytes: &[u8],
        components: usize,
    ) -> Result<ObjRef, WritePdfError> {
        let profile = IccProfile::parse(bytes)?;
        if profile.version().0 >= 4 {
            self.conformance.uses_icc_v4 = true;
        }
        let digest = profile.sha256();
        if let Some(&id) = self.icc_streams.get(&digest) {
            return Ok(id);
        }
        let mut dict = Dict::new();
        dict.set("N", int(components));
        match components {
            1 => dict.set("Alternate", Object::name("DeviceGray")),
            3 if profile.space() != IccSpace::Lab => {
                dict.set("Alternate", Object::name("DeviceRGB"));
            }
            4 => dict.set("Alternate", Object::name("DeviceCMYK")),
            _ => {}
        }
        if profile.space() == IccSpace::Lab {
            dict.set(
                "Range",
                f32_array(&[0.0, 100.0, -128.0, 127.0, -128.0, 127.0]),
            );
        }
        let stream = pack(dict, bytes.to_vec());
        let id = target.add(stream)?;
        self.icc_streams.insert(digest, id);
        Ok(id)
    }

    /// Writes an `/OutputIntent` dictionary and returns `(ref, icc_space, is_v4)`.
    pub(super) fn write_output_intent<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        spec: &OutputIntentSpec,
    ) -> Result<(ObjRef, IccSpace, bool), WritePdfError> {
        let profile = IccProfile::parse(&spec.profile)?;
        let space = profile.space();
        let is_v4 = profile.version().0 >= 4;
        let profile_ref = self.embed_icc_stream(target, &spec.profile, space.components())?;
        let mut dict = Dict::new();
        dict.set("Type", Object::name("OutputIntent"));
        dict.set("S", Object::name(&spec.subtype));
        dict.set(
            "OutputConditionIdentifier",
            PdfString::from_text(&spec.identifier),
        );
        if let Some(info) = &spec.info {
            dict.set("Info", PdfString::from_text(info));
        }
        if let Some(registry) = &spec.registry {
            dict.set("RegistryName", PdfString::from_text(registry));
        }
        dict.set("DestOutputProfile", profile_ref);
        let id = target.add(dict)?;
        Ok((id, space, is_v4))
    }

    /// Builds a sampled PDF Type 0 tint-transform function for a Separation or `DeviceN` space.
    fn tint_function<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        space: &ColorSpace,
        alternate: &ColorSpace,
    ) -> Result<ObjRef, WritePdfError> {
        let converter = Converter::new(space, alternate, ColorParams::default())?;
        let inputs = space.components();
        let outputs = alternate.components();
        let domain: Vec<[f32; 2]> = vec![[0.0, 1.0]; inputs];
        let range: Vec<[f32; 2]> = (0..outputs)
            .map(|c| {
                let (lo, hi) = alternate.component_range(c);
                [lo, hi]
            })
            .collect();
        let per_axis = choose_grid_size(inputs, outputs, self.limits.max_function_samples)?;
        let sizes = vec![per_axis; inputs];
        self.sample_function_nd(target, &domain, &range, &sizes, |inp, out| {
            converter.convert(inp, out);
        })
    }

    /// Samples a 1-D [`ColorFunction`] into a deduplicated Type 0 Sampled Function stream.
    pub(super) fn sample_function_1d<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        domain: [f32; 2],
        range: &[[f32; 2]],
        func: &dyn ColorFunction,
    ) -> Result<ObjRef, WritePdfError> {
        self.sample_function_nd(target, &[domain], range, &[SAMPLES_1D], |inp, out| {
            func.eval(inp, out);
        })
    }

    /// Samples a 2-D [`ColorFunction`] into a deduplicated Type 0 Sampled Function stream.
    pub(super) fn sample_function_2d<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        domain: Rect,
        range: &[[f32; 2]],
        func: &dyn ColorFunction,
    ) -> Result<ObjRef, WritePdfError> {
        let domains = [[domain.x0, domain.x1], [domain.y0, domain.y1]];
        let sizes = [SAMPLES_2D, SAMPLES_2D];
        self.sample_function_nd(target, &domains, range, &sizes, |inp, out| {
            func.eval(inp, out);
        })
    }

    /// Samples any N-D closure into a deduplicated 16-bit Type 0 Sampled Function stream.
    pub(super) fn sample_function_nd<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        domain: &[[f32; 2]],
        range: &[[f32; 2]],
        sizes: &[usize],
        eval: impl Fn(&[f32], &mut [f32]),
    ) -> Result<ObjRef, WritePdfError> {
        let m = domain.len();
        let n = range.len();
        if m == 0 || n == 0 || sizes.len() != m {
            return Err(WritePdfError::InvalidInput(
                "empty function domain or range",
            ));
        }
        let mut total_points: usize = 1;
        for &s in sizes {
            if s < 2 {
                return Err(WritePdfError::InvalidInput("function sample size < 2"));
            }
            total_points = total_points
                .checked_mul(s)
                .ok_or(WritePdfError::LimitExceeded("sampled function size"))?;
        }
        let total_bytes = total_points
            .checked_mul(n)
            .and_then(|v| v.checked_mul(2))
            .ok_or(WritePdfError::LimitExceeded("sampled function size"))?;
        if total_bytes > self.limits.max_function_samples {
            return Err(WritePdfError::LimitExceeded("sampled function size"));
        }

        let mut samples = Vec::with_capacity(total_bytes);
        let mut coords = vec![0usize; m];
        let mut input = vec![0.0_f32; m];
        let mut output = vec![0.0_f32; n];

        // PDF Type 0 sample table iterates with the first input varying fastest.
        for _ in 0..total_points {
            for dim in 0..m {
                let t = coords[dim] as f32 / (sizes[dim] - 1) as f32;
                let [lo, hi] = domain[dim];
                input[dim] = lo + t * (hi - lo);
            }
            output.fill(0.0);
            eval(&input, &mut output);
            for (val, &[r_lo, r_hi]) in output.iter().zip(range) {
                let span = r_hi - r_lo;
                let norm = if span.abs() > 1e-12 {
                    ((*val - r_lo) / span).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let quantized = (norm * 65535.0).round() as u16;
                samples.extend_from_slice(&quantized.to_be_bytes());
            }
            // Increment odometer (dimension 0 varies fastest).
            for dim in 0..m {
                coords[dim] += 1;
                if coords[dim] < sizes[dim] {
                    break;
                }
                coords[dim] = 0;
            }
        }

        // Deduplicate by SHA-256 of domain + range + sizes + raw samples.
        let mut key_buf = Vec::with_capacity(samples.len() + (m + n) * 12);
        for &[a, b] in domain {
            key_buf.extend_from_slice(&a.to_le_bytes());
            key_buf.extend_from_slice(&b.to_le_bytes());
        }
        for &[a, b] in range {
            key_buf.extend_from_slice(&a.to_le_bytes());
            key_buf.extend_from_slice(&b.to_le_bytes());
        }
        for &s in sizes {
            key_buf.extend_from_slice(&(s as u64).to_le_bytes());
        }
        key_buf.extend_from_slice(&samples);
        let digest = sha256(&key_buf);
        if let Some(&id) = self.functions.get(&digest) {
            return Ok(id);
        }

        let mut dict = Dict::new();
        dict.set("FunctionType", 0);
        let dom_arr: Vec<Object> = domain
            .iter()
            .flat_map(|&[lo, hi]| [real32(lo), real32(hi)])
            .collect();
        let rng_arr: Vec<Object> = range
            .iter()
            .flat_map(|&[lo, hi]| [real32(lo), real32(hi)])
            .collect();
        let size_arr: Vec<Object> = sizes.iter().map(|&s| int(s)).collect();
        dict.set("Domain", dom_arr);
        dict.set("Range", rng_arr);
        dict.set("Size", size_arr);
        dict.set("BitsPerSample", 16);
        dict.set("Order", 1);
        let stream = pack(dict, samples);
        let id = target.add(stream)?;
        self.functions.insert(digest, id);
        Ok(id)
    }

    /// Emits or reuses an `/ExtGState` dictionary for `spec`.
    pub(super) fn ext_gstate<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        spec: ExtGStateSpec,
    ) -> Result<ObjRef, WritePdfError> {
        if let Some(&id) = self.ext_gstates.get(&spec) {
            return Ok(id);
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("ExtGState"));
        if let Some(bits) = spec.fill_alpha {
            let alpha = f32::from_bits(bits);
            if alpha < 1.0 - 1e-6 {
                self.conformance.uses_transparency = true;
            }
            dict.set("ca", real32(alpha));
        }
        if let Some(bits) = spec.stroke_alpha {
            let alpha = f32::from_bits(bits);
            if alpha < 1.0 - 1e-6 {
                self.conformance.uses_transparency = true;
            }
            dict.set("CA", real32(alpha));
        }
        if let Some(bm) = spec.blend_mode {
            if bm != BlendMode::Normal {
                self.conformance.uses_transparency = true;
            }
            dict.set("BM", Object::name(bm.name()));
        }
        if let Some(op) = spec.overprint_fill {
            dict.set("op", op);
        }
        if let Some(op) = spec.overprint_stroke {
            dict.set("OP", op);
        }
        if let Some(opm) = spec.overprint_mode {
            dict.set("OPM", i64::from(opm));
        }
        if let Some(smask_ref) = spec.soft_mask {
            self.conformance.uses_transparency = true;
            dict.set("SMask", smask_ref);
        } else if spec.clear_soft_mask {
            dict.set("SMask", Object::name("None"));
        }
        if let Some(tk) = spec.text_knockout {
            dict.set("TK", tk);
        }
        let id = target.add(dict)?;
        self.ext_gstates.insert(spec, id);
        Ok(id)
    }

    /// Emits or reuses an Image `XObject` (either color or stencil mask).
    pub(super) fn image<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        image: &Image,
        is_stencil: bool,
    ) -> Result<ObjRef, WritePdfError> {
        let key = (image.id(), is_stencil);
        if let Some(&id) = self.images_by_id.get(&key) {
            return Ok(id);
        }
        self.cancel.check()?;
        let id = self.emit_image(target, image, is_stencil)?;
        self.images_by_id.insert(key, id);
        self.kept_images.push(image.clone());
        Ok(id)
    }

    fn emit_image<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        image: &Image,
        is_stencil: bool,
    ) -> Result<ObjRef, WritePdfError> {
        // Resolve optional soft mask attached to the Image first.
        let external_smask = if !is_stencil && let Some(mask_img) = image.soft_mask() {
            self.conformance.uses_transparency = true;
            Some(self.emit_soft_mask_image(target, mask_img, image.matte())?)
        } else {
            None
        };

        // Try zero-recompression pass-through via Image::encoded() when permitted.
        if self.pass_through_images
            && !is_stencil
            && let Some(encoded) = image.encoded()
            && let Some(id) = self.try_passthrough_image(target, image, &encoded, external_smask)?
        {
            return Ok(id);
        }

        // Decode raster samples and encode cleanly.
        let request = ImageRequest {
            reduce: 0,
            limit: self.limits.max_bitmap,
        };
        let raster = image.decode(request, &self.cancel)?;
        self.emit_raster_image(target, image, &raster, is_stencil, external_smask)
    }

    fn try_passthrough_image<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        image: &Image,
        encoded: &EncodedImage,
        smask: Option<ObjRef>,
    ) -> Result<Option<ObjRef>, WritePdfError> {
        let Some(space) = image.color_space() else {
            return Ok(None);
        };
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Image"));
        dict.set("Width", image.width());
        dict.set("Height", image.height());
        if image.interpolation() == Interpolation::Smooth {
            dict.set("Interpolate", true);
        }
        if let Some(sm) = smask {
            dict.set("SMask", sm);
        }

        match &encoded.kind {
            EncodedKind::Jpeg => {
                if space.kind() == ColorSpaceKind::Bgr {
                    return Ok(None);
                }
                let cs_ref = self.color_space(target, space)?;
                dict.set("ColorSpace", cs_ref.to_object());
                dict.set("BitsPerComponent", 8);
                dict.set("Filter", Object::name("DCTDecode"));
                if space.is_cmyk() && has_adobe_app14(&encoded.data) {
                    dict.set(
                        "Decode",
                        f32_array(&[1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0]),
                    );
                }
            }
            EncodedKind::Jpeg2000 => {
                if !self.allows_jpx {
                    return Ok(None);
                }
                self.conformance.uses_jpx = true;
                dict.set("Filter", Object::name("JPXDecode"));
                // JPXDecode carries its own color space & bit depth, though adding ColorSpace
                // when it is not Indexed keeps readers consistent.
                if space.kind() != ColorSpaceKind::Indexed {
                    let cs_ref = self.color_space(target, space)?;
                    dict.set("ColorSpace", cs_ref.to_object());
                }
            }
            EncodedKind::Ccitt(params) => {
                if space.components() != 1 {
                    return Ok(None);
                }
                let cs_ref = self.color_space(target, space)?;
                dict.set("ColorSpace", cs_ref.to_object());
                dict.set("BitsPerComponent", 1);
                dict.set("Filter", Object::name("CCITTFaxDecode"));
                dict.set("DecodeParms", ccitt_parms_dict(params));
            }
            EncodedKind::Jbig2 { globals } => {
                if !self.allows_jpx {
                    return Ok(None);
                }
                if space.components() != 1 {
                    return Ok(None);
                }
                self.conformance.uses_jbig2 = true;
                let cs_ref = self.color_space(target, space)?;
                dict.set("ColorSpace", cs_ref.to_object());
                dict.set("BitsPerComponent", 1);
                dict.set("Filter", Object::name("JBIG2Decode"));
                if let Some(gbytes) = globals {
                    let gstream = Stream::new(Dict::new(), gbytes.to_vec());
                    let gref = target.add(gstream)?;
                    let mut parms = Dict::new();
                    parms.set("JBIG2Globals", gref);
                    dict.set("DecodeParms", parms);
                }
            }
            _ => return Ok(None),
        }

        let stream = Stream::new(dict, encoded.data.to_vec());
        let id = self.dedup_image_stream(target, stream)?;
        Ok(Some(id))
    }

    fn emit_soft_mask_image<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        mask_img: &Image,
        matte: Option<&[f32]>,
    ) -> Result<ObjRef, WritePdfError> {
        let request = ImageRequest {
            reduce: 0,
            limit: self.limits.max_bitmap,
        };
        let raster = mask_img.decode(request, &self.cancel)?;
        let (width, height) = (raster.width, raster.height);
        let alpha_bytes = extract_single_channel_8(&raster);
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Image"));
        dict.set("Width", width);
        dict.set("Height", height);
        dict.set("ColorSpace", Object::name("DeviceGray"));
        dict.set("BitsPerComponent", 8);
        if let Some(matte) = matte {
            dict.set("Matte", f32_array(matte));
        }
        let stream = pack_rows(dict, &alpha_bytes, 1, 8, width);
        self.dedup_image_stream(target, stream)
    }

    fn emit_raster_image<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        image: &Image,
        raster: &Raster,
        is_stencil: bool,
        external_smask: Option<ObjRef>,
    ) -> Result<ObjRef, WritePdfError> {
        let (width, height) = (raster.width, raster.height);
        if width == 0 || height == 0 {
            return Err(WritePdfError::InvalidInput(
                "image has zero width or height",
            ));
        }

        // Stencil mask image (`/ImageMask true`).
        if is_stencil || matches!(image.kind(), ImageKind::Stencil) {
            let coverage = extract_single_channel_8(raster);
            return self.emit_stencil_bytes(
                target,
                width,
                height,
                &coverage,
                image.interpolation(),
            );
        }

        let space = image
            .color_space()
            .cloned()
            .unwrap_or_else(ColorSpace::device_rgb);
        let is_bgr = space.kind() == ColorSpaceKind::Bgr;
        let comps = usize::from(raster.components).max(1);

        // Separate color and alpha planes if raster carries straight alpha.
        let (color_bytes, bits_per_comp, raster_smask) = match &raster.samples {
            RasterSamples::Eight(samples) => {
                if raster.has_alpha {
                    self.conformance.uses_transparency = true;
                    let stride = comps + 1;
                    let pixels = (width as usize).saturating_mul(height as usize);
                    let mut colors = Vec::with_capacity(pixels * comps);
                    let mut alphas = Vec::with_capacity(pixels);
                    for px in samples.chunks_exact(stride) {
                        if is_bgr && comps == 3 {
                            colors.extend_from_slice(&[px[2], px[1], px[0]]);
                        } else {
                            colors.extend_from_slice(&px[..comps]);
                        }
                        alphas.push(px[comps]);
                    }
                    let mut sm_dict = Dict::new();
                    sm_dict.set("Type", Object::name("XObject"));
                    sm_dict.set("Subtype", Object::name("Image"));
                    sm_dict.set("Width", width);
                    sm_dict.set("Height", height);
                    sm_dict.set("ColorSpace", Object::name("DeviceGray"));
                    sm_dict.set("BitsPerComponent", 8);
                    let sm_stream = pack_rows(sm_dict, &alphas, 1, 8, width);
                    let sm_id = self.dedup_image_stream(target, sm_stream)?;
                    (colors, 8u8, Some(sm_id))
                } else if is_bgr && comps == 3 {
                    let mut rgb = Vec::with_capacity(samples.len());
                    for px in samples.as_chunks::<3>().0 {
                        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                    }
                    (rgb, 8u8, None)
                } else {
                    (samples.clone(), 8u8, None)
                }
            }
            RasterSamples::Sixteen(samples) => {
                if raster.has_alpha {
                    self.conformance.uses_transparency = true;
                    let stride = comps + 1;
                    let pixels = (width as usize).saturating_mul(height as usize);
                    let mut colors = Vec::with_capacity(pixels * comps * 2);
                    let mut alphas = Vec::with_capacity(pixels);
                    for px in samples.chunks_exact(stride) {
                        if is_bgr && comps == 3 {
                            colors.extend_from_slice(&px[2].to_be_bytes());
                            colors.extend_from_slice(&px[1].to_be_bytes());
                            colors.extend_from_slice(&px[0].to_be_bytes());
                        } else {
                            for &v in &px[..comps] {
                                colors.extend_from_slice(&v.to_be_bytes());
                            }
                        }
                        alphas.push((px[comps] >> 8) as u8);
                    }
                    let mut sm_dict = Dict::new();
                    sm_dict.set("Type", Object::name("XObject"));
                    sm_dict.set("Subtype", Object::name("Image"));
                    sm_dict.set("Width", width);
                    sm_dict.set("Height", height);
                    sm_dict.set("ColorSpace", Object::name("DeviceGray"));
                    sm_dict.set("BitsPerComponent", 8);
                    let sm_stream = pack_rows(sm_dict, &alphas, 1, 8, width);
                    let sm_id = self.dedup_image_stream(target, sm_stream)?;
                    (colors, 16u8, Some(sm_id))
                } else {
                    let mut bytes = Vec::with_capacity(samples.len() * 2);
                    if is_bgr && comps == 3 {
                        for px in samples.as_chunks::<3>().0 {
                            bytes.extend_from_slice(&px[2].to_be_bytes());
                            bytes.extend_from_slice(&px[1].to_be_bytes());
                            bytes.extend_from_slice(&px[0].to_be_bytes());
                        }
                    } else {
                        for &v in samples {
                            bytes.extend_from_slice(&v.to_be_bytes());
                        }
                    }
                    (bytes, 16u8, None)
                }
            }
        };

        let smask = external_smask.or(raster_smask);
        let cs_ref = self.color_space(target, &space)?;

        let mut base_dict = Dict::new();
        base_dict.set("Type", Object::name("XObject"));
        base_dict.set("Subtype", Object::name("Image"));
        base_dict.set("Width", width);
        base_dict.set("Height", height);
        base_dict.set("ColorSpace", cs_ref.to_object());
        if image.interpolation() == Interpolation::Smooth {
            base_dict.set("Interpolate", true);
        }
        if let Some(sm) = smask {
            base_dict.set("SMask", sm);
        }

        // 1-bit monochrome optimization (JBIG2-free): use CCITT G4 when smaller than Flate.
        if bits_per_comp == 8
            && comps == 1
            && space.kind() == ColorSpaceKind::Gray
            && color_bytes.iter().all(|&b| b == 0 || b == 255)
        {
            let stream = encode_1bit_gray_stream(base_dict, width, height, &color_bytes)?;
            return self.dedup_image_stream(target, stream);
        }

        // Optional JPEG encoding for 8-bit Gray, RGB, or CMYK images.
        let jpeg_quality = match self.image_compression {
            ImageCompression::Lossless => None,
            ImageCompression::Jpeg { quality } => Some(quality),
            ImageCompression::Auto { quality }
                if u64::from(width) * u64::from(height) >= AUTO_JPEG_MIN_PIXELS =>
            {
                Some(quality)
            }
            ImageCompression::Auto { .. } => None,
        };
        if let Some(quality) = jpeg_quality
            && bits_per_comp == 8
            && let Some(model) = jpeg_sample_model(&space)
        {
            let row_bytes = (width as usize).saturating_mul(comps);
            let img_data = ImageData {
                width,
                height,
                bits_per_component: 8,
                model,
                alpha: AlphaMode::None,
                stride: row_bytes,
                data: color_bytes.clone(),
                icc: None,
                dpi: None,
                orientation: 1,
            };
            if let Ok(jpeg_bytes) = encode_jpeg(&img_data, quality) {
                let mut jpeg_dict = base_dict.clone();
                jpeg_dict.set("BitsPerComponent", 8);
                jpeg_dict.set("Filter", Object::name("DCTDecode"));
                if space.is_cmyk() {
                    // `rupdf_codec::image::encode::jpeg` writes Adobe-inverted CMYK (255 = no ink).
                    jpeg_dict.set(
                        "Decode",
                        f32_array(&[1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0]),
                    );
                }
                let stream = Stream::new(jpeg_dict, jpeg_bytes);
                return self.dedup_image_stream(target, stream);
            }
        }

        // Lossless Flate with PNG predictor when smaller.
        base_dict.set("BitsPerComponent", i64::from(bits_per_comp));
        let stream = pack_rows(
            base_dict,
            &color_bytes,
            comps as u32,
            u32::from(bits_per_comp),
            width,
        );
        self.dedup_image_stream(target, stream)
    }

    fn emit_stencil_bytes<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        width: u32,
        height: u32,
        coverage: &[u8],
        interpolation: Interpolation,
    ) -> Result<ObjRef, WritePdfError> {
        // Pack 1-bit stencil: in CCITT G4, 1 = black (painted); with BlackIs1=false (PDF default),
        // painted pixels decode to 0, which paints under PDF ImageMask default /Decode [0 1].
        let row_bytes = width.div_ceil(8) as usize;
        let mut g4_bits = vec![0u8; row_bytes * height as usize];
        let mut raw_bits = vec![0xFFu8; row_bytes * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let cov = coverage.get(y * width as usize + x).copied().unwrap_or(0);
                let byte_idx = y * row_bytes + (x / 8);
                let bit = 0x80u8 >> (x % 8);
                if cov >= 128 {
                    g4_bits[byte_idx] |= bit;
                    raw_bits[byte_idx] &= !bit;
                }
            }
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Image"));
        dict.set("Width", width);
        dict.set("Height", height);
        dict.set("BitsPerComponent", 1);
        dict.set("ImageMask", true);
        if interpolation == Interpolation::Smooth {
            dict.set("Interpolate", true);
        }
        let flate = encode_flate(&raw_bits, FLATE_LEVEL);
        let stream = match encode_ccitt_g4(&g4_bits, width, height) {
            Ok(g4) if g4.len() + 24 < flate.len() => {
                dict.set("Filter", Object::name("CCITTFaxDecode"));
                let mut parms = Dict::new();
                parms.set("K", -1);
                parms.set("Columns", width);
                parms.set("Rows", height);
                dict.set("DecodeParms", parms);
                Stream::new(dict, g4)
            }
            _ => {
                dict.set("Filter", Object::name("FlateDecode"));
                Stream::new(dict, flate)
            }
        };
        self.dedup_image_stream(target, stream)
    }

    /// Emits raw RGBA8 straight-alpha pixels (e.g. from a color bitmap glyph) as an Image `XObject`.
    pub(super) fn rgba_image<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<ObjRef, WritePdfError> {
        let pixels = (width as usize).saturating_mul(height as usize);
        let mut rgb = Vec::with_capacity(pixels * 3);
        let mut alpha = Vec::with_capacity(pixels);
        let mut has_transparency = false;
        for px in rgba.as_chunks::<4>().0.iter().take(pixels) {
            rgb.extend_from_slice(&px[..3]);
            alpha.push(px[3]);
            if px[3] < 255 {
                has_transparency = true;
            }
        }
        let smask = if has_transparency {
            self.conformance.uses_transparency = true;
            let mut sm_dict = Dict::new();
            sm_dict.set("Type", Object::name("XObject"));
            sm_dict.set("Subtype", Object::name("Image"));
            sm_dict.set("Width", width);
            sm_dict.set("Height", height);
            sm_dict.set("ColorSpace", Object::name("DeviceGray"));
            sm_dict.set("BitsPerComponent", 8);
            let sm_stream = pack_rows(sm_dict, &alpha, 1, 8, width);
            Some(self.dedup_image_stream(target, sm_stream)?)
        } else {
            None
        };
        self.conformance.uses_device_rgb = true;
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Image"));
        dict.set("Width", width);
        dict.set("Height", height);
        dict.set("ColorSpace", Object::name("DeviceRGB"));
        dict.set("BitsPerComponent", 8);
        if let Some(sm) = smask {
            dict.set("SMask", sm);
        }
        let stream = pack_rows(dict, &rgb, 3, 8, width);
        self.dedup_image_stream(target, stream)
    }

    fn dedup_image_stream<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        stream: Stream,
    ) -> Result<ObjRef, WritePdfError> {
        let digest = hash_stream(&stream);
        if let Some(&id) = self.images_by_hash.get(&digest) {
            return Ok(id);
        }
        let id = target.add(stream)?;
        self.images_by_hash.insert(digest, id);
        Ok(id)
    }

    /// Emits or reuses a PDF shading object (Types 1, 2, 3, 4, or 7).
    pub(super) fn shading<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        shading: &Shading,
    ) -> Result<ObjRef, WritePdfError> {
        let cs_ref = self.color_space(target, &shading.space)?;
        let comps = shading.space.components();
        let ranges: Vec<[f32; 2]> = (0..comps)
            .map(|c| {
                let (lo, hi) = shading.space.component_range(c);
                [lo, hi]
            })
            .collect();

        let mut dict = Dict::new();
        dict.set("ColorSpace", cs_ref.to_object());
        dict.set("AntiAlias", true);
        if let Some(bg) = &shading.background
            && bg.len() == comps
        {
            dict.set("Background", f32_array(bg));
        }
        if let Some(bbox) = shading.bbox
            && bbox.is_valid()
            && !bbox.is_infinite()
        {
            dict.set("BBox", rect_array(bbox));
        }

        let object: Object = match &shading.kind {
            ShadingKind::Function {
                domain,
                matrix,
                color,
            } => {
                let func_ref = self.sample_function_2d(target, *domain, &ranges, color.as_ref())?;
                dict.set("ShadingType", 1);
                dict.set(
                    "Domain",
                    f32_array(&[domain.x0, domain.x1, domain.y0, domain.y1]),
                );
                if *matrix != Matrix::IDENTITY {
                    dict.set("Matrix", matrix_array(*matrix));
                }
                dict.set("Function", func_ref);
                dict.into()
            }
            ShadingKind::Axial {
                start,
                end,
                domain,
                extend_start,
                extend_end,
                color,
            } => {
                let func_ref = self.sample_function_1d(target, *domain, &ranges, color.as_ref())?;
                dict.set("ShadingType", 2);
                dict.set("Coords", f32_array(&[start.x, start.y, end.x, end.y]));
                if *domain != [0.0, 1.0] {
                    dict.set("Domain", f32_array(domain));
                }
                if *extend_start || *extend_end {
                    dict.set(
                        "Extend",
                        vec![Object::Bool(*extend_start), Object::Bool(*extend_end)],
                    );
                }
                dict.set("Function", func_ref);
                dict.into()
            }
            ShadingKind::Radial {
                start,
                start_radius,
                end,
                end_radius,
                domain,
                extend_start,
                extend_end,
                color,
            } => {
                let func_ref = self.sample_function_1d(target, *domain, &ranges, color.as_ref())?;
                dict.set("ShadingType", 3);
                dict.set(
                    "Coords",
                    f32_array(&[
                        start.x,
                        start.y,
                        start_radius.max(0.0),
                        end.x,
                        end.y,
                        end_radius.max(0.0),
                    ]),
                );
                if *domain != [0.0, 1.0] {
                    dict.set("Domain", f32_array(domain));
                }
                if *extend_start || *extend_end {
                    dict.set(
                        "Extend",
                        vec![Object::Bool(*extend_start), Object::Bool(*extend_end)],
                    );
                }
                dict.set("Function", func_ref);
                dict.into()
            }
            ShadingKind::Mesh(mesh) => {
                let has_patches = mesh
                    .parts
                    .iter()
                    .any(|p| matches!(p, MeshPart::Patch { .. }));
                let bounds = mesh.bounds();
                let (x_range, y_range) = if bounds.is_valid() && !bounds.is_infinite() {
                    (
                        nonzero_span(bounds.x0, bounds.x1),
                        nonzero_span(bounds.y0, bounds.y1),
                    )
                } else {
                    ([0.0, 1.0], [0.0, 1.0])
                };

                // Determine per-vertex color decode ranges (1 param if Function is set, else comps).
                let color_ranges: Vec<[f32; 2]> = if let Some(func) = &mesh.color {
                    let (mut tmin, mut tmax) = (f32::INFINITY, f32::NEG_INFINITY);
                    for part in mesh.parts.iter() {
                        match part {
                            MeshPart::Triangle(verts) => {
                                for v in verts {
                                    if let Some(&t) = v.color.first() {
                                        tmin = tmin.min(t);
                                        tmax = tmax.max(t);
                                    }
                                }
                            }
                            MeshPart::Patch { colors, .. } => {
                                for c in colors.iter() {
                                    if let Some(&t) = c.first() {
                                        tmin = tmin.min(t);
                                        tmax = tmax.max(t);
                                    }
                                }
                            }
                        }
                    }
                    let dom = if tmin.is_finite() && tmax.is_finite() {
                        nonzero_span(tmin, tmax)
                    } else {
                        [0.0, 1.0]
                    };
                    let func_ref = self.sample_function_1d(target, dom, &ranges, func.as_ref())?;
                    dict.set("Function", func_ref);
                    vec![dom]
                } else {
                    ranges.clone()
                };

                let mut decode = Vec::with_capacity(4 + color_ranges.len() * 2);
                decode.extend_from_slice(&x_range);
                decode.extend_from_slice(&y_range);
                for r in &color_ranges {
                    decode.extend_from_slice(r);
                }

                dict.set("ShadingType", if has_patches { 7 } else { 4 });
                dict.set("BitsPerCoordinate", 24);
                dict.set("BitsPerComponent", 16);
                dict.set("BitsPerFlag", 8);
                dict.set("Decode", f32_array(&decode));

                let mut data = Vec::new();
                if !has_patches {
                    for part in mesh.parts.iter() {
                        if let MeshPart::Triangle(verts) = part {
                            for v in verts {
                                data.push(0); // flag 0 = independent vertex
                                push_coord24(&mut data, v.point, x_range, y_range);
                                push_color16(&mut data, &v.color, &color_ranges);
                            }
                        }
                    }
                } else {
                    for part in mesh.parts.iter() {
                        match part {
                            MeshPart::Patch { points, colors } => {
                                data.push(0); // flag 0 = independent patch
                                for &grid_idx in &PATCH_ORDER {
                                    push_coord24(&mut data, points[grid_idx], x_range, y_range);
                                }
                                for c in colors.iter() {
                                    push_color16(&mut data, c, &color_ranges);
                                }
                            }
                            MeshPart::Triangle([a, b, c]) => {
                                // Represent a triangle inside a mixed mesh as a degenerate patch
                                // where corners (3,3) and (3,0) coincide at vertex `c`.
                                let grid = triangle_to_patch_grid(a.point, b.point, c.point);
                                data.push(0);
                                for &grid_idx in &PATCH_ORDER {
                                    push_coord24(&mut data, grid[grid_idx], x_range, y_range);
                                }
                                push_color16(&mut data, &a.color, &color_ranges);
                                push_color16(&mut data, &b.color, &color_ranges);
                                push_color16(&mut data, &c.color, &color_ranges);
                                push_color16(&mut data, &c.color, &color_ranges);
                            }
                        }
                    }
                }
                pack(dict, data).into()
            }
        };

        let digest = hash_object(&object);
        if let Some(&id) = self.shadings.get(&digest) {
            return Ok(id);
        }
        let id = target.add(object)?;
        self.shadings.insert(digest, id);
        Ok(id)
    }

    /// Emits or reuses a tiling pattern stream, deduplicated by content + dictionary hash.
    pub(super) fn pattern<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        stream: Stream,
    ) -> Result<ObjRef, WritePdfError> {
        let digest = hash_stream(&stream);
        if let Some(&id) = self.patterns.get(&digest) {
            return Ok(id);
        }
        let id = target.add(stream)?;
        self.patterns.insert(digest, id);
        Ok(id)
    }
}

fn choose_grid_size(
    inputs: usize,
    outputs: usize,
    max_bytes: usize,
) -> Result<usize, WritePdfError> {
    let preferred = match inputs {
        1 => SAMPLES_1D,
        2 => 33,
        3 => 17,
        4 => 9,
        5..=6 => 5,
        7..=8 => 3,
        _ => 2,
    };
    let max_points = max_bytes / (outputs.max(1) * 2);
    let mut size = preferred;
    while size >= 2 {
        if checked_pow(size, inputs).is_some_and(|p| p <= max_points) {
            return Ok(size);
        }
        size -= 1;
    }
    Err(WritePdfError::LimitExceeded(
        "DeviceN tint transform sample table",
    ))
}

fn checked_pow(base: usize, exp: usize) -> Option<usize> {
    let mut acc = 1usize;
    for _ in 0..exp {
        acc = acc.checked_mul(base)?;
    }
    Some(acc)
}

fn ccitt_parms_dict(params: &CcittParams) -> Dict {
    let mut d = Dict::new();
    if params.k != 0 {
        d.set("K", params.k);
    }
    if params.end_of_line {
        d.set("EndOfLine", true);
    }
    if params.encoded_byte_align {
        d.set("EncodedByteAlign", true);
    }
    if params.columns != 1728 {
        d.set("Columns", params.columns);
    }
    if params.rows != 0 {
        d.set("Rows", params.rows);
    }
    if !params.end_of_block {
        d.set("EndOfBlock", false);
    }
    if params.black_is_1 {
        d.set("BlackIs1", true);
    }
    if params.damaged_rows_before_error != 0 {
        d.set("DamagedRowsBeforeError", params.damaged_rows_before_error);
    }
    d
}

fn has_adobe_app14(data: &[u8]) -> bool {
    data.windows(7)
        .any(|w| w[0] == 0xFF && w[1] == 0xEE && &w[2..7] == b"Adobe")
        || data
            .windows(9)
            .any(|w| w[0] == 0xFF && w[1] == 0xEE && &w[4..9] == b"Adobe")
}

fn extract_single_channel_8(raster: &Raster) -> Vec<u8> {
    let stride = usize::from(raster.components) + usize::from(raster.has_alpha);
    let stride = stride.max(1);
    let pixels = (raster.width as usize).saturating_mul(raster.height as usize);
    let mut out = Vec::with_capacity(pixels);
    match &raster.samples {
        RasterSamples::Eight(s) => {
            for px in s.chunks_exact(stride).take(pixels) {
                out.push(px[0]);
            }
        }
        RasterSamples::Sixteen(s) => {
            for px in s.chunks_exact(stride).take(pixels) {
                out.push((px[0] >> 8) as u8);
            }
        }
    }
    out.resize(pixels, 0);
    out
}

fn encode_1bit_gray_stream(
    mut dict: Dict,
    width: u32,
    height: u32,
    gray8: &[u8],
) -> Result<Stream, WritePdfError> {
    let row_bytes = width.div_ceil(8) as usize;
    let mut g4_bits = vec![0u8; row_bytes * height as usize];
    let mut raw_bits = vec![0u8; row_bytes * height as usize];
    for y in 0..height as usize {
        for x in 0..width as usize {
            let sample = gray8.get(y * width as usize + x).copied().unwrap_or(255);
            let byte_idx = y * row_bytes + (x / 8);
            let bit = 0x80u8 >> (x % 8);
            if sample < 128 {
                // Black pixel: 1 in CCITT G4, 0 in raw PDF DeviceGray.
                g4_bits[byte_idx] |= bit;
            } else {
                // White pixel: 0 in CCITT G4, 1 in raw PDF DeviceGray.
                raw_bits[byte_idx] |= bit;
            }
        }
    }
    dict.set("BitsPerComponent", 1);
    let flate = encode_flate(&raw_bits, FLATE_LEVEL);
    if let Ok(g4) = encode_ccitt_g4(&g4_bits, width, height)
        && g4.len() + 24 < flate.len()
    {
        dict.set("Filter", Object::name("CCITTFaxDecode"));
        let mut parms = Dict::new();
        parms.set("K", -1);
        parms.set("Columns", width);
        parms.set("Rows", height);
        dict.set("DecodeParms", parms);
        return Ok(Stream::new(dict, g4));
    }
    dict.set("Filter", Object::name("FlateDecode"));
    Ok(Stream::new(dict, flate))
}

fn jpeg_sample_model(space: &ColorSpace) -> Option<SampleModel> {
    match space.kind() {
        ColorSpaceKind::Gray => Some(SampleModel::Gray),
        ColorSpaceKind::Rgb | ColorSpaceKind::Bgr => Some(SampleModel::Rgb),
        ColorSpaceKind::Cmyk => Some(SampleModel::Cmyk),
        ColorSpaceKind::Icc => match space.icc_profile()?.space() {
            IccSpace::Gray => Some(SampleModel::Gray),
            IccSpace::Rgb => Some(SampleModel::Rgb),
            IccSpace::Cmyk => Some(SampleModel::Cmyk),
            _ => None,
        },
        _ => None,
    }
}

fn nonzero_span(lo: f32, hi: f32) -> [f32; 2] {
    if (hi - lo).abs() < 1e-6 {
        [lo, lo + 1.0]
    } else {
        [lo, hi]
    }
}

fn push_coord24(out: &mut Vec<u8>, p: Point, x_range: [f32; 2], y_range: [f32; 2]) {
    const MAX24: f64 = 16_777_215.0;
    let encode = |val: f32, [lo, hi]: [f32; 2]| -> [u8; 3] {
        let t =
            ((f64::from(val) - f64::from(lo)) / (f64::from(hi) - f64::from(lo))).clamp(0.0, 1.0);
        let q = (t * MAX24).round() as u32;
        [(q >> 16) as u8, (q >> 8) as u8, q as u8]
    };
    out.extend_from_slice(&encode(p.x, x_range));
    out.extend_from_slice(&encode(p.y, y_range));
}

fn push_color16(out: &mut Vec<u8>, color: &[f32], ranges: &[[f32; 2]]) {
    for (idx, &[lo, hi]) in ranges.iter().enumerate() {
        let val = color.get(idx).copied().unwrap_or(lo);
        let span = f64::from(hi) - f64::from(lo);
        let t = if span.abs() > 1e-12 {
            ((f64::from(val) - f64::from(lo)) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = (t * 65535.0).round() as u16;
        out.extend_from_slice(&q.to_be_bytes());
    }
}

fn triangle_to_patch_grid(a: Point, b: Point, c: Point) -> [Point; 16] {
    let lerp =
        |p: Point, q: Point, t: f32| Point::new(p.x + (q.x - p.x) * t, p.y + (q.y - p.y) * t);
    let mut grid = [Point::new(0.0, 0.0); 16];
    for row in 0..4 {
        let v = row as f32 / 3.0;
        let left = lerp(a, c, v);
        let right = lerp(b, c, v);
        for col in 0..4 {
            let u = col as f32 / 3.0;
            grid[row * 4 + col] = lerp(left, right, u);
        }
    }
    grid
}

fn hash_stream(stream: &Stream) -> [u8; 32] {
    let mut buf = Vec::new();
    super::objects::print_dict(&mut buf, &stream.dict);
    buf.push(0);
    buf.extend_from_slice(stream.data.stored());
    sha256(&buf)
}

fn hash_object(object: &Object) -> [u8; 32] {
    match object {
        Object::Stream(stream) => hash_stream(stream),
        other => {
            let mut buf = Vec::new();
            super::objects::print(&mut buf, other);
            sha256(&buf)
        }
    }
}
