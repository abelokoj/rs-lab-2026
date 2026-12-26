//! Hancom Office `HWPX` (`OWPML`, KS X 6101).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::archive::normalize_name;
use rupdf_core::xml::{Node, NodeKind, escape_attribute};
use rupdf_core::{Diagnostics, DocumentFormat};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, address, font_family, push_text, squeeze};
use super::super::math::hwpx_eq_to_mathml;
use super::super::package::Package;
use super::{
    MAX_COLS, MAX_DEPTH, MAX_ROWS, alpha_label, attr_local, check_manifest_encryption, format_rgb,
    hwp_to_pt, parse_hex_rgb, roman,
};
use crate::fixed::uri;
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Maximum hierarchy levels tracked for `HWPX` numbering and outline definitions.
const MAX_NUM_LEVELS: usize = 10;

/// Base style sheet for `HWPX` sections.
const BASE_CSS: &str = "body { font-family: \"Malgun Gothic\", sans-serif; font-size: 10pt; line-height: 1.5; margin: 0; }
p { margin: 0 0 4pt 0; }
h1, h2, h3, h4, h5, h6 { break-after: avoid; }
table { border-collapse: collapse; margin: 6pt 0; }
td, th { border: 0.5pt solid #888; padding: 2.5pt 4pt; vertical-align: middle; }
img { max-width: 100%; }
div.hwpx-shape { border: 0.75pt solid #888; padding: 3pt 5pt; margin: 4pt 0; box-sizing: border-box; }
div.notes-section { border-top: 0.75pt solid #888; margin-top: 12pt; padding-top: 6pt; font-size: 9pt; }
a.note-ref { text-decoration: none; }";

/// Opens a Hancom Office `HWPX` document.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if the container is encrypted, or [`ReflowError::Corrupt`]
/// if no section XML files can be found.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let package = Package::open(data, options)?;
    check_manifest_encryption(&package)?;

    let hpf_path = find_hpf_path(&package).unwrap_or_else(|| "Contents/content.hpf".to_owned());
    let (metadata, manifest, section_paths, header_path) = read_hpf(&package, &hpf_path);

    let header_path = header_path.unwrap_or_else(|| "Contents/header.xml".to_owned());
    let header_styles = HeaderStyles::read(&package, &header_path);

    let sections = if section_paths.is_empty() {
        discover_sections(&package)
    } else {
        section_paths
    };
    if sections.is_empty() {
        return Err(ReflowError::Corrupt("the HWPX document has no sections"));
    }

    let doc_title = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Title)
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let language = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Language)
        .map(|(_, v)| v.as_str());

    let mut chapters = Vec::with_capacity(sections.len());
    let mut toc = Vec::new();
    let mut heading_id = 0_usize;

    for (sec_idx, sec_path) in sections.iter().enumerate() {
        let Some(sec_doc) = package.xml(sec_path) else {
            continue;
        };
        let Some(sec_root) = sec_doc.root() else {
            continue;
        };
        let chapter_path = format!("sections/sec{sec_idx}.xhtml");
        let mut notes = Vec::new();
        let mut header_text = None;
        let mut footer_text = None;
        let default_outline_id = sec_root
            .find("secPr")
            .and_then(|sp| attr_local(sp, "outlineNumberingIDRef"))
            .map(str::to_owned);

        let mut renderer = SectionRenderer {
            package: &package,
            manifest: &manifest,
            styles: &header_styles,
            diagnostics: &options.diagnostics,
            default_outline_id: default_outline_id.as_deref(),
            chapter_path: &chapter_path,
            toc: &mut toc,
            notes: &mut notes,
            heading_id: &mut heading_id,
            header_text: &mut header_text,
            footer_text: &mut footer_text,
            numbering_state: HashMap::new(),
        };

        let mut body_html = String::new();
        let page_css = extract_page_css(sec_root);
        renderer.render_block_children(sec_root, &mut body_html, 0);

        if !notes.is_empty() {
            body_html.push_str("<div class=\"notes-section\"><h3>Notes</h3>");
            for (idx, (id, html)) in notes.into_iter().enumerate() {
                let num = idx + 1;
                let _ = write!(
                    body_html,
                    "<div id=\"{}\"><strong>[{num}]</strong> {html}</div>",
                    escape_attribute(&id)
                );
            }
            body_html.push_str("</div>");
        }

        let mut full_page_css = page_css;
        if let Some(h) = header_text {
            let esc = h.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = write!(
                full_page_css,
                " @page {{ @top-center {{ content: \"{esc}\"; font-size: 8.5pt; color: #555; }} }}"
            );
        }
        if let Some(f) = footer_text {
            let esc = f.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = write!(
                full_page_css,
                " @page {{ @bottom-center {{ content: \"{esc}\"; font-size: 8.5pt; color: #555; }} }}"
            );
        }

        let mut source = HtmlSource::xhtml(
            markup::document(doc_title, language, "", &body_html),
            chapter_path,
        );
        source.css.push(BASE_CSS.to_owned());
        if !full_page_css.is_empty() {
            source.css.push(full_page_css);
        }
        source.page = PageSizing::Document;
        chapters.push(Chapter::new(source));
    }

    if chapters.is_empty() {
        return Err(ReflowError::Corrupt(
            "the HWPX document has no readable sections",
        ));
    }

    let mut builder = Book::builder(DocumentFormat::Hwpx)
        .chapters(chapters)
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

// ---------------------------------------------------------------------------
// Package Manifest (`content.hpf`) & Header Styles (`header.xml`)
// ---------------------------------------------------------------------------

fn find_hpf_path(package: &Package) -> Option<String> {
    let container = package.xml("META-INF/container.xml")?;
    let rf = container.document_node().find("rootfile")?;
    let path = attr_local(rf, "full-path")?;
    Some(normalize_name(path))
}

type HpfInfo = (
    Vec<(MetadataKey, String)>,
    HashMap<String, String>,
    Vec<String>,
    Option<String>,
);

fn read_hpf(package: &Package, hpf_path: &str) -> HpfInfo {
    let mut metadata = vec![(MetadataKey::Format, "HWPX".to_owned())];
    let mut manifest: HashMap<String, String> = HashMap::new();
    let mut sections: Vec<String> = Vec::new();
    let mut header_path: Option<String> = None;

    let Some(doc) = package.xml(hpf_path) else {
        return (metadata, manifest, sections, header_path);
    };
    let Some(root) = doc.root() else {
        return (metadata, manifest, sections, header_path);
    };

    if let Some(meta) = root.child("metadata") {
        if let Some(title) = meta
            .child("title")
            .map(|n| squeeze(&n.text()))
            .filter(|s| !s.is_empty())
        {
            metadata.push((MetadataKey::Title, title));
        }
        if let Some(lang) = meta
            .child("language")
            .map(|n| squeeze(&n.text()))
            .filter(|s| !s.is_empty())
        {
            metadata.push((MetadataKey::Language, lang));
        }
        for m in meta.elements().filter(|n| n.matches("meta")) {
            let name = attr_local(m, "name").unwrap_or_default();
            let val = squeeze(&m.text());
            if val.is_empty() {
                continue;
            }
            let key = match name.to_ascii_lowercase().as_str() {
                "creator" | "author" => MetadataKey::Author,
                "subject" | "description" => MetadataKey::Subject,
                "keyword" | "keywords" => MetadataKey::Keywords,
                "createddate" => MetadataKey::CreationDate,
                "modifieddate" => MetadataKey::ModificationDate,
                _ => continue,
            };
            metadata.push((key, val));
        }
    }

    if let Some(man) = root.child("manifest") {
        for item in man.elements().filter(|n| n.matches("item")) {
            let (Some(id), Some(href)) = (attr_local(item, "id"), attr_local(item, "href")) else {
                continue;
            };
            if let Some(resolved) = uri::resolve(hpf_path, href) {
                if id == "header" || resolved.to_ascii_lowercase().ends_with("header.xml") {
                    header_path = Some(resolved.clone());
                }
                manifest.insert(id.to_owned(), resolved);
            }
        }
    }

    if let Some(spine) = root.child("spine") {
        for itemref in spine.elements().filter(|n| n.matches("itemref")) {
            let Some(idref) = attr_local(itemref, "idref") else {
                continue;
            };
            if idref == "header" {
                continue;
            }
            if let Some(path) = manifest.get(idref)
                && !path.to_ascii_lowercase().ends_with("header.xml")
            {
                sections.push(path.clone());
            }
        }
    }

    (metadata, manifest, sections, header_path)
}

fn discover_sections(package: &Package) -> Vec<String> {
    let mut found: Vec<String> = package
        .archive
        .names()
        .into_iter()
        .filter(|n| {
            let lower = n.to_ascii_lowercase();
            lower.starts_with("contents/section") && lower.ends_with(".xml")
        })
        .collect();
    found.sort_by(|a, b| rupdf_core::natural_cmp(a, b));
    found
}

#[derive(Debug, Clone, Default)]
struct CharProp {
    size_pt: Option<f32>,
    color: Option<String>,
    shade: Option<String>,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    superscript: bool,
    subscript: bool,
    font_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParaHeadingKind {
    Number,
    Bullet,
    Outline,
}

#[derive(Debug, Clone)]
struct ParaHeading {
    kind: ParaHeadingKind,
    id_ref: String,
    /// Normalized 1-based hierarchy level (`1..=MAX_NUM_LEVELS`).
    level: usize,
}

#[derive(Debug, Clone, Default)]
struct ParaProp {
    align: Option<&'static str>,
    indent: Option<f32>,
    left: Option<f32>,
    right: Option<f32>,
    before: Option<f32>,
    after: Option<f32>,
    line_height: Option<String>,
    heading: Option<ParaHeading>,
}

#[derive(Debug, Clone, Default)]
struct BorderFill {
    background: Option<String>,
    top: Option<String>,
    bottom: Option<String>,
    left: Option<String>,
    right: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct HwpStyleDef {
    heading_level: Option<usize>,
    para_pr: Option<String>,
    char_pr: Option<String>,
}

#[derive(Debug, Clone)]
struct ParaHeadSpec {
    start: usize,
    num_format: String,
    template: String,
}

#[derive(Debug, Clone)]
struct HwpNumbering {
    start: usize,
    levels: HashMap<usize, ParaHeadSpec>,
}

#[derive(Debug, Clone)]
struct HwpBullet {
    bullet_char: String,
}

#[derive(Debug, Default)]
struct HeaderStyles {
    char_props: HashMap<String, CharProp>,
    para_props: HashMap<String, ParaProp>,
    border_fills: HashMap<String, BorderFill>,
    styles: HashMap<String, HwpStyleDef>,
    numberings: HashMap<String, HwpNumbering>,
    first_numbering_id: Option<String>,
    bullets: HashMap<String, HwpBullet>,
    first_bullet_id: Option<String>,
}

impl HeaderStyles {
    fn read(package: &Package, path: &str) -> Self {
        let mut out = Self::default();
        let Some(doc) = package.xml(path) else {
            return out;
        };
        let Some(root) = doc.root() else {
            return out;
        };

        // Read font tables keyed by `(lang, id)`.
        let mut fonts: HashMap<(String, String), String> = HashMap::new();
        if let Some(ff_list) = root.find("fontfaces") {
            for ff in ff_list.elements().filter(|n| n.matches("fontface")) {
                let lang = attr_local(ff, "lang").unwrap_or("HANGUL").to_owned();
                for f in ff.elements().filter(|n| n.matches("font")) {
                    if let (Some(id), Some(face)) = (attr_local(f, "id"), attr_local(f, "face")) {
                        fonts.insert((lang.clone(), id.to_owned()), face.to_owned());
                    }
                }
            }
        }

        if let Some(nums) = root.find("numberings") {
            for num in nums.elements().filter(|n| n.matches("numbering")) {
                let Some(id) = attr_local(num, "id") else {
                    continue;
                };
                if out.first_numbering_id.is_none() {
                    out.first_numbering_id = Some(id.to_owned());
                }
                let start = attr_local(num, "start")
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|&v| v > 0)
                    .unwrap_or(1);
                let mut raw_heads = Vec::new();
                let mut has_zero_lvl = false;
                for ph in num.elements().filter(|n| n.matches("paraHead")) {
                    let lvl = attr_local(ph, "level")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                    if lvl == 0 {
                        has_zero_lvl = true;
                    }
                    let ph_start = attr_local(ph, "start")
                        .and_then(|v| v.parse::<usize>().ok())
                        .filter(|&v| v > 0)
                        .unwrap_or(start);
                    let num_format = attr_local(ph, "numFormat").unwrap_or("DIGIT").to_owned();
                    let template = ph.text().trim().to_owned();
                    raw_heads.push((lvl, ph_start, num_format, template));
                }
                let mut levels = HashMap::new();
                for (lvl, ph_start, num_format, template) in raw_heads {
                    let norm_lvl =
                        if has_zero_lvl { lvl + 1 } else { lvl }.clamp(1, MAX_NUM_LEVELS);
                    levels.insert(
                        norm_lvl,
                        ParaHeadSpec {
                            start: ph_start,
                            num_format,
                            template,
                        },
                    );
                }
                out.numberings
                    .insert(id.to_owned(), HwpNumbering { start, levels });
            }
        }

        if let Some(buls) = root.find("bullets") {
            for bul in buls.elements().filter(|n| n.matches("bullet")) {
                let Some(id) = attr_local(bul, "id") else {
                    continue;
                };
                if out.first_bullet_id.is_none() {
                    out.first_bullet_id = Some(id.to_owned());
                }
                let raw_char = attr_local(bul, "char")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        bul.child("paraHead")
                            .map(|ph| ph.text().trim().to_owned())
                            .filter(|s| !s.is_empty())
                    });
                let bullet_char = normalize_bullet_char(raw_char.as_deref());
                out.bullets.insert(id.to_owned(), HwpBullet { bullet_char });
            }
        }

        if let Some(cps) = root.find("charProperties") {
            for cp in cps.elements().filter(|n| n.matches("charPr")) {
                let Some(id) = attr_local(cp, "id") else {
                    continue;
                };
                let size_pt = attr_local(cp, "height")
                    .and_then(|v| v.parse::<f32>().ok())
                    .filter(|&v| v > 0.0)
                    .map(hwp_to_pt);
                let color = attr_local(cp, "textColor").and_then(parse_hwp_color);
                let shade = attr_local(cp, "shadeColor")
                    .filter(|v| !v.eq_ignore_ascii_case("none"))
                    .and_then(parse_hwp_color);
                let bold = cp.child("bold").is_some();
                let italic = cp.child("italic").is_some();
                let underline = cp
                    .child("underline")
                    .is_some_and(|u| attr_local(u, "type") != Some("NONE"));
                let strike = cp
                    .child("strikeout")
                    .is_some_and(|s| attr_local(s, "shape") != Some("NONE"));
                let superscript = cp.child("supscript").is_some();
                let subscript = cp.child("subscript").is_some();
                let font_name = cp.child("fontRef").and_then(|fr| {
                    attr_local(fr, "hangul")
                        .and_then(|fid| fonts.get(&("HANGUL".to_owned(), fid.to_owned())))
                        .or_else(|| {
                            attr_local(fr, "latin")
                                .and_then(|fid| fonts.get(&("LATIN".to_owned(), fid.to_owned())))
                        })
                        .cloned()
                });
                out.char_props.insert(
                    id.to_owned(),
                    CharProp {
                        size_pt,
                        color,
                        shade,
                        bold,
                        italic,
                        underline,
                        strike,
                        superscript,
                        subscript,
                        font_name,
                    },
                );
            }
        }

        if let Some(pps) = root.find("paraProperties") {
            let zero_based_headings = pps
                .elements()
                .filter(|n| n.matches("paraPr"))
                .filter_map(|pp| pp.child("heading"))
                .any(|h| {
                    matches!(attr_local(h, "type"), Some("NUMBER" | "BULLET" | "OUTLINE"))
                        && attr_local(h, "level") == Some("0")
                });

            for pp in pps.elements().filter(|n| n.matches("paraPr")) {
                let Some(id) = attr_local(pp, "id") else {
                    continue;
                };
                let align = pp
                    .child("align")
                    .and_then(|a| attr_local(a, "horizontal"))
                    .and_then(|h| match h {
                        "LEFT" => Some("left"),
                        "RIGHT" => Some("right"),
                        "CENTER" => Some("center"),
                        "JUSTIFY" | "DISTRIBUTE" => Some("justify"),
                        _ => None,
                    });
                let margin = pp.child("margin");
                let margin_val = |name: &str| {
                    margin
                        .and_then(|m| m.child(name))
                        .and_then(|n| attr_local(n, "value"))
                        .and_then(|v| v.parse::<f32>().ok())
                        .map(|v| hwp_to_pt(v) / 2.0)
                };
                let line_height = pp.child("lineSpacing").and_then(|ls| {
                    let val = attr_local(ls, "value")?.parse::<f32>().ok()?;
                    match attr_local(ls, "type").unwrap_or("PERCENT") {
                        "PERCENT" if val > 0.0 => {
                            Some(format!("{:.2}", (val / 100.0).clamp(0.8, 4.0)))
                        }
                        "FIXED" if val > 0.0 => Some(Pt(hwp_to_pt(val)).to_string()),
                        _ => None,
                    }
                });
                let heading = pp.child("heading").and_then(|h| {
                    let kind = match attr_local(h, "type")? {
                        "NUMBER" => ParaHeadingKind::Number,
                        "BULLET" => ParaHeadingKind::Bullet,
                        "OUTLINE" => ParaHeadingKind::Outline,
                        _ => return None,
                    };
                    let id_ref = attr_local(h, "idRef").unwrap_or("0").to_owned();
                    let raw_lvl = attr_local(h, "level")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(usize::from(!zero_based_headings));
                    let level = if zero_based_headings {
                        raw_lvl + 1
                    } else {
                        raw_lvl.max(1)
                    }
                    .clamp(1, MAX_NUM_LEVELS);
                    Some(ParaHeading {
                        kind,
                        id_ref,
                        level,
                    })
                });
                out.para_props.insert(
                    id.to_owned(),
                    ParaProp {
                        align,
                        indent: margin_val("intent"),
                        left: margin_val("left"),
                        right: margin_val("right"),
                        before: margin_val("prev"),
                        after: margin_val("next"),
                        line_height,
                        heading,
                    },
                );
            }
        }

        if let Some(bfs) = root.find("borderFills") {
            for bf in bfs.elements().filter(|n| n.matches("borderFill")) {
                let Some(id) = attr_local(bf, "id") else {
                    continue;
                };
                let background = bf
                    .find("winBrush")
                    .and_then(|b| attr_local(b, "faceColor"))
                    .filter(|v| !v.eq_ignore_ascii_case("none"))
                    .and_then(parse_hwp_color);
                out.border_fills.insert(
                    id.to_owned(),
                    BorderFill {
                        background,
                        top: bf.child("topBorder").and_then(parse_hwp_border),
                        bottom: bf.child("bottomBorder").and_then(parse_hwp_border),
                        left: bf.child("leftBorder").and_then(parse_hwp_border),
                        right: bf.child("rightBorder").and_then(parse_hwp_border),
                    },
                );
            }
        }

        if let Some(st_list) = root.find("styles") {
            for st in st_list.elements().filter(|n| n.matches("style")) {
                let Some(id) = attr_local(st, "id") else {
                    continue;
                };
                let name = attr_local(st, "engName")
                    .or_else(|| attr_local(st, "name"))
                    .unwrap_or_default();
                let heading_level = parse_heading_level(name);
                out.styles.insert(
                    id.to_owned(),
                    HwpStyleDef {
                        heading_level,
                        para_pr: attr_local(st, "paraPrIDRef").map(str::to_owned),
                        char_pr: attr_local(st, "charPrIDRef").map(str::to_owned),
                    },
                );
            }
        }

        out
    }

    fn resolve_numbering(
        &self,
        id_ref: &str,
        fallback_id: Option<&str>,
    ) -> Option<(&str, &HwpNumbering)> {
        if id_ref != "0"
            && let Some((k, v)) = self.numberings.get_key_value(id_ref)
        {
            return Some((k.as_str(), v));
        }
        if let Some(fb) = fallback_id
            && let Some((k, v)) = self.numberings.get_key_value(fb)
        {
            return Some((k.as_str(), v));
        }
        if let Some((k, v)) = self.numberings.get_key_value("1") {
            return Some((k.as_str(), v));
        }
        let first = self.first_numbering_id.as_deref()?;
        self.numberings
            .get_key_value(first)
            .map(|(k, v)| (k.as_str(), v))
    }

    fn resolve_bullet(&self, id_ref: &str) -> Option<&HwpBullet> {
        if id_ref != "0"
            && let Some(b) = self.bullets.get(id_ref)
        {
            return Some(b);
        }
        if let Some(b) = self.bullets.get("1") {
            return Some(b);
        }
        let first = self.first_bullet_id.as_deref()?;
        self.bullets.get(first)
    }
}

