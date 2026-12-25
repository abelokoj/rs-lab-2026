//! Embedded subset CID-keyed fonts, Type 3 glyph programs, Standard 14 fonts, and `ToUnicode`.
//!
//! Each font allocates its indirect `/Font` object number on first use so pages can stream
//! straight to disk while glyph usage accumulates; [`FontStore::finish`] subsets and writes every
//! embedded font once at the end of the document.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use rupdf_codec::crypto::sha256;
use rupdf_core::number::format_real_f32;
use rupdf_core::{Matrix, Path, PathSegment, Rect};
use rupdf_display::{GlyphDrawing, GlyphProgram};
use rupdf_font::cmap::write_to_unicode;
use rupdf_font::subset::{
    CffContainer, CffKeying, CmapPolicy, EmbedOptions, FontFileKind, font_file,
};
use rupdf_font::{Font, FontFormat, GlyphId, WritingMode};

use super::conformance::WriterConformanceState;
use super::error::WritePdfError;
use super::objects::{Target, matrix_array, pack, real32, rect_array};
use super::options::PdfALevel;
use crate::syntax::object::int;
use crate::syntax::{Dict, ObjRef, Object, PdfString};

/// The 14 standard PDF Type 1 fonts (usable without embedding in non-archival PDFs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StandardFont {
    /// Helvetica regular.
    Helvetica,
    /// Helvetica bold.
    HelveticaBold,
    /// Helvetica oblique.
    HelveticaOblique,
    /// Helvetica bold oblique.
    HelveticaBoldOblique,
    /// Times Roman.
    TimesRoman,
    /// Times Bold.
    TimesBold,
    /// Times Italic.
    TimesItalic,
    /// Times Bold Italic.
    TimesBoldItalic,
    /// Courier regular.
    Courier,
    /// Courier bold.
    CourierBold,
    /// Courier oblique.
    CourierOblique,
    /// Courier bold oblique.
    CourierBoldOblique,
    /// Symbol.
    Symbol,
    /// `ZapfDingbats`.
    ZapfDingbats,
}

impl StandardFont {
    /// Returns the PDF PostScript `/BaseFont` name.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::Helvetica => "Helvetica",
            Self::HelveticaBold => "Helvetica-Bold",
            Self::HelveticaOblique => "Helvetica-Oblique",
            Self::HelveticaBoldOblique => "Helvetica-BoldOblique",
            Self::TimesRoman => "Times-Roman",
            Self::TimesBold => "Times-Bold",
            Self::TimesItalic => "Times-Italic",
            Self::TimesBoldItalic => "Times-BoldItalic",
            Self::Courier => "Courier",
            Self::CourierBold => "Courier-Bold",
            Self::CourierOblique => "Courier-Oblique",
            Self::CourierBoldOblique => "Courier-BoldOblique",
            Self::Symbol => "Symbol",
            Self::ZapfDingbats => "ZapfDingbats",
        }
    }

    /// Returns whether this font uses its built-in symbolic encoding instead of `WinAnsiEncoding`.
    #[must_use]
    pub const fn is_symbolic(self) -> bool {
        matches!(self, Self::Symbol | Self::ZapfDingbats)
    }

    /// Returns an approximate advance width in em for an ASCII character, used for simple layout.
    #[must_use]
    pub fn approx_advance(self, ch: char) -> f32 {
        if matches!(
            self,
            Self::Courier | Self::CourierBold | Self::CourierOblique | Self::CourierBoldOblique
        ) {
            return 0.6;
        }
        match ch {
            ' ' | 'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' => 0.28,
            'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '-' => 0.34,
            'm' | 'w' | 'M' | 'W' => 0.82,
            'A'..='Z' => 0.67,
            '0'..='9' => 0.56,
            _ => 0.52,
        }
    }
}

/// Result of recording a glyph in a font: the PDF font object, encoded bytes, declared width in
/// thousandths of an em, and whether `/ActualText` must wrap this glyph occurrence.
#[derive(Debug, Clone)]
pub(super) struct EncodedGlyph {
    pub(super) font_ref: ObjRef,
    pub(super) bytes: [u8; 2],
    pub(super) byte_len: usize,
    /// Declared advance width in thousandths of an em (1000 = 1 em).
    pub(super) declared_width_1000: f32,
    /// `true` if the glyph's text at this occurrence disagrees with the font's `ToUnicode` entry.
    pub(super) needs_actual_text: bool,
}

