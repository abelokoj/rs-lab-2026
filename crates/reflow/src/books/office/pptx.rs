//! Microsoft `PowerPoint` (`PPTX`, `ECMA-376` `PresentationML`).

use std::collections::HashMap;
use std::f32::consts::PI;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::normalize_name;
use rupdf_core::xml::{Document, Node, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, address, font_family, push_text, squeeze};
use super::super::math::omml_to_mathml;
use super::super::package::{Package, Relationships, related};
use super::{
    MAX_COLS, MAX_DEPTH, MAX_ROWS, MAX_SHAPES, MAX_SLIDES, NotesPlacement, Theme, alpha_label,
    apply_lum, apply_shade, apply_tint, attr_local, attr_rel_id, emu_to_pt, format_rgb,
    ooxml_metadata, parse_hex_rgb, preset_color, roman,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Base style sheet for slide chapters.
const SLIDE_CSS: &str = "html, body { margin: 0; padding: 0; font-family: \"Calibri\", sans-serif; font-size: 18pt; }
div.slide { position: relative; overflow: hidden; box-sizing: border-box; }
div.shape { position: absolute; box-sizing: border-box; overflow: visible; }
div.shape-text { position: relative; width: 100%; height: 100%; box-sizing: border-box; }
div.shape p { margin: 0 0 4pt 0; }
table.ppt-table { border-collapse: collapse; width: 100%; height: 100%; table-layout: fixed; }
table.ppt-table td, table.ppt-table th { border: 0.75pt solid #888; padding: 3pt 5pt; vertical-align: middle; font-size: 11pt; }
table.ppt-table th { background-color: #e9eef5; font-weight: bold; }
div.chart-fallback { width: 100%; height: 100%; box-sizing: border-box; border: 0.75pt solid #b0bcc9; background-color: #f9fbfd; padding: 6pt; overflow: hidden; }
div.chart-fallback h4 { margin: 0 0 4pt 0; font-size: 12pt; }
div.notes { padding: 24pt; font-size: 11pt; line-height: 1.4; }
div.notes h3 { margin: 10pt 0 4pt 0; font-size: 13pt; }";

/// Settings specific to opening a `PPTX` presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct PptxOptions {
    /// Where speaker notes are placed.
    pub notes: NotesPlacement,
}

/// Opens a `PPTX` presentation using [`OpenOptions::office`] settings.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected packages,
/// [`ReflowError::Unsupported`] for legacy binary `.ppt` files, or
/// [`ReflowError::Corrupt`] if `ppt/presentation.xml` is missing or contains no slides.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    open_with(
        data,
        &PptxOptions {
            notes: options.office.notes,
        },
        options,
    )
}

/// Opens a `PPTX` presentation with an explicit [`NotesPlacement`].
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected packages,
/// [`ReflowError::Unsupported`] for legacy binary `.ppt` files, or
/// [`ReflowError::Corrupt`] if `ppt/presentation.xml` is missing or contains no slides.
pub fn open_with_notes(
    data: Arc<[u8]>,
    notes: NotesPlacement,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    open_with(data, &PptxOptions { notes }, options)
}

/// Opens a `PPTX` presentation with explicit [`PptxOptions`].
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected packages,
/// [`ReflowError::Unsupported`] for legacy binary `.ppt` files, or
/// [`ReflowError::Corrupt`] if `ppt/presentation.xml` is missing or contains no slides.
pub fn open_with(
    data: Arc<[u8]>,
    pptx_options: &PptxOptions,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let package = Package::open(data, options)?;
    let root_rels = package.relationships("");
    let pres_path = related(&root_rels, "officeDocument")
        .unwrap_or("ppt/presentation.xml")
        .to_owned();
    let pres_doc = package
        .xml(&pres_path)
        .ok_or(ReflowError::Corrupt("missing ppt/presentation.xml"))?;
    let pres_root = pres_doc
        .root()
        .ok_or(ReflowError::Corrupt("empty ppt/presentation.xml"))?;
    let pres_rels = package.relationships(&pres_path);

    let (slide_w, slide_h) = pres_root
        .child("sldSz")
        .and_then(|sz| {
            let cx = attr_local(sz, "cx")?.parse::<f32>().ok()?;
            let cy = attr_local(sz, "cy")?.parse::<f32>().ok()?;
            Some((
                emu_to_pt(cx).clamp(72.0, 14_400.0),
                emu_to_pt(cy).clamp(72.0, 14_400.0),
            ))
        })
        .unwrap_or((720.0, 540.0));

    let default_theme_path = related(&pres_rels, "theme").unwrap_or("ppt/theme/theme1.xml");
    let default_theme = PptTheme::read(&package, default_theme_path);
    let default_cmap = ColorMap::default();
    let pres_default_text = pres_root
        .child("defaultTextStyle")
        .map(|n| parse_nine_levels(n, &default_theme.base, &default_cmap))
        .unwrap_or_default();

    let metadata = ooxml_metadata(&package);
    let doc_title = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Title)
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let language = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Language)
        .map(|(_, v)| v.as_str());

    // Pre-scan slide entries so hidden slides can be skipped while internal slide links resolve.
    let sld_id_nodes: Vec<Node<'_>> = pres_root
        .child("sldIdLst")
        .into_iter()
        .flat_map(Node::elements)
        .filter(|n| n.matches("sldId"))
        .take(MAX_SLIDES)
        .collect();

    struct SlideEntry {
        slide_num: usize,
        target: String,
        doc: Document,
    }

    let mut entries: Vec<SlideEntry> = Vec::new();
    let mut slide_part_to_num: HashMap<String, usize> = HashMap::new();
    for (index, sld_id_node) in sld_id_nodes.into_iter().enumerate() {
        let Some(rid) = attr_rel_id(sld_id_node) else {
            continue;
        };
        let Some(rel) = pres_rels.get(rid) else {
            continue;
        };
        let Some(slide_doc) = package.xml(&rel.target) else {
            continue;
        };
        let Some(slide_root) = slide_doc.root() else {
            continue;
        };
        let hidden_on_id = is_false_attr(attr_local(sld_id_node, "show"));
        let hidden_on_sld = is_false_attr(attr_local(slide_root, "show"));
        if !options.office.include_hidden && (hidden_on_id || hidden_on_sld) {
            continue;
        }
        let slide_num = index + 1;
        slide_part_to_num.insert(normalize_name(&rel.target), slide_num);
        entries.push(SlideEntry {
            slide_num,
            target: rel.target.clone(),
            doc: slide_doc,
        });
    }

    let visible_nums: Vec<usize> = entries.iter().map(|e| e.slide_num).collect();
    let link_targets = SlideLinkMap {
        part_to_num: &slide_part_to_num,
        visible_nums: &visible_nums,
    };

    let mut chapters: Vec<Chapter> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut collected_notes: Vec<(usize, String, String)> = Vec::new();

    for (vis_idx, entry) in entries.iter().enumerate() {
        let Some(slide_root) = entry.doc.root() else {
            continue;
        };
        let slide_num = entry.slide_num;
        let slide_rels = package.relationships(&entry.target);

        // Resolve layout -> master -> theme inheritance chain.
        let layout_path = related(&slide_rels, "slideLayout").map(str::to_owned);
        let layout_doc = layout_path.as_deref().and_then(|p| package.xml(p));
        let layout_rels = layout_path
            .as_deref()
            .map(|p| package.relationships(p))
            .unwrap_or_default();

        let master_path = related(&layout_rels, "slideMaster")
            .or_else(|| related(&slide_rels, "slideMaster"))
            .map(str::to_owned);
        let master_doc = master_path.as_deref().and_then(|p| package.xml(p));
        let master_rels = master_path
            .as_deref()
            .map(|p| package.relationships(p))
            .unwrap_or_default();

        let theme = related(&master_rels, "theme")
            .map(|p| PptTheme::read(&package, p))
            .unwrap_or_else(|| default_theme.clone());

        let master_cmap = master_doc
            .as_ref()
            .and_then(Document::root)
            .and_then(|r| r.child("clrMap"))
            .map_or_else(ColorMap::default, ColorMap::from_node);
        let layout_cmap =
            apply_clr_map_ovr(&master_cmap, layout_doc.as_ref().and_then(Document::root));
        let slide_cmap = apply_clr_map_ovr(&layout_cmap, Some(slide_root));

        let placeholders = collect_placeholders(
            master_doc.as_ref(),
            &master_cmap,
            layout_doc.as_ref(),
            &layout_cmap,
            &theme.base,
        );
        let text_styles = read_master_text_styles(
            master_doc.as_ref(),
            &theme.base,
            &master_cmap,
            &pres_default_text,
        );

        let bg_css = resolve_background(
            slide_root,
            &slide_rels,
            &slide_cmap,
            layout_doc.as_ref(),
            &layout_rels,
            &layout_cmap,
            master_doc.as_ref(),
            &master_rels,
            &master_cmap,
            &theme,
        );

        let mut slide_css = Css::default();
        slide_css.set("width", Pt(slide_w));
        slide_css.set("height", Pt(slide_h));
        if let Some(bg) = bg_css {
            slide_css.set("background", bg);
        } else {
            slide_css.set("background-color", "#ffffff");
        }

        let mut inner = String::new();
        let show_master = !is_false_attr(attr_local(slide_root, "showMasterSp"));
        let show_layout_master = layout_doc
            .as_ref()
            .and_then(Document::root)
            .is_none_or(|r| !is_false_attr(attr_local(r, "showMasterSp")));

        let mut shapes_left = MAX_SHAPES;
        if show_master
            && show_layout_master
            && let Some(tree) = master_doc
                .as_ref()
                .and_then(Document::root)
                .and_then(|r| r.child("cSld"))
                .and_then(|c| c.child("spTree"))
        {
            render_tree(
                tree,
                &ShapeCtx {
                    package: &package,
                    rels: &master_rels,
                    theme: &theme,
                    cmap: &master_cmap,
                    placeholders: &placeholders,
                    text_styles: &text_styles,
                    links: &link_targets,
                    slide_num,
                    vis_idx,
                    skip_placeholders: true,
                },
                Transform::identity(),
                &mut inner,
                0,
                &mut shapes_left,
            );
        }
        if show_master
            && let Some(tree) = layout_doc
                .as_ref()
                .and_then(Document::root)
                .and_then(|r| r.child("cSld"))
                .and_then(|c| c.child("spTree"))
        {
            render_tree(
                tree,
                &ShapeCtx {
                    package: &package,
                    rels: &layout_rels,
                    theme: &theme,
                    cmap: &layout_cmap,
                    placeholders: &placeholders,
                    text_styles: &text_styles,
                    links: &link_targets,
                    slide_num,
                    vis_idx,
                    skip_placeholders: true,
                },
                Transform::identity(),
                &mut inner,
                0,
                &mut shapes_left,
            );
        }
        let mut slide_title = None;
        if let Some(tree) = slide_root.child("cSld").and_then(|c| c.child("spTree")) {
            slide_title = extract_slide_title(tree);
            render_tree(
                tree,
                &ShapeCtx {
                    package: &package,
                    rels: &slide_rels,
                    theme: &theme,
                    cmap: &slide_cmap,
                    placeholders: &placeholders,
                    text_styles: &text_styles,
                    links: &link_targets,
                    slide_num,
                    vis_idx,
                    skip_placeholders: false,
                },
                Transform::identity(),
                &mut inner,
                0,
                &mut shapes_left,
            );
        }

        let label = slide_title.unwrap_or_else(|| format!("Slide {slide_num}"));
        let chapter_path = format!("slides/slide{slide_num}.xhtml");
        let body = format!(
            "<div id=\"slide-{slide_num}\" class=\"slide\"{}>{inner}</div>",
            slide_css.attribute()
        );
        let mut source = HtmlSource::xhtml(
            markup::document(
                if doc_title.is_empty() {
                    &label
                } else {
                    doc_title
                },
                language,
                "",
                &body,
            ),
            chapter_path.clone(),
        );
        source.css.push(SLIDE_CSS.to_owned());
        source.page = PageSizing::Fixed {
            width: slide_w,
            height: slide_h,
        };
        chapters.push(Chapter::new(source));
        toc.push(TocEntry::new(
            label.clone(),
            format!("/{chapter_path}#slide-{slide_num}"),
        ));

        if pptx_options.notes != NotesPlacement::Omit
            && let Some(notes_path) = related(&slide_rels, "notesSlide")
            && let Some(notes_text) = read_slide_notes(&package, notes_path)
        {
            match pptx_options.notes {
                NotesPlacement::AfterEachSlide => {
                    let mut note_html = String::from("<div class=\"notes\"><h3>");
                    push_text(&mut note_html, &format!("Notes -- {label}"));
                    note_html.push_str("</h3>");
                    for line in notes_text.lines() {
                        note_html.push_str("<p>");
                        push_text(&mut note_html, line);
                        note_html.push_str("</p>");
                    }
                    note_html.push_str("</div>");
                    let mut note_src = HtmlSource::xhtml(
                        markup::document(&label, language, "", &note_html),
                        format!("slides/notes{slide_num}.xhtml"),
                    );
                    note_src.css.push(SLIDE_CSS.to_owned());
                    note_src.page = PageSizing::Document;
                    chapters.push(Chapter::new(note_src));
                }
                NotesPlacement::AfterPresentation => {
                    collected_notes.push((slide_num, label, notes_text));
                }
                NotesPlacement::Omit => {}
            }
        }
    }

    if chapters.is_empty() {
        return Err(ReflowError::Corrupt(
            "the presentation has no readable slides",
        ));
    }

    if !collected_notes.is_empty() {
        let mut notes_html = String::from("<div class=\"notes\"><h2>Slide Notes</h2>");
        for (slide_num, label, text) in collected_notes {
            notes_html.push_str("<h3>");
            push_text(&mut notes_html, &format!("Slide {slide_num}: {label}"));
            notes_html.push_str("</h3>");
            for line in text.lines() {
                notes_html.push_str("<p>");
                push_text(&mut notes_html, line);
                notes_html.push_str("</p>");
            }
        }
        notes_html.push_str("</div>");
        let mut note_src = HtmlSource::xhtml(
            markup::document("Slide Notes", language, "", &notes_html),
            "slides/notes.xhtml",
        );
        note_src.css.push(SLIDE_CSS.to_owned());
        note_src.page = PageSizing::Document;
        chapters.push(Chapter::new(note_src));
        toc.push(TocEntry::new("Slide Notes", "/slides/notes.xhtml"));
    }

    let mut builder = Book::builder(DocumentFormat::Pptx)
        .chapters(chapters)
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

fn is_false_attr(val: Option<&str>) -> bool {
    val.is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"))
}

fn is_true_attr(val: Option<&str>) -> bool {
    val.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

// ---------------------------------------------------------------------------
// Color Map (`p:clrMap`, `p:clrMapOvr`) & Theme Format Scheme (`a:fmtScheme`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ColorMap {
    slots: HashMap<String, String>,
}

impl Default for ColorMap {
    fn default() -> Self {
        let mut slots = HashMap::with_capacity(12);
        for (k, v) in [
            ("bg1", "lt1"),
            ("tx1", "dk1"),
            ("bg2", "lt2"),
            ("tx2", "dk2"),
            ("accent1", "accent1"),
            ("accent2", "accent2"),
            ("accent3", "accent3"),
            ("accent4", "accent4"),
            ("accent5", "accent5"),
            ("accent6", "accent6"),
            ("hlink", "hlink"),
            ("folHlink", "folHlink"),
        ] {
            slots.insert(k.to_owned(), v.to_owned());
        }
        Self { slots }
    }
}

impl ColorMap {
    fn from_node(node: Node<'_>) -> Self {
        let mut cmap = Self::default();
        cmap.override_from_node(node);
        cmap
    }

    fn override_from_node(&mut self, node: Node<'_>) {
        for key in [
            "bg1", "tx1", "bg2", "tx2", "accent1", "accent2", "accent3", "accent4", "accent5",
            "accent6", "hlink", "folHlink",
        ] {
            if let Some(val) = attr_local(node, key)
                && !val.is_empty()
            {
                self.slots.insert(key.to_owned(), val.to_owned());
            }
        }
    }

    fn map<'a>(&'a self, name: &'a str) -> &'a str {
        self.slots.get(name).map_or(name, String::as_str)
    }
}

fn apply_clr_map_ovr(base: &ColorMap, root: Option<Node<'_>>) -> ColorMap {
    let Some(ovr) = root
        .and_then(|r| r.child("clrMapOvr"))
        .and_then(|o| o.child("overrideClrMapping"))
    else {
        return base.clone();
    };
    let mut next = base.clone();
    next.override_from_node(ovr);
    next
}

#[derive(Debug, Clone, Copy)]
struct PptColor {
    rgb: [u8; 3],
    alpha: f32,
}

impl PptColor {
    fn to_css(self) -> String {
        if self.alpha >= 0.999 {
            format_rgb(self.rgb)
        } else {
            let [r, g, b] = self.rgb;
            format!("rgba({r}, {g}, {b}, {:.3})", self.alpha.clamp(0.0, 1.0))
        }
    }

    fn hex(self) -> String {
        format_rgb(self.rgb)
    }
}

#[derive(Debug, Clone)]
enum BaseColorSpec {
    Srgb([u8; 3]),
    Scheme(String),
    PhClr,
}

#[derive(Debug, Clone, Copy)]
enum ColorTransform {
    Tint(f32),
    Shade(f32),
    LumMod(f32),
    LumOff(f32),
    Alpha(f32),
}

#[derive(Debug, Clone)]
struct ColorSpec {
    base: BaseColorSpec,
    mods: Vec<ColorTransform>,
}

