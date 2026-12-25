use super::{Node, NodeKind};

/// Escapes `text` for use between tags.
///
/// Characters that XML cannot hold become U+FFFD.
#[must_use]
pub fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    push_escaped(&mut out, text, Place::Text);
    out
}

/// Escapes `text` for use inside a quoted attribute value.
///
/// Characters that XML cannot hold become U+FFFD.
#[must_use]
pub fn escape_attribute(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    push_escaped(&mut out, text, Place::Attribute);
    out
}

/// Where a string stands in a file. The rules for white space and quotes differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Text,
    Attribute,
}

fn push_escaped(out: &mut String, text: &str, place: Place) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '"' if place == Place::Attribute => out.push_str("&quot;"),
            '\t' if place == Place::Attribute => out.push_str("&#9;"),
            '\n' if place == Place::Attribute => out.push_str("&#10;"),
            c => out.push(allowed(c)),
        }
    }
}

/// Returns `true` for the characters that may appear in an XML 1.0 file.
pub(super) fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' '..='\u{FFFD}' | '\u{10000}'..)
}

fn allowed(c: char) -> char {
    if is_xml_char(c) { c } else { '\u{FFFD}' }
}

/// Writes `top` and its descendants without recursion.
pub(super) fn write(top: Node<'_>) -> String {
    let mut out = String::new();
    let mut node = top;
    loop {
        open(&mut out, node);
        if let Some(child) = node.first_child() {
            node = child;
            continue;
        }
        while node != top && node.next_sibling().is_none() {
            let Some(parent) = node.parent() else {
                return out;
            };
            node = parent;
            if node.is_element() {
                close(&mut out, node);
            }
        }
        if node == top {
            return out;
        }
        let Some(next) = node.next_sibling() else {
            return out;
        };
        node = next;
    }
}

fn open(out: &mut String, node: Node<'_>) {
    let value = node.value().unwrap_or_default();
    match node.kind() {
        NodeKind::Document => {}
        NodeKind::Element => {
            out.push('<');
            out.push_str(node.name());
            for attribute in node.attributes() {
                out.push(' ');
                out.push_str(attribute.name());
                out.push_str("=\"");
                push_escaped(out, attribute.value(), Place::Attribute);
                out.push('"');
            }
            out.push_str(if node.first_child().is_some() {
                ">"
            } else {
                "/>"
            });
        }
        NodeKind::Text => push_escaped(out, value, Place::Text),
        NodeKind::CData => {
            out.push_str("<![CDATA[");
            // The end mark cannot appear inside, so it is split over two sections.
            let safe = value.replace("]]>", "]]]]><![CDATA[>");
            out.extend(safe.chars().map(allowed));
            out.push_str("]]>");
        }
        NodeKind::Comment => {
            // Two hyphens in a row would end the comment early.
            out.push_str("<!--");
            let mut last = ' ';
            for c in value.chars().map(allowed) {
                if c == '-' && last == '-' {
                    out.push(' ');
                }
                out.push(c);
                last = c;
            }
            out.push_str(if last == '-' { " -->" } else { "-->" });
        }
        NodeKind::ProcessingInstruction => {
            out.push_str("<?");
            out.push_str(node.name());
            out.push(' ');
            out.extend(value.chars().map(allowed));
            out.push_str("?>");
        }
    }
}

fn close(out: &mut String, node: Node<'_>) {
    out.push_str("</");
    out.push_str(node.name());
    out.push('>');
}

#[cfg(test)]
mod tests {
    use super::super::Document;
    use super::*;

    #[test]
    fn round_trips() {
        for xml in [
            "<a/>",
            "<a b=\"1 &amp; &quot;2&quot;&#10;\"><c>x &lt; y</c>tail<d/></a>",
            "<!--c--><a><![CDATA[1 < 2]]><?go now?></a>",
            "<x:a xmlns:x=\"urn:x\"><x:b/></x:a>",
        ] {
            let document = Document::parse(xml.as_bytes()).expect("input is well formed");
            assert_eq!(document.to_xml(), xml);
        }
    }

    #[test]
    fn writes_one_branch() {
        let document = Document::parse(b"<a><b><c/>t</b><d/></a>").expect("well formed");
        let b = document.root().and_then(|a| a.child("b")).expect("b");
        assert_eq!(b.to_xml(), "<b><c/>t</b>");
    }

    #[test]
    fn escapes_forbidden_characters() {
        assert_eq!(escape_text("a\u{1}<b>\""), "a\u{FFFD}&lt;b&gt;\"");
        assert_eq!(escape_attribute("\"\t"), "&quot;&#9;");
    }
}