struct CidFontEntry {
    font: Font,
    mode: WritingMode,
    font_ref: ObjRef,
    /// Used glyph IDs (always contains 0).
    used_glyphs: BTreeSet<u32>,
    /// Declared horizontal width in 1000-unit em space per glyph ID.
    widths: BTreeMap<u32, f32>,
    /// Declared vertical metrics `(w1y, vx, vy)` in 1000-unit em space per glyph ID.
    vertical: BTreeMap<u32, (f32, f32, f32)>,
    /// Primary `ToUnicode` mapping per glyph ID.
    to_unicode: BTreeMap<u32, String>,
    /// Glyphs that had no Unicode mapping anywhere (tracked for PDF/A-2u/4 & PDF/UA).
    unmapped_glyphs: BTreeSet<u32>,
}

/// One glyph stored in a Type 3 font bucket (up to 255 codes per bucket).
#[derive(Clone)]
struct Type3GlyphData {
    width_1000: f32,
    bbox_1000: Rect,
    char_proc: Vec<u8>,
    resources: Dict,
    text: Option<String>,
}

struct Type3Bucket {
    font_ref: ObjRef,
    name: String,
    glyphs: Vec<(u8, Type3GlyphData)>,
    /// Maps source key (`u32`, either `GlyphId.0` or char code) -> 1-byte code in this bucket.
    key_to_code: HashMap<u32, u8>,
}

impl Type3Bucket {
    fn new(font_ref: ObjRef, name: String) -> Self {
        Self {
            font_ref,
            name,
            glyphs: Vec::new(),
            key_to_code: HashMap::new(),
        }
    }

    fn is_full(&self) -> bool {
        self.glyphs.len() >= 255
    }
}

/// Manages all fonts (CID-keyed Type 0, Type 3 glyph programs, outline-synthesized Type 3,
/// invisible OCR Type 3, and Standard 14) across a PDF document.
pub(super) struct FontStore {
    subset_fonts: bool,
    /// CID-keyed fonts in deterministic first-seen order.
    cid_fonts: Vec<CidFontEntry>,
    cid_index: HashMap<(u64, WritingMode), usize>,
    /// Type 3 buckets in deterministic first-seen order.
    type3_buckets: Vec<Type3Bucket>,
    /// Maps `(program_key, bucket_seq)` -> index in `type3_buckets`.
    type3_groups: HashMap<u64, Vec<usize>>,
    /// Standard 14 fonts in first-seen order.
    standard_fonts: HashMap<StandardFont, ObjRef>,
    /// Invisible OCR Type 3 font buckets (keyed by Unicode scalar -> `(font_ref, byte)`).
    ocr_buckets: Vec<usize>,
    ocr_char_map: HashMap<char, (ObjRef, u8)>,
}

impl FontStore {
    /// Creates an empty font store.
    pub(super) fn new(subset_fonts: bool) -> Self {
        Self {
            subset_fonts,
            cid_fonts: Vec::new(),
            cid_index: HashMap::new(),
            type3_buckets: Vec::new(),
            type3_groups: HashMap::new(),
            standard_fonts: HashMap::new(),
            ocr_buckets: Vec::new(),
            ocr_char_map: HashMap::new(),
        }
    }

