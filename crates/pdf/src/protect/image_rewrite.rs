//! Whole-document image rewriting: downsampling, recompression, and color conversion with
//! separate settings for color, gray, and 1-bit monochrome images, and separate lossless vs lossy
//! policies.

use std::collections::HashMap;
use std::sync::Arc;

use rupdf_codec::image::encode::{Jpeg2000Quality, jpeg, jpeg2000};
use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_codec::{encode_ccitt_g4, encode_flate};
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind, Converter, ExtraChannels};
use rupdf_core::{CancelToken, Matrix};
use rupdf_display::{Image, ImageKind, ImageRequest, Raster, RasterSamples};

use super::ProtectError;
use super::read;
use crate::content::{
    ContentError, ContentFilter, FilterContext, Operation, PaintTarget, ResourceKind, Step,
    StreamKind, TargetColors, rewrite_pages,
};
use crate::resource::Loader;
use crate::syntax::{Dict, Edit, File, ObjRef, Object, Stream};

/// Compression format used when rewriting an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ImageCompression {
    /// Keep the original compression unless downsampling or color conversion requires re-encoding
    /// (in which case Flate is used).
    #[default]
    Keep,
    /// Lossless Flate compression (`/FlateDecode`) at level `1..=10`.
    Flate(u8),
    /// Lossy JPEG compression (`/DCTDecode`) at quality `1..=100`.
    Jpeg(u8),
    /// JPEG 2000 compression (`/JPXDecode`), lossless or lossy.
    Jpeg2000(Jpeg2000Quality),
    /// Lossless CCITT Group 4 fax compression (`/CCITTFaxDecode`, 1-bit monochrome only).
    CcittG4,
}

/// Whether to keep a rewritten image stream when it turns out larger than the original.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeepLarger {
    /// Keep the original stream whenever the rewritten stream is not strictly smaller (unless
    /// color conversion or downsampling was explicitly required).
    #[default]
    Never,
    /// Always replace with the rewritten stream.
    Always,
}

/// Rewriting settings for one image category (lossless or lossy variant).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ImageSubSettings {
    /// Only downsample when the image's effective DPI on page exceeds this threshold.
    pub threshold_dpi: Option<f32>,
    /// Target DPI when downsampling (must be positive and <= threshold).
    pub target_dpi: Option<f32>,
    /// Compression format to encode with.
    pub compression: ImageCompression,
    /// Optional color space conversion target (`Gray`, `Rgb`, or `Cmyk`).
    pub convert_to: Option<TargetColors>,
    /// Whether to keep a rewritten result that is larger than the original.
    pub keep_larger: KeepLarger,
}

impl Default for ImageSubSettings {
    fn default() -> Self {
        Self {
            threshold_dpi: None,
            target_dpi: None,
            compression: ImageCompression::Keep,
            convert_to: None,
            keep_larger: KeepLarger::Never,
        }
    }
}

/// Settings for one image class (color, gray, or 1-bit monochrome), splitting lossless sources
/// (Flate, Raw, LZW, CCITT, JBIG2, RLE) from lossy sources (JPEG, JPEG 2000).
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct ImageClassSettings {
    /// Settings applied to lossless source images in this class.
    pub lossless: ImageSubSettings,
    /// Settings applied to lossy source images in this class.
    pub lossy: ImageSubSettings,
}

impl ImageClassSettings {
    /// Uses identical settings for both lossless and lossy images in this class.
    #[must_use]
    pub fn uniform(settings: ImageSubSettings) -> Self {
        Self {
            lossless: settings.clone(),
            lossy: settings,
        }
    }
}

/// Options for [`rewrite_images`].
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct ImageRewriteOptions {
    /// Settings for color images (RGB, CMYK, Lab, Indexed, ICC, `DeviceN`).
    pub color: ImageClassSettings,
    /// Settings for grayscale images (more than 1 bit per component).
    pub gray: ImageClassSettings,
    /// Settings for 1-bit monochrome images and 1-bit stencils.
    pub monochrome: ImageClassSettings,
    /// Zero-based page indices to process, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
}

/// Summary of what [`rewrite_images`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ImageRewriteReport {
    /// Total image placements inspected.
    pub images_inspected: usize,
    /// Distinct images rewritten.
    pub images_rewritten: usize,
    /// Total raw stream bytes before rewriting (for rewritten images).
    pub bytes_before: usize,
    /// Total raw stream bytes after rewriting (for rewritten images).
    pub bytes_after: usize,
}

/// Rewrites images across the selected pages according to `options` and returns a new [`File`].
///
/// For shared indirect images used at different sizes across pages, the highest effective DPI
/// across all placements is used so no placement is over-downsampled.
///
/// # Errors
///
/// Fails if any page index is out of range, rewriting fails, or `cancel` is cancelled.
pub fn rewrite_images(
    file: &File,
    loader: &Loader,
    options: &ImageRewriteOptions,
    cancel: &CancelToken,
) -> Result<(File, ImageRewriteReport), ProtectError> {
    cancel.check()?;
    let pages = read::page_list(file, options.pages.as_deref())?;

    // Pass 1: measure maximum effective DPI for every indirect image across all pages.
    let mut probe = DpiProbe::default();
    let mut probe_edit = Edit::new(file);
    rewrite_pages(&mut probe_edit, loader, &pages, &mut probe, cancel)?;

    // Pass 2: rewrite images using the measured max DPI for each indirect image.
    let mut edit = Edit::new(file);
    let mut filter = ImageRewriter {
        options,
        max_dpi: probe.max_dpi,
        rewritten: HashMap::new(),
        report: ImageRewriteReport::default(),
    };
    rewrite_pages(&mut edit, loader, &pages, &mut filter, cancel)?;
    Ok((edit.commit(), filter.report))
}

#[derive(Default)]
struct DpiProbe {
    max_dpi: HashMap<u32, (f32, f32)>,
}

