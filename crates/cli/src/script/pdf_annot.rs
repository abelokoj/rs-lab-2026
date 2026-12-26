//! `PDFPKCS7Signer`, `PDFAnnotation`, and `PDFWidget` `JavaScript` host classes.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rupdf::OpenOptions;
use rupdf_core::{CancelToken, Matrix, Point, Quad, Rect};
use rupdf_display::{BlendMode, DisplayList, LinkTarget, PageOptions, PageParts, ReplayOptions};
use rupdf_font::{FallbackQuery, WritingMode};
use rupdf_js::{Class, Runtime, Scope, ScriptError, Value};
use rupdf_pdf::interactive::{
    AnnotActionKind, Annotation, AnnotationEdit, AnnotationFlags, AnnotationKind, Appearances,
    BorderEffect, BorderStyle, CaptionPosition, ChoiceOption, Color, DefaultAppearance, FieldFlags,
    FieldKind, FieldValue, Form, FormEdit, LineEnding, OverlayFill, PopupState, RefusingFormHost,
    ReplyType, ReviewState, RichText, ScriptConfig as FormScriptConfig, ScriptEngine, ScriptMode,
    StampContent, StandardStamp, TextAlign, WritePolicy, annotations as list_annotations,
    delete_annotation, make_editable, set_popup,
};
use rupdf_pdf::protect::{
    ByteRangeCoverage, Certificate, KeySigner, RedactOptions, SignOptions, SignatureCheck,
    SignatureLevel, SignatureReport, Signer, VerifyOptions, apply_redact_annotations,
    clear_signature, sign_document, verify,
};
use rupdf_pdf::resource::{Loader, LoaderOptions};
use rupdf_pdf::syntax::{
    Dict, FileSpec, Name, ObjRef, Object as PdfObject, PdfDate, PdfString, Stream,
};
use rupdf_render::{AlphaChannel, Background};

use crate::output_fmt::pixmap_to_image_data;
use crate::script::draw::{JsDisplayList, JsImage, JsPixmap, replay_list_to_js_device};
use crate::script::geometry::JsBuffer;
use crate::script::pdf::{JsPdfObject, JsPdfPage, PdfObjectBacking, SharedPdfDoc};
use crate::script::state::{
    SharedScriptState, arg, quad_to_js_array, rect_to_js_array, val_to_bool, val_to_bytes,
    val_to_color_vec, val_to_colorspace, val_to_f32, val_to_i32, val_to_matrix, val_to_point,
    val_to_quad, val_to_rect, val_to_string, val_to_usize,
};
use crate::script::stext::JsLink;

/// PKCS#12 / PKCS#7 digital signer exposed to `JavaScript` as `PDFPKCS7Signer`.
#[derive(Clone)]
pub(crate) struct JsPdfPkcs7Signer {
    pub(crate) signer: Arc<KeySigner>,
}

impl std::fmt::Debug for JsPdfPkcs7Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsPdfPkcs7Signer")
            .field("certs", &self.signer.certificates().len())
            .finish()
    }
}

/// Editable PDF annotation exposed to `JavaScript` as `PDFAnnotation`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfAnnotation {
    pub(crate) doc: SharedPdfDoc,
    pub(crate) page: usize,
    pub(crate) id: ObjRef,
}

/// Interactive PDF form widget exposed to `JavaScript` as `PDFWidget`.
#[derive(Debug, Clone)]
pub(crate) struct JsPdfWidget {
    pub(crate) doc: SharedPdfDoc,
    pub(crate) id: ObjRef,
}

/// Registers `PDFPKCS7Signer`, `PDFAnnotation`, and `PDFWidget` on `runtime`.
pub(crate) fn register(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    register_pdf_pkcs7_signer(runtime, Rc::clone(&state))?;
    register_pdf_annotation(runtime, Rc::clone(&state))?;
    register_pdf_widget(runtime)?;
    Ok(())
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn parse_pdf_date_arg(scope: &mut Scope<'_>, v: &Value) -> Result<PdfDate, ScriptError> {
    if let Some(n) = v.as_number()
        && n.is_finite()
    {
        let secs = if n > 1e11 {
            (n / 1000.0).trunc() as i64
        } else {
            n.trunc() as i64
        };
        return PdfDate::from_unix(secs)
            .ok_or_else(|| ScriptError::range_error("timestamp out of PDF date range"));
    }
    let s = val_to_string(scope, v)?;
    if let Some(d) = PdfDate::parse(&s) {
        return Ok(d);
    }
    let prefixed = format!("D:{s}");
    if let Some(d) = PdfDate::parse(&prefixed) {
        return Ok(d);
    }
    if let Ok(secs) = s.parse::<i64>()
        && let Some(d) = PdfDate::from_unix(secs)
    {
        return Ok(d);
    }
    PdfDate::from_unix(now_unix_secs())
        .ok_or_else(|| ScriptError::type_error(format!("invalid PDF date {s:?}")))
}

fn register_pdf_pkcs7_signer(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let class = Class::<JsPdfPkcs7Signer>::new("PDFPKCS7Signer")
        .constructor(2, move |scope, args| {
            let first = arg(args, 0);
            let password = val_to_string(scope, arg(args, 1))?;
            let pfx_bytes = if let Value::Object(obj) = first
                && let Some(buf) = scope.host_value::<JsBuffer>(obj)
            {
                buf.bytes()
            } else {
                let path = val_to_string(scope, first)?;
                state.borrow().read_file(&path)?
            };
            let signer = KeySigner::from_pkcs12(&pfx_bytes, &password)
                .map_err(|err| ScriptError::error(format!("cannot load PKCS#12 signer: {err}")))?;
            Ok(JsPdfPkcs7Signer {
                signer: Arc::new(signer),
            })
        })
        .method("maxDigestLen", 0, |this, _, _| {
            let cert_bytes: usize = this
                .signer
                .certificates()
                .iter()
                .map(|c| c.der().len())
                .sum();
            Ok(Value::Number((cert_bytes + 8192).max(16_384) as f64))
        })
        .method("checkCertificate", 0, |this, _, _| {
            let Some(cert) = this.signer.certificates().first() else {
                return Ok(Value::Bool(false));
            };
            let (not_before, not_after) = cert.validity();
            let now = now_unix_secs();
            let time_ok = now >= not_before && now <= not_after;
            Ok(Value::Bool(cert.may_sign() && time_ok))
        })
        .method("getSubject", 0, |this, _, _| {
            Ok(this
                .signer
                .certificates()
                .first()
                .map_or(Value::Null, |c| Value::String(c.subject())))
        })
        .method("getIssuer", 0, |this, _, _| {
            Ok(this
                .signer
                .certificates()
                .first()
                .map_or(Value::Null, |c| Value::String(c.issuer())))
        })
        .method("getCommonName", 0, |this, _, _| {
            Ok(this
                .signer
                .certificates()
                .first()
                .map_or(Value::Null, |c| Value::String(c.common_name())))
        })
        .method("getSerialNumber", 0, |this, _, _| {
            Ok(this
                .signer
                .certificates()
                .first()
                .map_or(Value::Null, |c| Value::String(c.serial_number())))
        })
        .method("getValidity", 0, |this, scope, _| {
            let Some(cert) = this.signer.certificates().first() else {
                return Ok(Value::Null);
            };
            let (nb, na) = cert.validity();
            let obj = scope.object()?;
            scope.set(&obj, "notBefore", &Value::Number(nb as f64))?;
            scope.set(&obj, "notAfter", &Value::Number(na as f64))?;
            Ok(Value::Object(obj))
        })
        .method("toString", 0, |this, _, _| {
            let cn = this
                .signer
                .certificates()
                .first()
                .map_or_else(|| "unknown".to_owned(), Certificate::common_name);
            Ok(Value::String(format!("[object PDFPKCS7Signer({cn})]")))
        });

    runtime.register(&class)
}

fn edit_annot(
    annot: &JsPdfAnnotation,
    mutate: impl FnOnce(&mut AnnotationEdit<'_>),
) -> Result<(), ScriptError> {
    let mut appearances = Appearances::new(LoaderOptions::default());
    let mut guard = annot.doc.borrow_mut();
    let mut change = AnnotationEdit::new(&mut guard.edit, annot.id)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    mutate(&mut change);
    change
        .finish(&mut appearances)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    appearances
        .finish(&mut guard.edit)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    guard.unsaved_changes = true;
    Ok(())
}

fn read_annot(annot: &JsPdfAnnotation) -> Result<Annotation, ScriptError> {
    let file = annot.doc.borrow().edit.file().clone();
    Annotation::find(&file, annot.id).map_err(|err| ScriptError::error(err.to_string()))
}

fn parse_border_style_arg(scope: &mut Scope<'_>, v: &Value) -> Result<BorderStyle, ScriptError> {
    let s = val_to_string(scope, v)?;
    Ok(match s.trim().to_ascii_lowercase().as_str() {
        "d" | "dashed" => BorderStyle::Dashed,
        "b" | "beveled" => BorderStyle::Beveled,
        "i" | "inset" => BorderStyle::Inset,
        "u" | "underline" => BorderStyle::Underline,
        _ => BorderStyle::Solid,
    })
}

fn border_style_display(style: BorderStyle) -> &'static str {
    match style {
        BorderStyle::Solid => "Solid",
        BorderStyle::Dashed => "Dashed",
        BorderStyle::Beveled => "Beveled",
        BorderStyle::Inset => "Inset",
        BorderStyle::Underline => "Underline",
    }
}

fn parse_line_ending_arg(scope: &mut Scope<'_>, v: &Value) -> Result<LineEnding, ScriptError> {
    let s = val_to_string(scope, v)?;
    if let Some(le) = LineEnding::from_name(s.trim()) {
        return Ok(le);
    }
    Ok(match s.trim().to_ascii_lowercase().as_str() {
        "square" => LineEnding::Square,
        "circle" => LineEnding::Circle,
        "diamond" => LineEnding::Diamond,
        "openarrow" => LineEnding::OpenArrow,
        "closedarrow" => LineEnding::ClosedArrow,
        "butt" => LineEnding::Butt,
        "ropenarrow" | "reversedopenarrow" => LineEnding::ReversedOpenArrow,
        "rclosedarrow" | "reversedclosedarrow" => LineEnding::ReversedClosedArrow,
        "slash" => LineEnding::Slash,
        _ => LineEnding::None,
    })
}

fn parse_points_array(scope: &mut Scope<'_>, v: &Value) -> Result<Vec<Point>, ScriptError> {
    let Value::Array(items) = v else {
        return Err(ScriptError::type_error("expected an array of points"));
    };
    if items.is_empty() {
        return Ok(Vec::new());
    }
    // Support both `[[x, y], ...]` and flat `[x0, y0, x1, y1, ...]`.
    if items[0].as_number().is_some() {
        let mut nums = Vec::with_capacity(items.len());
        for item in items {
            nums.push(val_to_f32(scope, item, 0.0)?);
        }
        Ok(nums
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[x, y]| Point::new(x, y))
            .collect())
    } else {
        let mut pts = Vec::with_capacity(items.len());
        for item in items {
            pts.push(val_to_point(scope, item)?);
        }
        Ok(pts)
    }
}

fn parse_quads_array(scope: &mut Scope<'_>, v: &Value) -> Result<Vec<Quad>, ScriptError> {
    let Value::Array(items) = v else {
        return Err(ScriptError::type_error("expected an array of quads"));
    };
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if items[0].as_number().is_some() {
        let mut nums = Vec::with_capacity(items.len());
        for item in items {
            nums.push(val_to_f32(scope, item, 0.0)?);
        }
        return Ok(nums
            .as_chunks::<8>()
            .0
            .iter()
            .map(|q| Quad {
                ul: Point::new(q[0], q[1]),
                ur: Point::new(q[2], q[3]),
                ll: Point::new(q[4], q[5]),
                lr: Point::new(q[6], q[7]),
            })
            .collect());
    }
    let mut quads = Vec::with_capacity(items.len());
    for item in items {
        quads.push(val_to_quad(scope, item)?);
    }
    Ok(quads)
}

fn parse_quadding_arg(scope: &mut Scope<'_>, v: &Value) -> Result<TextAlign, ScriptError> {
    if let Some(n) = v.as_number() {
        return Ok(match n.trunc() as i32 {
            1 => TextAlign::Center,
            2 => TextAlign::Right,
            _ => TextAlign::Left,
        });
    }
    Ok(
        match val_to_string(scope, v)?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "1" | "center" | "centre" => TextAlign::Center,
            "2" | "right" => TextAlign::Right,
            _ => TextAlign::Left,
        },
    )
}

fn align_to_quadding(align: TextAlign) -> i32 {
    match align {
        TextAlign::Left | TextAlign::Justify => 0,
        TextAlign::Center => 1,
        TextAlign::Right => 2,
    }
}

fn default_appearance_to_js(
    scope: &mut Scope<'_>,
    da: &DefaultAppearance,
) -> Result<Value, ScriptError> {
    let obj = scope.object()?;
    scope.set(&obj, "font", &Value::String(da.font.clone()))?;
    scope.set(&obj, "size", &Value::Number(f64::from(da.size)))?;
    let comps: Vec<Value> = da
        .color
        .components()
        .iter()
        .map(|&v| Value::Number(f64::from(v)))
        .collect();
    scope.set(&obj, "color", &Value::Array(comps))?;
    let raw = da.to_string();
    scope.set(&obj, "da", &Value::String(raw.clone()))?;
    let to_str = scope.function("toString", 0, move |_, _| Ok(Value::String(raw.clone())))?;
    scope.set(&obj, "toString", &Value::Object(to_str))?;
    Ok(Value::Object(obj))
}

