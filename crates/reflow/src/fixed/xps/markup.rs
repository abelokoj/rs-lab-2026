//! Reading XPS markup: versions of the format, compatibility rules, and shared resources.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rupdf_core::xml::{Document, Node, NodeId};

/// Namespaces of the first XPS version and of `OpenXPS`.
const FORMATS: [&str; 4] = [
    "http://schemas.microsoft.com/xps/2005/06",
    "http://schemas.openxps.org/oxps/v1.0",
    "http://schemas.microsoft.com/xps/2005/06/documentstructure",
    "http://schemas.openxps.org/oxps/v1.0/documentstructure",
];
const COMPATIBILITY: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
/// Ends of the namespaces that hold the attribute `Key`.
const KEYS: &str = "/resourcedictionary-key";

/// A file of markup and the shared resources that can be used at some place in it.
#[derive(Clone)]
pub(super) struct Place {
    pub(super) document: Arc<Document>,
    /// Name of the part, against which references are resolved.
    pub(super) part: Arc<str>,
    pub(super) scope: Option<Rc<Dictionary>>,
}

/// Named elements, and those that a wider scope offers.
pub(super) struct Dictionary {
    document: Arc<Document>,
    part: Arc<str>,
    entries: HashMap<String, NodeId>,
    parent: Option<Rc<Self>>,
}

impl Dictionary {
    /// Collects the entries of a `ResourceDictionary` element at a place.
    pub(super) fn new(node: Node<'_>, place: &Place, parent: Option<Rc<Self>>) -> Rc<Self> {
        let entries = elements(node)
            .into_iter()
            .filter_map(|entry| {
                let key = entry
                    .attributes()
                    .find(|attribute| {
                        attribute.local_name() == "Key"
                            && attribute
                                .namespace()
                                .is_none_or(|namespace| namespace.ends_with(KEYS))
                    })?
                    .value();
                Some((key.to_owned(), entry.id()))
            })
            .collect();
        Rc::new(Self {
            document: Arc::clone(&place.document),
            part: Arc::clone(&place.part),
            entries,
            parent,
        })
    }
}

/// An element, wherever it is defined.
#[derive(Clone)]
pub(super) struct Resource {
    pub(super) place: Place,
    id: NodeId,
}

impl Resource {
    pub(super) fn node(&self) -> Option<Node<'_>> {
        self.place.document.node(self.id)
    }
}

/// The value of a property.
pub(super) enum Value<'a> {
    Text(&'a str),
    Element(Resource),
    /// The name of a resource that does not exist.
    Missing(&'a str),
}

impl Place {
    /// Returns a property, which may be an attribute, a child element, or a shared resource.
    pub(super) fn property<'a>(&self, node: Node<'a>, name: &str) -> Option<Value<'a>> {
        if let Some(text) = node.attr(name) {
            return Some(match static_resource(text) {
                Some(key) => self
                    .resource(key)
                    .map_or(Value::Missing(key), Value::Element),
                None => Value::Text(text),
            });
        }
        let element = elements(property_element(node, name)?).into_iter().next()?;
        Some(Value::Element(self.element(element)))
    }

    /// Remembers an element of this place.
    pub(super) fn element(&self, node: Node<'_>) -> Resource {
        Resource {
            place: self.clone(),
            id: node.id(),
        }
    }

    /// Finds a shared resource, first in the innermost dictionary.
    fn resource(&self, key: &str) -> Option<Resource> {
        let mut scope = self.scope.as_ref();
        while let Some(dictionary) = scope {
            if let Some(&id) = dictionary.entries.get(key) {
                return Some(Resource {
                    place: Self {
                        document: Arc::clone(&dictionary.document),
                        part: Arc::clone(&dictionary.part),
                        scope: Some(Rc::clone(dictionary)),
                    },
                    id,
                });
            }
            scope = dictionary.parent.as_ref();
        }
        None
    }
}

/// Finds the child element that holds a property, such as `Path.Fill` in `Path`.
pub(super) fn property_element<'a>(node: Node<'a>, name: &str) -> Option<Node<'a>> {
    elements(node)
        .into_iter()
        .find(|child| child.local_name().split_once('.').map(|(_, end)| end) == Some(name))
}

/// Reads the name from `{StaticResource name}`.
fn static_resource(text: &str) -> Option<&str> {
    let inner = text.trim().strip_prefix('{')?.strip_suffix('}')?;
    inner.trim().strip_prefix("StaticResource").map(str::trim)
}