fn normalize_bullet_char(raw: Option<&str>) -> String {
    let Some(s) = raw else {
        return "\u{2022}".to_owned();
    };
    let mut out = String::new();
    for ch in s.chars() {
        let mapped = match ch {
            '\u{f06c}' => '\u{25cf}',
            '\u{f06e}' | '\u{f0a7}' => '\u{25a0}',
            '\u{f075}' => '\u{25c6}',
            '\u{f0d8}' => '\u{27a2}',
            '\u{f0fc}' => '\u{2713}',
            c if ('\u{e000}'..='\u{f8ff}').contains(&c) => '\u{2022}',
            c => c,
        };
        out.push(mapped);
    }
    if out.is_empty() {
        "\u{2022}".to_owned()
    } else {
        out
    }
}

fn format_hwp_num(n: usize, fmt: &str) -> String {
    const HANGUL_SYLLABLES: [char; 14] = [
        '가', '나', '다', '라', '마', '바', '사', '아', '자', '차', '카', '타', '파', '하',
    ];
    const HANGUL_JAMO: [char; 14] = [
        'ㄱ', 'ㄴ', 'ㄷ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅅ', 'ㅇ', 'ㅈ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
    ];
    const HANJA_DIGITS: [char; 10] = ['一', '二', '三', '四', '五', '六', '七', '八', '九', '十'];
    let idx = n.max(1);
    match fmt {
        "ROMAN_CAPITAL" => roman(idx, true),
        "ROMAN_SMALL" => roman(idx, false),
        "LATIN_CAPITAL" => alpha_label(idx, true),
        "LATIN_SMALL" => alpha_label(idx, false),
        "CIRCLED_DIGIT" => {
            if (1..=20).contains(&idx)
                && let Some(c) = char::from_u32(0x2460 + (idx as u32 - 1))
            {
                c.to_string()
            } else {
                format!("({idx})")
            }
        }
        "CIRCLED_LATIN_CAPITAL" => {
            if (1..=26).contains(&idx)
                && let Some(c) = char::from_u32(0x24B6 + (idx as u32 - 1))
            {
                c.to_string()
            } else {
                format!("({})", alpha_label(idx, true))
            }
        }
        "CIRCLED_LATIN_SMALL" => {
            if (1..=26).contains(&idx)
                && let Some(c) = char::from_u32(0x24D0 + (idx as u32 - 1))
            {
                c.to_string()
            } else {
                format!("({})", alpha_label(idx, false))
            }
        }
        "HANGUL_SYLLABLE" => HANGUL_SYLLABLES
            .get((idx - 1) % HANGUL_SYLLABLES.len())
            .copied()
            .unwrap_or('가')
            .to_string(),
        "CIRCLED_HANGUL_SYLLABLE" => {
            if (1..=14).contains(&idx)
                && let Some(c) = char::from_u32(0x326E + (idx as u32 - 1))
            {
                c.to_string()
            } else {
                format!("({})", HANGUL_SYLLABLES[(idx - 1) % HANGUL_SYLLABLES.len()])
            }
        }
        "HANGUL_JAMO" => HANGUL_JAMO
            .get((idx - 1) % HANGUL_JAMO.len())
            .copied()
            .unwrap_or('ㄱ')
            .to_string(),
        "CIRCLED_HANGUL_JAMO" => {
            if (1..=14).contains(&idx)
                && let Some(c) = char::from_u32(0x3260 + (idx as u32 - 1))
            {
                c.to_string()
            } else {
                format!("({})", HANGUL_JAMO[(idx - 1) % HANGUL_JAMO.len()])
            }
        }
        "HANJA_DIGIT" => {
            if (1..=10).contains(&idx) {
                HANJA_DIGITS[idx - 1].to_string()
            } else {
                idx.to_string()
            }
        }
        _ => idx.to_string(),
    }
}