fn parse_default_appearance_args(
    scope: &mut Scope<'_>,
    args: &[Value],
) -> Result<DefaultAppearance, ScriptError> {
    let first = arg(args, 0);
    if args.len() == 1 {
        if let Value::Object(obj) = first {
            let font_val = scope.get(obj, "font")?;
            let size_val = scope.get(obj, "size")?;
            let col_val = scope.get(obj, "color")?;
            let font = if font_val.is_nullish() {
                "Helv".to_owned()
            } else {
                val_to_string(scope, &font_val)?
            };
            let size = val_to_f32(scope, &size_val, 12.0)?;
            let comps = val_to_color_vec(scope, &col_val)?;
            let color = Color::from_components(&comps).unwrap_or(Color::BLACK);
            return Ok(DefaultAppearance { font, size, color });
        }
        let raw = val_to_string(scope, first)?;
        if raw.contains("Tf") {
            return Ok(DefaultAppearance::parse(raw.as_bytes()));
        }
        return Ok(DefaultAppearance {
            font: if raw.is_empty() {
                "Helv".to_owned()
            } else {
                raw
            },
            size: 12.0,
            color: Color::BLACK,
        });
    }
    let font_raw = val_to_string(scope, first)?;
    let font = if font_raw.is_empty() {
        "Helv".to_owned()
    } else {
        font_raw
    };
    let size = val_to_f32(scope, arg(args, 1), 12.0)?;
    let color = if args.len() >= 3 && !args[2].is_nullish() {
        let comps = val_to_color_vec(scope, &args[2])?;
        Color::from_components(&comps).unwrap_or(Color::BLACK)
    } else {
        Color::BLACK
    };
    Ok(DefaultAppearance { font, size, color })
}

fn trigger_annot_or_widget_event(
    doc: &SharedPdfDoc,
    id: ObjRef,
    kind: AnnotActionKind,
) -> Result<bool, ScriptError> {
    let (file, limits) = {
        let guard = doc.borrow();
        (guard.edit.file().clone(), guard.file_state.borrow().limits)
    };
    let cfg = FormScriptConfig {
        mode: ScriptMode::Enabled,
        limits,
        ..FormScriptConfig::default()
    };
    let appearances = Appearances::new(LoaderOptions::default());
    let mut engine = ScriptEngine::new(&file, appearances, cfg, RefusingFormHost)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let effects = engine
        .run_annot_action(id, kind)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let updated = engine
        .commit()
        .map_err(|err| ScriptError::error(err.to_string()))?;
    doc.borrow_mut().replace_file(updated);
    Ok(!effects.is_empty())
}

/// Renders a single annotation or widget (`id` on `page_idx`) to an isolated [`DisplayList`]
/// positioned in local annotation coordinates `(0, 0, width, height)`.
pub(crate) fn render_single_annot_display_list(
    doc: &SharedPdfDoc,
    page_idx: usize,
    id: ObjRef,
) -> Result<Arc<DisplayList>, ScriptError> {
    let (mut isolated_edit, limits) = {
        let guard = doc.borrow();
        (guard.edit.clone(), guard.file_state.borrow().limits)
    };
    let page = isolated_edit
        .file()
        .page(page_idx)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let geom = page.geometry(isolated_edit.file());
    let annot_user_rect = Annotation::find(isolated_edit.file(), id)
        .map(|a| a.rect())
        .unwrap_or_else(|_| Rect::new(0.0, 0.0, 100.0, 50.0));
    let page_space_rect = geom.to_page().transform_rect(annot_user_rect);

    if let Some(page_id) = page.id() {
        let _ = isolated_edit.update_dict(page_id, |d| {
            d.set("Annots", vec![PdfObject::Reference(id)]);
        });
    }
    let isolated_file = isolated_edit.commit();
    let mut open_opts = OpenOptions::default();
    open_opts.limits = limits;
    let isolated_doc = rupdf::Document::from_pdf_file(isolated_file, &open_opts);
    let rpage = isolated_doc
        .page(page_idx)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let mut disp_opts = PageOptions::default();
    disp_opts.parts = PageParts::Annotations;
    let full_list = rpage
        .display_list_with(&disp_opts)
        .map_err(|err| ScriptError::error(err.to_string()))?;

    let w = page_space_rect.width().max(1.0);
    let h = page_space_rect.height().max(1.0);
    let local_bounds = Rect::new(0.0, 0.0, w, h);
    let shift = Matrix::translate(-page_space_rect.x0, -page_space_rect.y0);
    let mut builder = DisplayList::builder(local_bounds);
    let replay = ReplayOptions {
        transform: shift,
        ..ReplayOptions::default()
    };
    full_list
        .replay(&mut builder, &replay)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    Ok(Arc::new(builder.finish()))
}

fn render_annot_to_pixmap(
    doc: &SharedPdfDoc,
    page_idx: usize,
    id: ObjRef,
    scope: &mut Scope<'_>,
    args: &[Value],
) -> Result<Value, ScriptError> {
    let ctm = val_to_matrix(scope, arg(args, 0))?;
    let cs = val_to_colorspace(scope, arg(args, 1))?;
    let alpha = val_to_bool(arg(args, 2), false);
    let list = render_single_annot_display_list(doc, page_idx, id)?;
    let mut opts = rupdf_render::RenderOptions::default();
    opts.transform = ctm;
    opts.space = cs;
    opts.alpha = if alpha {
        AlphaChannel::Premultiplied
    } else {
        AlphaChannel::None
    };
    opts.background = if alpha {
        Background::Transparent
    } else {
        Background::Paper
    };
    let pm = rupdf_render::Renderer::new(opts)
        .render(&list)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    Ok(Value::Object(scope.create(JsPixmap::new(pm))?))
}

