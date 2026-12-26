//! Builds widget appearances and implements [`AppearanceBuilder`] for on-demand rendering
//! (ISO 32000-2, 12.7.4 and 12.7.5).

use std::sync::Arc;

use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::BlendMode;

use super::model::{
    AppearanceCharacteristics, CaptionLayout, Field, FieldKind, Form, IconFit, IconScaleType,
    IconScaleWhen, Widget, form_need_appearances, form_resources,
};
use crate::content::{AppearanceBuilder, AppearanceRequest};
use crate::interactive::annotation::AnnotationKind;
use crate::interactive::appearance::{Appearances, fitting, form_box, set_look, turned};
use crate::interactive::canvas::{Canvas, Paint, ellipse, polyline};
use crate::interactive::error::InteractiveError;
use crate::interactive::fonts::{Face, Fonts};
use crate::interactive::layout::{Paragraph, TextStyle, lay_out};
use crate::interactive::read;
use crate::interactive::style::{
    Border, BorderStyle, Color, DefaultAppearance, FieldFlags, Highlight, TextAlign,
};
use crate::resource::LoaderOptions;
use crate::syntax::{Dict, Edit, File, Name, ObjRef, Object, Stream};

/// Padding between a widget border and its text.
const PADDING: f32 = 2.0;

/// Maximum automatic font size in points for text and choice widgets.
const MAX_AUTO_FONT: f32 = 12.0;

/// Minimum automatic font size in points.
const MIN_AUTO_FONT: f32 = 4.0;

/// Maximum recursion depth when inlining newly created objects into an on-demand stream.
const MAX_INLINE_DEPTH: usize = 32;

/// Upper bound on comb cells drawn for a single text widget so hostile `/MaxLen` values cannot
/// exhaust memory or stall rendering.
const MAX_COMB_CELLS: usize = 4096;

/// Rebuilds the appearance stream(s) of widget `widget_id`.
pub(in crate::interactive) fn draw_widget(
    appearances: &mut Appearances,
    edit: &mut Edit,
    widget_id: ObjRef,
) -> Result<(), InteractiveError> {
    draw_widget_with_display(appearances, edit, widget_id, None)
}

/// Rebuilds the appearance stream(s) of widget `widget_id`, optionally showing `formatted_text`
/// (from a `JavaScript` `Format` script) instead of the raw `/V` value.
pub(in crate::interactive) fn draw_widget_with_display(
    appearances: &mut Appearances,
    edit: &mut Edit,
    widget_id: ObjRef,
    formatted_text: Option<&str>,
) -> Result<(), InteractiveError> {
    let file = edit.file().clone();
    let form = Form::new(&file);
    let Some((field, widget_index)) = form.find_by_widget(widget_id) else {
        // Standalone widget dictionary not linked in /AcroForm /Fields.
        return draw_standalone_widget(appearances, edit, widget_id, formatted_text);
    };
    let Some(widget) = field.widgets().get(widget_index) else {
        return Ok(());
    };
    let Some(kind) = field.kind() else {
        return Ok(());
    };
    draw_field_widget(
        appearances,
        edit,
        &field,
        widget,
        widget_id,
        kind,
        formatted_text,
    )
}

fn draw_standalone_widget(
    appearances: &mut Appearances,
    edit: &mut Edit,
    widget_id: ObjRef,
    formatted_text: Option<&str>,
) -> Result<(), InteractiveError> {
    let file = edit.file().clone();
    let object = file.object(widget_id);
    let Some(dict) = object.as_dict() else {
        return Err(InteractiveError::NotAnAnnotation);
    };
    let ft = read::name(&file, dict, "FT");
    let flags = FieldFlags::read(&file.get(dict, "Ff"));
    let Some(kind) = ft.as_ref().and_then(|ft| FieldKind::from_pdf(ft, flags)) else {
        return Ok(());
    };
    let rect = read::rect(&file, dict, "Rect").unwrap_or_default();
    if rect.is_empty() {
        return Ok(());
    }
    let mk = AppearanceCharacteristics::read(&file, dict);
    let border = Border::read(&file, dict);
    let bbox = Rect::new(0.0, 0.0, rect.width(), rect.height());
    let mut canvas = Canvas::new();
    let (place, bw, bh) = turned(bbox, mk.rotation as f32);
    let box_rect = Rect::new(0.0, 0.0, bw, bh);
    canvas.concat(place);
    draw_chrome(&mut canvas, box_rect, &border, &mk, false);
    if kind == FieldKind::Text {
        let text = formatted_text
            .map(str::to_owned)
            .or_else(|| read::text(&file, dict, "V"))
            .unwrap_or_default();
        if !text.is_empty() {
            let da = read::text(&file, dict, "DA").map_or_else(
                || Form::new(&file).default_appearance(),
                |s| DefaultAppearance::parse(s.as_bytes()),
            );
            let form_res = form_resources(&file);
            let face = appearances.fonts.named(&file, &da.font, &[&form_res]);
            let inner = inner_box(box_rect, &border);
            let size = auto_single_line_size(&mut appearances.fonts, &face, &text, da.size, inner);
            let style = TextStyle::new(face, size, da.color);
            let align = TextAlign::from_quadding(&file.get(dict, "Q"));
            let layout = lay_out(
                &mut appearances.fonts,
                &Paragraph::lines(&text, &style, align),
                Some(inner.width()),
            );
            canvas.raw("/Tx BMC");
            canvas.save();
            canvas.clip(inner);
            let top = inner.y0.midpoint(inner.y1) + layout.height / 2.0;
            layout.draw(&mut canvas, &mut appearances.fonts, edit, inner.x0, top);
            canvas.restore();
            canvas.raw("EMC");
        }
    }
    let stream = canvas.into_form(edit, bbox, Matrix::IDENTITY, 1.0, BlendMode::Normal);
    set_look(edit, widget_id, stream, None)
}

