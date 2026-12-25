//! Style sheets inside a drawing.

use std::collections::HashMap;
use std::sync::Arc;

use rupdf_core::xml::{Document, Node, NodeId, NodeKind};

use super::style::{Style, is_presentation_attribute};
use crate::html::css::media::MediaContext;
use crate::html::css::selector::{Matcher, Selector};
use crate::html::css::sheet::{Declaration, FontFace, Stylesheet, parse_style_attribute};
use crate::html::css::token::{Token, tokenize};
use crate::html::dom::{Dom, Element, Namespace, NodeData};

/// Most comparisons of an element with a selector. Later rules are left out in larger drawings.
const MAX_TESTS: usize = 200_000_000;

/// The rules that apply to each element.
#[derive(Default)]
pub(super) struct Cascade {
    /// Blocks in the order in which they are applied to an element.
    matched: HashMap<NodeId, Vec<Arc<[Declaration]>>>,
    pub(super) fonts: Vec<FontFace>,
    /// Whether the drawing was too large to try every rule.
    pub(super) is_cut: bool,
}

impl Cascade {
    /// Reads the `style` elements of a drawing that is shown at a size in pixels.
    pub(super) fn new(document: &Document, (width, height): (f32, f32), base: &str) -> Self {
        let context = MediaContext {
            width: width * 0.75,
            height: height * 0.75,
            ..MediaContext::default()
        };
        let mut cascade = Self::default();
        let mut rules: Vec<(Selector, Arc<[Declaration]>)> = Vec::new();
        for node in document.document_node().find_all("style") {
            let is_css = node.attr("type").is_none_or(|kind| {
                let mime = kind.split(';').next().unwrap_or_default().trim();
                mime.is_empty() || mime.eq_ignore_ascii_case("text/css")
            });
            if !is_css {
                continue;
            }
            let sheet = Stylesheet::parse(&node.text(), base)
                .with_media(node.attr("media").unwrap_or_default());
            if !sheet.applies(&context) {
                continue;
            }
            for rule in sheet.rules {
                let applies = rule
                    .condition
                    .as_ref()
                    .is_none_or(|condition| condition.holds(&context));
                if applies {
                    let selectors = rule
                        .selectors
                        .into_iter()
                        .filter(|selector| selector.pseudo.is_none());
                    rules.extend(
                        selectors.map(|selector| (selector, Arc::clone(&rule.declarations))),
                    );
                }
            }
            cascade.fonts.extend(sheet.fonts);
        }
        if !rules.is_empty() {
            // The sort keeps the order of rules that are equally specific.
            rules.sort_by_key(|(selector, _)| selector.specificity);
            cascade.match_rules(document, &rules);
        }
        cascade
    }

    fn match_rules(&mut self, document: &Document, rules: &[(Selector, Arc<[Declaration]>)]) {
        let mut dom = Dom::empty();
        let mut copies = HashMap::from([(document.document_node().id(), dom.root())]);
        let mut elements = Vec::new();
        for node in document.document_node().descendants() {
            let data = match node.kind() {
                NodeKind::Element => NodeData::Element(Box::new(Element {
                    name: node.local_name().into(),
                    namespace: Namespace::Svg,
                    attributes: node
                        .attributes()
                        .map(|attribute| (attribute.name().into(), attribute.value().into()))
                        .collect(),
                })),
                NodeKind::Text | NodeKind::CData => {
                    NodeData::Text(node.value().unwrap_or_default().to_owned())
                }
                _ => continue,
            };
            let parent = node
                .parent()
                .and_then(|parent| copies.get(&parent.id()).copied());
            let Some(parent) = parent else {
                continue;
            };
            let copy = dom.push(data);
            dom.link_last(parent, copy);
            if node.is_element() {
                copies.insert(node.id(), copy);
                elements.push((node.id(), copy));
            }
        }
        let most = MAX_TESTS / elements.len().max(1);
        self.is_cut = rules.len() > most;
        let matcher = Matcher::new(&dom);
        for (node, copy) in elements {
            let matched: Vec<Arc<[Declaration]>> = rules
                .iter()
                .take(most)
                .filter(|(selector, _)| matcher.matches(selector, copy))
                .map(|(_, declarations)| Arc::clone(declarations))
                .collect();
            if !matched.is_empty() {
                self.matched.insert(node, matched);
            }
        }
    }

    /// Computes the style of an element.
    pub(super) fn style(&self, node: Node<'_>, parent: &Style) -> Style {
        let attributes: Vec<(&str, Vec<Token>)> = node
            .attributes()
            .filter(|attribute| is_presentation_attribute(attribute.name()))
            .map(|attribute| (attribute.name(), tokenize(attribute.value().trim())))
            .collect();
        let own = node
            .attr("style")
            .map(|style| parse_style_attribute(style, ""))
            .unwrap_or_default();
        let blocks = self.matched.get(&node.id()).map_or(&[][..], Vec::as_slice);
        let declared = || blocks.iter().flat_map(|block| block.iter()).chain(&own);
        let with_importance = |is_important: bool| {
            declared()
                .filter(move |declaration| declaration.is_important == is_important)
                .map(|declaration| (&*declaration.name, &*declaration.value))
        };
        Style::compute(
            parent,
            attributes
                .iter()
                .map(|(name, value)| (*name, value.as_slice()))
                .chain(with_importance(false))
                .chain(with_importance(true)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strongest_declaration_wins() {
        let document = Document::parse(
            br#"<svg xmlns="http://www.w3.org/2000/svg"><style>
            rect { opacity: 0.1; font-size: 3px !important }
            .a > #r { opacity: 0.2 } @media print { rect { opacity: 0.9 !important } }
            rect.b:first-child { stroke-width: 7 }
            </style><g class="a"><rect id="r" class="x b" opacity="0.5" style="opacity:0.3"
            font-size="9"/><rect opacity="0.5" fill-opacity="0.5"/></g></svg>"#,
        )
        .expect("valid XML");
        let cascade = Cascade::new(&document, (100.0, 100.0), "");
        let styles: Vec<Style> = document
            .document_node()
            .find_all("rect")
            .map(|node| cascade.style(node, &Style::default()))
            .collect();
        assert_eq!((styles[0].own.opacity, styles[0].font_size), (0.3, 3.0));
        assert_eq!(styles[0].stroke_width.resolve(1.0), 7.0);
        assert_eq!((styles[1].own.opacity, styles[1].fill_opacity), (0.1, 0.5));
    }
}