fn register_pdf_annotation(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let stamp_state = Rc::clone(&state);

    let class = Class::<JsPdfAnnotation>::new("PDFAnnotation")
        .constructor(0, |_, _| {
            Err(ScriptError::type_error(
                "PDFAnnotation cannot be constructed directly; use PDFPage.prototype.createAnnotation()",
            ))
        })
        .method("getPage", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsPdfPage {
                doc: Rc::clone(&this.doc),
                index: this.page,
            })?))
        })
        .method("boundPage", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsPdfPage {
                doc: Rc::clone(&this.doc),
                index: this.page,
            })?))
        })
        .method("getObject", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsPdfObject::indirect(
                Rc::clone(&this.doc),
                this.id,
            ))?))
        })
        .method("getType", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.subtype().to_text().into_owned()))
        })
        .method("getFlags", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(f64::from(a.flags().bits())))
        })
        .method("setFlags", 1, |this, scope, args| {
            let bits = val_to_i32(scope, arg(args, 0), 0)? as u32;
            edit_annot(this, |e| {
                e.set_flags(AnnotationFlags::from_bits(bits));
            })?;
            Ok(Value::Undefined)
        })
        .method("getRect", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(rect_to_js_array(a.rect()))
        })
        .method("setRect", 1, |this, scope, args| {
            let r = val_to_rect(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_rect(r);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBounds", 0, |this, _, _| {
            let a = read_annot(this)?;
            let mut r = a.rect();
            for q in a.quads() {
                r = r.enclose(q.bounds());
            }
            for p in a.vertices() {
                r = r.enclose_point(p);
            }
            for stroke in a.ink() {
                for p in stroke {
                    r = r.enclose_point(p);
                }
            }
            Ok(rect_to_js_array(r))
        })
        .method("getContents", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.contents()))
        })
        .method("setContents", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_contents(&text);
            })?;
            Ok(Value::Undefined)
        })
        .method("getRichContents", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(a.rich_contents().map_or(Value::Null, Value::String))
        })
        .method("setRichContents", 1, |this, scope, args| {
            let xhtml = val_to_string(scope, arg(args, 0))?;
            let parsed = RichText::parse(&xhtml, &Default::default());
            edit_annot(this, |e| {
                e.set_rich_text(&parsed);
            })?;
            Ok(Value::Undefined)
        })
        .method("getAuthor", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.author().unwrap_or_default()))
        })
        .method("setAuthor", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_author(&text);
            })?;
            Ok(Value::Undefined)
        })
        .method("getSubject", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.subject().unwrap_or_default()))
        })
        .method("setSubject", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_subject(&text);
            })?;
            Ok(Value::Undefined)
        })
        .method("getName", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.name().unwrap_or_default()))
        })
        .method("setName", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_name(&text);
            })?;
            Ok(Value::Undefined)
        })
        .method("getIntent", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(a.intent().map_or(Value::Null, Value::String))
        })
        .method("setIntent", 1, |this, scope, args| {
            let v = arg(args, 0);
            let intent = if v.is_nullish() {
                None
            } else {
                let s = val_to_string(scope, v)?;
                (!s.is_empty()).then_some(s)
            };
            edit_annot(this, |e| {
                e.set_intent(intent.as_deref());
            })?;
            Ok(Value::Undefined)
        })
        .method("getModificationDate", 0, |this, _, _| {
            let a = read_annot(this)?;
            if let Some(d) = a.modified() {
                return Ok(Value::String(d.to_string()));
            }
            if let Some(raw) = a.dict().get("M").and_then(PdfObject::as_string) {
                return Ok(Value::String(raw.to_text()));
            }
            Ok(Value::Null)
        })
        .method("setModificationDate", 1, |this, scope, args| {
            let date = parse_pdf_date_arg(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_modified(&date);
            })?;
            Ok(Value::Undefined)
        })
        .method("setModificationDateNow", 0, |this, _, _| {
            if let Some(date) = PdfDate::from_unix(now_unix_secs()) {
                edit_annot(this, |e| {
                    e.set_modified(&date);
                })?;
            }
            Ok(Value::Undefined)
        })
        .method("getCreationDate", 0, |this, _, _| {
            let a = read_annot(this)?;
            if let Some(d) = a.created() {
                return Ok(Value::String(d.to_string()));
            }
            if let Some(raw) = a.dict().get("CreationDate").and_then(PdfObject::as_string) {
                return Ok(Value::String(raw.to_text()));
            }
            Ok(Value::Null)
        })
        .method("setCreationDate", 1, |this, scope, args| {
            let date = parse_pdf_date_arg(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_created(&date);
            })?;
            Ok(Value::Undefined)
        })
        .method("setCreationDateNow", 0, |this, _, _| {
            if let Some(date) = PdfDate::from_unix(now_unix_secs()) {
                edit_annot(this, |e| {
                    e.set_created(&date);
                })?;
            }
            Ok(Value::Undefined)
        })
        .method("hasColor", 0, |this, _, _| {
            let a = read_annot(this)?;
            let supported = !matches!(
                a.kind(),
                Some(AnnotationKind::Popup | AnnotationKind::TrapNet | AnnotationKind::ThreeD)
            );
            Ok(Value::Bool(a.color().is_some() || supported))
        })
        .method("getColor", 0, |this, _, _| {
            let a = read_annot(this)?;
            let comps: Vec<f32> = a.color().map_or_else(Vec::new, |c| c.components().to_vec());
            Ok(Value::Array(
                comps.iter().map(|&v| Value::Number(f64::from(v))).collect(),
            ))
        })
        .method("setColor", 1, |this, scope, args| {
            let comps = val_to_color_vec(scope, arg(args, 0))?;
            let color = if comps.is_empty() {
                None
            } else {
                Color::from_components(&comps)
            };
            edit_annot(this, |e| {
                e.set_color(color);
            })?;
            Ok(Value::Undefined)
        })
        .method("clearColor", 0, |this, _, _| {
            edit_annot(this, |e| {
                e.set_color(None);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasInteriorColor", 0, |this, _, _| {
            let a = read_annot(this)?;
            let supported = matches!(
                a.kind(),
                Some(
                    AnnotationKind::Line
                        | AnnotationKind::Square
                        | AnnotationKind::Circle
                        | AnnotationKind::Polygon
                        | AnnotationKind::PolyLine
                        | AnnotationKind::Redact
                )
            );
            Ok(Value::Bool(a.interior_color().is_some() || supported))
        })
        .method("getInteriorColor", 0, |this, _, _| {
            let a = read_annot(this)?;
            let comps: Vec<f32> = a
                .interior_color()
                .map_or_else(Vec::new, |c| c.components().to_vec());
            Ok(Value::Array(
                comps.iter().map(|&v| Value::Number(f64::from(v))).collect(),
            ))
        })
        .method("setInteriorColor", 1, |this, scope, args| {
            let comps = val_to_color_vec(scope, arg(args, 0))?;
            let color = if comps.is_empty() {
                None
            } else {
                Color::from_components(&comps)
            };
            edit_annot(this, |e| {
                e.set_interior_color(color);
            })?;
            Ok(Value::Undefined)
        })
        .method("clearInteriorColor", 0, |this, _, _| {
            edit_annot(this, |e| {
                e.set_interior_color(None);
            })?;
            Ok(Value::Undefined)
        })
        .method("getOpacity", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(f64::from(a.opacity())))
        })
        .method("setOpacity", 1, |this, scope, args| {
            let op = val_to_f32(scope, arg(args, 0), 1.0)?;
            edit_annot(this, |e| {
                e.set_opacity(op);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBlendMode", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(
                a.blend_mode()
                    .unwrap_or(BlendMode::Normal)
                    .name()
                    .to_owned(),
            ))
        })
        .method("setBlendMode", 1, |this, scope, args| {
            let v = arg(args, 0);
            let mode = if v.is_nullish() {
                None
            } else {
                let s = val_to_string(scope, v)?;
                BlendMode::from_name(&s)
            };
            edit_annot(this, |e| {
                e.set_blend_mode(mode);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBorder", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(f64::from(a.border().width)))
        })
        .method("setBorder", 1, |this, scope, args| {
            let w = val_to_f32(scope, arg(args, 0), 1.0)?;
            let mut border = read_annot(this)?.border();
            border.width = w.max(0.0);
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBorderWidth", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(f64::from(a.border().width)))
        })
        .method("setBorderWidth", 1, |this, scope, args| {
            let w = val_to_f32(scope, arg(args, 0), 1.0)?;
            let mut border = read_annot(this)?.border();
            border.width = w.max(0.0);
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBorderStyle", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(
                border_style_display(a.border().style).to_owned(),
            ))
        })
        .method("setBorderStyle", 1, |this, scope, args| {
            let style = parse_border_style_arg(scope, arg(args, 0))?;
            let mut border = read_annot(this)?.border();
            border.style = style;
            if style == BorderStyle::Dashed && border.dash.is_empty() {
                border.dash = vec![3.0];
            }
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBorderEffect", 0, |this, _, _| {
            let a = read_annot(this)?;
            let name = match a.border().effect {
                BorderEffect::None => "None",
                BorderEffect::Cloudy(_) => "Cloudy",
            };
            Ok(Value::String(name.to_owned()))
        })
        .method("setBorderEffect", 1, |this, scope, args| {
            let s = val_to_string(scope, arg(args, 0))?.to_ascii_lowercase();
            let mut border = read_annot(this)?.border();
            border.effect = match s.trim() {
                "c" | "cloudy" => {
                    let prev = match border.effect {
                        BorderEffect::Cloudy(i) if i > 0.0 => i,
                        _ => 1.0,
                    };
                    BorderEffect::Cloudy(prev)
                }
                _ => BorderEffect::None,
            };
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBorderEffectIntensity", 0, |this, _, _| {
            let a = read_annot(this)?;
            let intensity = match a.border().effect {
                BorderEffect::None => 0.0,
                BorderEffect::Cloudy(i) => i,
            };
            Ok(Value::Number(f64::from(intensity)))
        })
        .method("setBorderEffectIntensity", 1, |this, scope, args| {
            let intensity = val_to_f32(scope, arg(args, 0), 0.0)?.clamp(0.0, 10.0);
            let mut border = read_annot(this)?.border();
            border.effect = if intensity > 0.0 {
                BorderEffect::Cloudy(intensity)
            } else {
                BorderEffect::None
            };
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLineDashCount", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Number(a.border().dash.len() as f64))
        })
        .method("getLineDashItem", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let a = read_annot(this)?;
            Ok(a.border()
                .dash
                .get(idx)
                .map_or(Value::Number(0.0), |&d| Value::Number(f64::from(d))))
        })
        .method("getLineDashPhase", 0, |this, _, _| {
            let a = read_annot(this)?;
            let phase = a
                .dict()
                .get("DashPhase")
                .and_then(PdfObject::as_f64)
                .unwrap_or(0.0);
            Ok(Value::Number(phase))
        })
        .method("setLineDashPhase", 1, |this, scope, args| {
            let phase = val_to_f32(scope, arg(args, 0), 0.0)?.max(0.0);
            edit_annot(this, |e| {
                e.set_entry(
                    "DashPhase",
                    (phase > 0.0).then(|| PdfObject::from(f64::from(phase))),
                );
            })?;
            Ok(Value::Undefined)
        })
        .method("getLineDashPattern", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Array(
                a.border()
                    .dash
                    .into_iter()
                    .map(|d| Value::Number(f64::from(d)))
                    .collect(),
            ))
        })
        .method("setLineDashPattern", 1, |this, scope, args| {
            let Value::Array(items) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "setLineDashPattern requires an array of numbers",
                ));
            };
            let mut dash = Vec::with_capacity(items.len());
            for item in items {
                let d = val_to_f32(scope, item, 0.0)?.max(0.0);
                if d > 0.0 {
                    dash.push(d);
                }
            }
            let mut border = read_annot(this)?.border();
            if dash.is_empty() {
                border.dash.clear();
                if border.style == BorderStyle::Dashed {
                    border.style = BorderStyle::Solid;
                }
            } else {
                border.style = BorderStyle::Dashed;
                border.dash = dash;
            }
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("clearLineDashPattern", 0, |this, _, _| {
            let mut border = read_annot(this)?.border();
            border.dash.clear();
            if border.style == BorderStyle::Dashed {
                border.style = BorderStyle::Solid;
            }
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("addLineDash", 1, |this, scope, args| {
            let item = val_to_f32(scope, arg(args, 0), 3.0)?.max(0.0);
            let mut border = read_annot(this)?.border();
            border.style = BorderStyle::Dashed;
            if item > 0.0 {
                border.dash.push(item);
            }
            edit_annot(this, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasLine", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Bool(
                a.kind() == Some(AnnotationKind::Line) || a.line().is_some(),
            ))
        })
        .method("getLine", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(match a.line() {
                Some((p0, p1)) => Value::Array(vec![
                    Value::Array(vec![
                        Value::Number(f64::from(p0.x)),
                        Value::Number(f64::from(p0.y)),
                    ]),
                    Value::Array(vec![
                        Value::Number(f64::from(p1.x)),
                        Value::Number(f64::from(p1.y)),
                    ]),
                ]),
                None => Value::Null,
            })
        })
        .method("setLine", 4, |this, scope, args| {
            let (p0, p1) = if args.len() >= 4 {
                (
                    Point::new(
                        val_to_f32(scope, &args[0], 0.0)?,
                        val_to_f32(scope, &args[1], 0.0)?,
                    ),
                    Point::new(
                        val_to_f32(scope, &args[2], 0.0)?,
                        val_to_f32(scope, &args[3], 0.0)?,
                    ),
                )
            } else if args.len() == 1
                && let Value::Array(arr) = &args[0]
                && arr.len() >= 4
                && arr[0].as_number().is_some()
            {
                (
                    Point::new(
                        val_to_f32(scope, &arr[0], 0.0)?,
                        val_to_f32(scope, &arr[1], 0.0)?,
                    ),
                    Point::new(
                        val_to_f32(scope, &arr[2], 0.0)?,
                        val_to_f32(scope, &arr[3], 0.0)?,
                    ),
                )
            } else {
                (
                    val_to_point(scope, arg(args, 0))?,
                    val_to_point(scope, arg(args, 1))?,
                )
            };
            edit_annot(this, |e| {
                e.set_line(p0, p1);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLinePosition", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(match a.line() {
                Some((p0, p1)) => Value::Array(vec![
                    Value::Number(f64::from(p0.x)),
                    Value::Number(f64::from(p0.y)),
                    Value::Number(f64::from(p1.x)),
                    Value::Number(f64::from(p1.y)),
                ]),
                None => Value::Null,
            })
        })
        .method("setLinePosition", 4, |this, scope, args| {
            let (p0, p1) = if args.len() >= 4 {
                (
                    Point::new(
                        val_to_f32(scope, &args[0], 0.0)?,
                        val_to_f32(scope, &args[1], 0.0)?,
                    ),
                    Point::new(
                        val_to_f32(scope, &args[2], 0.0)?,
                        val_to_f32(scope, &args[3], 0.0)?,
                    ),
                )
            } else {
                (
                    val_to_point(scope, arg(args, 0))?,
                    val_to_point(scope, arg(args, 1))?,
                )
            };
            edit_annot(this, |e| {
                e.set_line(p0, p1);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasLineEndingStyles", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Bool(matches!(
                a.kind(),
                Some(AnnotationKind::Line | AnnotationKind::PolyLine | AnnotationKind::FreeText)
            )))
        })
        .method("getLineEndingStyles", 0, |this, _, _| {
            let a = read_annot(this)?;
            let (start, end) = a.line_endings();
            Ok(Value::Array(vec![
                Value::String(start.name().to_owned()),
                Value::String(end.name().to_owned()),
            ]))
        })
        .method("setLineEndingStyles", 2, |this, scope, args| {
            let (start, end) = if args.len() == 1
                && let Value::Array(arr) = &args[0]
            {
                (
                    parse_line_ending_arg(scope, arr.first().unwrap_or(&Value::Undefined))?,
                    parse_line_ending_arg(scope, arr.get(1).unwrap_or(&Value::Undefined))?,
                )
            } else {
                (
                    parse_line_ending_arg(scope, arg(args, 0))?,
                    parse_line_ending_arg(scope, arg(args, 1))?,
                )
            };
            edit_annot(this, |e| {
                e.set_line_endings(start, end);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLeaderLength", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                read_annot(this)?.line_details().leader,
            )))
        })
        .method("setLeaderLength", 1, |this, scope, args| {
            let len = val_to_f32(scope, arg(args, 0), 0.0)?;
            let mut details = read_annot(this)?.line_details();
            details.leader = len;
            edit_annot(this, |e| {
                e.set_line_details(&details);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLeaderExtension", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                read_annot(this)?.line_details().leader_extension,
            )))
        })
        .method("setLeaderExtension", 1, |this, scope, args| {
            let ext = val_to_f32(scope, arg(args, 0), 0.0)?.max(0.0);
            let mut details = read_annot(this)?.line_details();
            details.leader_extension = ext;
            edit_annot(this, |e| {
                e.set_line_details(&details);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLeaderOffset", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                read_annot(this)?.line_details().leader_offset,
            )))
        })
        .method("setLeaderOffset", 1, |this, scope, args| {
            let off = val_to_f32(scope, arg(args, 0), 0.0)?.max(0.0);
            let mut details = read_annot(this)?.line_details();
            details.leader_offset = off;
            edit_annot(this, |e| {
                e.set_line_details(&details);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLineCaption", 0, |this, _, _| {
            let cap = read_annot(this)?.line_details().caption;
            Ok(match cap {
                Some(CaptionPosition::Top) => Value::String("Top".to_owned()),
                Some(CaptionPosition::Inline) => Value::String("Inline".to_owned()),
                None => Value::Null,
            })
        })
        .method("setLineCaption", 1, |this, scope, args| {
            let v = arg(args, 0);
            let mut details = read_annot(this)?.line_details();
            details.caption = if v.is_nullish() || v == &Value::Bool(false) {
                None
            } else if v == &Value::Bool(true) {
                Some(CaptionPosition::Inline)
            } else {
                match val_to_string(scope, v)?
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "" | "none" | "false" => None,
                    "top" => Some(CaptionPosition::Top),
                    _ => Some(CaptionPosition::Inline),
                }
            };
            edit_annot(this, |e| {
                e.set_line_details(&details);
            })?;
            Ok(Value::Undefined)
        })
        .method("getCallout", 0, |this, _, _| {
            let pts = read_annot(this)?.callout();
            Ok(Value::Array(
                pts.into_iter()
                    .map(|p| {
                        Value::Array(vec![
                            Value::Number(f64::from(p.x)),
                            Value::Number(f64::from(p.y)),
                        ])
                    })
                    .collect(),
            ))
        })
        .method("setCallout", 1, |this, scope, args| {
            let pts = parse_points_array(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_callout(&pts);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasVertices", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Bool(matches!(
                a.kind(),
                Some(AnnotationKind::Polygon | AnnotationKind::PolyLine)
            )))
        })
        .method("getVertexCount", 0, |this, _, _| {
            Ok(Value::Number(read_annot(this)?.vertices().len() as f64))
        })
        .method("getVertex", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let pts = read_annot(this)?.vertices();
            let Some(p) = pts.get(idx) else {
                return Err(ScriptError::range_error("vertex index out of bounds"));
            };
            Ok(Value::Array(vec![
                Value::Number(f64::from(p.x)),
                Value::Number(f64::from(p.y)),
            ]))
        })
        .method("setVertex", 3, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let pt = if args.len() >= 3 {
                Point::new(
                    val_to_f32(scope, &args[1], 0.0)?,
                    val_to_f32(scope, &args[2], 0.0)?,
                )
            } else {
                val_to_point(scope, arg(args, 1))?
            };
            let mut pts = read_annot(this)?.vertices();
            if idx >= pts.len() {
                return Err(ScriptError::range_error("vertex index out of bounds"));
            }
            pts[idx] = pt;
            edit_annot(this, |e| {
                e.set_vertices(&pts);
            })?;
            Ok(Value::Undefined)
        })
        .method("getVertices", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Array(
                a.vertices()
                    .into_iter()
                    .map(|p| {
                        Value::Array(vec![
                            Value::Number(f64::from(p.x)),
                            Value::Number(f64::from(p.y)),
                        ])
                    })
                    .collect(),
            ))
        })
        .method("setVertices", 1, |this, scope, args| {
            let pts = parse_points_array(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_vertices(&pts);
            })?;
            Ok(Value::Undefined)
        })
        .method("clearVertices", 0, |this, _, _| {
            edit_annot(this, |e| {
                e.set_vertices(&[]);
            })?;
            Ok(Value::Undefined)
        })
        .method("addVertex", 2, |this, scope, args| {
            let pt = if args.len() >= 2 && args[0].as_number().is_some() {
                Point::new(
                    val_to_f32(scope, &args[0], 0.0)?,
                    val_to_f32(scope, &args[1], 0.0)?,
                )
            } else {
                val_to_point(scope, arg(args, 0))?
            };
            let mut pts = read_annot(this)?.vertices();
            pts.push(pt);
            edit_annot(this, |e| {
                e.set_vertices(&pts);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasQuadPoints", 0, |this, _, _| {
            let a = read_annot(this)?;
            let supported = a.kind().is_some_and(|k| {
                k.is_text_markup() || matches!(k, AnnotationKind::Link | AnnotationKind::Redact)
            });
            Ok(Value::Bool(supported || !a.quads().is_empty()))
        })
        .method("getQuadPointCount", 0, |this, _, _| {
            Ok(Value::Number(read_annot(this)?.quads().len() as f64))
        })
        .method("getQuadPoint", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let quads = read_annot(this)?.quads();
            let Some(&q) = quads.get(idx) else {
                return Err(ScriptError::range_error("quad point index out of bounds"));
            };
            Ok(quad_to_js_array(q))
        })
        .method("setQuadPoint", 2, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let q = val_to_quad(scope, arg(args, 1))?;
            let mut quads = read_annot(this)?.quads();
            if idx >= quads.len() {
                return Err(ScriptError::range_error("quad point index out of bounds"));
            }
            quads[idx] = q;
            edit_annot(this, |e| {
                e.set_quads(&quads);
            })?;
            Ok(Value::Undefined)
        })
        .method("getQuadPoints", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Array(
                a.quads().into_iter().map(quad_to_js_array).collect(),
            ))
        })
        .method("setQuadPoints", 1, |this, scope, args| {
            let quads = parse_quads_array(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_quads(&quads);
            })?;
            Ok(Value::Undefined)
        })
        .method("clearQuadPoints", 0, |this, _, _| {
            edit_annot(this, |e| {
                e.set_quads(&[]);
            })?;
            Ok(Value::Undefined)
        })
        .method("addQuadPoint", 1, |this, scope, args| {
            let q = match arg(args, 0) {
                Value::Array(items) if items.len() == 4 => {
                    Quad::from_rect(val_to_rect(scope, arg(args, 0))?)
                }
                other => val_to_quad(scope, other)?,
            };
            let mut quads = read_annot(this)?.quads();
            quads.push(q);
            edit_annot(this, |e| {
                e.set_quads(&quads);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasInkList", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Bool(
                a.kind() == Some(AnnotationKind::Ink) || !a.ink().is_empty(),
            ))
        })
        .method("getInkListCount", 0, |this, _, _| {
            Ok(Value::Number(read_annot(this)?.ink().len() as f64))
        })
        .method("getInkListStrokeCount", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let ink = read_annot(this)?.ink();
            Ok(Value::Number(ink.get(idx).map_or(0, Vec::len) as f64))
        })
        .method("getInkListStrokeVertex", 2, |this, scope, args| {
            let s_idx = val_to_usize(scope, arg(args, 0), 0)?;
            let v_idx = val_to_usize(scope, arg(args, 1), 0)?;
            let ink = read_annot(this)?.ink();
            let Some(p) = ink.get(s_idx).and_then(|s| s.get(v_idx)) else {
                return Err(ScriptError::range_error("ink vertex index out of bounds"));
            };
            Ok(Value::Array(vec![
                Value::Number(f64::from(p.x)),
                Value::Number(f64::from(p.y)),
            ]))
        })
        .method("getInkList", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Array(
                a.ink()
                    .into_iter()
                    .map(|stroke| {
                        Value::Array(
                            stroke
                                .into_iter()
                                .map(|p| {
                                    Value::Array(vec![
                                        Value::Number(f64::from(p.x)),
                                        Value::Number(f64::from(p.y)),
                                    ])
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            ))
        })
        .method("setInkList", 1, |this, scope, args| {
            let Value::Array(strokes) = arg(args, 0) else {
                return Err(ScriptError::type_error("setInkList requires an array"));
            };
            let mut out = Vec::with_capacity(strokes.len());
            for stroke in strokes {
                out.push(parse_points_array(scope, stroke)?);
            }
            edit_annot(this, |e| {
                e.set_ink(&out);
            })?;
            Ok(Value::Undefined)
        })
        .method("clearInkList", 0, |this, _, _| {
            edit_annot(this, |e| {
                e.set_ink(&[]);
            })?;
            Ok(Value::Undefined)
        })
        .method("addInkList", 1, |this, scope, args| {
            let stroke = parse_points_array(scope, arg(args, 0))?;
            let mut ink = read_annot(this)?.ink();
            ink.push(stroke);
            edit_annot(this, |e| {
                e.set_ink(&ink);
            })?;
            Ok(Value::Undefined)
        })
        .method("addInkListStroke", 1, |this, scope, args| {
            let mut ink = read_annot(this)?.ink();
            if !args.is_empty() && !args[0].is_nullish() {
                ink.push(parse_points_array(scope, &args[0])?);
            } else {
                // Seed a pending empty stroke marker in `/_PendingInkStroke` because `Annotation::ink`
                // filters empty PDF stroke arrays until the first vertex is added.
                let mut guard = this.doc.borrow_mut();
                let _ = guard.edit.update_dict(this.id, |d| {
                    d.set("_PendingInkStroke", true);
                });
                guard.unsaved_changes = true;
                return Ok(Value::Undefined);
            }
            edit_annot(this, |e| {
                e.set_ink(&ink);
            })?;
            Ok(Value::Undefined)
        })
        .method("addInkListStrokeVertex", 3, |this, scope, args| {
            let (explicit_stroke, pt) = if args.len() >= 3 {
                (
                    Some(val_to_usize(scope, &args[0], 0)?),
                    Point::new(
                        val_to_f32(scope, &args[1], 0.0)?,
                        val_to_f32(scope, &args[2], 0.0)?,
                    ),
                )
            } else if args.len() == 2
                && args[0].as_number().is_some()
                && !args[1].as_number().is_some()
            {
                (
                    Some(val_to_usize(scope, &args[0], 0)?),
                    val_to_point(scope, &args[1])?,
                )
            } else if args.len() >= 2
                && args[0].as_number().is_some()
                && args[1].as_number().is_some()
            {
                (
                    None,
                    Point::new(
                        val_to_f32(scope, &args[0], 0.0)?,
                        val_to_f32(scope, &args[1], 0.0)?,
                    ),
                )
            } else {
                (None, val_to_point(scope, arg(args, 0))?)
            };

            let annot = read_annot(this)?;
            let pending_new = annot
                .dict()
                .get("_PendingInkStroke")
                .and_then(PdfObject::as_bool)
                == Some(true);
            let mut ink = annot.ink();
            if let Some(s_idx) = explicit_stroke {
                while ink.len() <= s_idx {
                    ink.push(Vec::new());
                }
                ink[s_idx].push(pt);
            } else if pending_new || ink.is_empty() {
                ink.push(vec![pt]);
            } else if let Some(last) = ink.last_mut() {
                last.push(pt);
            }
            edit_annot(this, |e| {
                e.set_entry("_PendingInkStroke", None);
                e.set_ink(&ink);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasIcon", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Bool(matches!(
                a.kind(),
                Some(
                    AnnotationKind::Text
                        | AnnotationKind::Stamp
                        | AnnotationKind::FileAttachment
                        | AnnotationKind::Sound
                )
            )))
        })
        .method("getIcon", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::String(a.icon().unwrap_or_default()))
        })
        .method("setIcon", 1, |this, scope, args| {
            let icon = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_icon(&icon);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasOpen", 0, |this, _, _| {
            let a = read_annot(this)?;
            Ok(Value::Bool(matches!(
                a.kind(),
                Some(AnnotationKind::Text | AnnotationKind::Popup)
            )))
        })
        .method("isOpen", 0, |this, _, _| {
            Ok(Value::Bool(read_annot(this)?.is_open()))
        })
        .method("getIsOpen", 0, |this, _, _| {
            Ok(Value::Bool(read_annot(this)?.is_open()))
        })
        .method("setIsOpen", 1, |this, _, args| {
            let state = if val_to_bool(arg(args, 0), true) {
                PopupState::Open
            } else {
                PopupState::Closed
            };
            edit_annot(this, |e| {
                e.set_open(state);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasPopup", 0, |this, _, _| {
            Ok(Value::Bool(read_annot(this)?.popup().is_some()))
        })
        .method("getPopup", 0, |this, scope, _| {
            let Some(popup_id) = read_annot(this)?.popup() else {
                return Ok(Value::Null);
            };
            Ok(Value::Object(scope.create(JsPdfAnnotation {
                doc: Rc::clone(&this.doc),
                page: this.page,
                id: popup_id,
            })?))
        })
        .method("setPopup", 1, |this, scope, args| {
            let rect = if let Value::Object(obj) = arg(args, 0)
                && let Some(other) = scope.host_value::<JsPdfAnnotation>(obj)
            {
                read_annot(&other)?.rect()
            } else {
                val_to_rect(scope, arg(args, 0))?
            };
            let is_open = read_annot(this)?.is_open();
            let state = if is_open {
                PopupState::Open
            } else {
                PopupState::Closed
            };
            let mut guard = this.doc.borrow_mut();
            let popup_id = set_popup(&mut guard.edit, this.id, rect, state)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            drop(guard);
            Ok(Value::Object(scope.create(JsPdfAnnotation {
                doc: Rc::clone(&this.doc),
                page: this.page,
                id: popup_id,
            })?))
        })
        .method("getRotation", 0, |this, _, _| {
            Ok(Value::Number(f64::from(read_annot(this)?.rotation())))
        })
        .method("setRotation", 1, |this, scope, args| {
            let deg = val_to_f32(scope, arg(args, 0), 0.0)?;
            edit_annot(this, |e| {
                e.set_rotation(deg);
            })?;
            Ok(Value::Undefined)
        })
        .method("getQuadding", 0, |this, _, _| {
            Ok(Value::Number(f64::from(align_to_quadding(
                read_annot(this)?.align(),
            ))))
        })
        .method("setQuadding", 1, |this, scope, args| {
            let align = parse_quadding_arg(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_align(align);
            })?;
            Ok(Value::Undefined)
        })
        .method("getDefaultAppearance", 0, |this, scope, _| {
            let da = read_annot(this)?.default_appearance();
            default_appearance_to_js(scope, &da)
        })
        .method("setDefaultAppearance", 3, |this, scope, args| {
            let da = parse_default_appearance_args(scope, args)?;
            edit_annot(this, |e| {
                e.set_default_appearance(&da);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLanguage", 0, |this, _, _| {
            Ok(read_annot(this)?
                .language()
                .map_or(Value::Null, Value::String))
        })
        .method("setLanguage", 1, |this, scope, args| {
            let lang = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_language(&lang);
            })?;
            Ok(Value::Undefined)
        })
        .method("getLink", 0, |this, _, _| {
            let a = read_annot(this)?;
            let file = a.file();
            if let Some(act) = a
                .dict()
                .get("A")
                .and_then(|o| file.resolve(o).as_dict().cloned())
            {
                if let Some(uri) = act
                    .get("URI")
                    .and_then(|o| file.resolve(o).as_string().cloned())
                {
                    return Ok(Value::String(uri.to_text()));
                }
                if let Some(dest) = act.get("D") {
                    if let Some(s) = file.resolve(dest).as_string() {
                        return Ok(Value::String(format!("#{}", s.to_text())));
                    }
                    if let Some(n) = file.resolve(dest).as_name() {
                        return Ok(Value::String(format!("#{}", n.to_text())));
                    }
                }
            }
            if let Some(dest) = a.dict().get("Dest") {
                if let Some(s) = file.resolve(dest).as_string() {
                    return Ok(Value::String(format!("#{}", s.to_text())));
                }
                if let Some(n) = file.resolve(dest).as_name() {
                    return Ok(Value::String(format!("#{}", n.to_text())));
                }
                if let Some(arr) = file.resolve(dest).as_array()
                    && let Some(page_ref) = arr.first().and_then(PdfObject::as_reference)
                {
                    for idx in 0..file.page_count() {
                        if file.page(idx).ok().and_then(|p| p.id()) == Some(page_ref) {
                            return Ok(Value::String(format!("#page={}", idx + 1)));
                        }
                    }
                }
            }
            Ok(Value::Null)
        })
        .method("setLink", 1, |this, scope, args| {
            let first = arg(args, 0);
            if first.is_nullish() {
                edit_annot(this, |e| {
                    e.set_entry("A", None);
                    e.set_entry("Dest", None);
                })?;
                return Ok(Value::Undefined);
            }
            let uri = if let Value::Object(obj) = first
                && let Some(link) = scope.host_value::<JsLink>(obj)
            {
                match &link.0.target {
                    LinkTarget::Uri(u) => u.clone(),
                    LinkTarget::Internal(dest) => format!("#page={}", dest.page + 1),
                    LinkTarget::Named(n) => format!("#{n}"),
                    _ => String::new(),
                }
            } else {
                val_to_string(scope, first)?
            };

            if let Some(page_num) = uri
                .strip_prefix("#page=")
                .and_then(|s| s.parse::<usize>().ok())
            {
                let target_idx = page_num.saturating_sub(1);
                let target_ref = this
                    .doc
                    .borrow()
                    .edit
                    .file()
                    .page(target_idx)
                    .ok()
                    .and_then(|p| p.id());
                if let Some(pref) = target_ref {
                    let dest =
                        PdfObject::from(vec![PdfObject::Reference(pref), PdfObject::name("Fit")]);
                    edit_annot(this, |e| {
                        e.set_entry("A", None);
                        e.set_entry("Dest", Some(dest));
                    })?;
                    return Ok(Value::Undefined);
                }
            }
            if let Some(named) = uri.strip_prefix('#') {
                edit_annot(this, |e| {
                    e.set_entry("A", None);
                    e.set_entry("Dest", Some(PdfObject::String(PdfString::from_text(named))));
                })?;
                return Ok(Value::Undefined);
            }
            let mut action = Dict::new();
            action.set("Type", PdfObject::name("Action"));
            action.set("S", PdfObject::name("URI"));
            action.set("URI", PdfString::from_text(&uri));
            edit_annot(this, |e| {
                e.set_entry("Dest", None);
                e.set_entry("A", Some(PdfObject::from(action)));
            })?;
            Ok(Value::Undefined)
        })
        .method("getFilespec", 0, |this, scope, _| {
            let a = read_annot(this)?;
            let Some(spec) = a.attachment() else {
                return Ok(Value::Null);
            };
            let obj = scope.object()?;
            scope.set(&obj, "filename", &Value::String(spec.name.clone()))?;
            scope.set(
                &obj,
                "description",
                &spec
                    .description
                    .as_ref()
                    .map_or(Value::Null, |d| Value::String(d.clone())),
            )?;
            scope.set(
                &obj,
                "mimeType",
                &spec
                    .mime_type
                    .as_ref()
                    .map_or(Value::Null, |m| Value::String(m.clone())),
            )?;
            let size = spec.data(a.file()).map_or_else(
                || spec.size.unwrap_or(0) as usize,
                |decoded| decoded.data.len(),
            );
            scope.set(&obj, "size", &Value::Number(size as f64))?;
            Ok(Value::Object(obj))
        })
        .method("setFilespec", 1, |this, scope, args| {
            let first = arg(args, 0);
            if let Value::Object(obj) = first {
                let fname_val = scope.get(obj, "filename")?;
                let fname = val_to_string(scope, &fname_val)?;
                let desc_val = scope.get(obj, "description")?;
                let mime_val = scope.get(obj, "mimeType")?;
                let data_val = scope.get(obj, "data")?;
                let mut spec = FileSpec::default();
                spec.name = if fname.is_empty() {
                    "attachment.bin".to_owned()
                } else {
                    fname
                };
                if !desc_val.is_nullish() {
                    spec.description = Some(val_to_string(scope, &desc_val)?);
                }
                if !mime_val.is_nullish() {
                    spec.mime_type = Some(val_to_string(scope, &mime_val)?);
                }
                let bytes = if data_val.is_nullish() {
                    Vec::new()
                } else {
                    val_to_bytes(scope, &data_val)?
                };
                edit_annot(this, |e| {
                    e.set_attachment(&spec, &bytes);
                })?;
                return Ok(Value::Undefined);
            }
            let fname = val_to_string(scope, first)?;
            let mut spec = FileSpec::default();
            spec.name = fname;
            edit_annot(this, |e| {
                e.set_attachment(&spec, &[]);
            })?;
            Ok(Value::Undefined)
        })
        .method("setEmbeddedFile", 3, |this, scope, args| {
            let (filename, bytes, mime) = if args.len() >= 2 {
                let name = val_to_string(scope, &args[0])?;
                let data = val_to_bytes(scope, &args[1])?;
                let mt = if args.len() >= 3 && !args[2].is_nullish() {
                    Some(val_to_string(scope, &args[2])?)
                } else {
                    None
                };
                (name, data, mt)
            } else {
                let existing_name = read_annot(this)?
                    .attachment()
                    .map_or_else(|| "attachment.bin".to_owned(), |s| s.name);
                (existing_name, val_to_bytes(scope, arg(args, 0))?, None)
            };
            let mut spec = FileSpec::default();
            spec.name = if filename.is_empty() {
                "attachment.bin".to_owned()
            } else {
                filename
            };
            spec.mime_type = mime;
            edit_annot(this, |e| {
                e.set_attachment(&spec, &bytes);
            })?;
            Ok(Value::Undefined)
        })
        .method("getEmbeddedFile", 0, |this, scope, _| {
            let a = read_annot(this)?;
            let Some(spec) = a.attachment() else {
                return Ok(Value::Null);
            };
            let Some(decoded) = spec.data(a.file()) else {
                return Ok(Value::Null);
            };
            let bytes = decoded.data;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("getOverlayText", 0, |this, _, _| {
            Ok(Value::String(
                read_annot(this)?.overlay_text().unwrap_or_default(),
            ))
        })
        .method("setOverlayText", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            let repeat = if read_annot(this)?.repeats_overlay() {
                OverlayFill::Repeated
            } else {
                OverlayFill::Once
            };
            edit_annot(this, |e| {
                e.set_overlay((!text.is_empty()).then_some(text.as_str()), repeat);
            })?;
            Ok(Value::Undefined)
        })
        .method("getOverlayTextRepeat", 0, |this, _, _| {
            Ok(Value::Bool(read_annot(this)?.repeats_overlay()))
        })
        .method("setOverlayTextRepeat", 1, |this, _, args| {
            let repeat = if val_to_bool(arg(args, 0), false) {
                OverlayFill::Repeated
            } else {
                OverlayFill::Once
            };
            let existing = read_annot(this)?.overlay_text();
            edit_annot(this, |e| {
                e.set_overlay(existing.as_deref(), repeat);
            })?;
            Ok(Value::Undefined)
        })
        .method("hasStampImage", 0, |this, _, _| {
            let a = read_annot(this)?;
            let is_stamp_like = matches!(
                a.kind(),
                Some(AnnotationKind::Stamp | AnnotationKind::Watermark)
            );
            let custom = a.icon().as_deref() == Some("Image")
                || (is_stamp_like
                    && a.has_appearance()
                    && a.icon()
                        .as_deref()
                        .and_then(StandardStamp::from_name)
                        .is_none());
            Ok(Value::Bool(custom))
        })
        .method("setStampImage", 1, move |this, scope, args| {
            let first = arg(args, 0);
            let png_bytes = if let Value::Object(obj) = first {
                if let Some(img) = scope.host_value::<JsImage>(obj) {
                    let pm = img.to_pixmap()?;
                    let data = pixmap_to_image_data(&pm)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    rupdf_codec::image::encode::png(&data)
                        .map_err(|err| ScriptError::error(err.to_string()))?
                } else if let Some(pm) = scope.host_value::<JsPixmap>(obj) {
                    let snap = pm.snapshot()?;
                    let data = pixmap_to_image_data(&snap)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    rupdf_codec::image::encode::png(&data)
                        .map_err(|err| ScriptError::error(err.to_string()))?
                } else if let Some(buf) = scope.host_value::<JsBuffer>(obj) {
                    buf.bytes()
                } else {
                    val_to_bytes(scope, first)?
                }
            } else {
                let s = val_to_string(scope, first)?;
                if let Some(std_stamp) = StandardStamp::from_name(&s) {
                    let mut appearances = Appearances::new(LoaderOptions::default());
                    let mut guard = this.doc.borrow_mut();
                    let mut change = AnnotationEdit::new(&mut guard.edit, this.id)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    change
                        .set_stamp(&StampContent::Standard(std_stamp), &mut appearances)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    change
                        .finish(&mut appearances)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    appearances
                        .finish(&mut guard.edit)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    guard.unsaved_changes = true;
                    return Ok(Value::Undefined);
                }
                stamp_state.borrow().read_file(&s)?
            };

            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            let mut change = AnnotationEdit::new(&mut guard.edit, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            change
                .set_stamp(&StampContent::Image(png_bytes), &mut appearances)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            change
                .finish(&mut appearances)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("clearStampImage", 0, |this, _, _| {
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(this.id, |d| {
                    d.remove("AP");
                    d.remove("AS");
                    if d.get("Name")
                        .and_then(PdfObject::as_name)
                        .is_some_and(|n| n == "Image")
                    {
                        d.set("Name", PdfObject::name("Draft"));
                    }
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("hasAppearance", 0, |this, _, _| {
            Ok(Value::Bool(read_annot(this)?.has_appearance()))
        })
        .method("getAppearance", 2, |this, scope, args| {
            let kind = if args.is_empty() || args[0].is_nullish() {
                "N".to_owned()
            } else {
                let k = val_to_string(scope, &args[0])?;
                match k.trim().to_ascii_lowercase().as_str() {
                    "rollover" | "r" => "R".to_owned(),
                    "down" | "d" => "D".to_owned(),
                    _ => "N".to_owned(),
                }
            };
            let state_opt = if args.len() >= 2 && !args[1].is_nullish() {
                Some(val_to_string(scope, &args[1])?)
            } else {
                None
            };
            let a = read_annot(this)?;
            let file = a.file();
            let Some(ap_dict) = a
                .dict()
                .get("AP")
                .and_then(|o| file.resolve(o).as_dict().cloned())
            else {
                return Ok(Value::Null);
            };
            let Some(entry) = ap_dict.get(&kind) else {
                return Ok(Value::Null);
            };
            if let Some(st) = state_opt
                && let Some(sub) = file.resolve(entry).as_dict()
            {
                if let Some(sub_entry) = sub.get(&st) {
                    if let Some(id) = sub_entry.as_reference() {
                        return Ok(Value::Object(
                            scope.create(JsPdfObject::indirect(Rc::clone(&this.doc), id))?,
                        ));
                    }
                    return Ok(Value::Object(
                        scope.create(JsPdfObject::direct(sub_entry.clone()))?,
                    ));
                }
                return Ok(Value::Null);
            }
            if let Some(id) = entry.as_reference() {
                return Ok(Value::Object(
                    scope.create(JsPdfObject::indirect(Rc::clone(&this.doc), id))?,
                ));
            }
            Ok(Value::Object(
                scope.create(JsPdfObject::direct(entry.clone()))?,
            ))
        })
        .method("setAppearance", 3, |this, scope, args| {
            // Supports `setAppearance(pdfObj_or_stream_bytes)` or `setAppearance(kind, state, pdfObj_or_bytes)`
            let (ap_kind, ap_state, payload) = if args.len() >= 3 {
                let k = match val_to_string(scope, &args[0])?
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "rollover" | "r" => "R",
                    "down" | "d" => "D",
                    _ => "N",
                };
                let st = if args[1].is_nullish() {
                    None
                } else {
                    let s = val_to_string(scope, &args[1])?;
                    (!s.is_empty()).then_some(s)
                };
                (k, st, &args[2])
            } else {
                ("N", None, arg(args, 0))
            };

            let rect = read_annot(this)?.rect();
            let form_ref = if let Value::Object(obj) = payload
                && let Some(pdf_obj) = scope.host_value::<JsPdfObject>(obj)
            {
                match &pdf_obj.0 {
                    PdfObjectBacking::Indirect { id, .. } => *id,
                    _ => {
                        let resolved = pdf_obj.resolved();
                        this.doc.borrow_mut().edit.add(resolved)
                    }
                }
            } else {
                let stream_bytes = if let Value::Object(obj) = payload
                    && scope.host_value::<JsDisplayList>(obj).is_some()
                {
                    b"q Q".to_vec()
                } else {
                    val_to_bytes(scope, payload)?
                };
                let mut fdict = Dict::new();
                fdict.set("Type", PdfObject::name("XObject"));
                fdict.set("Subtype", PdfObject::name("Form"));
                fdict.set(
                    "BBox",
                    vec![
                        PdfObject::Int(0),
                        PdfObject::Int(0),
                        PdfObject::from(f64::from(rect.width().max(1.0))),
                        PdfObject::from(f64::from(rect.height().max(1.0))),
                    ],
                );
                this.doc
                    .borrow_mut()
                    .edit
                    .add(Stream::new(fdict, stream_bytes))
            };

            if ap_kind == "N" && ap_state.is_none() {
                edit_annot(this, |e| {
                    e.set_appearance(form_ref);
                })?;
            } else {
                let mut guard = this.doc.borrow_mut();
                let existing_ap = guard
                    .edit
                    .file()
                    .object(this.id)
                    .as_dict()
                    .and_then(|d| d.get("AP"))
                    .and_then(|o| guard.edit.file().resolve(o).as_dict().cloned())
                    .unwrap_or_default();
                let mut new_ap = existing_ap;
                if let Some(st_name) = ap_state {
                    let mut sub = new_ap
                        .get(ap_kind)
                        .and_then(|o| guard.edit.file().resolve(o).as_dict().cloned())
                        .unwrap_or_default();
                    sub.set(st_name.as_str(), form_ref);
                    new_ap.set(ap_kind, sub);
                } else {
                    new_ap.set(ap_kind, form_ref);
                }
                guard
                    .edit
                    .update_dict(this.id, |d| {
                        d.set("AP", new_ap);
                    })
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                guard.unsaved_changes = true;
            }
            Ok(Value::Undefined)
        })
        .method("clearAppearance", 0, |this, _, _| {
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(this.id, |d| {
                    d.remove("AP");
                    d.remove("AS");
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getAppearanceState", 0, |this, _, _| {
            Ok(read_annot(this)?
                .appearance_state()
                .map_or(Value::Null, Value::String))
        })
        .method("setAppearanceState", 1, |this, scope, args| {
            let st = val_to_string(scope, arg(args, 0))?;
            edit_annot(this, |e| {
                e.set_entry(
                    "AS",
                    (!st.is_empty()).then(|| PdfObject::Name(Name::new(st))),
                );
            })?;
            Ok(Value::Undefined)
        })
        .method("setRectFromQuadPoints", 0, |this, _, _| {
            let quads = read_annot(this)?.quads();
            if !quads.is_empty() {
                let bounds = quads
                    .iter()
                    .fold(Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
                let mut guard = this.doc.borrow_mut();
                guard
                    .edit
                    .update_dict(this.id, |d| {
                        d.set(
                            "Rect",
                            vec![
                                PdfObject::from(f64::from(bounds.x0)),
                                PdfObject::from(f64::from(bounds.y0)),
                                PdfObject::from(f64::from(bounds.x1)),
                                PdfObject::from(f64::from(bounds.y1)),
                            ],
                        );
                    })
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                guard.unsaved_changes = true;
            }
            Ok(Value::Undefined)
        })
        .method("transform", 1, |this, scope, args| {
            let m = val_to_matrix(scope, arg(args, 0))?;
            let a = read_annot(this)?;
            let new_rect = m.transform_rect(a.rect());
            let new_line = a
                .line()
                .map(|(p0, p1)| (m.transform_point(p0), m.transform_point(p1)));
            let new_callout: Vec<Point> = a
                .callout()
                .into_iter()
                .map(|p| m.transform_point(p))
                .collect();
            let new_verts: Vec<Point> = a
                .vertices()
                .into_iter()
                .map(|p| m.transform_point(p))
                .collect();
            let new_quads: Vec<Quad> = a.quads().into_iter().map(|q| m.transform_quad(q)).collect();
            let new_ink: Vec<Vec<Point>> = a
                .ink()
                .into_iter()
                .map(|stroke| stroke.into_iter().map(|p| m.transform_point(p)).collect())
                .collect();

            edit_annot(this, |e| {
                e.set_entry(
                    "Rect",
                    Some(PdfObject::from(vec![
                        PdfObject::from(f64::from(new_rect.x0)),
                        PdfObject::from(f64::from(new_rect.y0)),
                        PdfObject::from(f64::from(new_rect.x1)),
                        PdfObject::from(f64::from(new_rect.y1)),
                    ])),
                );
                if let Some((p0, p1)) = new_line {
                    e.set_line(p0, p1);
                }
                if !new_callout.is_empty() {
                    e.set_callout(&new_callout);
                }
                if !new_verts.is_empty() {
                    e.set_vertices(&new_verts);
                }
                if !new_quads.is_empty() {
                    e.set_quads(&new_quads);
                }
                if !new_ink.is_empty() {
                    e.set_ink(&new_ink);
                }
            })?;
            Ok(Value::Undefined)
        })
        .method("getReplyTo", 0, |this, scope, _| {
            let Some((target, _)) = read_annot(this)?.reply_to() else {
                return Ok(Value::Null);
            };
            Ok(Value::Object(scope.create(JsPdfAnnotation {
                doc: Rc::clone(&this.doc),
                page: this.page,
                id: target,
            })?))
        })
        .method("setReplyTo", 2, |this, scope, args| {
            let first = arg(args, 0);
            if first.is_nullish() {
                edit_annot(this, |e| {
                    e.set_reply_to(None);
                })?;
                return Ok(Value::Undefined);
            }
            let target_id = if let Value::Object(obj) = first {
                if let Some(other) = scope.host_value::<JsPdfAnnotation>(obj) {
                    other.id
                } else if let Some(pdf_obj) = scope.host_value::<JsPdfObject>(obj) {
                    match &pdf_obj.0 {
                        PdfObjectBacking::Indirect { id, .. } => *id,
                        _ => {
                            return Err(ScriptError::type_error("expected indirect PDFAnnotation"));
                        }
                    }
                } else {
                    return Err(ScriptError::type_error("expected a PDFAnnotation"));
                }
            } else {
                return Err(ScriptError::type_error("expected a PDFAnnotation"));
            };
            let kind = if val_to_string(scope, arg(args, 1))?.eq_ignore_ascii_case("group") {
                ReplyType::Group
            } else {
                ReplyType::Reply
            };
            edit_annot(this, |e| {
                e.set_reply_to(Some((target_id, kind)));
            })?;
            Ok(Value::Undefined)
        })
        .method("getReviewState", 0, |this, _, _| {
            Ok(read_annot(this)?
                .review_state()
                .map_or(Value::Null, |s| Value::String(s.name().to_owned())))
        })
        .method("setReviewState", 1, |this, scope, args| {
            let s = val_to_string(scope, arg(args, 0))?;
            let Some(st) = ReviewState::from_name(&s) else {
                return Err(ScriptError::range_error(format!(
                    "unknown review state {s:?}"
                )));
            };
            edit_annot(this, |e| {
                e.set_entry(
                    "State",
                    Some(PdfObject::String(PdfString::from_text(st.name()))),
                );
                e.set_entry(
                    "StateModel",
                    Some(PdfObject::String(PdfString::from_text(st.model()))),
                );
            })?;
            Ok(Value::Undefined)
        })
        .method("getLayer", 0, |this, scope, _| {
            let Some(oc_id) = read_annot(this)?.layer() else {
                return Ok(Value::Null);
            };
            Ok(Value::Object(scope.create(JsPdfObject::indirect(
                Rc::clone(&this.doc),
                oc_id,
            ))?))
        })
        .method("setLayer", 1, |this, scope, args| {
            let first = arg(args, 0);
            let layer_ref = if first.is_nullish() {
                None
            } else if let Value::Object(obj) = first
                && let Some(pdf_obj) = scope.host_value::<JsPdfObject>(obj)
                && let PdfObjectBacking::Indirect { id, .. } = &pdf_obj.0
            {
                Some(*id)
            } else {
                return Err(ScriptError::type_error(
                    "setLayer expects an indirect PDFObject or null",
                ));
            };
            edit_annot(this, |e| {
                e.set_layer(layer_ref);
            })?;
            Ok(Value::Undefined)
        })
        .method("eventEnter", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseEnter,
            )?))
        })
        .method("eventExit", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseExit,
            )?))
        })
        .method("eventDown", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseDown,
            )?))
        })
        .method("eventUp", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseUp,
            )?))
        })
        .method("eventFocus", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::Focus,
            )?))
        })
        .method("eventBlur", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::Blur,
            )?))
        })
        .method("applyRedaction", 0, |this, _, _| {
            let mut isolated_file = this.doc.borrow().edit.file().clone();
            // Keep only this redaction annotation active during `apply_redact_annotations` if
            // other redaction annotations exist on other pages, or apply redactions when this is
            // a Redact annotation.
            let target_is_redact = Annotation::find(&isolated_file, this.id)
                .ok()
                .and_then(|a| a.kind())
                == Some(AnnotationKind::Redact);
            if !target_is_redact {
                return Ok(Value::Bool(false));
            }
            // Temporarily convert any OTHER Redact annotations to non-Redact subtype, apply, and
            // restore them so only `this.id` is burned in!
            let mut preserved: Vec<ObjRef> = Vec::new();
            {
                let mut temp_edit = rupdf_pdf::syntax::Edit::new(&isolated_file);
                for p in 0..isolated_file.page_count() {
                    if let Ok(annots) = list_annotations(&isolated_file, p) {
                        for (idx, a) in annots.iter().enumerate() {
                            if a.kind() == Some(AnnotationKind::Redact)
                                && a.id() != Some(this.id)
                                && let Ok(oid) = make_editable(&mut temp_edit, p, idx)
                            {
                                let _ = temp_edit.update_dict(oid, |d| {
                                    d.set("Subtype", PdfObject::name("_DeferredRedact"));
                                });
                                preserved.push(oid);
                            }
                        }
                    }
                }
                if !preserved.is_empty() {
                    isolated_file = temp_edit.commit();
                }
            }
            let loader = Loader::new(isolated_file.clone(), LoaderOptions::default());
            let (mut redacted, _) = apply_redact_annotations(
                &isolated_file,
                &loader,
                &RedactOptions::default(),
                &CancelToken::new(),
            )
            .map_err(|err| ScriptError::error(err.to_string()))?;
            if !preserved.is_empty() {
                let mut restore_edit = rupdf_pdf::syntax::Edit::new(&redacted);
                for oid in preserved {
                    let _ = restore_edit.update_dict(oid, |d| {
                        d.set("Subtype", PdfObject::name("Redact"));
                    });
                }
                redacted = restore_edit.commit();
            }
            this.doc.borrow_mut().replace_file(redacted);
            Ok(Value::Bool(true))
        })
        .method("update", 0, |this, _, _| {
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            appearances
                .update(&mut guard.edit, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Bool(true))
        })
        .method("delete", 0, |this, _, _| {
            let mut guard = this.doc.borrow_mut();
            delete_annotation(&mut guard.edit, this.page, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("toDisplayList", 0, |this, scope, _| {
            let list = render_single_annot_display_list(&this.doc, this.page, this.id)?;
            Ok(Value::Object(scope.create(JsDisplayList::from_arc(list))?))
        })
        .method("toPixmap", 3, |this, scope, args| {
            render_annot_to_pixmap(&this.doc, this.page, this.id, scope, args)
        })
        .method("run", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let list = render_single_annot_display_list(&this.doc, this.page, this.id)?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object PDFAnnotation(page={}, obj={})]",
                this.page, this.id
            )))
        });

    runtime.register(&class)
}