fn parse_hwp_color(val: &str) -> Option<String> {
    parse_hex_rgb(val).map(format_rgb)
}

fn parse_hwp_border(node: Node<'_>) -> Option<String> {
    let kind = attr_local(node, "type").unwrap_or("NONE");
    if kind.eq_ignore_ascii_case("NONE") {
        return Some("none".to_owned());
    }
    let line = match kind {
        "DASH" | "LONG_DASH" => "dashed",
        "DOT" => "dotted",
        "DOUBLE_SLIM" => "double",
        _ => "solid",
    };
    let color = attr_local(node, "color")
        .and_then(parse_hwp_color)
        .unwrap_or_else(|| "#000000".to_owned());
    Some(format!("0.5pt {line} {color}"))
}

fn parse_heading_level(name: &str) -> Option<usize> {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("outline ")
        .or_else(|| lower.strip_prefix("heading "))
        .or_else(|| lower.strip_prefix("개요 "))?;
    let n: usize = rest.trim().parse().ok()?;
    (1..=6).contains(&n).then_some(n)
}

fn extract_page_css(sec_root: Node<'_>) -> String {
    let Some(page_pr) = sec_root.find("pagePr") else {
        return "@page { size: 595.28pt 841.89pt; margin: 56.69pt; }".to_owned();
    };
    let mut w = attr_local(page_pr, "width")
        .and_then(|v| v.parse::<f32>().ok())
        .map_or(595.28, hwp_to_pt)
        .clamp(72.0, 14_400.0);
    let mut h = attr_local(page_pr, "height")
        .and_then(|v| v.parse::<f32>().ok())
        .map_or(841.89, hwp_to_pt)
        .clamp(72.0, 14_400.0);
    if attr_local(page_pr, "landscape") == Some("WIDELY") && w < h {
        std::mem::swap(&mut w, &mut h);
    }
    let margin = page_pr.child("margin");
    let get = |name: &str, def: f32| {
        margin
            .and_then(|m| attr_local(m, name))
            .and_then(|v| v.parse::<f32>().ok())
            .map_or(def, hwp_to_pt)
            .clamp(0.0, 400.0)
    };
    let top = get("top", 56.69) + get("header", 0.0);
    let bottom = get("bottom", 56.69) + get("footer", 0.0);
    let left = get("left", 56.69);
    let right = get("right", 56.69);
    format!(
        "@page {{ size: {} {}; margin: {} {} {} {}; }}",
        Pt(w),
        Pt(h),
        Pt(top),
        Pt(right),
        Pt(bottom),
        Pt(left)
    )
}

