//! Archive mounting, mutable virtual archives, outline tree iteration, and stateful document
//! search JS classes: `MultiArchive`, `TreeArchive`, `OutlineIterator`, and `Search`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, RwLock};

use rupdf_core::archive::{
    self, Archive, ArchiveError, FolderArchive, MultiArchive as CoreMultiArchive, normalize_name,
};
use rupdf_core::{CancelToken, Quad};
use rupdf_display::{Destination, DestinationView, LinkTarget, OutlineItem};
use rupdf_js::{Class, Object, Runtime, Scope, ScriptError, Value};
use rupdf_pdf::protect::set_outline;
use rupdf_stext::{
    FlattenOptions, NeedleSyntax, SearchHit, SearchOptions, Searcher, StextOptions, TextPage,
};

use crate::script::draw::JsDisplayList;
use crate::script::geometry::JsBuffer;
use crate::script::pdf::{JsDocument, JsPage, JsPdfDocument, JsPdfPage, SharedPdfDoc};
use crate::script::state::{
    SharedScriptState, arg, quad_to_js_array, val_to_bool, val_to_bytes, val_to_i32, val_to_string,
    val_to_usize,
};
use crate::script::stext::{JsArchive, JsOutline, JsStructuredText};

/// Thread-safe mutable virtual archive backing `TreeArchive` so it can be mounted directly inside
/// a `MultiArchive`.
#[derive(Debug, Default)]
struct MutableTreeStore {
    entries: RwLock<BTreeMap<String, Arc<[u8]>>>,
}

impl MutableTreeStore {
    fn insert(&self, name: &str, bytes: Vec<u8>) {
        let key = normalize_name(name);
        if !key.is_empty() {
            let mut guard = self.entries.write().expect("TreeArchive lock poisoned");
            guard.insert(key, Arc::from(bytes));
        }
    }

    fn remove(&self, name: &str) -> bool {
        let key = normalize_name(name);
        let mut guard = self.entries.write().expect("TreeArchive lock poisoned");
        guard.remove(&key).is_some()
    }
}

impl Archive for MutableTreeStore {
    fn names(&self) -> Vec<String> {
        let guard = self.entries.read().expect("TreeArchive lock poisoned");
        guard.keys().cloned().collect()
    }

    fn contains(&self, name: &str) -> bool {
        let key = normalize_name(name);
        let guard = self.entries.read().expect("TreeArchive lock poisoned");
        guard.contains_key(&key)
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let key = normalize_name(name);
        let guard = self.entries.read().expect("TreeArchive lock poisoned");
        let Some(bytes) = guard.get(&key) else {
            return Err(ArchiveError::NotFound {
                name: name.to_owned(),
            });
        };
        if bytes.len() > limit {
            return Err(ArchiveError::TooLarge {
                name: name.to_owned(),
                limit,
            });
        }
        Ok(bytes.to_vec())
    }
}

/// Shared archive adapter so `Arc<dyn Archive>` can be boxed as `Box<dyn Archive>`.
#[derive(Debug, Clone)]
struct SharedArchiveAdapter(Arc<dyn Archive>);

impl Archive for SharedArchiveAdapter {
    fn names(&self) -> Vec<String> {
        self.0.names()
    }

    fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        self.0.read(name, limit)
    }
}

/// Mutable in-memory/directory archive exposed to `JavaScript` as `TreeArchive`.
#[derive(Debug, Clone)]
pub(crate) struct JsTreeArchive {
    store: Arc<MutableTreeStore>,
    limit: usize,
}

type MountedArchive = (String, Arc<dyn Archive>);

/// Multi-mount layered archive exposed to `JavaScript` as `MultiArchive`.
#[derive(Debug, Clone)]
pub(crate) struct JsMultiArchive {
    mounts: Rc<RefCell<Vec<MountedArchive>>>,
    limit: usize,
}

