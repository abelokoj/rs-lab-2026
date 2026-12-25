//! Whole-document font resubsetting: shrinks embedded `TrueType` and CFF font streams to only
//! the glyphs actually referenced by pages.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_core::CancelToken;
use rupdf_font::subset::{
    CffContainer, CffKeying, CmapPolicy, EmbedOptions, FontFileKind, font_file,
};

use super::ProtectError;
use super::fields::form;
use super::read;
use crate::content::page_usage;
use crate::resource::Loader;
use crate::syntax::{Dict, Edit, File, ObjRef, Object, Stream};

const FLATE_LEVEL: u8 = 6;

/// Whether [`resubset_fonts`] also subsets fonts listed in `/AcroForm /DR` (default resources).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FormFontPolicy {
    /// Keep fonts referenced by interactive form default resources un-subsetted so users can
    /// continue typing arbitrary characters into form fields.
    #[default]
    KeepWhole,
    /// Subset form fonts as well.
    SubsetAll,
}

/// Options for [`resubset_fonts`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResubsetOptions {
    /// How to handle fonts listed in `/AcroForm /DR`.
    pub form_fonts: FormFontPolicy,
    /// Only replace font streams when the subsetted stream is strictly smaller (default `true`).
    pub keep_smaller_only: bool,
}

impl ResubsetOptions {
    /// Default options: keep form fonts whole and only replace streams that shrink.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            form_fonts: FormFontPolicy::KeepWhole,
            keep_smaller_only: true,
        }
    }
}

impl Default for ResubsetOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// Summary of what [`resubset_fonts`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ResubsetReport {
    /// Embedded fonts inspected.
    pub fonts_inspected: usize,
    /// Embedded fonts successfully resubsetted.
    pub fonts_resubsetted: usize,
    /// Compressed stream bytes before resubsetting (for changed fonts).
    pub bytes_before: usize,
    /// Compressed stream bytes after resubsetting (for changed fonts).
    pub bytes_after: usize,
}

