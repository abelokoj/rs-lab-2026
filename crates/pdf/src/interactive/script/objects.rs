//! Acrobat `JavaScript` host classes: `Doc`, `Field`, `Event`, and `Annot`, plus `app` document
//! hooks.

use std::cell::RefCell;
use std::rc::Rc;

use rupdf_core::Rect;
use rupdf_js::{Class, Scope, ScriptError, Value};

use super::host::{ActionEffect, MailRequest, PrintRequest, SubmitRequest};
use super::state::{
    EngineState, JsAnnot, JsDoc, JsEvent, JsField, color_from_js, color_to_js, js_value_to_string,
    text_to_js_value,
};
use crate::interactive::annotation::{Annotation, annotations};
use crate::interactive::annotation_edit::{AnnotationEdit, delete_annotation};
use crate::interactive::form::{
    AppearanceCharacteristics, CaptionLayout, ChoiceOption, Field, FieldEdit, FieldKind,
    FieldValue, Form, FormEdit, ResetScope, SubmitFlags, SubmitFormat, SubmitOptions, WritePolicy,
    submit_data,
};
use crate::interactive::read;
use crate::interactive::style::{
    AnnotationFlags, Border, BorderStyle, Color, DefaultAppearance, FieldFlags, Highlight,
    TextAlign,
};
use crate::syntax::{Dict, File, ObjRef, Object};

/// Installs `execMenuItem` on the global `app` object installed by `Runtime::install_acrobat`.
pub(super) fn extend_app(
    scope: &mut Scope<'_>,
    state: Rc<RefCell<EngineState>>,
) -> Result<(), ScriptError> {
    let global = scope.global();
    let Value::Object(app) = scope.get(&global, "app")? else {
        return Ok(());
    };
    let exec_menu = scope.function("execMenuItem", 1, move |scope, args| {
        let item = args
            .first()
            .map(|v| js_value_to_string(scope, v))
            .transpose()?
            .unwrap_or_default();
        let host = state.borrow().host.clone();
        host.exec_menu_item(&item)?;
        state
            .borrow_mut()
            .effects
            .push(ActionEffect::MenuItem(item));
        Ok(Value::Undefined)
    })?;
    scope.set(&app, "execMenuItem", &Value::Object(exec_menu))
}