impl JsMultiArchive {
    fn build_snapshot(&self) -> CoreMultiArchive {
        let mut multi = CoreMultiArchive::new();
        for (prefix, arc) in self.mounts.borrow().iter() {
            multi.mount(prefix, Box::new(SharedArchiveAdapter(Arc::clone(arc))));
        }
        multi
    }

    fn as_dyn_archive(&self) -> Arc<dyn Archive> {
        Arc::new(self.build_snapshot())
    }
}

/// Stateful outline cursor and editor exposed to `JavaScript` as `OutlineIterator`.
#[derive(Debug, Clone)]
pub(crate) struct JsOutlineIterator {
    state: Rc<RefCell<OutlineIterState>>,
}

#[derive(Debug)]
struct OutlineIterState {
    items: Vec<OutlineItem>,
    stack: Vec<usize>,
    index: usize,
    pdf_doc: Option<SharedPdfDoc>,
}

impl OutlineIterState {
    fn current_list(&self) -> Option<&[OutlineItem]> {
        let mut list = &self.items;
        for &idx in &self.stack {
            list = &list.get(idx)?.children;
        }
        Some(list.as_slice())
    }

    fn current_list_mut(&mut self) -> Option<&mut Vec<OutlineItem>> {
        let mut list = &mut self.items;
        for &idx in &self.stack {
            list = &mut list.get_mut(idx)?.children;
        }
        Some(list)
    }

    fn is_valid(&self) -> bool {
        self.current_list()
            .is_some_and(|list| self.index < list.len())
    }

    fn sync_to_pdf(&self) -> Result<(), ScriptError> {
        let Some(doc) = &self.pdf_doc else {
            return Ok(());
        };
        let file = doc.borrow().edit.file().clone();
        let updated = set_outline(&file, &self.items)
            .map_err(|err| ScriptError::error(format!("failed to update PDF outline: {err}")))?;
        doc.borrow_mut().replace_file(updated);
        Ok(())
    }
}

impl JsOutlineIterator {
    pub(crate) fn from_items(items: Vec<OutlineItem>, pdf_doc: Option<SharedPdfDoc>) -> Self {
        Self {
            state: Rc::new(RefCell::new(OutlineIterState {
                items,
                stack: Vec::new(),
                index: 0,
                pdf_doc,
            })),
        }
    }
}

#[derive(Debug, Clone)]
struct SearchHitRecord {
    page: usize,
    needle: usize,
    text: String,
    quads: Vec<Quad>,
}

/// Stateful search session exposed to `JavaScript` as `Search`.
#[derive(Debug, Clone)]
pub(crate) struct JsSearch {
    hits: Rc<Vec<SearchHitRecord>>,
    page_count: usize,
    cursor: Rc<RefCell<usize>>,
}

/// Registers `MultiArchive`, `TreeArchive`, `OutlineIterator`, and `Search`.
pub(crate) fn register(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    register_tree_archive(runtime, Rc::clone(&state))?;
    register_multi_archive(runtime, Rc::clone(&state))?;
    register_outline_iterator(runtime)?;
    register_search(runtime)?;
    Ok(())
}

fn resolve_archive_arg(
    scope: &mut Scope<'_>,
    v: &Value,
    state: &SharedScriptState,
) -> Result<Arc<dyn Archive>, ScriptError> {
    if let Value::Object(obj) = v {
        if let Some(arc) = scope.host_value::<JsArchive>(obj) {
            return Ok(arc.inner_arc());
        }
        if let Some(tree) = scope.host_value::<JsTreeArchive>(obj) {
            let arc: Arc<dyn Archive> = tree.store.clone();
            return Ok(arc);
        }
        if let Some(multi) = scope.host_value::<JsMultiArchive>(obj) {
            return Ok(multi.as_dyn_archive());
        }
        if let Some(buf) = scope.host_value::<JsBuffer>(obj) {
            let opened = archive::open(Arc::from(buf.bytes()))
                .map_err(|err| ScriptError::error(err.to_string()))?;
            return Ok(Arc::from(opened));
        }
    }
    let path_str = val_to_string(scope, v)?;
    let resolved = state.borrow().check_path(&path_str, false)?;
    if resolved.is_dir() {
        let folder =
            FolderArchive::open(&resolved).map_err(|err| ScriptError::error(err.to_string()))?;
        return Ok(Arc::new(folder));
    }
    let bytes = state.borrow().read_file(&path_str)?;
    let opened =
        archive::open(Arc::from(bytes)).map_err(|err| ScriptError::error(err.to_string()))?;
    Ok(Arc::from(opened))
}

