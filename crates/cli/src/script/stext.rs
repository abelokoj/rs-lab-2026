//! Document structure, archive, HTML story, and writer JS host classes:
//! `StructuredText`, `Outline`, `Link`, `Archive`, `Story`, and `DocumentWriter`.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use rupdf::{Sink, create_writer};
use rupdf_core::archive::{self, Archive, FolderArchive};
use rupdf_core::{Matrix, Quad, Rect};
use rupdf_display::{DisplayList, Link, LinkTarget, OutlineItem, TextFont};
use rupdf_font::WritingMode;
use rupdf_js::{Class, Object, Runtime, Scope, ScriptError, Value};
use rupdf_output::{DocumentInfo, DocumentWriter, OutputFormat, SharedBuffer, WriterOptions};
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{Fit, HtmlSource, Story};
use rupdf_stext::{
    BlockContent, OutputFormat as StextFormat, OutputOptions as StextOutputOptions, SearchOptions,
    Searcher, SelectionMode, StextOptions, TextDevice, TextPage,
};

use crate::script::draw::{
    DeviceBackend, JsDevice, JsDisplayList, JsFont, JsImage, replay_list_to_js_device,
};
use crate::script::geometry::JsBuffer;
use crate::script::state::{
    SharedScriptState, arg, json_to_js_value, matrix_to_js_array, quad_to_js_array,
    rect_to_js_array, val_to_f32, val_to_matrix, val_to_point, val_to_rect, val_to_string,
};

/// Extracted structured text exposed as `StructuredText`.
#[derive(Debug, Clone)]
pub(crate) struct JsStructuredText(pub(crate) Rc<RefCell<TextPage>>);

impl JsStructuredText {
    pub(crate) fn new(page: TextPage) -> Self {
        Self(Rc::new(RefCell::new(page)))
    }

    fn format_as(&self, fmt: StextFormat) -> Result<String, ScriptError> {
        let mut buf = Vec::new();
        self.0
            .borrow()
            .write_to(&mut buf, fmt, 0, &StextOutputOptions::default())
            .map_err(|err| ScriptError::error(err.to_string()))?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// Outline bookmark entry exposed as `Outline`.
#[derive(Debug, Clone)]
pub(crate) struct JsOutline(pub(crate) OutlineItem);

/// Hyperlink exposed as `Link`.
#[derive(Debug, Clone)]
pub(crate) struct JsLink(pub(crate) Link);

/// Archive reader exposed as `Archive`.
#[derive(Debug, Clone)]
pub(crate) struct JsArchive {
    inner: Arc<dyn Archive>,
    limit: usize,
}

impl JsArchive {
    pub(crate) fn inner_arc(&self) -> Arc<dyn Archive> {
        Arc::clone(&self.inner)
    }
}

/// HTML layout story exposed as `Story`.
#[derive(Debug)]
pub(crate) struct JsStory(pub(crate) RefCell<Story>);

/// Mutable state backing [`JsDocumentWriter`].
pub(crate) struct WriterCell {
    pub(crate) writer: Option<Box<dyn DocumentWriter>>,
    pub(crate) buffer: Option<SharedBuffer>,
    pub(crate) cached_bytes: Vec<u8>,
    pub(crate) target_buffer: Option<JsBuffer>,
    pub(crate) open_device: Option<JsDevice>,
}

impl WriterCell {
    pub(crate) fn commit_page(&mut self, list: &DisplayList) -> Result<(), ScriptError> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(ScriptError::error("DocumentWriter is already closed"));
        };
        writer
            .add_page(list)
            .map_err(|err| ScriptError::error(err.to_string()))
    }

    pub(crate) fn drain_buffer(&mut self) {
        if let Some(buf) = self.buffer.as_ref() {
            let chunk = buf.take();
            if !chunk.is_empty() {
                if let Some(dst) = self.target_buffer.as_ref() {
                    dst.extend_from_slice(&chunk);
                }
                self.cached_bytes.extend_from_slice(&chunk);
            }
        }
    }
}

/// Streaming document writer exposed as `DocumentWriter`.
#[derive(Clone)]
pub(crate) struct JsDocumentWriter(pub(crate) Rc<RefCell<WriterCell>>);