/// Builds the global `Doc` class (`this` in document and form scripts).
pub(super) fn doc_class() -> Class<JsDoc> {
    Class::<JsDoc>::new("Doc")
        .property("numPages", |doc, _| {
            let count = doc.state.borrow().file().page_count();
            Ok(Value::Number(count as f64))
        })
        .writable(
            "pageNum",
            |doc, _| Ok(Value::Number(doc.state.borrow().current_page as f64)),
            |doc, scope, value| {
                let target = scope.to_number(value)?;
                if !target.is_finite() || target < 0.0 {
                    return Err(ScriptError::range_error("pageNum out of range"));
                }
                let page = target.trunc() as usize;
                let count = doc.state.borrow().file().page_count();
                if page >= count {
                    return Err(ScriptError::range_error("pageNum out of range"));
                }
                let host = doc.state.borrow().host.clone();
                host.go_to_page(page)?;
                let mut state = doc.state.borrow_mut();
                state.current_page = page;
                state.effects.push(ActionEffect::GoToPage(page));
                Ok(())
            },
        )
        .property("numFields", |doc, _| {
            let count = Form::new(doc.state.borrow().file()).fields().len();
            Ok(Value::Number(count as f64))
        })
        .writable(
            "calculate",
            |doc, _| Ok(Value::Bool(doc.state.borrow().calculate)),
            |doc, _, value| {
                doc.state.borrow_mut().calculate = value.is_truthy();
                Ok(())
            },
        )
        .writable(
            "delay",
            |doc, _| Ok(Value::Bool(doc.state.borrow().delay)),
            |doc, _, value| {
                let delayed = value.is_truthy();
                let mut state = doc.state.borrow_mut();
                state.delay = delayed;
                if !delayed {
                    let _ = state.flush_appearances();
                }
                Ok(())
            },
        )
        .writable(
            "dirty",
            |doc, _| Ok(Value::Bool(doc.state.borrow().dirty)),
            |doc, _, value| {
                doc.state.borrow_mut().dirty = value.is_truthy();
                Ok(())
            },
        )
        .property("title", |doc, _| Ok(info_entry(&doc.state, "Title")))
        .property("author", |doc, _| Ok(info_entry(&doc.state, "Author")))
        .property("subject", |doc, _| Ok(info_entry(&doc.state, "Subject")))
        .property("keywords", |doc, _| Ok(info_entry(&doc.state, "Keywords")))
        .property("creator", |doc, _| Ok(info_entry(&doc.state, "Creator")))
        .property("producer", |doc, _| Ok(info_entry(&doc.state, "Producer")))
        .property("info", |doc, scope| {
            let entries: Vec<(&str, String)> = {
                let state = doc.state.borrow();
                let file = state.file();
                let info = file.get(file.trailer(), "Info");
                let dict = info.as_dict().cloned().unwrap_or_default();
                [
                    "Title",
                    "Author",
                    "Subject",
                    "Keywords",
                    "Creator",
                    "Producer",
                    "CreationDate",
                    "ModDate",
                ]
                .into_iter()
                .map(|key| (key, read::text(file, &dict, key).unwrap_or_default()))
                .collect()
            };
            let obj = scope.object()?;
            for (key, value) in entries {
                scope.set(&obj, key, &Value::String(value))?;
            }
            Ok(Value::Object(obj))
        })
        .property("documentFileName", |doc, _| {
            let host = doc.state.borrow().host.clone();
            Ok(Value::String(host.document_file_name()))
        })
        .property("path", |doc, _| {
            let host = doc.state.borrow().host.clone();
            Ok(Value::String(host.document_path()))
        })
        .property("URL", |doc, _| {
            let host = doc.state.borrow().host.clone();
            Ok(Value::String(host.document_url()))
        })
        .property("xfa", |doc, _| {
            let has_xfa = Form::new(doc.state.borrow().file()).has_xfa();
            Ok(if has_xfa {
                Value::Bool(true)
            } else {
                Value::Null
            })
        })
        .method("getField", 1, |doc, scope, args| {
            let name = match args.first() {
                Some(v) if !v.is_nullish() => scope.to_text(v)?,
                _ => return Ok(Value::Null),
            };
            let exists = {
                let state = doc.state.borrow();
                let form = Form::new(state.file());
                form.find(&name).is_some() || !form.fields_with_prefix(&name).is_empty()
            };
            if !exists {
                return Ok(Value::Null);
            }
            let obj = scope.create(JsField {
                state: doc.state.clone(),
                name,
                delay: Rc::new(RefCell::new(false)),
            })?;
            Ok(Value::Object(obj))
        })
        .method("getNthFieldName", 1, |doc, scope, args| {
            let index = scope.to_number(args.first().unwrap_or(&Value::Undefined))?;
            if !index.is_finite() || index < 0.0 {
                return Err(ScriptError::range_error("field index out of range"));
            }
            let fields = Form::new(doc.state.borrow().file()).fields();
            let field = fields
                .get(index.trunc() as usize)
                .ok_or_else(|| ScriptError::range_error("field index out of range"))?;
            Ok(Value::String(field.full_name().to_owned()))
        })
        .method("resetForm", 1, |doc, scope, args| {
            let names = match args.first() {
                None | Some(Value::Undefined | Value::Null) => None,
                Some(Value::String(one)) => Some(vec![one.clone()]),
                Some(Value::Array(items)) => {
                    let mut list = Vec::with_capacity(items.len());
                    for item in items {
                        list.push(scope.to_text(item)?);
                    }
                    Some(list)
                }
                Some(other) => Some(vec![scope.to_text(other)?]),
            };
            let mut state = doc.state.borrow_mut();
            let state_ref = &mut *state;
            let reset_names = match &names {
                None => FormEdit::new(&mut state_ref.edit)
                    .reset(ResetScope::All, &mut state_ref.appearances)
                    .map_err(|e| ScriptError::error(e.to_string()))?,
                Some(list) => {
                    let refs: Vec<&str> = list.iter().map(String::as_str).collect();
                    FormEdit::new(&mut state_ref.edit)
                        .reset(ResetScope::Include(&refs), &mut state_ref.appearances)
                        .map_err(|e| ScriptError::error(e.to_string()))?
                }
            };
            // Clear cached formatted display values for reset fields and trigger recalc.
            let form = Form::new(state_ref.edit.file());
            for name in &reset_names {
                if let Some(id) = form.find(name).and_then(|f| f.id()) {
                    state_ref.formatted.remove(&id.number);
                    state_ref.script_changed_fields.push(id);
                }
            }
            state_ref.dirty = true;
            if state_ref.calculate {
                state_ref.pending_recalc = true;
            }
            Ok(Value::Undefined)
        })
        .method("calculateNow", 0, |doc, _, _| {
            doc.state.borrow_mut().pending_recalc = true;
            Ok(Value::Undefined)
        })
        .method("submitForm", 1, |doc, scope, args| {
            let (url, format, flags, field_names) = parse_submit_args(scope, args)?;
            let data = {
                let state = doc.state.borrow();
                let refs: Option<Vec<&str>> = field_names
                    .as_ref()
                    .map(|list| list.iter().map(String::as_str).collect());
                let options = SubmitOptions {
                    format,
                    target_url: (!url.is_empty()).then_some(url.as_str()),
                    fields: refs.as_deref(),
                    flags,
                };
                submit_data(state.file(), &options)
                    .map_err(|e| ScriptError::error(e.to_string()))?
            };
            let request = SubmitRequest { url, data };
            let host = doc.state.borrow().host.clone();
            host.submit_form(&request)?;
            doc.state
                .borrow_mut()
                .effects
                .push(ActionEffect::Submit(request));
            Ok(Value::Undefined)
        })
        .method("print", 0, |doc, scope, args| {
            let request = parse_print_args(scope, args)?;
            let host = doc.state.borrow().host.clone();
            host.print(&request)?;
            doc.state
                .borrow_mut()
                .effects
                .push(ActionEffect::Print(request));
            Ok(Value::Undefined)
        })
        .method("mailDoc", 0, |doc, scope, args| {
            let request = parse_mail_args(scope, args, false, &doc.state)?;
            let host = doc.state.borrow().host.clone();
            host.mail(&request)?;
            doc.state
                .borrow_mut()
                .effects
                .push(ActionEffect::Mail(request));
            Ok(Value::Undefined)
        })
        .method("mailForm", 0, |doc, scope, args| {
            let request = parse_mail_args(scope, args, true, &doc.state)?;
            let host = doc.state.borrow().host.clone();
            host.mail(&request)?;
            doc.state
                .borrow_mut()
                .effects
                .push(ActionEffect::Mail(request));
            Ok(Value::Undefined)
        })
        .method("gotoNamedDest", 1, |doc, scope, args| {
            let name = args
                .first()
                .map(|v| js_value_to_string(scope, v))
                .transpose()?
                .unwrap_or_default();
            let host = doc.state.borrow().host.clone();
            host.go_to_named_dest(&name)?;
            doc.state
                .borrow_mut()
                .effects
                .push(ActionEffect::GoToNamedDest(name));
            Ok(Value::Undefined)
        })
        .method("getPageBox", 2, |doc, scope, args| {
            let box_name = match args.first() {
                Some(v) if !v.is_nullish() => scope.to_text(v)?,
                _ => "Crop".to_owned(),
            };
            let page_index = match args.get(1) {
                Some(v) if !v.is_nullish() => scope.to_number(v)?.max(0.0).trunc() as usize,
                _ => doc.state.borrow().current_page,
            };
            let rect = {
                let state = doc.state.borrow();
                let file = state.file();
                let page = file
                    .page(page_index)
                    .map_err(|_| ScriptError::range_error("page out of range"))?;
                let key = match box_name.as_str() {
                    "Media" => "MediaBox",
                    "Bleed" => "BleedBox",
                    "Trim" => "TrimBox",
                    "Art" => "ArtBox",
                    _ => "CropBox",
                };
                page.attribute(key)
                    .and_then(|obj| {
                        let nums = read::numbers(file, obj);
                        let [x0, y0, x1, y1] = *nums.first_chunk::<4>()?;
                        Some(Rect::new(x0, y0, x1, y1))
                    })
                    .unwrap_or_else(|| {
                        if box_name == "Media" {
                            page.media_box(file)
                        } else {
                            page.crop_box(file)
                        }
                    })
            };
            // Acrobat returns [ulx, uly, lrx, lry].
            Ok(Value::Array(vec![
                Value::Number(f64::from(rect.x0)),
                Value::Number(f64::from(rect.y1)),
                Value::Number(f64::from(rect.x1)),
                Value::Number(f64::from(rect.y0)),
            ]))
        })
        .method("getPageRotation", 1, |doc, scope, args| {
            let page_index = match args.first() {
                Some(v) if !v.is_nullish() => scope.to_number(v)?.max(0.0).trunc() as usize,
                _ => doc.state.borrow().current_page,
            };
            let rot = {
                let state = doc.state.borrow();
                let file = state.file();
                let page = file
                    .page(page_index)
                    .map_err(|_| ScriptError::range_error("page out of range"))?;
                page.geometry(file).rotation()
            };
            Ok(Value::Number(f64::from(rot)))
        })
        .method("getAnnots", 1, |doc, scope, args| {
            let target_page = match args.first() {
                None | Some(Value::Undefined | Value::Null) => None,
                Some(Value::Object(opts)) => match scope.get(opts, "nPage")? {
                    Value::Number(n) if n.is_finite() && n >= 0.0 => Some(n.trunc() as usize),
                    _ => None,
                },
                Some(v) => {
                    let n = scope.to_number(v)?;
                    (n.is_finite() && n >= 0.0).then_some(n.trunc() as usize)
                }
            };
            let items: Vec<(usize, ObjRef)> = {
                let state = doc.state.borrow();
                let file = state.file();
                let range = match target_page {
                    Some(p) => p..(p + 1).min(file.page_count()),
                    None => 0..file.page_count(),
                };
                let mut found = Vec::new();
                for p in range {
                    if let Ok(list) = annotations(file, p) {
                        for annot in list {
                            if let Some(id) = annot.id() {
                                found.push((p, id));
                            }
                        }
                    }
                }
                found
            };
            if items.is_empty() {
                return Ok(Value::Null);
            }
            let mut objects = Vec::with_capacity(items.len());
            for (page, id) in items {
                let obj = scope.create(JsAnnot {
                    state: doc.state.clone(),
                    page,
                    id,
                })?;
                objects.push(Value::Object(obj));
            }
            Ok(Value::Array(objects))
        })
        .method("getAnnot", 2, |doc, scope, args| {
            let page = scope.to_number(args.first().unwrap_or(&Value::Undefined))?;
            if !page.is_finite() || page < 0.0 {
                return Ok(Value::Null);
            }
            let page = page.trunc() as usize;
            let name = args
                .get(1)
                .map(|v| js_value_to_string(scope, v))
                .transpose()?
                .unwrap_or_default();
            let found = {
                let state = doc.state.borrow();
                annotations(state.file(), page).ok().and_then(|list| {
                    list.into_iter()
                        .find(|a| a.name().as_deref() == Some(name.as_str()))
                        .and_then(|a| a.id())
                })
            };
            match found {
                Some(id) => Ok(Value::Object(scope.create(JsAnnot {
                    state: doc.state.clone(),
                    page,
                    id,
                })?)),
                None => Ok(Value::Null),
            }
        })
        .method("addField", 4, |doc, scope, args| {
            let name = scope.to_text(args.first().unwrap_or(&Value::Undefined))?;
            let kind_str = scope.to_text(args.get(1).unwrap_or(&Value::Undefined))?;
            let page = scope.to_number(args.get(2).unwrap_or(&Value::Undefined))?;
            if !page.is_finite() || page < 0.0 {
                return Err(ScriptError::range_error("invalid page index"));
            }
            let rect = rect_from_js(scope, args.get(3).unwrap_or(&Value::Undefined))?;
            let kind = match kind_str.as_str() {
                "button" => FieldKind::PushButton,
                "checkbox" => FieldKind::CheckBox,
                "radiobutton" => FieldKind::RadioGroup,
                "text" => FieldKind::Text,
                "combobox" => FieldKind::ComboBox,
                "listbox" => FieldKind::ListBox,
                "signature" => FieldKind::Signature,
                _ => return Err(ScriptError::type_error("unknown field type")),
            };
            {
                let mut state = doc.state.borrow_mut();
                let state_ref = &mut *state;
                FormEdit::new(&mut state_ref.edit)
                    .create_field(
                        page.trunc() as usize,
                        &name,
                        kind,
                        rect,
                        &mut state_ref.appearances,
                    )
                    .map_err(|e| ScriptError::error(e.to_string()))?;
                state_ref.dirty = true;
            }
            let obj = scope.create(JsField {
                state: doc.state.clone(),
                name,
                delay: Rc::new(RefCell::new(false)),
            })?;
            Ok(Value::Object(obj))
        })
        .method("removeField", 1, |doc, scope, args| {
            let name = scope.to_text(args.first().unwrap_or(&Value::Undefined))?;
            let mut state = doc.state.borrow_mut();
            let id = Form::new(state.file()).find(&name).and_then(|f| f.id());
            if let Some(id) = id {
                FormEdit::new(&mut state.edit)
                    .delete_field(id)
                    .map_err(|e| ScriptError::error(e.to_string()))?;
                state.formatted.remove(&id.number);
                state.dirty = true;
            }
            Ok(Value::Undefined)
        })
        .method("syncAnnotScan", 0, |_, _, _| Ok(Value::Undefined))
}

