//! Fonts, images, color profiles, and markup of a package, each loaded once.

use std::sync::Arc;

use rupdf_color::{ColorSpace, TintTransform};
use rupdf_core::xml::Document;
use rupdf_core::{Cache, Diagnostics};
use rupdf_font::{Font, FontLibrary, SyntheticStyle};

use super::package::Package;
use crate::OpenOptions;
use crate::fixed::picture::Picture;
use crate::fixed::uri;

/// Reference white of ICC profiles.
const D50: [f32; 3] = [0.9642, 1.0, 0.8249];
const LAB_RANGE: [f32; 4] = [-128.0, 128.0, -128.0, 128.0];

/// Styles that a document asks for although the font lacks them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) struct Simulation {
    pub(super) is_bold: bool,
    pub(super) is_italic: bool,
}

/// The resources of a document. Failures are remembered, so each is reported once.
pub(super) struct Assets {
    pub(super) package: Package,
    pub(super) library: Arc<FontLibrary>,
    pub(super) diagnostics: Diagnostics,
    fonts: Cache<(String, Simulation), Option<Font>>,
    /// By image and replacement profile.
    pictures: Cache<(String, Option<String>), Option<Picture>>,
    spaces: Cache<(String, usize), Option<ColorSpace>>,
    markup: Cache<String, Document>,
}

impl Assets {
    pub(super) fn new(package: Package, options: &OpenOptions) -> Self {
        // Fonts and images share the limit with everything else, which is small.
        let share = options.limits.max_cache / 4;
        Self {
            package,
            library: Arc::clone(&options.fonts),
            diagnostics: options.diagnostics.clone(),
            fonts: Cache::new(share),
            pictures: Cache::new(share),
            spaces: Cache::new(share),
            markup: Cache::new(share),
        }
    }

    fn load<T, E: std::fmt::Display>(&self, part: &str, result: Result<T, E>) -> Option<T> {
        result
            .map_err(|error| self.diagnostics.warn(format!("{part}: {error}")))
            .ok()
    }

    /// Reads markup that several pages share, such as a remote resource dictionary.
    pub(super) fn shared_markup(&self, part: &str) -> Option<Arc<Document>> {
        let key = part.to_owned();
        if let Some(document) = self.markup.get(&key) {
            return Some(document);
        }
        let data = self.load(part, self.package.read(part))?;
        let document = Document::parse_lenient(&data);
        for warning in document.warnings() {
            self.diagnostics.warn(format!("{part}: {warning}"));
        }
        // The tree takes several times the space of the text.
        let cost = data.len().saturating_mul(4);
        Some(self.markup.insert(key, Arc::new(document), cost))
    }

    /// Loads an image, whose own color profile may be replaced by that of another part.
    pub(super) fn picture(&self, part: &str, profile: Option<&str>) -> Option<Picture> {
        let key = (part.to_owned(), profile.map(str::to_owned));
        if let Some(picture) = self.pictures.get(&key) {
            return (*picture).clone();
        }
        let mut cost = 0;
        let picture = self.load(part, self.package.read(part)).and_then(|data| {
            cost = data.len();
            let profile = profile
                .and_then(|part| self.load(part, self.package.read(part)))
                .map(Arc::from);
            let picture = Picture::load(data.into(), 0, profile, &self.diagnostics);
            self.load(part, picture)
        });
        (*self.pictures.insert(key, Arc::new(picture), cost)).clone()
    }

    /// Loads a color profile for colors with this many channels.
    pub(super) fn color_space(&self, part: &str, channels: usize) -> Option<ColorSpace> {
        let key = (part.to_owned(), channels);
        if let Some(space) = self.spaces.get(&key) {
            return (*space).clone();
        }
        let mut cost = 0;
        let space = self.load(part, self.package.read(part)).and_then(|data| {
            cost = data.len();
            if channels == 1
                && let Some(space) = named_color(&data)
            {
                return Some(space);
            }
            let (space, warnings) =
                self.load(part, ColorSpace::from_icc_or_device(&data, channels))?;
            for warning in warnings {
                self.diagnostics.warn(format!("{part}: {warning}"));
            }
            Some(space)
        });
        (*self.spaces.insert(key, Arc::new(space), cost)).clone()
    }

    /// Loads a font. A reference to a font collection ends with `#` and a number.
    pub(super) fn font(&self, base: &str, reference: &str, style: Simulation) -> Option<Font> {
        let part = uri::resolve(base, reference)?;
        let (_, index) = uri::split_fragment(reference);
        let index: u32 = index.and_then(|index| index.parse().ok()).unwrap_or(0);
        let key = (format!("{part}#{index}"), style);
        if let Some(font) = self.fonts.get(&key) {
            return (*font).clone();
        }
        let mut cost = 0;
        let font = self
            .load(&part, self.package.read(&part))
            .and_then(|mut data| {
                cost = data.len();
                let is_obfuscated = self.package.content_type(&part).contains("obfuscated");
                if is_obfuscated || !is_font(&data) {
                    deobfuscate(&mut data, &part);
                }
                let font = self.load(&part, Font::from_bytes(data.into(), index))?;
                Some(simulate(font, style))
            });
        (*self.fonts.insert(key, Arc::new(font), cost)).clone()
    }
}

/// Applies the styles that a document asks for.
pub(super) fn simulate(font: Font, style: Simulation) -> Font {
    /// The standard slants glyphs by 20 degrees; this is the tangent.
    const SLANT: f32 = 0.363_97;
    /// The standard widens strokes by 2 percent of the size.
    const EMBOLDEN: f32 = 0.02;
    if style == Simulation::default() {
        return font;
    }
    font.with_synthetic(SyntheticStyle {
        embolden: if style.is_bold { EMBOLDEN } else { 0.0 },
        slant: if style.is_italic { SLANT } else { 0.0 },
    })
}