    /// Ensures a Standard 14 Type 1 font is emitted and returns its indirect reference.
    pub(super) fn standard_font<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        font: StandardFont,
        conformance: &mut WriterConformanceState,
    ) -> Result<ObjRef, WritePdfError> {
        if let Some(&id) = self.standard_fonts.get(&font) {
            return Ok(id);
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Font"));
        dict.set("Subtype", Object::name("Type1"));
        dict.set("BaseFont", Object::name(font.pdf_name()));
        if !font.is_symbolic() {
            dict.set("Encoding", Object::name("WinAnsiEncoding"));
        }
        let id = target.add(dict)?;
        self.standard_fonts.insert(font, id);
        conformance
            .unembedded_fonts
            .push(font.pdf_name().to_owned());
        Ok(id)
    }

    /// Registers a `Font` for a given `WritingMode` and returns its pre-allocated `/Font` `ObjRef`
    /// if it can be embedded as a 2-byte CID-keyed Type 0 font, or `None` if it must fall back to
    /// an outline-synthesized Type 3 font (e.g. a Type 1 font without retained source bytes).
    pub(super) fn ensure_cid_font<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        font: &Font,
        mode: WritingMode,
    ) -> Result<Option<usize>, WritePdfError> {
        // Fonts without raw file bytes (e.g. Type 1) or glyph_count > 65535 use Type 3 outlines.
        if font.to_bytes().is_none() {
            return Ok(None);
        }
        let key = (font.id(), mode);
        if let Some(&idx) = self.cid_index.get(&key) {
            return Ok(Some(idx));
        }
        let font_ref = target.allocate()?;
        let mut used_glyphs = BTreeSet::new();
        used_glyphs.insert(0);
        let idx = self.cid_fonts.len();
        self.cid_fonts.push(CidFontEntry {
            font: font.clone(),
            mode,
            font_ref,
            used_glyphs,
            widths: BTreeMap::new(),
            vertical: BTreeMap::new(),
            to_unicode: BTreeMap::new(),
            unmapped_glyphs: BTreeSet::new(),
        });
        self.cid_index.insert(key, idx);
        Ok(Some(idx))
    }

    /// Records a glyph drawn with `font`, returning the encoded PDF string bytes and width info.
    pub(super) fn record_font_glyph<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        font: &Font,
        mode: WritingMode,
        glyph: GlyphId,
        advance_em: f32,
        text: &str,
    ) -> Result<EncodedGlyph, WritePdfError> {
        if let Some(idx) = self.ensure_cid_font(target, font, mode)?
            && let Ok(gid16) = u16::try_from(glyph.0)
        {
            let entry = &mut self.cid_fonts[idx];
            entry.used_glyphs.insert(glyph.0);

            let width_1000 = if advance_em.is_finite() && advance_em >= 0.0 {
                advance_em * 1000.0
            } else {
                entry.font.advance(glyph, WritingMode::Horizontal) * 1000.0
            };
            let declared = match mode {
                WritingMode::Horizontal => *entry.widths.entry(glyph.0).or_insert(width_1000),
                WritingMode::Vertical => {
                    let h_w = entry.font.advance(glyph, WritingMode::Horizontal) * 1000.0;
                    entry.widths.entry(glyph.0).or_insert(h_w);
                    let v_orig = entry.font.vertical_origin(glyph);
                    let v_adv = if advance_em.is_finite() && advance_em > 0.0 {
                        -advance_em * 1000.0
                    } else {
                        -entry.font.advance(glyph, WritingMode::Vertical) * 1000.0
                    };
                    let rec = entry.vertical.entry(glyph.0).or_insert((
                        v_adv,
                        v_orig.x * 1000.0,
                        v_orig.y * 1000.0,
                    ));
                    -rec.0
                }
            };

            let effective_text: Option<String> = if !text.is_empty() {
                Some(text.to_owned())
            } else {
                entry.font.char_for_glyph(glyph).map(String::from)
            };
            let mut needs_actual_text = false;
            match effective_text {
                Some(t) => {
                    match entry.to_unicode.get(&glyph.0) {
                        None => {
                            entry.to_unicode.insert(glyph.0, t);
                        }
                        Some(existing) if !text.is_empty() && existing != &t => {
                            needs_actual_text = true;
                        }
                        Some(_) => {}
                    }
                    entry.unmapped_glyphs.remove(&glyph.0);
                }
                None => {
                    if !entry.to_unicode.contains_key(&glyph.0) && glyph.0 != 0 {
                        entry.unmapped_glyphs.insert(glyph.0);
                    }
                }
            }

            return Ok(EncodedGlyph {
                font_ref: entry.font_ref,
                bytes: gid16.to_be_bytes(),
                byte_len: 2,
                declared_width_1000: declared,
                needs_actual_text,
            });
        }

        // Fallback: synthesize a Type 3 vector glyph from `font.outline(glyph)`.
        let group_key = font.id() ^ 0x5459_5045_3300_0001;
        let width_1000 = if advance_em.is_finite() && advance_em >= 0.0 {
            advance_em * 1000.0
        } else {
            font.advance(glyph, mode) * 1000.0
        };
        let effective_text = if !text.is_empty() {
            Some(text.to_owned())
        } else {
            font.char_for_glyph(glyph).map(String::from)
        };
        self.record_type3_glyph(
            target,
            group_key,
            font.name(),
            glyph.0,
            width_1000,
            effective_text.as_deref(),
            |_target| {
                let outline = font.outline(glyph).unwrap_or_default();
                let bounds = outline.bounds();
                let bbox_1000 = if bounds.is_valid() {
                    Rect::new(
                        bounds.x0 * 1000.0,
                        bounds.y0 * 1000.0,
                        bounds.x1 * 1000.0,
                        bounds.y1 * 1000.0,
                    )
                } else {
                    Rect::new(0.0, 0.0, width_1000, 1000.0)
                };
                let proc_bytes = outline_to_type3_charproc(&outline, width_1000, bbox_1000);
                Ok((proc_bytes, bbox_1000, Dict::new()))
            },
        )
    }

    /// Records a glyph from a [`GlyphProgram`] (PDF Type 3 font) using `render_drawing` to turn
    /// its [`GlyphDrawing`] display list into PDF content bytes + resources.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_program_glyph<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        program: &Arc<dyn GlyphProgram>,
        glyph: GlyphId,
        advance_em: f32,
        text: &str,
        render_drawing: impl FnOnce(
            &mut T,
            &GlyphDrawing,
            f32,
            Rect,
        ) -> Result<(Vec<u8>, Dict), WritePdfError>,
    ) -> Result<EncodedGlyph, WritePdfError> {
        let group_key = (Arc::as_ptr(program) as *const () as usize as u64) ^ 0x5052_4F47_0000_0001;
        let width_1000 = if advance_em.is_finite() && advance_em >= 0.0 {
            advance_em * 1000.0
        } else {
            500.0
        };
        let non_empty = (!text.is_empty()).then_some(text);
        self.record_type3_glyph(
            target,
            group_key,
            program.name(),
            glyph.0,
            width_1000,
            non_empty,
            |target| {
                let b = program.glyph_bounds(glyph);
                let bbox_1000 = if b.is_valid() && !b.is_infinite() {
                    Rect::new(b.x0 * 1000.0, b.y0 * 1000.0, b.x1 * 1000.0, b.y1 * 1000.0)
                } else {
                    Rect::new(0.0, 0.0, width_1000, 1000.0)
                };
                if let Some(drawing) = program.glyph(glyph) {
                    let (bytes, res) = render_drawing(target, &drawing, width_1000, bbox_1000)?;
                    Ok((bytes, bbox_1000, res))
                } else {
                    let empty = format!("{} 0 d0\n", format_real_f32(width_1000)).into_bytes();
                    Ok((empty, bbox_1000, Dict::new()))
                }
            },
        )
    }

    /// Allocates a 1-byte glyph in an invisible glyphless Type 3 font for OCR text layers when no
    /// external font was supplied. Every Unicode scalar maps cleanly through `/ToUnicode`.
    pub(super) fn record_ocr_char<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        ch: char,
    ) -> Result<(ObjRef, u8), WritePdfError> {
        if let Some(&existing) = self.ocr_char_map.get(&ch) {
            return Ok(existing);
        }
        let bucket_idx = match self
            .ocr_buckets
            .last()
            .copied()
            .filter(|&i| !self.type3_buckets[i].is_full())
        {
            Some(i) => i,
            None => {
                let font_ref = target.allocate()?;
                let idx = self.type3_buckets.len();
                let seq = self.ocr_buckets.len();
                self.type3_buckets
                    .push(Type3Bucket::new(font_ref, format!("GlyphlessOCR{seq}")));
                self.ocr_buckets.push(idx);
                idx
            }
        };
        let bucket = &mut self.type3_buckets[bucket_idx];
        let code = (bucket.glyphs.len() + 1) as u8;
        let width_1000 = 500.0_f32;
        bucket.glyphs.push((
            code,
            Type3GlyphData {
                width_1000,
                bbox_1000: Rect::new(0.0, 0.0, width_1000, 1000.0),
                char_proc: b"500 0 d0\n".to_vec(),
                resources: Dict::new(),
                text: Some(ch.to_string()),
            },
        ));
        let font_ref = bucket.font_ref;
        self.ocr_char_map.insert(ch, (font_ref, code));
        Ok((font_ref, code))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_type3_glyph<T: Target + ?Sized>(
        &mut self,
        target: &mut T,
        group_key: u64,
        name: &str,
        glyph_key: u32,
        width_1000: f32,
        text: Option<&str>,
        build: impl FnOnce(&mut T) -> Result<(Vec<u8>, Rect, Dict), WritePdfError>,
    ) -> Result<EncodedGlyph, WritePdfError> {
        if let Some(buckets) = self.type3_groups.get(&group_key) {
            for &b_idx in buckets {
                let bucket = &self.type3_buckets[b_idx];
                if let Some(&code) = bucket.key_to_code.get(&glyph_key) {
                    let glyph = &bucket.glyphs[usize::from(code - 1)].1;
                    let needs_actual = match (text, glyph.text.as_deref()) {
                        (Some(t), Some(existing)) => t != existing,
                        _ => false,
                    };
                    return Ok(EncodedGlyph {
                        font_ref: bucket.font_ref,
                        bytes: [code, 0],
                        byte_len: 1,
                        declared_width_1000: glyph.width_1000,
                        needs_actual_text: needs_actual,
                    });
                }
            }
        }

        let (char_proc, bbox_1000, resources) = build(target)?;
        let bucket_idx = {
            let group = self.type3_groups.entry(group_key).or_default();
            match group
                .last()
                .copied()
                .filter(|&i| !self.type3_buckets[i].is_full())
            {
                Some(i) => i,
                None => {
                    let font_ref = target.allocate()?;
                    let idx = self.type3_buckets.len();
                    let label = if name.is_empty() { "Type3" } else { name };
                    self.type3_buckets
                        .push(Type3Bucket::new(font_ref, label.to_owned()));
                    group.push(idx);
                    idx
                }
            }
        };
        let bucket = &mut self.type3_buckets[bucket_idx];
        let code = (bucket.glyphs.len() + 1) as u8;
        bucket.key_to_code.insert(glyph_key, code);
        bucket.glyphs.push((
            code,
            Type3GlyphData {
                width_1000,
                bbox_1000,
                char_proc,
                resources,
                text: text.map(str::to_owned),
            },
        ));
        Ok(EncodedGlyph {
            font_ref: bucket.font_ref,
            bytes: [code, 0],
            byte_len: 1,
            declared_width_1000: width_1000,
            needs_actual_text: false,
        })
    }

    /// Subsets and writes every allocated font object into `target`.
    pub(super) fn finish<T: Target + ?Sized>(
        &self,
        target: &mut T,
        pdf_a: Option<PdfALevel>,
        conformance: &mut WriterConformanceState,
    ) -> Result<(), WritePdfError> {
        for entry in &self.cid_fonts {
            conformance.missing_unicode_glyphs += entry.unmapped_glyphs.len();
            write_cid_font(target, entry, self.subset_fonts, pdf_a)?;
        }
        for bucket in &self.type3_buckets {
            write_type3_font(target, bucket)?;
        }
        Ok(())
    }
}