/// Builds the Acrobat `Field` class.
pub(super) fn field_class() -> Class<JsField> {
    Class::<JsField>::new("Field")
        .property("name", |field, _| Ok(Value::String(field.name.clone())))
        .property("doc", |_, scope| Ok(Value::Object(scope.global())))
        .property("type", |field, _| {
            let kind = resolve_field(&field.state, &field.name)
                .and_then(|f| f.kind())
                .map_or("", FieldKind::js_name);
            Ok(Value::String(kind.to_owned()))
        })
        .property("page", |field, _| {
            let pages: Vec<usize> = resolve_field(&field.state, &field.name)
                .map(|f| f.widgets().iter().filter_map(|w| w.page()).collect())
                .unwrap_or_default();
            Ok(match pages.as_slice() {
                [] => Value::Number(-1.0),
                [single] => Value::Number(*single as f64),
                many => Value::Array(many.iter().map(|&p| Value::Number(p as f64)).collect()),
            })
        })
        .writable(
            "value",
            |field, _| {
                let Some(f) = resolve_field(&field.state, &field.name) else {
                    return Ok(Value::String(String::new()));
                };
                Ok(field_value_to_js(&f.value()))
            },
            |field, scope, value| {
                let parsed = js_to_field_value(scope, value)?;
                let mut state = field.state.borrow_mut();
                let state_ref = &mut *state;
                let Some(f) = Form::new(state_ref.file()).find(&field.name) else {
                    return Ok(());
                };
                let Some(fid) = f.id() else {
                    return Ok(());
                };
                let _ = FormEdit::new(&mut state_ref.edit).set_value(
                    fid,
                    &parsed,
                    WritePolicy::BypassReadOnly,
                    &mut state_ref.appearances,
                );
                state_ref.formatted.remove(&fid.number);
                state_ref.dirty = true;
                state_ref.mark_field_dirty(fid);
                if !state_ref.script_changed_fields.contains(&fid) {
                    state_ref.script_changed_fields.push(fid);
                }
                if state_ref.calculate {
                    state_ref.pending_recalc = true;
                }
                Ok(())
            },
        )
        .property("valueAsString", |field, _| {
            let text = resolve_field(&field.state, &field.name)
                .map(|f| f.value().to_plain_string())
                .unwrap_or_default();
            Ok(Value::String(text))
        })
        .writable(
            "defaultValue",
            |field, _| {
                let val = resolve_field(&field.state, &field.name)
                    .map(|f| field_value_to_js(&f.default_value()))
                    .unwrap_or(Value::String(String::new()));
                Ok(val)
            },
            |field, scope, value| {
                let parsed = js_to_field_value(scope, value)?;
                with_field_edit(&field.state, &field.name, |fe| {
                    fe.set_default_value(&parsed);
                })
            },
        )
        .writable(
            "richValue",
            |field, _| {
                let val = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.rich_value().map(str::to_owned))
                    .unwrap_or_default();
                Ok(Value::String(val))
            },
            |field, scope, value| {
                let text = js_value_to_string(scope, value)?;
                let mut state = field.state.borrow_mut();
                if let Some(fid) = Form::new(state.file())
                    .find(&field.name)
                    .and_then(|f| f.id())
                {
                    let _ = state.edit.update_dict(fid, |d| {
                        if text.is_empty() {
                            d.remove("RV");
                        } else {
                            d.set("RV", read::text_object(&text));
                        }
                    });
                    state.mark_field_dirty(fid);
                }
                Ok(())
            },
        )
        .writable(
            "exportValues",
            |field, _| {
                let values = resolve_field(&field.state, &field.name)
                    .map(|f| f.export_values())
                    .unwrap_or_default();
                Ok(Value::Array(
                    values.into_iter().map(Value::String).collect(),
                ))
            },
            |field, scope, value| {
                let Value::Array(items) = value else {
                    return Err(ScriptError::type_error("exportValues must be an array"));
                };
                let mut strings = Vec::with_capacity(items.len());
                for item in items {
                    strings.push(scope.to_text(item)?);
                }
                let refs: Vec<&str> = strings.iter().map(String::as_str).collect();
                with_field_edit(&field.state, &field.name, |fe| {
                    fe.set_export_values(&refs);
                })
            },
        )
        .writable(
            "currentValueIndices",
            |field, _| {
                let indices = resolve_field(&field.state, &field.name)
                    .map(|f| f.selected_indices())
                    .unwrap_or_default();
                Ok(match indices.as_slice() {
                    [] => Value::Number(-1.0),
                    [one] => Value::Number(*one as f64),
                    many => Value::Array(many.iter().map(|&i| Value::Number(i as f64)).collect()),
                })
            },
            |field, scope, value| {
                let indices: Vec<usize> = match value {
                    Value::Number(n) if *n < 0.0 => Vec::new(),
                    Value::Number(n) => vec![n.trunc() as usize],
                    Value::Array(items) => {
                        let mut list = Vec::with_capacity(items.len());
                        for item in items {
                            let n = scope.to_number(item)?;
                            if n.is_finite() && n >= 0.0 {
                                list.push(n.trunc() as usize);
                            }
                        }
                        list
                    }
                    _ => Vec::new(),
                };
                let mut state = field.state.borrow_mut();
                let state_ref = &mut *state;
                if let Some(fid) = Form::new(state_ref.file())
                    .find(&field.name)
                    .and_then(|f| f.id())
                {
                    let _ = FormEdit::new(&mut state_ref.edit).set_selected_indices(
                        fid,
                        &indices,
                        WritePolicy::BypassReadOnly,
                        &mut state_ref.appearances,
                    );
                    state_ref.dirty = true;
                }
                Ok(())
            },
        )
        .property("numItems", |field, _| {
            let count = resolve_field(&field.state, &field.name).map_or(0, |f| f.options().len());
            Ok(Value::Number(count as f64))
        })
        .writable(
            "readonly",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::READ_ONLY,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::READ_ONLY,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "required",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::REQUIRED,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::REQUIRED,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "multiline",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::MULTILINE,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::MULTILINE,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "password",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::PASSWORD,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::PASSWORD,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "comb",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::COMB,
                )))
            },
            |field, _, v| set_flag(&field.state, &field.name, FieldFlags::COMB, v.is_truthy()),
        )
        .writable(
            "richText",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::RICH_TEXT,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::RICH_TEXT,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "fileSelect",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::FILE_SELECT,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::FILE_SELECT,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "doNotScroll",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::DO_NOT_SCROLL,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::DO_NOT_SCROLL,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "doNotSpellCheck",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::DO_NOT_SPELL_CHECK,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::DO_NOT_SPELL_CHECK,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "editable",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::EDIT,
                )))
            },
            |field, _, v| set_flag(&field.state, &field.name, FieldFlags::EDIT, v.is_truthy()),
        )
        .writable(
            "multipleSelection",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::MULTI_SELECT,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::MULTI_SELECT,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "commitOnSelChange",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::COMMIT_ON_CHANGE,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::COMMIT_ON_CHANGE,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "radiosInUnison",
            |field, _| {
                Ok(Value::Bool(has_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::RADIOS_IN_UNISON,
                )))
            },
            |field, _, v| {
                set_flag(
                    &field.state,
                    &field.name,
                    FieldFlags::RADIOS_IN_UNISON,
                    v.is_truthy(),
                )
            },
        )
        .writable(
            "charLimit",
            |field, _| {
                let limit = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.max_len())
                    .unwrap_or(0);
                Ok(Value::Number(limit as f64))
            },
            |field, scope, v| {
                let n = scope.to_number(v)?;
                let limit = if n.is_finite() && n > 0.0 {
                    Some(n.trunc() as usize)
                } else {
                    None
                };
                with_field_edit(&field.state, &field.name, |fe| {
                    fe.set_max_len(limit);
                })
            },
        )
        .writable(
            "hidden",
            |field, _| {
                let hidden = resolve_field(&field.state, &field.name)
                    .and_then(|f| {
                        f.widgets()
                            .first()
                            .map(|w| w.flags().contains(AnnotationFlags::HIDDEN))
                    })
                    .unwrap_or(false);
                Ok(Value::Bool(hidden))
            },
            |field, _, v| {
                set_widget_display_flags(
                    &field.state,
                    &field.name,
                    if v.is_truthy() { 1 } else { 0 },
                )
            },
        )
        .writable(
            "display",
            |field, _| {
                let code = resolve_field(&field.state, &field.name)
                    .and_then(|f| {
                        f.widgets().first().map(|w| {
                            let fl = w.flags();
                            if fl.contains(AnnotationFlags::HIDDEN) {
                                1
                            } else if fl.contains(AnnotationFlags::NO_VIEW) {
                                3
                            } else if !fl.contains(AnnotationFlags::PRINT) {
                                2
                            } else {
                                0
                            }
                        })
                    })
                    .unwrap_or(0);
                Ok(Value::Number(f64::from(code)))
            },
            |field, scope, v| {
                let code = scope.to_number(v)?.trunc() as i32;
                set_widget_display_flags(&field.state, &field.name, code)
            },
        )
        .writable(
            "print",
            |field, _| {
                let printable = resolve_field(&field.state, &field.name)
                    .and_then(|f| {
                        f.widgets()
                            .first()
                            .map(|w| w.flags().contains(AnnotationFlags::PRINT))
                    })
                    .unwrap_or(true);
                Ok(Value::Bool(printable))
            },
            |field, _, v| {
                let on = v.is_truthy();
                update_widgets(&field.state, &field.name, |dict, file| {
                    let fl = AnnotationFlags::read(&file.get(dict, "F"));
                    let fl = if on {
                        fl.with(AnnotationFlags::PRINT)
                    } else {
                        fl.without(AnnotationFlags::PRINT)
                    };
                    dict.set("F", fl.write());
                })
            },
        )
        .writable(
            "alignment",
            |field, _| {
                let align = resolve_field(&field.state, &field.name)
                    .map(|f| f.align())
                    .unwrap_or(TextAlign::Left);
                let label = match align {
                    TextAlign::Center => "center",
                    TextAlign::Right => "right",
                    TextAlign::Left | TextAlign::Justify => "left",
                };
                Ok(Value::from(label))
            },
            |field, scope, v| {
                let text = scope.to_text(v)?;
                let align = match text.as_str() {
                    "center" => TextAlign::Center,
                    "right" => TextAlign::Right,
                    _ => TextAlign::Left,
                };
                with_field_edit(&field.state, &field.name, |fe| {
                    fe.set_align(align);
                })
            },
        )
        .writable(
            "textFont",
            |field, _| {
                let font = resolve_field(&field.state, &field.name)
                    .map(|f| f.default_appearance().font)
                    .unwrap_or_else(|| "Helv".to_owned());
                Ok(Value::String(font))
            },
            |field, scope, v| {
                let font = scope.to_text(v)?;
                update_da(&field.state, &field.name, |da| da.font = font)
            },
        )
        .writable(
            "textSize",
            |field, _| {
                let size = resolve_field(&field.state, &field.name)
                    .map_or(0.0, |f| f64::from(f.default_appearance().size));
                Ok(Value::Number(size))
            },
            |field, scope, v| {
                let size = scope.to_number(v)?;
                if !size.is_finite() || size < 0.0 {
                    return Err(ScriptError::range_error("textSize must be non-negative"));
                }
                update_da(&field.state, &field.name, |da| da.size = size as f32)
            },
        )
        .writable(
            "textColor",
            |field, _| {
                let color = resolve_field(&field.state, &field.name)
                    .map_or(Color::BLACK, |f| f.default_appearance().color);
                Ok(color_to_js(color))
            },
            |field, scope, v| {
                let color = color_from_js(scope, v)?;
                update_da(&field.state, &field.name, |da| da.color = color)
            },
        )
        .writable(
            "fillColor",
            |field, _| {
                let color = resolve_field(&field.state, &field.name)
                    .and_then(|f| {
                        f.widgets()
                            .first()
                            .and_then(|w| w.characteristics().background_color)
                    })
                    .unwrap_or(Color::Transparent);
                Ok(color_to_js(color))
            },
            |field, scope, v| {
                let color = color_from_js(scope, v)?;
                update_mk(&field.state, &field.name, |mk| {
                    mk.background_color = (!color.is_transparent()).then_some(color);
                })
            },
        )
        .writable(
            "strokeColor",
            |field, _| {
                let color = resolve_field(&field.state, &field.name)
                    .and_then(|f| {
                        f.widgets()
                            .first()
                            .and_then(|w| w.characteristics().border_color)
                    })
                    .unwrap_or(Color::Transparent);
                Ok(color_to_js(color))
            },
            |field, scope, v| {
                let color = color_from_js(scope, v)?;
                update_mk(&field.state, &field.name, |mk| {
                    mk.border_color = (!color.is_transparent()).then_some(color);
                })
            },
        )
        .writable(
            "borderStyle",
            |field, _| {
                let style = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.widgets().first().map(|w| w.border().style))
                    .unwrap_or(BorderStyle::Solid);
                let name = match style {
                    BorderStyle::Solid => "solid",
                    BorderStyle::Dashed => "dashed",
                    BorderStyle::Beveled => "beveled",
                    BorderStyle::Inset => "inset",
                    BorderStyle::Underline => "underline",
                };
                Ok(Value::from(name))
            },
            |field, scope, v| {
                let text = scope.to_text(v)?;
                let style = match text.as_str() {
                    "dashed" => BorderStyle::Dashed,
                    "beveled" => BorderStyle::Beveled,
                    "inset" => BorderStyle::Inset,
                    "underline" => BorderStyle::Underline,
                    _ => BorderStyle::Solid,
                };
                update_widgets(&field.state, &field.name, |dict, file| {
                    let mut border = Border::read(file, dict);
                    border.style = style;
                    let (bs, _) = border.write();
                    dict.set("BS", bs);
                })
            },
        )
        .writable(
            "lineWidth",
            |field, _| {
                let width = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.widgets().first().map(|w| f64::from(w.border().width)))
                    .unwrap_or(1.0);
                Ok(Value::Number(width))
            },
            |field, scope, v| {
                let width = scope.to_number(v)?;
                if !width.is_finite() || width < 0.0 {
                    return Err(ScriptError::range_error("lineWidth must be non-negative"));
                }
                update_widgets(&field.state, &field.name, |dict, file| {
                    let mut border = Border::read(file, dict);
                    border.width = width as f32;
                    let (bs, _) = border.write();
                    dict.set("BS", bs);
                })
            },
        )
        .writable(
            "rect",
            |field, _| {
                let rect = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.widgets().first().map(|w| w.rect()))
                    .unwrap_or_default();
                Ok(Value::Array(vec![
                    Value::Number(f64::from(rect.x0)),
                    Value::Number(f64::from(rect.y1)),
                    Value::Number(f64::from(rect.x1)),
                    Value::Number(f64::from(rect.y0)),
                ]))
            },
            |field, scope, v| {
                let rect = rect_from_js(scope, v)?;
                update_widgets(&field.state, &field.name, |dict, _| {
                    dict.set("Rect", read::rect_array(rect));
                })
            },
        )
        .writable(
            "rotation",
            |field, _| {
                let rot = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.widgets().first().map(|w| w.characteristics().rotation))
                    .unwrap_or(0);
                Ok(Value::Number(f64::from(rot)))
            },
            |field, scope, v| {
                let deg = scope.to_number(v)?.trunc() as i32;
                update_mk(&field.state, &field.name, |mk| mk.rotation = deg)
            },
        )
        .writable(
            "userName",
            |field, _| {
                let name = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.alternate_name())
                    .unwrap_or_default();
                Ok(Value::String(name))
            },
            |field, scope, v| {
                let text = js_value_to_string(scope, v)?;
                with_field_edit(&field.state, &field.name, |fe| {
                    fe.set_alternate_name(&text);
                })
            },
        )
        .writable(
            "highlight",
            |field, _| {
                let hl = resolve_field(&field.state, &field.name)
                    .and_then(|f| f.widgets().first().map(|w| w.highlight()))
                    .unwrap_or(Highlight::Invert);
                let label = match hl {
                    Highlight::None => "none",
                    Highlight::Invert => "invert",
                    Highlight::Outline => "outline",
                    Highlight::Push => "push",
                };
                Ok(Value::from(label))
            },
            |field, scope, v| {
                let text = scope.to_text(v)?;
                let hl = match text.as_str() {
                    "none" => Highlight::None,
                    "outline" => Highlight::Outline,
                    "push" => Highlight::Push,
                    _ => Highlight::Invert,
                };
                update_widgets(&field.state, &field.name, |dict, _| {
                    dict.set("H", Object::name(hl.name()));
                })
            },
        )
        .writable(
            "buttonPosition",
            |field, _| {
                let code = resolve_field(&field.state, &field.name)
                    .and_then(|f| {
                        f.widgets()
                            .first()
                            .map(|w| w.characteristics().caption_layout.code())
                    })
                    .unwrap_or(0);
                Ok(Value::Number(f64::from(code)))
            },
            |field, scope, v| {
                let code = scope.to_number(v)?.trunc() as i64;
                let layout = CaptionLayout::from_code(code);
                update_mk(&field.state, &field.name, |mk| mk.caption_layout = layout)
            },
        )
        .writable(
            "style",
            |field, _| {
                let caption = resolve_field(&field.state, &field.name).and_then(|f| {
                    f.widgets()
                        .first()
                        .and_then(|w| w.characteristics().normal_caption)
                });
                let name = match caption.as_deref() {
                    Some("l") => "circle",
                    Some("8") => "cross",
                    Some("u") => "diamond",
                    Some("n") => "square",
                    Some("H") => "star",
                    _ => "check",
                };
                Ok(Value::from(name))
            },
            |field, scope, v| {
                let text = scope.to_text(v)?;
                let glyph = match text.as_str() {
                    "circle" => "l",
                    "cross" => "8",
                    "diamond" => "u",
                    "square" => "n",
                    "star" => "H",
                    _ => "4",
                };
                update_mk(&field.state, &field.name, |mk| {
                    mk.normal_caption = Some(glyph.to_owned());
                })
            },
        )
        .writable(
            "delay",
            |field, _| Ok(Value::Bool(*field.delay.borrow())),
            |field, _, v| {
                let delayed = v.is_truthy();
                *field.delay.borrow_mut() = delayed;
                if !delayed {
                    let _ = field.state.borrow_mut().flush_appearances();
                }
                Ok(())
            },
        )
        .writable(
            "calcOrderIndex",
            |field, _| {
                let state = field.state.borrow();
                let form = Form::new(state.file());
                let idx = form
                    .find(&field.name)
                    .and_then(|f| f.id())
                    .and_then(|id| {
                        form.calculation_order()
                            .iter()
                            .position(|r| r.number == id.number)
                    })
                    .map_or(-1_i64, |i| i as i64);
                Ok(Value::Number(idx as f64))
            },
            |field, scope, v| {
                let target_idx = scope.to_number(v)?.trunc() as isize;
                let mut state = field.state.borrow_mut();
                let form = Form::new(state.file());
                let Some(fid) = form.find(&field.name).and_then(|f| f.id()) else {
                    return Ok(());
                };
                let mut co = form.calculation_order();
                co.retain(|r| r.number != fid.number);
                if target_idx >= 0 {
                    let pos = (target_idx as usize).min(co.len());
                    co.insert(pos, fid);
                }
                let _ = FormEdit::new(&mut state.edit).set_calculation_order(&co);
                Ok(())
            },
        )
        .method("getArray", 0, |field, scope, _| {
            let names: Vec<String> = {
                let state = field.state.borrow();
                Form::new(state.file())
                    .fields_with_prefix(&field.name)
                    .into_iter()
                    .map(|f| f.full_name().to_owned())
                    .collect()
            };
            let mut array = Vec::with_capacity(names.len());
            for name in names {
                let obj = scope.create(JsField {
                    state: field.state.clone(),
                    name,
                    delay: Rc::new(RefCell::new(false)),
                })?;
                array.push(Value::Object(obj));
            }
            Ok(Value::Array(array))
        })
        .method("checkThisBox", 2, |field, scope, args| {
            let widget_idx = scope.to_number(args.first().unwrap_or(&Value::Number(0.0)))?;
            let check = args.get(1).is_none_or(Value::is_truthy);
            let mut state = field.state.borrow_mut();
            let state_ref = &mut *state;
            let Some(f) = Form::new(state_ref.file()).find(&field.name) else {
                return Ok(Value::Undefined);
            };
            let Some(widget) = f.widgets().get(widget_idx.max(0.0).trunc() as usize) else {
                return Ok(Value::Undefined);
            };
            let target_value = if check {
                FieldValue::Button(widget.on_state())
            } else {
                FieldValue::Button("Off".to_owned())
            };
            if let Some(fid) = f.id() {
                let _ = FormEdit::new(&mut state_ref.edit).set_value(
                    fid,
                    &target_value,
                    WritePolicy::BypassReadOnly,
                    &mut state_ref.appearances,
                );
                state_ref.dirty = true;
            }
            Ok(Value::Undefined)
        })
        .method("isBoxChecked", 1, |field, scope, args| {
            let widget_idx = scope.to_number(args.first().unwrap_or(&Value::Number(0.0)))?;
            let checked = resolve_field(&field.state, &field.name)
                .and_then(|f| {
                    f.widgets()
                        .get(widget_idx.max(0.0).trunc() as usize)
                        .cloned()
                })
                .is_some_and(|w| w.appearance_state().is_some_and(|s| s != "Off"));
            Ok(Value::Bool(checked))
        })
        .method("isDefaultChecked", 1, |field, scope, args| {
            let widget_idx = scope.to_number(args.first().unwrap_or(&Value::Number(0.0)))?;
            let checked = resolve_field(&field.state, &field.name).is_some_and(|f| {
                let dv = f.default_value();
                f.widgets()
                    .get(widget_idx.max(0.0).trunc() as usize)
                    .is_some_and(|w| dv.as_text() == Some(w.on_state().as_str()))
            });
            Ok(Value::Bool(checked))
        })
        .method("getItemAt", 2, |field, scope, args| {
            let index = scope.to_number(args.first().unwrap_or(&Value::Number(0.0)))?;
            let export = args.get(1).is_none_or(Value::is_truthy);
            let options = resolve_field(&field.state, &field.name)
                .map(|f| f.options())
                .unwrap_or_default();
            let idx = if index < 0.0 {
                options.len().saturating_sub(1)
            } else {
                index.trunc() as usize
            };
            let Some(opt) = options.get(idx) else {
                return Ok(Value::Null);
            };
            Ok(Value::String(if export {
                opt.export.clone()
            } else {
                opt.label.clone()
            }))
        })
        .method("insertItemAt", 3, |field, scope, args| {
            let label = scope.to_text(args.first().unwrap_or(&Value::Undefined))?;
            let export = match args.get(1) {
                Some(v) if !v.is_nullish() => scope.to_text(v)?,
                _ => label.clone(),
            };
            let pos = match args.get(2) {
                Some(v) if !v.is_nullish() => scope.to_number(v)?.trunc() as isize,
                _ => 0,
            };
            let mut options = resolve_field(&field.state, &field.name)
                .map(|f| f.options())
                .unwrap_or_default();
            let at = if pos < 0 {
                options.len()
            } else {
                (pos as usize).min(options.len())
            };
            options.insert(at, ChoiceOption { export, label });
            with_field_edit(&field.state, &field.name, |fe| {
                fe.set_options(&options);
            })?;
            Ok(Value::Undefined)
        })
        .method("deleteItemAt", 1, |field, scope, args| {
            let pos = match args.first() {
                Some(v) if !v.is_nullish() => scope.to_number(v)?.trunc() as isize,
                _ => -1,
            };
            let mut options = resolve_field(&field.state, &field.name)
                .map(|f| f.options())
                .unwrap_or_default();
            if !options.is_empty() {
                let at = if pos < 0 {
                    options.len() - 1
                } else {
                    pos as usize
                };
                if at < options.len() {
                    options.remove(at);
                    with_field_edit(&field.state, &field.name, |fe| {
                        fe.set_options(&options);
                    })?;
                }
            }
            Ok(Value::Undefined)
        })
        .method("clearItems", 0, |field, _, _| {
            with_field_edit(&field.state, &field.name, |fe| {
                fe.set_options(&[]);
            })?;
            Ok(Value::Undefined)
        })
        .method("setItems", 1, |field, scope, args| {
            let Value::Array(items) = args.first().unwrap_or(&Value::Undefined) else {
                return Err(ScriptError::type_error("setItems requires an array"));
            };
            let mut options = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Array(pair) => {
                        let label = pair
                            .first()
                            .map(|v| scope.to_text(v))
                            .transpose()?
                            .unwrap_or_default();
                        let export = pair
                            .get(1)
                            .map(|v| scope.to_text(v))
                            .transpose()?
                            .unwrap_or_else(|| label.clone());
                        options.push(ChoiceOption { export, label });
                    }
                    other => options.push(ChoiceOption::new(scope.to_text(other)?)),
                }
            }
            with_field_edit(&field.state, &field.name, |fe| {
                fe.set_options(&options);
            })?;
            Ok(Value::Undefined)
        })
        .method("buttonGetCaption", 1, |field, scope, args| {
            let face = match args.first() {
                Some(v) if !v.is_nullish() => scope.to_number(v)?.trunc() as i32,
                _ => 0,
            };
            let caption = resolve_field(&field.state, &field.name)
                .and_then(|f| f.widgets().first().map(|w| w.characteristics()))
                .and_then(|mk| match face {
                    1 => mk.down_caption,
                    2 => mk.rollover_caption,
                    _ => mk.normal_caption,
                })
                .unwrap_or_default();
            Ok(Value::String(caption))
        })
        .method("buttonSetCaption", 2, |field, scope, args| {
            let caption = js_value_to_string(scope, args.first().unwrap_or(&Value::Undefined))?;
            let face = match args.get(1) {
                Some(v) if !v.is_nullish() => scope.to_number(v)?.trunc() as i32,
                _ => 0,
            };
            update_mk(&field.state, &field.name, |mk| match face {
                1 => mk.down_caption = Some(caption.clone()),
                2 => mk.rollover_caption = Some(caption.clone()),
                _ => mk.normal_caption = Some(caption.clone()),
            })?;
            Ok(Value::Undefined)
        })
        .method("setFocus", 0, |field, _, _| {
            let host = field.state.borrow().host.clone();
            host.focus_field(&field.name)?;
            field
                .state
                .borrow_mut()
                .effects
                .push(ActionEffect::FocusField(field.name.clone()));
            Ok(Value::Undefined)
        })
        .method("setAction", 2, |field, scope, args| {
            let trigger = scope.to_text(args.first().unwrap_or(&Value::Undefined))?;
            let script = scope.to_text(args.get(1).unwrap_or(&Value::Undefined))?;
            let aa_key = match trigger.as_str() {
                "MouseUp" => "U",
                "MouseDown" => "D",
                "MouseEnter" => "E",
                "MouseExit" => "X",
                "OnFocus" => "Fo",
                "OnBlur" => "Bl",
                "Keystroke" => "K",
                "Validate" => "V",
                "Calculate" => "C",
                "Format" => "F",
                _ => return Err(ScriptError::type_error("unknown action trigger")),
            };
            let mut state = field.state.borrow_mut();
            if let Some(fid) = Form::new(state.file())
                .find(&field.name)
                .and_then(|f| f.id())
            {
                let mut action = Dict::new();
                action.set("Type", Object::name("Action"));
                action.set("S", Object::name("JavaScript"));
                action.set("JS", read::text_object(&script));
                let file = state.file().clone();
                let _ = state.edit.update_dict(fid, |dict| {
                    let mut aa = read::dict(&file, dict, "AA");
                    if script.is_empty() {
                        aa.remove(aa_key);
                    } else {
                        aa.set(aa_key, action);
                    }
                    if aa.is_empty() {
                        dict.remove("AA");
                    } else {
                        dict.set("AA", aa);
                    }
                });
                state.dirty = true;
            }
            Ok(Value::Undefined)
        })
        .method("signatureInfo", 0, |field, scope, _| {
            let signed = resolve_field(&field.state, &field.name).is_some_and(|f| f.is_signed());
            let obj = scope.object()?;
            scope.set(
                &obj,
                "status",
                &Value::Number(if signed { 1.0 } else { 0.0 }),
            )?;
            Ok(Value::Object(obj))
        })
}

