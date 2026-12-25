//! Office formats: `OOXML` (`DOCX`, `XLSX`, `PPTX`), `OpenDocument` (`ODT`, `ODS`, `ODP`), and
//! `HWPX`.

pub mod docx;
pub mod hwpx;
pub mod odp;
pub mod ods;
pub mod odt;
pub mod pptx;
pub mod xlsx;

use std::collections::HashMap;

use rupdf_core::xml::Node;
use rupdf_display::MetadataKey;

use super::markup::squeeze;
use super::package::{Package, related};
use crate::ReflowError;

/// Deepest XML/style/group nesting tolerated by office readers.
pub(super) const MAX_DEPTH: usize = 64;
/// Maximum rows rendered per spreadsheet sheet.
pub(super) const MAX_ROWS: usize = 50_000;
/// Maximum columns rendered per spreadsheet sheet.
pub(super) const MAX_COLS: usize = 1_024;
/// Maximum total cells rendered per spreadsheet sheet.
pub(super) const MAX_CELLS: usize = 500_000;
/// Maximum expanded repetition count for a single `ODS`/`ODT` repeat attribute.
pub(super) const MAX_REPEATS: usize = 4_096;
/// Maximum sheets read from one workbook.
pub(super) const MAX_SHEETS: usize = 256;
/// Maximum slides read from one presentation.
pub(super) const MAX_SLIDES: usize = 4_096;
/// Maximum shapes rendered on one slide.
pub(super) const MAX_SHAPES: usize = 8_192;

/// Where speaker notes are placed when opening a presentation (`PPTX` or `ODP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum NotesPlacement {
    /// Collect all non-empty speaker notes into a notes chapter after the slides.
    #[default]
    AfterPresentation,
    /// Place each slide's speaker notes on a page immediately following that slide.
    AfterEachSlide,
    /// Omit speaker notes.
    Omit,
}

/// OOXML relationships XML namespace (`r:` prefix).
const OOXML_REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// Looks up an attribute by local name, ignoring any XML namespace prefix.
pub(super) fn attr_local<'a>(node: Node<'a>, local: &str) -> Option<&'a str> {
    node.attributes()
        .find(|attr| attr.local_name() == local)
        .map(|attr| attr.value())
}

/// Looks up an OOXML relationship identifier (`r:id`), avoiding collisions with unprefixed `id`.
pub(super) fn attr_rel_id(node: Node<'_>) -> Option<&str> {
    node.attr_ns(OOXML_REL_NS, "id")
        .or_else(|| node.attr("r:id"))
        .or_else(|| attr_local(node, "id"))
}

/// Converts OOXML twips (1/20 pt) to points.
pub(super) fn twips_to_pt(twips: f32) -> f32 {
    twips / 20.0
}

/// Converts OOXML EMUs (914,400 per inch = 12,700 per pt) to points.
pub(super) fn emu_to_pt(emu: f32) -> f32 {
    emu / 12_700.0
}

/// Converts OOXML half-points to points.
pub(super) fn half_pt(value: f32) -> f32 {
    value / 2.0
}

/// Converts Hancom `HWPUNIT` (1/7200 inch = 1/100 pt) to points.
pub(super) fn hwp_to_pt(units: f32) -> f32 {
    units / 100.0
}

/// Checks `META-INF/manifest.xml` for `OpenDocument` / `HWPX` encryption markers.
pub(super) fn check_manifest_encryption(package: &Package) -> Result<(), ReflowError> {
    let Some(doc) = package.xml("META-INF/manifest.xml") else {
        return Ok(());
    };
    if doc.document_node().find("encryption-data").is_some() {
        return Err(ReflowError::Encrypted);
    }
    Ok(())
}