fn register_tree_archive(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let ctor_state = Rc::clone(&state);
    let save_state = Rc::clone(&state);

    let class = Class::<JsTreeArchive>::new("TreeArchive")
        .constructor(1, move |scope, args| {
            let limit = ctor_state.borrow().limits.max_decoded_stream;
            let store = Arc::new(MutableTreeStore::default());
            if !args.is_empty() && !args[0].is_nullish() {
                let is_empty_str = args[0].as_str().is_some_and(str::is_empty);
                if !is_empty_str {
                    let src = resolve_archive_arg(scope, &args[0], &ctor_state)?;
                    for name in src.names() {
                        let data = src
                            .read(&name, limit)
                            .map_err(|err| ScriptError::error(err.to_string()))?;
                        scope.charge(data.len())?;
                        store.insert(&name, data);
                    }
                }
            }
            Ok(JsTreeArchive { store, limit })
        })
        .method("add", 2, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            if normalize_name(&name).is_empty() {
                return Err(ScriptError::type_error(
                    "archive entry name cannot be empty",
                ));
            }
            let bytes = val_to_bytes(scope, arg(args, 1))?;
            scope.charge(bytes.len())?;
            this.store.insert(&name, bytes);
            Ok(Value::Undefined)
        })
        .method("remove", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            Ok(Value::Bool(this.store.remove(&name)))
        })
        .method("hasEntry", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            Ok(Value::Bool(this.store.contains(&name)))
        })
        .method("readEntry", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let bytes = this
                .store
                .read(&name, this.limit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("listEntries", 0, |this, _, _| {
            Ok(Value::Array(
                this.store.names().into_iter().map(Value::String).collect(),
            ))
        })
        .method("getEntryNames", 0, |this, _, _| {
            Ok(Value::Array(
                this.store.names().into_iter().map(Value::String).collect(),
            ))
        })
        .method("countEntries", 0, |this, _, _| {
            Ok(Value::Number(this.store.names().len() as f64))
        })
        .method("save", 1, move |this, scope, args| {
            let dir = val_to_string(scope, arg(args, 0))?;
            if dir.is_empty() {
                return Err(ScriptError::type_error(
                    "TreeArchive.save(dir) requires a directory path",
                ));
            }
            for name in this.store.names() {
                let data = this
                    .store
                    .read(&name, this.limit)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                let out_path = format!("{}/{}", dir.trim_end_matches(['/', '\\']), name);
                save_state.borrow().write_file(&out_path, &data)?;
            }
            Ok(Value::Undefined)
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object TreeArchive({} entries)]",
                this.store.names().len()
            )))
        });

    runtime.register(&class)
}