/// Builds the Acrobat `Event` class (exposed as the global `event`).
pub(super) fn event_class() -> Class<JsEvent> {
    Class::<JsEvent>::new("Event")
        .property("name", |ev, _| {
            Ok(Value::String(ev.data.borrow().name.clone()))
        })
        .property("type", |ev, _| {
            Ok(Value::String(ev.data.borrow().kind.clone()))
        })
        .writable(
            "value",
            |ev, _| Ok(ev.data.borrow().value.clone()),
            |ev, _, v| {
                ev.data.borrow_mut().value = v.clone();
                Ok(())
            },
        )
        .writable(
            "change",
            |ev, _| Ok(Value::String(ev.data.borrow().change.clone())),
            |ev, scope, v| {
                let text = js_value_to_string(scope, v)?;
                ev.data.borrow_mut().change = text;
                Ok(())
            },
        )
        .property("changeEx", |ev, _| {
            Ok(Value::String(ev.data.borrow().change_ex.clone()))
        })
        .property("commitKey", |ev, _| {
            Ok(Value::Number(f64::from(ev.data.borrow().commit_key)))
        })
        .property("fieldFull", |ev, _| {
            Ok(Value::Bool(ev.data.borrow().field_full))
        })
        .property("keyDown", |ev, _| {
            Ok(Value::Bool(ev.data.borrow().key_down))
        })
        .property("modifier", |ev, _| {
            Ok(Value::Bool(ev.data.borrow().modifier))
        })
        .property("shift", |ev, _| Ok(Value::Bool(ev.data.borrow().shift)))
        .writable(
            "rc",
            |ev, _| Ok(Value::Bool(ev.data.borrow().rc)),
            |ev, _, v| {
                ev.data.borrow_mut().rc = v.is_truthy();
                Ok(())
            },
        )
        .writable(
            "selStart",
            |ev, _| Ok(Value::Number(f64::from(ev.data.borrow().sel_start))),
            |ev, scope, v| {
                let n = scope.to_number(v)?;
                ev.data.borrow_mut().sel_start = if n.is_finite() { n.trunc() as i32 } else { -1 };
                Ok(())
            },
        )
        .writable(
            "selEnd",
            |ev, _| Ok(Value::Number(f64::from(ev.data.borrow().sel_end))),
            |ev, scope, v| {
                let n = scope.to_number(v)?;
                ev.data.borrow_mut().sel_end = if n.is_finite() { n.trunc() as i32 } else { -1 };
                Ok(())
            },
        )
        .property("willCommit", |ev, _| {
            Ok(Value::Bool(ev.data.borrow().will_commit))
        })
        .property("targetName", |ev, _| {
            Ok(Value::String(ev.data.borrow().target_name.clone()))
        })
        .property("target", |ev, scope| {
            let target_field = ev.data.borrow().target_field.clone();
            match target_field {
                Some(name) => {
                    let obj = scope.create(JsField {
                        state: ev.state.clone(),
                        name,
                        delay: Rc::new(RefCell::new(false)),
                    })?;
                    Ok(Value::Object(obj))
                }
                None => Ok(Value::Object(scope.global())),
            }
        })
        .property("source", |ev, scope| {
            let source_field = ev.data.borrow().source_field.clone();
            match source_field {
                Some(name) => {
                    let obj = scope.create(JsField {
                        state: ev.state.clone(),
                        name,
                        delay: Rc::new(RefCell::new(false)),
                    })?;
                    Ok(Value::Object(obj))
                }
                None => Ok(Value::Null),
            }
        })
}