fn widget_page_index(widget: &JsPdfWidget) -> Option<usize> {
    let file = widget.doc.borrow().edit.file().clone();
    let form = Form::new(&file);
    form.widget_page(widget.id).or_else(|| {
        form.find_by_id(widget.id)
            .and_then(|f| f.widgets().first().and_then(|w| w.page()))
    })
}

fn widget_as_annot(widget: &JsPdfWidget) -> Result<JsPdfAnnotation, ScriptError> {
    let page = widget_page_index(widget).unwrap_or(0);
    Ok(JsPdfAnnotation {
        doc: Rc::clone(&widget.doc),
        page,
        id: widget.id,
    })
}

fn parse_roots_arg(scope: &mut Scope<'_>, v: &Value) -> Result<Vec<Certificate>, ScriptError> {
    if v.is_nullish() {
        return Ok(Vec::new());
    }
    let bytes = val_to_bytes(scope, v)?;
    let mut certs = Certificate::all_from_pem(&bytes);
    if certs.is_empty()
        && let Ok(single) = Certificate::from_bytes(&bytes)
    {
        certs.push(single);
    }
    Ok(certs)
}

fn find_widget_signature_report(
    widget: &JsPdfWidget,
    roots: Vec<Certificate>,
) -> Result<Option<SignatureReport>, ScriptError> {
    let file = widget.doc.borrow().edit.file().clone();
    let form = Form::new(&file);
    let Some(field) = form.find_by_id(widget.id) else {
        return Ok(None);
    };
    if !field.is_signed() {
        return Ok(None);
    }
    let field_name = field.full_name().to_owned();
    let mut opts = VerifyOptions::default();
    opts.roots = roots;
    let reports =
        verify(&file, &opts).map_err(|err| ScriptError::error(format!("verify failed: {err}")))?;
    Ok(reports.into_iter().find(|r| r.field_name == field_name))
}