impl ContentFilter for DpiProbe {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        if let Operation::XObject(name) = operation
            && let Some(listed) = context.resource(ResourceKind::XObject, name)
            && let Some(id) = listed.as_reference()
        {
            let file = context.loader().file();
            if let Object::Stream(stream) = file.resolve(&listed)
                && read::name(file, &stream.dict, "Subtype").as_deref() == Some("Image")
                && let Ok(image) = context.loader().image(&stream, &context.resources())
            {
                let dpi = effective_dpi(context.state().ctm, image.width(), image.height());
                let entry = self.max_dpi.entry(id.number).or_insert((0.0, 0.0));
                entry.0 = entry.0.max(dpi.0);
                entry.1 = entry.1.max(dpi.1);
            }
        }
        Ok(Step::Keep)
    }

    fn enters(&self, kind: StreamKind) -> bool {
        kind != StreamKind::SoftMask
    }

    fn needs_position(&self) -> bool {
        true
    }
}

struct ImageRewriter<'a> {
    options: &'a ImageRewriteOptions,
    max_dpi: HashMap<u32, (f32, f32)>,
    rewritten: HashMap<u32, Option<ObjRef>>,
    report: ImageRewriteReport,
}

impl ImageRewriter<'_> {
    fn pick_settings(
        &self,
        file: &File,
        stream: &Stream,
        resources: Option<&Dict>,
        image: &Image,
    ) -> &ImageSubSettings {
        let is_mono = image.bits_per_component() == 1
            && (matches!(image.kind(), ImageKind::Stencil)
                || is_single_channel_gray_space(file, stream, resources, image));
        let is_gray = !is_mono && is_single_channel_gray_space(file, stream, resources, image);
        let class = if is_mono {
            &self.options.monochrome
        } else if is_gray {
            &self.options.gray
        } else {
            &self.options.color
        };
        if is_lossy_stream(file, stream) {
            &class.lossy
        } else {
            &class.lossless
        }
    }

    fn process_image(
        &mut self,
        listed: Option<&Object>,
        stream: &Arc<Stream>,
        context: &mut FilterContext<'_>,
    ) -> Result<Option<Stream>, ContentError> {
        self.report.images_inspected += 1;
        let file = context.loader().file();
        let res = context.resources();
        let Ok(image) = context.loader().image(stream, &res) else {
            return Ok(None);
        };
        let settings = self.pick_settings(file, stream, Some(&res), &image).clone();

        let (dpi_x, dpi_y) = listed
            .and_then(Object::as_reference)
            .and_then(|id| self.max_dpi.get(&id.number).copied())
            .unwrap_or_else(|| effective_dpi(context.state().ctm, image.width(), image.height()));

        let needs_downsample = match (settings.threshold_dpi, settings.target_dpi) {
            (Some(threshold), Some(target)) if target > 0.0 && dpi_x.max(dpi_y) > threshold => {
                Some(target)
            }
            _ => None,
        };
        let needs_recolor =
            settings.convert_to.is_some() && matches!(image.kind(), ImageKind::Color(_));
        let needs_recompress = settings.compression != ImageCompression::Keep;

        if needs_downsample.is_none() && !needs_recolor && !needs_recompress {
            return Ok(None);
        }

        let request = ImageRequest {
            reduce: 0,
            limit: context.loader().limits().max_bitmap,
        };
        let raster = image.decode(request, context.cancel_token())?;
        let mut width = raster.width;
        let mut height = raster.height;
        let is_stencil = matches!(image.kind(), ImageKind::Stencil);

        // Extract 8-bit color samples + optional separate alpha plane.
        let (mut samples, mut alpha, space) =
            extract_8bit_planes(&raster, &image, settings.convert_to, context)?;

        let components = if is_stencil { 1 } else { space.components() };

        // Area-averaging downsampling if above DPI threshold.
        if let Some(target_dpi) = needs_downsample {
            let new_w = ((width as f32) * (target_dpi / dpi_x.max(target_dpi)))
                .round()
                .max(1.0) as u32;
            let new_h = ((height as f32) * (target_dpi / dpi_y.max(target_dpi)))
                .round()
                .max(1.0) as u32;
            if new_w < width || new_h < height {
                samples = downsample_area(&samples, width, height, new_w, new_h, components);
                if let Some(a) = alpha.take() {
                    alpha = Some(downsample_area(&a, width, height, new_w, new_h, 1));
                }
                width = new_w;
                height = new_h;
            }
        }

        let is_mono_output = is_stencil
            || (image.bits_per_component() == 1
                && space.kind() == ColorSpaceKind::Gray
                && settings.convert_to.is_none());

        let dims_changed = width != raster.width || height != raster.height;
        let orig_smask_resolved = file.get(&stream.dict, "SMask");
        let orig_mask_resolved = file.get(&stream.dict, "Mask");
        let has_smask_stream = matches!(orig_smask_resolved, Object::Stream(_));
        let has_explicit_mask_stream = matches!(orig_mask_resolved, Object::Stream(_));
        let has_color_key_mask = matches!(orig_mask_resolved, Object::Array(_));

        // Guard /Matte soft-masked images if dimensions or color space change, since base samples
        // are pre-matted in the original color space.
        if let Object::Stream(ref sm_stream) = orig_smask_resolved
            && sm_stream.dict.contains_key("Matte")
            && (dims_changed || needs_recolor)
        {
            return Ok(None);
        }

        let mut smask_obj = None;
        let mut mask_obj = None;

        if has_color_key_mask {
            let lossless_same = !dims_changed
                && !needs_recolor
                && matches!(
                    settings.compression,
                    ImageCompression::Flate(_) | ImageCompression::Keep
                )
                && image.bits_per_component() == (if is_mono_output { 1 } else { 8 })
                && !stream.dict.contains_key("Decode");
            if lossless_same {
                mask_obj = stream.dict.get("Mask").cloned();
            } else if let Some(alpha_bytes) = alpha {
                let mut mdict = Dict::new();
                mdict.set("Type", Object::name("XObject"));
                mdict.set("Subtype", Object::name("Image"));
                mdict.set("Width", width);
                mdict.set("Height", height);
                mdict.set("BitsPerComponent", 8);
                mdict.set("ColorSpace", Object::name("DeviceGray"));
                mdict.set("Filter", Object::name("FlateDecode"));
                let mref = context.add_object(Stream::new(mdict, encode_flate(&alpha_bytes, 6)));
                smask_obj = Some(mref);
            }
        } else if let Some(alpha_bytes) = alpha {
            let mut mdict = Dict::new();
            mdict.set("Type", Object::name("XObject"));
            mdict.set("Subtype", Object::name("Image"));
            mdict.set("Width", width);
            mdict.set("Height", height);
            mdict.set("BitsPerComponent", 8);
            mdict.set("ColorSpace", Object::name("DeviceGray"));
            mdict.set("Filter", Object::name("FlateDecode"));
            let mref = context.add_object(Stream::new(mdict, encode_flate(&alpha_bytes, 6)));
            smask_obj = Some(mref);
        } else if has_smask_stream {
            if dims_changed {
                let Some(mask_img) = image.soft_mask() else {
                    return Ok(None);
                };
                let Ok(mask_raster) = mask_img.decode(request, context.cancel_token()) else {
                    return Ok(None);
                };
                let m8 = raster_to_u8(&mask_raster, 1);
                let scaled =
                    downsample_area(&m8, mask_raster.width, mask_raster.height, width, height, 1);
                let mut mdict = Dict::new();
                mdict.set("Type", Object::name("XObject"));
                mdict.set("Subtype", Object::name("Image"));
                mdict.set("Width", width);
                mdict.set("Height", height);
                mdict.set("BitsPerComponent", 8);
                mdict.set("ColorSpace", Object::name("DeviceGray"));
                mdict.set("Filter", Object::name("FlateDecode"));
                let mref = context.add_object(Stream::new(mdict, encode_flate(&scaled, 6)));
                smask_obj = Some(mref);
            } else {
                smask_obj = stream.dict.get("SMask").cloned();
            }
        } else if has_explicit_mask_stream {
            // Preserve the explicit 1-bit stencil `/Mask` stream (valid across unit-square sizes
            // per ISO 32000-2, 8.9.6.3).
            mask_obj = stream.dict.get("Mask").cloned();
        }

        // Preserve `/Decode` when compatible with the rewritten samples, inverting samples if the
        // original `/Decode` was an exact `[1 0 ...]` inversion so pixels never double-invert.
        let is_cmyk_jpeg = matches!(settings.compression, ImageCompression::Jpeg(_))
            && space.kind() == ColorSpaceKind::Cmyk
            && !is_mono_output;
        let mut preserved_decode = None;
        let mut invert_encoded_samples = false;
        if !needs_recolor
            && !is_cmyk_jpeg
            && let Some(raw_decode) = stream.dict.get("Decode")
        {
            let nums = read::numbers(file, &stream.dict, "Decode");
            let pairs = nums.as_chunks::<2>().0;
            if pairs.len() == components && nums.len() == components * 2 {
                if pairs.iter().all(|p| *p == [0.0, 1.0]) {
                    preserved_decode = Some(raw_decode.clone());
                } else if pairs.iter().all(|p| *p == [1.0, 0.0]) {
                    preserved_decode = Some(raw_decode.clone());
                    invert_encoded_samples = true;
                }
            }
        }
        if invert_encoded_samples
            && !is_mono_output
            && settings.compression != ImageCompression::CcittG4
        {
            for s in &mut samples {
                *s = 255 - *s;
            }
        }

        let orig_is_jpeg = file
            .stream_filters(stream)
            .iter()
            .any(|f| f.name == "DCTDecode");
        let effective_compression = if settings.compression == ImageCompression::Keep
            && orig_is_jpeg
            && !is_stencil
            && !is_mono_output
        {
            ImageCompression::Jpeg(85)
        } else {
            settings.compression
        };

        let mut new_stream = encode_pdf_image(EncodeImageInput {
            width,
            height,
            samples: &samples,
            space: &space,
            is_stencil,
            is_mono: is_mono_output,
            invert_mono_bits: invert_encoded_samples,
            compression: effective_compression,
            smask: smask_obj,
            mask: mask_obj,
            decode: preserved_decode,
            limit: context.loader().limits().max_bitmap,
        })?;

        for key in ["OC", "Intent", "Interpolate", "StructParent", "Metadata"] {
            if let Some(val) = stream.dict.get(key) {
                new_stream.dict.set(key, val.clone());
            }
        }

        let orig_bytes = stream.data.len();
        let new_bytes = new_stream.data.len();
        if settings.keep_larger == KeepLarger::Never && new_bytes >= orig_bytes {
            return Ok(None);
        }

        self.report.images_rewritten += 1;
        self.report.bytes_before += orig_bytes;
        self.report.bytes_after += new_bytes;
        Ok(Some(new_stream))
    }
}