/// Subsets every embedded `TrueType` and CFF font in `file` to the union of glyphs used across all
/// pages, preserving glyph IDs so content streams do not need rewriting.
///
/// # Errors
///
/// Fails if page usage analysis fails or `cancel` is cancelled. Fonts whose program cannot be
/// subsetted (such as Type 1 or damaged fonts) are skipped with a diagnostic warning.
pub fn resubset_fonts(
    file: &File,
    loader: &Loader,
    options: &ResubsetOptions,
    cancel: &CancelToken,
) -> Result<(File, ResubsetReport), ProtectError> {
    cancel.check()?;
    let loader = loader.with_file(file.clone());

    let protected_fonts = if options.form_fonts == FormFontPolicy::KeepWhole {
        form_font_objects(file)
    } else {
        HashSet::new()
    };

    // 1. Collect used glyph IDs per embedded font descriptor across every page so multiple font
    // dictionaries sharing one `/FontDescriptor` union their glyph sets safely.
    struct DescriptorUsage {
        desc_ref: ObjRef,
        font_name: String,
        keep_cmap: bool,
        used_glyphs: BTreeSet<u32>,
    }
    let mut by_descriptor: BTreeMap<u32, DescriptorUsage> = BTreeMap::new();
    for page_index in 0..file.page_count() {
        cancel.check()?;
        let usage = page_usage(&loader, page_index, cancel)?;
        for fu in usage.fonts {
            if !fu.is_embedded {
                continue;
            }
            let Some(font_ref) = fu.object.as_reference() else {
                continue;
            };
            if protected_fonts.contains(&font_ref.number) {
                continue;
            }
            let Object::Dict(font_dict) = file.object(font_ref) else {
                continue;
            };
            let Some(desc_ref) = find_descriptor_ref(file, &font_dict) else {
                continue;
            };
            let is_composite = is_composite_font(file, &font_dict);
            let is_two_byte = is_two_byte_composite(file, &font_dict);
            let entry = by_descriptor
                .entry(desc_ref.number)
                .or_insert_with(|| DescriptorUsage {
                    desc_ref,
                    font_name: fu.font.name().to_owned(),
                    keep_cmap: false,
                    used_glyphs: BTreeSet::new(),
                });
            if !is_composite {
                entry.keep_cmap = true;
            }
            entry.used_glyphs.insert(0); // Always retain .notdef.
            entry.used_glyphs.extend(&fu.glyphs);
            if !fu.code_lengths.is_empty() {
                for (code, byte_len) in fu.code_lengths {
                    let bytes = encode_code_with_len(code, byte_len, is_two_byte);
                    for ch in fu.font.decode(&bytes) {
                        if let Some(gid) = ch.glyph {
                            entry.used_glyphs.insert(gid.0);
                        }
                    }
                }
            } else {
                for code in fu.codes {
                    let bytes = encode_code_bytes(code, is_two_byte);
                    for ch in fu.font.decode(&bytes) {
                        if let Some(gid) = ch.glyph {
                            entry.used_glyphs.insert(gid.0);
                        }
                    }
                }
            }
        }
    }

    let mut edit = Edit::new(file);
    let mut report = ResubsetReport::default();

    // 2. Subset each font stream referenced by the font descriptor (or descendant font).
    for (_, entry) in by_descriptor {
        cancel.check()?;
        let desc_ref = entry.desc_ref;
        let Object::Dict(desc_dict) = file.object(desc_ref) else {
            continue;
        };
        let Some((stream_key, orig_stream)) = find_font_stream(file, &desc_dict) else {
            continue;
        };

        report.fonts_inspected += 1;
        let raw_program = file.stream_bytes(&orig_stream).data;
        if raw_program.is_empty() {
            continue;
        }
        let orig_subtype = read::name(file, &orig_stream.dict, "Subtype");
        let embed_opts = EmbedOptions {
            cmap: if entry.keep_cmap {
                CmapPolicy::Keep
            } else {
                CmapPolicy::Drop
            },
            keying: CffKeying::Preserve,
            container: if orig_subtype.as_deref() == Some("OpenType") {
                CffContainer::OpenType
            } else {
                CffContainer::Bare
            },
        };

        let subsetted = match font_file(&raw_program, 0, &entry.used_glyphs, &embed_opts) {
            Ok(built) => built,
            Err(error) => {
                file.diagnostics()
                    .warn(format!("font {} not resubsetted: {error}", entry.font_name));
                continue;
            }
        };

        if subsetted.kind == FontFileKind::Type1 {
            continue;
        }

        let compressed = encode_flate(&subsetted.data, FLATE_LEVEL);
        let orig_stored = orig_stream.data.len();
        if options.keep_smaller_only && compressed.len() >= orig_stored {
            continue;
        }

        let mut new_stream_dict = Dict::new();
        new_stream_dict.set("Filter", Object::name("FlateDecode"));
        if let Some(&len1) = subsetted.lengths.first() {
            new_stream_dict.set("Length1", read::count(len1));
        }
        if let Some(sub) = subsetted.kind.stream_subtype() {
            new_stream_dict.set("Subtype", Object::name(sub));
        }
        let new_stream_ref = edit.add(Stream::new(new_stream_dict, compressed.clone()));

        let new_key = subsetted.kind.descriptor_key();
        let mut new_desc = Dict::clone(&desc_dict);
        new_desc.remove(stream_key);
        new_desc.set(new_key, new_stream_ref);
        edit.set(desc_ref, new_desc);

        report.fonts_resubsetted += 1;
        report.bytes_before += orig_stored;
        report.bytes_after += compressed.len();
    }

    Ok((edit.commit(), report))
}

fn is_composite_font(file: &File, font_dict: &Dict) -> bool {
    read::name(file, font_dict, "Subtype").as_deref() == Some("Type0")
        || font_dict.contains_key("DescendantFonts")
}

fn is_two_byte_composite(file: &File, font_dict: &Dict) -> bool {
    if !is_composite_font(file, font_dict) {
        return false;
    }
    match read::name(file, font_dict, "Encoding").as_deref() {
        Some("Identity-H" | "Identity-V") => true,
        Some(name) if name.contains("UCS2") || name.contains("UTF16") => true,
        None => true,
        _ => false,
    }
}

fn encode_code_with_len(code: u32, byte_len: u8, is_two_byte_composite: bool) -> Vec<u8> {
    if is_two_byte_composite && code <= 0xFFFF {
        return (code as u16).to_be_bytes().to_vec();
    }
    match byte_len {
        1 => vec![code as u8],
        2 => (code as u16).to_be_bytes().to_vec(),
        3 => {
            let b = code.to_be_bytes();
            vec![b[1], b[2], b[3]]
        }
        4 => code.to_be_bytes().to_vec(),
        _ => encode_code_bytes(code, is_two_byte_composite),
    }
}

