//! JNI entry points for graphics primitives: `Pixmap`, `Bitmap`, `ColorSpace`,
//! `DefaultColorSpaces`, `Separation`, `Font`, `Image`, `Shade`, `Path`, `StrokeState`, `Text`,
//! and `Device` implementations (`DrawDevice`, `DisplayListDevice`, `BBoxDevice`), plus Android
//! `Bitmap` pixel rendering helpers.

use std::fs;
use std::sync::{Arc, Mutex};

use jni::EnvUnowned;
use jni::objects::{JByteArray, JByteBuffer, JClass, JFloatArray, JIntArray, JString};
use jni::sys::{jboolean, jfloat, jint, jlong};
use rupdf_codec::image::encode::{jpeg as encode_jpeg, png as encode_png};
use rupdf_codec::image::{AlphaMode, DecodeOptions, ImageData, SampleModel, decode_image};
use rupdf_color::{
    ColorSpace, ColorSpaceKind, DefaultColorSpaces, SeparationBehavior, Separations,
};
use rupdf_core::{
    CancelToken, ColorRgba8, IntRect, Limits, Matrix, Path, PathSegment, Point, Rect,
};
use rupdf_display::{
    BlendMode, BoundsDevice, ColorFunction, Device, DisplayList, Event, FillRule, Group, Image,
    ImageKind, ImageRequest, ImageSource, ImageSourceError, LineCap, LineJoin, Paint, Raster,
    RasterSamples, Shading, ShadingKind, StrokeStyle, Text, TextFont, TextSpan,
};
use rupdf_font::{Font, FontLibrary, GlyphId, WritingMode};
use rupdf_render::{
    AlphaChannel, Background, Depth, Halftone, PixelFormat, Pixmap, RasterDevice, RenderOptions,
    Samples,
};
use serde::Serialize;

use crate::convert::{
    color_params_from_codes, color_space_from_code, index_from_jint, matrix_from_coords,
    new_byte_array, new_float_array, new_int_array, new_jstring, read_bytes, read_floats,
    read_string, rect_from_coords, rect_to_array, to_json_jstring, usize_to_jint,
};
use crate::error::{BindingResult, JniBindingError, ThrowRuPdfException};
use crate::handles::{HandleEntry, NativeDeviceKind, global_handles};

/// Static [`ImageSource`] backed by an already decoded [`Raster`].
struct StaticRasterSource {
    raster: Arc<Raster>,
}

impl ImageSource for StaticRasterSource {
    fn decode(
        &self,
        _request: ImageRequest,
        _cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        Ok(Arc::clone(&self.raster))
    }
}

/// Linear two-stop gradient [`ColorFunction`] for binding-constructed shadings.
struct LinearGradientFn {
    start_color: Vec<f32>,
    end_color: Vec<f32>,
}

impl ColorFunction for LinearGradientFn {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let t = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
        for (idx, slot) in output.iter_mut().enumerate() {
            let a = self.start_color.get(idx).copied().unwrap_or(0.0);
            let b = self.end_color.get(idx).copied().unwrap_or(a);
            *slot = a + (b - a) * t;
        }
    }
}

// ---------------------------------------------------------------------------
// ColorSpace, DefaultColorSpaces, Separation
// ---------------------------------------------------------------------------