impl ColorSpec {
    fn parse(parent: Node<'_>) -> Option<Self> {
        let (node, base) = if let Some(n) = parent.child("srgbClr") {
            (
                n,
                BaseColorSpec::Srgb(parse_hex_rgb(attr_local(n, "val")?)?),
            )
        } else if let Some(n) = parent.child("schemeClr") {
            let val = attr_local(n, "val")?;
            if val == "phClr" {
                (n, BaseColorSpec::PhClr)
            } else {
                (n, BaseColorSpec::Scheme(val.to_owned()))
            }
        } else if let Some(n) = parent.child("prstClr") {
            (n, BaseColorSpec::Srgb(preset_color(attr_local(n, "val")?)?))
        } else if let Some(n) = parent.child("sysClr") {
            let rgb = attr_local(n, "lastClr")
                .and_then(parse_hex_rgb)
                .or_else(|| preset_color(attr_local(n, "val").unwrap_or_default()))?;
            (n, BaseColorSpec::Srgb(rgb))
        } else {
            let n = parent.child("scrgbClr")?;
            let ch = |k| {
                let pct = attr_local(n, k)?.parse::<f32>().ok()?;
                Some(((pct / 100_000.0).clamp(0.0, 1.0) * 255.0).round() as u8)
            };
            (n, BaseColorSpec::Srgb([ch("r")?, ch("g")?, ch("b")?]))
        };

        let mut mods = Vec::new();
        for child in node.elements() {
            let Some(v) = attr_local(child, "val")
                .and_then(|s| s.parse::<f32>().ok())
                .map(|n| n / 100_000.0)
            else {
                continue;
            };
            match child.local_name() {
                "tint" => mods.push(ColorTransform::Tint(v)),
                "shade" => mods.push(ColorTransform::Shade(v)),
                "lumMod" => mods.push(ColorTransform::LumMod(v)),
                "lumOff" => mods.push(ColorTransform::LumOff(v)),
                "alpha" => mods.push(ColorTransform::Alpha(v)),
                _ => {}
            }
        }
        Some(Self { base, mods })
    }

    fn eval(&self, theme: &Theme, cmap: &ColorMap, ph: Option<PptColor>) -> Option<PptColor> {
        let (mut rgb, mut alpha) = match &self.base {
            BaseColorSpec::Srgb(c) => (*c, 1.0_f32),
            BaseColorSpec::Scheme(name) => {
                let mapped = cmap.map(name);
                (theme.color(mapped)?, 1.0_f32)
            }
            BaseColorSpec::PhClr => {
                let p = ph?;
                (p.rgb, p.alpha)
            }
        };

        let mut lum_mod = 1.0_f32;
        let mut lum_off = 0.0_f32;
        let mut has_lum = false;
        for &m in &self.mods {
            match m {
                ColorTransform::Tint(v) => rgb = apply_tint(rgb, v),
                ColorTransform::Shade(v) => rgb = apply_shade(rgb, v),
                ColorTransform::LumMod(v) => {
                    lum_mod = v;
                    has_lum = true;
                }
                ColorTransform::LumOff(v) => {
                    lum_off = v;
                    has_lum = true;
                }
                ColorTransform::Alpha(v) => alpha = (alpha * v).clamp(0.0, 1.0),
            }
        }
        if has_lum {
            rgb = apply_lum(rgb, lum_mod, lum_off);
        }
        Some(PptColor { rgb, alpha })
    }
}

fn eval_color(
    parent: Node<'_>,
    theme: &Theme,
    cmap: &ColorMap,
    ph: Option<PptColor>,
) -> Option<PptColor> {
    ColorSpec::parse(parent)?.eval(theme, cmap, ph)
}

fn eval_color_css(
    parent: Node<'_>,
    theme: &Theme,
    cmap: &ColorMap,
    ph: Option<PptColor>,
) -> Option<String> {
    eval_color(parent, theme, cmap, ph).map(PptColor::to_css)
}

#[derive(Debug, Clone)]
enum FmtFill {
    None,
    Solid(ColorSpec),
    Grad {
        stops: Vec<(Option<f32>, ColorSpec)>,
        angle_deg: f32,
    },
}

impl FmtFill {
    fn from_node(node: Node<'_>) -> Option<Self> {
        match node.local_name() {
            "noFill" => Some(Self::None),
            "solidFill" => Some(Self::Solid(ColorSpec::parse(node)?)),
            "gradFill" => {
                let mut stops = Vec::new();
                if let Some(gs_lst) = node.child("gsLst") {
                    for gs in gs_lst.elements().filter(|n| n.matches("gs")) {
                        if let Some(spec) = ColorSpec::parse(gs) {
                            let pos = attr_local(gs, "pos")
                                .and_then(|v| v.parse::<f32>().ok())
                                .map(|v| (v / 1000.0).clamp(0.0, 100.0));
                            stops.push((pos, spec));
                        }
                    }
                }
                if stops.is_empty() {
                    return None;
                }
                let angle_deg = node
                    .child("lin")
                    .and_then(|l| attr_local(l, "ang"))
                    .and_then(|v| v.parse::<f32>().ok())
                    .map_or(180.0, |v| (v / 60_000.0 + 90.0) % 360.0);
                Some(Self::Grad { stops, angle_deg })
            }
            _ => None,
        }
    }

    fn eval_solid(&self, theme: &Theme, cmap: &ColorMap, ph: Option<PptColor>) -> Option<PptColor> {
        match self {
            Self::None => None,
            Self::Solid(spec) => spec.eval(theme, cmap, ph),
            Self::Grad { stops, .. } => stops.first()?.1.eval(theme, cmap, ph),
        }
    }

    fn eval_css(&self, theme: &Theme, cmap: &ColorMap, ph: Option<PptColor>) -> Option<FillPaint> {
        match self {
            Self::None => Some(FillPaint::None),
            Self::Solid(spec) => Some(FillPaint::Solid(spec.eval(theme, cmap, ph)?)),
            Self::Grad { stops, angle_deg } => {
                let mut parts = Vec::with_capacity(stops.len());
                let mut first_color = None;
                for (pos, spec) in stops {
                    let Some(c) = spec.eval(theme, cmap, ph) else {
                        continue;
                    };
                    if first_color.is_none() {
                        first_color = Some(c);
                    }
                    let css = c.to_css();
                    match pos {
                        Some(p) => parts.push(format!("{css} {p:.1}%")),
                        None => parts.push(css),
                    }
                }
                if parts.is_empty() {
                    return None;
                }
                if parts.len() == 1 {
                    return first_color.map(FillPaint::Solid);
                }
                Some(FillPaint::Gradient {
                    css: format!("linear-gradient({angle_deg:.0}deg, {})", parts.join(", ")),
                    fallback: first_color.unwrap_or(PptColor {
                        rgb: [0xFF, 0xFF, 0xFF],
                        alpha: 1.0,
                    }),
                })
            }
        }
    }
}

#[derive(Debug, Clone)]
enum FillPaint {
    None,
    Solid(PptColor),
    Gradient { css: String, fallback: PptColor },
}

#[derive(Debug, Clone)]
struct FmtLine {
    width_pt: f32,
    dash: Option<&'static str>,
    fill: Option<FmtFill>,
}