fn draw_field_widget(
    appearances: &mut Appearances,
    edit: &mut Edit,
    field: &Field,
    widget: &Widget,
    widget_id: ObjRef,
    kind: FieldKind,
    formatted_text: Option<&str>,
) -> Result<(), InteractiveError> {
    let rect = widget.rect();
    if rect.is_empty() {
        return Ok(());
    }
    let bbox = Rect::new(0.0, 0.0, rect.width(), rect.height());
    let border = widget.border();
    let mk = widget.characteristics();
    let opacity = widget.annotation().opacity();
    match kind {
        FieldKind::PushButton => draw_push_button(
            appearances,
            edit,
            field,
            widget,
            widget_id,
            bbox,
            &border,
            &mk,
            opacity,
        ),
        FieldKind::CheckBox | FieldKind::RadioGroup => draw_toggle_button(
            appearances,
            edit,
            field,
            widget,
            widget_id,
            kind,
            bbox,
            &border,
            &mk,
            opacity,
        ),
        FieldKind::Text => {
            let canvas =
                draw_text_field(appearances, edit, field, bbox, &border, &mk, formatted_text);
            let form = canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal);
            set_look(edit, widget_id, form, None)
        }
        FieldKind::ComboBox => {
            let canvas =
                draw_combo_box(appearances, edit, field, bbox, &border, &mk, formatted_text);
            let form = canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal);
            set_look(edit, widget_id, form, None)
        }
        FieldKind::ListBox => {
            let canvas = draw_list_box(appearances, edit, field, bbox, &border, &mk);
            let form = canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal);
            set_look(edit, widget_id, form, None)
        }
        FieldKind::Signature => {
            if field.is_signed() && widget.has_appearance() {
                return Ok(());
            }
            let mut canvas = Canvas::new();
            let (place, bw, bh) = turned(bbox, mk.rotation as f32);
            canvas.concat(place);
            draw_chrome(
                &mut canvas,
                Rect::new(0.0, 0.0, bw, bh),
                &border,
                &mk,
                false,
            );
            let form = canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal);
            set_look(edit, widget_id, form, None)
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "widget drawing context")]
fn draw_push_button(
    appearances: &mut Appearances,
    edit: &mut Edit,
    field: &Field,
    widget: &Widget,
    widget_id: ObjRef,
    bbox: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
    opacity: f32,
) -> Result<(), InteractiveError> {
    let normal_canvas = draw_push_face(
        appearances,
        edit,
        field,
        bbox,
        border,
        mk,
        mk.normal_caption.as_deref(),
        mk.normal_icon,
        false,
    );
    let normal = normal_canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal);

    let rollover = if mk.rollover_caption.is_some() || mk.rollover_icon.is_some() {
        let canvas = draw_push_face(
            appearances,
            edit,
            field,
            bbox,
            border,
            mk,
            mk.rollover_caption
                .as_deref()
                .or(mk.normal_caption.as_deref()),
            mk.rollover_icon.or(mk.normal_icon),
            false,
        );
        Some(canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal))
    } else {
        None
    };

    let down = if mk.down_caption.is_some()
        || mk.down_icon.is_some()
        || widget.highlight() == Highlight::Push
    {
        let canvas = draw_push_face(
            appearances,
            edit,
            field,
            bbox,
            border,
            mk,
            mk.down_caption.as_deref().or(mk.normal_caption.as_deref()),
            mk.down_icon.or(mk.normal_icon),
            true,
        );
        Some(canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal))
    } else {
        None
    };

    let mut ap = Dict::new();
    ap.set("N", normal);
    if let Some(rollover) = rollover {
        ap.set("R", rollover);
    }
    if let Some(down) = down {
        ap.set("D", down);
    }
    edit.update_dict(widget_id, |dict| {
        dict.set("AP", Object::from(ap));
        dict.remove("AS");
    })?;
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "button face drawing context")]
fn draw_push_face(
    appearances: &mut Appearances,
    edit: &mut Edit,
    field: &Field,
    bbox: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
    caption: Option<&str>,
    icon: Option<ObjRef>,
    pushed: bool,
) -> Canvas {
    let mut canvas = Canvas::new();
    let (place, bw, bh) = turned(bbox, mk.rotation as f32);
    let box_rect = Rect::new(0.0, 0.0, bw, bh);
    canvas.concat(place);
    draw_chrome(&mut canvas, box_rect, border, mk, pushed);

    let inner = if mk.icon_fit.fit_bounds {
        box_rect
    } else {
        inner_box(box_rect, border)
    };
    let text_area = inner_box(box_rect, border);
    let caption = caption.filter(|c| !c.is_empty());
    let has_icon = icon.is_some() && mk.caption_layout != CaptionLayout::CaptionOnly;
    let has_caption = caption.is_some() && mk.caption_layout != CaptionLayout::IconOnly;

    let (icon_rect, caption_rect) = match mk.caption_layout {
        CaptionLayout::CaptionOnly => (None, Some(text_area)),
        CaptionLayout::IconOnly => (Some(inner), None),
        CaptionLayout::CaptionOverIcon => (Some(inner), Some(text_area)),
        CaptionLayout::CaptionBelowIcon => {
            let split = text_area.y0 + (text_area.height() * 0.35).min(18.0);
            (
                Some(Rect::new(inner.x0, split, inner.x1, inner.y1)),
                Some(Rect::new(text_area.x0, text_area.y0, text_area.x1, split)),
            )
        }
        CaptionLayout::CaptionAboveIcon => {
            let split = text_area.y1 - (text_area.height() * 0.35).min(18.0);
            (
                Some(Rect::new(inner.x0, inner.y0, inner.x1, split)),
                Some(Rect::new(text_area.x0, split, text_area.x1, text_area.y1)),
            )
        }
        CaptionLayout::CaptionLeftOfIcon => {
            let mid = text_area.x0.midpoint(text_area.x1);
            (
                Some(Rect::new(mid, inner.y0, inner.x1, inner.y1)),
                Some(Rect::new(text_area.x0, text_area.y0, mid, text_area.y1)),
            )
        }
        CaptionLayout::CaptionRightOfIcon => {
            let mid = text_area.x0.midpoint(text_area.x1);
            (
                Some(Rect::new(inner.x0, inner.y0, mid, inner.y1)),
                Some(Rect::new(mid, text_area.y0, text_area.x1, text_area.y1)),
            )
        }
    };

    if has_icon
        && let (Some(icon_ref), Some(target)) = (icon, icon_rect)
        && !target.is_empty()
    {
        draw_icon_in_rect(&mut canvas, edit, icon_ref, target, &mk.icon_fit);
    }

    if has_caption
        && let (Some(text), Some(target)) = (caption, caption_rect)
        && !target.is_empty()
    {
        let da = field.default_appearance();
        let file = edit.file().clone();
        let form_res = form_resources(&file);
        let face = appearances.fonts.named(&file, &da.font, &[&form_res]);
        let size = auto_single_line_size(&mut appearances.fonts, &face, text, da.size, target);
        let style = TextStyle::new(face, size, da.color);
        let layout = lay_out(
            &mut appearances.fonts,
            &Paragraph::lines(text, &style, TextAlign::Center),
            Some(target.width()),
        );
        let shift = if pushed { 0.5 } else { 0.0 };
        canvas.save();
        canvas.clip(target);
        let top = target.y0.midpoint(target.y1) + layout.height / 2.0 - shift;
        layout.draw(
            &mut canvas,
            &mut appearances.fonts,
            edit,
            target.x0 + shift,
            top,
        );
        canvas.restore();
    }

    canvas
}

