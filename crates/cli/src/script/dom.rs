//! Mutable XML/HTML `DOM` tree wrapper over `rupdf_core::xml` exposed to `JavaScript` as `DOM`.

use std::cell::RefCell;
use std::rc::Rc;

use rupdf_core::xml::{
    Document as XmlDocument, Node as XmlNode, NodeKind, escape_attribute, escape_text,
};
use rupdf_js::{Class, Runtime, Scope, ScriptError, Value};

use crate::script::geometry::JsBuffer;
use crate::script::state::{SharedScriptState, arg, set_fn, val_to_bytes, val_to_string};

#[derive(Debug, Clone, PartialEq, Eq)]
enum DomKind {
    Document,
    Element(String),
    Text(String),
}

#[derive(Debug, Clone)]
struct DomNode {
    kind: DomKind,
    attrs: Vec<(String, String)>,
    parent: Option<usize>,
    first_child: Option<usize>,
    last_child: Option<usize>,
    prev_sibling: Option<usize>,
    next_sibling: Option<usize>,
}

#[derive(Debug, Default)]
pub(crate) struct DomTree {
    nodes: Vec<DomNode>,
}

impl DomTree {
    fn new_empty() -> Self {
        let mut tree = Self { nodes: Vec::new() };
        let _ = tree.alloc(DomKind::Document);
        tree
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        let mut tree = Self::new_empty();
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return tree;
        }
        let parsed = XmlDocument::parse_lenient(bytes);
        for child in parsed.document_node().children() {
            if let Some(id) = tree.import_xml_node(child) {
                let _ = tree.append_child(0, id);
            }
        }
        tree
    }

    fn import_xml_node(&mut self, xml: XmlNode<'_>) -> Option<usize> {
        match xml.kind() {
            NodeKind::Element => {
                let id = self.alloc(DomKind::Element(xml.name().to_owned()));
                let attrs: Vec<(String, String)> = xml
                    .attributes()
                    .map(|a| (a.name().to_owned(), a.value().to_owned()))
                    .collect();
                self.nodes[id].attrs = attrs;
                for child in xml.children() {
                    if let Some(cid) = self.import_xml_node(child) {
                        let _ = self.append_child(id, cid);
                    }
                }
                Some(id)
            }
            NodeKind::Text | NodeKind::CData => {
                let val = xml.value().unwrap_or("");
                if val.is_empty() {
                    None
                } else {
                    Some(self.alloc(DomKind::Text(val.to_owned())))
                }
            }
            _ => None,
        }
    }

    fn alloc(&mut self, kind: DomKind) -> usize {
        let id = self.nodes.len();
        self.nodes.push(DomNode {
            kind,
            attrs: Vec::new(),
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
        });
        id
    }

    fn first_element_under_doc(&self) -> Option<usize> {
        let mut cur = self.nodes.first()?.first_child;
        while let Some(id) = cur {
            if matches!(self.nodes[id].kind, DomKind::Element(_)) {
                return Some(id);
            }
            cur = self.nodes[id].next_sibling;
        }
        None
    }

    fn root_for(&self, start: usize) -> usize {
        if matches!(self.nodes[start].kind, DomKind::Document) {
            return self.first_element_under_doc().unwrap_or(start);
        }
        let mut cur = start;
        while let Some(parent) = self.nodes[cur].parent {
            if matches!(self.nodes[parent].kind, DomKind::Document) {
                break;
            }
            cur = parent;
        }
        cur
    }

    fn is_ancestor(&self, ancestor: usize, mut node: usize) -> bool {
        if ancestor == node {
            return true;
        }
        while let Some(p) = self.nodes[node].parent {
            if p == ancestor {
                return true;
            }
            node = p;
        }
        false
    }

    fn detach(&mut self, id: usize) {
        let Some(parent) = self.nodes[id].parent.take() else {
            return;
        };
        let prev = self.nodes[id].prev_sibling.take();
        let next = self.nodes[id].next_sibling.take();
        if let Some(p) = prev {
            self.nodes[p].next_sibling = next;
        } else {
            self.nodes[parent].first_child = next;
        }
        if let Some(n) = next {
            self.nodes[n].prev_sibling = prev;
        } else {
            self.nodes[parent].last_child = prev;
        }
    }

    fn append_child(&mut self, parent: usize, child: usize) -> Result<(), ScriptError> {
        if child == 0 || matches!(self.nodes[child].kind, DomKind::Document) {
            return Err(ScriptError::type_error("cannot append document root"));
        }
        if matches!(self.nodes[parent].kind, DomKind::Text(_)) {
            return Err(ScriptError::type_error(
                "cannot append child to a text node",
            ));
        }
        if self.is_ancestor(child, parent) {
            return Err(ScriptError::error("cannot insert ancestor into descendant"));
        }
        self.detach(child);
        self.nodes[child].parent = Some(parent);
        if let Some(last) = self.nodes[parent].last_child {
            self.nodes[last].next_sibling = Some(child);
            self.nodes[child].prev_sibling = Some(last);
            self.nodes[parent].last_child = Some(child);
        } else {
            self.nodes[parent].first_child = Some(child);
            self.nodes[parent].last_child = Some(child);
        }
        Ok(())
    }

    fn insert_before(&mut self, target: usize, new_node: usize) -> Result<(), ScriptError> {
        if target == new_node {
            return Ok(());
        }
        let Some(parent) = self.nodes[target].parent else {
            return Err(ScriptError::error("target node has no parent"));
        };
        if self.is_ancestor(new_node, parent) {
            return Err(ScriptError::error("cannot insert ancestor into descendant"));
        }
        self.detach(new_node);
        let prev = self.nodes[target].prev_sibling;
        self.nodes[new_node].parent = Some(parent);
        self.nodes[new_node].prev_sibling = prev;
        self.nodes[new_node].next_sibling = Some(target);
        self.nodes[target].prev_sibling = Some(new_node);
        if let Some(p) = prev {
            self.nodes[p].next_sibling = Some(new_node);
        } else {
            self.nodes[parent].first_child = Some(new_node);
        }
        Ok(())
    }

    fn insert_after(&mut self, target: usize, new_node: usize) -> Result<(), ScriptError> {
        if target == new_node {
            return Ok(());
        }
        let Some(parent) = self.nodes[target].parent else {
            return Err(ScriptError::error("target node has no parent"));
        };
        if self.is_ancestor(new_node, parent) {
            return Err(ScriptError::error("cannot insert ancestor into descendant"));
        }
        self.detach(new_node);
        let next = self.nodes[target].next_sibling;
        self.nodes[new_node].parent = Some(parent);
        self.nodes[new_node].prev_sibling = Some(target);
        self.nodes[new_node].next_sibling = next;
        self.nodes[target].next_sibling = Some(new_node);
        if let Some(n) = next {
            self.nodes[n].prev_sibling = Some(new_node);
        } else {
            self.nodes[parent].last_child = Some(new_node);
        }
        Ok(())
    }

    fn clone_subtree_from(&mut self, other: &Self, src_id: usize) -> usize {
        let src = &other.nodes[src_id];
        let dst_id = self.alloc(src.kind.clone());
        self.nodes[dst_id].attrs.clone_from(&src.attrs);
        let mut child = src.first_child;
        while let Some(cid) = child {
            let cloned_child = self.clone_subtree_from(other, cid);
            let _ = self.append_child(dst_id, cloned_child);
            child = other.nodes[cid].next_sibling;
        }
        dst_id
    }

    fn clone_within(&mut self, src_id: usize) -> usize {
        let kind = self.nodes[src_id].kind.clone();
        let attrs = self.nodes[src_id].attrs.clone();
        let mut children = Vec::new();
        let mut cur = self.nodes[src_id].first_child;
        while let Some(cid) = cur {
            children.push(cid);
            cur = self.nodes[cid].next_sibling;
        }
        let dst_id = self.alloc(kind);
        self.nodes[dst_id].attrs = attrs;
        for cid in children {
            let cloned_child = self.clone_within(cid);
            let _ = self.append_child(dst_id, cloned_child);
        }
        dst_id
    }

    fn matches(&self, id: usize, tag: Option<&str>, att: Option<&str>, val: Option<&str>) -> bool {
        let DomKind::Element(ref name) = self.nodes[id].kind else {
            return false;
        };
        if let Some(t) = tag
            && !t.is_empty()
            && t != "*"
            && name != t
        {
            return false;
        }
        if let Some(attr_name) = att
            && !attr_name.is_empty()
        {
            let found = self.nodes[id]
                .attrs
                .iter()
                .find(|(k, _)| k == attr_name)
                .map(|(_, v)| v.as_str());
            match (found, val) {
                (None, _) => return false,
                (Some(actual), Some(expected)) if actual != expected => return false,
                _ => {}
            }
        }
        true
    }

    fn find_descendant(
        &self,
        root: usize,
        tag: Option<&str>,
        att: Option<&str>,
        val: Option<&str>,
    ) -> Option<usize> {
        let mut cur = self.nodes[root].first_child;
        while let Some(id) = cur {
            if self.matches(id, tag, att, val) {
                return Some(id);
            }
            if let Some(found) = self.find_descendant(id, tag, att, val) {
                return Some(found);
            }
            cur = self.nodes[id].next_sibling;
        }
        None
    }

    fn next_in_preorder(&self, id: usize) -> Option<usize> {
        if let Some(child) = self.nodes[id].first_child {
            return Some(child);
        }
        let mut cur = id;
        loop {
            if let Some(next) = self.nodes[cur].next_sibling {
                return Some(next);
            }
            cur = self.nodes[cur].parent?;
        }
    }

    fn text_content(&self, id: usize, out: &mut String) {
        match &self.nodes[id].kind {
            DomKind::Text(s) => out.push_str(s),
            DomKind::Document | DomKind::Element(_) => {
                let mut cur = self.nodes[id].first_child;
                while let Some(cid) = cur {
                    self.text_content(cid, out);
                    cur = self.nodes[cid].next_sibling;
                }
            }
        }
    }

    fn serialize(&self, id: usize, out: &mut String) {
        match &self.nodes[id].kind {
            DomKind::Document => {
                let mut cur = self.nodes[id].first_child;
                while let Some(cid) = cur {
                    self.serialize(cid, out);
                    cur = self.nodes[cid].next_sibling;
                }
            }
            DomKind::Text(s) => {
                out.push_str(&escape_text(s));
            }
            DomKind::Element(tag) => {
                out.push('<');
                out.push_str(tag);
                for (k, v) in &self.nodes[id].attrs {
                    out.push(' ');
                    out.push_str(k);
                    out.push_str("=\"");
                    out.push_str(&escape_attribute(v));
                    out.push('"');
                }
                if self.nodes[id].first_child.is_none() {
                    out.push_str("/>");
                } else {
                    out.push('>');
                    let mut cur = self.nodes[id].first_child;
                    while let Some(cid) = cur {
                        self.serialize(cid, out);
                        cur = self.nodes[cid].next_sibling;
                    }
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
            }
        }
    }
}