/// Builds the Acrobat `Annot` class.
pub(super) fn annot_class() -> Class<JsAnnot> {
    Class::<JsAnnot>::new("Annot")
        .property("type", |annot, _| {
            let kind = resolve_annot(&annot.state, annot.id)
                .map(|a| a.subtype().to_text().into_owned())
                .unwrap_or_default();
            Ok(Value::String(kind))
        })
        .property("page", |annot, _| Ok(Value::Number(annot.page as f64)))
        .writable(
            "name",
            |annot, _| {
                Ok(Value::String(
                    resolve_annot(&annot.state, annot.id)
                        .and_then(|a| a.name())
                        .unwrap_or_default(),
                ))
            },
            |annot, scope, v| {
                let text = js_value_to_string(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_name(&text);
                })
            },
        )
        .writable(
            "contents",
            |annot, _| {
                Ok(Value::String(
                    resolve_annot(&annot.state, annot.id)
                        .map(|a| a.contents())
                        .unwrap_or_default(),
                ))
            },
            |annot, scope, v| {
                let text = js_value_to_string(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_contents(&text);
                })
            },
        )
        .writable(
            "richContents",
            |annot, _| {
                Ok(Value::String(
                    resolve_annot(&annot.state, annot.id)
                        .and_then(|a| a.rich_contents())
                        .unwrap_or_default(),
                ))
            },
            |annot, scope, v| {
                let text = js_value_to_string(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_entry("RC", (!text.is_empty()).then(|| read::text_object(&text)));
                })
            },
        )
        .writable(
            "author",
            |annot, _| {
                Ok(Value::String(
                    resolve_annot(&annot.state, annot.id)
                        .and_then(|a| a.author())
                        .unwrap_or_default(),
                ))
            },
            |annot, scope, v| {
                let text = js_value_to_string(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_author(&text);
                })
            },
        )
        .writable(
            "subject",
            |annot, _| {
                Ok(Value::String(
                    resolve_annot(&annot.state, annot.id)
                        .and_then(|a| a.subject())
                        .unwrap_or_default(),
                ))
            },
            |annot, scope, v| {
                let text = js_value_to_string(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_subject(&text);
                })
            },
        )
        .writable(
            "strokeColor",
            |annot, _| {
                let color = resolve_annot(&annot.state, annot.id)
                    .and_then(|a| a.color())
                    .unwrap_or(Color::Transparent);
                Ok(color_to_js(color))
            },
            |annot, scope, v| {
                let color = color_from_js(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_color((!color.is_transparent()).then_some(color));
                })
            },
        )
        .writable(
            "fillColor",
            |annot, _| {
                let color = resolve_annot(&annot.state, annot.id)
                    .and_then(|a| a.interior_color())
                    .unwrap_or(Color::Transparent);
                Ok(color_to_js(color))
            },
            |annot, scope, v| {
                let color = color_from_js(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_interior_color((!color.is_transparent()).then_some(color));
                })
            },
        )
        .writable(
            "opacity",
            |annot, _| {
                let op =
                    resolve_annot(&annot.state, annot.id).map_or(1.0, |a| f64::from(a.opacity()));
                Ok(Value::Number(op))
            },
            |annot, scope, v| {
                let op = scope.to_number(v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_opacity(op as f32);
                })
            },
        )
        .writable(
            "rect",
            |annot, _| {
                let rect = resolve_annot(&annot.state, annot.id)
                    .map(|a| a.rect())
                    .unwrap_or_default();
                Ok(Value::Array(vec![
                    Value::Number(f64::from(rect.x0)),
                    Value::Number(f64::from(rect.y0)),
                    Value::Number(f64::from(rect.x1)),
                    Value::Number(f64::from(rect.y1)),
                ]))
            },
            |annot, scope, v| {
                let rect = rect_from_js(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_rect(rect);
                })
            },
        )
        .writable(
            "hidden",
            |annot, _| {
                let hidden = resolve_annot(&annot.state, annot.id)
                    .is_some_and(|a| a.flags().contains(AnnotationFlags::HIDDEN));
                Ok(Value::Bool(hidden))
            },
            |annot, _, v| {
                let on = v.is_truthy();
                let current = resolve_annot(&annot.state, annot.id)
                    .map(|a| a.flags())
                    .unwrap_or_default();
                let next = if on {
                    current.with(AnnotationFlags::HIDDEN)
                } else {
                    current.without(AnnotationFlags::HIDDEN)
                };
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_flags(next);
                })
            },
        )
        .writable(
            "print",
            |annot, _| {
                let printable = resolve_annot(&annot.state, annot.id)
                    .is_some_and(|a| a.flags().contains(AnnotationFlags::PRINT));
                Ok(Value::Bool(printable))
            },
            |annot, _, v| {
                let on = v.is_truthy();
                let current = resolve_annot(&annot.state, annot.id)
                    .map(|a| a.flags())
                    .unwrap_or_default();
                let next = if on {
                    current.with(AnnotationFlags::PRINT)
                } else {
                    current.without(AnnotationFlags::PRINT)
                };
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_flags(next);
                })
            },
        )
        .writable(
            "readOnly",
            |annot, _| {
                let ro = resolve_annot(&annot.state, annot.id)
                    .is_some_and(|a| a.flags().contains(AnnotationFlags::READ_ONLY));
                Ok(Value::Bool(ro))
            },
            |annot, _, v| {
                let on = v.is_truthy();
                let current = resolve_annot(&annot.state, annot.id)
                    .map(|a| a.flags())
                    .unwrap_or_default();
                let next = if on {
                    current.with(AnnotationFlags::READ_ONLY)
                } else {
                    current.without(AnnotationFlags::READ_ONLY)
                };
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_flags(next);
                })
            },
        )
        .writable(
            "lock",
            |annot, _| {
                let locked = resolve_annot(&annot.state, annot.id)
                    .is_some_and(|a| a.flags().contains(AnnotationFlags::LOCKED));
                Ok(Value::Bool(locked))
            },
            |annot, _, v| {
                let on = v.is_truthy();
                let current = resolve_annot(&annot.state, annot.id)
                    .map(|a| a.flags())
                    .unwrap_or_default();
                let next = if on {
                    current.with(AnnotationFlags::LOCKED)
                } else {
                    current.without(AnnotationFlags::LOCKED)
                };
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_flags(next);
                })
            },
        )
        .writable(
            "width",
            |annot, _| {
                let w = resolve_annot(&annot.state, annot.id)
                    .map_or(1.0, |a| f64::from(a.border().width));
                Ok(Value::Number(w))
            },
            |annot, scope, v| {
                let w = scope.to_number(v)?;
                let mut border = resolve_annot(&annot.state, annot.id)
                    .map(|a| a.border())
                    .unwrap_or_default();
                border.width = (w as f32).max(0.0);
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_border(&border);
                })
            },
        )
        .writable(
            "intent",
            |annot, _| {
                Ok(Value::String(
                    resolve_annot(&annot.state, annot.id)
                        .and_then(|a| a.intent())
                        .unwrap_or_default(),
                ))
            },
            |annot, scope, v| {
                let text = js_value_to_string(scope, v)?;
                edit_annot(&annot.state, annot.id, |ae| {
                    ae.set_intent((!text.is_empty()).then_some(text.as_str()));
                })
            },
        )
        .method("destroy", 0, |annot, _, _| {
            let mut state = annot.state.borrow_mut();
            let _ = delete_annotation(&mut state.edit, annot.page, annot.id);
            state.dirty = true;
            Ok(Value::Undefined)
        })
        .method("getProps", 0, |annot, scope, _| {
            let snapshot = resolve_annot(&annot.state, annot.id);
            let obj = scope.object()?;
            if let Some(a) = snapshot {
                scope.set(
                    &obj,
                    "type",
                    &Value::String(a.subtype().to_text().into_owned()),
                )?;
                scope.set(&obj, "page", &Value::Number(annot.page as f64))?;
                scope.set(&obj, "contents", &Value::String(a.contents()))?;
                if let Some(name) = a.name() {
                    scope.set(&obj, "name", &Value::String(name))?;
                }
                if let Some(author) = a.author() {
                    scope.set(&obj, "author", &Value::String(author))?;
                }
                if let Some(subject) = a.subject() {
                    scope.set(&obj, "subject", &Value::String(subject))?;
                }
                scope.set(&obj, "opacity", &Value::Number(f64::from(a.opacity())))?;
            }
            Ok(Value::Object(obj))
        })
}