impl FmtLine {
    fn from_node(ln: Node<'_>) -> Self {
        let width_pt = attr_local(ln, "w")
            .and_then(|v| v.parse::<f32>().ok())
            .map_or(0.75, emu_to_pt)
            .clamp(0.5, 16.0);
        let dash = ln
            .child("prstDash")
            .and_then(|d| attr_local(d, "val"))
            .and_then(map_dash);
        let fill = if ln.child("noFill").is_some() {
            Some(FmtFill::None)
        } else if let Some(sf) = ln.child("solidFill") {
            FmtFill::from_node(sf)
        } else if let Some(gf) = ln.child("gradFill") {
            FmtFill::from_node(gf)
        } else {
            None
        };
        Self {
            width_pt,
            dash,
            fill,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct FmtScheme {
    fills: Vec<FmtFill>,
    bg_fills: Vec<FmtFill>,
    lines: Vec<FmtLine>,
}

#[derive(Debug, Clone, Default)]
struct PptTheme {
    base: Theme,
    fmt: FmtScheme,
}

impl PptTheme {
    fn read(package: &Package, path: &str) -> Self {
        let base = Theme::read(package, path);
        let mut fmt = FmtScheme::default();
        if let Some(doc) = package.xml(path)
            && let Some(root) = doc.root()
            && let Some(scheme) = root.find("fmtScheme")
        {
            if let Some(lst) = scheme.child("fillStyleLst") {
                for child in lst.elements() {
                    if let Some(f) = FmtFill::from_node(child) {
                        fmt.fills.push(f);
                    }
                }
            }
            if let Some(lst) = scheme.child("bgFillStyleLst") {
                for child in lst.elements() {
                    if let Some(f) = FmtFill::from_node(child) {
                        fmt.bg_fills.push(f);
                    }
                }
            }
            if let Some(lst) = scheme.child("lnStyleLst") {
                for child in lst.elements().filter(|n| n.matches("ln")) {
                    fmt.lines.push(FmtLine::from_node(child));
                }
            }
        }
        Self { base, fmt }
    }

    fn resolve_fill_ref(
        &self,
        idx: usize,
        cmap: &ColorMap,
        ph: Option<PptColor>,
    ) -> Option<FillPaint> {
        if idx == 0 || idx == 1000 {
            return Some(FillPaint::None);
        }
        if idx >= 1001 {
            if let Some(entry) = self.fmt.bg_fills.get(idx - 1001) {
                return entry.eval_css(&self.base, cmap, ph);
            }
            return ph.map(FillPaint::Solid);
        }
        if let Some(entry) = self.fmt.fills.get(idx - 1) {
            return entry.eval_css(&self.base, cmap, ph);
        }
        ph.map(FillPaint::Solid)
    }

    fn resolve_line_ref(
        &self,
        idx: usize,
        cmap: &ColorMap,
        ph: Option<PptColor>,
    ) -> Option<StrokePaint> {
        if idx == 0 {
            return None;
        }
        if let Some(entry) = self.fmt.lines.get(idx - 1) {
            let color = match &entry.fill {
                Some(FmtFill::None) => return None,
                Some(f) => f.eval_solid(&self.base, cmap, ph).or(ph)?,
                None => ph?,
            };
            return Some(StrokePaint {
                width_pt: entry.width_pt,
                color,
                dash: entry.dash,
            });
        }
        Some(StrokePaint {
            width_pt: 0.75,
            color: ph?,
            dash: None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct StrokePaint {
    width_pt: f32,
    color: PptColor,
    dash: Option<&'static str>,
}

fn map_dash(val: &str) -> Option<&'static str> {
    match val {
        "dot" | "sysDot" => Some("dotted"),
        "dash" | "lgDash" | "dashDot" | "lgDashDot" | "lgDashDotDot" | "sysDash" | "sysDashDot"
        | "sysDashDotDot" => Some("dashed"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Geometry, Placeholders, and Master/Layout/Shape List Styles (`REF-01`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct RectPt {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rot_deg: f32,
    flip_h: bool,
    flip_v: bool,
}

/// Affine scale + translation mapping child group coordinates to slide points.
#[derive(Debug, Clone, Copy)]
struct Transform {
    ox: f32,
    oy: f32,
    sx: f32,
    sy: f32,
    flip_h: bool,
    flip_v: bool,
}

impl Transform {
    const fn identity() -> Self {
        Self {
            ox: 0.0,
            oy: 0.0,
            sx: 1.0,
            sy: 1.0,
            flip_h: false,
            flip_v: false,
        }
    }

    fn map_rect(&self, r: RectPt) -> RectPt {
        RectPt {
            x: self.ox + r.x * self.sx,
            y: self.oy + r.y * self.sy,
            w: (r.w * self.sx).max(0.0),
            h: (r.h * self.sy).max(0.0),
            rot_deg: r.rot_deg,
            flip_h: self.flip_h ^ r.flip_h,
            flip_v: self.flip_v ^ r.flip_v,
        }
    }
}

fn read_xfrm(node: Node<'_>) -> Option<RectPt> {
    let xfrm = node.child("xfrm")?;
    let off = xfrm.child("off")?;
    let ext = xfrm.child("ext")?;
    let x = emu_to_pt(attr_local(off, "x")?.parse::<f32>().ok()?);
    let y = emu_to_pt(attr_local(off, "y")?.parse::<f32>().ok()?);
    let w = emu_to_pt(attr_local(ext, "cx")?.parse::<f32>().ok()?);
    let h = emu_to_pt(attr_local(ext, "cy")?.parse::<f32>().ok()?);
    let rot_deg = attr_local(xfrm, "rot")
        .and_then(|v| v.parse::<f32>().ok())
        .map_or(0.0, |v| v / 60_000.0);
    let flip_h = is_true_attr(attr_local(xfrm, "flipH"));
    let flip_v = is_true_attr(attr_local(xfrm, "flipV"));
    Some(RectPt {
        x,
        y,
        w,
        h,
        rot_deg,
        flip_h,
        flip_v,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PhKey {
    kind: String,
    idx: Option<String>,
}

fn placeholder_key(shape: Node<'_>) -> Option<PhKey> {
    let nv = shape
        .child("nvSpPr")
        .or_else(|| shape.child("nvPicPr"))
        .or_else(|| shape.child("nvGraphicFramePr"))
        .or_else(|| shape.child("nvCxnSpPr"))?;
    let ph = nv.child("nvPr")?.child("ph")?;
    let kind = attr_local(ph, "type").unwrap_or("body").to_owned();
    let idx = attr_local(ph, "idx").map(str::to_owned);
    Some(PhKey { kind, idx })
}

#[derive(Debug, Clone, PartialEq)]
enum BulletKind {
    None,
    Char(String),
    AutoNum { scheme: String, start_at: usize },
}

#[derive(Debug, Clone, Copy)]
enum LineSpc {
    Factor(f32),
    Points(f32),
}

#[derive(Debug, Clone, Default)]
struct LevelStyle {
    mar_l_pt: Option<f32>,
    mar_r_pt: Option<f32>,
    indent_pt: Option<f32>,
    align: Option<&'static str>,
    rtl: Option<bool>,
    spc_bef_pt: Option<f32>,
    spc_aft_pt: Option<f32>,
    line_spc: Option<LineSpc>,
    bullet: Option<BulletKind>,
    bullet_color: Option<String>,
    bullet_color_tx: bool,
    bullet_sz_pct: Option<f32>,
    bullet_font: Option<String>,
    size_pt: Option<f32>,
    color: Option<String>,
    font: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
}

impl LevelStyle {
    fn merge_from(&mut self, child: &Self) {
        if child.mar_l_pt.is_some() {
            self.mar_l_pt = child.mar_l_pt;
        }
        if child.mar_r_pt.is_some() {
            self.mar_r_pt = child.mar_r_pt;
        }
        if child.indent_pt.is_some() {
            self.indent_pt = child.indent_pt;
        }
        if child.align.is_some() {
            self.align = child.align;
        }
        if child.rtl.is_some() {
            self.rtl = child.rtl;
        }
        if child.spc_bef_pt.is_some() {
            self.spc_bef_pt = child.spc_bef_pt;
        }
        if child.spc_aft_pt.is_some() {
            self.spc_aft_pt = child.spc_aft_pt;
        }
        if child.line_spc.is_some() {
            self.line_spc = child.line_spc;
        }
        if child.bullet.is_some() {
            self.bullet.clone_from(&child.bullet);
        }
        if child.bullet_color_tx {
            self.bullet_color = None;
            self.bullet_color_tx = true;
        } else if child.bullet_color.is_some() {
            self.bullet_color.clone_from(&child.bullet_color);
            self.bullet_color_tx = false;
        }
        if child.bullet_sz_pct.is_some() {
            self.bullet_sz_pct = child.bullet_sz_pct;
        }
        if child.bullet_font.is_some() {
            self.bullet_font.clone_from(&child.bullet_font);
        }
        if child.size_pt.is_some() {
            self.size_pt = child.size_pt;
        }
        if child.color.is_some() {
            self.color.clone_from(&child.color);
        }
        if child.font.is_some() {
            self.font.clone_from(&child.font);
        }
        if child.bold.is_some() {
            self.bold = child.bold;
        }
        if child.italic.is_some() {
            self.italic = child.italic;
        }
        if child.underline.is_some() {
            self.underline = child.underline;
        }
        if child.strike.is_some() {
            self.strike = child.strike;
        }
    }
}

#[derive(Debug, Clone, Default)]
struct NineLevels {
    def: LevelStyle,
    lvls: [LevelStyle; 9],
}

impl NineLevels {
    fn merge_from(&mut self, child: &Self) {
        self.def.merge_from(&child.def);
        for (dst, src) in self.lvls.iter_mut().zip(&child.lvls) {
            dst.merge_from(src);
        }
    }

    fn for_level(&self, lvl: usize) -> LevelStyle {
        let mut out = self.def.clone();
        out.merge_from(&self.lvls[lvl.min(8)]);
        out
    }
}

fn parse_nine_levels(node: Node<'_>, theme: &Theme, cmap: &ColorMap) -> NineLevels {
    let mut out = NineLevels::default();
    if let Some(def) = node.child("defPPr") {
        out.def = parse_lvl_ppr(def, theme, cmap);
    }
    for (idx, slot) in out.lvls.iter_mut().enumerate() {
        let tag = format!("lvl{}pPr", idx + 1);
        if let Some(ppr) = node.child(&tag) {
            *slot = parse_lvl_ppr(ppr, theme, cmap);
        }
    }
    out
}

fn parse_lvl_ppr(ppr: Node<'_>, theme: &Theme, cmap: &ColorMap) -> LevelStyle {
    let mar_l_pt = attr_local(ppr, "marL")
        .and_then(|v| v.parse::<f32>().ok())
        .map(emu_to_pt);
    let mar_r_pt = attr_local(ppr, "marR")
        .and_then(|v| v.parse::<f32>().ok())
        .map(emu_to_pt);
    let indent_pt = attr_local(ppr, "indent")
        .and_then(|v| v.parse::<f32>().ok())
        .map(emu_to_pt);
    let align = attr_local(ppr, "algn").and_then(map_align);
    let rtl = attr_local(ppr, "rtl").map(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let spc_bef_pt = ppr
        .child("spcBef")
        .and_then(|s| s.child("spcPts"))
        .and_then(|p| attr_local(p, "val")?.parse::<f32>().ok())
        .map(|v| (v / 100.0).max(0.0));
    let spc_aft_pt = ppr
        .child("spcAft")
        .and_then(|s| s.child("spcPts"))
        .and_then(|p| attr_local(p, "val")?.parse::<f32>().ok())
        .map(|v| (v / 100.0).max(0.0));
    let line_spc = ppr.child("lnSpc").and_then(|ls| {
        if let Some(pct) = ls
            .child("spcPct")
            .and_then(|p| attr_local(p, "val")?.parse::<f32>().ok())
        {
            return Some(LineSpc::Factor((pct / 100_000.0).clamp(0.5, 4.0)));
        }
        ls.child("spcPts")
            .and_then(|p| attr_local(p, "val")?.parse::<f32>().ok())
            .map(|pts| LineSpc::Points((pts / 100.0).max(4.0)))
    });

    let bullet = if ppr.child("buNone").is_some() {
        Some(BulletKind::None)
    } else if let Some(bu_auto) = ppr.child("buAutoNum") {
        let scheme = attr_local(bu_auto, "type")
            .unwrap_or("arabicPeriod")
            .to_owned();
        let start_at = attr_local(bu_auto, "startAt")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        Some(BulletKind::AutoNum { scheme, start_at })
    } else if let Some(ch) = ppr.child("buChar").and_then(|b| attr_local(b, "char")) {
        (!ch.is_empty()).then(|| BulletKind::Char(normalize_bullet_char(ch)))
    } else {
        None
    };

    let bullet_color_tx = ppr.child("buClrTx").is_some();
    let bullet_color = ppr
        .child("buClr")
        .and_then(|c| eval_color_css(c, theme, cmap, None));
    let bullet_sz_pct = ppr
        .child("buSzPct")
        .and_then(|s| attr_local(s, "val")?.parse::<f32>().ok())
        .map(|v| (v / 100_000.0).clamp(0.25, 4.0));
    let bullet_font = ppr
        .child("buFont")
        .and_then(|f| attr_local(f, "typeface"))
        .filter(|s| !s.is_empty())
        .map(|face| theme.font(face).unwrap_or(face).to_owned());

    let def_rpr = ppr.child("defRPr");
    let size_pt = def_rpr
        .and_then(|r| attr_local(r, "sz"))
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|&v| v > 0.0)
        .map(|v| v / 100.0);
    let bold = def_rpr
        .and_then(|r| attr_local(r, "b"))
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let italic = def_rpr
        .and_then(|r| attr_local(r, "i"))
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let underline = def_rpr
        .and_then(|r| attr_local(r, "u"))
        .map(|v| v != "none");
    let strike = def_rpr
        .and_then(|r| attr_local(r, "strike"))
        .map(|v| v != "noStrike");
    let color = def_rpr
        .and_then(|r| r.child("solidFill"))
        .and_then(|f| eval_color_css(f, theme, cmap, None));
    let font = def_rpr
        .and_then(|r| {
            r.child("latin")
                .or_else(|| r.child("ea"))
                .or_else(|| r.child("cs"))
        })
        .and_then(|n| attr_local(n, "typeface"))
        .filter(|s| !s.is_empty())
        .map(|face| theme.font(face).unwrap_or(face).to_owned());

    LevelStyle {
        mar_l_pt,
        mar_r_pt,
        indent_pt,
        align,
        rtl,
        spc_bef_pt,
        spc_aft_pt,
        line_spc,
        bullet,
        bullet_color,
        bullet_color_tx,
        bullet_sz_pct,
        bullet_font,
        size_pt,
        color,
        font,
        bold,
        italic,
        underline,
        strike,
    }
}

fn normalize_bullet_char(raw: &str) -> String {
    let mut chars = raw.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if chars.next().is_some() {
        return raw.to_owned();
    }
    let mapped = match u32::from(first) {
        0xF0B7 | 0xF09F | 0xF06C => '•',
        0xF0A7 | 0xF06E => '▪',
        0xF076 => '❖',
        0xF06F | 0xF0A8 => '◦',
        0xF0D8 | 0xF0E8 | 0xF075 => '▸',
        0xF0FC => '✓',
        0xF0FB => '✗',
        0xF02D => '-',
        _ => first,
    };
    mapped.to_string()
}

#[derive(Debug, Clone, Copy, Default)]
struct BodyProps {
    l_ins: Option<f32>,
    r_ins: Option<f32>,
    t_ins: Option<f32>,
    b_ins: Option<f32>,
    anchor: Option<&'static str>,
    no_wrap: Option<bool>,
    clip_overflow: bool,
    font_scale: Option<f32>,
    ln_spc_reduction: Option<f32>,
}

impl BodyProps {
    fn from_node(bpr: Node<'_>) -> Self {
        let ins = |k| attr_local(bpr, k)?.parse::<f32>().ok().map(emu_to_pt);
        let anchor = attr_local(bpr, "anchor").and_then(|a| match a {
            "t" => Some("t"),
            "ctr" => Some("ctr"),
            "b" => Some("b"),
            _ => None,
        });
        let no_wrap = attr_local(bpr, "wrap").map(|w| w == "none");
        let clip_overflow = attr_local(bpr, "vertOverflow") == Some("clip")
            || attr_local(bpr, "horzOverflow") == Some("clip");
        let autofit = bpr.child("normAutofit");
        let font_scale = autofit
            .and_then(|a| attr_local(a, "fontScale"))
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| (v / 100_000.0).clamp(0.1, 2.0));
        let ln_spc_reduction = autofit
            .and_then(|a| attr_local(a, "lnSpcReduction"))
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| (v / 100_000.0).clamp(0.0, 0.8));
        Self {
            l_ins: ins("lIns"),
            r_ins: ins("rIns"),
            t_ins: ins("tIns"),
            b_ins: ins("bIns"),
            anchor,
            no_wrap,
            clip_overflow,
            font_scale,
            ln_spc_reduction,
        }
    }

    fn merge_from(&mut self, child: &Self) {
        if child.l_ins.is_some() {
            self.l_ins = child.l_ins;
        }
        if child.r_ins.is_some() {
            self.r_ins = child.r_ins;
        }
        if child.t_ins.is_some() {
            self.t_ins = child.t_ins;
        }
        if child.b_ins.is_some() {
            self.b_ins = child.b_ins;
        }
        if child.anchor.is_some() {
            self.anchor = child.anchor;
        }
        if child.no_wrap.is_some() {
            self.no_wrap = child.no_wrap;
        }
        self.clip_overflow |= child.clip_overflow;
        if child.font_scale.is_some() {
            self.font_scale = child.font_scale;
        }
        if child.ln_spc_reduction.is_some() {
            self.ln_spc_reduction = child.ln_spc_reduction;
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PlaceholderInfo {
    rect: Option<RectPt>,
    lst_style: NineLevels,
    body_props: BodyProps,
}

fn collect_placeholders(
    master: Option<&Document>,
    master_cmap: &ColorMap,
    layout: Option<&Document>,
    layout_cmap: &ColorMap,
    theme: &Theme,
) -> HashMap<PhKey, PlaceholderInfo> {
    let mut map: HashMap<PhKey, PlaceholderInfo> = HashMap::new();
    for (doc, cmap) in [(master, master_cmap), (layout, layout_cmap)] {
        let Some(tree) = doc
            .and_then(Document::root)
            .and_then(|r| r.child("cSld"))
            .and_then(|c| c.child("spTree"))
        else {
            continue;
        };
        for child in tree.elements() {
            let Some(key) = placeholder_key(child) else {
                continue;
            };
            let rect = child
                .child("spPr")
                .and_then(read_xfrm)
                .or_else(|| read_xfrm(child));
            let lst_style = child
                .child("txBody")
                .and_then(|t| t.child("lstStyle"))
                .map(|ls| parse_nine_levels(ls, theme, cmap))
                .unwrap_or_default();
            let body_props = child
                .child("txBody")
                .and_then(|t| t.child("bodyPr"))
                .map(BodyProps::from_node)
                .unwrap_or_default();

            for k in [
                PhKey {
                    kind: key.kind.clone(),
                    idx: None,
                },
                key,
            ] {
                let entry = map.entry(k).or_default();
                if rect.is_some() {
                    entry.rect = rect;
                }
                entry.lst_style.merge_from(&lst_style);
                entry.body_props.merge_from(&body_props);
            }
        }
    }
    map
}

#[derive(Debug, Default)]
struct MasterTextStyles {
    default_style: NineLevels,
    title: NineLevels,
    body: NineLevels,
    other: NineLevels,
}

fn read_master_text_styles(
    master: Option<&Document>,
    theme: &Theme,
    cmap: &ColorMap,
    pres_default: &NineLevels,
) -> MasterTextStyles {
    let mut out = MasterTextStyles {
        default_style: pres_default.clone(),
        ..MasterTextStyles::default()
    };
    let Some(tx_styles) = master
        .and_then(Document::root)
        .and_then(|r| r.child("txStyles"))
    else {
        return out;
    };
    if let Some(title) = tx_styles.child("titleStyle") {
        out.title = parse_nine_levels(title, theme, cmap);
    }
    if let Some(body) = tx_styles.child("bodyStyle") {
        out.body = parse_nine_levels(body, theme, cmap);
    }
    if let Some(other) = tx_styles.child("otherStyle") {
        out.other = parse_nine_levels(other, theme, cmap);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn resolve_background(
    slide: Node<'_>,
    slide_rels: &Relationships,
    slide_cmap: &ColorMap,
    layout: Option<&Document>,
    layout_rels: &Relationships,
    layout_cmap: &ColorMap,
    master: Option<&Document>,
    master_rels: &Relationships,
    master_cmap: &ColorMap,
    theme: &PptTheme,
) -> Option<String> {
    let sources: [(Option<Node<'_>>, &Relationships, &ColorMap); 3] = [
        (Some(slide), slide_rels, slide_cmap),
        (layout.and_then(Document::root), layout_rels, layout_cmap),
        (master.and_then(Document::root), master_rels, master_cmap),
    ];
    for (root, rels, cmap) in sources {
        let Some(bg) = root
            .and_then(|r| r.child("cSld"))
            .and_then(|c| c.child("bg"))
        else {
            continue;
        };
        if let Some(bg_pr) = bg.child("bgPr") {
            if let Some(fill) = bg_pr
                .child("solidFill")
                .and_then(|f| eval_color_css(f, &theme.base, cmap, None))
            {
                return Some(fill);
            }
            if let Some(grad) = bg_pr
                .child("gradFill")
                .and_then(FmtFill::from_node)
                .and_then(|g| g.eval_css(&theme.base, cmap, None))
            {
                match grad {
                    FillPaint::Solid(c) => return Some(c.to_css()),
                    FillPaint::Gradient { css, .. } => return Some(css),
                    FillPaint::None => {}
                }
            }
            if let Some(blip) = bg_pr.child("blipFill").and_then(|b| b.child("blip"))
                && let Some(rid) = attr_local(blip, "embed")
                && let Some(rel) = rels.get(rid)
                && !rel.is_external
            {
                return Some(format!(
                    "url(\"{}\") center / cover no-repeat",
                    escape_attribute(&address(&rel.target))
                ));
            }
        }
        if let Some(bg_ref) = bg.child("bgRef") {
            let ph = eval_color(bg_ref, &theme.base, cmap, None);
            let idx = attr_local(bg_ref, "idx")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            if let Some(paint) = theme.resolve_fill_ref(idx, cmap, ph) {
                match paint {
                    FillPaint::Solid(c) => return Some(c.to_css()),
                    FillPaint::Gradient { css, .. } => return Some(css),
                    FillPaint::None => {}
                }
            } else if let Some(c) = ph {
                return Some(c.to_css());
            }
        }
    }
    None
}

fn extract_slide_title(tree: Node<'_>) -> Option<String> {
    for child in tree.elements() {
        let sp = if child.matches("AlternateContent") {
            let Some(branch) = choose_mc_branch(child) else {
                continue;
            };
            let Some(found) = branch.elements().find(|n| n.matches("sp")) else {
                continue;
            };
            found
        } else if child.matches("sp") {
            child
        } else {
            continue;
        };
        let Some(key) = placeholder_key(sp) else {
            continue;
        };
        if matches!(key.kind.as_str(), "title" | "ctrTitle") {
            let text = squeeze(&sp.text());
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn read_slide_notes(package: &Package, path: &str) -> Option<String> {
    let doc = package.xml(path)?;
    let tree = doc.root()?.child("cSld")?.child("spTree")?;
    let mut lines = Vec::new();
    for sp in tree.elements().filter(|n| n.matches("sp")) {
        let Some(key) = placeholder_key(sp) else {
            continue;
        };
        if key.kind == "body"
            && let Some(tx) = sp.child("txBody")
        {
            for p in tx.elements().filter(|n| n.matches("p")) {
                let text = squeeze(&p.text());
                if !text.is_empty() {
                    lines.push(text);
                }
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Hyperlinks & Slide Jump Resolution
// ---------------------------------------------------------------------------

struct SlideLinkMap<'a> {
    part_to_num: &'a HashMap<String, usize>,
    visible_nums: &'a [usize],
}

fn resolve_ppt_hyperlink(hlink: Node<'_>, ctx: &ShapeCtx<'_>) -> Option<String> {
    let action = attr_local(hlink, "action").unwrap_or_default();
    if let Some(rid) = attr_rel_id(hlink)
        && let Some(rel) = ctx.rels.get(rid)
    {
        if rel.is_external {
            return Some(rel.target.clone());
        }
        let clean_target = normalize_name(rel.target.split('#').next().unwrap_or(&rel.target));
        if let Some(&num) = ctx.links.part_to_num.get(&clean_target) {
            return Some(format!("/slides/slide{num}.xhtml#slide-{num}"));
        }
        if rel.kind == "slide"
            && let Some(num) = parse_trailing_digits(&clean_target)
        {
            return Some(format!("#slide-{num}"));
        }
        if !action.starts_with("ppaction://") {
            return Some(address(&rel.target));
        }
    }

    if let Some(rest) = action.strip_prefix("ppaction://hlinksldjump") {
        let jump = rest
            .strip_prefix("?jump=")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let target_num = match jump.as_str() {
            "nextslide" => ctx.links.visible_nums.get(ctx.vis_idx + 1).copied(),
            "previousslide" => ctx
                .vis_idx
                .checked_sub(1)
                .and_then(|i| ctx.links.visible_nums.get(i).copied()),
            "firstslide" => ctx.links.visible_nums.first().copied(),
            "lastslide" => ctx.links.visible_nums.last().copied(),
            _ => None,
        }?;
        return Some(format!(
            "/slides/slide{target_num}.xhtml#slide-{target_num}"
        ));
    }
    None
}

fn parse_trailing_digits(path: &str) -> Option<usize> {
    let stem = path.rsplit('/').next()?.split('.').next()?;
    let digits_start = stem
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |i| i + 1);
    stem.get(digits_start..)?.parse().ok()
}

// ---------------------------------------------------------------------------
// Shape Tree & `mc:AlternateContent` Rendering
// ---------------------------------------------------------------------------

struct ShapeCtx<'a> {
    package: &'a Package,
    rels: &'a Relationships,
    theme: &'a PptTheme,
    cmap: &'a ColorMap,
    placeholders: &'a HashMap<PhKey, PlaceholderInfo>,
    text_styles: &'a MasterTextStyles,
    links: &'a SlideLinkMap<'a>,
    slide_num: usize,
    vis_idx: usize,
    skip_placeholders: bool,
}

fn choose_mc_branch(ac: Node<'_>) -> Option<Node<'_>> {
    let choice = ac.child("Choice");
    let fallback = ac.child("Fallback");
    if let Some(ch) = choice {
        let has_unsupported_graphic = ch.find_all("graphicData").any(|gd| {
            let uri = attr_local(gd, "uri").unwrap_or_default();
            !uri.ends_with("/table") && gd.child("tbl").is_none()
        });
        let has_renderable = ch.elements().any(|n| {
            matches!(
                n.local_name(),
                "sp" | "pic" | "grpSp" | "cxnSp" | "graphicFrame"
            )
        });
        if has_renderable && (!has_unsupported_graphic || fallback.is_none()) {
            return Some(ch);
        }
    }
    fallback.or(choice)
}

fn render_tree(
    tree: Node<'_>,
    ctx: &ShapeCtx<'_>,
    xform: Transform,
    out: &mut String,
    depth: usize,
    shapes_left: &mut usize,
) {
    if depth > MAX_DEPTH || *shapes_left == 0 {
        return;
    }
    for child in tree.elements() {
        if *shapes_left == 0 {
            break;
        }
        match child.local_name() {
            "AlternateContent" => {
                if let Some(branch) = choose_mc_branch(child) {
                    render_tree(branch, ctx, xform, out, depth + 1, shapes_left);
                }
            }
            "sp" => {
                if ctx.skip_placeholders && placeholder_key(child).is_some() {
                    continue;
                }
                *shapes_left -= 1;
                render_shape(child, ctx, xform, out);
            }
            "pic" => {
                if ctx.skip_placeholders && placeholder_key(child).is_some() {
                    continue;
                }
                *shapes_left -= 1;
                render_picture(child, ctx, xform, out);
            }
            "graphicFrame" => {
                if ctx.skip_placeholders && placeholder_key(child).is_some() {
                    continue;
                }
                *shapes_left -= 1;
                render_graphic_frame(child, ctx, xform, out);
            }
            "grpSp" => {
                *shapes_left -= 1;
                let next_xform = group_transform(child, xform);
                render_tree(child, ctx, next_xform, out, depth + 1, shapes_left);
            }
            "cxnSp" => {
                if ctx.skip_placeholders && placeholder_key(child).is_some() {
                    continue;
                }
                *shapes_left -= 1;
                render_connector(child, ctx, xform, out);
            }
            _ => {}
        }
    }
}

fn group_transform(grp: Node<'_>, parent: Transform) -> Transform {
    let Some(xfrm) = grp.child("grpSpPr").and_then(|p| p.child("xfrm")) else {
        return parent;
    };
    let get_pair = |tag: &str, kx: &str, ky: &str| {
        let n = xfrm.child(tag)?;
        Some((
            emu_to_pt(attr_local(n, kx)?.parse::<f32>().ok()?),
            emu_to_pt(attr_local(n, ky)?.parse::<f32>().ok()?),
        ))
    };
    let (Some((ox, oy)), Some((ew, eh)), Some((cx, cy)), Some((cw, ch))) = (
        get_pair("off", "x", "y"),
        get_pair("ext", "cx", "cy"),
        get_pair("chOff", "x", "y"),
        get_pair("chExt", "cx", "cy"),
    ) else {
        return parent;
    };
    if cw <= 0.0 || ch <= 0.0 {
        return parent;
    }
    let sx = parent.sx * (ew / cw);
    let sy = parent.sy * (eh / ch);
    let flip_h = parent.flip_h ^ is_true_attr(attr_local(xfrm, "flipH"));
    let flip_v = parent.flip_v ^ is_true_attr(attr_local(xfrm, "flipV"));
    Transform {
        ox: parent.ox + ox * parent.sx - cx * sx,
        oy: parent.oy + oy * parent.sy - cy * sy,
        sx,
        sy,
        flip_h,
        flip_v,
    }
}

fn lookup_placeholder<'a>(ctx: &'a ShapeCtx<'_>, key: &PhKey) -> Option<&'a PlaceholderInfo> {
    ctx.placeholders.get(key).or_else(|| {
        ctx.placeholders.get(&PhKey {
            kind: key.kind.clone(),
            idx: None,
        })
    })
}

fn default_placeholder_rect(kind: &str) -> RectPt {
    let (x, y, w, h) = match kind {
        "title" | "ctrTitle" => (36.0, 24.0, 648.0, 90.0),
        "subTitle" => (72.0, 132.0, 576.0, 84.0),
        "dt" => (36.0, 500.0, 160.0, 28.0),
        "ftr" => (220.0, 500.0, 280.0, 28.0),
        "sldNum" => (524.0, 500.0, 160.0, 28.0),
        _ => (36.0, 126.0, 648.0, 360.0),
    };
    RectPt {
        x,
        y,
        w,
        h,
        rot_deg: 0.0,
        flip_h: false,
        flip_v: false,
    }
}

fn resolve_shape_rect(shape: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform) -> Option<RectPt> {
    if let Some(sp_pr) = shape.child("spPr")
        && let Some(r) = read_xfrm(sp_pr)
    {
        return Some(xform.map_rect(r));
    }
    if let Some(r) = read_xfrm(shape) {
        return Some(xform.map_rect(r));
    }
    let key = placeholder_key(shape)?;
    Some(
        lookup_placeholder(ctx, &key)
            .and_then(|ph| ph.rect)
            .unwrap_or_else(|| xform.map_rect(default_placeholder_rect(&key.kind))),
    )
}

fn apply_rect_css(css: &mut Css, rect: RectPt) {
    css.set("left", Pt(rect.x));
    css.set("top", Pt(rect.y));
    if rect.w > 0.0 {
        css.set("width", Pt(rect.w));
    }
    if rect.h > 0.0 {
        css.set("height", Pt(rect.h));
    }
    if rect.rot_deg.abs() > 0.01 {
        css.set("transform", format!("rotate({:.1}deg)", rect.rot_deg));
    }
}

#[derive(Debug, Clone, Default)]
struct ResolvedShapeStyle {
    fill: Option<FillPaint>,
    stroke: Option<StrokePaint>,
    font_family: Option<String>,
    font_color: Option<String>,
}

fn resolve_p_style(shape: Node<'_>, ctx: &ShapeCtx<'_>) -> ResolvedShapeStyle {
    let mut out = ResolvedShapeStyle::default();
    let Some(style) = shape.child("style") else {
        return out;
    };
    if let Some(fill_ref) = style.child("fillRef") {
        let idx = attr_local(fill_ref, "idx")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let ph = eval_color(fill_ref, &ctx.theme.base, ctx.cmap, None);
        out.fill = ctx.theme.resolve_fill_ref(idx, ctx.cmap, ph);
    }
    if let Some(ln_ref) = style.child("lnRef") {
        let idx = attr_local(ln_ref, "idx")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let ph = eval_color(ln_ref, &ctx.theme.base, ctx.cmap, None);
        out.stroke = ctx.theme.resolve_line_ref(idx, ctx.cmap, ph);
    }
    if let Some(font_ref) = style.child("fontRef") {
        out.font_family = match attr_local(font_ref, "idx") {
            Some("major") => ctx.theme.base.font("+mj-lt").map(str::to_owned),
            Some("minor") => ctx.theme.base.font("+mn-lt").map(str::to_owned),
            _ => None,
        };
        out.font_color = eval_color_css(font_ref, &ctx.theme.base, ctx.cmap, None);
    }
    out
}

fn resolve_sp_pr_paint(
    sp_pr: Option<Node<'_>>,
    base_style: &ResolvedShapeStyle,
    ctx: &ShapeCtx<'_>,
) -> (Option<FillPaint>, Option<StrokePaint>) {
    let mut fill = base_style.fill.clone();
    let mut stroke = base_style.stroke;

    if let Some(sp) = sp_pr {
        if sp.child("noFill").is_some() {
            fill = Some(FillPaint::None);
        } else if let Some(sf) = sp.child("solidFill")
            && let Some(c) = eval_color(sf, &ctx.theme.base, ctx.cmap, None)
        {
            fill = Some(FillPaint::Solid(c));
        } else if let Some(gf) = sp.child("gradFill")
            && let Some(parsed) = FmtFill::from_node(gf)
        {
            fill = parsed.eval_css(&ctx.theme.base, ctx.cmap, None);
        }

        if let Some(ln) = sp.child("ln") {
            if ln.child("noFill").is_some() {
                stroke = None;
            } else {
                let w = attr_local(ln, "w")
                    .and_then(|v| v.parse::<f32>().ok())
                    .map(emu_to_pt)
                    .or_else(|| stroke.map(|s| s.width_pt))
                    .unwrap_or(0.75)
                    .clamp(0.5, 16.0);
                let dash = ln
                    .child("prstDash")
                    .and_then(|d| attr_local(d, "val"))
                    .and_then(map_dash)
                    .or_else(|| stroke.and_then(|s| s.dash));
                let color = ln
                    .child("solidFill")
                    .and_then(|f| eval_color(f, &ctx.theme.base, ctx.cmap, None))
                    .or_else(|| {
                        ln.child("gradFill")
                            .and_then(FmtFill::from_node)
                            .and_then(|g| g.eval_solid(&ctx.theme.base, ctx.cmap, None))
                    })
                    .or_else(|| stroke.map(|s| s.color));
                if let Some(color) = color {
                    stroke = Some(StrokePaint {
                        width_pt: w,
                        color,
                        dash,
                    });
                }
            }
        }
    }
    (fill, stroke)
}

fn shape_c_nv_hlink(shape: Node<'_>, ctx: &ShapeCtx<'_>) -> Option<String> {
    let nv = shape
        .child("nvSpPr")
        .or_else(|| shape.child("nvPicPr"))
        .or_else(|| shape.child("nvCxnSpPr"))?;
    let hlink = nv.child("cNvPr")?.child("hlinkClick")?;
    resolve_ppt_hyperlink(hlink, ctx)
}

fn render_shape(shape: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(shape, ctx, xform) else {
        return;
    };
    let ph = placeholder_key(shape);
    let ph_info = ph.as_ref().and_then(|k| lookup_placeholder(ctx, k));
    let p_style = resolve_p_style(shape, ctx);
    let sp_pr = shape.child("spPr");
    let (fill, stroke) = resolve_sp_pr_paint(sp_pr, &p_style, ctx);

    let mut css = Css::default();
    apply_rect_css(&mut css, rect);

    let mut bg_layer = String::new();

    // Picture-filled shape (`<p:sp><p:spPr><a:blipFill>`).
    let has_blip_fill = sp_pr
        .and_then(|s| s.child("blipFill"))
        .is_some_and(|bf| render_blip_fill_layer(bf, rect, ctx, &mut bg_layer));

    let prst = sp_pr
        .and_then(|s| s.child("prstGeom"))
        .and_then(|g| attr_local(g, "prst"));
    let cust_geom = sp_pr.and_then(|s| s.child("custGeom"));
    let use_css_box = cust_geom.is_none()
        && matches!(prst, None | Some("rect" | "ellipse" | "oval" | "roundRect"))
        && !rect.flip_h
        && !rect.flip_v;

    if use_css_box {
        if !has_blip_fill {
            match &fill {
                Some(FillPaint::Solid(c)) => css.set("background-color", c.to_css()),
                Some(FillPaint::Gradient { css: g, .. }) => css.set("background", g),
                _ => {}
            }
        }
        if let Some(st) = stroke {
            let line_style = st.dash.unwrap_or("solid");
            css.set(
                "border",
                format!("{} {line_style} {}", Pt(st.width_pt), st.color.to_css()),
            );
        }
        match prst {
            Some("ellipse" | "oval") => css.set("border-radius", "50%"),
            Some("roundRect") => {
                let adj = sp_pr
                    .and_then(|s| s.child("prstGeom"))
                    .and_then(|g| read_geom_adj(g, "adj"))
                    .unwrap_or(16_667.0);
                let radius = (rect.w.min(rect.h) * (adj / 100_000.0)).clamp(2.0, 72.0);
                css.set("border-radius", Pt(radius));
            }
            _ => {}
        }
    } else if !has_blip_fill || stroke.is_some() {
        let svg_fill = if has_blip_fill { None } else { fill.as_ref() };
        render_shape_svg(sp_pr, rect, svg_fill, stroke, &mut bg_layer);
    }

    let mut text_html = String::new();
    let mut body_props = ph_info.map(|i| i.body_props).unwrap_or_default();
    if let Some(tx_body) = shape.child("txBody") {
        if let Some(bpr) = tx_body.child("bodyPr") {
            body_props.merge_from(&BodyProps::from_node(bpr));
        }
        if body_props.clip_overflow {
            css.set("overflow", "hidden");
        }
        let mut text_box_css = Css::default();
        let l = body_props.l_ins.unwrap_or(7.2);
        let r = body_props.r_ins.unwrap_or(7.2);
        let t = body_props.t_ins.unwrap_or(3.6);
        let b = body_props.b_ins.unwrap_or(3.6);
        text_box_css.set(
            "padding",
            format!("{} {} {} {}", Pt(t), Pt(r), Pt(b), Pt(l)),
        );
        if body_props.no_wrap == Some(true) {
            text_box_css.set("white-space", "nowrap");
        }
        match body_props.anchor {
            Some("ctr") => {
                text_box_css.set("display", "flex");
                text_box_css.set("flex-direction", "column");
                text_box_css.set("justify-content", "center");
            }
            Some("b") => {
                text_box_css.set("display", "flex");
                text_box_css.set("flex-direction", "column");
                text_box_css.set("justify-content", "flex-end");
            }
            _ => {}
        }

        let mut inner_paragraphs = String::new();
        render_text_body(
            tx_body,
            ctx,
            ph.as_ref(),
            ph_info,
            &p_style,
            &body_props,
            &mut inner_paragraphs,
        );
        if !inner_paragraphs.is_empty() {
            let _ = write!(
                text_html,
                "<div class=\"shape-text\"{}>{inner_paragraphs}</div>",
                text_box_css.attribute()
            );
        }
    }

    let shape_href = shape_c_nv_hlink(shape, ctx);
    let _ = write!(out, "<div class=\"shape\"{}>", css.attribute());
    if let Some(href) = &shape_href {
        let _ = write!(
            out,
            "<a href=\"{}\" style=\"display:block;width:100%;height:100%;text-decoration:none;color:inherit;\">",
            escape_attribute(href)
        );
    }
    out.push_str(&bg_layer);
    out.push_str(&text_html);
    if shape_href.is_some() {
        out.push_str("</a>");
    }
    out.push_str("</div>");
}

// ---------------------------------------------------------------------------
// Picture Fills & Percentage Crops (`a:blipFill` + `a:srcRect`)
// ---------------------------------------------------------------------------

fn parse_src_rect_crop(blip_fill: Node<'_>) -> Option<(f32, f32, f32, f32)> {
    let sr = blip_fill.child("srcRect")?;
    let pct = |k| {
        attr_local(sr, k)
            .and_then(|v| v.parse::<f32>().ok())
            .map_or(0.0, |v| (v / 100_000.0).clamp(0.0, 0.95))
    };
    let (l, t, r, b) = (pct("l"), pct("t"), pct("r"), pct("b"));
    (l > 0.0001 || t > 0.0001 || r > 0.0001 || b > 0.0001).then_some((l, t, r, b))
}

fn render_blip_fill_layer(
    blip_fill: Node<'_>,
    rect: RectPt,
    ctx: &ShapeCtx<'_>,
    out: &mut String,
) -> bool {
    let Some(blip) = blip_fill.child("blip") else {
        return false;
    };
    let Some(rid) = attr_local(blip, "embed") else {
        return false;
    };
    let Some(rel) = ctx.rels.get(rid) else {
        return false;
    };
    if rel.is_external || !ctx.package.archive.contains(&rel.target) {
        return false;
    }

    let mut flip_parts = Vec::new();
    if rect.flip_h {
        flip_parts.push("scaleX(-1)");
    }
    if rect.flip_v {
        flip_parts.push("scaleY(-1)");
    }
    let flip_css = if flip_parts.is_empty() {
        String::new()
    } else {
        format!("transform:{};", flip_parts.join(" "))
    };

    let src = escape_attribute(&address(&rel.target));
    if let Some((l, t, r, b)) = parse_src_rect_crop(blip_fill) {
        let vis_w = (1.0 - l - r).max(0.02);
        let vis_h = (1.0 - t - b).max(0.02);
        let w_pct = 100.0 / vis_w;
        let h_pct = 100.0 / vis_h;
        let left_pct = -100.0 * l / vis_w;
        let top_pct = -100.0 * t / vis_h;
        let _ = write!(
            out,
            "<div style=\"position:absolute;left:0;top:0;width:100%;height:100%;overflow:hidden;{flip_css}\">\
             <img src=\"{src}\" alt=\"\" style=\"position:absolute;left:{left_pct:.2}%;top:{top_pct:.2}%;width:{w_pct:.2}%;height:{h_pct:.2}%;max-width:none;display:block;\"/>\
             </div>"
        );
    } else {
        let _ = write!(
            out,
            "<img src=\"{src}\" alt=\"\" style=\"position:absolute;left:0;top:0;width:100%;height:100%;display:block;{flip_css}\"/>"
        );
    }
    true
}

fn render_picture(pic: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(pic, ctx, xform) else {
        return;
    };
    let Some(blip_fill) = pic.child("blipFill") else {
        return;
    };
    let mut layer = String::new();
    if !render_blip_fill_layer(blip_fill, rect, ctx, &mut layer) {
        return;
    }
    let mut css = Css::default();
    css.set("overflow", "hidden");
    apply_rect_css(&mut css, rect);
    let href = shape_c_nv_hlink(pic, ctx);
    let _ = write!(out, "<div class=\"shape\"{}>", css.attribute());
    if let Some(url) = &href {
        let _ = write!(
            out,
            "<a href=\"{}\" style=\"display:block;width:100%;height:100%;\">",
            escape_attribute(url)
        );
    }
    out.push_str(&layer);
    if href.is_some() {
        out.push_str("</a>");
    }
    out.push_str("</div>");
}

// ---------------------------------------------------------------------------
// Preset Geometry (`a:prstGeom`), Custom Geometry (`a:custGeom`) & Connectors
// ---------------------------------------------------------------------------

fn read_geom_adj(prst_geom: Node<'_>, name: &str) -> Option<f32> {
    let av_lst = prst_geom.child("avLst")?;
    for gd in av_lst.elements().filter(|n| n.matches("gd")) {
        if attr_local(gd, "name") == Some(name)
            && let Some(fmla) = attr_local(gd, "fmla")
            && let Some(val) = fmla.strip_prefix("val ")
            && let Ok(num) = val.trim().parse::<f32>()
        {
            return Some(num);
        }
    }
    None
}

fn svg_flip_transform(w: f32, h: f32, flip_h: bool, flip_v: bool) -> String {
    match (flip_h, flip_v) {
        (false, false) => String::new(),
        (true, false) => format!(" transform=\"translate({w:.2},0) scale(-1,1)\""),
        (false, true) => format!(" transform=\"translate(0,{h:.2}) scale(1,-1)\""),
        (true, true) => format!(" transform=\"translate({w:.2},{h:.2}) scale(-1,-1)\""),
    }
}

fn svg_paint_attrs(fill: Option<&FillPaint>, stroke: Option<StrokePaint>) -> String {
    let mut attrs = String::new();
    match fill {
        None | Some(FillPaint::None) => attrs.push_str(" fill=\"none\""),
        Some(FillPaint::Solid(c) | FillPaint::Gradient { fallback: c, .. }) => {
            let _ = write!(attrs, " fill=\"{}\"", c.hex());
            if c.alpha < 0.999 {
                let _ = write!(attrs, " fill-opacity=\"{:.3}\"", c.alpha);
            }
        }
    }
    if let Some(st) = stroke {
        let _ = write!(
            attrs,
            " stroke=\"{}\" stroke-width=\"{:.2}\"",
            st.color.hex(),
            st.width_pt
        );
        if st.color.alpha < 0.999 {
            let _ = write!(attrs, " stroke-opacity=\"{:.3}\"", st.color.alpha);
        }
        match st.dash {
            Some("dotted") => {
                let d = st.width_pt.max(1.0);
                let _ = write!(attrs, " stroke-dasharray=\"{d:.1},{:.1}\"", d * 2.0);
            }
            Some("dashed") => {
                let d = (st.width_pt * 3.5).max(3.0);
                let g = (st.width_pt * 2.0).max(2.0);
                let _ = write!(attrs, " stroke-dasharray=\"{d:.1},{g:.1}\"");
            }
            _ => {}
        }
    } else {
        attrs.push_str(" stroke=\"none\"");
    }
    attrs
}

fn render_shape_svg(
    sp_pr: Option<Node<'_>>,
    rect: RectPt,
    fill: Option<&FillPaint>,
    stroke: Option<StrokePaint>,
    out: &mut String,
) {
    let w = rect.w.max(1.0);
    let h = rect.h.max(1.0);
    let paint = svg_paint_attrs(fill, stroke);
    let flip = svg_flip_transform(w, h, rect.flip_h, rect.flip_v);

    let element = if let Some(cust) = sp_pr.and_then(|s| s.child("custGeom")) {
        custom_geom_svg(cust, w, h, &paint)
    } else {
        let prst_node = sp_pr.and_then(|s| s.child("prstGeom"));
        let prst = prst_node
            .and_then(|g| attr_local(g, "prst"))
            .unwrap_or("rect");
        preset_geom_svg(prst, prst_node, w, h, &paint)
    };
    let Some(body) = element else {
        return;
    };

    let _ = write!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.2} {h:.2}\" width=\"{w:.2}\" height=\"{h:.2}\" style=\"position:absolute;left:0;top:0;width:100%;height:100%;display:block;\">"
    );
    if flip.is_empty() {
        out.push_str(&body);
    } else {
        let _ = write!(out, "<g{flip}>{body}</g>");
    }
    out.push_str("</svg>");
}

fn custom_geom_svg(cust: Node<'_>, w: f32, h: f32, paint: &str) -> Option<String> {
    let path_lst = cust.child("pathLst")?;
    let mut paths = String::new();
    for path in path_lst.elements().filter(|n| n.matches("path")) {
        let pw = attr_local(path, "w")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0);
        let ph = attr_local(path, "h")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0);
        let map_x = |raw: f32| match pw {
            Some(den) => raw * w / den,
            None => emu_to_pt(raw),
        };
        let map_y = |raw: f32| match ph {
            Some(den) => raw * h / den,
            None => emu_to_pt(raw),
        };
        let pt_xy = |pt: Node<'_>| -> Option<(f32, f32)> {
            let x = attr_local(pt, "x")?.parse::<f32>().ok()?;
            let y = attr_local(pt, "y")?.parse::<f32>().ok()?;
            Some((map_x(x), map_y(y)))
        };

        let mut d = String::new();
        let mut cur = (0.0_f32, 0.0_f32);
        for cmd in path.elements() {
            match cmd.local_name() {
                "moveTo" => {
                    if let Some(pt) = cmd.child("pt")
                        && let Some((x, y)) = pt_xy(pt)
                    {
                        let _ = write!(d, "M{x:.2} {y:.2} ");
                        cur = (x, y);
                    }
                }
                "lnTo" => {
                    if let Some(pt) = cmd.child("pt")
                        && let Some((x, y)) = pt_xy(pt)
                    {
                        let _ = write!(d, "L{x:.2} {y:.2} ");
                        cur = (x, y);
                    }
                }
                "quadBezTo" => {
                    let pts: Vec<(f32, f32)> = cmd
                        .elements()
                        .filter(|n| n.matches("pt"))
                        .filter_map(pt_xy)
                        .collect();
                    if let [(x1, y1), (x2, y2)] = pts.as_slice() {
                        let _ = write!(d, "Q{x1:.2} {y1:.2} {x2:.2} {y2:.2} ");
                        cur = (*x2, *y2);
                    }
                }
                "cubicBezTo" => {
                    let pts: Vec<(f32, f32)> = cmd
                        .elements()
                        .filter(|n| n.matches("pt"))
                        .filter_map(pt_xy)
                        .collect();
                    if let [(x1, y1), (x2, y2), (x3, y3)] = pts.as_slice() {
                        let _ = write!(d, "C{x1:.2} {y1:.2} {x2:.2} {y2:.2} {x3:.2} {y3:.2} ");
                        cur = (*x3, *y3);
                    }
                }
                "arcTo" => {
                    if let (Some(wr), Some(hr), Some(st), Some(sw)) = (
                        attr_local(cmd, "wR").and_then(|v| v.parse::<f32>().ok()),
                        attr_local(cmd, "hR").and_then(|v| v.parse::<f32>().ok()),
                        attr_local(cmd, "stAng").and_then(|v| v.parse::<f32>().ok()),
                        attr_local(cmd, "swAng").and_then(|v| v.parse::<f32>().ok()),
                    ) {
                        let rx = map_x(wr).abs().max(0.1);
                        let ry = map_y(hr).abs().max(0.1);
                        let st_rad = (st / 60_000.0).to_radians();
                        let end_rad = ((st + sw) / 60_000.0).to_radians();
                        let cx = cur.0 - rx * st_rad.cos();
                        let cy = cur.1 - ry * st_rad.sin();
                        let ex = cx + rx * end_rad.cos();
                        let ey = cy + ry * end_rad.sin();
                        let large = i32::from((sw / 60_000.0).abs() > 180.0);
                        let sweep = i32::from(sw >= 0.0);
                        let _ = write!(d, "A{rx:.2} {ry:.2} 0 {large} {sweep} {ex:.2} {ey:.2} ");
                        cur = (ex, ey);
                    }
                }
                "close" => d.push_str("Z "),
                _ => {}
            }
        }
        if !d.is_empty() {
            let mut local_paint = paint.to_owned();
            if attr_local(path, "fill") == Some("none") {
                local_paint.push_str(" fill=\"none\"");
            }
            if attr_local(path, "stroke") == Some("false") {
                local_paint.push_str(" stroke=\"none\"");
            }
            let _ = write!(paths, "<path d=\"{}\"{local_paint}/>", d.trim());
        }
    }
    (!paths.is_empty()).then_some(paths)
}

fn polygon_svg(points: &[(f32, f32)], paint: &str) -> String {
    let mut pts = String::new();
    for (idx, (x, y)) in points.iter().enumerate() {
        if idx > 0 {
            pts.push(' ');
        }
        let _ = write!(pts, "{x:.2},{y:.2}");
    }
    format!("<polygon points=\"{pts}\"{paint}/>")
}

fn regular_ngon(sides: usize, w: f32, h: f32, start_deg: f32) -> Vec<(f32, f32)> {
    let (cx, cy) = (w * 0.5, h * 0.5);
    let (rx, ry) = (w * 0.5, h * 0.5);
    (0..sides)
        .map(|i| {
            let ang = start_deg.to_radians() + 2.0 * PI * (i as f32) / (sides as f32);
            (cx + rx * ang.cos(), cy + ry * ang.sin())
        })
        .collect()
}

fn star_points(points_n: usize, w: f32, h: f32, inner_ratio: f32) -> Vec<(f32, f32)> {
    let (cx, cy) = (w * 0.5, h * 0.5);
    let (rx, ry) = (w * 0.5, h * 0.5);
    let total = points_n * 2;
    (0..total)
        .map(|i| {
            let r = if i % 2 == 0 { 1.0 } else { inner_ratio };
            let ang = -PI * 0.5 + 2.0 * PI * (i as f32) / (total as f32);
            (cx + rx * r * ang.cos(), cy + ry * r * ang.sin())
        })
        .collect()
}

fn preset_geom_svg(
    prst: &str,
    prst_node: Option<Node<'_>>,
    w: f32,
    h: f32,
    paint: &str,
) -> Option<String> {
    let adj = |name, default_val| {
        prst_node
            .and_then(|g| read_geom_adj(g, name))
            .unwrap_or(default_val)
    };
    let short = w.min(h);

    let out = match prst {
        "rect" => format!("<rect x=\"0\" y=\"0\" width=\"{w:.2}\" height=\"{h:.2}\"{paint}/>"),
        "roundRect" => {
            let r = (short * (adj("adj", 16_667.0) / 100_000.0)).clamp(0.0, short * 0.5);
            format!(
                "<rect x=\"0\" y=\"0\" width=\"{w:.2}\" height=\"{h:.2}\" rx=\"{r:.2}\" ry=\"{r:.2}\"{paint}/>"
            )
        }
        "ellipse" | "oval" => format!(
            "<ellipse cx=\"{:.2}\" cy=\"{:.2}\" rx=\"{:.2}\" ry=\"{:.2}\"{paint}/>",
            w * 0.5,
            h * 0.5,
            w * 0.5,
            h * 0.5
        ),
        "line" | "straightConnector1" => {
            format!("<line x1=\"0\" y1=\"0\" x2=\"{w:.2}\" y2=\"{h:.2}\"{paint}/>")
        }
        "bentConnector2" => {
            format!("<path d=\"M0 0 L{w:.2} 0 L{w:.2} {h:.2}\" fill=\"none\"{paint}/>")
        }
        "bentConnector3" | "bentConnector4" | "bentConnector5" => {
            let mid_x = w * (adj("adj1", 50_000.0) / 100_000.0).clamp(0.0, 1.0);
            format!(
                "<path d=\"M0 0 L{mid_x:.2} 0 L{mid_x:.2} {h:.2} L{w:.2} {h:.2}\" fill=\"none\"{paint}/>"
            )
        }
        "curvedConnector2" => {
            format!("<path d=\"M0 0 Q{w:.2} 0 {w:.2} {h:.2}\" fill=\"none\"{paint}/>")
        }
        "curvedConnector3" | "curvedConnector4" | "curvedConnector5" => {
            let mid_x = w * (adj("adj1", 50_000.0) / 100_000.0).clamp(0.0, 1.0);
            format!(
                "<path d=\"M0 0 C{mid_x:.2} 0 {mid_x:.2} {h:.2} {w:.2} {h:.2}\" fill=\"none\"{paint}/>"
            )
        }
        "triangle" => {
            let apex = w * (adj("adj", 50_000.0) / 100_000.0).clamp(0.0, 1.0);
            polygon_svg(&[(apex, 0.0), (w, h), (0.0, h)], paint)
        }
        "rtTriangle" => polygon_svg(&[(0.0, 0.0), (w, h), (0.0, h)], paint),
        "diamond" => polygon_svg(
            &[(w * 0.5, 0.0), (w, h * 0.5), (w * 0.5, h), (0.0, h * 0.5)],
            paint,
        ),
        "parallelogram" => {
            let dx = (short * (adj("adj", 25_000.0) / 100_000.0)).clamp(0.0, w * 0.8);
            polygon_svg(&[(dx, 0.0), (w, 0.0), (w - dx, h), (0.0, h)], paint)
        }
        "trapezoid" => {
            let dx = (short * (adj("adj", 25_000.0) / 100_000.0)).clamp(0.0, w * 0.49);
            polygon_svg(&[(dx, 0.0), (w - dx, 0.0), (w, h), (0.0, h)], paint)
        }
        "pentagon" => polygon_svg(&regular_ngon(5, w, h, -90.0), paint),
        "hexagon" => {
            let dx = (short * (adj("adj", 25_000.0) / 100_000.0)).clamp(0.0, w * 0.5);
            polygon_svg(
                &[
                    (dx, 0.0),
                    (w - dx, 0.0),
                    (w, h * 0.5),
                    (w - dx, h),
                    (dx, h),
                    (0.0, h * 0.5),
                ],
                paint,
            )
        }
        "heptagon" => polygon_svg(&regular_ngon(7, w, h, -90.0), paint),
        "octagon" => {
            let c = (short * (adj("adj", 29_289.0) / 100_000.0)).clamp(0.0, short * 0.5);
            polygon_svg(
                &[
                    (c, 0.0),
                    (w - c, 0.0),
                    (w, c),
                    (w, h - c),
                    (w - c, h),
                    (c, h),
                    (0.0, h - c),
                    (0.0, c),
                ],
                paint,
            )
        }
        "decagon" => polygon_svg(&regular_ngon(10, w, h, -90.0), paint),
        "dodecagon" => polygon_svg(&regular_ngon(12, w, h, -90.0), paint),
        "plus" | "cross" | "mathPlus" => {
            let arm = (short * (adj("adj", 25_000.0) / 100_000.0)).clamp(short * 0.1, short * 0.45);
            let (x1, x2) = ((w - arm) * 0.5, (w + arm) * 0.5);
            let (y1, y2) = ((h - arm) * 0.5, (h + arm) * 0.5);
            polygon_svg(
                &[
                    (x1, 0.0),
                    (x2, 0.0),
                    (x2, y1),
                    (w, y1),
                    (w, y2),
                    (x2, y2),
                    (x2, h),
                    (x1, h),
                    (x1, y2),
                    (0.0, y2),
                    (0.0, y1),
                    (x1, y1),
                ],
                paint,
            )
        }
        "rightArrow" | "notchedRightArrow" | "stripedRightArrow" => {
            let head_w = (short * (adj("adj2", 50_000.0) / 100_000.0)).clamp(w * 0.15, w * 0.75);
            let shaft_h = (h * (adj("adj1", 50_000.0) / 100_000.0)).clamp(h * 0.15, h * 0.85);
            let (y1, y2) = ((h - shaft_h) * 0.5, (h + shaft_h) * 0.5);
            let x_neck = (w - head_w).max(0.0);
            polygon_svg(
                &[
                    (0.0, y1),
                    (x_neck, y1),
                    (x_neck, 0.0),
                    (w, h * 0.5),
                    (x_neck, h),
                    (x_neck, y2),
                    (0.0, y2),
                ],
                paint,
            )
        }
        "leftArrow" => {
            let head_w = (short * (adj("adj2", 50_000.0) / 100_000.0)).clamp(w * 0.15, w * 0.75);
            let shaft_h = (h * (adj("adj1", 50_000.0) / 100_000.0)).clamp(h * 0.15, h * 0.85);
            let (y1, y2) = ((h - shaft_h) * 0.5, (h + shaft_h) * 0.5);
            polygon_svg(
                &[
                    (0.0, h * 0.5),
                    (head_w, 0.0),
                    (head_w, y1),
                    (w, y1),
                    (w, y2),
                    (head_w, y2),
                    (head_w, h),
                ],
                paint,
            )
        }
        "upArrow" => {
            let head_h = (short * (adj("adj2", 50_000.0) / 100_000.0)).clamp(h * 0.15, h * 0.75);
            let shaft_w = (w * (adj("adj1", 50_000.0) / 100_000.0)).clamp(w * 0.15, w * 0.85);
            let (x1, x2) = ((w - shaft_w) * 0.5, (w + shaft_w) * 0.5);
            polygon_svg(
                &[
                    (w * 0.5, 0.0),
                    (w, head_h),
                    (x2, head_h),
                    (x2, h),
                    (x1, h),
                    (x1, head_h),
                    (0.0, head_h),
                ],
                paint,
            )
        }
        "downArrow" => {
            let head_h = (short * (adj("adj2", 50_000.0) / 100_000.0)).clamp(h * 0.15, h * 0.75);
            let shaft_w = (w * (adj("adj1", 50_000.0) / 100_000.0)).clamp(w * 0.15, w * 0.85);
            let (x1, x2) = ((w - shaft_w) * 0.5, (w + shaft_w) * 0.5);
            let y_neck = (h - head_h).max(0.0);
            polygon_svg(
                &[
                    (x1, 0.0),
                    (x2, 0.0),
                    (x2, y_neck),
                    (w, y_neck),
                    (w * 0.5, h),
                    (0.0, y_neck),
                    (x1, y_neck),
                ],
                paint,
            )
        }
        "leftRightArrow" => {
            let head_w = (short * 0.45).clamp(w * 0.12, w * 0.42);
            let (y1, y2) = (h * 0.25, h * 0.75);
            let xr = (w - head_w).max(head_w);
            polygon_svg(
                &[
                    (0.0, h * 0.5),
                    (head_w, 0.0),
                    (head_w, y1),
                    (xr, y1),
                    (xr, 0.0),
                    (w, h * 0.5),
                    (xr, h),
                    (xr, y2),
                    (head_w, y2),
                    (head_w, h),
                ],
                paint,
            )
        }
        "upDownArrow" => {
            let head_h = (short * 0.45).clamp(h * 0.12, h * 0.42);
            let (x1, x2) = (w * 0.25, w * 0.75);
            let yb = (h - head_h).max(head_h);
            polygon_svg(
                &[
                    (w * 0.5, 0.0),
                    (w, head_h),
                    (x2, head_h),
                    (x2, yb),
                    (w, yb),
                    (w * 0.5, h),
                    (0.0, yb),
                    (x1, yb),
                    (x1, head_h),
                    (0.0, head_h),
                ],
                paint,
            )
        }
        "homePlate" => {
            let tip = (short * (adj("adj", 50_000.0) / 100_000.0)).clamp(w * 0.1, w * 0.8);
            let x_neck = (w - tip).max(0.0);
            polygon_svg(
                &[
                    (0.0, 0.0),
                    (x_neck, 0.0),
                    (w, h * 0.5),
                    (x_neck, h),
                    (0.0, h),
                ],
                paint,
            )
        }
        "chevron" => {
            let tip = (short * (adj("adj", 50_000.0) / 100_000.0)).clamp(w * 0.1, w * 0.5);
            let x_neck = (w - tip).max(tip);
            polygon_svg(
                &[
                    (0.0, 0.0),
                    (x_neck, 0.0),
                    (w, h * 0.5),
                    (x_neck, h),
                    (0.0, h),
                    (tip, h * 0.5),
                ],
                paint,
            )
        }
        "star4" => polygon_svg(&star_points(4, w, h, 0.38), paint),
        "star5" => polygon_svg(&star_points(5, w, h, 0.382), paint),
        "star6" => polygon_svg(&star_points(6, w, h, 0.577), paint),
        "star8" => polygon_svg(&star_points(8, w, h, 0.45), paint),
        "star10" => polygon_svg(&star_points(10, w, h, 0.5), paint),
        "star12" => polygon_svg(&star_points(12, w, h, 0.55), paint),
        "wedgeRectCallout" | "wedgeRoundRectCallout" => {
            let bh = h * 0.82;
            polygon_svg(
                &[
                    (0.0, 0.0),
                    (w, 0.0),
                    (w, bh),
                    (w * 0.45, bh),
                    (w * 0.25, h),
                    (w * 0.28, bh),
                    (0.0, bh),
                ],
                paint,
            )
        }
        "cloud" | "cloudCallout" => {
            format!(
                "<path d=\"M{:.2} {:.2} \
                 C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2} \
                 C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2} \
                 C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2} \
                 C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2} \
                 C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2} \
                 C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2} Z\"{paint}/>",
                w * 0.18,
                h * 0.78,
                w * 0.03,
                h * 0.78,
                0.0,
                h * 0.55,
                w * 0.14,
                h * 0.44,
                w * 0.12,
                h * 0.20,
                w * 0.34,
                h * 0.06,
                w * 0.50,
                h * 0.18,
                w * 0.62,
                h * 0.02,
                w * 0.88,
                h * 0.10,
                w * 0.88,
                h * 0.36,
                w * 1.00,
                h * 0.42,
                w * 1.00,
                h * 0.72,
                w * 0.84,
                h * 0.78,
                w * 0.78,
                h * 0.94,
                w * 0.55,
                h * 0.96,
                w * 0.46,
                h * 0.84,
                w * 0.35,
                h * 0.95,
                w * 0.20,
                h * 0.92,
                w * 0.18,
                h * 0.78,
            )
        }
        "heart" => format!(
            "<path d=\"M{:.2} {:.2} \
             C{:.2} {:.2} 0 {:.2} 0 {:.2} \
             C0 {:.2} {:.2} 0 {:.2} {:.2} \
             C{:.2} 0 {w:.2} {:.2} {w:.2} {:.2} \
             C{w:.2} {:.2} {:.2} {:.2} {:.2} {:.2} Z\"{paint}/>",
            w * 0.50,
            h,
            w * 0.20,
            h * 0.76,
            h * 0.54,
            h * 0.30,
            h * 0.10,
            w * 0.32,
            w * 0.50,
            h * 0.24,
            w * 0.68,
            h * 0.10,
            h * 0.30,
            h * 0.54,
            w * 0.80,
            h * 0.76,
            w * 0.50,
            h,
        ),
        "bracketPair" => {
            let bw = (short * 0.22).clamp(2.0, w * 0.35);
            let xr = w - bw;
            format!(
                "<path d=\"M{bw:.2} 0 L0 0 L0 {h:.2} L{bw:.2} {h:.2} M{xr:.2} 0 L{w:.2} 0 L{w:.2} {h:.2} L{xr:.2} {h:.2}\" fill=\"none\"{paint}/>"
            )
        }
        "leftBracket" => {
            let bw = (short * 0.35).clamp(2.0, w);
            format!("<path d=\"M{bw:.2} 0 L0 0 L0 {h:.2} L{bw:.2} {h:.2}\" fill=\"none\"{paint}/>")
        }
        "rightBracket" => {
            let xr = (w - (short * 0.35).clamp(2.0, w)).max(0.0);
            format!(
                "<path d=\"M{xr:.2} 0 L{w:.2} 0 L{w:.2} {h:.2} L{xr:.2} {h:.2}\" fill=\"none\"{paint}/>"
            )
        }
        "bracePair" => {
            let bw = (short * 0.22).clamp(3.0, w * 0.35);
            let mid = h * 0.5;
            let hm = bw * 0.5;
            let xr = w - bw;
            let xrm = w - hm;
            format!(
                "<path d=\"M{bw:.2} 0 Q{hm:.2} 0 {hm:.2} {:.2} L{hm:.2} {:.2} Q{hm:.2} {mid:.2} 0 {mid:.2} Q{hm:.2} {mid:.2} {hm:.2} {:.2} L{hm:.2} {:.2} Q{hm:.2} {h:.2} {bw:.2} {h:.2} \
                 M{xr:.2} 0 Q{xrm:.2} 0 {xrm:.2} {:.2} L{xrm:.2} {:.2} Q{xrm:.2} {mid:.2} {w:.2} {mid:.2} Q{xrm:.2} {mid:.2} {xrm:.2} {:.2} L{xrm:.2} {:.2} Q{xrm:.2} {h:.2} {xr:.2} {h:.2}\" fill=\"none\"{paint}/>",
                bw,
                (mid - bw).max(bw),
                (mid + bw).min(h - bw),
                (h - bw).max(mid),
                bw,
                (mid - bw).max(bw),
                (mid + bw).min(h - bw),
                (h - bw).max(mid),
            )
        }
        "leftBrace" => {
            let mid = h * 0.5;
            let hm = w * 0.5;
            let r = (h * 0.12).min(hm);
            format!(
                "<path d=\"M{w:.2} 0 Q{hm:.2} 0 {hm:.2} {r:.2} L{hm:.2} {:.2} Q{hm:.2} {mid:.2} 0 {mid:.2} Q{hm:.2} {mid:.2} {hm:.2} {:.2} L{hm:.2} {:.2} Q{hm:.2} {h:.2} {w:.2} {h:.2}\" fill=\"none\"{paint}/>",
                (mid - r).max(r),
                (mid + r).min(h - r),
                (h - r).max(mid),
            )
        }
        "rightBrace" => {
            let mid = h * 0.5;
            let hm = w * 0.5;
            let r = (h * 0.12).min(hm);
            format!(
                "<path d=\"M0 0 Q{hm:.2} 0 {hm:.2} {r:.2} L{hm:.2} {:.2} Q{hm:.2} {mid:.2} {w:.2} {mid:.2} Q{hm:.2} {mid:.2} {hm:.2} {:.2} L{hm:.2} {:.2} Q{hm:.2} {h:.2} 0 {h:.2}\" fill=\"none\"{paint}/>",
                (mid - r).max(r),
                (mid + r).min(h - r),
                (h - r).max(mid),
            )
        }
        "foldedCorner" => {
            let fold = (short * 0.2).clamp(4.0, short * 0.45);
            polygon_svg(
                &[(0.0, 0.0), (w, 0.0), (w, h - fold), (w - fold, h), (0.0, h)],
                paint,
            )
        }
        _ => format!("<rect x=\"0\" y=\"0\" width=\"{w:.2}\" height=\"{h:.2}\"{paint}/>"),
    };
    Some(out)
}

fn render_connector(cxn: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(cxn, ctx, xform) else {
        return;
    };
    let p_style = resolve_p_style(cxn, ctx);
    let sp_pr = cxn.child("spPr");
    let (_, stroke) = resolve_sp_pr_paint(sp_pr, &p_style, ctx);
    let stroke = stroke.unwrap_or(StrokePaint {
        width_pt: 1.0,
        color: PptColor {
            rgb: [0, 0, 0],
            alpha: 1.0,
        },
        dash: None,
    });

    let mut css = Css::default();
    apply_rect_css(&mut css, rect);

    let w = rect.w.max(1.0);
    let h = rect.h.max(1.0);
    let prst_node = sp_pr.and_then(|s| s.child("prstGeom"));
    let prst = prst_node
        .and_then(|g| attr_local(g, "prst"))
        .unwrap_or("straightConnector1");
    let paint = svg_paint_attrs(Some(&FillPaint::None), Some(stroke));
    let flip = svg_flip_transform(w, h, rect.flip_h, rect.flip_v);
    let line_svg = preset_geom_svg(prst, prst_node, w, h, &paint).unwrap_or_default();

    // Optional arrowheads (`a:headEnd` at `(0,0)`, `a:tailEnd` at `(w,h)`).
    let mut markers = String::new();
    if let Some(ln) = sp_pr.and_then(|s| s.child("ln")) {
        let sz = (stroke.width_pt * 3.5).clamp(4.0, 14.0);
        if ln
            .child("headEnd")
            .and_then(|e| attr_local(e, "type"))
            .is_some_and(|t| t != "none")
        {
            let _ = write!(
                markers,
                "<circle cx=\"0\" cy=\"0\" r=\"{:.2}\" fill=\"{}\"/>",
                sz * 0.45,
                stroke.color.hex()
            );
        }
        if ln
            .child("tailEnd")
            .and_then(|e| attr_local(e, "type"))
            .is_some_and(|t| t != "none")
        {
            let ang = h.atan2(w);
            let (ux, uy) = (ang.cos(), ang.sin());
            let (px, py) = (-uy, ux);
            let bx = w - ux * sz;
            let by = h - uy * sz;
            let hw = sz * 0.55;
            let _ = write!(
                markers,
                "<polygon points=\"{w:.2},{h:.2} {:.2},{:.2} {:.2},{:.2}\" fill=\"{}\"/>",
                bx + px * hw,
                by + py * hw,
                bx - px * hw,
                by - py * hw,
                stroke.color.hex()
            );
        }
    }

    let _ = write!(
        out,
        "<div class=\"shape\"{}><svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.2} {h:.2}\" width=\"{w:.2}\" height=\"{h:.2}\" style=\"width:100%;height:100%;overflow:visible;display:block;\">",
        css.attribute()
    );
    if flip.is_empty() {
        out.push_str(&line_svg);
        out.push_str(&markers);
    } else {
        let _ = write!(out, "<g{flip}>{line_svg}{markers}</g>");
    }
    out.push_str("</svg></div>");
}

// ---------------------------------------------------------------------------
// Tables, Charts & SmartArt Graphic Frames (`REF-03`, `REF-16`)
// ---------------------------------------------------------------------------

fn render_graphic_frame(frame: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(frame, ctx, xform) else {
        return;
    };
    if let Some(tbl) = frame.find("tbl") {
        render_ppt_table(tbl, rect, ctx, out);
        return;
    }

    let gd = frame.find("graphicData");
    let uri = gd.and_then(|g| attr_local(g, "uri")).unwrap_or_default();

    // Chart (`c:chart r:id="..."`).
    if let Some(chart_ref) = frame.find("chart")
        && let Some(rid) = attr_rel_id(chart_ref)
        && let Some(rel) = ctx.rels.get(rid)
        && !rel.is_external
    {
        render_chart_fallback(&rel.target, rect, ctx, out);
        return;
    }

    // SmartArt / Diagram (`dgm:relIds r:dm="..."`).
    if uri.ends_with("/diagram") || frame.find("relIds").is_some() {
        render_diagram_fallback(frame, rect, ctx, out);
        return;
    }

    // OLE object with embedded preview picture (`p:oleObj` -> `p:pic`).
    if let Some(pic) = frame.find("pic") {
        render_picture(pic, ctx, xform, out);
        return;
    }

    if !uri.is_empty() {
        ctx.package.diagnostics.warn(format!(
            "slide {}: skipped unsupported graphicData ({uri})",
            ctx.slide_num
        ));
    }
}

fn render_ppt_table(tbl: Node<'_>, rect: RectPt, ctx: &ShapeCtx<'_>, out: &mut String) {
    let mut css = Css::default();
    apply_rect_css(&mut css, rect);

    let cols: Vec<f32> = tbl
        .child("tblGrid")
        .into_iter()
        .flat_map(Node::elements)
        .filter(|n| n.matches("gridCol"))
        .filter_map(|n| attr_local(n, "w")?.parse::<f32>().ok())
        .map(emu_to_pt)
        .take(MAX_COLS)
        .collect();

    let _ = write!(
        out,
        "<div class=\"shape\"{}><table class=\"ppt-table\">",
        css.attribute()
    );
    if !cols.is_empty() {
        out.push_str("<colgroup>");
        for w in &cols {
            let _ = write!(out, "<col style=\"width:{};\"/>", Pt(*w));
        }
        out.push_str("</colgroup>");
    }
    out.push_str("<tbody>");
    for row in tbl.elements().filter(|n| n.matches("tr")).take(MAX_ROWS) {
        let h_attr = attr_local(row, "h")
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0)
            .map(|v| format!(" style=\"height:{};\"", Pt(emu_to_pt(v))))
            .unwrap_or_default();
        let _ = write!(out, "<tr{h_attr}>");
        for tc in row.elements().filter(|n| n.matches("tc")).take(MAX_COLS) {
            if is_true_attr(attr_local(tc, "hMerge")) || is_true_attr(attr_local(tc, "vMerge")) {
                continue;
            }
            let mut td_css = Css::default();
            if let Some(tc_pr) = tc.child("tcPr") {
                if let Some(bg) = tc_pr
                    .child("solidFill")
                    .and_then(|f| eval_color_css(f, &ctx.theme.base, ctx.cmap, None))
                {
                    td_css.set("background-color", bg);
                }
                if let Some(anchor) = attr_local(tc_pr, "anchor") {
                    let va = match anchor {
                        "t" => "top",
                        "b" => "bottom",
                        _ => "middle",
                    };
                    td_css.set("vertical-align", va);
                }
            }
            out.push_str("<td");
            if let Some(gs) = attr_local(tc, "gridSpan")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&n| n > 1 && n <= MAX_COLS)
            {
                let _ = write!(out, " colspan=\"{gs}\"");
            }
            if let Some(rs) = attr_local(tc, "rowSpan")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&n| n > 1 && n <= MAX_ROWS)
            {
                let _ = write!(out, " rowspan=\"{rs}\"");
            }
            out.push_str(&td_css.attribute());
            out.push('>');
            if let Some(tx) = tc.child("txBody") {
                let default_rs = ResolvedShapeStyle::default();
                let default_bp = BodyProps::default();
                render_text_body(tx, ctx, None, None, &default_rs, &default_bp, out);
            }
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
}

struct ChartSeries {
    name: String,
    categories: Vec<String>,
    values: Vec<String>,
}

fn render_chart_fallback(chart_path: &str, rect: RectPt, ctx: &ShapeCtx<'_>, out: &mut String) {
    let Some(doc) = ctx.package.xml(chart_path) else {
        ctx.package.diagnostics.warn(format!(
            "slide {}: missing chart part {chart_path}",
            ctx.slide_num
        ));
        return;
    };
    let Some(root) = doc.root() else {
        return;
    };
    let chart_node = root.child("chart").unwrap_or(root);
    let title = chart_node
        .child("title")
        .map(|t| squeeze(&t.text()))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "Chart".to_owned());

    let plot = chart_node.child("plotArea").unwrap_or(chart_node);
    let mut chart_kind = "chart";
    let mut all_series: Vec<ChartSeries> = Vec::new();

    for elem in plot.elements() {
        let name = elem.local_name();
        if !name.ends_with("Chart") {
            continue;
        }
        chart_kind = name;
        for (s_idx, ser) in elem.elements().filter(|n| n.matches("ser")).enumerate() {
            let s_name = extract_chart_tx(ser).unwrap_or_else(|| format!("Series {}", s_idx + 1));
            let categories = ser
                .child("cat")
                .or_else(|| ser.child("xVal"))
                .map(extract_chart_pts)
                .unwrap_or_default();
            let values = ser
                .child("val")
                .or_else(|| ser.child("yVal"))
                .map(extract_chart_pts)
                .unwrap_or_default();
            all_series.push(ChartSeries {
                name: s_name,
                categories,
                values,
            });
        }
    }

    ctx.package.diagnostics.warn(format!(
        "slide {}: approximated {chart_kind} ({chart_path}) as cached data summary",
        ctx.slide_num
    ));

    let mut css = Css::default();
    apply_rect_css(&mut css, rect);
    let _ = write!(
        out,
        "<div class=\"shape\"{}><div class=\"chart-fallback\"><h4>",
        css.attribute()
    );
    push_text(out, &title);
    out.push_str("</h4>");

    if !all_series.is_empty() {
        let cats: &[String] = all_series
            .iter()
            .find(|s| !s.categories.is_empty())
            .map_or(&[], |s| s.categories.as_slice());
        let max_pts = all_series
            .iter()
            .map(|s| s.values.len().max(s.categories.len()))
            .max()
            .unwrap_or(0)
            .min(32);

        if max_pts > 0 {
            out.push_str("<table class=\"ppt-table\"><thead><tr><th>Series</th>");
            for i in 0..max_pts {
                out.push_str("<th>");
                if let Some(cat) = cats.get(i) {
                    push_text(out, cat);
                } else {
                    let _ = write!(out, "#{}", i + 1);
                }
                out.push_str("</th>");
            }
            out.push_str("</tr></thead><tbody>");
            for ser in &all_series {
                out.push_str("<tr><td>");
                push_text(out, &ser.name);
                out.push_str("</td>");
                for i in 0..max_pts {
                    out.push_str("<td>");
                    if let Some(val) = ser.values.get(i) {
                        push_text(out, &format_cached_chart_num(val));
                    }
                    out.push_str("</td>");
                }
                out.push_str("</tr>");
            }
            out.push_str("</tbody></table>");
        }
    }
    out.push_str("</div></div>");
}

fn extract_chart_tx(ser: Node<'_>) -> Option<String> {
    let tx = ser.child("tx")?;
    if let Some(pt) = tx.find("pt")
        && let Some(v) = pt.child("v")
    {
        let s = squeeze(&v.text());
        if !s.is_empty() {
            return Some(s);
        }
    }
    tx.child("v")
        .map(|v| squeeze(&v.text()))
        .filter(|s| !s.is_empty())
}

fn extract_chart_pts(container: Node<'_>) -> Vec<String> {
    let mut indexed: Vec<(usize, String)> = Vec::new();
    for (pos, pt) in container.find_all("pt").enumerate() {
        let idx = attr_local(pt, "idx")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(pos);
        if let Some(v) = pt.child("v") {
            indexed.push((idx, v.text().trim().to_owned()));
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, v)| v).collect()
}

fn format_cached_chart_num(raw: &str) -> String {
    let Ok(n) = raw.parse::<f64>() else {
        return raw.to_owned();
    };
    if !n.is_finite() {
        return String::new();
    }
    if n.fract() == 0.0 && n.abs() < 1e14 {
        format!("{n:.0}")
    } else {
        let s = format!("{n:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn render_diagram_fallback(frame: Node<'_>, rect: RectPt, ctx: &ShapeCtx<'_>, out: &mut String) {
    let dm_rid = frame
        .find("relIds")
        .and_then(|n| attr_local(n, "dm").or_else(|| n.attr("r:dm")));
    let data_path = dm_rid
        .and_then(|rid| ctx.rels.get(rid))
        .filter(|r| !r.is_external)
        .map(|r| r.target.as_str());

    ctx.package.diagnostics.warn(format!(
        "slide {}: approximated SmartArt diagram from text model",
        ctx.slide_num
    ));

    let mut items: Vec<String> = Vec::new();
    if let Some(path) = data_path
        && let Some(doc) = ctx.package.xml(path)
        && let Some(root) = doc.root()
    {
        for pt in root.find_all("pt") {
            if let Some(t) = pt.child("t") {
                let text = squeeze(&t.text());
                if !text.is_empty() && !items.contains(&text) {
                    items.push(text);
                }
            }
        }
    }
    if items.is_empty() {
        return;
    }
    let mut css = Css::default();
    apply_rect_css(&mut css, rect);
    let _ = write!(
        out,
        "<div class=\"shape\"{}><div class=\"chart-fallback\">",
        css.attribute()
    );
    for item in items {
        out.push_str("<p>");
        push_text(out, "• ");
        push_text(out, &item);
        out.push_str("</p>");
    }
    out.push_str("</div></div>");
}

// ---------------------------------------------------------------------------
// Text Body, Cascaded List Styles, Bullets & Auto-Numbering (`REF-01`, `REF-02`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_text_body(
    tx_body: Node<'_>,
    ctx: &ShapeCtx<'_>,
    ph: Option<&PhKey>,
    ph_info: Option<&PlaceholderInfo>,
    p_style: &ResolvedShapeStyle,
    body_props: &BodyProps,
    out: &mut String,
) {
    let shape_lst = tx_body
        .child("lstStyle")
        .map(|ls| parse_nine_levels(ls, &ctx.theme.base, ctx.cmap));
    let master_cat = match ph.map(|k| k.kind.as_str()) {
        Some("title" | "ctrTitle") => &ctx.text_styles.title,
        Some("sldNum" | "dt" | "ftr" | "hdr") | None => &ctx.text_styles.other,
        Some(_) => &ctx.text_styles.body,
    };
    let font_scale = body_props.font_scale.unwrap_or(1.0);
    let ln_spc_red = body_props.ln_spc_reduction.unwrap_or(0.0);

    let mut auto_counts: [Option<usize>; 9] = [None; 9];

    for para in tx_body.elements().filter(|n| n.matches("p")) {
        let ppr = para.child("pPr");
        let lvl = ppr
            .and_then(|p| attr_local(p, "lvl"))
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            .min(8);

        // Cascade: pres default -> master txStyles -> master/layout placeholder lstStyle ->
        // p:style fontRef -> shape txBody lstStyle -> paragraph pPr.
        let mut eff = ctx.text_styles.default_style.for_level(lvl);
        eff.merge_from(&master_cat.for_level(lvl));
        if let Some(info) = ph_info {
            eff.merge_from(&info.lst_style.for_level(lvl));
        }
        if let Some(f) = &p_style.font_family {
            eff.font = Some(f.clone());
        }
        if let Some(c) = &p_style.font_color {
            eff.color = Some(c.clone());
        }
        if let Some(sl) = &shape_lst {
            eff.merge_from(&sl.for_level(lvl));
        }
        if let Some(ppr_node) = ppr {
            eff.merge_from(&parse_lvl_ppr(ppr_node, &ctx.theme.base, ctx.cmap));
        }

        let mut p_css = Css::default();
        if let Some(align) = eff.align {
            p_css.set("text-align", align);
        }
        if let Some(mar_l) = eff.mar_l_pt {
            p_css.set("margin-left", Pt(mar_l));
        } else if lvl > 0 {
            p_css.set("margin-left", Pt(lvl as f32 * 18.0));
        }
        if let Some(mar_r) = eff.mar_r_pt
            && mar_r > 0.0
        {
            p_css.set("margin-right", Pt(mar_r));
        }
        if let Some(ind) = eff.indent_pt
            && ind.abs() > 0.01
        {
            p_css.set("text-indent", Pt(ind));
        }
        if let Some(bef) = eff.spc_bef_pt {
            p_css.set("margin-top", Pt(bef));
        }
        if let Some(aft) = eff.spc_aft_pt {
            p_css.set("margin-bottom", Pt(aft));
        }
        match (eff.line_spc, ln_spc_red > 0.001) {
            (Some(LineSpc::Factor(f)), _) => {
                p_css.set(
                    "line-height",
                    format!("{:.2}", (f * (1.0 - ln_spc_red)).max(0.7)),
                );
            }
            (Some(LineSpc::Points(pts)), _) => {
                p_css.set(
                    "line-height",
                    Pt((pts * font_scale * (1.0 - ln_spc_red)).max(4.0)),
                );
            }
            (None, true) => {
                p_css.set(
                    "line-height",
                    format!("{:.2}", (1.2 * (1.0 - ln_spc_red)).max(0.8)),
                );
            }
            (None, false) => {}
        }
        if eff.rtl == Some(true) {
            p_css.set("direction", "rtl");
        }

        let mut runs_html = String::new();
        for child in para.elements() {
            match child.local_name() {
                "r" => render_a_run(child, ctx, &eff, font_scale, &mut runs_html),
                "fld" => {
                    let is_slidenum =
                        attr_local(child, "type").is_some_and(|t| t.starts_with("slidenum"));
                    if is_slidenum {
                        render_synthetic_run(
                            &ctx.slide_num.to_string(),
                            child.child("rPr"),
                            ctx,
                            &eff,
                            font_scale,
                            &mut runs_html,
                        );
                    } else {
                        render_a_run(child, ctx, &eff, font_scale, &mut runs_html);
                    }
                }
                "br" => runs_html.push_str("<br/>"),
                "m" | "oMathPara" | "oMath" => {
                    if let Some(omath) = if child.matches("oMath") {
                        Some(child)
                    } else {
                        child.find("oMath")
                    } {
                        runs_html.push_str(&omml_to_mathml(omath, false));
                    }
                }
                _ => {}
            }
        }

        let has_content = !runs_html.is_empty();
        let mut bullet_html = String::new();
        if has_content {
            for deeper in &mut auto_counts[(lvl + 1)..] {
                *deeper = None;
            }
            let prefix = match &eff.bullet {
                None | Some(BulletKind::None) => None,
                Some(BulletKind::Char(ch)) => Some(format!("{ch} ")),
                Some(BulletKind::AutoNum { scheme, start_at }) => {
                    let next = match auto_counts[lvl] {
                        Some(prev) => prev.saturating_add(1),
                        None => *start_at,
                    };
                    auto_counts[lvl] = Some(next);
                    Some(format!("{} ", format_auto_num(next, scheme)))
                }
            };
            if let Some(mark) = prefix {
                let mut bu_css = Css::default();
                if let Some(c) = &eff.bullet_color {
                    bu_css.set("color", c);
                } else if let Some(c) = &eff.color {
                    bu_css.set("color", c);
                }
                let base_sz = eff.size_pt.map(|s| s * font_scale);
                if let Some(pct) = eff.bullet_sz_pct {
                    if let Some(sz) = base_sz {
                        bu_css.set("font-size", Pt(sz * pct));
                    } else if (pct - 1.0).abs() > 0.01 {
                        bu_css.set("font-size", format!("{:.0}%", pct * 100.0));
                    }
                } else if let Some(sz) = base_sz {
                    bu_css.set("font-size", Pt(sz));
                }
                if let Some(f) = &eff.bullet_font {
                    bu_css.set("font-family", font_family(f));
                }
                if bu_css.is_empty() {
                    push_text(&mut bullet_html, &mark);
                } else {
                    let _ = write!(bullet_html, "<span{}>", bu_css.attribute());
                    push_text(&mut bullet_html, &mark);
                    bullet_html.push_str("</span>");
                }
            }
        }

        let _ = write!(out, "<p{}>", p_css.attribute());
        if has_content {
            out.push_str(&bullet_html);
            out.push_str(&runs_html);
        } else {
            out.push_str("&#160;");
        }
        out.push_str("</p>");
    }
}

fn format_auto_num(n: usize, scheme: &str) -> String {
    match scheme {
        "arabicPeriod" => format!("{n}."),
        "arabicParenR" => format!("{n})"),
        "arabicParenBoth" => format!("({n})"),
        "arabicPlain" => n.to_string(),
        "romanUcPeriod" => format!("{}.", roman(n, true)),
        "romanLcPeriod" => format!("{}.", roman(n, false)),
        "romanUcParenR" => format!("{})", roman(n, true)),
        "romanLcParenR" => format!("{})", roman(n, false)),
        "romanUcParenBoth" => format!("({})", roman(n, true)),
        "romanLcParenBoth" => format!("({})", roman(n, false)),
        "alphaUcPeriod" => format!("{}.", alpha_label(n, true)),
        "alphaLcPeriod" => format!("{}.", alpha_label(n, false)),
        "alphaUcParenR" => format!("{})", alpha_label(n, true)),
        "alphaLcParenR" => format!("{})", alpha_label(n, false)),
        "alphaUcParenBoth" => format!("({})", alpha_label(n, true)),
        "alphaLcParenBoth" => format!("({})", alpha_label(n, false)),
        "circleNumDbPlain" | "circleNumWdWhitePlain" | "circleNumWdBlackPlain" => {
            if (1..=20).contains(&n)
                && let Some(ch) = char::from_u32(0x245F + n as u32)
            {
                ch.to_string()
            } else {
                format!("{n}.")
            }
        }
        _ => format!("{n}."),
    }
}

fn render_a_run(
    run: Node<'_>,
    ctx: &ShapeCtx<'_>,
    inherited: &LevelStyle,
    font_scale: f32,
    out: &mut String,
) {
    let text = run.child("t").map(Node::text).unwrap_or_default();
    if text.is_empty() {
        return;
    }
    render_synthetic_run(&text, run.child("rPr"), ctx, inherited, font_scale, out);
}

fn render_synthetic_run(
    text: &str,
    rpr: Option<Node<'_>>,
    ctx: &ShapeCtx<'_>,
    inherited: &LevelStyle,
    font_scale: f32,
    out: &mut String,
) {
    let mut css = Css::default();
    let raw_size = rpr
        .and_then(|r| attr_local(r, "sz"))
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|&v| v > 0.0)
        .map(|v| v / 100.0)
        .or(inherited.size_pt)
        .or_else(|| ((font_scale - 1.0).abs() > 0.001).then_some(18.0));
    if let Some(sz) = raw_size {
        css.set("font-size", Pt((sz * font_scale).max(2.0)));
    }
    let bold = rpr
        .and_then(|r| attr_local(r, "b"))
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .or(inherited.bold);
    if bold == Some(true) {
        css.set("font-weight", "bold");
    }
    let italic = rpr
        .and_then(|r| attr_local(r, "i"))
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .or(inherited.italic);
    if italic == Some(true) {
        css.set("font-style", "italic");
    }
    let underline = rpr
        .and_then(|r| attr_local(r, "u"))
        .map(|v| v != "none")
        .or(inherited.underline)
        .unwrap_or(false);
    let strike = rpr
        .and_then(|r| attr_local(r, "strike"))
        .map(|v| v != "noStrike")
        .or(inherited.strike)
        .unwrap_or(false);
    match (underline, strike) {
        (true, true) => css.set("text-decoration-line", "underline line-through"),
        (true, false) => css.set("text-decoration-line", "underline"),
        (false, true) => css.set("text-decoration-line", "line-through"),
        (false, false) => {}
    }

    if let Some(cap) = rpr.and_then(|r| attr_local(r, "cap")) {
        match cap {
            "all" => css.set("text-transform", "uppercase"),
            "small" => css.set("font-variant", "small-caps"),
            _ => {}
        }
    }
    if let Some(baseline) = rpr
        .and_then(|r| attr_local(r, "baseline"))
        .and_then(|v| v.parse::<i32>().ok())
    {
        if baseline > 0 {
            css.set("vertical-align", "super");
            css.set("font-size", "0.75em");
        } else if baseline < 0 {
            css.set("vertical-align", "sub");
            css.set("font-size", "0.75em");
        }
    }

    let color = rpr
        .and_then(|r| r.child("solidFill"))
        .and_then(|f| eval_color_css(f, &ctx.theme.base, ctx.cmap, None))
        .or_else(|| inherited.color.clone());
    if let Some(c) = color {
        css.set("color", c);
    }
    if let Some(hl) = rpr
        .and_then(|r| r.child("highlight"))
        .and_then(|f| eval_color_css(f, &ctx.theme.base, ctx.cmap, None))
    {
        css.set("background-color", hl);
    }

    let face = rpr
        .and_then(|r| {
            r.child("latin")
                .or_else(|| r.child("ea"))
                .or_else(|| r.child("cs"))
        })
        .and_then(|l| attr_local(l, "typeface"))
        .filter(|s| !s.is_empty())
        .map(|f| ctx.theme.base.font(f).unwrap_or(f))
        .or(inherited.font.as_deref());
    if let Some(resolved) = face {
        css.set("font-family", font_family(resolved));
    }

    let href = rpr
        .and_then(|r| r.child("hlinkClick"))
        .and_then(|h| resolve_ppt_hyperlink(h, ctx));

    if let Some(url) = &href {
        let _ = write!(out, "<a href=\"{}\">", escape_attribute(url));
    }
    if css.is_empty() {
        push_text(out, text);
    } else {
        let _ = write!(out, "<span{}>", css.attribute());
        push_text(out, text);
        out.push_str("</span>");
    }
    if href.is_some() {
        out.push_str("</a>");
    }
}

fn map_align(val: &str) -> Option<&'static str> {
    Some(match val {
        "l" => "left",
        "ctr" => "center",
        "r" => "right",
        "just" | "dist" => "justify",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use rupdf_core::CancelToken;
    use rupdf_display::{Event, LinkTarget, PageOptions};
    use rupdf_font::FontLibrary;

    use super::super::super::package::testing::zip;
    use super::*;

    fn test_options() -> OpenOptions {
        OpenOptions {
            fonts: Arc::new(FontLibrary::bundled()),
            ..OpenOptions::default()
        }
    }

    fn collect_page_text(doc: &dyn PagedDocument, page: usize) -> String {
        let list = doc
            .display_list(page, &PageOptions::default())
            .expect("page renders");
        let mut out = String::new();
        for event in list.events() {
            if let Event::FillText { text, .. } = event {
                for span in &text.spans {
                    out.push_str(span.text());
                }
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
        }
        out
    }

    #[test]
    fn pptx_opens_slides_with_master_inheritance_tables_and_notes() {
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
        </Relationships>"#;
        let pres_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdS1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
        </Relationships>"#;
        let slide_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdL1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
            <Relationship Id="rIdN1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/>
        </Relationships>"#;
        let layout_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdM1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
        </Relationships>"#;
        let pres = br#"<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
            <p:sldIdLst><p:sldId id="256" r:id="rIdS1"/></p:sldIdLst>
            <p:sldSz cx="9144000" cy="6858000"/>
        </p:presentation>"#;
        let master = br#"<p:sldMaster xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:bg><p:bgPr><a:solidFill><a:srgbClr val="F0F4F8"/></a:solidFill></p:bgPr></p:bg><p:spTree/></p:cSld>
            <p:txStyles><p:titleStyle><a:lvl1pPr algn="ctr"><a:defRPr sz="3600" b="1"/></a:lvl1pPr></p:titleStyle></p:txStyles>
        </p:sldMaster>"#;
        let layout = br#"<p:sldLayout xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
            <p:spPr><a:xfrm><a:off x="457200" y="274638"/><a:ext cx="8229600" cy="1143000"/></a:xfrm></p:spPr></p:sp></p:spTree></p:cSld>
        </p:sldLayout>"#;
        let slide = br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:spTree>
              <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
                <p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Quarterly Review</a:t></a:r></a:p></p:txBody></p:sp>
            </p:spTree></p:cSld>
        </p:sld>"#;
        let notes = br#"<p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="Notes"/><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr>
            <p:txBody><a:bodyPr/><a:p><a:r><a:t>Speaker cue.</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld>
        </p:notes>"#;

        let file = zip(&[
            ("_rels/.rels", rels),
            ("ppt/_rels/presentation.xml.rels", pres_rels),
            ("ppt/presentation.xml", pres),
            ("ppt/slideMasters/slideMaster1.xml", master),
            ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels),
            ("ppt/slideLayouts/slideLayout1.xml", layout),
            ("ppt/slides/_rels/slide1.xml.rels", slide_rels),
            ("ppt/slides/slide1.xml", slide),
            ("ppt/notesSlides/notesSlide1.xml", notes),
        ]);
        let doc = open(Arc::clone(&file), &test_options()).expect("opens PPTX");
        assert_eq!(doc.format(), DocumentFormat::Pptx);
        let outline = doc.outline();
        assert_eq!(outline.len(), 2);
        assert_eq!(outline[0].title, "Quarterly Review");
        assert_eq!(outline[1].title, "Slide Notes");

        let mut omit_opts = test_options();
        omit_opts.office.notes = NotesPlacement::Omit;
        let no_notes = open(file, &omit_opts).expect("opens without notes");
        assert_eq!(no_notes.outline().len(), 1);
    }

    #[test]
    fn pptx_list_styles_autofit_clrmap_altcontent_charts_links_and_hidden_slides() {
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
        </Relationships>"#;
        let pres_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdT1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
            <Relationship Id="rIdS1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
            <Relationship Id="rIdS2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
            <Relationship Id="rIdS3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide3.xml"/>
        </Relationships>"#;
        let theme = br#"<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="DarkTheme">
            <a:themeElements>
              <a:clrScheme name="Custom">
                <a:dk1><a:srgbClr val="101820"/></a:dk1>
                <a:lt1><a:srgbClr val="FAFBFD"/></a:lt1>
                <a:dk2><a:srgbClr val="1F3044"/></a:dk2>
                <a:lt2><a:srgbClr val="E5ECF2"/></a:lt2>
                <a:accent1><a:srgbClr val="2B6CB0"/></a:accent1>
              </a:clrScheme>
              <a:fontScheme name="CustomFonts">
                <a:majorFont><a:latin typeface="Helvetica"/></a:majorFont>
                <a:minorFont><a:latin typeface="Helvetica"/></a:minorFont>
              </a:fontScheme>
              <a:fmtScheme name="CustomFmt">
                <a:fillStyleLst>
                  <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
                  <a:solidFill><a:schemeClr val="phClr"><a:tint val="50000"/></a:schemeClr></a:solidFill>
                </a:fillStyleLst>
                <a:lnStyleLst>
                  <a:ln w="19050"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>
                </a:lnStyleLst>
                <a:bgFillStyleLst>
                  <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
                </a:bgFillStyleLst>
              </a:fmtScheme>
            </a:themeElements>
        </a:theme>"#;
        let master_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdT1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>
        </Relationships>"#;
        let master = br#"<p:sldMaster xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:bg><p:bgRef idx="1001"><a:schemeClr val="bg1"/></p:bgRef></p:bg><p:spTree/></p:cSld>
            <p:clrMap bg1="dk1" tx1="lt1" bg2="dk2" tx2="lt2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
            <p:txStyles>
              <p:titleStyle><a:lvl1pPr><a:defRPr sz="3200" b="1"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:defRPr></a:lvl1pPr></p:titleStyle>
              <p:bodyStyle>
                <a:lvl1pPr marL="228600" indent="-228600"><a:buChar char="*"/><a:defRPr sz="2000"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:defRPr></a:lvl1pPr>
                <a:lvl2pPr marL="457200" indent="-228600"><a:buAutoNum type="romanLcPeriod" startAt="1"/><a:defRPr sz="1800"/></a:lvl2pPr>
              </p:bodyStyle>
              <p:otherStyle>
                <a:lvl1pPr><a:buAutoNum type="alphaUcParenR" startAt="2"/><a:defRPr sz="1600"/></a:lvl1pPr>
              </p:otherStyle>
            </p:txStyles>
        </p:sldMaster>"#;
        let layout_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdM1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>
        </Relationships>"#;
        let layout = br#"<p:sldLayout xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:spTree>
              <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
                <p:spPr><a:xfrm><a:off x="300000" y="150000"/><a:ext cx="8000000" cy="800000"/></a:xfrm></p:spPr></p:sp>
              <p:sp><p:nvSpPr><p:cNvPr id="3" name="Body"/><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr>
                <p:spPr><a:xfrm><a:off x="300000" y="1100000"/><a:ext cx="4200000" cy="3600000"/></a:xfrm></p:spPr></p:sp>
            </p:spTree></p:cSld>
        </p:sldLayout>"#;
        let slide1_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdL1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
            <Relationship Id="rIdC1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart" Target="../charts/chart1.xml"/>
            <Relationship Id="rIdJump3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slide3.xml"/>
        </Relationships>"#;
        let slide1 = br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"
            xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
            <p:cSld><p:spTree>
              <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
                <p:spPr/><p:txBody><a:bodyPr><a:normAutofit fontScale="75000" lnSpcReduction="20000"/></a:bodyPr>
                  <a:p><a:r><a:rPr><a:hlinkClick r:id="rIdJump3" action="ppaction://hlinksldjump"/></a:rPr><a:t>Roadmap Overview</a:t></a:r></a:p>
                </p:txBody></p:sp>
              <p:sp><p:nvSpPr><p:cNvPr id="3" name="Body"/><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr>
                <p:spPr/><p:txBody><a:bodyPr anchor="ctr"/>
                  <a:p><a:pPr lvl="0"/><a:r><a:t>Top Goal</a:t></a:r></a:p>
                  <a:p><a:pPr lvl="1"/><a:r><a:t>First Step</a:t></a:r></a:p>
                  <a:p><a:pPr lvl="1"/><a:r><a:t>Second Step</a:t></a:r></a:p>
                  <a:p><a:pPr lvl="0"><a:buNone/></a:pPr><a:r><a:t>No Bullet Line</a:t></a:r></a:p>
                  <a:p><a:pPr lvl="1"/><a:r><a:t>Reset Step</a:t></a:r></a:p>
                </p:txBody></p:sp>
              <p:sp><p:nvSpPr><p:cNvPr id="4" name="Arrow"/><p:nvPr/></p:nvSpPr>
                <p:spPr><a:xfrm flipH="1"><a:off x="4700000" y="1100000"/><a:ext cx="3800000" cy="900000"/></a:xfrm>
                  <a:prstGeom prst="rightArrow"><a:avLst/></a:prstGeom></p:spPr>
                <p:style>
                  <a:lnRef idx="1"><a:schemeClr val="accent1"/></a:lnRef>
                  <a:fillRef idx="2"><a:schemeClr val="accent1"/></a:fillRef>
                  <a:fontRef idx="minor"><a:schemeClr val="lt1"/></a:fontRef>
                </p:style>
                <p:txBody><a:bodyPr/><a:p><a:r><a:t>Callout Item</a:t></a:r></a:p></p:txBody>
              </p:sp>
              <mc:AlternateContent>
                <mc:Choice Requires="mdl3d">
                  <p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="5" name="3D"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
                    <p:xfrm><a:off x="4700000" y="2200000"/><a:ext cx="3800000" cy="600000"/></p:xfrm>
                    <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/drawing/2017/model3d"/></a:graphic>
                  </p:graphicFrame>
                </mc:Choice>
                <mc:Fallback>
                  <p:sp><p:nvSpPr><p:cNvPr id="6" name="FallbackShape"/><p:nvPr/></p:nvSpPr>
                    <p:spPr><a:xfrm><a:off x="4700000" y="2200000"/><a:ext cx="3800000" cy="600000"/></a:xfrm><a:prstGeom prst="diamond"/></p:spPr>
                    <p:txBody><a:bodyPr/><a:p><a:pPr><a:buNone/></a:pPr><a:r><a:t>Fallback Used</a:t></a:r></a:p></p:txBody>
                  </p:sp>
                </mc:Fallback>
              </mc:AlternateContent>
              <p:graphicFrame>
                <p:nvGraphicFramePr><p:cNvPr id="7" name="Chart 1"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
                <p:xfrm><a:off x="4700000" y="3000000"/><a:ext cx="4000000" cy="2400000"/></p:xfrm>
                <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart r:id="rIdC1"/></a:graphicData></a:graphic>
              </p:graphicFrame>
            </p:spTree></p:cSld>
        </p:sld>"#;
        let chart1 = br#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <c:chart>
              <c:title><c:tx><c:rich><a:p><a:r><a:t>Revenue Q1-Q2</a:t></a:r></a:p></c:rich></c:tx></c:title>
              <c:plotArea>
                <c:barChart>
                  <c:ser>
                    <c:tx><c:strRef><c:strCache><c:pt idx="0"><c:v>ARR</c:v></c:pt></c:strCache></c:strRef></c:tx>
                    <c:cat><c:strRef><c:strCache><c:pt idx="0"><c:v>Q1</c:v></c:pt><c:pt idx="1"><c:v>Q2</c:v></c:pt></c:strCache></c:strRef></c:cat>
                    <c:val><c:numRef><c:numCache><c:pt idx="0"><c:v>420</c:v></c:pt><c:pt idx="1"><c:v>580</c:v></c:pt></c:numCache></c:numRef></c:val>
                  </c:ser>
                </c:barChart>
              </c:plotArea>
            </c:chart>
        </c:chartSpace>"#;
        let slide2 = br#"<p:sld show="0" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:spTree>
              <p:sp><p:nvSpPr><p:cNvPr id="2" name="HiddenTitle"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
                <p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Secret Hidden Slide</a:t></a:r></a:p></p:txBody></p:sp>
            </p:spTree></p:cSld>
        </p:sld>"#;
        let slide3 = br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <p:cSld><p:spTree>
              <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
                <p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Appendix Target</a:t></a:r></a:p></p:txBody></p:sp>
            </p:spTree></p:cSld>
        </p:sld>"#;
        let pres = br#"<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
            <p:sldIdLst>
              <p:sldId id="256" r:id="rIdS1"/>
              <p:sldId id="257" r:id="rIdS2"/>
              <p:sldId id="258" r:id="rIdS3"/>
            </p:sldIdLst>
            <p:sldSz cx="9144000" cy="6858000"/>
        </p:presentation>"#;

        let file = zip(&[
            ("_rels/.rels", rels),
            ("ppt/_rels/presentation.xml.rels", pres_rels),
            ("ppt/presentation.xml", pres),
            ("ppt/theme/theme1.xml", theme),
            ("ppt/slideMasters/_rels/slideMaster1.xml.rels", master_rels),
            ("ppt/slideMasters/slideMaster1.xml", master),
            ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", layout_rels),
            ("ppt/slideLayouts/slideLayout1.xml", layout),
            ("ppt/slides/_rels/slide1.xml.rels", slide1_rels),
            ("ppt/slides/slide1.xml", slide1),
            ("ppt/slides/slide2.xml", slide2),
            ("ppt/slides/slide3.xml", slide3),
            ("ppt/charts/chart1.xml", chart1),
        ]);

        let opts = test_options();
        let doc = open(Arc::clone(&file), &opts).expect("opens PPTX");
        // Slide 2 is hidden, so only slides 1 and 3 are rendered.
        assert_eq!(doc.page_count(&CancelToken::new()).expect("pages"), 2);

        let page0_text = collect_page_text(doc.as_ref(), 0);
        // Master body bullet `*`, auto-numbered roman sub-items `i.`, `ii.`, `buNone` suppression,
        // and counter reset back to `i.` after level-0 transition.
        assert!(page0_text.contains("* Top Goal"), "got: {page0_text}");
        assert!(page0_text.contains("i. First Step"), "got: {page0_text}");
        assert!(page0_text.contains("ii. Second Step"), "got: {page0_text}");
        assert!(
            page0_text.contains("No Bullet Line") && !page0_text.contains("* No Bullet Line"),
            "buNone should suppress inherited bullet: {page0_text}"
        );
        assert!(
            page0_text.contains("i. Reset Step"),
            "sub-level counter should reset after level-0 item: {page0_text}"
        );
        // Non-placeholder shape inherits `otherStyle` (`alphaUcParenR` starting at 2 -> `B)`).
        assert!(page0_text.contains("B) Callout Item"), "got: {page0_text}");
        // AlternateContent selects Fallback over unsupported 3D model Choice.
        assert!(page0_text.contains("Fallback Used"), "got: {page0_text}");
        // Chart cached title, categories, series, and values render.
        assert!(page0_text.contains("Revenue Q1-Q2"), "got: {page0_text}");
        assert!(page0_text.contains("ARR"), "got: {page0_text}");
        assert!(page0_text.contains("420"), "got: {page0_text}");
        assert!(page0_text.contains("580"), "got: {page0_text}");

        // Diagnostic warning emitted for approximated chart.
        let warnings = doc.take_warnings();
        assert!(
            warnings.iter().any(|w| w.contains("barChart")),
            "expected chart approximation warning, got: {warnings:?}"
        );

        // Internal slide jump resolves to slide 3 (page index 1, since slide 2 is hidden).
        let links = doc.links(0).expect("links on slide 1");
        assert!(
            links
                .iter()
                .any(|l| matches!(l.target, LinkTarget::Internal(dest) if dest.page == 1)),
            "expected internal jump to page 1 (slide 3), got: {links:?}"
        );
        assert_eq!(
            doc.named_destination("slide-3").map(|d| d.page),
            Some(1),
            "slide-3 anchor should land on page 1"
        );

        // Including hidden slides brings slide 2 back (3 pages total).
        let mut inc_opts = test_options();
        inc_opts.office.include_hidden = true;
        let all_doc = open(file, &inc_opts).expect("opens with hidden slides");
        assert_eq!(all_doc.page_count(&CancelToken::new()).expect("pages"), 3);
        let page1_text = collect_page_text(all_doc.as_ref(), 1);
        assert!(
            page1_text.contains("Secret Hidden Slide"),
            "got: {page1_text}"
        );
    }

    #[test]
    fn pptx_html_verifies_clrmap_autofit_pstyle_custom_geom_flips_and_crops() {
        let badge_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="#2b6cb0"/></svg>"##;
        let theme_xml = br#"<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <a:themeElements>
              <a:clrScheme name="T">
                <a:dk1><a:srgbClr val="101820"/></a:dk1>
                <a:lt1><a:srgbClr val="FAFBFD"/></a:lt1>
                <a:accent1><a:srgbClr val="2060A0"/></a:accent1>
              </a:clrScheme>
              <a:fmtScheme name="F">
                <a:fillStyleLst>
                  <a:solidFill><a:schemeClr val="phClr"/></a:solidFill>
                  <a:solidFill><a:schemeClr val="phClr"><a:tint val="50000"/></a:schemeClr></a:solidFill>
                </a:fillStyleLst>
                <a:lnStyleLst>
                  <a:ln w="25400"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>
                </a:lnStyleLst>
              </a:fmtScheme>
            </a:themeElements>
        </a:theme>"#;
        let slide_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/pic.svg"/>
        </Relationships>"#;
        let slide_xml = br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
            <p:cSld><p:spTree>
              <p:sp>
                <p:nvSpPr><p:cNvPr id="2" name="StyledArrow"/><p:nvPr/></p:nvSpPr>
                <p:spPr>
                  <a:xfrm flipH="1"><a:off x="127000" y="127000"/><a:ext cx="1270000" cy="635000"/></a:xfrm>
                  <a:prstGeom prst="rightArrow"/>
                </p:spPr>
                <p:style>
                  <a:lnRef idx="1"><a:schemeClr val="accent1"/></a:lnRef>
                  <a:fillRef idx="2"><a:schemeClr val="accent1"/></a:fillRef>
                  <a:fontRef idx="minor"><a:schemeClr val="tx1"/></a:fontRef>
                </p:style>
                <p:txBody>
                  <a:bodyPr><a:normAutofit fontScale="75000" lnSpcReduction="20000"/></a:bodyPr>
                  <a:p><a:r><a:rPr sz="3200"/><a:t>Scaled</a:t></a:r></a:p>
                </p:txBody>
              </p:sp>
              <p:sp>
                <p:nvSpPr><p:cNvPr id="3" name="CustomCurve"/><p:nvPr/></p:nvSpPr>
                <p:spPr>
                  <a:xfrm><a:off x="127000" y="900000"/><a:ext cx="1270000" cy="635000"/></a:xfrm>
                  <a:custGeom><a:pathLst><a:path w="100" h="50">
                    <a:moveTo><a:pt x="0" y="0"/></a:moveTo>
                    <a:lnTo><a:pt x="50" y="0"/></a:lnTo>
                    <a:quadBezTo><a:pt x="100" y="0"/><a:pt x="100" y="25"/></a:quadBezTo>
                    <a:cubicBezTo><a:pt x="100" y="50"/><a:pt x="50" y="50"/><a:pt x="0" y="50"/></a:cubicBezTo>
                    <a:close/>
                  </a:path></a:pathLst></a:custGeom>
                  <a:blipFill>
                    <a:blip r:embed="rIdImg"/>
                    <a:srcRect l="25000" t="0" r="25000" b="0"/>
                  </a:blipFill>
                  <a:ln w="12700"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></a:ln>
                </p:spPr>
              </p:sp>
            </p:spTree></p:cSld>
        </p:sld>"#;

        let file = zip(&[
            ("ppt/theme/theme1.xml", theme_xml),
            ("ppt/slides/_rels/slide1.xml.rels", slide_rels),
            ("ppt/slides/slide1.xml", slide_xml),
            ("ppt/media/pic.svg", badge_svg),
        ]);
        let pkg = Package::open(file, &OpenOptions::default()).expect("pkg");
        let theme = PptTheme::read(&pkg, "ppt/theme/theme1.xml");
        let mut cmap = ColorMap::default();
        cmap.slots.insert("tx1".to_owned(), "lt1".to_owned());
        let rels = pkg.relationships("ppt/slides/slide1.xml");
        let sdoc = pkg.xml("ppt/slides/slide1.xml").expect("slide xml");
        let tree = sdoc
            .root()
            .and_then(|r| r.child("cSld"))
            .and_then(|c| c.child("spTree"))
            .expect("spTree");
        let mut out = String::new();
        let mut left = MAX_SHAPES;
        render_tree(
            tree,
            &ShapeCtx {
                package: &pkg,
                rels: &rels,
                theme: &theme,
                cmap: &cmap,
                placeholders: &HashMap::new(),
                text_styles: &MasterTextStyles::default(),
                links: &SlideLinkMap {
                    part_to_num: &HashMap::new(),
                    visible_nums: &[1],
                },
                slide_num: 1,
                vis_idx: 0,
                skip_placeholders: false,
            },
            Transform::identity(),
            &mut out,
            0,
            &mut left,
        );

        // `fontScale="75000"` scales 32pt -> 24pt; `lnSpcReduction="20000"` sets line-height 0.96.
        assert!(
            out.contains("font-size:24pt;"),
            "autofit fontScale missing: {out}"
        );
        assert!(
            out.contains("line-height:0.96;"),
            "lnSpcReduction missing: {out}"
        );
        // `clrMap` maps `tx1` -> `lt1` (`#fafbfd`); `fillRef idx=2` tints `#2060a0` 50% -> `#90b0d0`.
        assert!(
            out.contains("color:#fafbfd;"),
            "clrMap tx1->lt1 missing: {out}"
        );
        assert!(
            out.contains("fill=\"#90b0d0\""),
            "p:style phClr tint missing: {out}"
        );
        // `flipH="1"` on rightArrow emits horizontal SVG flip without flipping text.
        assert!(
            out.contains("translate(100.00,0) scale(-1,1)") && out.contains("<polygon "),
            "flipped preset SVG missing: {out}"
        );
        // Custom geometry emits M/L/Q/C/Z path commands and cropped blipFill scales to 200% / -50%.
        assert!(
            out.contains("M0.00 0.00 L50.00 0.00 Q100.00 0.00 100.00 25.00 C"),
            "custGeom path missing: {out}"
        );
        assert!(
            out.contains("left:-50.00%;") && out.contains("width:200.00%;"),
            "srcRect crop math missing: {out}"
        );
    }
}