fn draw_icon_in_rect(
    canvas: &mut Canvas,
    edit: &Edit,
    icon_ref: ObjRef,
    target: Rect,
    fit: &IconFit,
) {
    let icon_box = form_box(edit, icon_ref);
    if icon_box.is_empty() {
        return;
    }
    let (iw, ih) = (icon_box.width(), icon_box.height());
    let (tw, th) = (target.width(), target.height());
    let should_scale = match fit.scale_when {
        IconScaleWhen::Always => true,
        IconScaleWhen::Bigger => iw > tw || ih > th,
        IconScaleWhen::Smaller => iw < tw && ih < th,
        IconScaleWhen::Never => false,
    };
    let (sx, sy) = if !should_scale {
        (1.0, 1.0)
    } else if fit.scale_type == IconScaleType::Anamorphic {
        (tw / iw, th / ih)
    } else {
        let s = (tw / iw).min(th / ih);
        (s, s)
    };
    let drawn_w = iw * sx;
    let drawn_h = ih * sy;
    let dx = target.x0 + (tw - drawn_w) * fit.align.0 - icon_box.x0 * sx;
    let dy = target.y0 + (th - drawn_h) * fit.align.1 - icon_box.y0 * sy;
    canvas.save();
    canvas.clip(target);
    canvas.concat(Matrix::new(sx, 0.0, 0.0, sy, dx, dy));
    canvas.draw("Icon", icon_ref);
    canvas.restore();
}