// ----- Helpers -----

fn info_entry(state: &Rc<RefCell<EngineState>>, key: &str) -> Value {
    let state = state.borrow();
    let file = state.file();
    let info = file.get(file.trailer(), "Info");
    let text = info
        .as_dict()
        .and_then(|dict| read::text(file, dict, key))
        .unwrap_or_default();
    Value::String(text)
}

fn resolve_field(state: &Rc<RefCell<EngineState>>, name: &str) -> Option<Field> {
    Form::new(state.borrow().file()).find(name)
}

fn resolve_annot(state: &Rc<RefCell<EngineState>>, id: ObjRef) -> Option<Annotation> {
    let state = state.borrow();
    let file = state.file();
    let dict = file.object(id).as_dict()?.clone();
    Some(Annotation::from_dict(file, Some(id), dict))
}

fn edit_annot(
    state: &Rc<RefCell<EngineState>>,
    id: ObjRef,
    change: impl FnOnce(&mut AnnotationEdit<'_>),
) -> Result<(), ScriptError> {
    let mut state = state.borrow_mut();
    let state_ref = &mut *state;
    let Ok(mut ae) = AnnotationEdit::new(&mut state_ref.edit, id) else {
        return Ok(());
    };
    change(&mut ae);
    let _ = ae.finish(&mut state_ref.appearances);
    state_ref.dirty = true;
    Ok(())
}

fn with_field_edit(
    state: &Rc<RefCell<EngineState>>,
    name: &str,
    change: impl FnOnce(&mut FieldEdit<'_>),
) -> Result<(), ScriptError> {
    let mut state = state.borrow_mut();
    let state_ref = &mut *state;
    let Some(fid) = Form::new(state_ref.file()).find(name).and_then(|f| f.id()) else {
        return Ok(());
    };
    let Ok(mut fe) = FieldEdit::new(&mut state_ref.edit, fid) else {
        return Ok(());
    };
    change(&mut fe);
    let _ = fe.finish(&mut state_ref.appearances);
    state_ref.dirty = true;
    Ok(())
}

fn has_flag(state: &Rc<RefCell<EngineState>>, name: &str, flag: FieldFlags) -> bool {
    resolve_field(state, name).is_some_and(|f| f.flags().contains(flag))
}

fn set_flag(
    state: &Rc<RefCell<EngineState>>,
    name: &str,
    flag: FieldFlags,
    on: bool,
) -> Result<(), ScriptError> {
    let current = resolve_field(state, name)
        .map(|f| f.flags())
        .unwrap_or_default();
    let next = if on {
        current.with(flag)
    } else {
        current.without(flag)
    };
    with_field_edit(state, name, |fe| {
        fe.set_flags(next);
    })
}

fn update_da(
    state: &Rc<RefCell<EngineState>>,
    name: &str,
    change: impl FnOnce(&mut DefaultAppearance),
) -> Result<(), ScriptError> {
    let mut da = resolve_field(state, name)
        .map(|f| f.default_appearance())
        .unwrap_or_default();
    change(&mut da);
    let mut st = state.borrow_mut();
    let st_ref = &mut *st;
    if let Some(fid) = Form::new(st_ref.file()).find(name).and_then(|f| f.id()) {
        let _ = st_ref.edit.update_dict(fid, |d| {
            d.set("DA", da.write());
        });
        st_ref.mark_field_dirty(fid);
        st_ref.dirty = true;
    }
    Ok(())
}

fn update_mk(
    state: &Rc<RefCell<EngineState>>,
    name: &str,
    change: impl Fn(&mut AppearanceCharacteristics),
) -> Result<(), ScriptError> {
    update_widgets(state, name, |dict, file| {
        let mut mk = AppearanceCharacteristics::read(file, dict);
        change(&mut mk);
        let written = mk.write();
        if written.is_empty() {
            dict.remove("MK");
        } else {
            dict.set("MK", written);
        }
    })
}

fn update_widgets(
    state: &Rc<RefCell<EngineState>>,
    name: &str,
    change: impl Fn(&mut Dict, &File),
) -> Result<(), ScriptError> {
    let mut st = state.borrow_mut();
    let file = st.file().clone();
    let Some(field) = Form::new(&file).find(name) else {
        return Ok(());
    };
    for widget in field.widgets() {
        if let Some(wid) = widget.id() {
            let _ = st.edit.update_dict(wid, |dict| change(dict, &file));
            st.mark_field_dirty(wid);
        }
    }
    st.dirty = true;
    Ok(())
}

fn set_widget_display_flags(
    state: &Rc<RefCell<EngineState>>,
    name: &str,
    code: i32,
) -> Result<(), ScriptError> {
    update_widgets(state, name, |dict, file| {
        let mut fl = AnnotationFlags::read(&file.get(dict, "F"));
        fl = fl
            .without(AnnotationFlags::HIDDEN)
            .without(AnnotationFlags::NO_VIEW)
            .without(AnnotationFlags::PRINT);
        match code {
            // Hidden
            1 => fl = fl.with(AnnotationFlags::HIDDEN),
            // Visible, no print
            2 => {}
            // Hidden on screen, prints
            3 => {
                fl = fl
                    .with(AnnotationFlags::NO_VIEW)
                    .with(AnnotationFlags::PRINT);
            }
            // Visible and prints (0)
            _ => fl = fl.with(AnnotationFlags::PRINT),
        }
        dict.set("F", fl.write());
    })
}

pub(super) fn field_value_to_js(value: &FieldValue) -> Value {
    match value {
        FieldValue::None => Value::String(String::new()),
        FieldValue::Text(text) => text_to_js_value(text),
        FieldValue::Button(state) => Value::String(state.clone()),
        FieldValue::Choices(items) => {
            Value::Array(items.iter().map(|s| Value::String(s.clone())).collect())
        }
    }
}

pub(super) fn js_to_field_value(
    scope: &mut Scope<'_>,
    value: &Value,
) -> Result<FieldValue, ScriptError> {
    match value {
        Value::Undefined | Value::Null => Ok(FieldValue::None),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(scope.to_text(item)?);
            }
            Ok(FieldValue::Choices(out))
        }
        other => Ok(FieldValue::Text(scope.to_text(other)?)),
    }
}