fn write_cid_font<T: Target + ?Sized>(
    target: &mut T,
    entry: &CidFontEntry,
    subset: bool,
    pdf_a: Option<PdfALevel>,
) -> Result<(), WritePdfError> {
    let raw = entry
        .font
        .to_bytes()
        .ok_or(WritePdfError::InvalidInput("CID font lacks file bytes"))?;
    let embed_opts = EmbedOptions {
        cmap: CmapPolicy::Drop,
        keying: CffKeying::Identity,
        container: CffContainer::Bare,
    };

    let fallback_kind = match entry.font.format() {
        FontFormat::OpenTypeCff => FontFileKind::OpenType,
        FontFormat::Cff => FontFileKind::CidFontType0C,
        _ => FontFileKind::TrueType,
    };
    let (font_file_data, file_kind, lengths, is_subset) = if subset {
        match font_file(&raw, 0, &entry.used_glyphs, &embed_opts) {
            Ok(ff) => (ff.data, ff.kind, ff.lengths, true),
            Err(_) => {
                // Fall back to embedding the full font file if subsetting fails on unusual tables.
                let all: BTreeSet<u32> = (0..entry.font.glyph_count()).collect();
                match font_file(&raw, 0, &all, &embed_opts) {
                    Ok(ff) => (ff.data, ff.kind, ff.lengths, false),
                    Err(_) => (raw.clone(), fallback_kind, vec![raw.len()], false),
                }
            }
        }
    } else {
        let all: BTreeSet<u32> = (0..entry.font.glyph_count()).collect();
        match font_file(&raw, 0, &all, &embed_opts) {
            Ok(ff) => (ff.data, ff.kind, ff.lengths, false),
            Err(_) => (raw.clone(), fallback_kind, vec![raw.len()], false),
        }
    };

    let clean_name = sanitize_ps_name(entry.font.name());
    let base_font = if is_subset {
        let tag = subset_tag(&clean_name, &entry.used_glyphs);
        format!("{tag}+{clean_name}")
    } else {
        clean_name
    };

    // Write embedded font stream.
    let mut ff_dict = Dict::new();
    if let Some(subtype) = file_kind.stream_subtype() {
        ff_dict.set("Subtype", Object::name(subtype));
    }
    for (idx, &len) in lengths.iter().enumerate() {
        let key = match idx {
            0 => "Length1",
            1 => "Length2",
            2 => "Length3",
            _ => continue,
        };
        ff_dict.set(key, int(len));
    }
    let font_stream = pack(ff_dict, font_file_data);
    let font_stream_ref = target.add(font_stream)?;

    // Build /FontDescriptor.
    let metrics = entry.font.metrics();
    let bbox = entry.font.bbox();
    let mut flags: i64 = 4; // Symbolic (composite CIDFont).
    if entry.font.is_monospace() {
        flags |= 1;
    }
    if entry.font.is_serif() {
        flags |= 2;
    }
    if entry.font.is_italic() {
        flags |= 64;
    }
    let stem_v = if entry.font.is_bold() { 120 } else { 80 };
    let cap_height = metrics.cap_height.unwrap_or(metrics.ascent * 0.72) * 1000.0;

    let mut desc = Dict::new();
    desc.set("Type", Object::name("FontDescriptor"));
    desc.set("FontName", Object::name(&base_font));
    desc.set("Flags", flags);
    desc.set(
        "FontBBox",
        rect_array(Rect::new(
            bbox.x0 * 1000.0,
            bbox.y0 * 1000.0,
            bbox.x1 * 1000.0,
            bbox.y1 * 1000.0,
        )),
    );
    desc.set("ItalicAngle", real32(metrics.italic_angle));
    desc.set("Ascent", real32(metrics.ascent * 1000.0));
    desc.set("Descent", real32(metrics.descent * 1000.0));
    desc.set("CapHeight", real32(cap_height));
    desc.set("StemV", stem_v);
    desc.set(file_kind.descriptor_key(), font_stream_ref);

    // PDF/A-1b requires /CIDSet bitset stream for subset CIDFonts (ISO 19005-1, 6.3.5).
    if is_subset && pdf_a == Some(PdfALevel::A1b) {
        let max_cid = entry.used_glyphs.iter().copied().max().unwrap_or(0);
        let mut bits = vec![0u8; (max_cid as usize / 8) + 1];
        for &cid in &entry.used_glyphs {
            let idx = cid as usize / 8;
            let mask = 0x80u8 >> (cid as usize % 8);
            if let Some(slot) = bits.get_mut(idx) {
                *slot |= mask;
            }
        }
        let cidset_ref = target.add(pack(Dict::new(), bits))?;
        desc.set("CIDSet", cidset_ref);
    }
    let desc_ref = target.add(desc)?;

    // Build descendant CIDFont dictionary.
    let is_truetype = matches!(file_kind, FontFileKind::TrueType);
    let mut sys_info = Dict::new();
    sys_info.set("Registry", PdfString::new("Adobe"));
    sys_info.set("Ordering", PdfString::new("Identity"));
    sys_info.set("Supplement", 0);

    let mut cid_font = Dict::new();
    cid_font.set("Type", Object::name("Font"));
    cid_font.set(
        "Subtype",
        Object::name(if is_truetype {
            "CIDFontType2"
        } else {
            "CIDFontType0"
        }),
    );
    cid_font.set("BaseFont", Object::name(&base_font));
    cid_font.set("CIDSystemInfo", sys_info);
    cid_font.set("FontDescriptor", desc_ref);
    cid_font.set("DW", 1000);
    if !entry.widths.is_empty() {
        cid_font.set("W", build_w_array(&entry.widths));
    }
    if entry.mode == WritingMode::Vertical {
        cid_font.set("DW2", vec![Object::Int(880), Object::Int(-1000)]);
        if !entry.vertical.is_empty() {
            cid_font.set("W2", build_w2_array(&entry.vertical));
        }
    }
    if is_truetype {
        cid_font.set("CIDToGIDMap", Object::name("Identity"));
    }
    let cid_ref = target.add(cid_font)?;

    // Build /ToUnicode CMap stream.
    let to_unicode_bytes = write_to_unicode(&entry.to_unicode, 2);
    let to_unicode_ref = target.add(pack(Dict::new(), to_unicode_bytes))?;

    // Write the pre-allocated Type 0 root font dictionary.
    let encoding = match entry.mode {
        WritingMode::Horizontal => "Identity-H",
        WritingMode::Vertical => "Identity-V",
    };
    let mut type0 = Dict::new();
    type0.set("Type", Object::name("Font"));
    type0.set("Subtype", Object::name("Type0"));
    type0.set("BaseFont", Object::name(&base_font));
    type0.set("Encoding", Object::name(encoding));
    type0.set("DescendantFonts", vec![Object::Reference(cid_ref)]);
    type0.set("ToUnicode", to_unicode_ref);
    target.put(entry.font_ref, type0.into())
}