pub(crate) fn signature_report_to_js(
    scope: &mut Scope<'_>,
    rep: &SignatureReport,
) -> Result<Value, ScriptError> {
    let obj = scope.object()?;
    let sig_valid = rep.signature_check == SignatureCheck::Valid;
    let cov_ok = matches!(
        rep.coverage,
        ByteRangeCoverage::WholeFile | ByteRangeCoverage::SignedRevision { .. }
    );
    let cert_valid = rep.signer_certificate.as_ref().is_some_and(|c| {
        let (nb, na) = c.validity();
        c.may_sign() && rep.validation_time >= nb && rep.validation_time <= na
    });
    let incremental_change = rep.later_changes.has_changes;
    let allowed_changes = !incremental_change || rep.later_changes.allowed_by_locks;
    let valid = rep.digest_matches && sig_valid && cov_ok && cert_valid && allowed_changes;

    scope.set(&obj, "field", &Value::String(rep.field_name.clone()))?;
    scope.set(&obj, "valid", &Value::Bool(valid))?;
    scope.set(&obj, "digestMatches", &Value::Bool(rep.digest_matches))?;
    scope.set(&obj, "signatureValid", &Value::Bool(sig_valid))?;
    scope.set(&obj, "certificateValid", &Value::Bool(cert_valid))?;
    scope.set(
        &obj,
        "trusted",
        &Value::Bool(
            rep.chain
                .as_ref()
                .is_some_and(rupdf_pdf::protect::CertificateChain::leads_to_supplied_root),
        ),
    )?;
    scope.set(&obj, "incrementalChange", &Value::Bool(incremental_change))?;
    scope.set(&obj, "changesAllowed", &Value::Bool(allowed_changes))?;
    scope.set(&obj, "subfilter", &Value::String(rep.subfilter.clone()))?;
    scope.set(
        &obj,
        "signerName",
        &rep.signer_name
            .as_ref()
            .map_or(Value::Null, |s| Value::String(s.clone())),
    )?;
    scope.set(
        &obj,
        "reason",
        &rep.reason
            .as_ref()
            .map_or(Value::Null, |s| Value::String(s.clone())),
    )?;
    scope.set(
        &obj,
        "location",
        &rep.location
            .as_ref()
            .map_or(Value::Null, |s| Value::String(s.clone())),
    )?;
    scope.set(
        &obj,
        "signingTime",
        &rep.claimed_signing_time
            .map_or(Value::Null, |t| Value::Number(t as f64)),
    )?;
    scope.set(
        &obj,
        "warnings",
        &Value::Array(rep.warnings.iter().cloned().map(Value::String).collect()),
    )?;
    Ok(Value::Object(obj))
}