#[expect(clippy::too_many_arguments, reason = "toggle widget drawing context")]
fn draw_toggle_button(
    appearances: &mut Appearances,
    edit: &mut Edit,
    field: &Field,
    widget: &Widget,
    widget_id: ObjRef,
    kind: FieldKind,
    bbox: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
    opacity: f32,
) -> Result<(), InteractiveError> {
    let on_state = widget.on_state();
    let current_state = widget.appearance_state().unwrap_or_else(|| {
        if field.value().as_text() == Some(on_state.as_str()) {
            on_state.clone()
        } else {
            "Off".to_owned()
        }
    });
    let _ = appearances;

    // Preserve an existing `/AP << /N << ... >> >>` dictionary whenever `/AP /N` already holds
    // appearance streams for both the target state and `/Off`.
    if has_valid_toggle_ap(edit.file(), widget.dict(), &current_state) {
        edit.update_dict(widget_id, |dict| {
            dict.set("AS", Object::Name(Name::new(&current_state)));
        })?;
        return Ok(());
    }

    let is_radio_circle = kind == FieldKind::RadioGroup
        && matches!(mk.normal_caption.as_deref(), None | Some("l" | ""));
    let da = field.default_appearance();
    let mark_color = if da.color.is_transparent() {
        Color::BLACK
    } else {
        da.color
    };

    let mut make_state = |checked: bool, pushed: bool| -> ObjRef {
        let mut canvas = Canvas::new();
        let (place, bw, bh) = turned(bbox, mk.rotation as f32);
        let box_rect = Rect::new(0.0, 0.0, bw, bh);
        canvas.concat(place);
        if is_radio_circle {
            draw_radio_chrome(&mut canvas, box_rect, border, mk, pushed);
            if checked {
                draw_radio_dot(&mut canvas, box_rect, border, mark_color);
            }
        } else {
            draw_chrome(&mut canvas, box_rect, border, mk, pushed);
            if checked {
                let inner = inner_box(box_rect, border);
                draw_check_mark(&mut canvas, inner, mk.normal_caption.as_deref(), mark_color);
            }
        }
        canvas.into_form(edit, bbox, Matrix::IDENTITY, opacity, BlendMode::Normal)
    };

    let active_state = if current_state != "Off" {
        current_state.as_str()
    } else {
        on_state.as_str()
    };

    let normal_on = make_state(true, false);
    let normal_off = make_state(false, false);
    let down_on = make_state(true, true);
    let down_off = make_state(false, true);

    let mut normal = Dict::new();
    normal.set(active_state, normal_on);
    if active_state != on_state {
        normal.set(&on_state, normal_on);
    }
    normal.set("Off", normal_off);

    let mut down = Dict::new();
    down.set(active_state, down_on);
    if active_state != on_state {
        down.set(&on_state, down_on);
    }
    down.set("Off", down_off);

    let mut ap = Dict::new();
    ap.set("N", normal);
    ap.set("D", down);

    edit.update_dict(widget_id, |dict| {
        dict.set("AP", Object::from(ap));
        dict.set("AS", Object::Name(Name::new(&current_state)));
    })?;
    Ok(())
}

fn has_valid_toggle_ap(file: &File, widget_dict: &Dict, target_state: &str) -> bool {
    let ap = read::dict(file, widget_dict, "AP");
    let normal = file.get(&ap, "N");
    let Some(states) = normal.as_dict() else {
        return false;
    };
    let has_stream = |key: &str| {
        states
            .get_bytes(key.as_bytes())
            .is_some_and(|obj| file.resolve(obj).as_stream().is_some())
    };
    has_stream("Off") && has_stream(target_state)
}

fn draw_radio_chrome(
    canvas: &mut Canvas,
    box_rect: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
    pushed: bool,
) {
    let side = box_rect.width().min(box_rect.height());
    let cx = box_rect.x0.midpoint(box_rect.x1);
    let cy = box_rect.y0.midpoint(box_rect.y1);
    let circle_rect = Rect::new(
        cx - side / 2.0,
        cy - side / 2.0,
        cx + side / 2.0,
        cy + side / 2.0,
    );
    let bw = border.width.min(side / 4.0);
    let bg = mk
        .background_color
        .map(|c| if pushed { c.shaded(-0.15) } else { c });
    let bc = mk.border_color;
    let fill = bg.unwrap_or(Color::Transparent);
    let stroke = bc.unwrap_or(Color::Transparent);
    let paint = Paint::of(fill, stroke, bw);
    if paint != Paint::Nothing {
        let inset = circle_rect.inset(bw / 2.0, bw / 2.0);
        canvas.fill_color(fill);
        canvas.stroke_color(stroke);
        canvas.line_style(border);
        canvas.path(&ellipse(inset));
        canvas.paint(paint);
    }
}

fn draw_radio_dot(canvas: &mut Canvas, box_rect: Rect, border: &Border, color: Color) {
    let side = box_rect.width().min(box_rect.height());
    let cx = box_rect.x0.midpoint(box_rect.x1);
    let cy = box_rect.y0.midpoint(box_rect.y1);
    let radius = ((side / 2.0) - border.width - side * 0.18).max(side * 0.16);
    let dot = Rect::new(cx - radius, cy - radius, cx + radius, cy + radius);
    canvas.fill_color(color);
    canvas.path(&ellipse(dot));
    canvas.paint(Paint::Fill);
}