fn register_multi_archive(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let ctor_state = Rc::clone(&state);
    let mount_state = Rc::clone(&state);

    let class = Class::<JsMultiArchive>::new("MultiArchive")
        .constructor(0, move |_, _| {
            Ok(JsMultiArchive {
                mounts: Rc::new(RefCell::new(Vec::new())),
                limit: ctor_state.borrow().limits.max_decoded_stream,
            })
        })
        .method("mount", 2, move |this, scope, args| {
            let a0 = arg(args, 0);
            let a1 = arg(args, 1);
            // Support both `mount(archive, prefix?)` (MuPDF JS order) and `mount(prefix, archive)`.
            let second_is_archive_obj = matches!(a1, Value::Object(obj) if {
                scope.host_value::<JsArchive>(obj).is_some()
                    || scope.host_value::<JsTreeArchive>(obj).is_some()
                    || scope.host_value::<JsMultiArchive>(obj).is_some()
                    || scope.host_value::<JsBuffer>(obj).is_some()
            });
            let (arc, prefix) = if a0.as_str().is_some() && second_is_archive_obj {
                let pfx = val_to_string(scope, a0)?;
                let resolved = resolve_archive_arg(scope, a1, &mount_state)?;
                (resolved, pfx)
            } else {
                let resolved = resolve_archive_arg(scope, a0, &mount_state)?;
                let pfx = if a1.is_nullish() {
                    String::new()
                } else {
                    val_to_string(scope, a1)?
                };
                (resolved, pfx)
            };
            this.mounts.borrow_mut().push((prefix, arc));
            Ok(Value::Undefined)
        })
        .method("countEntries", 0, |this, _, _| {
            Ok(Value::Number(this.build_snapshot().names().len() as f64))
        })
        .method("listEntries", 0, |this, _, _| {
            Ok(Value::Array(
                this.build_snapshot()
                    .names()
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        })
        .method("getEntryNames", 0, |this, _, _| {
            Ok(Value::Array(
                this.build_snapshot()
                    .names()
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        })
        .method("hasEntry", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            Ok(Value::Bool(this.build_snapshot().contains(&name)))
        })
        .method("readEntry", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let bytes = this
                .build_snapshot()
                .read(&name, this.limit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object MultiArchive({} entries)]",
                this.build_snapshot().names().len()
            )))
        });

    runtime.register(&class)
}

fn parse_outline_item_from_js(
    scope: &mut Scope<'_>,
    v: &Value,
    existing_children: Vec<OutlineItem>,
) -> Result<OutlineItem, ScriptError> {
    if let Value::Object(obj) = v {
        if let Some(outline) = scope.host_value::<JsOutline>(obj) {
            let mut cloned = outline.0.clone();
            if cloned.children.is_empty() && !existing_children.is_empty() {
                cloned.children = existing_children;
            }
            return Ok(cloned);
        }
        let title_val = scope.get(obj, "title")?;
        let title = val_to_string(scope, &title_val)?;
        let open_val = scope.get(obj, "open")?;
        let open = val_to_bool(&open_val, true);
        let uri_val = scope.get(obj, "uri")?;
        let page_val = scope.get(obj, "page")?;
        let target = if !uri_val.is_nullish() {
            let uri = val_to_string(scope, &uri_val)?;
            if let Some(page_num) = uri
                .strip_prefix("#page=")
                .and_then(|s| s.parse::<usize>().ok())
            {
                Some(LinkTarget::Internal(Destination {
                    page: page_num.saturating_sub(1),
                    view: DestinationView::Fit,
                }))
            } else if uri.is_empty() {
                None
            } else {
                Some(LinkTarget::Uri(uri))
            }
        } else if !page_val.is_nullish() {
            let p = val_to_i32(scope, &page_val, -1)?;
            if p >= 0 {
                Some(LinkTarget::Internal(Destination {
                    page: p as usize,
                    view: DestinationView::Fit,
                }))
            } else {
                None
            }
        } else {
            None
        };
        return Ok(OutlineItem {
            title,
            target,
            open,
            bold: false,
            italic: false,
            color: None,
            children: existing_children,
        });
    }
    let title = val_to_string(scope, v)?;
    Ok(OutlineItem {
        title,
        target: None,
        open: true,
        bold: false,
        italic: false,
        color: None,
        children: existing_children,
    })
}