/// Reads `OOXML` core and extended document properties (`docProps/core.xml`, `docProps/app.xml`).
pub(super) fn ooxml_metadata(package: &Package) -> Vec<(MetadataKey, String)> {
    let rels = package.relationships("");
    let core_path = related(&rels, "core-properties").unwrap_or("docProps/core.xml");
    let app_path = related(&rels, "extended-properties").unwrap_or("docProps/app.xml");
    let mut out = Vec::new();

    if let Some(doc) = package.xml(core_path)
        && let Some(root) = doc.root()
    {
        let get = |name: &str| {
            root.find(name)
                .map(|n| squeeze(&n.text()))
                .filter(|t| !t.is_empty())
        };
        for (key, value) in [
            (MetadataKey::Title, get("title")),
            (MetadataKey::Author, get("creator")),
            (
                MetadataKey::Subject,
                get("subject").or_else(|| get("description")),
            ),
            (MetadataKey::Keywords, get("keywords")),
            (MetadataKey::Language, get("language")),
            (MetadataKey::CreationDate, get("created")),
            (MetadataKey::ModificationDate, get("modified")),
        ] {
            if let Some(v) = value {
                out.push((key, v));
            }
        }
    }
    if let Some(doc) = package.xml(app_path)
        && let Some(root) = doc.root()
        && let Some(app) = root
            .find("Application")
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
    {
        out.push((MetadataKey::Creator, app));
    }
    out
}

/// Reads `OpenDocument` metadata from `meta.xml`.
pub(super) fn odf_metadata(package: &Package) -> Vec<(MetadataKey, String)> {
    let mut out = Vec::new();
    let Some(doc) = package.xml("meta.xml") else {
        return out;
    };
    let Some(meta) = doc.document_node().find("meta") else {
        return out;
    };
    let first = |name: &str| {
        meta.child(name)
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
    };
    let keywords: Vec<String> = meta
        .elements()
        .filter(|n| n.matches("keyword"))
        .map(|n| squeeze(&n.text()))
        .filter(|t| !t.is_empty())
        .collect();
    for (key, value) in [
        (MetadataKey::Title, first("title")),
        (
            MetadataKey::Author,
            first("creator").or_else(|| first("initial-creator")),
        ),
        (
            MetadataKey::Subject,
            first("subject").or_else(|| first("description")),
        ),
        (
            MetadataKey::Keywords,
            (!keywords.is_empty()).then(|| keywords.join(", ")),
        ),
        (MetadataKey::Language, first("language")),
        (MetadataKey::Creator, first("generator")),
        (MetadataKey::CreationDate, first("creation-date")),
        (MetadataKey::ModificationDate, first("date")),
    ] {
        if let Some(v) = value {
            out.push((key, v));
        }
    }
    out
}

/// `OOXML` `DrawingML` theme colors and major/minor fonts.
#[derive(Debug, Clone, Default)]
pub(super) struct Theme {
    colors: HashMap<String, [u8; 3]>,
    major_latin: Option<String>,
    minor_latin: Option<String>,
    major_ea: Option<String>,
    minor_ea: Option<String>,
    major_cs: Option<String>,
    minor_cs: Option<String>,
}

impl Theme {
    /// Reads a theme part such as `word/theme/theme1.xml` or `ppt/theme/theme1.xml`.
    pub(super) fn read(package: &Package, path: &str) -> Self {
        let mut theme = Self::default();
        // Default Office palette fallback when no theme part exists.
        for (name, rgb) in [
            ("dk1", [0x00, 0x00, 0x00]),
            ("lt1", [0xFF, 0xFF, 0xFF]),
            ("dk2", [0x1F, 0x49, 0x7D]),
            ("lt2", [0xEE, 0xEC, 0xE1]),
            ("accent1", [0x4F, 0x81, 0xBD]),
            ("accent2", [0xC0, 0x50, 0x4D]),
            ("accent3", [0x9B, 0xBB, 0x59]),
            ("accent4", [0x80, 0x64, 0xA2]),
            ("accent5", [0x4B, 0xAC, 0xC6]),
            ("accent6", [0xF7, 0x96, 0x46]),
            ("hlink", [0x00, 0x00, 0xFF]),
            ("folHlink", [0x80, 0x00, 0x80]),
        ] {
            theme.colors.insert(name.to_owned(), rgb);
        }

        let Some(doc) = package.xml(path) else {
            return theme;
        };
        let Some(root) = doc.root() else {
            return theme;
        };
        if let Some(scheme) = root.find("clrScheme") {
            for entry in scheme.elements() {
                let rgb = entry
                    .child("srgbClr")
                    .and_then(|c| attr_local(c, "val"))
                    .and_then(parse_hex_rgb)
                    .or_else(|| {
                        entry
                            .child("sysClr")
                            .and_then(|c| attr_local(c, "lastClr"))
                            .and_then(parse_hex_rgb)
                    });
                if let Some(rgb) = rgb {
                    theme.colors.insert(entry.local_name().to_owned(), rgb);
                }
            }
        }
        if let Some(fonts) = root.find("fontScheme") {
            if let Some(major) = fonts.child("majorFont") {
                theme.major_latin = font_typeface(major, "latin");
                theme.major_ea = font_typeface(major, "ea");
                theme.major_cs = font_typeface(major, "cs");
            }
            if let Some(minor) = fonts.child("minorFont") {
                theme.minor_latin = font_typeface(minor, "latin");
                theme.minor_ea = font_typeface(minor, "ea");
                theme.minor_cs = font_typeface(minor, "cs");
            }
        }
        theme
    }