impl ContentFilter for ImageRewriter<'_> {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        match operation {
            Operation::XObject(name) => {
                let Some(listed) = context.resource(ResourceKind::XObject, name) else {
                    return Ok(Step::Keep);
                };
                let file = context.loader().file();
                let Object::Stream(stream) = file.resolve(&listed) else {
                    return Ok(Step::Keep);
                };
                if read::name(file, &stream.dict, "Subtype").as_deref() != Some("Image") {
                    return Ok(Step::Keep);
                }
                if let Some(id) = listed.as_reference()
                    && let Some(cached) = self.rewritten.get(&id.number)
                {
                    return Ok(match cached {
                        Some(new_ref) => {
                            let new_name =
                                context.add_resource(ResourceKind::XObject, (*new_ref).into());
                            Step::Replace(vec![Operation::XObject(new_name)])
                        }
                        None => Step::Keep,
                    });
                }
                let made = self.process_image(Some(&listed), &stream, context)?;
                match made {
                    Some(new_stream) => {
                        let obj = context.add_object(new_stream);
                        if let Some(id) = listed.as_reference() {
                            self.rewritten.insert(id.number, obj.as_reference());
                        }
                        let new_name = context.add_resource(ResourceKind::XObject, obj);
                        Ok(Step::Replace(vec![Operation::XObject(new_name)]))
                    }
                    None => {
                        if let Some(id) = listed.as_reference() {
                            self.rewritten.insert(id.number, None);
                        }
                        Ok(Step::Keep)
                    }
                }
            }
            Operation::InlineImage(stream) => match self.process_image(None, stream, context)? {
                Some(new_stream) => {
                    let needs_xobj = ["SMask", "Mask", "OC", "Metadata"]
                        .iter()
                        .any(|k| new_stream.dict.contains_key(k));
                    if needs_xobj {
                        let obj = context.add_object(new_stream);
                        let name = context.add_resource(ResourceKind::XObject, obj);
                        Ok(Step::Replace(vec![Operation::XObject(name)]))
                    } else {
                        Ok(Step::Replace(vec![Operation::InlineImage(Arc::new(
                            new_stream,
                        ))]))
                    }
                }
                None => Ok(Step::Keep),
            },
            _ => Ok(Step::Keep),
        }
    }

    fn enters(&self, kind: StreamKind) -> bool {
        kind != StreamKind::SoftMask
    }

    fn needs_position(&self) -> bool {
        false
    }
}