/// Registers `StructuredText`, `Outline`, `Link`, `Archive`, `Story`, and `DocumentWriter`.
pub(crate) fn register(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    register_structured_text(runtime)?;
    register_outline(runtime)?;
    register_link(runtime)?;
    register_archive(runtime, Rc::clone(&state))?;
    register_story(runtime)?;
    register_document_writer(runtime, state)?;
    Ok(())
}

fn register_structured_text(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsStructuredText>::new("StructuredText")
        .constructor(0, |_, _| Ok(JsStructuredText::new(TextPage::default())))
        .method("toDevice", 1, |this, scope, args| {
            let bounds = val_to_rect(scope, arg(args, 0))?;
            let dev = TextDevice::new(bounds, StextOptions::default());
            Ok(Value::Object(scope.create(JsDevice::new(
                DeviceBackend::StructuredText {
                    target: Rc::clone(&this.0),
                    builder: Some(Box::new(dev)),
                },
            ))?))
        })
        .method("asText", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Text)?))
        })
        .method("asHTML", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Html)?))
        })
        .method("asXHTML", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Xhtml)?))
        })
        .method("asXML", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Xml)?))
        })
        .method("asJSON", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Json)?))
        })
        .method("asMarkdown", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Markdown)?))
        })
        .method("asCSV", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Csv)?))
        })
        .method("search", 1, |this, scope, args| {
            let needle = val_to_string(scope, arg(args, 0))?;
            let searcher = Searcher::new([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let hits = searcher.search_page(&this.0.borrow(), 0);
            let out: Vec<Value> = hits
                .into_iter()
                .map(|h| Value::Array(h.quads.into_iter().map(quad_to_js_array).collect()))
                .collect();
            Ok(Value::Array(out))
        })
        .method("highlight", 2, |this, scope, args| {
            let a = val_to_point(scope, arg(args, 0))?;
            let b = val_to_point(scope, arg(args, 1))?;
            let quads = this.0.borrow().highlight(a, b);
            Ok(Value::Array(
                quads.into_iter().map(quad_to_js_array).collect(),
            ))
        })
        .method("copy", 2, |this, scope, args| {
            if args.is_empty() {
                return Ok(Value::String(this.format_as(StextFormat::Text)?));
            }
            let a = val_to_point(scope, arg(args, 0))?;
            let b = val_to_point(scope, arg(args, 1))?;
            let page = this.0.borrow();
            let sel = page.select(a, b, SelectionMode::Character);
            Ok(Value::String(page.copy(sel.chars)))
        })
        .method("getBounds", 0, |this, _, _| {
            Ok(rect_to_js_array(this.0.borrow().bounds()))
        })
        .method("isEmpty", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().blocks().is_empty()))
        })
        .method("snapSelection", 3, |this, scope, args| {
            let a = val_to_point(scope, arg(args, 0))?;
            let b = val_to_point(scope, arg(args, 1))?;
            let mode = match val_to_string(scope, arg(args, 2))?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "word" | "1" => SelectionMode::Word,
                "line" | "2" => SelectionMode::Line,
                _ => SelectionMode::Character,
            };
            let sel = this.0.borrow().select(a, b, mode);
            let quads = this.0.borrow().highlight(a, b);
            let obj = scope.object()?;
            scope.set(
                &obj,
                "text",
                &Value::String(this.0.borrow().copy(sel.chars)),
            )?;
            scope.set(
                &obj,
                "quads",
                &Value::Array(quads.into_iter().map(quad_to_js_array).collect()),
            )?;
            Ok(Value::Object(obj))
        })
        .method("getBlocks", 0, |this, scope, _| {
            let json_text = this.format_as(StextFormat::Json)?;
            let parsed: serde_json::Value = serde_json::from_str(&json_text)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            if let Some(blocks) = parsed.get("blocks") {
                json_to_js_value(scope, blocks)
            } else {
                Ok(Value::Array(Vec::new()))
            }
        })
        .method("walk", 1, |this, scope, args| {
            let Value::Object(walker) = arg(args, 0) else {
                return Err(ScriptError::type_error("walk requires a walker object"));
            };
            let page = this.0.borrow().clone();
            for block in page.blocks() {
                match &block.content {
                    BlockContent::Text(tb) => {
                        call_walker(
                            scope,
                            walker,
                            "beginTextBlock",
                            &[rect_to_js_array(block.bbox)],
                        )?;
                        for line in page.block_lines(tb) {
                            call_walker(
                                scope,
                                walker,
                                "beginLine",
                                &[
                                    rect_to_js_array(line.bbox),
                                    Value::Number(if line.writing_mode == WritingMode::Vertical {
                                        1.0
                                    } else {
                                        0.0
                                    }),
                                    Value::Array(vec![
                                        Value::Number(f64::from(line.direction.x)),
                                        Value::Number(f64::from(line.direction.y)),
                                    ]),
                                ],
                            )?;
                            for ch in page.line_chars(line) {
                                let font_val = match page.font(ch.font) {
                                    Some(fi) => match &fi.source {
                                        TextFont::Font(f) => {
                                            Value::Object(scope.create(JsFont(f.clone()))?)
                                        }
                                        TextFont::Program(_) => Value::String(fi.name.clone()),
                                    },
                                    None => Value::Null,
                                };
                                let color_val = Value::Array(vec![
                                    Value::Number(f64::from(ch.color.r) / 255.0),
                                    Value::Number(f64::from(ch.color.g) / 255.0),
                                    Value::Number(f64::from(ch.color.b) / 255.0),
                                ]);
                                call_walker(
                                    scope,
                                    walker,
                                    "onChar",
                                    &[
                                        Value::String(ch.c.to_string()),
                                        Value::Array(vec![
                                            Value::Number(f64::from(ch.origin.x)),
                                            Value::Number(f64::from(ch.origin.y)),
                                        ]),
                                        font_val,
                                        Value::Number(f64::from(ch.size)),
                                        quad_to_js_array(ch.quad),
                                        color_val,
                                    ],
                                )?;
                            }
                            call_walker(scope, walker, "endLine", &[])?;
                        }
                        call_walker(scope, walker, "endTextBlock", &[])?;
                    }
                    BlockContent::Image(ib) => {
                        let img = Value::Object(scope.create(JsImage {
                            image: ib.image.clone(),
                            dpi: (72.0, 72.0),
                            interpolate: std::cell::Cell::new(true),
                        })?);
                        call_walker(
                            scope,
                            walker,
                            "onImageBlock",
                            &[
                                rect_to_js_array(block.bbox),
                                matrix_to_js_array(ib.transform),
                                img,
                            ],
                        )?;
                    }
                    _ => {}
                }
            }
            Ok(Value::Undefined)
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(this.format_as(StextFormat::Text)?))
        });

    runtime.register(&class)
}