fn encode_code_bytes(code: u32, is_two_byte_composite: bool) -> Vec<u8> {
    if is_two_byte_composite && code <= 0xFFFF {
        (code as u16).to_be_bytes().to_vec()
    } else if code <= 0xFF {
        vec![code as u8]
    } else if code <= 0xFFFF {
        (code as u16).to_be_bytes().to_vec()
    } else {
        code.to_be_bytes().to_vec()
    }
}

fn form_font_objects(file: &File) -> HashSet<u32> {
    let mut set = HashSet::new();
    let acro = form(file);
    let dr = read::dict(file, &acro, "DR");
    let fonts = read::dict(file, &dr, "Font");
    for (_, val) in fonts.iter() {
        if let Some(id) = val.as_reference() {
            set.insert(id.number);
        }
    }
    set
}

fn find_descriptor_ref(file: &File, font_dict: &Dict) -> Option<ObjRef> {
    if let Some(desc) = font_dict
        .get("FontDescriptor")
        .and_then(Object::as_reference)
    {
        return Some(desc);
    }
    let descendants = read::array(file, font_dict, "DescendantFonts");
    let first = descendants.first()?;
    let resolved = file.resolve(first);
    resolved
        .as_dict()?
        .get("FontDescriptor")
        .and_then(Object::as_reference)
}