fn build_widget_text_layout(
    widget: &JsPdfWidget,
    scope: &mut Scope<'_>,
) -> Result<Value, ScriptError> {
    let (file, font_lib) = {
        let guard = widget.doc.borrow();
        (
            guard.edit.file().clone(),
            Arc::clone(&guard.file_state.borrow().font_library),
        )
    };
    let form = Form::new(&file);
    let field = form
        .find_by_id(widget.id)
        .ok_or_else(|| ScriptError::error("widget is not attached to a form field"))?;
    let annot =
        Annotation::find(&file, widget.id).map_err(|err| ScriptError::error(err.to_string()))?;
    let box_rect = annot.inner_rect();
    let da = field.default_appearance();
    let text = field.value().to_plain_string();
    let multiline = field.is_multiline();
    let is_comb = field.is_comb();
    let max_len = field.max_len().unwrap_or(0);
    let align = field.align();

    let font_size = if da.size > 0.0 {
        da.size
    } else if multiline {
        12.0
    } else {
        (box_rect.height() * 0.72).clamp(4.0, 24.0)
    };
    let font = font_lib
        .standard14(&da.font)
        .or_else(|| font_lib.find(&da.font, &FallbackQuery::default()))
        .or_else(|| font_lib.standard14("Helvetica"));

    let box_w = box_rect.width().max(1.0);
    let line_h = font_size * 1.15;

    let raw_lines: Vec<String> = if multiline {
        let mut wrapped = Vec::new();
        for para in text.split('\n') {
            if para.is_empty() {
                wrapped.push(String::new());
                continue;
            }
            let mut cur = String::new();
            let mut cur_w = 0.0_f32;
            for word in para.split_inclusive(char::is_whitespace) {
                let word_w: f32 = word
                    .chars()
                    .map(|ch| {
                        font.as_ref()
                            .and_then(|f| {
                                f.glyph_for_char(ch)
                                    .map(|g| f.advance(g, WritingMode::Horizontal))
                            })
                            .unwrap_or(0.5)
                            * font_size
                    })
                    .sum();
                if !cur.is_empty() && cur_w + word_w > box_w {
                    wrapped.push(cur.trim_end_matches('\r').to_owned());
                    cur = word.to_owned();
                    cur_w = word_w;
                } else {
                    cur.push_str(word);
                    cur_w += word_w;
                }
            }
            wrapped.push(cur.trim_end_matches('\r').to_owned());
        }
        wrapped
    } else {
        vec![text.replace(['\r', '\n'], " ")]
    };

    let mut js_lines = Vec::with_capacity(raw_lines.len());
    let mut max_line_w = 0.0_f32;

    for (line_idx, line_str) in raw_lines.iter().enumerate() {
        let top = (line_idx as f32) * line_h;
        let bottom = top + line_h;
        let baseline = top + font_size * 0.85;

        let advances: Vec<(char, f32)> = if is_comb && max_len > 0 {
            let cell_w = box_w / (max_len as f32);
            line_str
                .chars()
                .take(max_len)
                .map(|c| (c, cell_w))
                .collect()
        } else {
            line_str
                .chars()
                .map(|ch| {
                    let adv = font
                        .as_ref()
                        .and_then(|f| {
                            f.glyph_for_char(ch)
                                .map(|g| f.advance(g, WritingMode::Horizontal))
                        })
                        .unwrap_or(0.5)
                        * font_size;
                    (ch, adv)
                })
                .collect()
        };

        let line_w: f32 = advances.iter().map(|(_, a)| *a).sum();
        max_line_w = max_line_w.max(line_w);
        let mut x = match align {
            TextAlign::Left | TextAlign::Justify => 0.0,
            TextAlign::Center => ((box_w - line_w) * 0.5).max(0.0),
            TextAlign::Right => (box_w - line_w).max(0.0),
        };

        let mut js_chars = Vec::with_capacity(advances.len());
        for (idx, (ch, adv)) in advances.into_iter().enumerate() {
            let ch_obj = scope.object()?;
            scope.set(&ch_obj, "index", &Value::Number(idx as f64))?;
            scope.set(&ch_obj, "char", &Value::String(ch.to_string()))?;
            scope.set(&ch_obj, "x", &Value::Number(f64::from(x)))?;
            scope.set(&ch_obj, "width", &Value::Number(f64::from(adv)))?;
            let q = Quad::from_rect(Rect::new(
                box_rect.x0 + x,
                box_rect.y0 + top,
                box_rect.x0 + x + adv,
                box_rect.y0 + bottom,
            ));
            scope.set(&ch_obj, "quad", &quad_to_js_array(q))?;
            scope.set(&ch_obj, "rect", &rect_to_js_array(q.bounds()))?;
            js_chars.push(Value::Object(ch_obj));
            x += adv;
        }

        let line_obj = scope.object()?;
        scope.set(&line_obj, "index", &Value::Number(line_idx as f64))?;
        scope.set(&line_obj, "text", &Value::String(line_str.clone()))?;
        scope.set(&line_obj, "y", &Value::Number(f64::from(top)))?;
        scope.set(&line_obj, "top", &Value::Number(f64::from(top)))?;
        scope.set(&line_obj, "bottom", &Value::Number(f64::from(bottom)))?;
        scope.set(&line_obj, "baseline", &Value::Number(f64::from(baseline)))?;
        scope.set(&line_obj, "width", &Value::Number(f64::from(line_w)))?;
        scope.set(&line_obj, "height", &Value::Number(f64::from(line_h)))?;
        scope.set(&line_obj, "chars", &Value::Array(js_chars))?;
        js_lines.push(Value::Object(line_obj));
    }

    let total_h = (raw_lines.len() as f32) * line_h;
    let out = scope.object()?;
    scope.set(&out, "text", &Value::String(text))?;
    scope.set(&out, "width", &Value::Number(f64::from(max_line_w)))?;
    scope.set(&out, "height", &Value::Number(f64::from(total_h)))?;
    scope.set(&out, "fontSize", &Value::Number(f64::from(font_size)))?;
    scope.set(&out, "rect", &rect_to_js_array(box_rect))?;
    scope.set(&out, "lines", &Value::Array(js_lines))?;
    Ok(Value::Object(out))
}