fn register_outline_iterator(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsOutlineIterator>::new("OutlineIterator")
        .constructor(1, |scope, args| {
            if args.is_empty() || args[0].is_nullish() {
                return Ok(JsOutlineIterator::from_items(Vec::new(), None));
            }
            if let Value::Object(obj) = &args[0] {
                if let Some(pdf_doc) = scope.host_value::<JsPdfDocument>(obj) {
                    let items = pdf_doc.0.borrow().snapshot_doc().outline();
                    return Ok(JsOutlineIterator::from_items(
                        items,
                        Some(Rc::clone(&pdf_doc.0)),
                    ));
                }
                if let Some(gen_doc) = scope.host_value::<JsDocument>(obj) {
                    let items = gen_doc.outline_items();
                    return Ok(JsOutlineIterator::from_items(items, None));
                }
            }
            if let Value::Array(arr) = &args[0] {
                let mut items = Vec::with_capacity(arr.len());
                for elem in arr {
                    items.push(parse_outline_item_from_js(scope, elem, Vec::new())?);
                }
                return Ok(JsOutlineIterator::from_items(items, None));
            }
            Err(ScriptError::type_error(
                "new OutlineIterator(doc?) expects a Document, PDFDocument, or Outline array",
            ))
        })
        .method("valid", 0, |this, _, _| {
            Ok(Value::Bool(this.state.borrow().is_valid()))
        })
        .method("item", 0, |this, scope, _| {
            let item_opt = {
                let st = this.state.borrow();
                st.current_list()
                    .and_then(|list| list.get(st.index).cloned())
            };
            match item_opt {
                Some(item) => Ok(Value::Object(scope.create(JsOutline(item))?)),
                None => Ok(Value::Null),
            }
        })
        .method("next", 0, |this, _, _| {
            let mut st = this.state.borrow_mut();
            let len = st.current_list().map_or(0, <[_]>::len);
            if st.index < len {
                st.index += 1;
            }
            Ok(Value::Bool(st.is_valid()))
        })
        .method("prev", 0, |this, _, _| {
            let mut st = this.state.borrow_mut();
            if st.index > 0 {
                st.index -= 1;
                Ok(Value::Bool(true))
            } else {
                Ok(Value::Bool(false))
            }
        })
        .method("down", 0, |this, _, _| {
            let mut st = this.state.borrow_mut();
            if !st.is_valid() {
                return Ok(Value::Bool(false));
            }
            let cur = st.index;
            st.stack.push(cur);
            st.index = 0;
            Ok(Value::Bool(st.is_valid()))
        })
        .method("up", 0, |this, _, _| {
            let mut st = this.state.borrow_mut();
            if let Some(parent_idx) = st.stack.pop() {
                st.index = parent_idx;
                Ok(Value::Bool(true))
            } else {
                Ok(Value::Bool(false))
            }
        })
        .method("reset", 0, |this, _, _| {
            let mut st = this.state.borrow_mut();
            st.stack.clear();
            st.index = 0;
            Ok(Value::Undefined)
        })
        .method("count", 0, |this, _, _| {
            let len = this.state.borrow().current_list().map_or(0, <[_]>::len);
            Ok(Value::Number(len as f64))
        })
        .method("insert", 1, |this, scope, args| {
            let new_item = parse_outline_item_from_js(scope, arg(args, 0), Vec::new())?;
            let mut st = this.state.borrow_mut();
            let idx = st.index;
            let Some(list) = st.current_list_mut() else {
                return Err(ScriptError::error("invalid OutlineIterator position"));
            };
            let pos = idx.min(list.len());
            list.insert(pos, new_item);
            st.index = pos;
            st.sync_to_pdf()?;
            Ok(Value::Undefined)
        })
        .method("delete", 0, |this, _, _| {
            let mut st = this.state.borrow_mut();
            let idx = st.index;
            let Some(list) = st.current_list_mut() else {
                return Ok(Value::Bool(false));
            };
            if idx >= list.len() {
                return Ok(Value::Bool(false));
            }
            list.remove(idx);
            st.sync_to_pdf()?;
            Ok(Value::Bool(true))
        })
        .method("update", 1, |this, scope, args| {
            let existing_children = {
                let st = this.state.borrow();
                st.current_list()
                    .and_then(|l| l.get(st.index))
                    .map(|item| item.children.clone())
                    .ok_or_else(|| {
                        ScriptError::range_error("OutlineIterator does not point to a valid item")
                    })?
            };
            let updated = parse_outline_item_from_js(scope, arg(args, 0), existing_children)?;
            let mut st = this.state.borrow_mut();
            let idx = st.index;
            if let Some(list) = st.current_list_mut()
                && let Some(slot) = list.get_mut(idx)
            {
                *slot = updated;
            }
            st.sync_to_pdf()?;
            Ok(Value::Undefined)
        })
        .method("toArray", 0, |this, scope, _| {
            let items = this.state.borrow().items.clone();
            crate::script::stext::outline_items_to_js(scope, &items)
        })
        .method("toString", 0, |this, _, _| {
            let st = this.state.borrow();
            Ok(Value::String(format!(
                "[object OutlineIterator(depth={}, index={}, valid={})]",
                st.stack.len(),
                st.index,
                st.is_valid()
            )))
        });

    runtime.register(&class)
}