/// Creates a device color space (`0`=Gray, `1`=RGB, `2`=BGR, `3`=CMYK).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_colorSpaceDevice<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    code: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let cs = color_space_from_code(code);
            Ok(global_handles().insert(HandleEntry::ColorSpace(Arc::new(cs))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a `ColorSpace` from raw ICC profile bytes and component count.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_colorSpaceFromIcc<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    profile: JByteArray<'local>,
    components: jint,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let bytes = read_bytes(env, &profile, "profile")?;
            let comps = index_from_jint(components, "components")?;
            let cs = ColorSpace::from_icc(&bytes, comps)?;
            Ok(global_handles().insert(HandleEntry::ColorSpace(Arc::new(cs))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the component count of a `ColorSpace`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_colorSpaceComponents<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let cs = global_handles().color_space(handle)?;
            Ok(usize_to_jint(cs.components()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the family name of a `ColorSpace`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_colorSpaceName<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let cs = global_handles().color_space(handle)?;
            let name = match cs.kind() {
                ColorSpaceKind::Gray => "DeviceGray",
                ColorSpaceKind::Rgb => "DeviceRGB",
                ColorSpaceKind::Bgr => "DeviceBGR",
                ColorSpaceKind::Cmyk => "DeviceCMYK",
                ColorSpaceKind::Lab => "Lab",
                ColorSpaceKind::CalGray => "CalGray",
                ColorSpaceKind::CalRgb => "CalRGB",
                ColorSpaceKind::Icc => "ICCBased",
                ColorSpaceKind::Indexed => "Indexed",
                ColorSpaceKind::Separation => "Separation",
                ColorSpaceKind::DeviceN => "DeviceN",
                _ => "Unknown",
            };
            new_jstring(env, name)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a `DefaultColorSpaces` bundle from optional gray, rgb, cmyk, and output-intent handles.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_defaultColorSpacesNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    gray_handle: jlong,
    rgb_handle: jlong,
    cmyk_handle: jlong,
    oi_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let load = |h: i64| -> BindingResult<Option<ColorSpace>> {
                if h > 0 {
                    Ok(Some((*global_handles().color_space(h)?).clone()))
                } else {
                    Ok(None)
                }
            };
            let dcs = DefaultColorSpaces {
                gray: load(gray_handle)?,
                rgb: load(rgb_handle)?,
                cmyk: load(cmyk_handle)?,
                output_intent: load(oi_handle)?,
            };
            Ok(global_handles().insert(HandleEntry::DefaultColorSpaces(Arc::new(dcs))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a new spot-color [`Separations`] registry.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_separationsNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(
                global_handles().insert(HandleEntry::Separations(Arc::new(Mutex::new(
                    Separations::new(),
                )))),
            )
        })
        .resolve::<ThrowRuPdfException>()
}

/// Adds a spot separation with RGB equivalent and behavior (`0`=Composite, `1`=Spot, `2`=Disabled).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_separationsAdd<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    name: JString<'local>,
    r: jfloat,
    g: jfloat,
    b: jfloat,
    behavior: jint,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let ink = read_string(env, &name, "name")?;
            let mode = match behavior {
                1 => SeparationBehavior::Spot,
                2 => SeparationBehavior::Disabled,
                _ => SeparationBehavior::Composite,
            };
            let seps = global_handles().separations(handle)?;
            seps.lock().expect("separations lock poisoned").add(
                ink,
                mode,
                &ColorSpace::device_rgb(),
                &[r, g, b],
            );
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

// ---------------------------------------------------------------------------
// Pixmap & Bitmap
// ---------------------------------------------------------------------------

/// Allocates a new `Pixmap` with the given color space, origin, dimensions, and alpha flag.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    cs_handle: jlong,
    x: jint,
    y: jint,
    w: jint,
    h: jint,
    alpha: jboolean,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            if w <= 0 || h <= 0 {
                return Err(JniBindingError::InvalidArgument(
                    "pixmap width and height must be positive".into(),
                ));
            }
            let space = if cs_handle > 0 {
                (*global_handles().color_space(cs_handle)?).clone()
            } else {
                ColorSpace::device_rgb()
            };
            let format = PixelFormat::new(space).with_alpha(if alpha {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            });
            let area = IntRect::new(x, y, x.saturating_add(w), y.saturating_add(h));
            let pixmap = Pixmap::new(area, format, Limits::default().max_bitmap)?;
            Ok(global_handles().insert(HandleEntry::Pixmap(Arc::new(Mutex::new(pixmap)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Clears a `Pixmap` to paper white or a uniform gray byte value (`value < 0` clears transparent).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapClear<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    value: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let pix = global_handles().pixmap(handle)?;
            let mut guard = pix.lock().expect("pixmap lock poisoned");
            if value < 0 {
                guard.clear(Background::Transparent);
            } else if value >= 255 {
                guard.clear(Background::Paper);
            } else {
                let unit = (value as f32 / 255.0).clamp(0.0, 1.0);
                let channels = guard.channels();
                let mut fill = vec![unit; channels];
                if guard.has_alpha()
                    && let Some(a) = fill.last_mut()
                {
                    *a = 1.0;
                }
                guard.fill(&fill);
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns `[x, y, width, height, channels, alpha(0/1), stride]` of a `Pixmap`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapMetrics<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let pix = global_handles().pixmap(handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let area = guard.area();
            let metrics = [
                area.x0,
                area.y0,
                i32::try_from(guard.width()).unwrap_or(i32::MAX),
                i32::try_from(guard.height()).unwrap_or(i32::MAX),
                usize_to_jint(guard.channels()),
                i32::from(guard.has_alpha()),
                usize_to_jint(guard.stride()),
            ];
            new_int_array(env, &metrics)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns raw 8-bit sample bytes of a `Pixmap`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapSamples<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let pix = global_handles().pixmap(handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let bytes = pixmap_to_u8_bytes(&guard)?;
            new_byte_array(env, &bytes)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns packed ARGB_8888 `int[]` pixels for JVM `BufferedImage` or Android `Bitmap.setPixels`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapPixelsArgb<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let pix = global_handles().pixmap(handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let pixels = pixmap_to_argb_i32(&guard)?;
            new_int_array(env, &pixels)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Writes RGBA_8888 pixel bytes directly into a Java direct `ByteBuffer` (zero-copy Android
/// `Bitmap.copyPixelsFromBuffer` bridge).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapCopyRgbaToDirectBuffer<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    direct_buf: JByteBuffer<'local>,
) -> jint {
    unowned_env
        .with_env(|env| -> BindingResult<jint> {
            let pix = global_handles().pixmap(handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let rgba = pixmap_to_rgba8(&guard)?;
            let ptr = env.get_direct_buffer_address(&direct_buf)?;
            let cap = env.get_direct_buffer_capacity(&direct_buf)?;
            if ptr.is_null() {
                return Err(JniBindingError::InvalidArgument(
                    "direct buffer address is null".into(),
                ));
            }
            if cap < rgba.len() {
                return Err(JniBindingError::InvalidArgument(format!(
                    "direct buffer capacity ({cap}) is smaller than RGBA payload ({})",
                    rgba.len()
                )));
            }
            // SAFETY: `env.get_direct_buffer_address` returned a valid non-null pointer to at
            // least `cap` writable bytes owned by the Java direct `ByteBuffer` alive for this JNI
            // frame, and we verified `rgba.len() <= cap`.
            let dst = unsafe { std::slice::from_raw_parts_mut(ptr, rgba.len()) };
            dst.copy_from_slice(&rgba);
            Ok(usize_to_jint(rgba.len()))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Applies gamma correction to a `Pixmap`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapGamma<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    gamma: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let pix = global_handles().pixmap(handle)?;
            pix.lock().expect("pixmap lock poisoned").gamma(gamma);
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Inverts colors of a `Pixmap` (`luminance_only == true` keeps hues via `invert_luminance`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapInvert<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    luminance_only: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let pix = global_handles().pixmap(handle)?;
            let mut guard = pix.lock().expect("pixmap lock poisoned");
            if luminance_only {
                guard.invert_luminance()?;
            } else {
                guard.invert();
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Tints a `Pixmap` mapping black to `black_rgb` (`0xRRGGBB`) and white to `white_rgb`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapTint<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    black_rgb: jint,
    white_rgb: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let unpack = |rgb: i32| {
                let bits = rgb as u32;
                ColorRgba8::rgba(
                    ((bits >> 16) & 0xFF) as u8,
                    ((bits >> 8) & 0xFF) as u8,
                    (bits & 0xFF) as u8,
                    255,
                )
            };
            let pix = global_handles().pixmap(handle)?;
            pix.lock()
                .expect("pixmap lock poisoned")
                .tint(unpack(black_rgb), unpack(white_rgb))?;
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sets resolution `(xres, yres)` in DPI on a `Pixmap`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapSetResolution<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    xres: jint,
    yres: jint,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let pix = global_handles().pixmap(handle)?;
            pix.lock()
                .expect("pixmap lock poisoned")
                .set_resolution((xres as f32, yres as f32));
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Encodes a `Pixmap` to PNG bytes.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapAsPng<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let pix = global_handles().pixmap(handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let img = pixmap_to_image_data(&guard)?;
            let png = encode_png(&img)?;
            new_byte_array(env, &png)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Encodes a `Pixmap` to JPEG bytes with quality `1..=100`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapAsJpeg<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    quality: jint,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let pix = global_handles().pixmap(handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let opaque = if guard.has_alpha() {
                guard.to_opaque()?
            } else {
                guard.clone()
            };
            let img = pixmap_to_image_data(&opaque)?;
            let q = quality.clamp(1, 100) as u8;
            let jpeg = encode_jpeg(&img, q)?;
            new_byte_array(env, &jpeg)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Converts a `Pixmap` to a 1-bit halftoned `Bitmap` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pixmapToBitmap<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let pix = global_handles().pixmap(handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let bitmap = guard.to_bitmap(&Halftone::ordered())?;
            Ok(global_handles().insert(HandleEntry::Bitmap(Arc::new(bitmap))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[width, height, colorants, stride]` of a 1-bit `Bitmap`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bitmapMetrics<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let bmp = global_handles().bitmap(handle)?;
            let metrics = [
                i32::try_from(bmp.width()).unwrap_or(i32::MAX),
                i32::try_from(bmp.height()).unwrap_or(i32::MAX),
                usize_to_jint(bmp.colorants()),
                usize_to_jint(bmp.stride()),
            ];
            new_int_array(env, &metrics)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns packed 1-bit row data of a `Bitmap`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bitmapData<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let bmp = global_handles().bitmap(handle)?;
            new_byte_array(env, bmp.data())
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Font
// ---------------------------------------------------------------------------

/// Loads a `Font` from a file path or built-in Standard 14 / system name.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_fontNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    name_or_path: JString<'local>,
    index: jint,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let name = read_string(env, &name_or_path, "name")?;
            let idx = u32::try_from(index.max(0)).unwrap_or(0);
            let font = if let Ok(bytes) = fs::read(&name) {
                Font::from_bytes(Arc::from(bytes), idx)?
            } else {
                let lib = FontLibrary::bundled().with_system_fonts();
                lib.standard14(&name).ok_or_else(|| {
                    JniBindingError::InvalidArgument(format!("font not found: {name}"))
                })?
            };
            Ok(global_handles().insert(HandleEntry::Font(Arc::new(font))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Loads a `Font` from in-memory bytes (TTF, OTF, CFF, Type 1, TTC, WOFF, WOFF2).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_fontFromBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    bytes: JByteArray<'local>,
    index: jint,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let data = read_bytes(env, &bytes, "bytes")?;
            let idx = u32::try_from(index.max(0)).unwrap_or(0);
            let font = Font::from_bytes(Arc::from(data), idx)?;
            Ok(global_handles().insert(HandleEntry::Font(Arc::new(font))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns font metadata as JSON (`name`, `bold`, `italic`, `serif`, `monospace`, `ascent`, `descent`, `glyphCount`, `bbox`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_fontInfoJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct FontInfoDto {
        name: String,
        bold: bool,
        italic: bool,
        serif: bool,
        monospace: bool,
        ascent: f32,
        descent: f32,
        glyph_count: u32,
        bbox: [f32; 4],
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let font = global_handles().font(handle)?;
            let dto = FontInfoDto {
                name: font.name().to_owned(),
                bold: font.is_bold(),
                italic: font.is_italic(),
                serif: font.is_serif(),
                monospace: font.is_monospace(),
                ascent: font.ascent(),
                descent: font.descent(),
                glyph_count: font.glyph_count(),
                bbox: rect_to_array(font.bbox()),
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Maps a Unicode code point to its glyph ID in `font`, or `-1` if missing.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_fontEncodeCharacter<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    unicode: jint,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let font = global_handles().font(handle)?;
            let ch = u32::try_from(unicode)
                .ok()
                .and_then(char::from_u32)
                .ok_or_else(|| {
                    JniBindingError::InvalidArgument("invalid Unicode code point".into())
                })?;
            let gid = font
                .glyph_for_char(ch)
                .map_or(-1, |g| i32::try_from(g.0).unwrap_or(-1));
            Ok(gid)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns horizontal or vertical advance width (in em) for `glyph_id`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_fontAdvanceGlyph<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    glyph_id: jint,
    wmode: jint,
) -> jfloat {
    unowned_env
        .with_env(|_env| -> BindingResult<jfloat> {
            let font = global_handles().font(handle)?;
            let gid = GlyphId(u32::try_from(glyph_id.max(0)).unwrap_or(0));
            let mode = if wmode == 0 {
                WritingMode::Horizontal
            } else {
                WritingMode::Vertical
            };
            Ok(font.advance(gid, mode))
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Image & Shade
// ---------------------------------------------------------------------------

/// Decodes an `Image` from encoded bytes (PNG, JPEG, WebP, TIFF, BMP, GIF, JP2, JXL, etc.).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_imageFromBytes<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    bytes: JByteArray<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let raw = read_bytes(env, &bytes, "bytes")?;
            let decoded = decode_image(&raw, &DecodeOptions::default())?;
            let img = image_from_image_data(&decoded)?;
            Ok(global_handles().insert(HandleEntry::Image(Arc::new(img))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Wraps an existing `Pixmap` handle as a drawable `Image`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_imageFromPixmap<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    pixmap_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let pix = global_handles().pixmap(pixmap_handle)?;
            let guard = pix.lock().expect("pixmap lock poisoned");
            let data = pixmap_to_image_data(&guard)?;
            let img = image_from_image_data(&data)?;
            Ok(global_handles().insert(HandleEntry::Image(Arc::new(img))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[width, height, bitsPerComponent]` of an `Image`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_imageMetrics<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JIntArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JIntArray<'local>> {
            let img = global_handles().image(handle)?;
            let metrics = [
                i32::try_from(img.width()).unwrap_or(i32::MAX),
                i32::try_from(img.height()).unwrap_or(i32::MAX),
                i32::from(img.bits_per_component()),
            ];
            new_int_array(env, &metrics)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Decodes an `Image` into a new `Pixmap` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_imageToPixmap<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let img = global_handles().image(handle)?;
            let req = ImageRequest {
                reduce: 0,
                limit: Limits::default().max_bitmap,
            };
            let raster = img
                .decode(req, &CancelToken::new())
                .map_err(|e| JniBindingError::InvalidArgument(e.to_string()))?;
            let space = img
                .color_space()
                .cloned()
                .unwrap_or_else(ColorSpace::device_gray);
            let alpha = if raster.has_alpha {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            };
            let format = PixelFormat::new(space).with_alpha(alpha);
            let stride = (raster.width as usize) * format.channels();
            let samples = match &raster.samples {
                RasterSamples::Eight(v) => Samples::Eight(v.clone()),
                RasterSamples::Sixteen(v) => Samples::Sixteen(v.clone()),
            };
            let area = IntRect::new(0, 0, raster.width as i32, raster.height as i32);
            let pixmap = Pixmap::from_samples(area, format, stride, samples)?;
            Ok(global_handles().insert(HandleEntry::Pixmap(Arc::new(Mutex::new(pixmap)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a linear (axial) `Shade` between `(x0, y0)` and `(x1, y1)` with start and end colors.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_shadeNewAxial<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    cs_handle: jlong,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
    start_color: JFloatArray<'local>,
    end_color: JFloatArray<'local>,
    extend_start: jboolean,
    extend_end: jboolean,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let space = if cs_handle > 0 {
                (*global_handles().color_space(cs_handle)?).clone()
            } else {
                ColorSpace::device_rgb()
            };
            let c0 = read_floats(env, &start_color, "startColor")?;
            let c1 = read_floats(env, &end_color, "endColor")?;
            let shade = Shading {
                space,
                background: None,
                bbox: None,
                matrix: Matrix::IDENTITY,
                kind: ShadingKind::Axial {
                    start: Point::new(x0, y0),
                    end: Point::new(x1, y1),
                    domain: [0.0, 1.0],
                    extend_start,
                    extend_end,
                    color: Arc::new(LinearGradientFn {
                        start_color: c0,
                        end_color: c1,
                    }),
                },
            };
            Ok(global_handles().insert(HandleEntry::Shade(Arc::new(shade))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[x0, y0, x1, y1]` bounds of a `Shade`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_shadeBounds<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let shade = global_handles().shade(handle)?;
            new_float_array(env, &rect_to_array(shade.bounds()))
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Path, StrokeState, Text
// ---------------------------------------------------------------------------

/// Creates an empty vector `Path`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pathNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(global_handles().insert(HandleEntry::Path(Arc::new(Mutex::new(Path::new())))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Appends a path segment (`0`=moveTo, `1`=lineTo, `2`=curveTo, `3`=close, `4`=rect, `5`=quadTo).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pathOp<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    op: jint,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let path = global_handles().path(handle)?;
            let mut guard = path.lock().expect("path lock poisoned");
            match op {
                0 => {
                    guard.move_to(Point::new(a, b));
                }
                1 => {
                    guard.line_to(Point::new(a, b));
                }
                2 => {
                    guard.curve_to(Point::new(a, b), Point::new(c, d), Point::new(e, f));
                }
                3 => {
                    guard.close();
                }
                4 => {
                    guard.rect(rect_from_coords(a, b, c, d));
                }
                5 => {
                    guard.quad_to(Point::new(a, b), Point::new(c, d));
                }
                _ => {
                    return Err(JniBindingError::InvalidArgument(format!(
                        "unknown path op {op}"
                    )));
                }
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Transforms a `Path` in place by an affine matrix.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pathTransform<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let path = global_handles().path(handle)?;
            let mut guard = path.lock().expect("path lock poisoned");
            let transformed = guard.transformed(matrix_from_coords(a, b, c, d, e, f));
            *guard = transformed;
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns `[x0, y0, x1, y1]` bounds of a `Path` (optionally stroked with `stroke_handle`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pathBounds<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    stroke_handle: jlong,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let path = global_handles().path(handle)?;
            let mut bounds = path.lock().expect("path lock poisoned").bounds();
            if stroke_handle > 0 {
                let stroke = global_handles().stroke_state(stroke_handle)?;
                let reach = stroke.reach();
                bounds = bounds.inset(-reach, -reach);
            }
            new_float_array(env, &rect_to_array(bounds))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Serializes all segments of a `Path` as JSON so Java `Path.walk(PathWalker)` can iterate cleanly.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pathSegmentsJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct SegmentDto {
        op: &'static str,
        coords: Vec<f32>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let path = global_handles().path(handle)?;
            let guard = path.lock().expect("path lock poisoned");
            let segs: Vec<SegmentDto> = guard
                .segments()
                .iter()
                .map(|seg| match *seg {
                    PathSegment::MoveTo(p) => SegmentDto {
                        op: "M",
                        coords: vec![p.x, p.y],
                    },
                    PathSegment::LineTo(p) => SegmentDto {
                        op: "L",
                        coords: vec![p.x, p.y],
                    },
                    PathSegment::CurveTo(p1, p2, p3) => SegmentDto {
                        op: "C",
                        coords: vec![p1.x, p1.y, p2.x, p2.y, p3.x, p3.y],
                    },
                    PathSegment::Close => SegmentDto {
                        op: "Z",
                        coords: Vec::new(),
                    },
                })
                .collect();
            to_json_jstring(env, &segs)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a `StrokeState` (`StrokeStyle`) handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_strokeStateNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    start_cap: jint,
    dash_cap: jint,
    end_cap: jint,
    line_join: jint,
    line_width: jfloat,
    miter_limit: jfloat,
    dash_phase: jfloat,
    dashes: JFloatArray<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let cap = |c: i32| match c {
                1 => LineCap::Round,
                2 => LineCap::Square,
                3 => LineCap::Triangle,
                _ => LineCap::Butt,
            };
            let join = match line_join {
                1 => LineJoin::Round,
                2 => LineJoin::Bevel,
                3 => LineJoin::MiterClip,
                _ => LineJoin::Miter,
            };
            let dash_vec = if dashes.is_null() {
                Vec::new()
            } else {
                read_floats(env, &dashes, "dashes")?
            };
            let style = StrokeStyle {
                width: line_width,
                start_cap: cap(start_cap),
                dash_cap: cap(dash_cap),
                end_cap: cap(end_cap),
                join,
                miter_limit,
                dash_phase,
                dashes: Arc::from(dash_vec),
                adjust: false,
            };
            Ok(global_handles().insert(HandleEntry::StrokeState(Arc::new(style))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates an empty `Text` object handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_textNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            Ok(global_handles().insert(HandleEntry::Text(Arc::new(Mutex::new(Text::default())))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Appends a shaped string run to a `Text` object using `font_handle` and text matrix.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_textShowString<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    text_handle: jlong,
    font_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    content: JString<'local>,
    wmode: jint,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let s = read_string(env, &content, "content")?;
            let font = global_handles().font(font_handle)?;
            let text_arc = global_handles().text(text_handle)?;
            let mode = if wmode == 0 {
                WritingMode::Horizontal
            } else {
                WritingMode::Vertical
            };
            let mat = matrix_from_coords(a, b, c, d, 0.0, 0.0);
            let mut span = TextSpan::new(TextFont::Font((*font).clone()), mat, mode);
            let mut x = e;
            let y = f;
            for ch in s.chars() {
                let gid = font.glyph_for_char(ch);
                let adv = gid.map_or(0.5, |g| font.advance(g, mode));
                let mut buf = [0_u8; 4];
                let slice = ch.encode_utf8(&mut buf);
                span.push(gid, Point::new(x, y), adv, u32::from(ch), slice);
                x += adv * a;
            }
            text_arc
                .lock()
                .expect("text lock poisoned")
                .spans
                .push(span);
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns `[x0, y0, x1, y1]` bounds of a `Text` object.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_textBounds<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let text_arc = global_handles().text(handle)?;
            let bounds = text_arc.lock().expect("text lock poisoned").bounds();
            new_float_array(env, &rect_to_array(bounds))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Serializes positioned glyphs of a `Text` object as JSON for `Text.walk(TextWalker)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_textWalkJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct GlyphDto {
        font_name: String,
        matrix: [f32; 6],
        glyph: i32,
        unicode: u32,
        wmode: i32,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let text_arc = global_handles().text(handle)?;
            let guard = text_arc.lock().expect("text lock poisoned");
            let mut out = Vec::new();
            for span in &guard.spans {
                let font_name = span.font.name().to_owned();
                let wmode = i32::from(span.writing_mode == WritingMode::Vertical);
                for g in &span.glyphs {
                    let m = span.glyph_matrix(g);
                    out.push(GlyphDto {
                        font_name: font_name.clone(),
                        matrix: [m.a, m.b, m.c, m.d, m.e, m.f],
                        glyph: g.id.map_or(-1, |id| i32::try_from(id.0).unwrap_or(-1)),
                        unicode: g.code,
                        wmode,
                    });
                }
            }
            to_json_jstring(env, &out)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// NativeDevice: DrawDevice, DisplayListDevice, BBoxDevice
// ---------------------------------------------------------------------------

/// Creates a `DrawDevice` (`RasterDevice`) targeting an existing `Pixmap` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_drawDeviceNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    pixmap_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let pix_arc = global_handles().pixmap(pixmap_handle)?;
            let snapshot = pix_arc.lock().expect("pixmap lock poisoned").clone();
            let raster = RasterDevice::new(snapshot, RenderOptions::default())?;
            let dev = NativeDeviceKind::Draw {
                device: Some(raster),
                target_pixmap: Some(pixmap_handle),
            };
            Ok(global_handles().insert(HandleEntry::Device(Arc::new(Mutex::new(dev)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a `DisplayListDevice` recording events into a `DisplayListBuilder`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListDeviceNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let bounds = if x0 == 0.0 && y0 == 0.0 && x1 == 0.0 && y1 == 0.0 {
                Rect::INFINITE
            } else {
                rect_from_coords(x0, y0, x1, y1)
            };
            let dev = NativeDeviceKind::DisplayList {
                builder: Some(DisplayList::builder(bounds)),
                finished: None,
            };
            Ok(global_handles().insert(HandleEntry::Device(Arc::new(Mutex::new(dev)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Finishes a `DisplayListDevice` and returns the resulting `DisplayList` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_displayListDeviceFinish<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let dev_arc = global_handles().device(device_handle)?;
            let mut guard = dev_arc.lock().expect("device lock poisoned");
            match &mut *guard {
                NativeDeviceKind::DisplayList { builder, finished } => {
                    let list = if let Some(b) = builder.take() {
                        let arc = Arc::new(b.finish());
                        *finished = Some(Arc::clone(&arc));
                        arc
                    } else if let Some(existing) = finished.as_ref() {
                        Arc::clone(existing)
                    } else {
                        Arc::new(DisplayList::builder(Rect::INVALID).finish())
                    };
                    Ok(global_handles().insert(HandleEntry::DisplayList(list)))
                }
                _ => Err(JniBindingError::InvalidHandle {
                    expected: "DisplayListDevice",
                    handle: device_handle,
                }),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a `BBoxDevice` (`BoundsDevice`) measuring the painted bounding box.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bboxDeviceNew<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let dev = NativeDeviceKind::Bounds(BoundsDevice::new());
            Ok(global_handles().insert(HandleEntry::Device(Arc::new(Mutex::new(dev)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns `[x0, y0, x1, y1]` accumulated by a `BBoxDevice`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_bboxDeviceRect<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
) -> JFloatArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JFloatArray<'local>> {
            let dev_arc = global_handles().device(device_handle)?;
            let guard = dev_arc.lock().expect("device lock poisoned");
            match &*guard {
                NativeDeviceKind::Bounds(bounds) => {
                    let r = bounds.area();
                    let arr = if r.is_valid() {
                        rect_to_array(r)
                    } else {
                        [0.0; 4]
                    };
                    new_float_array(env, &arr)
                }
                _ => Err(JniBindingError::InvalidHandle {
                    expected: "BBoxDevice",
                    handle: device_handle,
                }),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Closes a native `Device` (flushing any `DrawDevice` pixels back into its target `Pixmap`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_deviceClose<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let dev_arc = global_handles().device(device_handle)?;
            let mut guard = dev_arc.lock().expect("device lock poisoned");
            match &mut *guard {
                NativeDeviceKind::Draw {
                    device,
                    target_pixmap,
                } => {
                    if let Some(mut raster) = device.take() {
                        raster.finish()?;
                        let pixmap = raster.into_pixmap();
                        if let Some(pix_h) = *target_pixmap
                            && let Ok(pix_arc) = global_handles().pixmap(pix_h)
                        {
                            *pix_arc.lock().expect("pixmap lock poisoned") = pixmap;
                        }
                    }
                }
                NativeDeviceKind::DisplayList { builder, finished } => {
                    if let Some(b) = builder.take() {
                        *finished = Some(Arc::new(b.finish()));
                    }
                }
                NativeDeviceKind::WriterPage { writer_handle, .. } => {
                    let wh = *writer_handle;
                    drop(guard);
                    crate::doc::flush_open_writer_page(wh)?;
                }
                NativeDeviceKind::Bounds(_) => {}
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sends a `fillPath` event to a native `Device`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_deviceFillPath<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
    path_handle: jlong,
    even_odd: jboolean,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    cs_handle: jlong,
    color: JFloatArray<'local>,
    alpha: jfloat,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let path = global_handles()
                .path(path_handle)?
                .lock()
                .expect("path lock poisoned")
                .clone();
            let space = if cs_handle > 0 {
                (*global_handles().color_space(cs_handle)?).clone()
            } else {
                ColorSpace::device_rgb()
            };
            let comps = read_floats(env, &color, "color")?;
            let paint = Paint::new(space, comps).with_alpha(alpha);
            let event = Event::FillPath {
                path: Arc::new(path),
                rule: if even_odd {
                    FillRule::EvenOdd
                } else {
                    FillRule::NonZero
                },
                transform: matrix_from_coords(a, b, c, d, e, f),
                paint,
            };
            global_handles()
                .device(device_handle)?
                .lock()
                .expect("device lock poisoned")
                .send_event(&event)
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sends a `strokePath` event to a native `Device`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_deviceStrokePath<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
    path_handle: jlong,
    stroke_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    cs_handle: jlong,
    color: JFloatArray<'local>,
    alpha: jfloat,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let path = global_handles()
                .path(path_handle)?
                .lock()
                .expect("path lock poisoned")
                .clone();
            let style = global_handles().stroke_state(stroke_handle)?;
            let space = if cs_handle > 0 {
                (*global_handles().color_space(cs_handle)?).clone()
            } else {
                ColorSpace::device_rgb()
            };
            let comps = read_floats(env, &color, "color")?;
            let paint = Paint::new(space, comps).with_alpha(alpha);
            let event = Event::StrokePath {
                path: Arc::new(path),
                style,
                transform: matrix_from_coords(a, b, c, d, e, f),
                paint,
            };
            global_handles()
                .device(device_handle)?
                .lock()
                .expect("device lock poisoned")
                .send_event(&event)
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sends a `fillText` event to a native `Device`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_deviceFillText<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
    text_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    cs_handle: jlong,
    color: JFloatArray<'local>,
    alpha: jfloat,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let text = global_handles()
                .text(text_handle)?
                .lock()
                .expect("text lock poisoned")
                .clone();
            let space = if cs_handle > 0 {
                (*global_handles().color_space(cs_handle)?).clone()
            } else {
                ColorSpace::device_rgb()
            };
            let comps = read_floats(env, &color, "color")?;
            let paint = Paint::new(space, comps).with_alpha(alpha);
            let event = Event::FillText {
                text: Arc::new(text),
                transform: matrix_from_coords(a, b, c, d, e, f),
                paint,
            };
            global_handles()
                .device(device_handle)?
                .lock()
                .expect("device lock poisoned")
                .send_event(&event)
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sends a `fillImage` event to a native `Device`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_deviceFillImage<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
    image_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    alpha: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let image = (*global_handles().image(image_handle)?).clone();
            let event = Event::FillImage {
                image,
                transform: matrix_from_coords(a, b, c, d, e, f),
                alpha,
                params: color_params_from_codes(1, true, 0),
            };
            global_handles()
                .device(device_handle)?
                .lock()
                .expect("device lock poisoned")
                .send_event(&event)
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sends a `fillShade` event to a native `Device`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_deviceFillShade<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
    shade_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
    alpha: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let shading = global_handles().shade(shade_handle)?;
            let event = Event::FillShading {
                shading,
                transform: matrix_from_coords(a, b, c, d, e, f),
                alpha,
                params: color_params_from_codes(1, true, 0),
            };
            global_handles()
                .device(device_handle)?
                .lock()
                .expect("device lock poisoned")
                .send_event(&event)
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sends clip/group/layer scope control events (`0`=popClip, `1`=beginGroup, `2`=endGroup, `3`=endMask, `4`=endTile, `5`=endLayer).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_deviceScopeOp<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    device_handle: jlong,
    op: jint,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
    isolated: jboolean,
    knockout: jboolean,
    blend_mode: jint,
    alpha: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let event = match op {
                0 => Event::PopClip,
                1 => Event::BeginGroup(Arc::new(Group {
                    area: rect_from_coords(x0, y0, x1, y1),
                    transform: Matrix::IDENTITY,
                    space: None,
                    isolated,
                    knockout,
                    blend_mode: blend_mode_from_code(blend_mode),
                    alpha,
                })),
                2 => Event::EndGroup,
                3 => Event::EndMask,
                4 => Event::EndTile,
                5 => Event::EndLayer,
                _ => {
                    return Err(JniBindingError::InvalidArgument(format!(
                        "unknown device scope op {op}"
                    )));
                }
            };
            global_handles()
                .device(device_handle)?
                .lock()
                .expect("device lock poisoned")
                .send_event(&event)
        })
        .resolve::<ThrowRuPdfException>();
}

fn blend_mode_from_code(code: i32) -> BlendMode {
    match code {
        1 => BlendMode::Multiply,
        2 => BlendMode::Screen,
        3 => BlendMode::Overlay,
        4 => BlendMode::Darken,
        5 => BlendMode::Lighten,
        6 => BlendMode::ColorDodge,
        7 => BlendMode::ColorBurn,
        8 => BlendMode::HardLight,
        9 => BlendMode::SoftLight,
        10 => BlendMode::Difference,
        11 => BlendMode::Exclusion,
        12 => BlendMode::Hue,
        13 => BlendMode::Saturation,
        14 => BlendMode::Color,
        15 => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}

/// Converts a [`Pixmap`] into contiguous 8-bit sample bytes (converting 16-bit pixmaps if needed).
pub fn pixmap_to_u8_bytes(pixmap: &Pixmap) -> BindingResult<Vec<u8>> {
    let owned;
    let src = match pixmap.samples() {
        Samples::Eight(_) => pixmap,
        Samples::Sixteen(_) => {
            owned = pixmap.to_depth(Depth::Eight)?;
            &owned
        }
    };
    let row_len = (src.width() as usize) * src.channels();
    let mut out = Vec::with_capacity(row_len * src.height() as usize);
    for y in src.area().y0..src.area().y1 {
        if let Some(row) = src.row_8(y) {
            out.extend_from_slice(row);
        }
    }
    Ok(out)
}

/// Converts any [`Pixmap`] into tightly packed 8-bit RGBA bytes (`R, G, B, A`).
pub fn pixmap_to_rgba8(pixmap: &Pixmap) -> BindingResult<Vec<u8>> {
    let rgb_pix = if pixmap.color_space().kind() == ColorSpaceKind::Rgb
        && pixmap.format().depth == Depth::Eight
        && pixmap.format().spots.is_empty()
    {
        pixmap.clone()
    } else {
        pixmap
            .to_depth(Depth::Eight)?
            .convert(&ColorSpace::device_rgb(), Default::default())?
    };
    let w = rgb_pix.width() as usize;
    let h = rgb_pix.height() as usize;
    let channels = rgb_pix.channels();
    let has_alpha = rgb_pix.has_alpha();
    let mut out = Vec::with_capacity(w * h * 4);
    for y in rgb_pix.area().y0..rgb_pix.area().y1 {
        let Some(row) = rgb_pix.row_8(y) else {
            continue;
        };
        for px in row.chunks_exact(channels) {
            let (r, g, b) = (px[0], px[1], px[2]);
            let a = if has_alpha { px[channels - 1] } else { 255 };
            out.extend_from_slice(&[r, g, b, a]);
        }
    }
    Ok(out)
}

/// Converts any [`Pixmap`] into packed `0xAARRGGBB` `i32` pixels for Java/Android.
pub fn pixmap_to_argb_i32(pixmap: &Pixmap) -> BindingResult<Vec<i32>> {
    let rgba = pixmap_to_rgba8(pixmap)?;
    let mut pixels = Vec::with_capacity(rgba.len() / 4);
    for px in rgba.chunks_exact(4) {
        let argb = ((u32::from(px[3])) << 24)
            | ((u32::from(px[0])) << 16)
            | ((u32::from(px[1])) << 8)
            | u32::from(px[2]);
        pixels.push(argb as i32);
    }
    Ok(pixels)
}

/// Converts a [`Pixmap`] into a codec [`ImageData`] suitable for PNG/JPEG encoding.
pub fn pixmap_to_image_data(pixmap: &Pixmap) -> BindingResult<ImageData> {
    let owned;
    let src = match pixmap.samples() {
        Samples::Eight(_) => pixmap,
        Samples::Sixteen(_) => {
            owned = pixmap.to_depth(Depth::Eight)?;
            &owned
        }
    };
    let model = match src.color_space().kind() {
        ColorSpaceKind::Gray => SampleModel::Gray,
        ColorSpaceKind::Rgb => SampleModel::Rgb,
        ColorSpaceKind::Cmyk => SampleModel::Cmyk,
        _ => {
            let converted = src.convert(&ColorSpace::device_rgb(), Default::default())?;
            return pixmap_to_image_data(&converted);
        }
    };
    let data = pixmap_to_u8_bytes(src)?;
    let stride = (src.width() as usize) * src.channels();
    Ok(ImageData {
        width: src.width(),
        height: src.height(),
        bits_per_component: 8,
        model,
        alpha: if src.has_alpha() {
            AlphaMode::Premultiplied
        } else {
            AlphaMode::None
        },
        stride,
        data,
        icc: None,
        dpi: Some(src.resolution()),
        orientation: 1,
    })
}

fn image_from_image_data(data: &ImageData) -> BindingResult<Image> {
    let (space, components) = match &data.model {
        SampleModel::Gray => (ColorSpace::device_gray(), 1_u8),
        SampleModel::Rgb => (ColorSpace::device_rgb(), 3_u8),
        SampleModel::Cmyk => (ColorSpace::device_cmyk(), 4_u8),
        _ => (ColorSpace::device_rgb(), 3_u8),
    };
    let has_alpha = data.alpha != AlphaMode::None;
    let row_bytes = data.row_bytes();
    let mut packed = Vec::with_capacity(row_bytes * data.height as usize);
    for y in 0..data.height {
        if let Some(row) = data.row(y) {
            packed.extend_from_slice(row);
        }
    }
    let raster = Arc::new(Raster {
        width: data.width,
        height: data.height,
        components,
        has_alpha,
        samples: RasterSamples::Eight(packed),
    });
    Ok(Image::new(
        (data.width, data.height),
        8,
        ImageKind::Color(space),
        Arc::new(StaticRasterSource { raster }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixmap_argb_and_png_encoding_round_trip() {
        let format =
            PixelFormat::new(ColorSpace::device_rgb()).with_alpha(AlphaChannel::Premultiplied);
        let mut pix = Pixmap::new(IntRect::new(0, 0, 2, 2), format, 4096).expect("allocates");
        pix.fill(&[1.0, 0.0, 0.0, 1.0]);
        let argb = pixmap_to_argb_i32(&pix).expect("argb");
        assert_eq!(argb.len(), 4);
        assert_eq!(argb[0] as u32, 0xFFFF_0000);
        let img = pixmap_to_image_data(&pix).expect("image data");
        let png = encode_png(&img).expect("png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