fn register_pdf_widget(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPdfWidget>::new("PDFWidget")
        .constructor(0, |_, _| {
            Err(ScriptError::type_error(
                "PDFWidget cannot be constructed directly; use PDFPage.prototype.createWidget()",
            ))
        })
        // Delegated PDFAnnotation / page / geometry methods
        .method("getPage", 0, |this, scope, _| {
            let Some(page) = widget_page_index(this) else {
                return Ok(Value::Null);
            };
            Ok(Value::Object(scope.create(JsPdfPage {
                doc: Rc::clone(&this.doc),
                index: page,
            })?))
        })
        .method("boundPage", 0, |this, scope, _| {
            let Some(page) = widget_page_index(this) else {
                return Ok(Value::Null);
            };
            Ok(Value::Object(scope.create(JsPdfPage {
                doc: Rc::clone(&this.doc),
                index: page,
            })?))
        })
        .method("getObject", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsPdfObject::indirect(
                Rc::clone(&this.doc),
                this.id,
            ))?))
        })
        .method("getType", 0, |_, _, _| {
            Ok(Value::String("Widget".to_owned()))
        })
        .method("getFlags", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let a = Annotation::find(&file, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Number(f64::from(a.flags().bits())))
        })
        .method("setFlags", 1, |this, scope, args| {
            let bits = val_to_i32(scope, arg(args, 0), 0)? as u32;
            let annot = widget_as_annot(this)?;
            edit_annot(&annot, |e| {
                e.set_flags(AnnotationFlags::from_bits(bits));
            })?;
            Ok(Value::Undefined)
        })
        .method("getRect", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let annot = Annotation::find(&file, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(rect_to_js_array(annot.rect()))
        })
        .method("setRect", 1, |this, scope, args| {
            let r = val_to_rect(scope, arg(args, 0))?;
            let annot = widget_as_annot(this)?;
            edit_annot(&annot, |e| {
                e.set_rect(r);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBounds", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let annot = Annotation::find(&file, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(rect_to_js_array(annot.rect()))
        })
        .method("getBorder", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let annot = Annotation::find(&file, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Number(f64::from(annot.border().width)))
        })
        .method("setBorder", 1, |this, scope, args| {
            let w = val_to_f32(scope, arg(args, 0), 1.0)?.max(0.0);
            let annot = widget_as_annot(this)?;
            let mut border = read_annot(&annot)?.border();
            border.width = w;
            edit_annot(&annot, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getBorderWidth", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let annot = Annotation::find(&file, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Number(f64::from(annot.border().width)))
        })
        .method("setBorderWidth", 1, |this, scope, args| {
            let w = val_to_f32(scope, arg(args, 0), 1.0)?.max(0.0);
            let annot = widget_as_annot(this)?;
            let mut border = read_annot(&annot)?.border();
            border.width = w;
            edit_annot(&annot, |e| {
                e.set_border(&border);
            })?;
            Ok(Value::Undefined)
        })
        .method("getQuadding", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let q = form
                .find_by_id(this.id)
                .map_or(0, |f| align_to_quadding(f.align()));
            Ok(Value::Number(f64::from(q)))
        })
        .method("setQuadding", 1, |this, scope, args| {
            let align = parse_quadding_arg(scope, arg(args, 0))?;
            let q = align_to_quadding(align);
            let target_id = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file)
                    .find_by_id(this.id)
                    .and_then(|f| f.id())
                    .unwrap_or(this.id)
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(target_id, |d| {
                    d.set("Q", i64::from(q));
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let _ = appearances.update(&mut guard.edit, this.id);
            let _ = appearances.finish(&mut guard.edit);
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getDefaultAppearance", 0, |this, scope, _| {
            let file = this.doc.borrow().edit.file().clone();
            let da = Form::new(&file)
                .find_by_id(this.id)
                .map_or_else(DefaultAppearance::default, |f| f.default_appearance());
            default_appearance_to_js(scope, &da)
        })
        .method("setDefaultAppearance", 3, |this, scope, args| {
            let da = parse_default_appearance_args(scope, args)?;
            let da_str = da.to_string();
            let target_id = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file)
                    .find_by_id(this.id)
                    .and_then(|f| f.id())
                    .unwrap_or(this.id)
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(target_id, |d| {
                    d.set("DA", PdfString::from_text(&da_str));
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let _ = appearances.update(&mut guard.edit, this.id);
            let _ = appearances.finish(&mut guard.edit);
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        // Core PDFWidget methods
        .method("getFieldType", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let kind =
                form.find_by_id(this.id)
                    .and_then(|f| f.kind())
                    .map_or("Unknown", |k| match k {
                        FieldKind::PushButton => "Button",
                        FieldKind::CheckBox => "CheckBox",
                        FieldKind::RadioGroup => "RadioButton",
                        FieldKind::Text => "Text",
                        FieldKind::ComboBox => "ComboBox",
                        FieldKind::ListBox => "ListBox",
                        FieldKind::Signature => "Signature",
                    });
            Ok(Value::String(kind.to_owned()))
        })
        .method("getFieldFlags", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let bits = form.find_by_id(this.id).map_or(0, |f| f.flags().bits());
            Ok(Value::Number(f64::from(bits)))
        })
        .method("setFieldFlags", 1, |this, scope, args| {
            let bits = val_to_i32(scope, arg(args, 0), 0)? as u32;
            let target_id = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file)
                    .find_by_id(this.id)
                    .and_then(|f| f.id())
                    .unwrap_or(this.id)
            };
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(target_id, |d| {
                    d.set("Ff", i64::from(bits));
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getName", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let name = form
                .find_by_id(this.id)
                .map(|f| f.full_name().to_owned())
                .unwrap_or_default();
            Ok(Value::String(name))
        })
        .method("getLabel", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let label = form
                .find_by_id(this.id)
                .and_then(|f| f.alternate_name())
                .unwrap_or_default();
            Ok(Value::String(label))
        })
        .method("setLabel", 1, |this, scope, args| {
            let label = val_to_string(scope, arg(args, 0))?;
            let target_id = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file)
                    .find_by_id(this.id)
                    .and_then(|f| f.id())
                    .unwrap_or(this.id)
            };
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(target_id, |d| {
                    if label.is_empty() {
                        d.remove("TU");
                    } else {
                        d.set("TU", PdfString::from_text(&label));
                    }
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getValue", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let val = form
                .find_by_id(this.id)
                .map(|f| f.value().to_plain_string())
                .unwrap_or_default();
            Ok(Value::String(val))
        })
        .method("getDefaultValue", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            let val = form
                .find_by_id(this.id)
                .map(|f| f.default_value().to_plain_string())
                .unwrap_or_default();
            Ok(Value::String(val))
        })
        .method("setValue", 1, |this, scope, args| {
            let first = arg(args, 0);
            let field_kind = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file).find_by_id(this.id).and_then(|f| f.kind())
            };
            let new_val = match (field_kind, first) {
                (Some(FieldKind::CheckBox | FieldKind::RadioGroup), Value::Bool(b)) => {
                    FieldValue::Button(if *b {
                        "Yes".to_owned()
                    } else {
                        "Off".to_owned()
                    })
                }
                (Some(FieldKind::CheckBox | FieldKind::RadioGroup), other) => {
                    let s = val_to_string(scope, other)?;
                    FieldValue::Button(if s.is_empty() || s.eq_ignore_ascii_case("false") {
                        "Off".to_owned()
                    } else if s.eq_ignore_ascii_case("true") {
                        "Yes".to_owned()
                    } else {
                        s
                    })
                }
                (_, Value::Array(items)) => {
                    let mut choices = Vec::with_capacity(items.len());
                    for item in items {
                        choices.push(val_to_string(scope, item)?);
                    }
                    FieldValue::Choices(choices)
                }
                (_, other) => FieldValue::Text(val_to_string(scope, other)?),
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            let mut form_edit = FormEdit::new(&mut guard.edit);
            form_edit
                .set_value(
                    this.id,
                    &new_val,
                    WritePolicy::BypassReadOnly,
                    &mut appearances,
                )
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Bool(true))
        })
        .method("setTextValue", 1, |this, scope, args| {
            let val_str = val_to_string(scope, arg(args, 0))?;
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            let mut form_edit = FormEdit::new(&mut guard.edit);
            form_edit
                .set_value(
                    this.id,
                    &FieldValue::Text(val_str),
                    WritePolicy::BypassReadOnly,
                    &mut appearances,
                )
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Bool(true))
        })
        .method("setChoiceValue", 1, |this, scope, args| {
            let first = arg(args, 0);
            let value = if let Value::Array(items) = first {
                let mut list = Vec::with_capacity(items.len());
                for item in items {
                    list.push(val_to_string(scope, item)?);
                }
                FieldValue::Choices(list)
            } else if let Some(idx_f) = first.as_number()
                && idx_f.is_finite()
                && idx_f >= 0.0
            {
                let idx = idx_f.trunc() as usize;
                let file = this.doc.borrow().edit.file().clone();
                let export = Form::new(&file)
                    .find_by_id(this.id)
                    .and_then(|f| f.options().get(idx).map(|o| o.export.clone()))
                    .unwrap_or_else(|| idx.to_string());
                FieldValue::Text(export)
            } else {
                FieldValue::Text(val_to_string(scope, first)?)
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            let mut form_edit = FormEdit::new(&mut guard.edit);
            form_edit
                .set_value(
                    this.id,
                    &value,
                    WritePolicy::BypassReadOnly,
                    &mut appearances,
                )
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Bool(true))
        })
        .method("toggle", 0, |this, _, _| {
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            let mut form_edit = FormEdit::new(&mut guard.edit);
            let next = form_edit
                .toggle_button(this.id, WritePolicy::BypassReadOnly, &mut appearances)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Bool(!next.is_empty()))
        })
        .method("isChecked", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            Ok(Value::Bool(
                form.find_by_id(this.id).is_some_and(|f| f.is_checked()),
            ))
        })
        .method("isReadOnly", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let form = Form::new(&file);
            Ok(Value::Bool(
                form.find_by_id(this.id).is_some_and(|f| f.is_read_only()),
            ))
        })
        .method("setReadOnly", 1, |this, _, args| {
            let ro = val_to_bool(arg(args, 0), true);
            let (target_id, cur_flags) = {
                let file = this.doc.borrow().edit.file().clone();
                let form = Form::new(&file);
                let f = form.find_by_id(this.id);
                (
                    f.as_ref()
                        .and_then(rupdf_pdf::interactive::Field::id)
                        .unwrap_or(this.id),
                    f.map_or(FieldFlags::NONE, |field| field.flags()),
                )
            };
            let next_flags = if ro {
                cur_flags.with(FieldFlags::READ_ONLY)
            } else {
                cur_flags.without(FieldFlags::READ_ONLY)
            };
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(target_id, |d| {
                    d.set("Ff", i64::from(next_flags.bits()));
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("isRequired", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            Ok(Value::Bool(
                Form::new(&file)
                    .find_by_id(this.id)
                    .is_some_and(|f| f.is_required()),
            ))
        })
        .method("isComb", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            Ok(Value::Bool(
                Form::new(&file)
                    .find_by_id(this.id)
                    .is_some_and(|f| f.is_comb()),
            ))
        })
        .method("isMultiline", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            Ok(Value::Bool(
                Form::new(&file)
                    .find_by_id(this.id)
                    .is_some_and(|f| f.is_multiline()),
            ))
        })
        .method("isPassword", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            Ok(Value::Bool(
                Form::new(&file)
                    .find_by_id(this.id)
                    .is_some_and(|f| f.is_password()),
            ))
        })
        .method("isMultiSelect", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            Ok(Value::Bool(
                Form::new(&file)
                    .find_by_id(this.id)
                    .is_some_and(|f| f.is_multi_select()),
            ))
        })
        .method("isEditable", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            Ok(Value::Bool(
                Form::new(&file)
                    .find_by_id(this.id)
                    .is_some_and(|f| f.is_editable()),
            ))
        })
        .method("getMaxLen", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let max_len = Form::new(&file)
                .find_by_id(this.id)
                .and_then(|f| f.max_len())
                .unwrap_or(0);
            Ok(Value::Number(max_len as f64))
        })
        .method("setMaxLen", 1, |this, scope, args| {
            let max_len = val_to_usize(scope, arg(args, 0), 0)?;
            let target_id = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file)
                    .find_by_id(this.id)
                    .and_then(|f| f.id())
                    .unwrap_or(this.id)
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(target_id, |d| {
                    if max_len == 0 {
                        d.remove("MaxLen");
                    } else {
                        d.set("MaxLen", max_len as i64);
                    }
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let _ = appearances.update(&mut guard.edit, this.id);
            let _ = appearances.finish(&mut guard.edit);
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getOptions", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let opts: Vec<Value> = Form::new(&file)
                .find_by_id(this.id)
                .map(|f| {
                    f.options()
                        .into_iter()
                        .map(|o| Value::String(o.label))
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(opts))
        })
        .method("setOptions", 1, |this, scope, args| {
            let Value::Array(items) = arg(args, 0) else {
                return Err(ScriptError::type_error("setOptions requires an array"));
            };
            let mut opt_objs = Vec::with_capacity(items.len());
            for item in items {
                if let Value::Array(pair) = item
                    && pair.len() >= 2
                {
                    let exp = val_to_string(scope, &pair[0])?;
                    let lbl = val_to_string(scope, &pair[1])?;
                    let choice = ChoiceOption::with_export(exp, lbl);
                    opt_objs.push(PdfObject::from(vec![
                        PdfObject::String(PdfString::from_text(&choice.export)),
                        PdfObject::String(PdfString::from_text(&choice.label)),
                    ]));
                } else {
                    let lbl = val_to_string(scope, item)?;
                    opt_objs.push(PdfObject::String(PdfString::from_text(&lbl)));
                }
            }
            let target_id = {
                let file = this.doc.borrow().edit.file().clone();
                Form::new(&file)
                    .find_by_id(this.id)
                    .and_then(|f| f.id())
                    .unwrap_or(this.id)
            };
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            guard
                .edit
                .update_dict(target_id, |d| {
                    d.set("Opt", opt_objs);
                })
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let _ = appearances.update(&mut guard.edit, this.id);
            let _ = appearances.finish(&mut guard.edit);
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("getSelectedIndices", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let indices: Vec<Value> = Form::new(&file)
                .find_by_id(this.id)
                .map(|f| {
                    f.selected_indices()
                        .into_iter()
                        .map(|i| Value::Number(i as f64))
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(indices))
        })
        .method("isSigned", 0, |this, _, _| {
            let file = this.doc.borrow().edit.file().clone();
            let signed = Form::new(&file)
                .find_by_id(this.id)
                .is_some_and(|f| f.is_signed());
            Ok(Value::Bool(signed))
        })
        .method("sign", 2, |this, scope, args| {
            let Value::Object(signer_obj) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "PDFWidget.sign(signer, options?) requires a PDFPKCS7Signer",
                ));
            };
            let js_signer = scope
                .host_value::<JsPdfPkcs7Signer>(signer_obj)
                .ok_or_else(|| {
                    ScriptError::type_error("first argument must be a PDFPKCS7Signer")
                })?;
            let signer = Arc::clone(&js_signer.signer);

            let (file, field_name) = {
                let f = this.doc.borrow().edit.file().clone();
                let name = Form::new(&f)
                    .find_by_id(this.id)
                    .map(|field| field.full_name().to_owned())
                    .ok_or_else(|| ScriptError::error("widget is not a signature field"))?;
                (f, name)
            };

            let mut opts = SignOptions::default();
            opts.field_name = Some(field_name);
            opts.level = SignatureLevel::PadesBB;
            if let Value::Object(opt_obj) = arg(args, 1) {
                let reason = scope.get(opt_obj, "reason")?;
                if !reason.is_nullish() {
                    opts.reason = Some(val_to_string(scope, &reason)?);
                }
                let loc = scope.get(opt_obj, "location")?;
                if !loc.is_nullish() {
                    opts.location = Some(val_to_string(scope, &loc)?);
                }
                let contact = scope.get(opt_obj, "contact")?;
                if !contact.is_nullish() {
                    opts.contact = Some(val_to_string(scope, &contact)?);
                }
                let lvl = scope.get(opt_obj, "level")?;
                if !lvl.is_nullish() {
                    let s = val_to_string(scope, &lvl)?;
                    if s.eq_ignore_ascii_case("cms") || s.eq_ignore_ascii_case("pkcs7") {
                        opts.level = SignatureLevel::Cms;
                    }
                }
            }
            let signed_file = sign_document(&file, signer.as_ref(), &opts)
                .map_err(|err| ScriptError::error(format!("signing failed: {err}")))?;
            this.doc.borrow_mut().replace_signed_file(signed_file);
            Ok(Value::Bool(true))
        })
        .method("clearSignature", 0, |this, _, _| {
            let (file, field_name) = {
                let f = this.doc.borrow().edit.file().clone();
                let name = Form::new(&f)
                    .find_by_id(this.id)
                    .map(|field| field.full_name().to_owned())
                    .ok_or_else(|| ScriptError::error("widget is not a signature field"))?;
                (f, name)
            };
            let cleared = clear_signature(&file, &field_name)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            this.doc.borrow_mut().replace_file(cleared);
            Ok(Value::Undefined)
        })
        .method("checkDigest", 0, |this, _, _| {
            let Some(rep) = find_widget_signature_report(this, Vec::new())? else {
                return Ok(Value::Bool(false));
            };
            let cov_ok = matches!(
                rep.coverage,
                ByteRangeCoverage::WholeFile | ByteRangeCoverage::SignedRevision { .. }
            );
            Ok(Value::Bool(
                rep.digest_matches && rep.signature_check == SignatureCheck::Valid && cov_ok,
            ))
        })
        .method("checkCertificate", 1, |this, scope, args| {
            let roots = parse_roots_arg(scope, arg(args, 0))?;
            let require_trust = !roots.is_empty();
            let Some(rep) = find_widget_signature_report(this, roots)? else {
                return Ok(Value::Bool(false));
            };
            let Some(cert) = &rep.signer_certificate else {
                return Ok(Value::Bool(false));
            };
            let (nb, na) = cert.validity();
            let cert_ok = cert.may_sign() && rep.validation_time >= nb && rep.validation_time <= na;
            let trust_ok = !require_trust
                || rep
                    .chain
                    .as_ref()
                    .is_some_and(rupdf_pdf::protect::CertificateChain::leads_to_supplied_root);
            Ok(Value::Bool(cert_ok && trust_ok))
        })
        .method("incrementalChangeSinceSigning", 0, |this, _, _| {
            let Some(rep) = find_widget_signature_report(this, Vec::new())? else {
                return Ok(Value::Bool(false));
            };
            Ok(Value::Bool(rep.later_changes.has_changes))
        })
        .method("verify", 1, |this, scope, args| {
            let roots = parse_roots_arg(scope, arg(args, 0))?;
            let Some(rep) = find_widget_signature_report(this, roots)? else {
                let obj = scope.object()?;
                scope.set(&obj, "valid", &Value::Bool(false))?;
                scope.set(&obj, "signed", &Value::Bool(false))?;
                return Ok(Value::Object(obj));
            };
            signature_report_to_js(scope, &rep)
        })
        .method("layoutTextWidget", 0, |this, scope, _| {
            build_widget_text_layout(this, scope)
        })
        .method("textLayout", 0, |this, scope, _| {
            build_widget_text_layout(this, scope)
        })
        .method("editingState", 0, |this, _, _| {
            let editing = this.doc.borrow().editing_widgets.contains(&this.id);
            Ok(Value::Bool(editing))
        })
        .method("setEditingState", 1, |this, _, args| {
            let on = val_to_bool(arg(args, 0), false);
            let mut guard = this.doc.borrow_mut();
            if on {
                guard.editing_widgets.insert(this.id);
            } else {
                guard.editing_widgets.remove(&this.id);
            }
            Ok(Value::Undefined)
        })
        .method("eventEnter", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseEnter,
            )?))
        })
        .method("eventExit", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseExit,
            )?))
        })
        .method("eventDown", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseDown,
            )?))
        })
        .method("eventUp", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::MouseUp,
            )?))
        })
        .method("eventFocus", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::Focus,
            )?))
        })
        .method("eventBlur", 0, |this, _, _| {
            Ok(Value::Bool(trigger_annot_or_widget_event(
                &this.doc,
                this.id,
                AnnotActionKind::Blur,
            )?))
        })
        .method("update", 0, |this, _, _| {
            let mut appearances = Appearances::new(LoaderOptions::default());
            let mut guard = this.doc.borrow_mut();
            appearances
                .update(&mut guard.edit, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            appearances
                .finish(&mut guard.edit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Bool(true))
        })
        .method("delete", 0, |this, _, _| {
            let Some(page) = widget_page_index(this) else {
                return Err(ScriptError::error("widget is not attached to a page"));
            };
            let mut guard = this.doc.borrow_mut();
            delete_annotation(&mut guard.edit, page, this.id)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            guard.unsaved_changes = true;
            Ok(Value::Undefined)
        })
        .method("toDisplayList", 0, |this, scope, _| {
            let page = widget_page_index(this).unwrap_or(0);
            let list = render_single_annot_display_list(&this.doc, page, this.id)?;
            Ok(Value::Object(scope.create(JsDisplayList::from_arc(list))?))
        })
        .method("toPixmap", 3, |this, scope, args| {
            let page = widget_page_index(this).unwrap_or(0);
            render_annot_to_pixmap(&this.doc, page, this.id, scope, args)
        })
        .method("run", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let page = widget_page_index(this).unwrap_or(0);
            let list = render_single_annot_display_list(&this.doc, page, this.id)?;
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!("[object PDFWidget({})]", this.id)))
        });

    runtime.register(&class)
}
