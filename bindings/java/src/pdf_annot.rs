//! Comprehensive JNI entry points for `PDFAnnotation` and `PDFWidget` properties, appearance
//! regeneration, geometric transforms, redaction application, interactive events, form values,
//! text-widget layout inspection, and field-level digital signatures.

use std::sync::{Arc, Mutex};

use jni::EnvUnowned;
use jni::objects::{JByteArray, JClass, JFloatArray, JIntArray, JString};
use jni::sys::{jboolean, jfloat, jint, jlong};
use rupdf_core::{CancelToken, Matrix, Point, Quad, Rect};
use rupdf_display::{BlendMode, Device, DisplayList, Event, FillRule};
use rupdf_pdf::interactive::{
    AnnotActionKind, Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances,
    BorderEffect, BorderStyle, Color, DefaultAppearance, FieldKind, FieldValue, Form, FormEdit,
    LineEnding, OverlayFill, PopupState, RefusingFormHost, ScriptConfig, ScriptEngine, ScriptMode,
    TextAlign, WritePolicy, delete_annotation, make_editable, set_popup,
};
use rupdf_pdf::protect::{
    ChainEnd, RedactOptions, RedactOverlay, RedactionArea, SignOptions, SignatureCheck,
    VerifyOptions, clear_signature, redact, sign_document, verify_signature,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, FileSpec, ObjRef, Object as PdfObject, PdfDate, PdfString,
};
use serde::Serialize;

use crate::convert::{
    matrix_from_coords, new_byte_array, quad_from_slice, quad_to_array, read_bytes, read_floats,
    read_ints, read_opt_string, read_string, rect_from_coords, rect_to_array, to_json_jstring,
};
use crate::error::{BindingResult, JniBindingError, ThrowRuPdfException};
use crate::handles::{HandleEntry, PdfAnnotationHandle, global_handles};
use crate::pdf::{commit_pdf_file, insert_pdf_object, load_annotation, pdf_file_of};

