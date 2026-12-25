//! Writing the XHTML and CSS that the readers hand to [`Book`](crate::html::Book).

use std::fmt::{self, Display, Write as _};

use rupdf_core::xml::{escape_attribute, escape_text};

/// A length in points, written as a CSS value with at most two decimals.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Default)]
pub(super) struct Pt(pub(super) f32);

impl Display for Pt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = if self.0.is_finite() { self.0 } else { 0.0 };
        let value = (value.clamp(-100_000.0, 100_000.0) * 100.0).round() / 100.0;
        // Avoids "-0pt".
        write!(f, "{}pt", if value == 0.0 { 0.0 } else { value })
    }
}

/// CSS declarations that become a `style` attribute.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Css(String);

impl Css {
    /// Adds a declaration. Later ones win over earlier ones.
    pub(super) fn set(&mut self, property: &str, value: impl Display) {
        // Writing to a string cannot fail.
        let _ = write!(self.0, "{property}:{value};");
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the attribute with a space before it, or nothing if there are no declarations.
    pub(super) fn attribute(&self) -> String {
        if self.is_empty() {
            String::new()
        } else {
            format!(" style=\"{}\"", escape_attribute(&self.0))
        }
    }
}

/// Appends text, escaped.
pub(super) fn push_text(out: &mut String, text: &str) {
    out.push_str(&escape_text(text));
}

/// Wraps the content of a body in a complete XHTML document.
///
/// `body` holds the attributes of the `body` element, each with a space before it.
pub(super) fn document(title: &str, language: Option<&str>, body: &str, content: &str) -> String {
    let mut out = String::with_capacity(content.len() + 256);
    out.push_str("<html xmlns=\"http://www.w3.org/1999/xhtml\"");
    if let Some(language) = language
        .map(str::trim)
        .filter(|language| !language.is_empty())
    {
        let _ = write!(out, " lang=\"{}\"", escape_attribute(language));
    }
    out.push_str("><head><title>");
    push_text(&mut out, title);
    let _ = write!(out, "</title></head><body{body}>{content}</body></html>");
    out
}

/// Writes the path of a file in the archive as a reference that works from every chapter.
pub(super) fn address(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 1);
    out.push('/');
    for c in path.trim_start_matches('/').chars() {
        match c {
            '%' => out.push_str("%25"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            c => out.push(c),
        }
    }
    out
}

/// Turns text into an `id` that needs no escaping anywhere.
pub(super) fn identifier(prefix: &str, name: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + name.len());
    out.push_str(prefix);
    for c in name.chars() {
        if c.is_alphanumeric() || matches!(c, '-' | '.') {
            out.push(c);
        } else {
            let _ = write!(out, "_{:x}_", u32::from(c));
        }
    }
    out
}

/// Writes the name of a font as a `font-family` value, with a generic family after it.
pub(super) fn font_family(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\'))
        .collect();
    format!("\"{}\",{}", clean.trim(), generic_family(&clean))
}

/// Guesses the kind of a font from its name.
fn generic_family(name: &str) -> &'static str {
    const MONOSPACE: [&str; 6] = ["courier", "mono", "consol", "typewriter", "fixed", "menlo"];
    const SANS: [&str; 26] = [
        "sans",
        "arial",
        "helvetica",
        "calibri",
        "carlito",
        "aptos",
        "verdana",
        "tahoma",
        "segoe",
        "trebuchet",
        "gill",
        "futura",
        "roboto",
        "franklin",
        "corbel",
        "candara",
        "gothic",
        "univers",
        "ubuntu",
        "lato",
        "impact",
        "dotum",
        "gulim",
        "malgun",
        "yahei",
        "heiti",
    ];
    let name = name.to_lowercase();
    let is_any = |words: &[&str]| words.iter().any(|word| name.contains(word));
    if is_any(&MONOSPACE) {
        "monospace"
    } else if is_any(&SANS) && !name.contains("century schoolbook") {
        "sans-serif"
    } else {
        "serif"
    }
}

/// Reads a number at the start of an attribute, ignoring a unit after it.
pub(super) fn number(text: &str) -> Option<f32> {
    let text = text.trim();
    let end = text
        .find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '-' | '+'))
        .unwrap_or(text.len());
    let value: f32 = text.get(..end)?.parse().ok()?;
    value.is_finite().then_some(value)
}

/// Reads a CSS length in absolute units, in points. Numbers without a unit are pixels.
pub(super) fn length(text: &str) -> Option<f32> {
    let text = text.trim();
    let value = number(text)?;
    let unit = text.trim_start_matches(|c: char| c.is_ascii_digit() || "+-.".contains(c));
    let factor = match unit.trim() {
        "pt" => 1.0,
        "in" | "inch" => 72.0,
        "cm" => 72.0 / 2.54,
        "mm" => 72.0 / 25.4,
        "pc" | "pica" => 12.0,
        "px" | "" => 0.75,
        _ => return None,
    };
    Some(value * factor)
}

/// Joins the words of a text with single spaces.
pub(super) fn squeeze(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_are_written_and_read() {
        assert_eq!(Pt(1.0 / 3.0).to_string(), "0.33pt");
        assert_eq!(Pt(-0.001).to_string(), "0pt");
        assert_eq!(Pt(f32::NAN).to_string(), "0pt");
        assert_eq!(length("1in"), Some(72.0));
        assert_eq!(length(" 6pc "), Some(72.0));
        assert_eq!(length("4px"), Some(3.0));
        assert_eq!(length("4"), Some(3.0));
        assert_eq!(length("50%"), None);
        assert_eq!(length("auto"), None);
    }

    #[test]
    fn addresses_and_identifiers_are_safe() {
        assert_eq!(address("a b/50%#1?.png"), "/a b/50%25%231%3F.png");
        assert_eq!(identifier("b-", "x y"), "b-x_20_y");
        assert_eq!(font_family("Consolas"), "\"Consolas\",monospace");
        assert_eq!(font_family("a\";x"), "\"a;x\",serif");
    }

    #[test]
    fn documents_are_well_formed() {
        let mut css = Css::default();
        css.set("width", Pt(3.0));
        css.set("font-family", font_family("Arial"));
        let body = css.attribute();
        let text = document("a & b", Some("de"), &body, "<p>x</p>");
        let parsed = rupdf_core::xml::Document::parse(text.as_bytes()).expect("well-formed");
        let root = parsed.root().expect("a root");
        assert_eq!(root.attr("lang"), Some("de"));
        assert_eq!(root.find("title").expect("a title").text(), "a & b");
        assert!(Css::default().attribute().is_empty());
    }
}