fn draw_check_mark(canvas: &mut Canvas, inner: Rect, style_caption: Option<&str>, color: Color) {
    if inner.is_empty() {
        return;
    }
    let side = inner.width().min(inner.height());
    let cx = inner.x0.midpoint(inner.x1);
    let cy = inner.y0.midpoint(inner.y1);
    let half = side * 0.36;
    let stroke_w = (side * 0.14).max(1.0);
    let p = Point::new;
    match style_caption.unwrap_or("4") {
        // Cross ("8" in ZapfDingbats).
        "8" => {
            canvas.stroke_color(color);
            canvas.op(&[stroke_w], "w");
            canvas.raw("1 J");
            canvas.path(&polyline(&[
                p(cx - half, cy - half),
                p(cx + half, cy + half),
            ]));
            canvas.path(&polyline(&[
                p(cx - half, cy + half),
                p(cx + half, cy - half),
            ]));
            canvas.paint(Paint::Stroke);
        }
        // Circle ("l" in ZapfDingbats).
        "l" => {
            let dot = Rect::new(cx - half, cy - half, cx + half, cy + half);
            canvas.fill_color(color);
            canvas.path(&ellipse(dot));
            canvas.paint(Paint::Fill);
        }
        // Diamond ("u" in ZapfDingbats).
        "u" => {
            let mut path = polyline(&[
                p(cx, cy + half),
                p(cx + half, cy),
                p(cx, cy - half),
                p(cx - half, cy),
            ]);
            path.close();
            canvas.fill_color(color);
            canvas.path(&path);
            canvas.paint(Paint::Fill);
        }
        // Square ("n" in ZapfDingbats).
        "n" => {
            canvas.fill_color(color);
            canvas.rect(Rect::new(cx - half, cy - half, cx + half, cy + half));
            canvas.paint(Paint::Fill);
        }
        // 5-pointed star ("H" in ZapfDingbats).
        "H" => {
            let mut pts = Vec::with_capacity(10);
            for i in 0..10 {
                let r = if i % 2 == 0 { half } else { half * 0.42 };
                let angle = std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 10.0;
                let (sin, cos) = angle.sin_cos();
                pts.push(p(cx + r * cos, cy + r * sin));
            }
            let mut path = polyline(&pts);
            path.close();
            canvas.fill_color(color);
            canvas.path(&path);
            canvas.paint(Paint::Fill);
        }
        // Default: Check mark ("4" in ZapfDingbats).
        _ => {
            let path = polyline(&[
                p(cx - half * 0.95, cy - half * 0.05),
                p(cx - half * 0.25, cy - half * 0.78),
                p(cx + half * 0.98, cy + half * 0.75),
            ]);
            canvas.stroke_color(color);
            canvas.op(&[stroke_w], "w");
            canvas.raw("1 J 1 j");
            canvas.path(&path);
            canvas.paint(Paint::Stroke);
        }
    }
}