// ---------------------------------------------------------------------------
// `<hp:switch>` Branch Selection Helpers
// ---------------------------------------------------------------------------

fn is_drawing_shape_tag(name: &str) -> bool {
    matches!(
        name,
        "rect"
            | "ellipse"
            | "arc"
            | "polygon"
            | "curve"
            | "connectLine"
            | "line"
            | "container"
            | "textart"
    )
}

fn is_handled_block_child(node: Node<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match node.local_name() {
        "p" => true,
        "switch" => select_switch_branch(node, |n| is_handled_block_child(n, depth + 1)).is_some(),
        _ => false,
    }
}

fn is_handled_para_child(node: Node<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match node.local_name() {
        "run" => true,
        "switch" => select_switch_branch(node, |n| is_handled_para_child(n, depth + 1)).is_some(),
        _ => false,
    }
}

fn is_handled_run_child(node: Node<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match node.local_name() {
        "t" | "tbl" | "pic" | "ctrl" => true,
        "equation" => node
            .child("script")
            .is_some_and(|s| !s.text().trim().is_empty()),
        name if is_drawing_shape_tag(name) => true,
        "switch" => select_switch_branch(node, |n| is_handled_run_child(n, depth + 1)).is_some(),
        _ => false,
    }
}

fn is_handled_container_child(node: Node<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match node.local_name() {
        "pic" | "tbl" | "subList" | "drawText" | "caption" => true,
        "equation" => node
            .child("script")
            .is_some_and(|s| !s.text().trim().is_empty()),
        name if is_drawing_shape_tag(name) => true,
        "switch" => {
            select_switch_branch(node, |n| is_handled_container_child(n, depth + 1)).is_some()
        }
        _ => false,
    }
}

/// Selects the first `<hp:case>` that contains at least one handled element, or falls back to
/// `<hp:default>` when no `<hp:case>` contains a handled element.
fn select_switch_branch<'doc>(
    sw: Node<'doc>,
    is_handled: impl Fn(Node<'doc>) -> bool,
) -> Option<Node<'doc>> {
    for case in sw.elements().filter(|n| n.matches("case")) {
        if case.elements().any(&is_handled) {
            return Some(case);
        }
    }
    sw.child("default")
}

// ---------------------------------------------------------------------------
// Section Rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CounterState {
    counts: [usize; MAX_NUM_LEVELS],
    started: [bool; MAX_NUM_LEVELS],
}

impl Default for CounterState {
    fn default() -> Self {
        Self {
            counts: [0; MAX_NUM_LEVELS],
            started: [false; MAX_NUM_LEVELS],
        }
    }
}