fn rect_from_js(scope: &mut Scope<'_>, value: &Value) -> Result<Rect, ScriptError> {
    let Value::Array(items) = value else {
        return Err(ScriptError::type_error(
            "rect must be an array of 4 numbers",
        ));
    };
    if items.len() < 4 {
        return Err(ScriptError::type_error("rect must have 4 numbers"));
    }
    let mut nums = [0.0_f32; 4];
    for (slot, item) in nums.iter_mut().zip(items.iter().take(4)) {
        let n = scope.to_number(item)?;
        if !n.is_finite() {
            return Err(ScriptError::range_error("rect coordinate is not finite"));
        }
        *slot = n as f32;
    }
    Ok(Rect::new(nums[0], nums[1], nums[2], nums[3]))
}

type SubmitArgs = (String, SubmitFormat, SubmitFlags, Option<Vec<String>>);

fn parse_submit_args(scope: &mut Scope<'_>, args: &[Value]) -> Result<SubmitArgs, ScriptError> {
    let mut url = String::new();
    let mut format = SubmitFormat::Fdf;
    let mut flags = SubmitFlags::NONE;
    let mut fields: Option<Vec<String>> = None;

    match args {
        [Value::Object(opts)] => {
            if let Value::String(u) = scope.get(opts, "cURL")? {
                url = u;
            }
            if let Value::String(fmt) = scope.get(opts, "cSubmitAs")? {
                match fmt.as_str() {
                    "PDF" => {
                        format = SubmitFormat::Pdf;
                        flags = flags.with(SubmitFlags::SUBMIT_PDF);
                    }
                    "HTML" => {
                        format = SubmitFormat::UrlEncoded;
                        flags = flags.with(SubmitFlags::EXPORT_FORMAT);
                    }
                    "XFDF" => {
                        format = SubmitFormat::Xfdf;
                        flags = flags.with(SubmitFlags::XFDF);
                    }
                    "JSON" => {
                        format = SubmitFormat::Json;
                    }
                    _ => {
                        format = SubmitFormat::Fdf;
                    }
                }
            }
            if scope.get(opts, "bPDF")?.is_truthy() {
                format = SubmitFormat::Pdf;
                flags = flags.with(SubmitFlags::SUBMIT_PDF);
            }
            if scope.get(opts, "bGET")?.is_truthy() {
                flags = flags.with(SubmitFlags::GET_METHOD);
            }
            if scope.get(opts, "bEmpty")?.is_truthy() {
                flags = flags.with(SubmitFlags::INCLUDE_NO_VALUE_FIELDS);
            }
            if let Value::Array(list) = scope.get(opts, "aFields")? {
                let mut names = Vec::with_capacity(list.len());
                for item in &list {
                    names.push(scope.to_text(item)?);
                }
                fields = Some(names);
            }
        }
        _ => {
            if let Some(first) = args.first()
                && !first.is_nullish()
            {
                url = scope.to_text(first)?;
            }
            match args.get(1) {
                Some(Value::Bool(false)) => {
                    format = SubmitFormat::UrlEncoded;
                    flags = flags.with(SubmitFlags::EXPORT_FORMAT);
                }
                Some(v) if v.is_truthy() => {
                    format = SubmitFormat::Fdf;
                }
                _ => {}
            }
            if args.get(2).is_some_and(Value::is_truthy) {
                flags = flags.with(SubmitFlags::INCLUDE_NO_VALUE_FIELDS);
            }
            if let Some(Value::Array(list)) = args.get(3) {
                let mut names = Vec::with_capacity(list.len());
                for item in list {
                    names.push(scope.to_text(item)?);
                }
                fields = Some(names);
            }
            if args.get(4).is_some_and(Value::is_truthy) {
                flags = flags.with(SubmitFlags::GET_METHOD);
            }
            if args.get(8).is_some_and(Value::is_truthy) {
                format = SubmitFormat::Pdf;
                flags = flags.with(SubmitFlags::SUBMIT_PDF);
            }
        }
    }
    Ok((url, format, flags, fields))
}