fn write_type3_font<T: Target + ?Sized>(
    target: &mut T,
    bucket: &Type3Bucket,
) -> Result<(), WritePdfError> {
    let mut char_procs = Dict::new();
    let mut differences: Vec<Object> = Vec::new();
    let mut widths: Vec<Object> = Vec::new();
    let mut to_unicode_map: BTreeMap<u32, String> = BTreeMap::new();
    let mut merged_resources = Dict::new();
    let mut font_bbox = Rect::INVALID;

    let first_char = bucket.glyphs.first().map_or(0, |(c, _)| *c);
    let last_char = bucket.glyphs.last().map_or(0, |(c, _)| *c);
    if !bucket.glyphs.is_empty() {
        differences.push(Object::Int(i64::from(first_char)));
    }
    for (code, glyph) in &bucket.glyphs {
        let gname = format!("g{code}");
        let proc_ref = target.add(pack(Dict::new(), glyph.char_proc.clone()))?;
        char_procs.set(&gname, proc_ref);
        differences.push(Object::name(&gname));
        widths.push(real32(glyph.width_1000));
        font_bbox = font_bbox.enclose(glyph.bbox_1000);
        if let Some(text) = &glyph.text {
            to_unicode_map.insert(u32::from(*code), text.clone());
        }
        merge_resource_dicts(&mut merged_resources, &glyph.resources);
    }
    if !font_bbox.is_valid() {
        font_bbox = Rect::new(0.0, 0.0, 1000.0, 1000.0);
    }

    let mut encoding = Dict::new();
    encoding.set("Type", Object::name("Encoding"));
    encoding.set("Differences", differences);

    let mut dict = Dict::new();
    dict.set("Type", Object::name("Font"));
    dict.set("Subtype", Object::name("Type3"));
    if !bucket.name.is_empty() {
        dict.set("Name", Object::name(&bucket.name));
    }
    dict.set("FontBBox", rect_array(font_bbox));
    dict.set(
        "FontMatrix",
        matrix_array(Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0)),
    );
    dict.set("CharProcs", char_procs);
    dict.set("Encoding", encoding);
    dict.set("FirstChar", i64::from(first_char));
    dict.set("LastChar", i64::from(last_char));
    dict.set("Widths", widths);
    if !merged_resources.is_empty() {
        dict.set("Resources", merged_resources);
    }
    if !to_unicode_map.is_empty() {
        let tu_bytes = write_to_unicode(&to_unicode_map, 1);
        let tu_ref = target.add(pack(Dict::new(), tu_bytes))?;
        dict.set("ToUnicode", tu_ref);
    }
    target.put(bucket.font_ref, dict.into())
}