fn effective_dpi(ctm: Matrix, width: u32, height: u32) -> (f32, f32) {
    let ux = f64::from(ctm.a).hypot(f64::from(ctm.b)) as f32;
    let uy = f64::from(ctm.c).hypot(f64::from(ctm.d)) as f32;
    let dpi_x = if ux > 1e-3 {
        (width as f32) * 72.0 / ux
    } else {
        0.0
    };
    let dpi_y = if uy > 1e-3 {
        (height as f32) * 72.0 / uy
    } else {
        0.0
    };
    (dpi_x, dpi_y)
}

fn is_lossy_stream(file: &File, stream: &Stream) -> bool {
    file.stream_filters(stream)
        .iter()
        .any(|f| f.name == "DCTDecode" || f.name == "JPXDecode")
}

fn is_single_channel_gray_space(
    file: &File,
    stream: &Stream,
    resources: Option<&Dict>,
    image: &Image,
) -> bool {
    if image.color_space().is_some_and(|cs| {
        matches!(cs.kind(), ColorSpaceKind::Gray | ColorSpaceKind::CalGray)
            || (cs.kind() == ColorSpaceKind::Icc && cs.components() == 1)
    }) {
        return true;
    }
    let Some(raw_cs) = stream.dict.get("ColorSpace") else {
        return false;
    };
    let resolved_cs = match file.resolve(raw_cs) {
        Object::Name(cs_name) => resources
            .and_then(|res| file.get(res, "ColorSpace").as_dict().cloned())
            .and_then(|cs_dict| cs_dict.get_bytes(cs_name.as_bytes()).cloned())
            .map_or(Object::Name(cs_name), |v| file.resolve(&v)),
        other => other,
    };
    if let Some(arr) = resolved_cs.as_array()
        && arr
            .first()
            .and_then(|o| file.resolve(o).as_name().cloned())
            .is_some_and(|n| n == "ICCBased")
        && let Some(profile_obj) = arr.get(1)
        && let Some(profile_dict) = file.resolve(profile_obj).as_dict()
    {
        return file.get(profile_dict, "N").as_int() == Some(1);
    }
    false
}

type ExtractedPlanes = (Vec<u8>, Option<Vec<u8>>, ColorSpace);

fn extract_8bit_planes(
    raster: &Raster,
    image: &Image,
    convert_to: Option<TargetColors>,
    context: &FilterContext<'_>,
) -> Result<ExtractedPlanes, ContentError> {
    let pixels = (raster.width as usize).saturating_mul(raster.height as usize);
    let src_ch = usize::from(raster.components);
    let total_ch = src_ch + usize::from(raster.has_alpha);

    let mut color = Vec::with_capacity(pixels * src_ch);
    let mut alpha = raster.has_alpha.then(|| Vec::with_capacity(pixels));
    match &raster.samples {
        RasterSamples::Eight(samples) => {
            for pixel in samples.chunks_exact(total_ch) {
                color.extend_from_slice(&pixel[..src_ch]);
                if let Some(a) = &mut alpha {
                    a.push(pixel[src_ch]);
                }
            }
        }
        RasterSamples::Sixteen(samples) => {
            for pixel in samples.chunks_exact(total_ch) {
                for &s in &pixel[..src_ch] {
                    color.push((s >> 8) as u8);
                }
                if let Some(a) = &mut alpha {
                    a.push((pixel[src_ch] >> 8) as u8);
                }
            }
        }
    }

    let orig_space = match image.kind() {
        ImageKind::Color(space) => space.clone(),
        ImageKind::Stencil => return Ok((color, alpha, ColorSpace::device_gray())),
    };

    let target_space = match convert_to {
        Some(TargetColors::Gray) => ColorSpace::device_gray(),
        Some(TargetColors::Rgb) => ColorSpace::device_rgb(),
        Some(TargetColors::Cmyk) => ColorSpace::device_cmyk(),
        None => {
            // Normalize non-device spaces (Indexed, Separation, Lab, CalRGB) when encoding to JPEG/JP2.
            if matches!(
                orig_space.kind(),
                ColorSpaceKind::Gray | ColorSpaceKind::Rgb | ColorSpaceKind::Cmyk
            ) {
                return Ok((color, alpha, orig_space));
            }
            if orig_space.components() == 1
                && matches!(
                    orig_space.kind(),
                    ColorSpaceKind::Icc | ColorSpaceKind::CalGray
                )
            {
                ColorSpace::device_gray()
            } else {
                ColorSpace::device_rgb()
            }
        }
    };

    let params: ColorParams = context.state().color_params(PaintTarget::Fill);
    let defaults = context.default_color_spaces();
    let from = defaults.resolve(&orig_space);
    let to = defaults.resolve(&target_space);
    let converter = Converter::new(&from, &to, params)
        .map_err(|_| ContentError::Unsupported("nested color space during image rewrite"))?;
    let mut converted = vec![0_u8; pixels * target_space.components()];
    converter.convert_pixels_8(&color, &mut converted, ExtraChannels::default());
    Ok((converted, alpha, target_space))
}

fn raster_to_u8(raster: &Raster, ch: usize) -> Vec<u8> {
    let total = usize::from(raster.components) + usize::from(raster.has_alpha);
    match &raster.samples {
        RasterSamples::Eight(s) if total == ch => s.clone(),
        RasterSamples::Eight(s) => s
            .chunks_exact(total)
            .flat_map(|p| &p[..ch.min(p.len())])
            .copied()
            .collect(),
        RasterSamples::Sixteen(s) => s
            .chunks_exact(total)
            .flat_map(|p| p[..ch.min(p.len())].iter().map(|&v| (v >> 8) as u8))
            .collect(),
    }
}