/// XML/HTML `DOM` node exposed to `JavaScript` as `DOM`.
#[derive(Debug, Clone)]
pub(crate) struct JsDom {
    pub(crate) tree: Rc<RefCell<DomTree>>,
    pub(crate) id: usize,
}

impl JsDom {
    fn from_tree(tree: DomTree) -> Self {
        let start = tree.first_element_under_doc().unwrap_or(0);
        Self {
            tree: Rc::new(RefCell::new(tree)),
            id: start,
        }
    }

    fn with_id(&self, id: usize) -> Self {
        Self {
            tree: Rc::clone(&self.tree),
            id,
        }
    }

    fn wrap_opt(&self, scope: &mut Scope<'_>, id: Option<usize>) -> Result<Value, ScriptError> {
        match id {
            Some(node_id) => Ok(Value::Object(scope.create(self.with_id(node_id))?)),
            None => Ok(Value::Null),
        }
    }

    fn adopt_arg(&self, scope: &Scope<'_>, val: &Value) -> Result<usize, ScriptError> {
        let Value::Object(obj) = val else {
            return Err(ScriptError::type_error("expected a DOM node"));
        };
        let other = scope
            .host_value::<Self>(obj)
            .ok_or_else(|| ScriptError::type_error("expected a DOM node"))?;
        if Rc::ptr_eq(&self.tree, &other.tree) {
            Ok(other.id)
        } else {
            let src_tree = other.tree.borrow();
            Ok(self
                .tree
                .borrow_mut()
                .clone_subtree_from(&src_tree, other.id))
        }
    }