fn draw_text_field(
    appearances: &mut Appearances,
    edit: &mut Edit,
    field: &Field,
    bbox: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
    formatted_text: Option<&str>,
) -> Canvas {
    let mut canvas = Canvas::new();
    let (place, bw, bh) = turned(bbox, mk.rotation as f32);
    let box_rect = Rect::new(0.0, 0.0, bw, bh);
    canvas.concat(place);
    draw_chrome(&mut canvas, box_rect, border, mk, false);

    let inner = inner_box(box_rect, border);
    if inner.is_empty() {
        return canvas;
    }

    // Comb text field: evenly spaced cells with optional divider lines.
    if field.is_comb()
        && let Some(raw_max_len) = field.max_len().filter(|&n| n > 0)
    {
        let max_len = raw_max_len.min(MAX_COMB_CELLS);
        let comb_rect = box_rect.inset(border.width, border.width);
        if !comb_rect.is_empty() {
            let cell_w = comb_rect.width() / max_len as f32;
            if let Some(bc) = mk.border_color.filter(|c| !c.is_transparent())
                && border.width > 0.0
            {
                canvas.stroke_color(bc);
                canvas.op(&[border.width], "w");
                for i in 1..max_len {
                    let x = comb_rect.x0 + cell_w * i as f32;
                    canvas.path(&polyline(&[
                        Point::new(x, comb_rect.y0),
                        Point::new(x, comb_rect.y1),
                    ]));
                }
                canvas.paint(Paint::Stroke);
            }
            let text = formatted_text
                .map(str::to_owned)
                .unwrap_or_else(|| field.display_value());
            let da = field.default_appearance();
            let file = edit.file().clone();
            let form_res = form_resources(&file);
            let face = appearances.fonts.named(&file, &da.font, &[&form_res]);
            let size = if da.size > 0.0 {
                da.size
            } else {
                (comb_rect.height() * 0.72).clamp(MIN_AUTO_FONT, MAX_AUTO_FONT)
            };
            let style = TextStyle::new(face, size, da.color);
            let chars: Vec<char> = text.chars().take(max_len).collect();
            let start_cell = match field.align() {
                TextAlign::Right => max_len.saturating_sub(chars.len()),
                TextAlign::Center => max_len.saturating_sub(chars.len()) / 2,
                TextAlign::Left | TextAlign::Justify => 0,
            };
            canvas.raw("/Tx BMC");
            canvas.save();
            canvas.clip(comb_rect);
            for (index, ch) in chars.iter().enumerate() {
                let cell_idx = start_cell + index;
                if cell_idx >= max_len {
                    break;
                }
                let ch_str = ch.to_string();
                let layout = lay_out(
                    &mut appearances.fonts,
                    &Paragraph::lines(&ch_str, &style, TextAlign::Center),
                    Some(cell_w),
                );
                let cell_x = comb_rect.x0 + cell_w * cell_idx as f32;
                let top = comb_rect.y0.midpoint(comb_rect.y1) + layout.height / 2.0;
                layout.draw(&mut canvas, &mut appearances.fonts, edit, cell_x, top);
            }
            canvas.restore();
            canvas.raw("EMC");
        }
        return canvas;
    }

    // Rich text field.
    if field.is_rich_text()
        && formatted_text.is_none()
        && let Some(rich) = field.rich_text()
    {
        let align = field.align();
        let paragraphs = rich.to_paragraphs(&mut appearances.fonts, align, 1.0);
        let width = field.is_multiline().then_some(inner.width());
        let layout = lay_out(&mut appearances.fonts, &paragraphs, width);
        let top = if field.is_multiline() {
            inner.y1
        } else {
            inner.y0.midpoint(inner.y1) + layout.height / 2.0
        };
        canvas.raw("/Tx BMC");
        canvas.save();
        canvas.clip(inner);
        layout.draw(&mut canvas, &mut appearances.fonts, edit, inner.x0, top);
        canvas.restore();
        canvas.raw("EMC");
        return canvas;
    }

    let raw = formatted_text
        .map(str::to_owned)
        .unwrap_or_else(|| field.display_value());
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    if text.is_empty() {
        canvas.raw("/Tx BMC");
        canvas.raw("EMC");
        return canvas;
    }

    let da = field.default_appearance();
    let file = edit.file().clone();
    let form_res = form_resources(&file);
    let face = appearances.fonts.named(&file, &da.font, &[&form_res]);
    let align = field.align();
    let base_style = TextStyle::new(face.clone(), da.size, da.color);
    let size = if da.size > 0.0 {
        da.size
    } else if field.is_multiline() {
        fitting(
            &mut appearances.fonts,
            &text,
            &base_style,
            align,
            inner,
            MAX_AUTO_FONT,
        )
    } else {
        auto_single_line_size(&mut appearances.fonts, &face, &text, da.size, inner)
    };
    let style = TextStyle::new(face, size, da.color);
    let (layout, top) = if field.is_multiline() {
        let layout = lay_out(
            &mut appearances.fonts,
            &Paragraph::lines(&text, &style, align),
            Some(inner.width()),
        );
        (layout, inner.y1)
    } else {
        let one_line = text.replace('\n', " ");
        let layout = lay_out(
            &mut appearances.fonts,
            &Paragraph::lines(&one_line, &style, align),
            Some(inner.width()),
        );
        let top = inner.y0.midpoint(inner.y1) + layout.height / 2.0;
        (layout, top)
    };
    canvas.raw("/Tx BMC");
    canvas.save();
    canvas.clip(inner);
    layout.draw(&mut canvas, &mut appearances.fonts, edit, inner.x0, top);
    canvas.restore();
    canvas.raw("EMC");
    canvas
}

fn draw_combo_box(
    appearances: &mut Appearances,
    edit: &mut Edit,
    field: &Field,
    bbox: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
    formatted_text: Option<&str>,
) -> Canvas {
    let mut canvas = Canvas::new();
    let (place, bw, bh) = turned(bbox, mk.rotation as f32);
    let box_rect = Rect::new(0.0, 0.0, bw, bh);
    canvas.concat(place);
    draw_chrome(&mut canvas, box_rect, border, mk, false);

    let inner = inner_box(box_rect, border);
    if inner.is_empty() {
        return canvas;
    }
    let text = formatted_text
        .map(str::to_owned)
        .unwrap_or_else(|| field.display_value());
    canvas.raw("/Tx BMC");
    if !text.is_empty() {
        let da = field.default_appearance();
        let file = edit.file().clone();
        let form_res = form_resources(&file);
        let face = appearances.fonts.named(&file, &da.font, &[&form_res]);
        let size = auto_single_line_size(&mut appearances.fonts, &face, &text, da.size, inner);
        let style = TextStyle::new(face, size, da.color);
        let layout = lay_out(
            &mut appearances.fonts,
            &Paragraph::lines(&text, &style, field.align()),
            Some(inner.width()),
        );
        canvas.save();
        canvas.clip(inner);
        let top = inner.y0.midpoint(inner.y1) + layout.height / 2.0;
        layout.draw(&mut canvas, &mut appearances.fonts, edit, inner.x0, top);
        canvas.restore();
    }
    canvas.raw("EMC");
    canvas
}