fn call_walker(
    scope: &mut Scope<'_>,
    walker: &Object,
    name: &str,
    args: &[Value],
) -> Result<(), ScriptError> {
    let prop = scope.get(walker, name)?;
    if let Value::Object(func) = prop
        && scope.is_function(&func)
    {
        scope.call(&func, &Value::Object(walker.clone()), args)?;
    }
    Ok(())
}

/// Converts [`OutlineItem`] slice into a JS array of `Outline` objects.
pub(crate) fn outline_items_to_js(
    scope: &mut Scope<'_>,
    items: &[OutlineItem],
) -> Result<Value, ScriptError> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(Value::Object(scope.create(JsOutline(item.clone()))?));
    }
    Ok(Value::Array(out))
}

fn target_uri(target: &LinkTarget) -> String {
    match target {
        LinkTarget::Uri(u) => u.clone(),
        LinkTarget::Internal(dest) => format!("#page={}", dest.page + 1),
        LinkTarget::File { path, .. } => path.clone(),
        LinkTarget::Attachment { name, .. } => name.clone(),
        LinkTarget::Named(n) => format!("#{n}"),
        LinkTarget::Command(c) => c.clone(),
        LinkTarget::Launch(cmd) => cmd.clone(),
        LinkTarget::Script(_) => "javascript:".to_owned(),
        _ => String::new(),
    }
}

fn target_page(target: &LinkTarget) -> Option<usize> {
    match target {
        LinkTarget::Internal(dest) => Some(dest.page),
        _ => None,
    }
}