fn parse_search_options_arg(
    scope: &mut Scope<'_>,
    v: &Value,
) -> Result<(SearchOptions, Option<usize>), ScriptError> {
    let mut opts = SearchOptions::default();
    let mut max_hits: Option<usize> = None;
    if v.is_nullish() {
        return Ok((opts, max_hits));
    }
    if let Value::Object(obj) = v {
        let ic = scope.get(obj, "ignoreCase")?;
        if !ic.is_nullish() {
            opts.ignore_case = val_to_bool(&ic, true);
        }
        let cs = scope.get(obj, "caseSensitive")?;
        if !cs.is_nullish() {
            opts.ignore_case = !val_to_bool(&cs, false);
        }
        let diac = scope.get(obj, "ignoreDiacritics")?;
        if !diac.is_nullish() {
            opts.ignore_diacritics = val_to_bool(&diac, false);
        }
        let ex = scope.get(obj, "exact")?;
        if !ex.is_nullish() && val_to_bool(&ex, false) {
            opts.syntax = NeedleSyntax::Exact;
        }
        let rx = scope.get(obj, "regex")?;
        if !rx.is_nullish() && val_to_bool(&rx, false) {
            opts.syntax = NeedleSyntax::Regexp;
        }
        let ww = scope.get(obj, "wholeWord")?;
        if !ww.is_nullish() {
            opts.whole_words = val_to_bool(&ww, false);
        }
        let wws = scope.get(obj, "wholeWords")?;
        if !wws.is_nullish() {
            opts.whole_words = val_to_bool(&wws, false);
        }
        let mh = scope.get(obj, "maxHits")?;
        if !mh.is_nullish() {
            max_hits = Some(val_to_usize(scope, &mh, usize::MAX)?.max(1));
        }
        let kl = scope.get(obj, "keepLines")?;
        let kp = scope.get(obj, "keepParagraphs")?;
        let kh = scope.get(obj, "keepHyphens")?;
        opts.flatten = FlattenOptions {
            keep_lines: val_to_bool(&kl, false),
            keep_paragraphs: val_to_bool(&kp, false),
            keep_hyphens: val_to_bool(&kh, false),
        };
        return Ok((opts, max_hits));
    }
    let text = val_to_string(scope, v)?;
    for tok in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match tok.to_ascii_lowercase().as_str() {
            "ignore-case" | "ignorecase" | "i" => opts.ignore_case = true,
            "case-sensitive" | "casesensitive" => opts.ignore_case = false,
            "ignore-diacritics" | "ignorediacritics" => opts.ignore_diacritics = true,
            "exact" => opts.syntax = NeedleSyntax::Exact,
            "regex" | "regexp" => opts.syntax = NeedleSyntax::Regexp,
            "whole-word" | "wholeword" | "whole-words" | "wholewords" => opts.whole_words = true,
            "keep-lines" | "keeplines" => opts.flatten.keep_lines = true,
            "keep-paragraphs" | "keepparagraphs" => opts.flatten.keep_paragraphs = true,
            "keep-hyphens" | "keephyphens" => opts.flatten.keep_hyphens = true,
            _ => {}
        }
    }
    Ok((opts, max_hits))
}