fn draw_list_box(
    appearances: &mut Appearances,
    edit: &mut Edit,
    field: &Field,
    bbox: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
) -> Canvas {
    let mut canvas = Canvas::new();
    let (place, bw, bh) = turned(bbox, mk.rotation as f32);
    let box_rect = Rect::new(0.0, 0.0, bw, bh);
    canvas.concat(place);
    draw_chrome(&mut canvas, box_rect, border, mk, false);

    let inner = inner_box(box_rect, border);
    if inner.is_empty() {
        return canvas;
    }
    let options = field.options();
    let selected = field.selected_indices();
    let top_index = field.top_index();
    let da = field.default_appearance();
    let file = edit.file().clone();
    let form_res = form_resources(&file);
    let face = appearances.fonts.named(&file, &da.font, &[&form_res]);
    let size = if da.size > 0.0 {
        da.size
    } else {
        10.0_f32.min((inner.height() * 0.7).max(MIN_AUTO_FONT))
    };
    let row_height = (size * 1.25).max(1.0);
    let align = field.align();
    let highlight_bg = Color::Rgb([0.60, 0.76, 0.96]);

    canvas.raw("/Tx BMC");
    canvas.save();
    canvas.clip(inner);
    let mut y = inner.y1;
    for (index, option) in options.iter().enumerate().skip(top_index) {
        if y <= inner.y0 {
            break;
        }
        let row_rect = Rect::new(inner.x0, y - row_height, inner.x1, y);
        let is_selected = selected.contains(&index);
        let text_color = if is_selected {
            canvas.fill_color(highlight_bg);
            canvas.rect(row_rect);
            canvas.paint(Paint::Fill);
            highlight_bg.contrast()
        } else {
            da.color
        };
        let style = TextStyle::new(face.clone(), size, text_color);
        let layout = lay_out(
            &mut appearances.fonts,
            &Paragraph::lines(&option.label, &style, align),
            Some(row_rect.width()),
        );
        let text_top = row_rect.y0.midpoint(row_rect.y1) + layout.height / 2.0;
        layout.draw(
            &mut canvas,
            &mut appearances.fonts,
            edit,
            row_rect.x0,
            text_top,
        );
        y -= row_height;
    }
    canvas.restore();
    canvas.raw("EMC");
    canvas
}

/// Draws widget background and border (Solid, Dashed, Beveled, Inset, Underline).
fn draw_chrome(
    canvas: &mut Canvas,
    box_rect: Rect,
    border: &Border,
    mk: &AppearanceCharacteristics,
    pushed: bool,
) {
    let bg = mk
        .background_color
        .map(|color| if pushed { color.shaded(-0.15) } else { color });
    if let Some(bg) = bg.filter(|color| !color.is_transparent()) {
        canvas.fill_color(bg);
        canvas.rect(box_rect);
        canvas.paint(Paint::Fill);
    }
    let Some(bc) = mk.border_color.filter(|color| !color.is_transparent()) else {
        return;
    };
    let w = border
        .width
        .min(box_rect.width() / 2.0)
        .min(box_rect.height() / 2.0);
    if w <= 0.0 {
        return;
    }
    match border.style {
        BorderStyle::Underline => {
            canvas.stroke_color(bc);
            canvas.op(&[w], "w");
            canvas.path(&polyline(&[
                Point::new(box_rect.x0, box_rect.y0 + w / 2.0),
                Point::new(box_rect.x1, box_rect.y0 + w / 2.0),
            ]));
            canvas.paint(Paint::Stroke);
        }
        BorderStyle::Beveled | BorderStyle::Inset => {
            // Outer solid frame.
            canvas.stroke_color(bc);
            canvas.op(&[w], "w");
            canvas.rect(box_rect.inset(w / 2.0, w / 2.0));
            canvas.paint(Paint::Stroke);
            // Inner 3D highlight & shadow bevel.
            let inner = box_rect.inset(w, w);
            if inner.width() > 2.0 * w && inner.height() > 2.0 * w {
                let raised = (border.style == BorderStyle::Beveled) ^ pushed;
                let base = bg.unwrap_or(Color::Gray(0.85));
                let light = base.shaded(0.5);
                let dark = base.shaded(-0.45);
                let (top_left, bottom_right) = if raised { (light, dark) } else { (dark, light) };
                let p = Point::new;
                let inner2 = inner.inset(w, w);
                let mut tl = polyline(&[
                    p(inner.x0, inner.y0),
                    p(inner.x0, inner.y1),
                    p(inner.x1, inner.y1),
                    p(inner2.x1, inner2.y1),
                    p(inner2.x0, inner2.y1),
                    p(inner2.x0, inner2.y0),
                ]);
                tl.close();
                canvas.fill_color(top_left);
                canvas.path(&tl);
                canvas.paint(Paint::Fill);

                let mut br = polyline(&[
                    p(inner.x0, inner.y0),
                    p(inner.x1, inner.y0),
                    p(inner.x1, inner.y1),
                    p(inner2.x1, inner2.y1),
                    p(inner2.x1, inner2.y0),
                    p(inner2.x0, inner2.y0),
                ]);
                br.close();
                canvas.fill_color(bottom_right);
                canvas.path(&br);
                canvas.paint(Paint::Fill);
            }
        }
        BorderStyle::Solid | BorderStyle::Dashed => {
            canvas.stroke_color(bc);
            canvas.line_style(border);
            canvas.rect(box_rect.inset(w / 2.0, w / 2.0));
            canvas.paint(Paint::Stroke);
        }
    }
}

/// Inner content area of a widget after border and padding.
pub(in crate::interactive) fn inner_box(box_rect: Rect, border: &Border) -> Rect {
    let extra = match border.style {
        BorderStyle::Beveled | BorderStyle::Inset => border.width * 2.0,
        _ => border.width,
    };
    let margin = extra + PADDING;
    let dx = margin.min(box_rect.width() / 2.0).max(0.0);
    let dy = margin.min(box_rect.height() / 2.0).max(0.0);
    box_rect.inset(dx, dy)
}