/// Area-averaging box-filter downsampler for 8-bit interleaved pixel buffers.
fn downsample_area(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    channels: usize,
) -> Vec<u8> {
    let (sw, sh) = (src_w as usize, src_h as usize);
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    let mut dst = vec![0_u8; dw * dh * channels];
    let scale_x = sw as f64 / dw as f64;
    let scale_y = sh as f64 / dh as f64;
    let mut accum = vec![0.0_f64; channels];

    for dy in 0..dh {
        let y0 = dy as f64 * scale_y;
        let y1 = (dy + 1) as f64 * scale_y;
        let iy0 = (y0.floor() as usize).min(sh.saturating_sub(1));
        let iy1 = (y1.ceil() as usize).min(sh);
        for dx in 0..dw {
            let x0 = dx as f64 * scale_x;
            let x1 = (dx + 1) as f64 * scale_x;
            let ix0 = (x0.floor() as usize).min(sw.saturating_sub(1));
            let ix1 = (x1.ceil() as usize).min(sw);

            accum.fill(0.0);
            let mut total_w = 0.0_f64;
            for sy in iy0..iy1 {
                let wy = ((sy + 1) as f64).min(y1) - (sy as f64).max(y0);
                if wy <= 0.0 {
                    continue;
                }
                for sx in ix0..ix1 {
                    let wx = ((sx + 1) as f64).min(x1) - (sx as f64).max(x0);
                    let w = wx * wy;
                    if w <= 0.0 {
                        continue;
                    }
                    total_w += w;
                    let base = (sy * sw + sx) * channels;
                    if let Some(pixel) = src.get(base..base + channels) {
                        for (acc, &val) in accum.iter_mut().zip(pixel) {
                            *acc += f64::from(val) * w;
                        }
                    }
                }
            }
            let out_base = (dy * dw + dx) * channels;
            if let Some(out_pixel) = dst.get_mut(out_base..out_base + channels) {
                for (slot, &sum) in out_pixel.iter_mut().zip(&accum) {
                    *slot = if total_w > 0.0 {
                        (sum / total_w).round().clamp(0.0, 255.0) as u8
                    } else {
                        0
                    };
                }
            }
        }
    }
    dst
}

struct EncodeImageInput<'a> {
    width: u32,
    height: u32,
    samples: &'a [u8],
    space: &'a ColorSpace,
    is_stencil: bool,
    is_mono: bool,
    invert_mono_bits: bool,
    compression: ImageCompression,
    smask: Option<Object>,
    mask: Option<Object>,
    decode: Option<Object>,
    limit: usize,
}

fn encode_pdf_image(input: EncodeImageInput<'_>) -> Result<Stream, ContentError> {
    let EncodeImageInput {
        width,
        height,
        samples,
        space,
        is_stencil,
        is_mono,
        invert_mono_bits,
        compression,
        smask,
        mask,
        decode,
        limit,
    } = input;
    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Image"));
    dict.set("Width", width);
    dict.set("Height", height);
    if is_stencil {
        dict.set("ImageMask", true);
    } else {
        let cs_name = match space.kind() {
            ColorSpaceKind::Gray => "DeviceGray",
            ColorSpaceKind::Cmyk => "DeviceCMYK",
            _ => "DeviceRGB",
        };
        dict.set("ColorSpace", Object::name(cs_name));
    }
    if let Some(sm) = smask
        && !is_stencil
    {
        dict.set("SMask", sm);
    } else if let Some(m) = mask
        && !is_stencil
    {
        dict.set("Mask", m);
    }
    if let Some(dec) = decode {
        dict.set("Decode", dec);
    }

    // 1-bit encoding path (CCITT Group 4 or 1-bit Flate).
    if is_mono || compression == ImageCompression::CcittG4 {
        let row_bytes = (width as usize).div_ceil(8);
        let mut ccitt_bits = vec![0_u8; row_bytes * height as usize];
        let mut flate_bits = vec![0_u8; row_bytes * height as usize];
        let stride_ch = if is_stencil { 1 } else { space.components() };
        for y in 0..height as usize {
            for x in 0..width as usize {
                let idx = (y * width as usize + x) * stride_ch;
                let luma = if stride_ch >= 3 {
                    let r = u32::from(samples.get(idx).copied().unwrap_or(255));
                    let g = u32::from(samples.get(idx + 1).copied().unwrap_or(255));
                    let b = u32::from(samples.get(idx + 2).copied().unwrap_or(255));
                    ((299 * r + 587 * g + 114 * b) / 1000) as u8
                } else {
                    samples.get(idx).copied().unwrap_or(255)
                };
                let mut is_black = if is_stencil { luma >= 128 } else { luma < 128 };
                if invert_mono_bits {
                    is_black = !is_black;
                }
                let byte_i = y * row_bytes + x / 8;
                let bit = 0x80_u8 >> (x % 8);
                if is_black {
                    // CCITT G4 encoder takes 1 = black.
                    ccitt_bits[byte_i] |= bit;
                } else {
                    // PDF DeviceGray / ImageMask raw bits take 1 = white / unpainted.
                    flate_bits[byte_i] |= bit;
                }
            }
        }
        dict.set("BitsPerComponent", 1);
        if compression == ImageCompression::CcittG4 {
            let encoded = encode_ccitt_g4(&ccitt_bits, width, height)
                .map_err(|_| ContentError::Unsupported("CCITT G4 encoding failed"))?;
            let mut parms = Dict::new();
            parms.set("K", -1);
            parms.set("Columns", width);
            parms.set("Rows", height);
            parms.set("BlackIs1", false);
            dict.set("Filter", Object::name("CCITTFaxDecode"));
            dict.set("DecodeParms", parms);
            return Ok(Stream::new(dict, encoded));
        }
        let level = match compression {
            ImageCompression::Flate(lvl) => lvl.clamp(1, 10),
            _ => 6,
        };
        dict.set("Filter", Object::name("FlateDecode"));
        return Ok(Stream::new(dict, encode_flate(&flate_bits, level)));
    }

    dict.set("BitsPerComponent", 8);
    let model = match space.kind() {
        ColorSpaceKind::Gray => SampleModel::Gray,
        ColorSpaceKind::Cmyk => SampleModel::Cmyk,
        _ => SampleModel::Rgb,
    };

    match compression {
        ImageCompression::Jpeg(quality) => {
            let mut img = ImageData::new(width, height, 8, model.clone(), AlphaMode::None, limit)
                .map_err(|_| ContentError::LimitExceeded("image too large for JPEG"))?;
            if model == SampleModel::Cmyk {
                // Adobe CMYK JPEG uses 255 = no ink (inverted).
                for (dst, &src) in img.data.iter_mut().zip(samples) {
                    *dst = 255 - src;
                }
                dict.set(
                    "Decode",
                    vec![
                        Object::Int(1),
                        Object::Int(0),
                        Object::Int(1),
                        Object::Int(0),
                        Object::Int(1),
                        Object::Int(0),
                        Object::Int(1),
                        Object::Int(0),
                    ],
                );
            } else {
                let copy_len = img.data.len().min(samples.len());
                img.data[..copy_len].copy_from_slice(&samples[..copy_len]);
            }
            let encoded = jpeg(&img, quality.clamp(1, 100))
                .map_err(|_| ContentError::Unsupported("JPEG encoding failed"))?;
            dict.set("Filter", Object::name("DCTDecode"));
            Ok(Stream::new(dict, encoded))
        }
        ImageCompression::Jpeg2000(quality) => {
            let mut img = ImageData::new(width, height, 8, model, AlphaMode::None, limit)
                .map_err(|_| ContentError::LimitExceeded("image too large for JPEG 2000"))?;
            let copy_len = img.data.len().min(samples.len());
            img.data[..copy_len].copy_from_slice(&samples[..copy_len]);
            let encoded = jpeg2000(&img, quality)
                .map_err(|_| ContentError::Unsupported("JPEG 2000 encoding failed"))?;
            dict.set("Filter", Object::name("JPXDecode"));
            Ok(Stream::new(dict, encoded))
        }
        ImageCompression::Flate(level) => {
            dict.set("Filter", Object::name("FlateDecode"));
            Ok(Stream::new(dict, encode_flate(samples, level.clamp(1, 10))))
        }
        ImageCompression::Keep | ImageCompression::CcittG4 => {
            dict.set("Filter", Object::name("FlateDecode"));
            Ok(Stream::new(dict, encode_flate(samples, 6)))
        }
    }
}