struct SectionRenderer<'a> {
    package: &'a Package,
    manifest: &'a HashMap<String, String>,
    styles: &'a HeaderStyles,
    diagnostics: &'a Diagnostics,
    default_outline_id: Option<&'a str>,
    chapter_path: &'a str,
    toc: &'a mut Vec<TocEntry>,
    notes: &'a mut Vec<(String, String)>,
    heading_id: &'a mut usize,
    header_text: &'a mut Option<String>,
    footer_text: &'a mut Option<String>,
    numbering_state: HashMap<String, CounterState>,
}

impl SectionRenderer<'_> {
    fn render_block_children(&mut self, parent: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in parent.elements() {
            match child.local_name() {
                "p" => self.render_paragraph(child, out, depth),
                "switch" => {
                    if let Some(branch) =
                        select_switch_branch(child, |n| is_handled_block_child(n, depth + 1))
                    {
                        self.render_block_children(branch, out, depth + 1);
                    } else if let Some(first_case) = child.child("case") {
                        self.render_block_children(first_case, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn next_heading_prefix(&mut self, heading: &ParaHeading) -> Option<String> {
        match heading.kind {
            ParaHeadingKind::Bullet => {
                let bullet = self
                    .styles
                    .resolve_bullet(&heading.id_ref)
                    .map_or("\u{2022}", |b| b.bullet_char.as_str());
                Some(format!("{bullet} "))
            }
            ParaHeadingKind::Number | ParaHeadingKind::Outline => {
                let fallback = if heading.kind == ParaHeadingKind::Outline {
                    self.default_outline_id
                } else {
                    None
                };
                let resolved = self.styles.resolve_numbering(&heading.id_ref, fallback);
                let scope_id = resolved.map_or(heading.id_ref.as_str(), |(id, _)| id);
                let num_def = resolved.map(|(_, d)| d);
                let scope_prefix = match heading.kind {
                    ParaHeadingKind::Outline => "outline",
                    ParaHeadingKind::Number => "number",
                    ParaHeadingKind::Bullet => "bullet",
                };
                let scope_key = format!("{scope_prefix}:{scope_id}");
                let lvl = heading.level.clamp(1, MAX_NUM_LEVELS);
                let lvl_idx = lvl - 1;
                let state = self.numbering_state.entry(scope_key).or_default();

                for anc in 0..lvl_idx {
                    if !state.started[anc] {
                        let anc_start = num_def
                            .and_then(|d| {
                                d.levels.get(&(anc + 1)).map(|s| s.start).or(Some(d.start))
                            })
                            .unwrap_or(1);
                        state.counts[anc] = anc_start;
                        state.started[anc] = true;
                    }
                }
                if !state.started[lvl_idx] {
                    let start = num_def
                        .and_then(|d| d.levels.get(&lvl).map(|s| s.start).or(Some(d.start)))
                        .unwrap_or(1);
                    state.counts[lvl_idx] = start;
                    state.started[lvl_idx] = true;
                } else {
                    state.counts[lvl_idx] += 1;
                }
                for deeper in (lvl_idx + 1)..MAX_NUM_LEVELS {
                    state.counts[deeper] = 0;
                    state.started[deeper] = false;
                }

                let counts_snapshot = state.counts;
                let Some(def) = num_def else {
                    return Some(format!("{}. ", counts_snapshot[lvl_idx]));
                };
                let head = def.levels.get(&lvl);
                let raw_tmpl = head.map(|h| h.template.as_str()).filter(|s| !s.is_empty());
                let default_tmpl;
                let tmpl = match raw_tmpl {
                    Some(t) => t,
                    None => {
                        default_tmpl = format!("^{lvl}.");
                        default_tmpl.as_str()
                    }
                };
                let expanded = expand_hwp_numbering_template(tmpl, lvl, &counts_snapshot, def);
                (!expanded.is_empty()).then(|| format!("{expanded} "))
            }
        }
    }

    fn render_paragraph(&mut self, para: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let style_def = attr_local(para, "styleIDRef").and_then(|id| self.styles.styles.get(id));
        let para_pr_id = attr_local(para, "paraPrIDRef")
            .or_else(|| style_def.and_then(|s| s.para_pr.as_deref()));
        let para_pr = para_pr_id.and_then(|id| self.styles.para_props.get(id));

        let mut css = Css::default();
        if let Some(pp) = para_pr {
            if let Some(a) = pp.align {
                css.set("text-align", a);
            }
            if let Some(v) = pp.indent {
                css.set("text-indent", Pt(v));
            }
            if let Some(v) = pp.left {
                css.set("margin-left", Pt(v));
            }
            if let Some(v) = pp.right {
                css.set("margin-right", Pt(v));
            }
            if let Some(v) = pp.before {
                css.set("margin-top", Pt(v));
            }
            if let Some(v) = pp.after {
                css.set("margin-bottom", Pt(v));
            }
            if let Some(lh) = &pp.line_height {
                css.set("line-height", lh);
            }
        }
        if attr_local(para, "pageBreak") == Some("1") {
            css.set("break-before", "page");
        }

        let para_heading = para_pr.and_then(|pp| pp.heading.clone());
        let list_prefix = para_heading
            .as_ref()
            .and_then(|h| self.next_heading_prefix(h));

        let heading_lvl = if depth == 0 {
            style_def.and_then(|s| s.heading_level).or_else(|| {
                para_heading
                    .as_ref()
                    .and_then(|h| (h.kind == ParaHeadingKind::Outline).then(|| h.level.clamp(1, 6)))
            })
        } else {
            None
        };
        let tag_name = match heading_lvl {
            Some(1) => "h1",
            Some(2) => "h2",
            Some(3) => "h3",
            Some(4) => "h4",
            Some(5) => "h5",
            Some(6) => "h6",
            _ => "p",
        };

        let mut anchor_id = None;
        if heading_lvl.is_some() {
            let text = squeeze(&para.text());
            if !text.is_empty() {
                *self.heading_id += 1;
                let id = format!("hdg_{}", *self.heading_id);
                let toc_title = match &list_prefix {
                    Some(p) => format!("{p}{text}"),
                    None => text,
                };
                self.toc.push(TocEntry::new(
                    toc_title,
                    format!("{}#{id}", address(self.chapter_path)),
                ));
                anchor_id = Some(id);
            }
        }

        let _ = write!(out, "<{tag_name}");
        if let Some(id) = &anchor_id {
            let _ = write!(out, " id=\"{id}\"");
        }
        out.push_str(&css.attribute());
        out.push('>');

        let mut link_open = false;
        let before = out.len();
        if let Some(prefix) = &list_prefix {
            out.push_str("<span class=\"hwpx-marker\">");
            push_text(out, prefix);
            out.push_str("</span>");
        }

        let default_char_pr = style_def.and_then(|s| s.char_pr.as_deref());
        self.render_para_children(para, default_char_pr, &mut link_open, out, depth + 1);

        if link_open {
            out.push_str("</a>");
        }
        if out.len() == before {
            out.push_str("&#160;");
        }
        let _ = write!(out, "</{tag_name}>");
    }

    fn render_para_children(
        &mut self,
        parent: Node<'_>,
        default_char_pr: Option<&str>,
        link_open: &mut bool,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in parent.elements() {
            match child.local_name() {
                "run" => {
                    let char_pr_id = attr_local(child, "charPrIDRef").or(default_char_pr);
                    self.render_run(child, char_pr_id, link_open, out, depth + 1);
                }
                "switch" => {
                    let branch =
                        select_switch_branch(child, |n| is_handled_para_child(n, depth + 1))
                            .or_else(|| child.child("case"));
                    if let Some(b) = branch {
                        self.render_para_children(b, default_char_pr, link_open, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn render_run(
        &mut self,
        run: Node<'_>,
        char_pr_id: Option<&str>,
        link_open: &mut bool,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut css = Css::default();
        if let Some(cp) = char_pr_id.and_then(|id| self.styles.char_props.get(id)) {
            if let Some(f) = &cp.font_name {
                css.set("font-family", font_family(f));
            }
            if let Some(sz) = cp.size_pt {
                css.set("font-size", Pt(sz));
            }
            if let Some(c) = &cp.color {
                css.set("color", c);
            }
            if let Some(bg) = &cp.shade {
                css.set("background-color", bg);
            }
            if cp.bold {
                css.set("font-weight", "bold");
            }
            if cp.italic {
                css.set("font-style", "italic");
            }
            match (cp.underline, cp.strike) {
                (true, true) => css.set("text-decoration-line", "underline line-through"),
                (true, false) => css.set("text-decoration-line", "underline"),
                (false, true) => css.set("text-decoration-line", "line-through"),
                (false, false) => {}
            }
            if cp.superscript {
                css.set("vertical-align", "super");
                css.set("font-size", "0.75em");
            } else if cp.subscript {
                css.set("vertical-align", "sub");
                css.set("font-size", "0.75em");
            }
        }
        let style_attr = css.attribute();

        self.render_run_children(run, &style_attr, link_open, out, depth);
    }

    fn render_run_children(
        &mut self,
        container: Node<'_>,
        style_attr: &str,
        link_open: &mut bool,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in container.elements() {
            match child.local_name() {
                "t" => {
                    let mut text_html = String::new();
                    for sub in child.children() {
                        match sub.kind() {
                            NodeKind::Text | NodeKind::CData => {
                                push_text(&mut text_html, sub.value().unwrap_or_default());
                            }
                            NodeKind::Element => match sub.local_name() {
                                "tab" => text_html.push_str("&#160;&#160;&#160;&#160;"),
                                "lineBreak" => text_html.push_str("<br/>"),
                                "fwSpace" => text_html.push('\u{3000}'),
                                "nbSpace" => text_html.push_str("&#160;"),
                                "hyphen" => text_html.push('-'),
                                _ => {}
                            },
                            _ => {}
                        }
                    }
                    if !text_html.is_empty() {
                        if style_attr.is_empty() {
                            out.push_str(&text_html);
                        } else {
                            let _ = write!(out, "<span{style_attr}>{text_html}</span>");
                        }
                    }
                }
                "tbl" => self.render_table(child, out, depth + 1),
                "pic" => self.render_picture(child, out, depth + 1),
                "equation" => self.render_equation(child, out),
                "ole" => self.handle_ole(child, out, depth + 1),
                "ctrl" => self.render_ctrl(child, link_open, out, depth + 1),
                "switch" => {
                    let branch =
                        select_switch_branch(child, |n| is_handled_run_child(n, depth + 1))
                            .or_else(|| child.child("case"));
                    if let Some(b) = branch {
                        self.render_run_children(b, style_attr, link_open, out, depth + 1);
                    }
                }
                name if is_drawing_shape_tag(name) => {
                    self.render_drawing_object(child, out, depth + 1);
                }
                _ => {}
            }
        }
    }

    fn render_equation(&self, eq: Node<'_>, out: &mut String) {
        if let Some(script) = eq
            .child("script")
            .map(Node::text)
            .filter(|s| !s.trim().is_empty())
        {
            out.push_str(&hwpx_eq_to_mathml(&script, false));
        } else {
            self.diagnostics
                .warn("HWPX: unsupported equation object without script skipped");
        }
    }

    fn handle_ole(&mut self, ole: Node<'_>, out: &mut String, depth: usize) {
        self.diagnostics
            .warn("HWPX: unsupported embedded OLE object skipped");
        if let Some(cap) = ole.child("caption")
            && let Some(sub) = cap.child("subList")
        {
            self.render_sublist_box(sub, None, out, depth + 1);
        }
    }

    fn render_drawing_object(&mut self, shape: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        if shape.matches("container") {
            self.render_container_children(shape, out, depth + 1);
            return;
        }

        let box_css = extract_shape_box_css(shape);
        let mut inner_html = String::new();
        for child in shape.elements() {
            match child.local_name() {
                "subList" => self.render_block_children(child, &mut inner_html, depth + 1),
                "drawText" | "caption" => {
                    if let Some(sub) = child.child("subList") {
                        self.render_block_children(sub, &mut inner_html, depth + 1);
                    } else {
                        self.render_block_children(child, &mut inner_html, depth + 1);
                    }
                }
                _ => {}
            }
        }

        if inner_html.is_empty()
            && shape.matches("textart")
            && let Some(txt) = attr_local(shape, "text")
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            inner_html.push_str("<p>");
            push_text(&mut inner_html, txt);
            inner_html.push_str("</p>");
        }

        if !inner_html.is_empty() {
            let _ = write!(
                out,
                "<div class=\"hwpx-shape\"{}>{inner_html}</div>",
                box_css.attribute()
            );
        }
    }

    fn render_container_children(&mut self, container: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in container.elements() {
            match child.local_name() {
                "pic" => self.render_picture(child, out, depth + 1),
                "tbl" => self.render_table(child, out, depth + 1),
                "equation" => self.render_equation(child, out),
                "ole" => self.handle_ole(child, out, depth + 1),
                "subList" => self.render_sublist_box(child, None, out, depth + 1),
                "drawText" | "caption" => {
                    if let Some(sub) = child.child("subList") {
                        self.render_sublist_box(sub, None, out, depth + 1);
                    }
                }
                "switch" => {
                    let branch =
                        select_switch_branch(child, |n| is_handled_container_child(n, depth + 1))
                            .or_else(|| child.child("case"));
                    if let Some(b) = branch {
                        self.render_container_children(b, out, depth + 1);
                    }
                }
                name if is_drawing_shape_tag(name) => {
                    self.render_drawing_object(child, out, depth + 1);
                }
                _ => {}
            }
        }
    }

    fn render_sublist_box(
        &mut self,
        sublist: Node<'_>,
        css: Option<&Css>,
        out: &mut String,
        depth: usize,
    ) {
        let mut inner = String::new();
        self.render_block_children(sublist, &mut inner, depth + 1);
        if !inner.is_empty() {
            let attr = css.map(Css::attribute).unwrap_or_default();
            let _ = write!(out, "<div class=\"hwpx-shape\"{attr}>{inner}</div>");
        }
    }

    fn render_ctrl(
        &mut self,
        ctrl: Node<'_>,
        link_open: &mut bool,
        out: &mut String,
        depth: usize,
    ) {
        for child in ctrl.elements() {
            match child.local_name() {
                "fieldBegin" if attr_local(child, "type") == Some("HYPERLINK") => {
                    let url = child
                        .find_all("stringParam")
                        .find(|p| matches!(attr_local(*p, "name"), Some("Path" | "Command")))
                        .map(|p| {
                            let raw = p.text();
                            raw.split(';').next().unwrap_or(&raw).trim().to_owned()
                        })
                        .filter(|u| !u.is_empty());
                    if let Some(href) = url {
                        if *link_open {
                            out.push_str("</a>");
                        }
                        let _ = write!(out, "<a href=\"{}\">", escape_attribute(&href));
                        *link_open = true;
                    }
                }
                "fieldEnd" => {
                    if *link_open {
                        out.push_str("</a>");
                        *link_open = false;
                    }
                }
                "footNote" | "endNote" => {
                    let num = self.notes.len() + 1;
                    let id = format!("hwpx-note-{num}");
                    let mut note_html = String::new();
                    if let Some(sub) = child.child("subList") {
                        self.render_block_children(sub, &mut note_html, depth + 1);
                    }
                    let _ = write!(
                        out,
                        "<sup><a class=\"note-ref\" href=\"#{id}\">{num}</a></sup>"
                    );
                    self.notes.push((id, note_html));
                }
                "header" if self.header_text.is_none() => {
                    let text = squeeze(&child.text());
                    if !text.is_empty() {
                        *self.header_text = Some(text);
                    }
                }
                "footer" if self.footer_text.is_none() => {
                    let text = squeeze(&child.text());
                    if !text.is_empty() {
                        *self.footer_text = Some(text);
                    }
                }
                _ => {}
            }
        }
    }

    fn render_picture(&mut self, pic: Node<'_>, out: &mut String, depth: usize) {
        if let Some(img) = pic.find("img")
            && let Some(bin_id) = attr_local(img, "binaryItemIDRef")
            && let Some(path) = self.manifest.get(bin_id)
            && self.package.archive.contains(path)
        {
            let mut css = Css::default();
            if let Some(sz) = pic.child("curSz").or_else(|| pic.child("orgSz")) {
                if let Some(w) = attr_local(sz, "width")
                    .and_then(|v| v.parse::<f32>().ok())
                    .filter(|&v| v > 0.0)
                {
                    css.set("width", Pt(hwp_to_pt(w)));
                }
                if let Some(h) = attr_local(sz, "height")
                    .and_then(|v| v.parse::<f32>().ok())
                    .filter(|&v| v > 0.0)
                {
                    css.set("height", Pt(hwp_to_pt(h)));
                }
            }
            let _ = write!(
                out,
                "<img src=\"{}\" alt=\"\"{}/>",
                escape_attribute(&address(path)),
                css.attribute()
            );
        }
        if let Some(cap) = pic.child("caption")
            && let Some(sub) = cap.child("subList")
        {
            self.render_sublist_box(sub, None, out, depth + 1);
        }
    }

    fn render_table(&mut self, tbl: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        out.push_str("<table><tbody>");
        for tr in tbl.elements().filter(|n| n.matches("tr")).take(MAX_ROWS) {
            out.push_str("<tr>");
            for tc in tr.elements().filter(|n| n.matches("tc")).take(MAX_COLS) {
                let mut td_css = Css::default();
                if let Some(bf_id) = attr_local(tc, "borderFillIDRef")
                    && let Some(bf) = self.styles.border_fills.get(bf_id)
                {
                    if let Some(bg) = &bf.background {
                        td_css.set("background-color", bg);
                    }
                    if let Some(b) = &bf.top {
                        td_css.set("border-top", b);
                    }
                    if let Some(b) = &bf.bottom {
                        td_css.set("border-bottom", b);
                    }
                    if let Some(b) = &bf.left {
                        td_css.set("border-left", b);
                    }
                    if let Some(b) = &bf.right {
                        td_css.set("border-right", b);
                    }
                }
                if let Some(sz) = tc.child("cellSz")
                    && let Some(w) = attr_local(sz, "width")
                        .and_then(|v| v.parse::<f32>().ok())
                        .filter(|&v| v > 0.0)
                {
                    td_css.set("width", Pt(hwp_to_pt(w)));
                }
                let span = tc.child("cellSpan");
                let colspan = span
                    .and_then(|s| attr_local(s, "colSpan"))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, MAX_COLS);
                let rowspan = span
                    .and_then(|s| attr_local(s, "rowSpan"))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, MAX_ROWS);

                out.push_str("<td");
                if colspan > 1 {
                    let _ = write!(out, " colspan=\"{colspan}\"");
                }
                if rowspan > 1 {
                    let _ = write!(out, " rowspan=\"{rowspan}\"");
                }
                out.push_str(&td_css.attribute());
                out.push('>');
                if let Some(sub) = tc.child("subList") {
                    self.render_block_children(sub, out, depth + 1);
                }
                out.push_str("</td>");
            }
            out.push_str("</tr>");
        }
        out.push_str("</tbody></table>");

        if let Some(cap) = tbl.child("caption")
            && let Some(sub) = cap.child("subList")
        {
            self.render_sublist_box(sub, None, out, depth + 1);
        }
    }
}

fn extract_shape_box_css(shape: Node<'_>) -> Css {
    let mut css = Css::default();
    if let Some(bg) = shape
        .child("fillBrush")
        .and_then(|fb| fb.child("winBrush"))
        .and_then(|wb| attr_local(wb, "faceColor"))
        .filter(|v| !v.eq_ignore_ascii_case("none"))
        .and_then(parse_hwp_color)
    {
        css.set("background-color", bg);
    }
    if let Some(ls) = shape.child("lineShape") {
        let style = attr_local(ls, "style").unwrap_or("SOLID");
        if style.eq_ignore_ascii_case("NONE") {
            css.set("border", "none");
        } else if let Some(c) = attr_local(ls, "color").and_then(parse_hwp_color) {
            let line = match style {
                "DASH" | "LONG_DASH" => "dashed",
                "DOT" => "dotted",
                _ => "solid",
            };
            let w = attr_local(ls, "width")
                .and_then(|v| v.parse::<f32>().ok())
                .map_or(0.75, |u| hwp_to_pt(u).clamp(0.5, 8.0));
            css.set("border", format!("{} {line} {c}", Pt(w)));
        }
    }
    if let Some(sz) = shape.child("sz").or_else(|| shape.child("curSz"))
        && let Some(w) = attr_local(sz, "width")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0)
    {
        css.set("max-width", Pt(hwp_to_pt(w).clamp(24.0, 600.0)));
    }
    css
}

fn expand_hwp_numbering_template(
    template: &str,
    current_level: usize,
    counts: &[usize; MAX_NUM_LEVELS],
    def: &HwpNumbering,
) -> String {
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '^' {
            if matches!(chars.peek(), Some('n' | 'N')) {
                chars.next();
                let fmt = def
                    .levels
                    .get(&current_level)
                    .map_or("DIGIT", |s| s.num_format.as_str());
                let val = counts[current_level - 1].max(1);
                out.push_str(&format_hwp_num(val, fmt));
                continue;
            }
            let mut digits = String::new();
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() && digits.len() < 2 {
                    digits.push(d);
                    chars.next();
                } else {
                    break;
                }
            }
            if let Ok(lvl) = digits.parse::<usize>()
                && (1..=MAX_NUM_LEVELS).contains(&lvl)
            {
                let fmt = def
                    .levels
                    .get(&lvl)
                    .map_or("DIGIT", |s| s.num_format.as_str());
                let val = counts[lvl - 1].max(1);
                out.push_str(&format_hwp_num(val, fmt));
                continue;
            }
            out.push('^');
            out.push_str(&digits);
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use rupdf_core::DiagnosticKind;
    use rupdf_display::{Event, PageOptions};

    use super::super::super::package::testing::zip;
    use super::*;

    fn test_options() -> OpenOptions {
        OpenOptions {
            fonts: Arc::new(rupdf_font::FontLibrary::bundled()),
            ..OpenOptions::default()
        }
    }

    fn page_strings(doc: &Arc<dyn PagedDocument>, page: usize) -> String {
        let list = doc
            .display_list(page, &PageOptions::default())
            .expect("display list");
        let mut out = String::new();
        for event in list.events() {
            if let Event::FillText { text, .. } = event {
                for span in &text.spans {
                    out.push_str(span.text());
                    out.push(' ');
                }
            }
        }
        out
    }

    #[test]
    fn hwpx_opens_paragraphs_tables_images_and_equations() {
        let hpf = br#"<opf:package xmlns:opf="http://www.idpf.org/2007/opf/">
            <opf:metadata><opf:title>Korean Doc</opf:title><opf:language>ko</opf:language></opf:metadata>
            <opf:manifest>
              <opf:item id="header" href="header.xml" media-type="application/xml"/>
              <opf:item id="section0" href="section0.xml" media-type="application/xml"/>
              <opf:item id="img1" href="../BinData/pic.png" media-type="image/png"/>
            </opf:manifest>
            <opf:spine><opf:itemref idref="header"/><opf:itemref idref="section0"/></opf:spine>
        </opf:package>"#;
        let header = br##"<hh:head xmlns:hh="http://www.hancom.co.kr/hwpml/2011/head">
            <hh:refList>
              <hh:charProperties><hh:charPr id="0" height="1100" textColor="#111111"><hh:bold/></hh:charPr></hh:charProperties>
              <hh:paraProperties><hh:paraPr id="0"><hh:align horizontal="LEFT"/></hh:paraPr></hh:paraProperties>
              <hh:styles><hh:style id="1" engName="Outline 1" paraPrIDRef="0" charPrIDRef="0"/></hh:styles>
            </hh:refList>
        </hh:head>"##;
        let section = br#"<hs:sec xmlns:hs="http://www.hancom.co.kr/hwpml/2011/section"
            xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph"
            xmlns:hc="http://www.hancom.co.kr/hwpml/2011/core">
            <hp:p paraPrIDRef="0" styleIDRef="1"><hp:run charPrIDRef="0"><hp:t>Chapter One</hp:t></hp:run></hp:p>
            <hp:p paraPrIDRef="0"><hp:run charPrIDRef="0">
              <hp:t>Formula: </hp:t>
              <hp:equation><hp:script>a over b</hp:script></hp:equation>
              <hp:pic><hp:curSz width="7200" height="3600"/><hc:img binaryItemIDRef="img1"/></hp:pic>
            </hp:run></hp:p>
            <hp:p paraPrIDRef="0"><hp:run><hp:tbl><hp:tr><hp:tc><hp:cellSpan colSpan="2" rowSpan="1"/><hp:subList><hp:p><hp:run><hp:t>Cell</hp:t></hp:run></hp:p></hp:subList></hp:tc></hp:tr></hp:tbl></hp:run></hp:p>
        </hs:sec>"#;
        let file = zip(&[
            ("mimetype", b"application/hwp+zip"),
            ("Contents/content.hpf", hpf),
            ("Contents/header.xml", header),
            ("Contents/section0.xml", section),
            ("BinData/pic.png", b"\x89PNG\r\n\x1a\n"),
        ]);
        let doc = open(file, &OpenOptions::default()).expect("opens HWPX");
        assert_eq!(doc.format(), DocumentFormat::Hwpx);
        assert_eq!(
            doc.metadata(MetadataKey::Title).as_deref(),
            Some("Korean Doc")
        );
        assert_eq!(doc.outline()[0].title, "Chapter One");
    }

    #[test]
    fn hwpx_renders_shape_sublists_numbering_bullets_switches_and_ole_diagnostics() {
        let hpf = br#"<opf:package xmlns:opf="http://www.idpf.org/2007/opf/">
            <opf:manifest>
              <opf:item id="header" href="header.xml" media-type="application/xml"/>
              <opf:item id="section0" href="section0.xml" media-type="application/xml"/>
            </opf:manifest>
            <opf:spine><opf:itemref idref="section0"/></opf:spine>
        </opf:package>"#;
        let header = br#"<hh:head xmlns:hh="http://www.hancom.co.kr/hwpml/2011/head">
            <hh:refList>
              <hh:numberings>
                <hh:numbering id="1" start="1">
                  <hh:paraHead level="1" start="1" numFormat="DIGIT">^1.</hh:paraHead>
                  <hh:paraHead level="2" start="1" numFormat="LATIN_SMALL">^1.^2)</hh:paraHead>
                </hh:numbering>
              </hh:numberings>
              <hh:bullets>
                <hh:bullet id="2" char="-"/>
              </hh:bullets>
              <hh:paraProperties>
                <hh:paraPr id="0"><hh:align horizontal="LEFT"/></hh:paraPr>
                <hh:paraPr id="1"><hh:heading type="NUMBER" idRef="1" level="0"/></hh:paraPr>
                <hh:paraPr id="2"><hh:heading type="NUMBER" idRef="1" level="1"/></hh:paraPr>
                <hh:paraPr id="3"><hh:heading type="BULLET" idRef="2" level="0"/></hh:paraPr>
              </hh:paraProperties>
            </hh:refList>
        </hh:head>"#;
        let section = br#"<hs:sec xmlns:hs="http://www.hancom.co.kr/hwpml/2011/section"
            xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph">
            <hp:p paraPrIDRef="1"><hp:run><hp:t>FirstStep</hp:t></hp:run></hp:p>
            <hp:p paraPrIDRef="2"><hp:run><hp:t>SubStepA</hp:t></hp:run></hp:p>
            <hp:p paraPrIDRef="2"><hp:run><hp:t>SubStepB</hp:t></hp:run></hp:p>
            <hp:p paraPrIDRef="3"><hp:run><hp:t>BulletedPoint</hp:t></hp:run></hp:p>
            <hp:p paraPrIDRef="0">
              <hp:run>
                <hp:rect><hp:drawText><hp:subList><hp:p paraPrIDRef="0"><hp:run><hp:t>RectCallout</hp:t></hp:run></hp:p></hp:subList></hp:drawText></hp:rect>
                <hp:container>
                  <hp:ellipse><hp:subList><hp:p paraPrIDRef="0"><hp:run><hp:t>GroupedEllipse</hp:t></hp:run></hp:p></hp:subList></hp:ellipse>
                  <hp:connectLine><hp:drawText><hp:subList><hp:p paraPrIDRef="0"><hp:run><hp:t>ConnectorLabel</hp:t></hp:run></hp:p></hp:subList></hp:drawText></hp:connectLine>
                </hp:container>
                <hp:switch>
                  <hp:case><hp:chart id="c1"/></hp:case>
                  <hp:default><hp:t>SwitchFallbackText</hp:t></hp:default>
                </hp:switch>
                <hp:ole id="ole1"/>
                <hp:equation/>
              </hp:run>
            </hp:p>
        </hs:sec>"#;
        let file = zip(&[
            ("mimetype", b"application/hwp+zip"),
            ("Contents/content.hpf", hpf),
            ("Contents/header.xml", header),
            ("Contents/section0.xml", section),
        ]);

        let opts = test_options();
        let doc = open(file, &opts).expect("opens HWPX");
        let text = page_strings(&doc, 0);
        assert!(
            text.contains("1.") && text.contains("FirstStep"),
            "got: {text}"
        );
        assert!(
            text.contains("1.a)") && text.contains("SubStepA"),
            "got: {text}"
        );
        assert!(
            text.contains("1.b)") && text.contains("SubStepB"),
            "got: {text}"
        );
        assert!(
            text.contains("-") && text.contains("BulletedPoint"),
            "got: {text}"
        );
        assert!(
            text.contains("RectCallout"),
            "missing rect subList text: {text}"
        );
        assert!(
            text.contains("GroupedEllipse"),
            "missing container ellipse text: {text}"
        );
        assert!(
            text.contains("ConnectorLabel"),
            "missing connectLine text: {text}"
        );
        assert!(
            text.contains("SwitchFallbackText"),
            "missing hp:switch default fallback: {text}"
        );

        let warnings = opts.diagnostics.drain();
        assert!(
            warnings
                .iter()
                .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("OLE")),
            "expected OLE warning, got {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("equation")),
            "expected equation warning, got {warnings:?}"
        );
    }
}