fn extract_hit_text(tp: &TextPage, hit: &SearchHit, needles: &[String]) -> String {
    let chars = tp.chars();
    let start = hit.chars.start as usize;
    let end = (hit.chars.end as usize).min(chars.len());
    if start < end {
        chars[start..end].iter().map(|ch| ch.c).collect()
    } else {
        needles.get(hit.needle).cloned().unwrap_or_default()
    }
}

fn records_from_page_hits(
    tp: &TextPage,
    mut raw: Vec<SearchHit>,
    needles: &[String],
    max_hits: Option<usize>,
) -> Vec<SearchHitRecord> {
    if let Some(limit) = max_hits {
        raw.truncate(limit);
    }
    raw.into_iter()
        .map(|hit| {
            let text = extract_hit_text(tp, &hit, needles);
            SearchHitRecord {
                page: hit.page,
                needle: hit.needle,
                text,
                quads: hit.quads,
            }
        })
        .collect()
}

fn records_from_doc_hits(
    mut raw: Vec<SearchHit>,
    needles: &[String],
    max_hits: Option<usize>,
    mut load_page: impl FnMut(usize) -> Option<TextPage>,
) -> Vec<SearchHitRecord> {
    if let Some(limit) = max_hits {
        raw.truncate(limit);
    }
    let mut cached: Option<(usize, TextPage)> = None;
    let mut out = Vec::with_capacity(raw.len());
    for hit in raw {
        if cached.as_ref().is_none_or(|(idx, _)| *idx != hit.page) {
            cached = load_page(hit.page).map(|tp| (hit.page, tp));
        }
        let text = match &cached {
            Some((idx, tp)) if *idx == hit.page => extract_hit_text(tp, &hit, needles),
            _ => needles.get(hit.needle).cloned().unwrap_or_default(),
        };
        out.push(SearchHitRecord {
            page: hit.page,
            needle: hit.needle,
            text,
            quads: hit.quads,
        });
    }
    out
}

fn search_hit_to_js(scope: &mut Scope<'_>, hit: &SearchHitRecord) -> Result<Object, ScriptError> {
    let obj = scope.object()?;
    scope.set(&obj, "page", &Value::Number(hit.page as f64))?;
    scope.set(&obj, "needle", &Value::Number(hit.needle as f64))?;
    scope.set(&obj, "text", &Value::String(hit.text.clone()))?;
    scope.set(
        &obj,
        "quads",
        &Value::Array(hit.quads.iter().copied().map(quad_to_js_array).collect()),
    )?;
    Ok(obj)
}