fn parse_print_args(scope: &mut Scope<'_>, args: &[Value]) -> Result<PrintRequest, ScriptError> {
    let mut req = PrintRequest::default();
    match args {
        [Value::Object(opts)] => {
            let ui = scope.get(opts, "bUI")?;
            if !ui.is_nullish() {
                req.show_ui = ui.is_truthy();
            }
            if let Value::Number(s) = scope.get(opts, "nStart")?
                && s.is_finite()
                && s >= 0.0
            {
                req.start_page = Some(s.trunc() as usize);
            }
            if let Value::Number(e) = scope.get(opts, "nEnd")?
                && e.is_finite()
                && e >= 0.0
            {
                req.end_page = Some(e.trunc() as usize);
            }
            req.shrink_to_fit = scope.get(opts, "bShrinkToFit")?.is_truthy();
        }
        _ => {
            if let Some(ui) = args.first()
                && !ui.is_nullish()
            {
                req.show_ui = ui.is_truthy();
            }
            if let Some(s) = args.get(1)
                && !s.is_nullish()
            {
                let n = scope.to_number(s)?;
                if n.is_finite() && n >= 0.0 {
                    req.start_page = Some(n.trunc() as usize);
                }
            }
            if let Some(e) = args.get(2)
                && !e.is_nullish()
            {
                let n = scope.to_number(e)?;
                if n.is_finite() && n >= 0.0 {
                    req.end_page = Some(n.trunc() as usize);
                }
            }
            if let Some(shrink) = args.get(4) {
                req.shrink_to_fit = shrink.is_truthy();
            }
        }
    }
    Ok(req)
}

fn parse_mail_args(
    scope: &mut Scope<'_>,
    args: &[Value],
    include_form: bool,
    state: &Rc<RefCell<EngineState>>,
) -> Result<MailRequest, ScriptError> {
    let mut req = MailRequest {
        show_ui: true,
        ..MailRequest::default()
    };
    match args {
        [Value::Object(opts)] => {
            let ui = scope.get(opts, "bUI")?;
            if !ui.is_nullish() {
                req.show_ui = ui.is_truthy();
            }
            let to = scope.get(opts, "cTo")?;
            req.to = js_value_to_string(scope, &to)?;
            let cc = scope.get(opts, "cCc")?;
            req.cc = js_value_to_string(scope, &cc)?;
            let bcc = scope.get(opts, "cBcc")?;
            req.bcc = js_value_to_string(scope, &bcc)?;
            let subject = scope.get(opts, "cSubject")?;
            req.subject = js_value_to_string(scope, &subject)?;
            let message = scope.get(opts, "cMsg")?;
            req.message = js_value_to_string(scope, &message)?;
        }
        _ => {
            if let Some(v) = args.first()
                && !v.is_nullish()
            {
                req.show_ui = v.is_truthy();
            }
            if let Some(v) = args.get(1) {
                req.to = js_value_to_string(scope, v)?;
            }
            if let Some(v) = args.get(2) {
                req.cc = js_value_to_string(scope, v)?;
            }
            if let Some(v) = args.get(3) {
                req.bcc = js_value_to_string(scope, v)?;
            }
            if let Some(v) = args.get(4) {
                req.subject = js_value_to_string(scope, v)?;
            }
            if let Some(v) = args.get(5) {
                req.message = js_value_to_string(scope, v)?;
            }
        }
    }
    if include_form {
        let data = submit_data(
            state.borrow().file(),
            &SubmitOptions {
                format: SubmitFormat::Fdf,
                ..SubmitOptions::default()
            },
        )
        .map_err(|e| ScriptError::error(e.to_string()))?;
        req.form_data = Some(data);
    }
    Ok(req)
}