#[cfg(test)]
mod tests {
    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use super::*;
    use crate::protect::testing::{page_file, stream};
    use crate::resource::LoaderOptions;

    #[test]
    fn downsamples_and_recompresses_color_image_separately() {
        // 8x8 RGB image drawn in a 1x1 inch (72x72 pt) box => 8 DPI; place in 1.44x1.44 pt box => 400 DPI!
        let pixels = "RGB".repeat(64);
        let img = stream(
            "/Type/XObject/Subtype/Image/Width 8/Height 8/BitsPerComponent 8/ColorSpace/DeviceRGB",
            &pixels,
        );
        let file = page_file(
            "/Resources<</XObject<</Im1 5 0 R>>>>",
            "q 1.44 0 0 1.44 0 0 cm /Im1 Do Q",
            &format!("5 0 obj{img}endobj"),
        );
        let loader = Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        );
        let opts = ImageRewriteOptions {
            color: ImageClassSettings::uniform(ImageSubSettings {
                threshold_dpi: Some(300.0),
                target_dpi: Some(200.0),
                compression: ImageCompression::Flate(6),
                convert_to: Some(TargetColors::Gray),
                keep_larger: KeepLarger::Always,
            }),
            ..ImageRewriteOptions::default()
        };
        let (out, report) =
            rewrite_images(&file, &loader, &opts, &CancelToken::default()).expect("rewrites");
        assert_eq!(report.images_rewritten, 1);