/// Formats a compact `CIDFont` `/W` array coalescing contiguous glyph IDs.
fn build_w_array(widths: &BTreeMap<u32, f32>) -> Vec<Object> {
    let mut out = Vec::new();
    let mut iter = widths.iter().peekable();
    while let Some((&start_cid, &first_w)) = iter.next() {
        let mut run = vec![real32(first_w)];
        let mut last_cid = start_cid;
        while let Some(&(&next_cid, &next_w)) = iter.peek() {
            if next_cid != last_cid + 1 {
                break;
            }
            iter.next();
            run.push(real32(next_w));
            last_cid = next_cid;
        }
        out.push(Object::Int(i64::from(start_cid)));
        out.push(run.into());
    }
    out
}

/// Formats a compact `CIDFont` `/W2` array for vertical writing mode.
fn build_w2_array(vertical: &BTreeMap<u32, (f32, f32, f32)>) -> Vec<Object> {
    let mut out = Vec::new();
    for (&cid, &(w1y, vx, vy)) in vertical {
        out.push(Object::Int(i64::from(cid)));
        out.push(vec![real32(w1y), real32(vx), real32(vy)].into());
    }
    out
}

/// Deterministic 6-letter uppercase subset tag derived from font name and glyph set.
fn subset_tag(name: &str, glyphs: &BTreeSet<u32>) -> String {
    let mut seed = Vec::with_capacity(name.len() + glyphs.len() * 4);
    seed.extend_from_slice(name.as_bytes());
    seed.push(0);
    for &g in glyphs {
        seed.extend_from_slice(&g.to_le_bytes());
    }
    let hash = sha256(&seed);
    (0..6).map(|i| char::from(b'A' + (hash[i] % 26))).collect()
}