/// Returns all `PDFAnnotation` and `PDFWidget` properties as a comprehensive JSON snapshot.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotFullJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct AnnotFullDto {
        subtype: String,
        obj_num: u32,
        page_index: usize,
        rect: [f32; 4],
        bounds: [f32; 4],
        contents: String,
        author: Option<String>,
        subject: Option<String>,
        name: Option<String>,
        mod_date: Option<String>,
        creation_date: Option<String>,
        flags: u32,
        opacity: f32,
        blend_mode: String,
        has_color: bool,
        color: Vec<f32>,
        has_interior_color: bool,
        interior_color: Vec<f32>,
        border_width: f32,
        border_style: String,
        border_effect: String,
        border_effect_intensity: f32,
        dash_pattern: Vec<f32>,
        has_line: bool,
        line: [f32; 4],
        has_line_endings: bool,
        line_endings: [String; 2],
        has_vertices: bool,
        vertices: Vec<f32>,
        has_quad_points: bool,
        quad_points: Vec<[f32; 8]>,
        has_ink_list: bool,
        ink_list: Vec<Vec<f32>>,
        has_icon: bool,
        icon: Option<String>,
        has_open: bool,
        is_open: bool,
        has_popup: bool,
        popup_obj_num: u32,
        quadding: i32,
        default_appearance: String,
        language: Option<String>,
        link_uri: Option<String>,
        link_page: i32,
        filespec_name: Option<String>,
        overlay_text: Option<String>,
        overlay_repeat: bool,
        is_widget: bool,
        field_type: i32,
        field_type_name: Option<String>,
        field_flags: u32,
        field_name: Option<String>,
        field_label: Option<String>,
        field_value: Option<String>,
        max_len: i32,
        options: Vec<String>,
        export_values: Vec<String>,
        is_read_only: bool,
        is_comb: bool,
        is_multiline: bool,
        is_password: bool,
        is_signed: bool,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let (file, annot) = load_annotation(annot_handle)?;
            let kind = annot.kind();
            let dict = annot.dict();
            let rect = annot.rect();
            let border = annot.border();
            let (border_effect, border_effect_intensity) = match border.effect {
                BorderEffect::None => ("None".to_owned(), 0.0),
                BorderEffect::Cloudy(i) => ("Cloudy".to_owned(), i),
            };
            let color_opt = annot.color();
            let ic_opt = annot.interior_color();
            let line_opt = annot.line();
            let has_line = line_opt.is_some() || matches!(kind, Some(AnnotationKind::Line));
            let line_arr = line_opt.map_or([0.0; 4], |(p0, p1)| [p0.x, p0.y, p1.x, p1.y]);
            let (le_start, le_end) = annot.line_endings();
            let has_line_endings = dict.contains_key("LE")
                || matches!(
                    kind,
                    Some(
                        AnnotationKind::Line | AnnotationKind::PolyLine | AnnotationKind::FreeText
                    )
                );
            let verts = annot.vertices();
            let has_vertices = !verts.is_empty()
                || matches!(
                    kind,
                    Some(AnnotationKind::Polygon | AnnotationKind::PolyLine)
                );
            let vertices_flat: Vec<f32> = verts.into_iter().flat_map(|p| [p.x, p.y]).collect();
            let quads = annot.quads();
            let has_quad_points = !quads.is_empty()
                || matches!(
                    kind,
                    Some(
                        AnnotationKind::Highlight
                            | AnnotationKind::Underline
                            | AnnotationKind::StrikeOut
                            | AnnotationKind::Squiggly
                            | AnnotationKind::Link
                            | AnnotationKind::Redact
                    )
                );
            let quad_points: Vec<[f32; 8]> = quads.into_iter().map(quad_to_array).collect();
            let ink_strokes = annot.ink();
            let has_ink_list = !ink_strokes.is_empty() || kind == Some(AnnotationKind::Ink);
            let ink_list: Vec<Vec<f32>> = ink_strokes
                .into_iter()
                .map(|s| s.into_iter().flat_map(|p| [p.x, p.y]).collect())
                .collect();
            let has_icon = dict.contains_key("Name")
                || matches!(
                    kind,
                    Some(
                        AnnotationKind::Text
                            | AnnotationKind::FileAttachment
                            | AnnotationKind::Sound
                            | AnnotationKind::Stamp
                    )
                );
            let has_open = dict.contains_key("Open")
                || matches!(kind, Some(AnnotationKind::Text | AnnotationKind::Popup));
            let popup_ref = annot.popup();
            let quadding = match annot.align() {
                TextAlign::Left | TextAlign::Justify => 0,
                TextAlign::Center => 1,
                TextAlign::Right => 2,
            };
            let (link_uri, link_page) = extract_annot_link(&file, dict);
            let filespec_name = annot.attachment().map(|fs| fs.name);

            let is_widget = kind == Some(AnnotationKind::Widget);
            let mut field_type = 0_i32;
            let mut field_type_name = None;
            let mut field_flags = 0_u32;
            let mut field_name = None;
            let mut field_label = None;
            let mut field_value = None;
            let mut max_len = 0_i32;
            let mut options = Vec::new();
            let mut export_values = Vec::new();
            let mut is_read_only = false;
            let mut is_comb = false;
            let mut is_multiline = false;
            let mut is_password = false;
            let mut is_signed = false;

            if is_widget {
                let form = Form::new(&file);
                let found = annot
                    .id()
                    .and_then(|id| form.find_by_id(id))
                    .or_else(|| annot.author().as_deref().and_then(|t| form.find(t)));
                if let Some(f) = found {
                    field_type = match f.kind() {
                        Some(FieldKind::PushButton) => 1,
                        Some(FieldKind::CheckBox) => 2,
                        Some(FieldKind::ComboBox) => 3,
                        Some(FieldKind::ListBox) => 4,
                        Some(FieldKind::RadioGroup) => 5,
                        Some(FieldKind::Signature) => 6,
                        Some(FieldKind::Text) => 7,
                        None => 0,
                    };
                    field_type_name = f.kind().map(|k| k.js_name().to_owned());
                    field_flags = f.flags().bits();
                    field_name = Some(f.full_name().to_owned());
                    field_label = f
                        .alternate_name()
                        .or_else(|| Some(f.partial_name().to_owned()));
                    field_value = Some(f.value().to_plain_string());
                    max_len = f.max_len().and_then(|m| i32::try_from(m).ok()).unwrap_or(0);
                    for opt in f.options() {
                        options.push(opt.label);
                        export_values.push(opt.export);
                    }
                    if export_values.is_empty() {
                        export_values = f.export_values();
                    }
                    is_read_only = f.is_read_only();
                    is_comb = f.is_comb();
                    is_multiline = f.is_multiline();
                    is_password = f.is_password();
                    is_signed = f.is_signed();
                }
            }

            let dto = AnnotFullDto {
                subtype: annot.subtype().to_text().into_owned(),
                obj_num: annot.id().map_or(0, |r| r.number),
                page_index: annot.page(),
                rect: rect_to_array(rect),
                bounds: rect_to_array(rect),
                contents: annot.contents(),
                author: annot.author(),
                subject: annot.subject(),
                name: annot.name(),
                mod_date: annot
                    .modified()
                    .map(|d| d.to_string())
                    .or_else(|| dict_string(&file, dict, "M")),
                creation_date: annot
                    .created()
                    .map(|d| d.to_string())
                    .or_else(|| dict_string(&file, dict, "CreationDate")),
                flags: annot.flags().bits(),
                opacity: annot.opacity(),
                blend_mode: annot
                    .blend_mode()
                    .map_or_else(|| "Normal".to_owned(), |bm| bm.name().to_owned()),
                has_color: color_opt.is_some_and(|c| !c.is_transparent()),
                color: color_opt.map_or_else(Vec::new, |c| c.components().to_vec()),
                has_interior_color: ic_opt.is_some_and(|c| !c.is_transparent()),
                interior_color: ic_opt.map_or_else(Vec::new, |c| c.components().to_vec()),
                border_width: border.width,
                border_style: border.style.name().to_owned(),
                border_effect,
                border_effect_intensity,
                dash_pattern: border.dash,
                has_line,
                line: line_arr,
                has_line_endings,
                line_endings: [le_start.name().to_owned(), le_end.name().to_owned()],
                has_vertices,
                vertices: vertices_flat,
                has_quad_points,
                quad_points,
                has_ink_list,
                ink_list,
                has_icon,
                icon: annot.icon(),
                has_open,
                is_open: annot.is_open(),
                has_popup: popup_ref.is_some(),
                popup_obj_num: popup_ref.map_or(0, |r| r.number),
                quadding,
                default_appearance: annot.default_appearance().to_string(),
                language: annot.language(),
                link_uri,
                link_page,
                filespec_name,
                overlay_text: annot.overlay_text(),
                overlay_repeat: annot.repeats_overlay(),
                is_widget,
                field_type,
                field_type_name,
                field_flags,
                field_name,
                field_label,
                field_value,
                max_len,
                options,
                export_values,
                is_read_only,
                is_comb,
                is_multiline,
                is_password,
                is_signed,
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns a related handle from an annotation (`0`=own `PDFObject`, `1`=popup `PDFAnnotation`, `2`=filespec `PDFObject`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotGetObject<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    target_kind: jint,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let info = global_handles()
                .pdf_annotation(annot_handle)?
                .lock()
                .expect("annotation lock poisoned")
                .clone();
            let (file, annot) = load_annotation(annot_handle)?;
            match target_kind {
                0 => Ok(insert_pdf_object(
                    Some(info.doc_handle),
                    annot.id(),
                    PdfObject::from(annot.dict().clone()),
                )),
                1 => {
                    let Some(popup_id) = annot.popup() else {
                        return Ok(0);
                    };
                    let Ok(popup_annot) = Annotation::find(&file, popup_id) else {
                        return Ok(0);
                    };
                    Ok(
                        global_handles().insert(HandleEntry::PdfAnnotation(Arc::new(Mutex::new(
                            PdfAnnotationHandle {
                                doc_handle: info.doc_handle,
                                page_index: popup_annot.page(),
                                annot_index: popup_annot.index(),
                                obj_ref: Some(popup_id),
                            },
                        )))),
                    )
                }
                2 => {
                    let Some(fs_obj) = annot.dict().get("FS").cloned() else {
                        return Ok(0);
                    };
                    let obj_ref = fs_obj.as_reference();
                    let resolved = file.resolve(&fs_obj);
                    Ok(insert_pdf_object(Some(info.doc_handle), obj_ref, resolved))
                }
                _ => Ok(0),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Sets a string property on a `PDFAnnotation` (`0`=contents, `1`=author, `2`=modDate, `3`=creationDate, `4`=blendMode, `5`=borderStyle, `6`=borderEffect, `7`=icon, `8`=defaultAppearance, `9`=language, `10`=overlayText, `11`=subject, `12`=name).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotSetStringProp<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    prop: jint,
    val: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let text_opt = read_opt_string(env, &val)?;
            let text = text_opt.as_deref().unwrap_or("");
            edit_annotation(annot_handle, "update annotation property", |ae| {
                match prop {
                    0 => {
                        ae.set_contents(text);
                    }
                    1 => {
                        ae.set_author(text);
                    }
                    2 => {
                        if let Some(d) = PdfDate::parse(text) {
                            ae.set_modified(&d);
                        } else {
                            let val_obj =
                                (!text.is_empty()).then(|| PdfString::from_text(text).into());
                            ae.set_entry("M", val_obj);
                        }
                    }
                    3 => {
                        if let Some(d) = PdfDate::parse(text) {
                            ae.set_created(&d);
                        } else {
                            let val_obj =
                                (!text.is_empty()).then(|| PdfString::from_text(text).into());
                            ae.set_entry("CreationDate", val_obj);
                        }
                    }
                    4 => {
                        let bm = if text.is_empty() {
                            None
                        } else {
                            BlendMode::from_name(text)
                        };
                        ae.set_blend_mode(bm);
                    }
                    5 => {
                        let mut b = ae.current().border();
                        b.style = parse_border_style(text);
                        ae.set_border(&b);
                    }
                    6 => {
                        let mut b = ae.current().border();
                        b.effect = if text.eq_ignore_ascii_case("cloudy") || text == "C" {
                            let intensity = match b.effect {
                                BorderEffect::Cloudy(i) if i > 0.0 => i,
                                _ => 1.0,
                            };
                            BorderEffect::Cloudy(intensity)
                        } else {
                            BorderEffect::None
                        };
                        ae.set_border(&b);
                    }
                    7 => {
                        ae.set_icon(text);
                    }
                    8 => {
                        let da = DefaultAppearance::parse(text.as_bytes());
                        ae.set_default_appearance(&da);
                    }
                    9 => {
                        ae.set_language(text);
                    }
                    10 => {
                        let fill = if ae.current().repeats_overlay() {
                            OverlayFill::Repeated
                        } else {
                            OverlayFill::Once
                        };
                        let ov = (!text.is_empty()).then_some(text);
                        ae.set_overlay(ov, fill);
                    }
                    11 => {
                        ae.set_subject(text);
                    }
                    12 => {
                        ae.set_name(text);
                    }
                    _ => {
                        return Err(JniBindingError::InvalidArgument(format!(
                            "unknown annotation string property {prop}"
                        )));
                    }
                }
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sets a numeric/boolean property or clears an array property on a `PDFAnnotation`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotSetNumProp<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    prop: jint,
    int_val: jint,
    float_val: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            edit_annotation(annot_handle, "update annotation", |ae| {
                match prop {
                    0 => {
                        ae.set_flags(AnnotationFlags::from_bits(int_val as u32));
                    }
                    1 => {
                        ae.set_opacity(float_val);
                    }
                    2 => {
                        let mut b = ae.current().border();
                        b.width = float_val.max(0.0);
                        ae.set_border(&b);
                    }
                    3 => {
                        let mut b = ae.current().border();
                        b.effect = if float_val > 0.0 {
                            BorderEffect::Cloudy(float_val)
                        } else {
                            BorderEffect::None
                        };
                        ae.set_border(&b);
                    }
                    4 => {
                        ae.set_open(if int_val != 0 {
                            PopupState::Open
                        } else {
                            PopupState::Closed
                        });
                    }
                    5 => {
                        let align = match int_val {
                            1 => TextAlign::Center,
                            2 => TextAlign::Right,
                            _ => TextAlign::Left,
                        };
                        ae.set_align(align);
                    }
                    6 => {
                        let existing = ae.current().overlay_text();
                        let fill = if int_val != 0 {
                            OverlayFill::Repeated
                        } else {
                            OverlayFill::Once
                        };
                        ae.set_overlay(existing.as_deref(), fill);
                    }
                    7 => {
                        ae.set_interior_color(None);
                    }
                    8 => {
                        let mut b = ae.current().border();
                        b.dash.clear();
                        if b.style == BorderStyle::Dashed {
                            b.style = BorderStyle::Solid;
                        }
                        ae.set_border(&b);
                    }
                    9 => {
                        ae.set_vertices(&[]);
                    }
                    10 => {
                        ae.set_quads(&[]);
                    }
                    11 => {
                        ae.set_ink(&[]);
                    }
                    12 => {
                        ae.set_rotation(float_val);
                    }
                    _ => {
                        return Err(JniBindingError::InvalidArgument(format!(
                            "unknown annotation numeric property {prop}"
                        )));
                    }
                }
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sets a float-array geometric or color property on a `PDFAnnotation` (`0`=rect, `1`=color, `2`=interiorColor, `3`=dashPattern, `4`=line, `5`=vertices, `6`=quadPoints, `7`=popupRect, `8`=border).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotSetFloatsProp<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    prop: jint,
    values: JFloatArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let vals = if values.is_null() {
                Vec::new()
            } else {
                read_floats(env, &values, "values")?
            };
            if prop == 7 {
                if vals.len() < 4 {
                    return Err(JniBindingError::InvalidArgument(
                        "popup rect requires 4 floats".into(),
                    ));
                }
                let handle_arc = global_handles().pdf_annotation(annot_handle)?;
                let info = handle_arc.lock().expect("annotation lock poisoned").clone();
                let file = pdf_file_of(info.doc_handle)?;
                let mut edit = Edit::new(&file);
                let id = ensure_editable_id(&handle_arc, &info, &mut edit)?;
                let state = if Annotation::find(edit.file(), id)?.is_open() {
                    PopupState::Open
                } else {
                    PopupState::Closed
                };
                set_popup(
                    &mut edit,
                    id,
                    rect_from_coords(vals[0], vals[1], vals[2], vals[3]),
                    state,
                )?;
                return commit_pdf_file(info.doc_handle, edit.commit(), "set annotation popup");
            }
            edit_annotation(annot_handle, "update annotation geometry", |ae| {
                match prop {
                    0 => {
                        if vals.len() < 4 {
                            return Err(JniBindingError::InvalidArgument(
                                "rect requires 4 floats".into(),
                            ));
                        }
                        ae.set_rect(rect_from_coords(vals[0], vals[1], vals[2], vals[3]));
                    }
                    1 => {
                        let color = if vals.is_empty() {
                            None
                        } else {
                            Some(Color::from_components(&vals).ok_or_else(|| {
                                JniBindingError::InvalidArgument(
                                    "color must have 0, 1, 3, or 4 components".into(),
                                )
                            })?)
                        };
                        ae.set_color(color);
                    }
                    2 => {
                        let color = if vals.is_empty() {
                            None
                        } else {
                            Some(Color::from_components(&vals).ok_or_else(|| {
                                JniBindingError::InvalidArgument(
                                    "interior color must have 0, 1, 3, or 4 components".into(),
                                )
                            })?)
                        };
                        ae.set_interior_color(color);
                    }
                    3 => {
                        let mut b = ae.current().border();
                        b.dash = vals;
                        if !b.dash.is_empty() {
                            b.style = BorderStyle::Dashed;
                        }
                        ae.set_border(&b);
                    }
                    4 => {
                        if vals.len() < 4 {
                            return Err(JniBindingError::InvalidArgument(
                                "line requires 4 floats".into(),
                            ));
                        }
                        ae.set_line(Point::new(vals[0], vals[1]), Point::new(vals[2], vals[3]));
                    }
                    5 => {
                        let pts: Vec<Point> = vals
                            .chunks_exact(2)
                            .map(|c| Point::new(c[0], c[1]))
                            .collect();
                        ae.set_vertices(&pts);
                    }
                    6 => {
                        let quads: Vec<Quad> = vals
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(quad_from_slice)
                            .collect();
                        ae.set_quads(&quads);
                    }
                    8 => {
                        let mut b = ae.current().border();
                        if let Some(&w) = vals.first() {
                            b.width = w.max(0.0);
                        }
                        if vals.len() > 1 {
                            b.dash = vals[1..].to_vec();
                            b.style = BorderStyle::Dashed;
                        }
                        ae.set_border(&b);
                    }
                    _ => {
                        return Err(JniBindingError::InvalidArgument(format!(
                            "unknown annotation float-array property {prop}"
                        )));
                    }
                }
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sets the multi-stroke `/InkList` of an `/Ink` annotation from `stroke_point_counts` and packed `[x, y, ...]` `coords`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotSetInkList<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    stroke_point_counts: JIntArray<'local>,
    coords: JFloatArray<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let counts = read_ints(env, &stroke_point_counts, "strokePointCounts")?;
            let flat = read_floats(env, &coords, "coords")?;
            let mut strokes = Vec::with_capacity(counts.len());
            let mut cursor = 0_usize;
            for count in counts {
                let n = usize::try_from(count.max(0)).unwrap_or(0);
                let mut pts = Vec::with_capacity(n);
                for _ in 0..n {
                    if let (Some(&x), Some(&y)) = (flat.get(cursor), flat.get(cursor + 1)) {
                        pts.push(Point::new(x, y));
                    }
                    cursor += 2;
                }
                strokes.push(pts);
            }
            edit_annotation(annot_handle, "set ink list", |ae| {
                ae.set_ink(&strokes);
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sets the start and end `/LE` line-ending styles on a `PDFAnnotation`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotSetLineEndings<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    start_style: JString<'local>,
    end_style: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let s = read_opt_string(env, &start_style)?;
            let e = read_opt_string(env, &end_style)?;
            let start = parse_line_ending(s.as_deref().unwrap_or("None"));
            let end = parse_line_ending(e.as_deref().unwrap_or("None"));
            edit_annotation(annot_handle, "set line endings", |ae| {
                ae.set_line_endings(start, end);
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Sets a `/Link` annotation's URI (`page_index < 0`) or internal page destination (`page_index >= 0`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotSetLinkDest<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    uri: JString<'local>,
    page_index: jint,
    x: jfloat,
    y: jfloat,
    zoom: jfloat,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let uri_opt = read_opt_string(env, &uri)?;
            let handle_arc = global_handles().pdf_annotation(annot_handle)?;
            let info = handle_arc.lock().expect("annotation lock poisoned").clone();
            let file = pdf_file_of(info.doc_handle)?;
            let dest_page_ref = if page_index >= 0 {
                file.page(page_index as usize)?.id()
            } else {
                None
            };
            edit_annotation(annot_handle, "set link destination", |ae| {
                if let Some(pref) = dest_page_ref {
                    let x_obj = if x.is_finite() {
                        PdfObject::from(f64::from(x))
                    } else {
                        PdfObject::Null
                    };
                    let y_obj = if y.is_finite() {
                        PdfObject::from(f64::from(y))
                    } else {
                        PdfObject::Null
                    };
                    let z_obj = if zoom.is_finite() && zoom > 0.0 {
                        PdfObject::from(f64::from(zoom))
                    } else {
                        PdfObject::Null
                    };
                    ae.set_entry("A", None);
                    ae.set_entry(
                        "Dest",
                        Some(
                            vec![
                                PdfObject::Reference(pref),
                                PdfObject::name("XYZ"),
                                x_obj,
                                y_obj,
                                z_obj,
                            ]
                            .into(),
                        ),
                    );
                } else if let Some(ref u) = uri_opt {
                    let mut act = Dict::new();
                    act.set("Type", PdfObject::name("Action"));
                    act.set("S", PdfObject::name("URI"));
                    act.set("URI", PdfString::from_text(u));
                    ae.set_entry("Dest", None);
                    ae.set_entry("A", Some(act.into()));
                } else {
                    ae.set_entry("Dest", None);
                    ae.set_entry("A", None);
                }
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Embeds an attached file payload onto a `/FileAttachment` annotation.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotSetFilespec<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    filename: JString<'local>,
    data: JByteArray<'local>,
    mime_type: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let name = read_string(env, &filename, "filename")?;
            let bytes = read_bytes(env, &data, "data")?;
            let mime = read_opt_string(env, &mime_type)?;
            let mut spec = FileSpec::default();
            spec.name = name;
            spec.mime_type = mime;
            edit_annotation(annot_handle, "set annotation filespec", |ae| {
                ae.set_attachment(&spec, &bytes);
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Extracts the embedded file bytes of a `/FileAttachment` annotation.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotExtractFilespec<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) -> JByteArray<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JByteArray<'local>> {
            let (file, annot) = load_annotation(annot_handle)?;
            let spec = annot.attachment().ok_or_else(|| {
                JniBindingError::InvalidArgument("annotation has no attached filespec".into())
            })?;
            let decoded = spec.data(&file).ok_or_else(|| {
                JniBindingError::InvalidArgument("attached filespec has no stream data".into())
            })?;
            new_byte_array(env, &decoded.data)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Transforms an annotation's geometry (`Rect`, `L`, `Vertices`, `QuadPoints`, `InkList`) by matrix `(a..f)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotTransform<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    a: jfloat,
    b: jfloat,
    c: jfloat,
    d: jfloat,
    e: jfloat,
    f: jfloat,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let m = matrix_from_coords(a, b, c, d, e, f);
            edit_annotation(annot_handle, "transform annotation", |ae| {
                let cur = ae.current();
                let new_rect = m.transform_rect(cur.rect());
                let line = cur
                    .line()
                    .map(|(p0, p1)| (m.transform_point(p0), m.transform_point(p1)));
                let verts: Vec<Point> = cur
                    .vertices()
                    .into_iter()
                    .map(|p| m.transform_point(p))
                    .collect();
                let quads: Vec<Quad> = cur
                    .quads()
                    .into_iter()
                    .map(|q| Quad {
                        ul: m.transform_point(q.ul),
                        ur: m.transform_point(q.ur),
                        ll: m.transform_point(q.ll),
                        lr: m.transform_point(q.lr),
                    })
                    .collect();
                let ink: Vec<Vec<Point>> = cur
                    .ink()
                    .into_iter()
                    .map(|s| s.into_iter().map(|p| m.transform_point(p)).collect())
                    .collect();
                ae.set_rect(new_rect);
                if let Some((p0, p1)) = line {
                    ae.set_line(p0, p1);
                }
                if !verts.is_empty() {
                    ae.set_vertices(&verts);
                }
                if !quads.is_empty() {
                    ae.set_quads(&quads);
                }
                if !ink.is_empty() {
                    ae.set_ink(&ink);
                }
                Ok(())
            })
        })
        .resolve::<ThrowRuPdfException>();
}

/// Triggers an interactive annotation/widget event (`0`=Enter, `1`=Exit, `2`=Down, `3`=Up, `4`=Focus, `5`=Blur).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotTriggerEvent<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    event_code: jint,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let action = match event_code {
                0 => AnnotActionKind::MouseEnter,
                1 => AnnotActionKind::MouseExit,
                2 => AnnotActionKind::MouseDown,
                3 => AnnotActionKind::MouseUp,
                4 => AnnotActionKind::Focus,
                5 => AnnotActionKind::Blur,
                _ => {
                    return Err(JniBindingError::InvalidArgument(format!(
                        "unknown annotation event code {event_code}"
                    )));
                }
            };
            let handle_arc = global_handles().pdf_annotation(annot_handle)?;
            let info = handle_arc.lock().expect("annotation lock poisoned").clone();
            let doc_arc = global_handles().document(info.doc_handle)?;
            let (file, js_enabled) = {
                let guard = doc_arc.lock().expect("document lock poisoned");
                let f = guard
                    .document
                    .pdf_file()
                    .cloned()
                    .ok_or(rupdf::Error::NotPdf)?;
                (f, guard.js_enabled)
            };
            let mut edit = Edit::new(&file);
            let id = ensure_editable_id(&handle_arc, &info, &mut edit)?;
            let base = edit.commit();
            let mut config = ScriptConfig::default();
            config.mode = if js_enabled {
                ScriptMode::Enabled
            } else {
                ScriptMode::Disabled
            };
            let mut engine = ScriptEngine::new(
                &base,
                Appearances::new(LoaderOptions::default()),
                config,
                RefusingFormHost,
            )?;
            let effects = engine.run_annot_action(id, action)?;
            let updated = engine.commit()?;
            let changed = updated.is_changed() || !effects.is_empty();
            if updated.is_changed() {
                commit_pdf_file(info.doc_handle, updated, "annotation event")?;
            }
            Ok(changed)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Applies this single `/Redact` annotation (redacting its region on its page and deleting the annotation).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotApplyRedaction<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    black_box: jboolean,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let handle_arc = global_handles().pdf_annotation(annot_handle)?;
            let info = handle_arc.lock().expect("annotation lock poisoned").clone();
            let (file, annot) = load_annotation(annot_handle)?;
            let doc_arc = global_handles().document(info.doc_handle)?;
            let pdf_doc = doc_arc
                .lock()
                .expect("document lock poisoned")
                .document
                .as_pdf()
                .cloned()
                .ok_or(rupdf::Error::NotPdf)?;
            let page = file.page(annot.page())?;
            let to_page = page.geometry(&file).to_page();
            let quads = annot.quads();
            let mut area = if !quads.is_empty() {
                let mapped: Vec<Quad> = quads
                    .into_iter()
                    .map(|q| Quad {
                        ul: to_page.transform_point(q.ul),
                        ur: to_page.transform_point(q.ur),
                        ll: to_page.transform_point(q.ll),
                        lr: to_page.transform_point(q.lr),
                    })
                    .collect();
                RedactionArea::quads(annot.page(), mapped)
            } else {
                RedactionArea::rect(annot.page(), to_page.transform_rect(annot.rect()))
            };
            if let Some(ov_text) = annot.overlay_text() {
                let fill = annot
                    .interior_color()
                    .and_then(Color::to_rgb)
                    .unwrap_or([0.0, 0.0, 0.0]);
                let text_col = annot
                    .default_appearance()
                    .color
                    .to_rgb()
                    .unwrap_or([1.0, 1.0, 1.0]);
                let mut ov = RedactOverlay::with_text(fill, ov_text, text_col);
                ov.repeat = annot.repeats_overlay();
                ov.align = annot.align();
                area = area.with_overlay(ov);
            }
            let mut opts = RedactOptions::default();
            opts.default_overlay = if black_box {
                Some(RedactOverlay::black())
            } else {
                None
            };
            // Delete this redact annotation first so its own appearance is not kept.
            let mut pre_edit = Edit::new(&file);
            let id = ensure_editable_id(&handle_arc, &info, &mut pre_edit)?;
            let _ = delete_annotation(&mut pre_edit, annot.page(), id);
            let cleaned = pre_edit.commit();
            let loader = pdf_doc.loader().with_file(cleaned.clone());
            let (updated, _) = redact(&cleaned, &loader, &[area], &opts, &CancelToken::new())?;
            commit_pdf_file(info.doc_handle, updated, "apply redaction")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Regenerates the appearance stream of a `PDFAnnotation` or `PDFWidget`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotUpdateAppearance<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) -> jboolean {
    unowned_env
        .with_env(|_env| -> BindingResult<jboolean> {
            let handle_arc = global_handles().pdf_annotation(annot_handle)?;
            let info = handle_arc.lock().expect("annotation lock poisoned").clone();
            let file = pdf_file_of(info.doc_handle)?;
            let mut edit = Edit::new(&file);
            let id = ensure_editable_id(&handle_arc, &info, &mut edit)?;
            let mut looks = Appearances::new(LoaderOptions::default());
            looks.update(&mut edit, id)?;
            looks.finish(&mut edit)?;
            let updated = edit.commit();
            let changed = updated.is_changed();
            if changed {
                commit_pdf_file(info.doc_handle, updated, "update annotation appearance")?;
            }
            Ok(changed)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Records an annotation's appearance clipped to its page bounds as a `DisplayList` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfAnnotToDisplayList<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let info = global_handles()
                .pdf_annotation(annot_handle)?
                .lock()
                .expect("annotation lock poisoned")
                .clone();
            let (file, annot) = load_annotation(annot_handle)?;
            let page_geom = file.page(annot.page())?.geometry(&file);
            let page_rect = page_geom.to_page().transform_rect(annot.rect());
            let local_bounds = Rect::new(
                0.0,
                0.0,
                page_rect.width().max(1.0),
                page_rect.height().max(1.0),
            );
            let doc = global_handles()
                .document(info.doc_handle)?
                .lock()
                .expect("document lock poisoned")
                .document
                .clone();
            let page = doc.page(annot.page())?;
            let full_list = page.display_list()?;
            let mut builder = DisplayList::builder(local_bounds);
            let mut clip_path = rupdf_core::Path::new();
            clip_path.rect(local_bounds);
            builder.push(Event::ClipPath {
                path: Arc::new(clip_path),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
            });
            let mut replay = rupdf_display::ReplayOptions::default();
            replay.transform = Matrix::translate(-page_rect.x0, -page_rect.y0);
            struct Rec<'a>(&'a mut rupdf_display::DisplayListBuilder);
            impl Device for Rec<'_> {
                fn event(&mut self, ev: &Event) -> Result<(), rupdf_display::DeviceError> {
                    self.0.push(ev.clone());
                    Ok(())
                }
            }
            full_list.replay(&mut Rec(&mut builder), &replay)?;
            builder.push(Event::PopClip);
            let list = Arc::new(builder.finish());
            Ok(global_handles().insert(HandleEntry::DisplayList(list)))
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Extended PDFWidget operations
// ---------------------------------------------------------------------------

/// Commits a text value to a `PDFWidget` (running Keystroke -> Validate -> Calculate -> Format when `JavaScript` is enabled).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetSetTextValue<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    value: JString<'local>,
) -> jboolean {
    unowned_env
        .with_env(|env| -> BindingResult<jboolean> {
            let val = read_opt_string(env, &value)?.unwrap_or_default();
            commit_widget_value(annot_handle, FieldValue::Text(val), None)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Selects a choice option on a combo box or list box `PDFWidget` by `index` (`>= 0`) or `value` (`index < 0`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetSetChoiceValue<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    value: JString<'local>,
    index: jint,
) -> jboolean {
    unowned_env
        .with_env(|env| -> BindingResult<jboolean> {
            if index >= 0 {
                let idx = usize::try_from(index).unwrap_or(0);
                return commit_widget_value(annot_handle, FieldValue::None, Some(idx));
            }
            let val = read_opt_string(env, &value)?.unwrap_or_default();
            commit_widget_value(annot_handle, FieldValue::Text(val), None)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Signs this specific signature `PDFWidget` with `signer_handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetSign<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    signer_handle: jlong,
    reason: JString<'local>,
    location: JString<'local>,
) -> jboolean {
    unowned_env
        .with_env(|env| -> BindingResult<jboolean> {
            let reason_opt = read_opt_string(env, &reason)?;
            let loc_opt = read_opt_string(env, &location)?;
            let info = global_handles()
                .pdf_annotation(annot_handle)?
                .lock()
                .expect("annotation lock poisoned")
                .clone();
            let signer = global_handles().pkcs7_signer(signer_handle)?;
            let (file, field_name) = resolve_widget_field_name(annot_handle)?;
            let mut opts = SignOptions::default();
            opts.field_name = Some(field_name);
            opts.reason = reason_opt;
            opts.location = loc_opt;
            let signed = sign_document(&file, signer.as_ref(), &opts)?;
            commit_pdf_file(info.doc_handle, signed, "sign widget")?;
            Ok(true)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Clears the digital signature on this specific signature `PDFWidget`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetClearSignature<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> BindingResult<()> {
            let info = global_handles()
                .pdf_annotation(annot_handle)?
                .lock()
                .expect("annotation lock poisoned")
                .clone();
            let (file, field_name) = resolve_widget_field_name(annot_handle)?;
            let cleared = clear_signature(&file, &field_name)?;
            commit_pdf_file(info.doc_handle, cleared, "clear widget signature")
        })
        .resolve::<ThrowRuPdfException>();
}

/// Verifies this specific signature `PDFWidget` and returns JSON diagnostics.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetVerifyJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
    verifier_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct WidgetVerifyDto {
        signed: bool,
        digest_matches: bool,
        signature_valid: bool,
        certificate_trusted: bool,
        has_later_changes: bool,
        allowed_by_locks: bool,
        signer_name: Option<String>,
        reason: Option<String>,
        location: Option<String>,
        warnings: Vec<String>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let (file, field_name) = resolve_widget_field_name(annot_handle)?;
            let opts = if verifier_handle > 0 {
                global_handles()
                    .pkcs7_verifier(verifier_handle)?
                    .lock()
                    .expect("verifier lock poisoned")
                    .clone()
            } else {
                VerifyOptions::default()
            };
            let dto = match verify_signature(&file, &field_name, &opts) {
                Ok(rep) => {
                    let sig_valid = rep.signature_check == SignatureCheck::Valid;
                    let cert_trusted = sig_valid
                        && rep.chain.as_ref().is_some_and(|ch| {
                            ch.problems.is_empty() && ch.end == ChainEnd::SuppliedRoot
                        });
                    WidgetVerifyDto {
                        signed: true,
                        digest_matches: rep.digest_matches,
                        signature_valid: sig_valid,
                        certificate_trusted: cert_trusted,
                        has_later_changes: rep.later_changes.has_changes,
                        allowed_by_locks: rep.later_changes.allowed_by_locks,
                        signer_name: rep.signer_name,
                        reason: rep.reason,
                        location: rep.location,
                        warnings: rep.warnings,
                    }
                }
                Err(err) => WidgetVerifyDto {
                    signed: false,
                    digest_matches: false,
                    signature_valid: false,
                    certificate_trusted: false,
                    has_later_changes: false,
                    allowed_by_locks: true,
                    signer_name: None,
                    reason: None,
                    location: None,
                    warnings: vec![err.to_string()],
                },
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Computes `PDFWidget.TextWidgetLayout` line and character positions as JSON.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_pdfWidgetLayoutJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    annot_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct CharDto {
        index: usize,
        ch: String,
        rect: [f32; 4],
    }
    #[derive(Serialize)]
    struct LineDto {
        index: usize,
        text: String,
        rect: [f32; 4],
        chars: Vec<CharDto>,
    }
    #[derive(Serialize)]
    struct LayoutDto {
        matrix: [f32; 6],
        inv_matrix: [f32; 6],
        lines: Vec<LineDto>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let (file, annot) = load_annotation(annot_handle)?;
            let rect = annot.rect();
            let bw = annot.border().width.max(0.0);
            let pad = (bw + 2.0)
                .min(rect.width() * 0.25)
                .min(rect.height() * 0.25);
            let inner = Rect::new(
                rect.x0 + pad,
                rect.y0 + pad,
                (rect.x1 - pad).max(rect.x0 + pad + 1.0),
                (rect.y1 - pad).max(rect.y0 + pad + 1.0),
            );
            let form = Form::new(&file);
            let field = annot.id().and_then(|id| form.find_by_id(id));
            let (raw_text, is_multiline, is_comb, max_len, font_size, align) =
                if let Some(ref f) = field {
                    let da = annot.default_appearance();
                    let sz = if da.size > 0.0 {
                        da.size
                    } else {
                        (inner.height() * 0.72).clamp(6.0, 24.0)
                    };
                    (
                        f.value().to_plain_string(),
                        f.is_multiline(),
                        f.is_comb(),
                        f.max_len().unwrap_or(0),
                        sz,
                        annot.align(),
                    )
                } else {
                    (annot.contents(), false, false, 0, 12.0_f32, annot.align())
                };

            let line_h = (font_size * 1.2).max(1.0);
            let raw_lines: Vec<&str> = if is_multiline {
                let split: Vec<&str> = raw_text.split('\n').collect();
                if split.is_empty() { vec![""] } else { split }
            } else {
                vec![raw_text.as_str()]
            };

            let mut lines = Vec::with_capacity(raw_lines.len());
            let mut global_idx = 0_usize;
            for (line_idx, line_str) in raw_lines.iter().enumerate() {
                let clean = line_str.strip_suffix('\r').unwrap_or(line_str);
                let chars_vec: Vec<char> = clean.chars().collect();
                let top_y = inner.y0 + (line_idx as f32) * line_h;
                let bot_y = (top_y + line_h).min(inner.y1.max(top_y + 1.0));
                let adv = if is_comb && max_len > 0 {
                    inner.width() / (max_len as f32)
                } else {
                    font_size * 0.55
                };
                let total_w = (chars_vec.len() as f32) * adv;
                let start_x = if is_comb && max_len > 0 {
                    inner.x0
                } else {
                    match align {
                        TextAlign::Center => inner.x0 + ((inner.width() - total_w) * 0.5).max(0.0),
                        TextAlign::Right => inner.x0 + (inner.width() - total_w).max(0.0),
                        TextAlign::Left | TextAlign::Justify => inner.x0,
                    }
                };
                let mut char_dtos = Vec::with_capacity(chars_vec.len());
                for (ci, &ch) in chars_vec.iter().enumerate() {
                    let cx0 = start_x + (ci as f32) * adv;
                    let cx1 = cx0 + adv;
                    char_dtos.push(CharDto {
                        index: global_idx,
                        ch: ch.to_string(),
                        rect: [cx0, top_y, cx1, bot_y],
                    });
                    global_idx += 1;
                }
                if line_idx + 1 < raw_lines.len() {
                    global_idx += 1;
                }
                lines.push(LineDto {
                    index: line_idx,
                    text: clean.to_owned(),
                    rect: [start_x, top_y, (start_x + total_w).max(start_x), bot_y],
                    chars: char_dtos,
                });
            }
            let m = Matrix::translate(rect.x0, rect.y0);
            let inv = Matrix::translate(-rect.x0, -rect.y0);
            let dto = LayoutDto {
                matrix: [m.a, m.b, m.c, m.d, m.e, m.f],
                inv_matrix: [inv.a, inv.b, inv.c, inv.d, inv.e, inv.f],
                lines,
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn ensure_editable_id(
    handle_arc: &Arc<Mutex<PdfAnnotationHandle>>,
    info: &PdfAnnotationHandle,
    edit: &mut Edit,
) -> BindingResult<ObjRef> {
    match info.obj_ref {
        Some(id) => Ok(id),
        None => {
            let created = make_editable(edit, info.page_index, info.annot_index)?;
            handle_arc.lock().expect("annotation lock poisoned").obj_ref = Some(created);
            Ok(created)
        }
    }
}

fn edit_annotation(
    annot_handle: jlong,
    op_name: &str,
    mutate: impl FnOnce(&mut AnnotationEdit<'_>) -> BindingResult<()>,
) -> BindingResult<()> {
    let handle_arc = global_handles().pdf_annotation(annot_handle)?;
    let info = handle_arc.lock().expect("annotation lock poisoned").clone();
    let file = pdf_file_of(info.doc_handle)?;
    let mut edit = Edit::new(&file);
    let id = ensure_editable_id(&handle_arc, &info, &mut edit)?;
    let mut looks = Appearances::new(LoaderOptions::default());
    {
        let mut ae = AnnotationEdit::new(&mut edit, id)?;
        mutate(&mut ae)?;
        ae.finish(&mut looks)?;
    }
    looks.finish(&mut edit)?;
    let updated = edit.commit();
    if updated.is_changed() {
        commit_pdf_file(info.doc_handle, updated, op_name)?;
    }
    Ok(())
}

fn commit_widget_value(
    annot_handle: jlong,
    proposed: FieldValue,
    option_index: Option<usize>,
) -> BindingResult<bool> {
    let handle_arc = global_handles().pdf_annotation(annot_handle)?;
    let info = handle_arc.lock().expect("annotation lock poisoned").clone();
    let doc_arc = global_handles().document(info.doc_handle)?;
    let (file, js_enabled) = {
        let guard = doc_arc.lock().expect("document lock poisoned");
        let f = guard
            .document
            .pdf_file()
            .cloned()
            .ok_or(rupdf::Error::NotPdf)?;
        (f, guard.js_enabled)
    };
    let mut edit = Edit::new(&file);
    let id = ensure_editable_id(&handle_arc, &info, &mut edit)?;
    if let Some(idx) = option_index {
        let mut looks = Appearances::new(LoaderOptions::default());
        FormEdit::new(&mut edit).set_selected_indices(
            id,
            &[idx],
            WritePolicy::EnforceReadOnly,
            &mut looks,
        )?;
        looks.finish(&mut edit)?;
        commit_pdf_file(info.doc_handle, edit.commit(), "set choice index")?;
        return Ok(true);
    }
    if js_enabled {
        let base = edit.commit();
        let mut config = ScriptConfig::default();
        config.mode = ScriptMode::Enabled;
        let mut engine = ScriptEngine::new(
            &base,
            Appearances::new(LoaderOptions::default()),
            config,
            RefusingFormHost,
        )?;
        let outcome = engine.commit_field_value(id, &proposed, WritePolicy::EnforceReadOnly)?;
        if outcome.accepted {
            let updated = engine.commit()?;
            commit_pdf_file(info.doc_handle, updated, "set widget value")?;
        }
        return Ok(outcome.accepted);
    }
    let mut looks = Appearances::new(LoaderOptions::default());
    FormEdit::new(&mut edit).set_value(id, &proposed, WritePolicy::EnforceReadOnly, &mut looks)?;
    looks.finish(&mut edit)?;
    commit_pdf_file(info.doc_handle, edit.commit(), "set widget value")?;
    Ok(true)
}

fn resolve_widget_field_name(annot_handle: jlong) -> BindingResult<(PdfFile, String)> {
    let (file, annot) = load_annotation(annot_handle)?;
    let form = Form::new(&file);
    let field = annot
        .id()
        .and_then(|id| form.find_by_id(id))
        .or_else(|| annot.author().as_deref().and_then(|t| form.find(t)))
        .ok_or_else(|| {
            JniBindingError::InvalidArgument("widget does not belong to a form field".into())
        })?;
    Ok((file, field.full_name().to_owned()))
}

fn dict_string(file: &PdfFile, dict: &Dict, key: &str) -> Option<String> {
    file.get(dict, key).as_string().map(PdfString::to_text)
}

fn extract_annot_link(file: &PdfFile, dict: &Dict) -> (Option<String>, i32) {
    if let PdfObject::Dict(act) = file.get(dict, "A") {
        if let PdfObject::String(uri) = file.get(&act, "URI") {
            return (Some(uri.to_text()), -1);
        }
        if let Some(d) = act.get("D")
            && let Some(p) = resolve_dest_page(file, d)
        {
            return (Some(format!("#page={}", p + 1)), p);
        }
    }
    if let Some(dest) = dict.get("Dest")
        && let Some(p) = resolve_dest_page(file, dest)
    {
        return (Some(format!("#page={}", p + 1)), p);
    }
    (None, -1)
}

fn resolve_dest_page(file: &PdfFile, dest: &PdfObject) -> Option<i32> {
    let resolved = file.resolve(dest);
    let arr = resolved.as_array()?;
    let page_ref = arr.first()?.as_reference()?;
    for idx in 0..file.page_count() {
        if file.page(idx).ok()?.id() == Some(page_ref) {
            return i32::try_from(idx).ok();
        }
    }
    None
}

fn parse_border_style(text: &str) -> BorderStyle {
    if let Some(bs) = BorderStyle::from_name(text) {
        return bs;
    }
    match text.trim().to_ascii_lowercase().as_str() {
        "dashed" | "dash" => BorderStyle::Dashed,
        "beveled" | "bevelled" => BorderStyle::Beveled,
        "inset" => BorderStyle::Inset,
        "underline" => BorderStyle::Underline,
        _ => BorderStyle::Solid,
    }
}

fn parse_line_ending(text: &str) -> LineEnding {
    if let Some(le) = LineEnding::from_name(text) {
        return le;
    }
    match text.trim() {
        "1" | "Square" | "square" => LineEnding::Square,
        "2" | "Circle" | "circle" => LineEnding::Circle,
        "3" | "Diamond" | "diamond" => LineEnding::Diamond,
        "4" | "OpenArrow" | "openarrow" => LineEnding::OpenArrow,
        "5" | "ClosedArrow" | "closedarrow" => LineEnding::ClosedArrow,
        "6" | "Butt" | "butt" => LineEnding::Butt,
        "7" | "ROpenArrow" | "ReversedOpenArrow" => LineEnding::ReversedOpenArrow,
        "8" | "RClosedArrow" | "ReversedClosedArrow" => LineEnding::ReversedClosedArrow,
        "9" | "Slash" | "slash" => LineEnding::Slash,
        _ => LineEnding::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupdf_pdf::interactive::annotations;

    #[test]
    fn border_style_and_line_ending_parsers_accept_names_and_codes() {
        assert_eq!(parse_border_style("D"), BorderStyle::Dashed);
        assert_eq!(parse_border_style("Dashed"), BorderStyle::Dashed);
        assert_eq!(parse_border_style("Underline"), BorderStyle::Underline);
        assert_eq!(parse_border_style("Solid"), BorderStyle::Solid);

        assert_eq!(parse_line_ending("OpenArrow"), LineEnding::OpenArrow);
        assert_eq!(parse_line_ending("4"), LineEnding::OpenArrow);
        assert_eq!(
            parse_line_ending("RClosedArrow"),
            LineEnding::ReversedClosedArrow
        );
        assert_eq!(parse_line_ending("None"), LineEnding::None);
    }

    #[test]
    fn annotation_creation_and_link_extraction_round_trip() {
        let mut edit = Edit::new(&PdfFile::empty());
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                PdfObject::Int(0),
                PdfObject::Int(0),
                PdfObject::Int(300),
                PdfObject::Int(300),
            ],
        );
        let page_ref = edit.insert_page(0, page).expect("page");
        let mut looks = Appearances::new(LoaderOptions::default());
        let mut ae = AnnotationEdit::create(
            &mut edit,
            0,
            AnnotationKind::Link,
            Rect::new(10.0, 20.0, 100.0, 40.0),
        )
        .expect("link");
        ae.set_entry(
            "Dest",
            Some(vec![PdfObject::Reference(page_ref), PdfObject::name("Fit")].into()),
        );
        let id = ae.finish(&mut looks).expect("finish");
        looks.finish(&mut edit).expect("looks");
        let committed = edit.commit();
        let loaded = Annotation::find(&committed, id).expect("found");
        let (uri, target_page) = extract_annot_link(&committed, loaded.dict());
        assert_eq!(target_page, 0);
        assert_eq!(uri.as_deref(), Some("#page=1"));
        assert_eq!(annotations(&committed, 0).expect("list").len(), 1);
    }
}