/// Computes an automatic font size for a single-line widget when `declared <= 0`.
fn auto_single_line_size(
    fonts: &mut Fonts,
    face: &Face,
    text: &str,
    declared: f32,
    area: Rect,
) -> f32 {
    if declared > 0.0 {
        return declared;
    }
    let max_by_height = (area.height() * 0.72).clamp(MIN_AUTO_FONT, MAX_AUTO_FONT);
    if text.is_empty() || area.width() <= 0.0 {
        return max_by_height;
    }
    let probe = TextStyle::new(face.clone(), max_by_height, Color::BLACK);
    let layout = lay_out(
        fonts,
        &Paragraph::lines(text, &probe, TextAlign::Left),
        None,
    );
    if layout.width <= area.width() || layout.width <= 0.0 {
        return max_by_height;
    }
    (max_by_height * (area.width() / layout.width)).clamp(MIN_AUTO_FONT, max_by_height)
}

/// On-demand appearance generator implementing [`AppearanceBuilder`] for [`crate::PdfDocument`].
///
/// Generates appearances for annotations that lack an `/AP /N` stream and for form widgets when
/// `/AcroForm /NeedAppearances` is `true`, without mutating the underlying [`File`].
#[derive(Debug, Clone, Default)]
pub struct InteractiveAppearances {
    options: LoaderOptions,
}

impl InteractiveAppearances {
    /// Creates an on-demand appearance builder using `options` to locate fonts.
    #[must_use]
    pub const fn new(options: LoaderOptions) -> Self {
        Self { options }
    }
}

impl AppearanceBuilder for InteractiveAppearances {
    fn build(&self, request: &AppearanceRequest<'_>) -> Option<Arc<Stream>> {
        let subtype = read::name(request.file, request.annotation, "Subtype")?;
        let is_widget = subtype == "Widget";
        if is_widget
            && request.existing.is_some()
            && let Some(state) = read::name_text(request.file, request.annotation, "AS")
            && has_valid_toggle_ap(request.file, request.annotation, &state)
        {
            return None;
        }
        let need_rebuild =
            request.existing.is_none() || (is_widget && form_need_appearances(request.file));
        if !need_rebuild {
            return None;
        }
        let kind = AnnotationKind::from_name(&subtype.to_text())?;
        // Only build for types whose appearance derives from their dictionary.
        let can_build = is_widget
            || kind == AnnotationKind::Watermark
            || (kind.is_markup() && kind != AnnotationKind::Projection);
        if !can_build {
            return None;
        }

        let mut edit = Edit::new(request.file);
        let mut appearances = Appearances::new(self.options.clone());
        let id = match request.id {
            Some(id) => id,
            None => edit.add(request.annotation.clone()),
        };
        if appearances.update(&mut edit, id).is_err() {
            return None;
        }
        if appearances.finish(&mut edit).is_err() {
            return None;
        }
        let updated = edit.commit();
        let annot_obj = updated.object(id);
        let annot_dict = annot_obj.as_dict()?;
        let ap = read::dict(&updated, annot_dict, "AP");
        let stream = match updated.get(&ap, "N") {
            Object::Stream(stream) => stream,
            Object::Dict(states) => {
                let state = read::name(&updated, annot_dict, "AS")?;
                match updated.resolve(states.get_bytes(state.as_bytes())?) {
                    Object::Stream(stream) => stream,
                    _ => return None,
                }
            }
            _ => return None,
        };
        // Inline any objects that were freshly created during `edit` so `request.file` can resolve
        // every font, transparency group, and image referenced by the returned stream.
        let inlined_dict = inline_dict(request.file, &updated, &stream.dict, 0);
        Some(Arc::new(Stream {
            dict: inlined_dict,
            data: stream.data.clone(),
        }))
    }
}

/// Replaces references to objects not present in `original` with their resolved inline values from
/// `updated`, so the resulting object tree is self-contained with respect to `original`.
fn inline_object(original: &File, updated: &File, object: &Object, depth: usize) -> Object {
    if depth >= MAX_INLINE_DEPTH {
        return Object::Null;
    }
    match object {
        Object::Reference(id) => {
            if !original.object(*id).is_null() {
                return Object::Reference(*id);
            }
            let target = updated.object(*id);
            inline_object(original, updated, &target, depth + 1)
        }
        Object::Array(items) => items
            .iter()
            .map(|item| inline_object(original, updated, item, depth + 1))
            .collect::<Vec<_>>()
            .into(),
        Object::Dict(dict) => inline_dict(original, updated, dict, depth + 1).into(),
        Object::Stream(stream) => Stream {
            dict: inline_dict(original, updated, &stream.dict, depth + 1),
            data: stream.data.clone(),
        }
        .into(),
        other => other.clone(),
    }
}

fn inline_dict(original: &File, updated: &File, dict: &Dict, depth: usize) -> Dict {
    let mut out = Dict::new();
    for (key, value) in dict.iter() {
        out.insert(
            key.clone(),
            inline_object(original, updated, value, depth + 1),
        );
    }
    out
}