    /// Resolves a theme color name (e.g. `accent1`, `tx1`, `bg1`, `dark1`, `hyperlink`).
    pub(super) fn color(&self, name: &str) -> Option<[u8; 3]> {
        let key = match name {
            "tx1" | "dark1" | "text1" => "dk1",
            "bg1" | "light1" | "background1" => "lt1",
            "tx2" | "dark2" | "text2" => "dk2",
            "bg2" | "light2" | "background2" => "lt2",
            "hyperlink" => "hlink",
            "followedHyperlink" => "folHlink",
            other => other,
        };
        self.colors.get(key).copied()
    }

    /// Resolves a theme font placeholder or theme slot name.
    pub(super) fn font(&self, slot: &str) -> Option<&str> {
        match slot {
            "+mj-lt" | "majorHAnsi" | "majorAscii" => self.major_latin.as_deref(),
            "+mn-lt" | "minorHAnsi" | "minorAscii" => self.minor_latin.as_deref(),
            "+mj-ea" | "majorEastAsia" => self.major_ea.as_deref().or(self.major_latin.as_deref()),
            "+mn-ea" | "minorEastAsia" => self.minor_ea.as_deref().or(self.minor_latin.as_deref()),
            "+mj-cs" | "majorBidi" => self.major_cs.as_deref().or(self.major_latin.as_deref()),
            "+mn-cs" | "minorBidi" => self.minor_cs.as_deref().or(self.minor_latin.as_deref()),
            _ => None,
        }
    }
}