    fn serialize_xml(&self) -> String {
        let mut out = String::new();
        self.tree.borrow().serialize(self.id, &mut out);
        out
    }
}

fn opt_filter_str(scope: &mut Scope<'_>, v: &Value) -> Result<Option<String>, ScriptError> {
    if v.is_nullish() {
        Ok(None)
    } else {
        Ok(Some(val_to_string(scope, v)?))
    }
}

/// Registers the `DOM` class and static constructors on `runtime`.
pub(crate) fn register(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    let save_state = Rc::clone(&state);

    let class = Class::<JsDom>::new("DOM")
        .constructor(1, |scope, args| {
            if args.is_empty() || args[0].is_nullish() {
                return Ok(JsDom::from_tree(DomTree::new_empty()));
            }
            let bytes = val_to_bytes(scope, &args[0])?;
            scope.charge(bytes.len())?;
            Ok(JsDom::from_tree(DomTree::from_bytes(&bytes)))
        })
        .method("root", 0, |this, scope, _| {
            let root_id = this.tree.borrow().root_for(this.id);
            Ok(Value::Object(scope.create(this.with_id(root_id))?))
        })
        .method("find", 3, |this, scope, args| {
            let tag = opt_filter_str(scope, arg(args, 0))?;
            let att = opt_filter_str(scope, arg(args, 1))?;
            let val = opt_filter_str(scope, arg(args, 2))?;
            let found = {
                let tree = this.tree.borrow();
                tree.find_descendant(this.id, tag.as_deref(), att.as_deref(), val.as_deref())
                    .or_else(|| {
                        tree.matches(this.id, tag.as_deref(), att.as_deref(), val.as_deref())
                            .then_some(this.id)
                    })
            };
            this.wrap_opt(scope, found)
        })
        .method("findNext", 3, |this, scope, args| {
            let tag = opt_filter_str(scope, arg(args, 0))?;
            let att = opt_filter_str(scope, arg(args, 1))?;
            let val = opt_filter_str(scope, arg(args, 2))?;
            let found = {
                let tree = this.tree.borrow();
                let mut cur = tree.next_in_preorder(this.id);
                let mut hit = None;
                while let Some(id) = cur {
                    if tree.matches(id, tag.as_deref(), att.as_deref(), val.as_deref()) {
                        hit = Some(id);
                        break;
                    }
                    cur = tree.next_in_preorder(id);
                }
                hit
            };
            this.wrap_opt(scope, found)
        })
        .method("getTag", 0, |this, _, _| {
            let tree = this.tree.borrow();
            Ok(match &tree.nodes[this.id].kind {
                DomKind::Element(tag) => Value::String(tag.clone()),
                DomKind::Document | DomKind::Text(_) => Value::Null,
            })
        })
        .method("setTag", 1, |this, scope, args| {
            let new_tag = val_to_string(scope, arg(args, 0))?;
            if new_tag.is_empty() {
                return Err(ScriptError::type_error("element tag name cannot be empty"));
            }
            let mut tree = this.tree.borrow_mut();
            if matches!(tree.nodes[this.id].kind, DomKind::Element(_)) {
                tree.nodes[this.id].kind = DomKind::Element(new_tag);
                Ok(Value::Undefined)
            } else {
                Err(ScriptError::type_error("setTag requires an element node"))
            }
        })
        .method("isText", 0, |this, _, _| {
            Ok(Value::Bool(matches!(
                this.tree.borrow().nodes[this.id].kind,
                DomKind::Text(_)
            )))
        })
        .method("isElement", 0, |this, _, _| {
            Ok(Value::Bool(matches!(
                this.tree.borrow().nodes[this.id].kind,
                DomKind::Element(_)
            )))
        })
        .method("getText", 0, |this, _, _| {
            let mut out = String::new();
            this.tree.borrow().text_content(this.id, &mut out);
            Ok(Value::String(out))
        })
        .method("setText", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            let mut tree = this.tree.borrow_mut();
            match &mut tree.nodes[this.id].kind {
                DomKind::Text(existing) => {
                    *existing = text;
                }
                DomKind::Document | DomKind::Element(_) => {
                    let mut child = tree.nodes[this.id].first_child;
                    while let Some(cid) = child {
                        let next = tree.nodes[cid].next_sibling;
                        tree.detach(cid);
                        child = next;
                    }
                    if !text.is_empty() {
                        let tid = tree.alloc(DomKind::Text(text));
                        tree.append_child(this.id, tid)?;
                    }
                }
            }
            Ok(Value::Undefined)
        })
        .method("getAttribute", 1, |this, scope, args| {
            let att = val_to_string(scope, arg(args, 0))?;
            let tree = this.tree.borrow();
            Ok(tree.nodes[this.id]
                .attrs
                .iter()
                .find(|(k, _)| k == &att)
                .map_or(Value::Null, |(_, v)| Value::String(v.clone())))
        })
        .method("hasAttribute", 1, |this, scope, args| {
            let att = val_to_string(scope, arg(args, 0))?;
            let tree = this.tree.borrow();
            Ok(Value::Bool(
                tree.nodes[this.id].attrs.iter().any(|(k, _)| k == &att),
            ))
        })
        .method("setAttribute", 2, |this, scope, args| {
            let att = val_to_string(scope, arg(args, 0))?;
            if att.is_empty() {
                return Err(ScriptError::type_error("attribute name cannot be empty"));
            }
            let val = val_to_string(scope, arg(args, 1))?;
            let mut tree = this.tree.borrow_mut();
            if let Some(slot) = tree.nodes[this.id]
                .attrs
                .iter_mut()
                .find(|(k, _)| k == &att)
            {
                slot.1 = val;
            } else {
                tree.nodes[this.id].attrs.push((att, val));
            }
            Ok(Value::Undefined)
        })
        .method("removeAttribute", 1, |this, scope, args| {
            let att = val_to_string(scope, arg(args, 0))?;
            this.tree.borrow_mut().nodes[this.id]
                .attrs
                .retain(|(k, _)| k != &att);
            Ok(Value::Undefined)
        })
        .method("getAttributes", 0, |this, scope, _| {
            let attrs = this.tree.borrow().nodes[this.id].attrs.clone();
            let obj = scope.object()?;
            for (k, v) in attrs {
                scope.set(&obj, &k, &Value::String(v))?;
            }
            Ok(Value::Object(obj))
        })
        .method("firstChild", 0, |this, scope, _| {
            let cid = this.tree.borrow().nodes[this.id].first_child;
            this.wrap_opt(scope, cid)
        })
        .method("lastChild", 0, |this, scope, _| {
            let cid = this.tree.borrow().nodes[this.id].last_child;
            this.wrap_opt(scope, cid)
        })
        .method("nextSibling", 0, |this, scope, _| {
            let sid = this.tree.borrow().nodes[this.id].next_sibling;
            this.wrap_opt(scope, sid)
        })
        .method("previousSibling", 0, |this, scope, _| {
            let sid = this.tree.borrow().nodes[this.id].prev_sibling;
            this.wrap_opt(scope, sid)
        })
        .method("parent", 0, |this, scope, _| {
            let pid = {
                let tree = this.tree.borrow();
                tree.nodes[this.id]
                    .parent
                    .filter(|&p| !matches!(tree.nodes[p].kind, DomKind::Document))
            };
            this.wrap_opt(scope, pid)
        })
        .method("countChildren", 0, |this, _, _| {
            let tree = this.tree.borrow();
            let mut count = 0_usize;
            let mut cur = tree.nodes[this.id].first_child;
            while let Some(cid) = cur {
                count += 1;
                cur = tree.nodes[cid].next_sibling;
            }
            Ok(Value::Number(count as f64))
        })
        .method("appendChild", 1, |this, scope, args| {
            let cid = this.adopt_arg(scope, arg(args, 0))?;
            this.tree.borrow_mut().append_child(this.id, cid)?;
            Ok(Value::Object(scope.create(this.with_id(cid))?))
        })
        .method("addChild", 1, |this, scope, args| {
            let first = arg(args, 0);
            let cid = if let Value::Object(obj) = first
                && scope.host_value::<JsDom>(obj).is_some()
            {
                this.adopt_arg(scope, first)?
            } else {
                let tag = val_to_string(scope, first)?;
                if tag.is_empty() {
                    return Err(ScriptError::type_error(
                        "addChild requires a tag name or DOM node",
                    ));
                }
                this.tree.borrow_mut().alloc(DomKind::Element(tag))
            };
            this.tree.borrow_mut().append_child(this.id, cid)?;
            Ok(Value::Object(scope.create(this.with_id(cid))?))
        })
        .method("addText", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            let cid = {
                let mut tree = this.tree.borrow_mut();
                let tid = tree.alloc(DomKind::Text(text));
                tree.append_child(this.id, tid)?;
                tid
            };
            Ok(Value::Object(scope.create(this.with_id(cid))?))
        })
        .method("insertBefore", 2, |this, scope, args| {
            if args.len() >= 2 && !args[1].is_nullish() {
                let new_id = this.adopt_arg(scope, &args[0])?;
                let ref_id = this.adopt_arg(scope, &args[1])?;
                this.tree.borrow_mut().insert_before(ref_id, new_id)?;
                return Ok(Value::Object(scope.create(this.with_id(new_id))?));
            }
            let new_id = this.adopt_arg(scope, arg(args, 0))?;
            this.tree.borrow_mut().insert_before(this.id, new_id)?;
            Ok(Value::Object(scope.create(this.with_id(new_id))?))
        })
        .method("insertAfter", 2, |this, scope, args| {
            if args.len() >= 2 && !args[1].is_nullish() {
                let new_id = this.adopt_arg(scope, &args[0])?;
                let ref_id = this.adopt_arg(scope, &args[1])?;
                this.tree.borrow_mut().insert_after(ref_id, new_id)?;
                return Ok(Value::Object(scope.create(this.with_id(new_id))?));
            }
            let new_id = this.adopt_arg(scope, arg(args, 0))?;
            this.tree.borrow_mut().insert_after(this.id, new_id)?;
            Ok(Value::Object(scope.create(this.with_id(new_id))?))
        })
        .method("remove", 0, |this, _, _| {
            this.tree.borrow_mut().detach(this.id);
            Ok(Value::Undefined)
        })
        .method("clone", 0, |this, scope, _| {
            let cloned_id = this.tree.borrow_mut().clone_within(this.id);
            Ok(Value::Object(scope.create(this.with_id(cloned_id))?))
        })
        .method("createElement", 1, |this, scope, args| {
            let tag = val_to_string(scope, arg(args, 0))?;
            if tag.is_empty() {
                return Err(ScriptError::type_error("element tag name cannot be empty"));
            }
            let id = this.tree.borrow_mut().alloc(DomKind::Element(tag));
            Ok(Value::Object(scope.create(this.with_id(id))?))
        })
        .method("createTextNode", 1, |this, scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            let id = this.tree.borrow_mut().alloc(DomKind::Text(text));
            Ok(Value::Object(scope.create(this.with_id(id))?))
        })
        .method("save", 1, move |this, scope, args| {
            let xml = this.serialize_xml().into_bytes();
            if !args.is_empty() && !args[0].is_nullish() {
                let path = val_to_string(scope, &args[0])?;
                if !path.is_empty() {
                    save_state.borrow().write_file(&path, &xml)?;
                }
            }
            scope.charge(xml.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(xml))?))
        })
        .method("toBuffer", 0, |this, scope, _| {
            let xml = this.serialize_xml().into_bytes();
            scope.charge(xml.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(xml))?))
        })
        .method("toXML", 0, |this, _, _| {
            Ok(Value::String(this.serialize_xml()))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(this.serialize_xml()))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "DOM")? else {
            return Ok(());
        };
        set_fn(scope, &ctor, "parse", 1, |scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(
                scope.create(JsDom::from_tree(DomTree::from_bytes(&bytes)))?,
            ))
        })?;
        set_fn(scope, &ctor, "createElement", 1, |scope, args| {
            let tag = val_to_string(scope, arg(args, 0))?;
            if tag.is_empty() {
                return Err(ScriptError::type_error("element tag name cannot be empty"));
            }
            let mut tree = DomTree::new_empty();
            let id = tree.alloc(DomKind::Element(tag));
            let _ = tree.append_child(0, id);
            Ok(Value::Object(scope.create(JsDom {
                tree: Rc::new(RefCell::new(tree)),
                id,
            })?))
        })?;
        set_fn(scope, &ctor, "createTextNode", 1, |scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            let mut tree = DomTree::new_empty();
            let id = tree.alloc(DomKind::Text(text));
            Ok(Value::Object(scope.create(JsDom {
                tree: Rc::new(RefCell::new(tree)),
                id,
            })?))
        })?;
        Ok(())
    })
}