/// Recognizes TrueType, OpenType, and collections of them.
fn is_font(data: &[u8]) -> bool {
    [&b"\0\x01\0\0"[..], b"OTTO", b"ttcf", b"true"]
        .iter()
        .any(|start| data.starts_with(start))
}

/// Restores the first 32 bytes, which were combined with the GUID in the file name.
///
/// Per ECMA-388 §2.1.7.3, the 16 hex-digit pairs of the GUID string (ignoring hyphens and braces)
/// are `XORed` in reverse order against bytes `0..16` and again against bytes `16..32`.
fn deobfuscate(data: &mut [u8], part: &str) {
    let name = part.rsplit('/').next().unwrap_or(part);
    let name = name.rsplit_once('.').map_or(name, |(name, _)| name);
    let mut digits = [0u8; 32];
    let mut count = 0;
    for ch in name.chars() {
        if matches!(ch, '-' | '{' | '}') {
            continue;
        }
        let Some(digit) = ch.to_digit(16).and_then(|d| u8::try_from(d).ok()) else {
            return;
        };
        let Some(slot) = digits.get_mut(count) else {
            return;
        };
        *slot = digit;
        count += 1;
    }
    if count != 32 {
        return;
    }
    let key: [u8; 16] = std::array::from_fn(|i| digits[i * 2] << 4 | digits[i * 2 + 1]);
    for (byte, key) in data.iter_mut().take(32).zip(key.iter().rev().cycle()) {
        *byte ^= key;
    }
}

/// Tints of one named color, from paper white to the full color in L*a*b*.
struct Tint([f32; 3]);

impl TintTransform for Tint {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let amount = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
        for ((out, full), paper) in output.iter_mut().zip(self.0).zip([100.0, 0.0, 0.0]) {
            *out = paper + (full - paper) * amount;
        }
    }
}

/// Reads the first color of an ICC profile that lists named colors.
fn named_color(profile: &[u8]) -> Option<ColorSpace> {
    let bytes =
        |at: usize| -> Option<[u8; 4]> { profile.get(at..at.checked_add(4)?)?.try_into().ok() };
    let size = |at| usize::try_from(u32::from_be_bytes(bytes(at)?)).ok();
    if bytes(12)? != *b"nmcl" {
        return None;
    }
    let entries = size(128)?.min(profile.len() / 12);
    let tag = (0..entries)
        .map(|entry| 132 + entry * 12)
        .find(|&at| bytes(at) == Some(*b"ncl2"))?;
    let start = size(tag + 4)?;
    let table = profile.get(start..)?;
    let text = |at: usize| {
        let name = table.get(at..at + 32)?;
        let end = name.iter().position(|&byte| byte == 0).unwrap_or(32);
        Some(String::from_utf8_lossy(&name[..end]).into_owned())
    };
    let value = |index: usize| {
        let at = 116 + index * 2;
        let pair = table.get(at..at + 2)?;
        Some(f32::from(u16::from_be_bytes([pair[0], pair[1]])))
    };
    let stored = [value(0)?, value(1)?, value(2)?];
    let lab = if bytes(20)? == *b"XYZ " {
        let [x, y, z] = stored.map(|value| value / 32768.0);
        let root = |part: f32| {
            if part > 216.0 / 24389.0 {
                part.cbrt()
            } else {
                (part * 24389.0 / 27.0 + 16.0) / 116.0
            }
        };
        let [fx, fy, fz] = [root(x / D50[0]), root(y), root(z / D50[2])];
        [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
    } else {
        // This table keeps the encoding of ICC version 2, where 0xff00 is 100.
        let [l, a, b] = stored;
        [l / 652.8, a / 256.0 - 128.0, b / 256.0 - 128.0]
    };
    let name = format!("{}{}{}", text(20)?, text(84)?, text(52)?);
    Some(ColorSpace::separation(
        vec![name],
        ColorSpace::lab(D50, [0.0; 3], LAB_RANGE),
        Arc::new(Tint(lab)),
    ))
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Assets>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fonts_are_restored_with_the_guid() {
        let mut data: Vec<u8> = vec![0; 40];
        deobfuscate(&mut data, "f/00112233-4455-6677-8899-AABBCCDDEEFF.odttf");
        assert_eq!(data[..3], [0xff, 0xee, 0xdd]);
        // ECMA-388 §2.1.7.3 XORs the 16 GUID hex pairs in reverse string order, twice.
        assert_eq!(data[8..12], [0x77, 0x66, 0x55, 0x44]);
        assert_eq!(data[15..18], [0x00, 0xff, 0xee]);
        assert_eq!(data[32..], [0; 8]);
        deobfuscate(&mut data, "f/other.odttf");
        assert_eq!(data[0], 0xff);
    }

    #[test]
    fn named_colors_become_an_ink() {
        let mut profile = vec![0; 144];
        profile[12..16].copy_from_slice(b"nmcl");
        profile[20..24].copy_from_slice(b"Lab ");
        profile[131] = 1;
        profile[132..136].copy_from_slice(b"ncl2");
        profile[139] = 144;
        let mut table = vec![0; 122];
        table[84..87].copy_from_slice(b"Sky");
        table[116..122].copy_from_slice(&[0x80, 0, 0x80, 0, 0x60, 0]);
        profile.extend(table);
        let space = named_color(&profile).expect("a named color");
        assert_eq!(space.colorants(), ["Sky"]);
        assert!(named_color(&profile[..200]).is_none());
        let mut out = [0.0; 3];
        Tint([50.0, 10.0, -20.0]).eval(&[0.5], &mut out);
        assert_eq!(out, [75.0, 5.0, -10.0]);
    }
}