fn font_typeface(parent: Node<'_>, child: &str) -> Option<String> {
    parent
        .child(child)
        .and_then(|n| attr_local(n, "typeface"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Parses a 6-digit (or 8-digit ARGB) hex color into `[r, g, b]`.
pub(super) fn parse_hex_rgb(text: &str) -> Option<[u8; 3]> {
    let hex = text.trim().trim_start_matches('#');
    if !hex.is_ascii() {
        return None;
    }
    let hex = match hex.len() {
        6 => hex,
        8 => &hex[2..],
        _ => return None,
    };
    let r = u8::from_str_radix(hex.get(0..2)?, 16).ok()?;
    let g = u8::from_str_radix(hex.get(2..4)?, 16).ok()?;
    let b = u8::from_str_radix(hex.get(4..6)?, 16).ok()?;
    Some([r, g, b])
}

/// Formats `[r, g, b]` as a lowercase CSS hex color (`#rrggbb`).
pub(super) fn format_rgb([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Blends an RGB color toward white by `factor` in `0.0..=1.0` (1.0 = original color).
pub(super) fn apply_tint([r, g, b]: [u8; 3], factor: f32) -> [u8; 3] {
    let f = factor.clamp(0.0, 1.0);
    let mix = |c: u8| ((f32::from(c) * f) + 255.0 * (1.0 - f)).round() as u8;
    [mix(r), mix(g), mix(b)]
}

/// Blends an RGB color toward black by `factor` in `0.0..=1.0` (1.0 = original color).
pub(super) fn apply_shade([r, g, b]: [u8; 3], factor: f32) -> [u8; 3] {
    let f = factor.clamp(0.0, 1.0);
    let mix = |c: u8| (f32::from(c) * f).round() as u8;
    [mix(r), mix(g), mix(b)]
}

/// Applies `DrawingML` luminance modulation and offset in HSL space.
pub(super) fn apply_lum([r, g, b]: [u8; 3], lum_mod: f32, lum_off: f32) -> [u8; 3] {
    let (rf, gf, bf) = (
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    );
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let l = (max + min) / 2.0;
    let s = if delta == 0.0 {
        0.0
    } else {
        delta / (1.0 - (2.0 * l - 1.0).abs())
    };
    let h = if delta == 0.0 {
        0.0
    } else if (max - rf).abs() < f32::EPSILON {
        ((gf - bf) / delta).rem_euclid(6.0) / 6.0
    } else if (max - gf).abs() < f32::EPSILON {
        ((bf - rf) / delta + 2.0) / 6.0
    } else {
        ((rf - gf) / delta + 4.0) / 6.0
    };
    let nl = (l * lum_mod + lum_off).clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * nl - 1.0).abs()) * s;
    let x = c * (1.0 - ((h * 6.0) % 2.0 - 1.0).abs());
    let m = nl - c / 2.0;
    let (r1, g1, b1) = match (h * 6.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let byte = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    [byte(r1), byte(g1), byte(b1)]
}

/// Reads a `DrawingML` color child (`srgbClr`, `schemeClr`, `prstClr`, `sysClr`) with modifiers.
pub(super) fn drawing_color(parent: Node<'_>, theme: &Theme) -> Option<String> {
    let (node, mut rgb) = if let Some(n) = parent.child("srgbClr") {
        (n, parse_hex_rgb(attr_local(n, "val")?)?)
    } else if let Some(n) = parent.child("schemeClr") {
        (n, theme.color(attr_local(n, "val")?)?)
    } else if let Some(n) = parent.child("prstClr") {
        (n, preset_color(attr_local(n, "val")?)?)
    } else {
        let n = parent.child("sysClr")?;
        let rgb = attr_local(n, "lastClr")
            .and_then(parse_hex_rgb)
            .or_else(|| preset_color(attr_local(n, "val").unwrap_or_default()))?;
        (n, rgb)
    };

    let mut lum_mod = 1.0_f32;
    let mut lum_off = 0.0_f32;
    let mut has_lum = false;
    for child in node.elements() {
        let val = attr_local(child, "val")
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| v / 100_000.0);
        let Some(v) = val else {
            continue;
        };
        match child.local_name() {
            "tint" => rgb = apply_tint(rgb, v),
            "shade" => rgb = apply_shade(rgb, v),
            "lumMod" => {
                lum_mod = v;
                has_lum = true;
            }
            "lumOff" => {
                lum_off = v;
                has_lum = true;
            }
            _ => {}
        }
    }
    if has_lum {
        rgb = apply_lum(rgb, lum_mod, lum_off);
    }
    Some(format_rgb(rgb))
}

/// Resolves common `DrawingML` preset color names to RGB triples.
pub(super) fn preset_color(name: &str) -> Option<[u8; 3]> {
    Some(match name.to_ascii_lowercase().as_str() {
        "black" | "windowtext" => [0x00, 0x00, 0x00],
        "white" | "window" => [0xFF, 0xFF, 0xFF],
        "red" => [0xFF, 0x00, 0x00],
        "green" => [0x00, 0x80, 0x00],
        "lime" => [0x00, 0xFF, 0x00],
        "blue" => [0x00, 0x00, 0xFF],
        "yellow" => [0xFF, 0xFF, 0x00],
        "cyan" | "aqua" => [0x00, 0xFF, 0xFF],
        "magenta" | "fuchsia" => [0xFF, 0x00, 0xFF],
        "gray" | "grey" => [0x80, 0x80, 0x80],
        "silver" | "lightgray" | "lightgrey" => [0xC0, 0xC0, 0xC0],
        "darkgray" | "darkgrey" => [0xA9, 0xA9, 0xA9],
        "maroon" | "darkred" => [0x80, 0x00, 0x00],
        "navy" | "darkblue" => [0x00, 0x00, 0x80],
        "darkgreen" => [0x00, 0x64, 0x00],
        "olive" => [0x80, 0x80, 0x00],
        "teal" | "darkcyan" => [0x00, 0x80, 0x80],
        "purple" | "darkmagenta" => [0x80, 0x00, 0x80],
        "orange" => [0xFF, 0xA5, 0x00],
        "gold" => [0xFF, 0xD7, 0x00],
        "brown" => [0xA5, 0x2A, 0x2A],
        "pink" => [0xFF, 0xC0, 0xCB],
        "lightblue" => [0xAD, 0xD8, 0xE6],
        "lightgreen" => [0x90, 0xEE, 0x90],
        _ => return None,
    })
}

/// Converts a positive integer into Roman numerals (`1 -> i/I`).
pub(super) fn roman(mut n: usize, upper: bool) -> String {
    if n == 0 || n > 3999 {
        return n.to_string();
    }
    const TABLE: [(usize, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut out = String::new();
    for (val, sym) in TABLE {
        while n >= val {
            out.push_str(sym);
            n -= val;
        }
    }
    if upper {
        out.make_ascii_uppercase();
    }
    out
}

/// Converts a 1-based positive integer into spreadsheet/list letters (`1 -> a/A`, `27 -> aa/AA`).
pub(super) fn alpha_label(mut n: usize, upper: bool) -> String {
    if n == 0 {
        return String::new();
    }
    let mut chars = Vec::new();
    while n > 0 {
        n -= 1;
        let base = if upper { b'A' } else { b'a' };
        chars.push((base + (n % 26) as u8) as char);
        n /= 26;
    }
    chars.reverse();
    chars.into_iter().collect()
}

/// Converts an Excel serial date/time into `(year, month, day, hour, minute, second)`.
pub(super) fn excel_serial_to_datetime(
    serial: f64,
    date_1904: bool,
) -> (i32, u32, u32, u32, u32, u32) {
    let clamped = serial.clamp(-3_000_000.0, 3_000_000.0);
    let mut days = clamped.floor() as i64;
    let frac = (clamped - clamped.floor()).clamp(0.0, 1.0);
    let total_secs = (frac * 86_400.0).round() as u32;
    let (days_bump, secs) = if total_secs >= 86_400 {
        (1, 0)
    } else {
        (0, total_secs)
    };
    days += days_bump;
    let hour = secs / 3600;
    let minute = (secs % 3600) / 60;
    let second = secs % 60;

    // Convert Excel serial day to Unix epoch days (1970-01-01 = 0).
    let unix_days = if date_1904 {
        days - 24_107
    } else {
        // Account for Excel's fictional 1900-02-29 (serial day 60).
        let adjusted = if days >= 60 { days - 1 } else { days };
        adjusted - 25_568
    };
    let (year, month, day) = civil_from_days(unix_days);
    (year, month, day, hour, minute, second)
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y as i32, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roman_and_alpha_labels_work() {
        assert_eq!(roman(4, false), "iv");
        assert_eq!(roman(2024, true), "MMXXIV");
        assert_eq!(alpha_label(1, true), "A");
        assert_eq!(alpha_label(28, true), "AB");
    }

    #[test]
    fn excel_serial_dates_match_gregorian_calendar() {
        // 2024-01-15 12:30:00 in 1900 date system is serial 45306.5208333333...
        assert_eq!(
            excel_serial_to_datetime(45_306.5, false),
            (2024, 1, 15, 12, 0, 0)
        );
        // 1970-01-01 in 1900 date system is serial 25569.
        assert_eq!(
            excel_serial_to_datetime(25_569.0, false),
            (1970, 1, 1, 0, 0, 0)
        );
        // 1904 date system: day 0 is 1904-01-01.
        assert_eq!(excel_serial_to_datetime(0.0, true), (1904, 1, 1, 0, 0, 0));
    }

    #[test]
    fn color_modifiers_stay_in_range() {
        assert_eq!(parse_hex_rgb("FF112233"), Some([0x11, 0x22, 0x33]));
        assert_eq!(format_rgb(apply_tint([0, 0, 0], 0.5)), "#808080");
        assert_eq!(format_rgb(apply_shade([255, 255, 255], 0.5)), "#808080");
        assert_eq!(format_rgb(apply_lum([0, 0, 255], 0.5, 0.0)), "#000080");
    }
}