fn register_outline(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsOutline>::new("Outline")
        .constructor(2, |scope, args| {
            let title = val_to_string(scope, arg(args, 0))?;
            let uri = val_to_string(scope, arg(args, 1))?;
            let target = if uri.is_empty() {
                None
            } else {
                Some(LinkTarget::Uri(uri))
            };
            Ok(JsOutline(OutlineItem {
                title,
                target,
                open: true,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            }))
        })
        .property("title", |this, _| Ok(Value::String(this.0.title.clone())))
        .property("uri", |this, _| {
            Ok(this
                .0
                .target
                .as_ref()
                .map_or(Value::Null, |t| Value::String(target_uri(t))))
        })
        .property("page", |this, _| {
            Ok(this
                .0
                .target
                .as_ref()
                .and_then(target_page)
                .map_or(Value::Number(-1.0), |p| Value::Number(p as f64)))
        })
        .property("open", |this, _| Ok(Value::Bool(this.0.open)))
        .property("down", |this, scope| {
            if this.0.children.is_empty() {
                Ok(Value::Null)
            } else {
                outline_items_to_js(scope, &this.0.children)
            }
        })
        .property("children", |this, scope| {
            outline_items_to_js(scope, &this.0.children)
        })
        .method("getTitle", 0, |this, _, _| {
            Ok(Value::String(this.0.title.clone()))
        })
        .method("getURI", 0, |this, _, _| {
            Ok(this
                .0
                .target
                .as_ref()
                .map_or(Value::Null, |t| Value::String(target_uri(t))))
        })
        .method("getPage", 0, |this, _, _| {
            Ok(this
                .0
                .target
                .as_ref()
                .and_then(target_page)
                .map_or(Value::Number(-1.0), |p| Value::Number(p as f64)))
        })
        .method("isOpen", 0, |this, _, _| Ok(Value::Bool(this.0.open)))
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(this.0.title.clone()))
        });

    runtime.register(&class)
}

/// Converts [`Link`] list into a JS array of `Link` objects.
pub(crate) fn links_to_js(scope: &mut Scope<'_>, links: &[Link]) -> Result<Value, ScriptError> {
    let mut out = Vec::with_capacity(links.len());
    for link in links {
        out.push(Value::Object(scope.create(JsLink(link.clone()))?));
    }
    Ok(Value::Array(out))
}

fn link_bounds(link: &Link) -> Rect {
    link.areas
        .iter()
        .fold(Rect::INVALID, |acc, q| acc.enclose(q.bounds()))
}

fn register_link(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class =
        Class::<JsLink>::new("Link")
            .constructor(2, |scope, args| {
                let rect = val_to_rect(scope, arg(args, 0))?;
                let uri = val_to_string(scope, arg(args, 1))?;
                Ok(JsLink(Link {
                    areas: vec![Quad::from_rect(rect)],
                    target: LinkTarget::Uri(uri),
                    description: None,
                }))
            })
            .property("bounds", |this, _| {
                Ok(rect_to_js_array(link_bounds(&this.0)))
            })
            .property("uri", |this, _| {
                Ok(Value::String(target_uri(&this.0.target)))
            })
            .method("getBounds", 0, |this, _, _| {
                Ok(rect_to_js_array(link_bounds(&this.0)))
            })
            .method("getURI", 0, |this, _, _| {
                Ok(Value::String(target_uri(&this.0.target)))
            })
            .method("getPage", 0, |this, _, _| {
                Ok(target_page(&this.0.target)
                    .map_or(Value::Number(-1.0), |p| Value::Number(p as f64)))
            })
            .method("isExternal", 0, |this, _, _| {
                Ok(Value::Bool(matches!(
                    this.0.target,
                    LinkTarget::Uri(_) | LinkTarget::File { .. } | LinkTarget::Launch(_)
                )))
            })
            .method("toString", 0, |this, _, _| {
                Ok(Value::String(target_uri(&this.0.target)))
            });

    runtime.register(&class)
}

fn register_archive(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    let class = Class::<JsArchive>::new("Archive")
        .constructor(1, move |scope, args| {
            let limit = state.borrow().limits.max_decoded_stream;
            let first = arg(args, 0);
            if let Value::Object(obj) = first
                && let Some(buf) = scope.host_value::<JsBuffer>(obj)
            {
                let arc = archive::open(Arc::from(buf.bytes()))
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                return Ok(JsArchive {
                    inner: Arc::from(arc),
                    limit,
                });
            }
            let path_str = val_to_string(scope, first)?;
            let resolved = state.borrow().check_path(&path_str, false)?;
            if resolved.is_dir() {
                let folder = FolderArchive::open(&resolved)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                return Ok(JsArchive {
                    inner: Arc::new(folder),
                    limit,
                });
            }
            let bytes = state.borrow().read_file(&path_str)?;
            let arc = archive::open(Arc::from(bytes))
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(JsArchive {
                inner: Arc::from(arc),
                limit,
            })
        })
        .method("hasEntry", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            Ok(Value::Bool(this.inner.contains(&name)))
        })
        .method("readEntry", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let data = this
                .inner
                .read(&name, this.limit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(data.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(data))?))
        })
        .method("listEntries", 0, |this, _, _| {
            Ok(Value::Array(
                this.inner.names().into_iter().map(Value::String).collect(),
            ))
        })
        .method("getEntryNames", 0, |this, _, _| {
            Ok(Value::Array(
                this.inner.names().into_iter().map(Value::String).collect(),
            ))
        })
        .method("countEntries", 0, |this, _, _| {
            Ok(Value::Number(this.inner.names().len() as f64))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object Archive({} entries)]",
                this.inner.names().len()
            )))
        });

    runtime.register(&class)
}

