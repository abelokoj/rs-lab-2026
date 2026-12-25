//! Microsoft `PowerPoint` (`PPTX`, `ECMA-376` `PresentationML`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::xml::{Document, Node, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, address, font_family, push_text, squeeze};
use super::super::math::omml_to_mathml;
use super::super::package::{Package, Relationships, related};
use super::{
    MAX_COLS, MAX_DEPTH, MAX_ROWS, MAX_SHAPES, MAX_SLIDES, NotesPlacement, Theme, attr_local,
    attr_rel_id, drawing_color, emu_to_pt, ooxml_metadata,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Base style sheet for slide chapters.
const SLIDE_CSS: &str = "html, body { margin: 0; padding: 0; font-family: \"Calibri\", sans-serif; font-size: 18pt; }
div.slide { position: relative; overflow: hidden; box-sizing: border-box; }
div.shape { position: absolute; box-sizing: border-box; overflow: hidden; }
div.shape p { margin: 0 0 4pt 0; }
table.ppt-table { border-collapse: collapse; width: 100%; height: 100%; table-layout: fixed; }
table.ppt-table td { border: 0.75pt solid #888; padding: 3pt 5pt; vertical-align: middle; font-size: 12pt; }
div.notes { padding: 24pt; font-size: 11pt; line-height: 1.4; }
div.notes h3 { margin: 10pt 0 4pt 0; font-size: 13pt; }";

/// Settings specific to opening a `PPTX` presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct PptxOptions {
    /// Where speaker notes are placed.
    pub notes: NotesPlacement,
}

/// Opens a `PPTX` presentation with default settings (notes appended after slides).
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected packages,
/// [`ReflowError::Unsupported`] for legacy binary `.ppt` files, or
/// [`ReflowError::Corrupt`] if `ppt/presentation.xml` is missing or contains no slides.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    open_with(data, &PptxOptions::default(), options)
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

    let default_theme = Theme::read(
        &package,
        related(&pres_rels, "theme").unwrap_or("ppt/theme/theme1.xml"),
    );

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

    let slide_ids: Vec<String> = pres_root
        .child("sldIdLst")
        .into_iter()
        .flat_map(Node::elements)
        .filter(|n| n.matches("sldId"))
        .filter_map(|n| attr_rel_id(n).map(str::to_owned))
        .take(MAX_SLIDES)
        .collect();

    let mut chapters: Vec<Chapter> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut collected_notes: Vec<(usize, String, String)> = Vec::new();

    for (index, rid) in slide_ids.iter().enumerate() {
        let Some(rel) = pres_rels.get(rid) else {
            continue;
        };
        let Some(slide_doc) = package.xml(&rel.target) else {
            continue;
        };
        let Some(slide_root) = slide_doc.root() else {
            continue;
        };
        let slide_num = index + 1;
        let slide_rels = package.relationships(&rel.target);

        // Resolve layout -> master -> theme inheritance chain.
        let layout_path = related(&slide_rels, "slideLayout").map(str::to_owned);
        let layout_doc = layout_path.as_deref().and_then(|p| package.xml(p));
        let layout_rels = layout_path
            .as_deref()
            .map(|p| package.relationships(p))
            .unwrap_or_default();

        let master_path = related(&layout_rels, "slideMaster").map(str::to_owned);
        let master_doc = master_path.as_deref().and_then(|p| package.xml(p));
        let master_rels = master_path
            .as_deref()
            .map(|p| package.relationships(p))
            .unwrap_or_default();

        let theme = related(&master_rels, "theme")
            .map(|p| Theme::read(&package, p))
            .unwrap_or_else(|| default_theme.clone());

        let placeholders = collect_placeholders(master_doc.as_ref(), layout_doc.as_ref());
        let text_styles = read_master_text_styles(master_doc.as_ref(), &theme);

        let bg_css = resolve_background(
            slide_root,
            &slide_rels,
            layout_doc.as_ref(),
            &layout_rels,
            master_doc.as_ref(),
            &master_rels,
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
        let show_master = attr_local(slide_root, "showMasterSp") != Some("0");
        let show_layout_master = layout_doc
            .as_ref()
            .and_then(Document::root)
            .is_none_or(|r| attr_local(r, "showMasterSp") != Some("0"));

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
                    placeholders: &placeholders,
                    text_styles: &text_styles,
                    slide_num,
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
                    placeholders: &placeholders,
                    text_styles: &text_styles,
                    slide_num,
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
                    placeholders: &placeholders,
                    text_styles: &text_styles,
                    slide_num,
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
            "<div class=\"slide\"{}>{inner}</div>",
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
        toc.push(TocEntry::new(label.clone(), format!("/{chapter_path}")));

        if pptx_options.notes != NotesPlacement::Omit
            && let Some(notes_path) = related(&slide_rels, "notesSlide")
            && let Some(notes_text) = read_slide_notes(&package, notes_path)
        {
            match pptx_options.notes {
                NotesPlacement::AfterEachSlide => {
                    let mut note_html = String::from("<div class=\"notes\"><h3>");
                    push_text(&mut note_html, &format!("Notes — {label}"));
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

// ---------------------------------------------------------------------------
// Geometry, Placeholders, and Master Inheritance
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct RectPt {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rot_deg: f32,
}

/// Affine scale + translation mapping child group coordinates to slide points.
#[derive(Debug, Clone, Copy)]
struct Transform {
    ox: f32,
    oy: f32,
    sx: f32,
    sy: f32,
}

impl Transform {
    const fn identity() -> Self {
        Self {
            ox: 0.0,
            oy: 0.0,
            sx: 1.0,
            sy: 1.0,
        }
    }

    fn map_rect(&self, r: RectPt) -> RectPt {
        RectPt {
            x: self.ox + r.x * self.sx,
            y: self.oy + r.y * self.sy,
            w: (r.w * self.sx).max(0.0),
            h: (r.h * self.sy).max(0.0),
            rot_deg: r.rot_deg,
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
    Some(RectPt {
        x,
        y,
        w,
        h,
        rot_deg,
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
        .or_else(|| shape.child("nvGraphicFramePr"))?;
    let ph = nv.child("nvPr")?.child("ph")?;
    let kind = attr_local(ph, "type").unwrap_or("body").to_owned();
    let idx = attr_local(ph, "idx").map(str::to_owned);
    Some(PhKey { kind, idx })
}

fn collect_placeholders(
    master: Option<&Document>,
    layout: Option<&Document>,
) -> HashMap<PhKey, RectPt> {
    let mut map = HashMap::new();
    for doc in [master, layout].into_iter().flatten() {
        let Some(tree) = doc
            .root()
            .and_then(|r| r.child("cSld"))
            .and_then(|c| c.child("spTree"))
        else {
            continue;
        };
        for child in tree.elements() {
            if let Some(key) = placeholder_key(child)
                && let Some(sp_pr) = child.child("spPr")
                && let Some(rect) = read_xfrm(sp_pr)
            {
                map.insert(
                    PhKey {
                        kind: key.kind.clone(),
                        idx: None,
                    },
                    rect,
                );
                map.insert(key, rect);
            }
        }
    }
    map
}

#[derive(Debug, Clone, Default)]
struct LevelStyle {
    size_pt: Option<f32>,
    color: Option<String>,
    align: Option<&'static str>,
    bold: Option<bool>,
}

#[derive(Debug, Default)]
struct MasterTextStyles {
    title: LevelStyle,
    body: [LevelStyle; 9],
}

fn read_master_text_styles(master: Option<&Document>, theme: &Theme) -> MasterTextStyles {
    let mut out = MasterTextStyles::default();
    let Some(tx_styles) = master
        .and_then(Document::root)
        .and_then(|r| r.child("txStyles"))
    else {
        return out;
    };
    if let Some(title) = tx_styles
        .child("titleStyle")
        .and_then(|t| t.child("lvl1pPr"))
    {
        out.title = parse_lvl_ppr(title, theme);
    }
    if let Some(body) = tx_styles.child("bodyStyle") {
        for (idx, slot) in out.body.iter_mut().enumerate() {
            let tag = format!("lvl{}pPr", idx + 1);
            if let Some(ppr) = body.child(&tag) {
                *slot = parse_lvl_ppr(ppr, theme);
            }
        }
    }
    out
}

fn parse_lvl_ppr(ppr: Node<'_>, theme: &Theme) -> LevelStyle {
    let align = attr_local(ppr, "algn").and_then(map_align);
    let def_rpr = ppr.child("defRPr");
    let size_pt = def_rpr
        .and_then(|r| attr_local(r, "sz"))
        .and_then(|v| v.parse::<f32>().ok())
        .map(|v| v / 100.0);
    let bold = def_rpr
        .and_then(|r| attr_local(r, "b"))
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let color = def_rpr
        .and_then(|r| r.child("solidFill"))
        .and_then(|f| drawing_color(f, theme));
    LevelStyle {
        size_pt,
        color,
        align,
        bold,
    }
}

fn resolve_background(
    slide: Node<'_>,
    slide_rels: &Relationships,
    layout: Option<&Document>,
    layout_rels: &Relationships,
    master: Option<&Document>,
    master_rels: &Relationships,
    theme: &Theme,
) -> Option<String> {
    let sources: [(Option<Node<'_>>, &Relationships); 3] = [
        (Some(slide), slide_rels),
        (layout.and_then(Document::root), layout_rels),
        (master.and_then(Document::root), master_rels),
    ];
    for (root, rels) in sources {
        let Some(bg) = root
            .and_then(|r| r.child("cSld"))
            .and_then(|c| c.child("bg"))
        else {
            continue;
        };
        if let Some(bg_pr) = bg.child("bgPr") {
            if let Some(fill) = bg_pr
                .child("solidFill")
                .and_then(|f| drawing_color(f, theme))
            {
                return Some(fill);
            }
            if let Some(grad) = bg_pr
                .child("gradFill")
                .and_then(|g| parse_gradient(g, theme))
            {
                return Some(grad);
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
        if let Some(bg_ref) = bg.child("bgRef")
            && let Some(color) = drawing_color(bg_ref, theme)
        {
            return Some(color);
        }
    }
    None
}

fn parse_gradient(grad: Node<'_>, theme: &Theme) -> Option<String> {
    let mut stops: Vec<String> = Vec::new();
    if let Some(gs_lst) = grad.child("gsLst") {
        for gs in gs_lst.elements().filter(|n| n.matches("gs")) {
            let Some(color) = drawing_color(gs, theme) else {
                continue;
            };
            let pos = attr_local(gs, "pos")
                .and_then(|v| v.parse::<f32>().ok())
                .map(|v| (v / 1000.0).clamp(0.0, 100.0));
            match pos {
                Some(p) => stops.push(format!("{color} {p:.1}%")),
                None => stops.push(color),
            }
        }
    }
    if stops.len() < 2 {
        return stops.into_iter().next();
    }
    let angle = grad
        .child("lin")
        .and_then(|l| attr_local(l, "ang"))
        .and_then(|v| v.parse::<f32>().ok())
        .map_or(180.0, |v| (v / 60_000.0 + 90.0) % 360.0);
    Some(format!(
        "linear-gradient({angle:.0}deg, {})",
        stops.join(", ")
    ))
}

fn extract_slide_title(tree: Node<'_>) -> Option<String> {
    for sp in tree.elements().filter(|n| n.matches("sp")) {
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
// Shape Tree Rendering
// ---------------------------------------------------------------------------

struct ShapeCtx<'a> {
    package: &'a Package,
    rels: &'a Relationships,
    theme: &'a Theme,
    placeholders: &'a HashMap<PhKey, RectPt>,
    text_styles: &'a MasterTextStyles,
    slide_num: usize,
    skip_placeholders: bool,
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
    Transform {
        ox: parent.ox + ox * parent.sx - cx * sx,
        oy: parent.oy + oy * parent.sy - cy * sy,
        sx,
        sy,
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
    ctx.placeholders
        .get(&key)
        .or_else(|| {
            ctx.placeholders.get(&PhKey {
                kind: key.kind,
                idx: None,
            })
        })
        .copied()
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

fn render_shape(shape: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(shape, ctx, xform) else {
        return;
    };
    let ph = placeholder_key(shape);
    let is_title = ph
        .as_ref()
        .is_some_and(|k| matches!(k.kind.as_str(), "title" | "ctrTitle"));

    let mut css = Css::default();
    apply_rect_css(&mut css, rect);

    if let Some(sp_pr) = shape.child("spPr") {
        if let Some(fill) = sp_pr
            .child("solidFill")
            .and_then(|f| drawing_color(f, ctx.theme))
        {
            css.set("background-color", fill);
        } else if let Some(grad) = sp_pr
            .child("gradFill")
            .and_then(|g| parse_gradient(g, ctx.theme))
        {
            css.set("background", grad);
        }
        if let Some(ln) = sp_pr.child("ln")
            && ln.child("noFill").is_none()
            && let Some(color) = ln
                .child("solidFill")
                .and_then(|f| drawing_color(f, ctx.theme))
        {
            let w = attr_local(ln, "w")
                .and_then(|v| v.parse::<f32>().ok())
                .map_or(0.75, emu_to_pt)
                .clamp(0.5, 16.0);
            css.set("border", format!("{} solid {color}", Pt(w)));
        }
        if let Some(geom) = sp_pr.child("prstGeom").and_then(|g| attr_local(g, "prst")) {
            match geom {
                "ellipse" | "oval" => css.set("border-radius", "50%"),
                "roundRect" => css.set("border-radius", "6pt"),
                _ => {}
            }
        }
    }

    let mut body_html = String::new();
    if let Some(tx_body) = shape.child("txBody") {
        if let Some(bpr) = tx_body.child("bodyPr") {
            let l = attr_local(bpr, "lIns")
                .and_then(|v| v.parse::<f32>().ok())
                .map_or(7.2, emu_to_pt);
            let r = attr_local(bpr, "rIns")
                .and_then(|v| v.parse::<f32>().ok())
                .map_or(7.2, emu_to_pt);
            let t = attr_local(bpr, "tIns")
                .and_then(|v| v.parse::<f32>().ok())
                .map_or(3.6, emu_to_pt);
            let b = attr_local(bpr, "bIns")
                .and_then(|v| v.parse::<f32>().ok())
                .map_or(3.6, emu_to_pt);
            css.set(
                "padding",
                format!("{} {} {} {}", Pt(t), Pt(r), Pt(b), Pt(l)),
            );
            if let Some(anchor) = attr_local(bpr, "anchor") {
                match anchor {
                    "ctr" => {
                        css.set("display", "flex");
                        css.set("flex-direction", "column");
                        css.set("justify-content", "center");
                    }
                    "b" => {
                        css.set("display", "flex");
                        css.set("flex-direction", "column");
                        css.set("justify-content", "flex-end");
                    }
                    _ => {}
                }
            }
        }
        render_text_body(tx_body, ctx, is_title, &mut body_html);
    }

    let _ = write!(
        out,
        "<div class=\"shape\"{}>{body_html}</div>",
        css.attribute()
    );
}

fn render_picture(pic: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(pic, ctx, xform) else {
        return;
    };
    let Some(blip) = pic.child("blipFill").and_then(|b| b.child("blip")) else {
        return;
    };
    let Some(rid) = attr_local(blip, "embed") else {
        return;
    };
    let Some(rel) = ctx.rels.get(rid) else {
        return;
    };
    if rel.is_external || !ctx.package.archive.contains(&rel.target) {
        return;
    }
    let mut css = Css::default();
    apply_rect_css(&mut css, rect);
    let _ = write!(
        out,
        "<div class=\"shape\"{}><img src=\"{}\" alt=\"\" style=\"width:100%;height:100%;display:block;\"/></div>",
        css.attribute(),
        escape_attribute(&address(&rel.target))
    );
}

fn render_connector(cxn: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(cxn, ctx, xform) else {
        return;
    };
    let ln = cxn.child("spPr").and_then(|s| s.child("ln"));
    let color = ln
        .and_then(|l| l.child("solidFill"))
        .and_then(|f| drawing_color(f, ctx.theme))
        .unwrap_or_else(|| "#000000".to_owned());
    let stroke_w = ln
        .and_then(|l| attr_local(l, "w"))
        .and_then(|v| v.parse::<f32>().ok())
        .map_or(1.0, emu_to_pt)
        .clamp(0.5, 12.0);
    let mut css = Css::default();
    apply_rect_css(&mut css, rect);
    let w = rect.w.max(1.0);
    let h = rect.h.max(1.0);
    let _ = write!(
        out,
        "<div class=\"shape\"{}><svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.1} {h:.1}\" width=\"100%\" height=\"100%\"><line x1=\"0\" y1=\"0\" x2=\"{w:.1}\" y2=\"{h:.1}\" stroke=\"{color}\" stroke-width=\"{stroke_w:.2}\"/></svg></div>",
        css.attribute()
    );
}

fn render_graphic_frame(frame: Node<'_>, ctx: &ShapeCtx<'_>, xform: Transform, out: &mut String) {
    let Some(rect) = resolve_shape_rect(frame, ctx, xform) else {
        return;
    };
    let Some(tbl) = frame.find("tbl") else {
        return;
    };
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
            if attr_local(tc, "hMerge") == Some("1") || attr_local(tc, "vMerge") == Some("1") {
                continue;
            }
            let mut td_css = Css::default();
            if let Some(tc_pr) = tc.child("tcPr") {
                if let Some(bg) = tc_pr
                    .child("solidFill")
                    .and_then(|f| drawing_color(f, ctx.theme))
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
                render_text_body(tx, ctx, false, out);
            }
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
}

fn render_text_body(tx_body: Node<'_>, ctx: &ShapeCtx<'_>, is_title: bool, out: &mut String) {
    let mut auto_counts = [0_usize; 9];
    for para in tx_body.elements().filter(|n| n.matches("p")) {
        let ppr = para.child("pPr");
        let lvl = ppr
            .and_then(|p| attr_local(p, "lvl"))
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            .min(8);
        let inherited = if is_title {
            &ctx.text_styles.title
        } else {
            &ctx.text_styles.body[lvl]
        };

        let mut p_css = Css::default();
        if let Some(align) = ppr
            .and_then(|p| attr_local(p, "algn"))
            .and_then(map_align)
            .or(inherited.align)
        {
            p_css.set("text-align", align);
        }
        if let Some(mar_l) = ppr
            .and_then(|p| attr_local(p, "marL"))
            .and_then(|v| v.parse::<f32>().ok())
        {
            p_css.set("margin-left", Pt(emu_to_pt(mar_l)));
        } else if lvl > 0 {
            p_css.set("margin-left", Pt(lvl as f32 * 18.0));
        }
        if ppr.and_then(|p| attr_local(p, "rtl")) == Some("1") {
            p_css.set("direction", "rtl");
        }

        let bullet = ppr.and_then(|p| {
            if p.child("buNone").is_some() {
                return None;
            }
            if let Some(bu_char) = p.child("buChar").and_then(|b| attr_local(b, "char")) {
                return Some(format!("{bu_char} "));
            }
            if p.child("buAutoNum").is_some() {
                auto_counts[lvl] += 1;
                return Some(format!("{}. ", auto_counts[lvl]));
            }
            None
        });

        let _ = write!(out, "<p{}>", p_css.attribute());
        if let Some(mark) = bullet {
            push_text(out, &mark);
        }
        for child in para.elements() {
            match child.local_name() {
                "r" => render_a_run(child, ctx, inherited, out),
                "fld" => {
                    let is_slidenum = attr_local(child, "type") == Some("slidenum");
                    if is_slidenum {
                        let _ = write!(out, "{}", ctx.slide_num);
                    } else {
                        render_a_run(child, ctx, inherited, out);
                    }
                }
                "br" => out.push_str("<br/>"),
                "m" => {
                    if let Some(omath) = child.find("oMath") {
                        out.push_str(&omml_to_mathml(omath, false));
                    }
                }
                _ => {}
            }
        }
        out.push_str("</p>");
    }
}

fn render_a_run(run: Node<'_>, ctx: &ShapeCtx<'_>, inherited: &LevelStyle, out: &mut String) {
    let text = run.child("t").map(Node::text).unwrap_or_default();
    if text.is_empty() {
        return;
    }
    let rpr = run.child("rPr");
    let mut css = Css::default();
    let size = rpr
        .and_then(|r| attr_local(r, "sz"))
        .and_then(|v| v.parse::<f32>().ok())
        .map(|v| v / 100.0)
        .or(inherited.size_pt);
    if let Some(sz) = size {
        css.set("font-size", Pt(sz));
    }
    let bold = rpr
        .and_then(|r| attr_local(r, "b"))
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .or(inherited.bold);
    if bold == Some(true) {
        css.set("font-weight", "bold");
    }
    if rpr
        .and_then(|r| attr_local(r, "i"))
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        css.set("font-style", "italic");
    }
    if rpr
        .and_then(|r| attr_local(r, "u"))
        .is_some_and(|v| v != "none")
    {
        css.set("text-decoration-line", "underline");
    }
    if rpr
        .and_then(|r| attr_local(r, "strike"))
        .is_some_and(|v| v != "noStrike")
    {
        css.set("text-decoration-line", "line-through");
    }
    let color = rpr
        .and_then(|r| r.child("solidFill"))
        .and_then(|f| drawing_color(f, ctx.theme))
        .or_else(|| inherited.color.clone());
    if let Some(c) = color {
        css.set("color", c);
    }
    if let Some(face) = rpr
        .and_then(|r| r.child("latin"))
        .and_then(|l| attr_local(l, "typeface"))
    {
        let resolved = ctx.theme.font(face).unwrap_or(face);
        css.set("font-family", font_family(resolved));
    }
    let href = rpr
        .and_then(|r| r.child("hlinkClick"))
        .and_then(|h| attr_local(h, "id"))
        .and_then(|rid| ctx.rels.get(rid))
        .map(|rel| rel.target.as_str());

    if let Some(url) = href {
        let _ = write!(out, "<a href=\"{}\">", escape_attribute(url));
    }
    if css.is_empty() {
        push_text(out, &text);
    } else {
        let _ = write!(out, "<span{}>", css.attribute());
        push_text(out, &text);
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
    use super::super::super::package::testing::zip;
    use super::*;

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
        let doc = open(file, &OpenOptions::default()).expect("opens PPTX");
        assert_eq!(doc.format(), DocumentFormat::Pptx);
        let outline = doc.outline();
        assert_eq!(outline.len(), 2);
        assert_eq!(outline[0].title, "Quarterly Review");
        assert_eq!(outline[1].title, "Slide Notes");
    }
}