        let res = read::page_resources(&out, &out.page(0).expect("page"));
        let xobjs = read::dict(&out, &res, "XObject");
        let new_obj = xobjs.iter().next().expect("xobj").1;
        let Object::Stream(new_stream) = out.resolve(new_obj) else {
            panic!("expected image stream");
        };
        assert_eq!(read::int(&out, &new_stream.dict, "Width"), Some(4));
        assert_eq!(read::int(&out, &new_stream.dict, "Height"), Some(4));
        assert_eq!(
            read::name(&out, &new_stream.dict, "ColorSpace").as_deref(),
            Some("DeviceGray")
        );
    }

    #[test]
    fn ccitt_g4_preserves_black_and_white_pixels() {
        // 8x1 1-bit DeviceGray image: first 4 pixels black (0), last 4 pixels white (1) => 0x0F.
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Image"));
        dict.set("Width", 8);
        dict.set("Height", 1);
        dict.set("BitsPerComponent", 1);
        dict.set("ColorSpace", Object::name("DeviceGray"));
        let mut edit = Edit::new(&page_file("", "", ""));
        let img_ref = edit.add(Stream::new(dict, vec![0x0F_u8]));
        let mut xobjs = Dict::new();
        xobjs.set("Im1", img_ref);
        let mut res = Dict::new();
        res.set("XObject", xobjs);
        let content_ref = edit.add(Stream::new(
            Dict::new(),
            b"q 8 0 0 1 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = edit.file().page(0).expect("page").id().expect("id");
        edit.update_dict(page_id, |d| {
            d.set("Resources", res);
            d.set("Contents", content_ref);
        })
        .expect("updates");
        let file = edit.commit();
        let loader = Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        );
        let opts = ImageRewriteOptions {
            monochrome: ImageClassSettings::uniform(ImageSubSettings {
                compression: ImageCompression::CcittG4,
                keep_larger: KeepLarger::Always,
                ..ImageSubSettings::default()
            }),
            ..ImageRewriteOptions::default()
        };
        let (out, report) =
            rewrite_images(&file, &loader, &opts, &CancelToken::default()).expect("rewrites");
        assert_eq!(report.images_rewritten, 1);
        let out_loader = loader.with_file(out.clone());
        let res = read::page_resources(&out, &out.page(0).expect("p"));
        let xobjs = read::dict(&out, &res, "XObject");
        let Object::Stream(stream) = out.resolve(xobjs.iter().next().expect("xobj").1) else {
            panic!("stream");
        };
        assert_eq!(
            read::name(&out, &stream.dict, "Filter").as_deref(),
            Some("CCITTFaxDecode")
        );
        let decoded = out_loader
            .image(&stream, &res)
            .expect("loads")
            .decode(
                ImageRequest {
                    reduce: 0,
                    limit: 1024,
                },
                &CancelToken::default(),
            )
            .expect("decodes");
        let RasterSamples::Eight(samples) = &decoded.samples else {
            panic!("expected 8-bit");
        };
        assert_eq!(&samples[..4], &[0, 0, 0, 0]);
        assert_eq!(&samples[4..8], &[255, 255, 255, 255]);
    }

    #[test]
    fn rewrite_preserves_explicit_mask_oc_and_decode_without_double_inversion() {
        let mut edit = Edit::new(&page_file("", "", ""));

        let mut ocg = Dict::new();
        ocg.set("Type", Object::name("OCG"));
        ocg.set("Name", crate::syntax::PdfString::from_text("Layer1"));
        let ocg_ref = edit.add(ocg);

        let mut stencil_dict = Dict::new();
        stencil_dict.set("Type", Object::name("XObject"));
        stencil_dict.set("Subtype", Object::name("Image"));
        stencil_dict.set("Width", 2);
        stencil_dict.set("Height", 1);
        stencil_dict.set("BitsPerComponent", 1);
        stencil_dict.set("ImageMask", true);
        let mask_ref = edit.add(Stream::new(stencil_dict, vec![0x80_u8]));

        // 2x1 8-bit Gray image with /Decode [1 0] (0 -> white 255, 200 -> dark 55), /Mask, /OC.
        let mut img_dict = Dict::new();
        img_dict.set("Type", Object::name("XObject"));
        img_dict.set("Subtype", Object::name("Image"));
        img_dict.set("Width", 2);
        img_dict.set("Height", 1);
        img_dict.set("BitsPerComponent", 8);
        img_dict.set("ColorSpace", Object::name("DeviceGray"));
        img_dict.set("Decode", vec![Object::Int(1), Object::Int(0)]);
        img_dict.set("Mask", mask_ref);
        img_dict.set("OC", ocg_ref);
        img_dict.set("Interpolate", true);
        let img_ref = edit.add(Stream::new(img_dict, vec![0_u8, 200_u8]));

        let mut xobjs = Dict::new();
        xobjs.set("Im1", img_ref);
        let mut res = Dict::new();
        res.set("XObject", xobjs);
        let content_ref = edit.add(Stream::new(
            Dict::new(),
            b"q 20 0 0 10 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = edit.file().page(0).expect("page").id().expect("id");
        edit.update_dict(page_id, |d| {
            d.set("Resources", res);
            d.set("Contents", content_ref);
        })
        .expect("updates");
        let file = edit.commit();

        let loader = Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        );
        let opts = ImageRewriteOptions {
            gray: ImageClassSettings::uniform(ImageSubSettings {
                compression: ImageCompression::Flate(6),
                keep_larger: KeepLarger::Always,
                ..ImageSubSettings::default()
            }),
            ..ImageRewriteOptions::default()
        };
        let (out, report) =
            rewrite_images(&file, &loader, &opts, &CancelToken::default()).expect("rewrites");
        assert_eq!(report.images_rewritten, 1);

        let res = read::page_resources(&out, &out.page(0).expect("p"));
        let xobjs = read::dict(&out, &res, "XObject");
        let Object::Stream(rewritten) = out.resolve(xobjs.iter().next().expect("xobj").1) else {
            panic!("expected image stream");
        };
        assert_eq!(rewritten.dict.get("Mask"), Some(&Object::from(mask_ref)));
        assert_eq!(rewritten.dict.get("OC"), Some(&Object::from(ocg_ref)));
        assert_eq!(rewritten.dict.get("Interpolate"), Some(&Object::Bool(true)));
        assert_eq!(
            read::numbers(&out, &rewritten.dict, "Decode"),
            vec![1.0, 0.0]
        );

        // Decoded pixel values must match the original [255, 55] (no double inversion).
        let out_loader = loader.with_file(out);
        let decoded = out_loader
            .image(&rewritten, &res)
            .expect("loads rewritten")
            .decode(
                ImageRequest {
                    reduce: 0,
                    limit: 1024,
                },
                &CancelToken::default(),
            )
            .expect("decodes rewritten");
        let RasterSamples::Eight(samples) = &decoded.samples else {
            panic!("8-bit");
        };
        assert_eq!(samples, &[255, 55]);
    }

    #[test]
    fn downsampled_jpeg_with_keep_stays_dctdecode_and_keep_larger_never_holds_on_all_paths() {
        use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};

        let raw = ImageData {
            width: 32,
            height: 32,
            bits_per_component: 8,
            model: SampleModel::Rgb,
            alpha: AlphaMode::None,
            stride: 32 * 3,
            data: (0..(32 * 32 * 3)).map(|i| ((i * 37) % 251) as u8).collect(),
            icc: None,
            dpi: None,
            orientation: 1,
        };
        let jpg_bytes = jpeg(&raw, 95).expect("encodes jpeg");

        let mut img_dict = Dict::new();
        img_dict.set("Type", Object::name("XObject"));
        img_dict.set("Subtype", Object::name("Image"));
        img_dict.set("Width", 32);
        img_dict.set("Height", 32);
        img_dict.set("BitsPerComponent", 8);
        img_dict.set("ColorSpace", Object::name("DeviceRGB"));
        img_dict.set("Filter", Object::name("DCTDecode"));

        let mut edit = Edit::new(&page_file("", "", ""));
        let img_ref = edit.add(Stream::new(img_dict, jpg_bytes));
        let mut xobjs = Dict::new();
        xobjs.set("Im1", img_ref);
        let mut res = Dict::new();
        res.set("XObject", xobjs);
        // 32 px in 3.2 pt => 720 DPI!
        let content_ref = edit.add(Stream::new(
            Dict::new(),
            b"q 3.2 0 0 3.2 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = edit.file().page(0).expect("page").id().expect("id");
        edit.update_dict(page_id, |d| {
            d.set("Resources", res);
            d.set("Contents", content_ref);
        })
        .expect("updates");
        let file = edit.commit();

        let loader = Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        );

        // 1. Downsample with ImageCompression::Keep -> must stay DCTDecode (JPEG), not Flate!
        let opts_keep = ImageRewriteOptions {
            color: ImageClassSettings::uniform(ImageSubSettings {
                threshold_dpi: Some(300.0),
                target_dpi: Some(150.0),
                compression: ImageCompression::Keep,
                convert_to: None,
                keep_larger: KeepLarger::Always,
            }),
            ..ImageRewriteOptions::default()
        };
        let (out_keep, rep_keep) =
            rewrite_images(&file, &loader, &opts_keep, &CancelToken::default()).expect("rewrites");
        assert_eq!(rep_keep.images_rewritten, 1);
        let out_res = read::page_resources(&out_keep, &out_keep.page(0).expect("p"));
        let out_xobjs = read::dict(&out_keep, &out_res, "XObject");
        let Object::Stream(rewritten) = out_keep.resolve(out_xobjs.iter().next().expect("xobj").1)
        else {
            panic!("stream");
        };
        assert_eq!(
            read::name(&out_keep, &rewritten.dict, "Filter").as_deref(),
            Some("DCTDecode"),
            "ImageCompression::Keep on DCTDecode must re-encode as JPEG"
        );

        // 2. KeepLarger::Never must skip rewriting even when recolor/downsample would enlarge a tiny stream!
        let mut tiny_edit = Edit::new(&page_file("", "", ""));
        let mut tiny_dict = Dict::new();
        tiny_dict.set("Type", Object::name("XObject"));
        tiny_dict.set("Subtype", Object::name("Image"));
        tiny_dict.set("Width", 2);
        tiny_dict.set("Height", 2);
        tiny_dict.set("BitsPerComponent", 8);
        tiny_dict.set("ColorSpace", Object::name("DeviceGray"));
        // Only 4 raw bytes; Flate or JPEG header is > 4 bytes!
        let tiny_ref = tiny_edit.add(Stream::new(tiny_dict, vec![10, 20, 30, 40]));
        let mut tx = Dict::new();
        tx.set("Im1", tiny_ref);
        let mut tres = Dict::new();
        tres.set("XObject", tx);
        let tcontent = tiny_edit.add(Stream::new(
            Dict::new(),
            b"q 0.1 0 0 0.1 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let tpid = tiny_edit.file().page(0).expect("p").id().expect("id");
        tiny_edit
            .update_dict(tpid, |d| {
                d.set("Resources", tres);
                d.set("Contents", tcontent);
            })
            .expect("updates");
        let tiny_file = tiny_edit.commit();
        let tiny_loader = loader.with_file(tiny_file.clone());
        let opts_never = ImageRewriteOptions {
            gray: ImageClassSettings::uniform(ImageSubSettings {
                threshold_dpi: Some(100.0),
                target_dpi: Some(72.0),
                compression: ImageCompression::Flate(6),
                convert_to: Some(TargetColors::Rgb),
                keep_larger: KeepLarger::Never,
            }),
            ..ImageRewriteOptions::default()
        };
        let (_out_never, rep_never) = rewrite_images(
            &tiny_file,
            &tiny_loader,
            &opts_never,
            &CancelToken::default(),
        )
        .expect("rewrites");
        assert_eq!(
            rep_never.images_rewritten, 0,
            "KeepLarger::Never must keep original when rewritten stream is >= original"
        );
    }

    #[test]
    fn icc_based_n1_image_is_classified_as_grayscale() {
        use rupdf_color::IccVersion;

        let gray_icc = ColorSpace::device_gray()
            .to_icc(IccVersion::V2)
            .expect("gray icc");
        let mut edit = Edit::new(&page_file("", "", ""));
        let mut icc_dict = Dict::new();
        icc_dict.set("N", 1);
        icc_dict.set("Alternate", Object::name("DeviceGray"));
        let icc_ref = edit.add(Stream::new(icc_dict, gray_icc));

        let mut img_dict = Dict::new();
        img_dict.set("Type", Object::name("XObject"));
        img_dict.set("Subtype", Object::name("Image"));
        img_dict.set("Width", 4);
        img_dict.set("Height", 4);
        img_dict.set("BitsPerComponent", 8);
        img_dict.set(
            "ColorSpace",
            vec![Object::name("ICCBased"), Object::Reference(icc_ref)],
        );
        let img_ref = edit.add(Stream::new(img_dict, vec![128_u8; 16]));

        let mut xobjs = Dict::new();
        xobjs.set("Im1", img_ref);
        let mut res = Dict::new();
        res.set("XObject", xobjs);
        let content_ref = edit.add(Stream::new(
            Dict::new(),
            b"q 0.5 0 0 0.5 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = edit.file().page(0).expect("p").id().expect("id");
        edit.update_dict(page_id, |d| {
            d.set("Resources", res);
            d.set("Contents", content_ref);
        })
        .expect("updates");
        let file = edit.commit();

        let loader = Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        );
        // Only enable gray settings (leave color settings as no-op!) to verify /ICCBased /N 1
        // selects `gray` and stays 1-component DeviceGray rather than 3-component RGB.
        let opts = ImageRewriteOptions {
            gray: ImageClassSettings::uniform(ImageSubSettings {
                threshold_dpi: Some(300.0),
                target_dpi: Some(150.0),
                compression: ImageCompression::Flate(6),
                convert_to: None,
                keep_larger: KeepLarger::Always,
            }),
            ..ImageRewriteOptions::default()
        };
        let (out, rep) =
            rewrite_images(&file, &loader, &opts, &CancelToken::default()).expect("rewrites");
        assert_eq!(rep.images_rewritten, 1);
        let out_res = read::page_resources(&out, &out.page(0).expect("p"));
        let out_xobjs = read::dict(&out, &out_res, "XObject");
        let Object::Stream(rewritten) = out.resolve(out_xobjs.iter().next().expect("xobj").1)
        else {
            panic!("stream");
        };
        assert_eq!(
            read::name(&out, &rewritten.dict, "ColorSpace").as_deref(),
            Some("DeviceGray")
        );
    }
}