fn find_font_stream(file: &File, desc: &Dict) -> Option<(&'static str, Arc<Stream>)> {
    for key in ["FontFile2", "FontFile3", "FontFile"] {
        if let Some(obj) = desc.get(key)
            && let Some(id) = obj.as_reference()
            && let Object::Stream(stream) = file.object(id)
        {
            return Some((key, stream));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use super::*;
    use crate::protect::testing::page_file;
    use crate::resource::LoaderOptions;

    #[test]
    fn resubsets_embedded_truetype_font_with_unused_glyphs() {
        // Build a synthetic TrueType font with 120 glyphs (100+ unused) so subsetting shrinks it.
        let ttf = synthetic_ttf(120);
        let mut edit = Edit::new(&page_file("", "", ""));
        let mut ff_dict = Dict::new();
        ff_dict.set("Length1", read::count(ttf.len()));
        let ff_ref = edit.add(Stream::new(ff_dict, ttf));

        let mut desc = Dict::new();
        desc.set("Type", Object::name("FontDescriptor"));
        desc.set("FontName", Object::name("TestFont"));
        desc.set("FontFile2", ff_ref);
        let desc_ref = edit.add(desc);

        let mut font = Dict::new();
        font.set("Type", Object::name("Font"));
        font.set("Subtype", Object::name("TrueType"));
        font.set("BaseFont", Object::name("TestFont"));
        font.set("Encoding", Object::name("WinAnsiEncoding"));
        font.set("FontDescriptor", desc_ref);
        let font_ref = edit.add(font);

        let mut fonts = Dict::new();
        fonts.set("F1", font_ref);
        let mut res = Dict::new();
        res.set("Font", fonts);
        let content_ref = edit.add(Stream::new(Dict::new(), b"BT /F1 12 Tf (A) Tj ET".to_vec()));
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
        let (out, report) = resubset_fonts(
            &file,
            &loader,
            &ResubsetOptions::new(),
            &CancelToken::default(),
        )
        .expect("resubsets");
        assert_eq!(report.fonts_inspected, 1);
        assert_eq!(report.fonts_resubsetted, 1);
        assert!(report.bytes_after < report.bytes_before);
        assert_eq!(out.page_count(), 1);
    }

    #[test]
    fn resubsets_identity_h_composite_font_preserving_low_cids() {
        // Verify encode_code_bytes encodes CIDs < 0x100 as 2 big-endian bytes for Identity-H.
        assert_eq!(encode_code_bytes(0x0041, true), vec![0x00, 0x41]);
        assert_eq!(encode_code_bytes(0x0001, true), vec![0x00, 0x01]);
        assert_eq!(encode_code_bytes(0x0041, false), vec![0x41]);

        // Build an embedded Type0 / Identity-H CIDFontType2 with 120 glyphs where the page uses
        // 2-byte codes <0001> and <0002> (both < 0x100!).
        let ttf = synthetic_ttf(120);
        let mut edit = Edit::new(&page_file("", "", ""));
        let mut ff_dict = Dict::new();
        ff_dict.set("Length1", read::count(ttf.len()));
        let ff_ref = edit.add(Stream::new(ff_dict, ttf));

        let mut desc = Dict::new();
        desc.set("Type", Object::name("FontDescriptor"));
        desc.set("FontName", Object::name("TestCID"));
        desc.set("Flags", 4);
        desc.set("FontFile2", ff_ref);
        let desc_ref = edit.add(desc);

        let mut cid_font = Dict::new();
        cid_font.set("Type", Object::name("Font"));
        cid_font.set("Subtype", Object::name("CIDFontType2"));
        cid_font.set("BaseFont", Object::name("TestCID"));
        cid_font.set("CIDToGIDMap", Object::name("Identity"));
        cid_font.set("FontDescriptor", desc_ref);
        cid_font.set("DW", 500);
        let cid_ref = edit.add(cid_font);

        let mut type0 = Dict::new();
        type0.set("Type", Object::name("Font"));
        type0.set("Subtype", Object::name("Type0"));
        type0.set("BaseFont", Object::name("TestCID"));
        type0.set("Encoding", Object::name("Identity-H"));
        type0.set("DescendantFonts", vec![Object::from(cid_ref)]);
        let font_ref = edit.add(type0);

        let mut fonts = Dict::new();
        fonts.set("F1", font_ref);
        let mut res = Dict::new();
        res.set("Font", fonts);
        let content_ref = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 12 Tf <00010002> Tj ET".to_vec(),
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
        let (out, report) = resubset_fonts(
            &file,
            &loader,
            &ResubsetOptions::new(),
            &CancelToken::default(),
        )
        .expect("resubsets Identity-H");
        assert_eq!(report.fonts_resubsetted, 1);

        // Reload the subsetted embedded font program and verify glyphs 1 and 2 still have outlines!
        let Object::Dict(out_desc) = out.object(desc_ref) else {
            panic!("descriptor");
        };
        let (_, stream) = find_font_stream(&out, &out_desc).expect("font stream");
        let program_bytes = out.stream_bytes(&stream).data;
        let parsed = rupdf_font::Font::from_bytes(Arc::from(program_bytes), 0).expect("parses ttf");
        let g1 = parsed
            .outline(rupdf_font::GlyphId(1))
            .expect("glyph 1 outline");
        let g2 = parsed
            .outline(rupdf_font::GlyphId(2))
            .expect("glyph 2 outline");
        assert!(!g1.is_empty(), "glyph 1 (<0001>) must be retained");
        assert!(!g2.is_empty(), "glyph 2 (<0002>) must be retained");
    }

    fn synthetic_ttf(glyphs: u16) -> Vec<u8> {
        let words = |values: &[i32]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|v| (*v as u16).to_be_bytes())
                .collect()
        };
        let mut glyph = words(&[1, 0, 0, 500, 500, 3, 0]);
        glyph.extend([1; 4]);
        glyph.extend(words(&[0, 500, 0, -500, 0, 0, 500, 0]));
        let mut head = words(&[1, 0, 1, 0, 0, 0, 0x5f0f, 0x3cf5, 0, 1000]);
        head.extend([0; 16]);
        head.extend(words(&[0, 0, 500, 500, 0, 8, 2, 0, 0]));
        let count = i32::from(glyphs);
        let mut hhea = words(&[1, 0, 800, -200, 0, 1000, 0, 0, 500, 1, 0, 0, 0, 0, 0, 0, 0]);
        hhea.extend(words(&[count]));
        let maxp = words(&[1, 0, count, 4, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        let hmtx = (0..count).flat_map(|n| words(&[n * 10 + 400, 0])).collect();
        let glyf = glyph.repeat(usize::from(glyphs));
        let half = glyph.len() as i32 / 2;
        let loca = (0..=count).flat_map(|n| words(&[n * half])).collect();

        // Format 6 cmap mapping 'A' (65) -> glyph 1.
        let mut cmap = words(&[0, 1, 3, 1, 0, 12]);
        cmap.extend(words(&[6, 12, 0, 65, 1, 1]));

        let parts: [(&[u8; 4], Vec<u8>); 7] = [
            (b"cmap", cmap),
            (b"glyf", glyf),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", loca),
            (b"maxp", maxp),
        ];
        let mut out = words(&[1, 0, 7, 64, 2, 48]);
        let mut offset = 12 + parts.len() * 16;
        for (tag, data) in &parts {
            out.extend(*tag);
            out.extend([0; 4]);
            out.extend((offset as u32).to_be_bytes());
            out.extend((data.len() as u32).to_be_bytes());
            offset += data.len().next_multiple_of(4);
        }
        for (_, data) in parts {
            out.extend(&data);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }
}