fn register_story(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsStory>::new("Story")
        .constructor(3, |scope, args| {
            let html = val_to_string(scope, arg(args, 0))?;
            let css = val_to_string(scope, arg(args, 1))?;
            let em = val_to_f32(scope, arg(args, 2), 12.0)?;
            let mut opts = ReflowOpenOptions::default();
            opts.layout.user_css = css;
            if em > 0.0 {
                opts.layout.font_size = em;
            }
            let story = Story::new(HtmlSource::new(html, ""), &opts);
            Ok(JsStory(RefCell::new(story)))
        })
        .method("place", 1, |this, scope, args| {
            let area = val_to_rect(scope, arg(args, 0))?;
            let placement = this
                .0
                .borrow_mut()
                .place(area)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let obj = scope.object()?;
            scope.set(&obj, "more", &Value::Bool(placement.more))?;
            scope.set(&obj, "filled", &rect_to_js_array(placement.filled))?;
            scope.set(&obj, "area", &rect_to_js_array(placement.area))?;
            scope.set(&obj, "scale", &Value::Number(f64::from(placement.scale)))?;
            Ok(Value::Object(obj))
        })
        .method("placeFitted", 3, |this, scope, args| {
            let area = val_to_rect(scope, arg(args, 0))?;
            let mode = val_to_string(scope, arg(args, 1))?.to_ascii_lowercase();
            let limit = val_to_f32(scope, arg(args, 2), 10_000.0)?;
            let fit = match mode.as_str() {
                "scale" => Fit::Scale {
                    least: 0.1,
                    most: limit.max(0.1),
                },
                "width" => Fit::Width {
                    least: area.width().max(1.0),
                    most: limit.max(area.width().max(1.0)),
                },
                _ => Fit::Height {
                    most: limit.max(area.height().max(1.0)),
                },
            };
            let placement = this
                .0
                .borrow_mut()
                .place_fitted(area, fit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let obj = scope.object()?;
            scope.set(&obj, "more", &Value::Bool(placement.more))?;
            scope.set(&obj, "filled", &rect_to_js_array(placement.filled))?;
            scope.set(&obj, "area", &rect_to_js_array(placement.area))?;
            scope.set(&obj, "scale", &Value::Number(f64::from(placement.scale)))?;
            Ok(Value::Object(obj))
        })
        .method("draw", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let mut builder = DisplayList::builder(Rect::INFINITE);
            this.0
                .borrow_mut()
                .draw(&mut builder, Matrix::IDENTITY)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let list = builder.finish();
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("advance", 0, |this, _, _| {
            this.0.borrow_mut().advance();
            Ok(Value::Undefined)
        })
        .method("reset", 0, |this, _, _| {
            this.0.borrow_mut().restart();
            Ok(Value::Undefined)
        })
        .method("isFinished", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().is_finished()))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object Story(finished={})]",
                this.0.borrow().is_finished()
            )))
        });

    runtime.register(&class)
}