/// Returns the child elements after applying the rules of markup compatibility.
///
/// Alternatives are replaced by the content of the first that is understood, and elements of
/// other formats by what their `ProcessContent` rule keeps.
pub(super) fn elements(node: Node<'_>) -> Vec<Node<'_>> {
    let mut found = Vec::new();
    // Elements still to look at, last one first.
    let mut waiting: Vec<Node<'_>> = Vec::new();
    push_children(&mut waiting, node);
    while let Some(element) = waiting.pop() {
        match element.namespace() {
            None => found.push(element),
            Some(namespace) if FORMATS.contains(&namespace) => found.push(element),
            Some(COMPATIBILITY) if element.local_name() == "AlternateContent" => {
                if let Some(choice) = element.elements().find(|choice| is_understood(*choice)) {
                    push_children(&mut waiting, choice);
                }
            }
            Some(namespace) => {
                if is_transparent(element, namespace) {
                    push_children(&mut waiting, element);
                }
            }
        }
    }
    found
}

fn push_children<'a>(waiting: &mut Vec<Node<'a>>, node: Node<'a>) {
    let start = waiting.len();
    waiting.extend(node.elements());
    if let Some(added) = waiting.get_mut(start..) {
        added.reverse();
    }
}

/// Returns whether this reader knows everything that a `Choice` requires.
fn is_understood(choice: Node<'_>) -> bool {
    match choice.local_name() {
        "Choice" => choice.attr("Requires").is_some_and(|prefixes| {
            let mut prefixes = prefixes.split_whitespace().peekable();
            prefixes.peek().is_some()
                && prefixes.all(|prefix| {
                    namespace_of(choice, prefix).is_some_and(|namespace| {
                        FORMATS.contains(&namespace) || namespace.ends_with(KEYS)
                    })
                })
        }),
        "Fallback" => true,
        _ => false,
    }
}

/// Returns whether the content of an unknown element counts although the element does not.
fn is_transparent(element: Node<'_>, namespace: &str) -> bool {
    ancestors(element).any(|ancestor| {
        let Some(names) = ancestor.attr_ns(COMPATIBILITY, "ProcessContent") else {
            return false;
        };
        names.split_whitespace().any(|name| {
            name.split_once(':').is_some_and(|(prefix, local)| {
                (local == "*" || local == element.local_name())
                    && namespace_of(ancestor, prefix) == Some(namespace)
            })
        })
    })
}

fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(Some(node), |node| node.parent())
}

fn namespace_of<'a>(node: Node<'a>, prefix: &str) -> Option<&'a str> {
    ancestors(node).find_map(|ancestor| {
        ancestor
            .attributes()
            .find(|attribute| attribute.name().strip_prefix("xmlns:") == Some(prefix))
            .map(|attribute| attribute.value())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(markup: &str) -> Place {
        Place {
            document: Arc::new(Document::parse(markup.as_bytes()).expect("valid XML")),
            part: Arc::from("page"),
            scope: None,
        }
    }

    #[test]
    fn unknown_markup_is_replaced() {
        let place = place(
            r#"<a xmlns="http://schemas.openxps.org/oxps/v1.0" xmlns:new="new" xmlns:keep="keep"
                xmlns:x="http://schemas.openxps.org/oxps/v1.0"
                xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"
                mc:Ignorable="new keep" mc:ProcessContent="keep:*">
                <first/><new:gone><lost/></new:gone><keep:box><second/></keep:box>
                <mc:AlternateContent><mc:Choice Requires="new"><lost/></mc:Choice>
                <mc:Choice Requires="x"><third/></mc:Choice>
                <mc:Fallback><lost/></mc:Fallback></mc:AlternateContent>
                <mc:AlternateContent><mc:Choice Requires="new"><lost/></mc:Choice>
                <mc:Fallback><fourth/></mc:Fallback></mc:AlternateContent>
            </a>"#,
        );
        let names: Vec<&str> = elements(place.document.root().expect("a root"))
            .into_iter()
            .map(|node| node.name())
            .collect();
        assert_eq!(names, ["first", "second", "third", "fourth"]);
    }

    #[test]
    fn inner_resources_hide_outer_ones() {
        let mut place = place(
            r#"<r xmlns:x="http://schemas.microsoft.com/xps/2005/06/resourcedictionary-key">
                <d><b x:Key="k" n="1"/><b x:Key="outer"/></d><d><b x:Key="k" n="2"/></d>
                <p Fill="{StaticResource k}" Data="{ StaticResource outer }"
                Clip="{StaticResource z}" Stroke="red"><p.OpacityMask><m/></p.OpacityMask></p>
                </r>"#,
        );
        let document = Arc::clone(&place.document);
        let root = document.root().expect("a root");
        for node in root.find_all("d") {
            place.scope = Some(Dictionary::new(node, &place, place.scope.clone()));
        }
        let node = root.child("p").expect("an element");
        let Some(Value::Element(found)) = place.property(node, "Fill") else {
            panic!("no fill");
        };
        assert_eq!(found.node().and_then(|node| node.attr("n")), Some("2"));
        assert!(matches!(
            place.property(node, "Data"),
            Some(Value::Element(_))
        ));
        assert!(matches!(
            place.property(node, "Clip"),
            Some(Value::Missing("z"))
        ));
        assert!(matches!(
            place.property(node, "Stroke"),
            Some(Value::Text("red"))
        ));
        assert!(matches!(
            place.property(node, "OpacityMask"),
            Some(Value::Element(_))
        ));
        assert!(place.property(node, "Opacity").is_none());
    }
}