fn register_search(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsSearch>::new("Search")
        .constructor(3, |scope, args| {
            let target = arg(args, 0);
            let needle_val = arg(args, 1);
            let needles: Vec<String> = match needle_val {
                Value::Array(items) => {
                    let mut list = Vec::with_capacity(items.len());
                    for item in items {
                        let s = val_to_string(scope, item)?;
                        if !s.is_empty() {
                            list.push(s);
                        }
                    }
                    list
                }
                other => {
                    let s = val_to_string(scope, other)?;
                    if s.is_empty() { Vec::new() } else { vec![s] }
                }
            };
            if needles.is_empty() {
                return Ok(JsSearch {
                    hits: Rc::new(Vec::new()),
                    page_count: 0,
                    cursor: Rc::new(RefCell::new(0)),
                });
            }

            let (opts, max_hits) = parse_search_options_arg(scope, arg(args, 2))?;
            let needle_refs: Vec<&str> = needles.iter().map(String::as_str).collect();

            let (hits, page_count) = if let Value::Object(obj) = target {
                if let Some(stext) = scope.host_value::<JsStructuredText>(obj) {
                    let searcher = Searcher::new(&needle_refs, &opts)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    let tp = stext.0.borrow();
                    let raw = searcher.search_page(&tp, 0);
                    (records_from_page_hits(&tp, raw, &needles, max_hits), 1)
                } else if let Some(pdf_doc) = scope.host_value::<JsPdfDocument>(obj) {
                    let doc = pdf_doc.0.borrow().snapshot_doc();
                    let pc = doc.page_count();
                    let found = doc
                        .search_all(&needle_refs, &opts)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    let records = records_from_doc_hits(found, &needles, max_hits, |p| {
                        doc.page(p).ok()?.text(&StextOptions::default()).ok()
                    });
                    (records, pc)
                } else if let Some(gen_doc) = scope.host_value::<JsDocument>(obj) {
                    let (found, pc) = gen_doc.run_search(&needle_refs, &opts)?;
                    let records = records_from_doc_hits(found, &needles, max_hits, |p| {
                        gen_doc.extract_page_text(p)
                    });
                    (records, pc)
                } else if let Some(pdf_page) = scope.host_value::<JsPdfPage>(obj) {
                    let (tp, page_idx) = pdf_page.extract_text_page()?;
                    let searcher = Searcher::new(&needle_refs, &opts)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    let raw = searcher.search_page(&tp, page_idx);
                    (records_from_page_hits(&tp, raw, &needles, max_hits), 1)
                } else if let Some(gen_page) = scope.host_value::<JsPage>(obj) {
                    let (tp, page_idx) = gen_page.extract_text_page()?;
                    let searcher = Searcher::new(&needle_refs, &opts)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    let raw = searcher.search_page(&tp, page_idx);
                    (records_from_page_hits(&tp, raw, &needles, max_hits), 1)
                } else if let Some(dl) = scope.host_value::<JsDisplayList>(obj) {
                    let list = dl.snapshot();
                    let tp = TextPage::from_display_list(
                        &list,
                        &StextOptions::default(),
                        &CancelToken::new(),
                    )
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                    let searcher = Searcher::new(&needle_refs, &opts)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    let raw = searcher.search_page(&tp, 0);
                    (records_from_page_hits(&tp, raw, &needles, max_hits), 1)
                } else {
                    return Err(ScriptError::type_error(
                        "Search target must be a Document, PDFDocument, Page, PDFPage, StructuredText, or DisplayList",
                    ));
                }
            } else {
                return Err(ScriptError::type_error(
                    "Search target must be a Document, PDFDocument, Page, PDFPage, StructuredText, or DisplayList",
                ));
            };

            Ok(JsSearch {
                hits: Rc::new(hits),
                page_count,
                cursor: Rc::new(RefCell::new(0)),
            })
        })
        .method("search", 0, |this, scope, _| {
            let mut out = Vec::with_capacity(this.hits.len());
            for hit in this.hits.iter() {
                out.push(Value::Object(search_hit_to_js(scope, hit)?));
            }
            Ok(Value::Array(out))
        })
        .method("hits", 0, |this, scope, _| {
            let mut out = Vec::with_capacity(this.hits.len());
            for hit in this.hits.iter() {
                out.push(Value::Object(search_hit_to_js(scope, hit)?));
            }
            Ok(Value::Array(out))
        })
        .method("count", 0, |this, _, _| {
            Ok(Value::Number(this.hits.len() as f64))
        })
        .method("pageCount", 0, |this, _, _| {
            Ok(Value::Number(this.page_count as f64))
        })
        .method("pageHits", 1, |this, scope, args| {
            let page = val_to_usize(scope, arg(args, 0), 0)?;
            let mut out = Vec::new();
            for hit in this.hits.iter().filter(|h| h.page == page) {
                out.push(Value::Object(search_hit_to_js(scope, hit)?));
            }
            Ok(Value::Array(out))
        })
        .method("next", 0, |this, scope, _| {
            let idx = *this.cursor.borrow();
            let Some(hit) = this.hits.get(idx) else {
                return Ok(Value::Null);
            };
            *this.cursor.borrow_mut() = idx + 1;
            Ok(Value::Object(search_hit_to_js(scope, hit)?))
        })
        .method("reset", 0, |this, _, _| {
            *this.cursor.borrow_mut() = 0;
            Ok(Value::Undefined)
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object Search({} hits)]",
                this.hits.len()
            )))
        });

    runtime.register(&class)
}