fn register_document_writer(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let class = Class::<JsDocumentWriter>::new("DocumentWriter")
        .constructor(3, move |scope, args| {
            let target = arg(args, 0);
            let explicit_fmt = val_to_string(scope, arg(args, 1))?;
            let opt_str = val_to_string(scope, arg(args, 2))?;

            let writer_opts = if opt_str.is_empty() {
                WriterOptions::default()
            } else {
                WriterOptions::parse(&opt_str).map_err(|err| ScriptError::error(err.to_string()))?
            };

            let (sink, shared_buf, target_buffer, inferred_fmt) = if let Value::Object(obj) = target
                && let Some(js_buf) = scope.host_value::<JsBuffer>(obj)
            {
                let (sink, buf) = Sink::memory();
                let fmt = if explicit_fmt.is_empty() {
                    OutputFormat::Pdf
                } else {
                    OutputFormat::from_name(&explicit_fmt)
                        .map_err(|err| ScriptError::error(err.to_string()))?
                };
                (sink, Some(buf), Some((*js_buf).clone()), fmt)
            } else {
                let path = val_to_string(scope, target)?;
                if path.is_empty() {
                    let (sink, buf) = Sink::memory();
                    let fmt = if explicit_fmt.is_empty() {
                        OutputFormat::Pdf
                    } else {
                        OutputFormat::from_name(&explicit_fmt)
                            .map_err(|err| ScriptError::error(err.to_string()))?
                    };
                    (sink, Some(buf), None, fmt)
                } else {
                    let resolved = state.borrow().check_path(&path, true)?;
                    let fmt = if !explicit_fmt.is_empty() {
                        OutputFormat::from_name(&explicit_fmt)
                            .map_err(|err| ScriptError::error(err.to_string()))?
                    } else {
                        OutputFormat::from_path(Path::new(&path)).unwrap_or(OutputFormat::Pdf)
                    };
                    (Sink::path(resolved), None, None, fmt)
                }
            };

            let writer = create_writer(inferred_fmt, writer_opts, sink)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(JsDocumentWriter(Rc::new(RefCell::new(WriterCell {
                writer: Some(writer),
                buffer: shared_buf,
                cached_bytes: Vec::new(),
                target_buffer,
                open_device: None,
            }))))
        })
        .method("beginPage", 1, |this, scope, args| {
            let bounds = val_to_rect(scope, arg(args, 0))?;
            let dev = JsDevice::new(DeviceBackend::WriterPage {
                writer: Rc::clone(&this.0),
                builder: Some(Box::new(DisplayList::builder(bounds))),
            });
            this.0.borrow_mut().open_device = Some(dev.clone());
            Ok(Value::Object(scope.create(dev)?))
        })
        .method("endPage", 0, |this, _, _| {
            let open = this.0.borrow_mut().open_device.take();
            if let Some(dev) = open {
                dev.close_device()?;
            }
            Ok(Value::Undefined)
        })
        .method("addPage", 1, |this, scope, args| {
            let Value::Object(obj) = arg(args, 0) else {
                return Err(ScriptError::type_error("addPage requires a DisplayList"));
            };
            let dl = scope
                .host_value::<JsDisplayList>(obj)
                .ok_or_else(|| ScriptError::type_error("addPage requires a DisplayList"))?;
            let list = dl.snapshot();
            this.0.borrow_mut().commit_page(&list)?;
            Ok(Value::Undefined)
        })
        .method("setInfo", 1, |this, scope, args| {
            let Value::Object(obj) = arg(args, 0) else {
                return Ok(Value::Undefined);
            };
            let opt_field =
                |scope: &mut Scope<'_>, key: &str| -> Result<Option<String>, ScriptError> {
                    let v = scope.get(obj, key)?;
                    if v.is_nullish() {
                        Ok(None)
                    } else {
                        Ok(Some(val_to_string(scope, &v)?))
                    }
                };
            let mut info = DocumentInfo::default();
            info.title = opt_field(scope, "title")?;
            info.author = opt_field(scope, "author")?;
            info.subject = opt_field(scope, "subject")?;
            info.keywords = opt_field(scope, "keywords")?;
            info.language = opt_field(scope, "language")?;
            if let Some(writer) = this.0.borrow_mut().writer.as_mut() {
                writer.set_info(&info);
            }
            Ok(Value::Undefined)
        })
        .method("close", 0, |this, _, _| {
            let open = this.0.borrow_mut().open_device.take();
            if let Some(dev) = open {
                dev.close_device()?;
            }
            let writer = this.0.borrow_mut().writer.take();
            if let Some(w) = writer {
                w.finish()
                    .map_err(|err| ScriptError::error(err.to_string()))?;
            }
            this.0.borrow_mut().drain_buffer();
            Ok(Value::Undefined)
        })
        .method("getBuffer", 0, |this, scope, _| {
            let bytes = {
                let mut cell = this.0.borrow_mut();
                cell.drain_buffer();
                cell.cached_bytes.clone()
            };
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object DocumentWriter]".to_owned()))
        });

    runtime.register(&class)
}