fn sanitize_ps_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| {
            c.is_ascii_graphic()
                && !matches!(
                    c,
                    '/' | '(' | ')' | '<' | '>' | '[' | ']' | '{' | '}' | '%' | '#'
                )
        })
        .collect();
    if cleaned.is_empty() {
        "EmbeddedFont".to_owned()
    } else {
        cleaned
    }
}

fn outline_to_type3_charproc(outline: &Path, width_1000: f32, bbox: Rect) -> Vec<u8> {
    let mut out = format!(
        "{} 0 {} {} {} {} d1\n",
        format_real_f32(width_1000),
        format_real_f32(bbox.x0),
        format_real_f32(bbox.y0),
        format_real_f32(bbox.x1),
        format_real_f32(bbox.y1),
    );
    if !outline.is_empty() {
        for seg in outline.segments() {
            match *seg {
                PathSegment::MoveTo(p) => {
                    out.push_str(&format!(
                        "{} {} m\n",
                        format_real_f32(p.x * 1000.0),
                        format_real_f32(p.y * 1000.0)
                    ));
                }
                PathSegment::LineTo(p) => {
                    out.push_str(&format!(
                        "{} {} l\n",
                        format_real_f32(p.x * 1000.0),
                        format_real_f32(p.y * 1000.0)
                    ));
                }
                PathSegment::CurveTo(c1, c2, end) => {
                    out.push_str(&format!(
                        "{} {} {} {} {} {} c\n",
                        format_real_f32(c1.x * 1000.0),
                        format_real_f32(c1.y * 1000.0),
                        format_real_f32(c2.x * 1000.0),
                        format_real_f32(c2.y * 1000.0),
                        format_real_f32(end.x * 1000.0),
                        format_real_f32(end.y * 1000.0),
                    ));
                }
                PathSegment::Close => out.push_str("h\n"),
            }
        }
        out.push_str("f\n");
    }
    out.into_bytes()
}

fn merge_resource_dicts(dest: &mut Dict, src: &Dict) {
    for (category, obj) in src.iter() {
        let Some(src_cat) = obj.as_dict() else {
            continue;
        };
        let mut merged = dest
            .get_bytes(category.as_bytes())
            .and_then(Object::as_dict)
            .cloned()
            .unwrap_or_default();
        for (name, val) in src_cat.iter() {
            merged.insert(name.clone(), val.clone());
        }
        dest.insert(category.clone(), merged.into());
    }
}
