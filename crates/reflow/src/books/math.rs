//! Translating `TeX`, `OMML` (Office Math), and `HWPX` equation scripts into Presentation `MathML`.
//!
//! The emitted `MathML` targets the presentation elements supported by `crate::html::math`:
//! `math`, `mrow`, `mi`, `mn`, `mo`, `mtext`, `mspace`, `mfrac`, `msub`, `msup`, `msubsup`,
//! `mmultiscripts`, `munder`, `mover`, `munderover`, `msqrt`, `mroot`, `mtable`, `mtr`, `mtd`,
//! `mphantom`, and `mstyle`.

use std::fmt::Write as _;

use rupdf_core::xml::{Node, escape_attribute, escape_text};

/// Deepest formula nesting accepted before degrading to plain text.
const MAX_DEPTH: usize = 48;
/// Most tokens consumed from a single TeX or HWPX formula.
const MAX_TOKENS: usize = 16_384;
/// `MathML` namespace URI.
const MATHML_NS: &str = "http://www.w3.org/1998/Math/MathML";

/// Converts a `TeX` math expression into a Presentation `MathML` `<math>` element.
pub(super) fn tex_to_mathml(tex: &str, display: bool) -> String {
    let tokens = tex_tokenize(tex);
    let mut parser = TexParser {
        tokens: &tokens,
        pos: 0,
    };
    let body = parser.parse_sequence(0, &[]);
    wrap_math(&body, display)
}

/// Converts an Office Math (`m:oMath` or `m:oMathPara`) XML node into a Presentation `MathML`
/// `<math>` element.
pub(super) fn omml_to_mathml(node: Node<'_>, display: bool) -> String {
    let is_block = display || node.matches("oMathPara");
    let mut body = String::new();
    if node.matches("oMathPara") {
        let maths: Vec<Node<'_>> = node
            .elements()
            .filter(|child| child.matches("oMath"))
            .collect();
        if maths.len() > 1 {
            body.push_str("<mtable>");
            for math in maths {
                body.push_str("<mtr><mtd>");
                omml_children(math, &mut body, 0);
                body.push_str("</mtd></mtr>");
            }
            body.push_str("</mtable>");
        } else if let Some(first) = maths.first() {
            omml_children(*first, &mut body, 0);
        } else {
            omml_children(node, &mut body, 0);
        }
    } else {
        omml_children(node, &mut body, 0);
    }
    wrap_math(&body, is_block)
}

/// Converts a Hancom `HWPX` equation script into a Presentation `MathML` `<math>` element.
pub(super) fn hwpx_eq_to_mathml(script: &str, display: bool) -> String {
    let tokens = hwpx_tokenize(script);
    let mut parser = HwpxParser {
        tokens: &tokens,
        pos: 0,
    };
    let body = parser.parse_list(0, false);
    wrap_math(&body, display)
}

fn wrap_math(inner: &str, display: bool) -> String {
    let mode = if display { "block" } else { "inline" };
    format!("<math xmlns=\"{MATHML_NS}\" display=\"{mode}\">{inner}</math>")
}

fn tag(name: &str, content: &str) -> String {
    format!("<{name}>{}</{name}>", escape_text(content))
}

fn tag_raw(name: &str, inner: &str) -> String {
    format!("<{name}>{inner}</{name}>")
}

fn mrow_if_needed(inner: String) -> String {
    if inner.is_empty() {
        return "<mrow></mrow>".to_owned();
    }
    tag_raw("mrow", &inner)
}

// ---------------------------------------------------------------------------
// TeX -> Presentation MathML
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum TexToken {
    Command(String),
    Number(String),
    Letter(char),
    Symbol(char),
    OpenBrace,
    CloseBrace,
    OpenBracket,
    CloseBracket,
    Caret,
    Underscore,
    Ampersand,
    Newline,
}

fn tex_tokenize(input: &str) -> Vec<TexToken> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() && tokens.len() < MAX_TOKENS {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '%' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        match c {
            '{' => {
                tokens.push(TexToken::OpenBrace);
                i += 1;
            }
            '}' => {
                tokens.push(TexToken::CloseBrace);
                i += 1;
            }
            '[' => {
                tokens.push(TexToken::OpenBracket);
                i += 1;
            }
            ']' => {
                tokens.push(TexToken::CloseBracket);
                i += 1;
            }
            '^' => {
                tokens.push(TexToken::Caret);
                i += 1;
            }
            '_' => {
                tokens.push(TexToken::Underscore);
                i += 1;
            }
            '&' => {
                tokens.push(TexToken::Ampersand);
                i += 1;
            }
            '\\' => {
                i += 1;
                if i >= chars.len() {
                    break;
                }
                if chars[i] == '\\' {
                    tokens.push(TexToken::Newline);
                    i += 1;
                } else if chars[i].is_ascii_alphabetic() {
                    let start = i;
                    while i < chars.len() && chars[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let name: String = chars[start..i].iter().collect();
                    tokens.push(TexToken::Command(name));
                } else {
                    let sym = chars[i];
                    i += 1;
                    tokens.push(TexToken::Command(sym.to_string()));
                }
            }
            c if c.is_ascii_digit() => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                let num: String = chars[start..i].iter().collect();
                tokens.push(TexToken::Number(num));
            }
            c if c.is_alphabetic() => {
                tokens.push(TexToken::Letter(c));
                i += 1;
            }
            other => {
                tokens.push(TexToken::Symbol(other));
                i += 1;
            }
        }
    }
    tokens
}

struct TexParser<'t> {
    tokens: &'t [TexToken],
    pos: usize,
}

impl TexParser<'_> {
    fn peek(&self) -> Option<&TexToken> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&TexToken> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn is_stop(&self, stops: &[&str]) -> bool {
        match self.peek() {
            None | Some(TexToken::CloseBrace) => true,
            Some(TexToken::Ampersand) => stops.contains(&"&"),
            Some(TexToken::Newline) => stops.contains(&"\\\\"),
            Some(TexToken::CloseBracket) => stops.contains(&"]"),
            Some(TexToken::Command(cmd)) => stops.contains(&cmd.as_str()),
            _ => false,
        }
    }

    fn parse_sequence(&mut self, depth: usize, stops: &[&str]) -> String {
        if depth > MAX_DEPTH {
            return self.drain_plain(stops);
        }
        let mut items: Vec<String> = Vec::new();
        while !self.is_stop(stops) {
            if let Some(TexToken::Command(cmd)) = self.peek()
                && (cmd == "over" || cmd == "choose")
            {
                let is_choose = cmd == "choose";
                self.next();
                let num = mrow_if_needed(items.concat());
                let den = mrow_if_needed(self.parse_sequence(depth + 1, stops));
                let frac = if is_choose {
                    format!(
                        "<mrow><mo stretchy=\"true\">(</mo><mfrac linethickness=\"0\">{num}{den}</mfrac><mo stretchy=\"true\">)</mo></mrow>"
                    )
                } else {
                    format!("<mfrac>{num}{den}</mfrac>")
                };
                return frac;
            }
            let atom = self.parse_scripted(depth);
            if !atom.is_empty() {
                items.push(atom);
            }
        }
        items.concat()
    }

    fn drain_plain(&mut self, stops: &[&str]) -> String {
        let mut text = String::new();
        while !self.is_stop(stops) {
            match self.next() {
                Some(TexToken::Number(n)) => text.push_str(n),
                Some(TexToken::Letter(c) | TexToken::Symbol(c)) => text.push(*c),
                Some(TexToken::Command(c)) => {
                    text.push('\\');
                    text.push_str(c);
                }
                _ => {}
            }
        }
        if text.is_empty() {
            String::new()
        } else {
            tag("mtext", &text)
        }
    }

    fn parse_scripted(&mut self, depth: usize) -> String {
        let (base, is_big_op) = self.parse_atom(depth);
        let mut sub: Option<String> = None;
        let mut sup: Option<String> = None;
        let mut force_limits: Option<bool> = None;

        loop {
            match self.peek() {
                Some(TexToken::Command(c)) if c == "limits" => {
                    self.next();
                    force_limits = Some(true);
                }
                Some(TexToken::Command(c)) if c == "nolimits" => {
                    self.next();
                    force_limits = Some(false);
                }
                Some(TexToken::Underscore) => {
                    self.next();
                    sub = Some(self.parse_group_or_atom(depth + 1));
                }
                Some(TexToken::Caret) => {
                    self.next();
                    sup = Some(self.parse_group_or_atom(depth + 1));
                }
                Some(TexToken::Symbol('\'')) => {
                    let mut primes = String::new();
                    while self.peek() == Some(&TexToken::Symbol('\'')) {
                        self.next();
                        primes.push('′');
                    }
                    let prime_el = tag("mo", &primes);
                    sup = Some(match sup {
                        Some(prev) => format!("<mrow>{prev}{prime_el}</mrow>"),
                        None => prime_el,
                    });
                }
                _ => break,
            }
        }

        let use_limits = force_limits.unwrap_or(is_big_op);
        match (sub, sup, use_limits) {
            (None, None, _) => base,
            (Some(s), None, true) => format!("<munder>{base}{s}</munder>"),
            (None, Some(p), true) => format!("<mover>{base}{p}</mover>"),
            (Some(s), Some(p), true) => format!("<munderover>{base}{s}{p}</munderover>"),
            (Some(s), None, false) => format!("<msub>{base}{s}</msub>"),
            (None, Some(p), false) => format!("<msup>{base}{p}</msup>"),
            (Some(s), Some(p), false) => format!("<msubsup>{base}{s}{p}</msubsup>"),
        }
    }

    fn parse_group_or_atom(&mut self, depth: usize) -> String {
        if depth > MAX_DEPTH {
            return "<mrow></mrow>".to_owned();
        }
        if self.peek() == Some(&TexToken::OpenBrace) {
            self.next();
            let inner = self.parse_sequence(depth + 1, &[]);
            if self.peek() == Some(&TexToken::CloseBrace) {
                self.next();
            }
            return mrow_if_needed(inner);
        }
        let (atom, _) = self.parse_atom(depth);
        if atom.is_empty() {
            "<mrow></mrow>".to_owned()
        } else {
            atom
        }
    }

    fn parse_bracket_arg(&mut self, depth: usize) -> Option<String> {
        if self.peek() != Some(&TexToken::OpenBracket) {
            return None;
        }
        self.next();
        let inner = self.parse_sequence(depth + 1, &["]"]);
        if self.peek() == Some(&TexToken::CloseBracket) {
            self.next();
        }
        Some(mrow_if_needed(inner))
    }

    fn parse_raw_group(&mut self) -> String {
        if self.peek() != Some(&TexToken::OpenBrace) {
            return match self.next() {
                Some(TexToken::Letter(c) | TexToken::Symbol(c)) => c.to_string(),
                Some(TexToken::Number(n)) => n.clone(),
                Some(TexToken::Command(c)) => c.clone(),
                _ => String::new(),
            };
        }
        self.next();
        let mut out = String::new();
        let mut nest = 1_usize;
        while let Some(tok) = self.next() {
            match tok {
                TexToken::OpenBrace => {
                    nest += 1;
                    out.push('{');
                }
                TexToken::CloseBrace => {
                    nest -= 1;
                    if nest == 0 {
                        break;
                    }
                    out.push('}');
                }
                TexToken::Letter(c) | TexToken::Symbol(c) => out.push(*c),
                TexToken::Number(n) => out.push_str(n),
                TexToken::Command(c) if c == " " || c == "," => out.push(' '),
                TexToken::Command(c) => {
                    if let Some(sym) = tex_symbol(c) {
                        out.push_str(sym);
                    } else {
                        out.push_str(c);
                    }
                }
                TexToken::OpenBracket => out.push('['),
                TexToken::CloseBracket => out.push(']'),
                TexToken::Caret => out.push('^'),
                TexToken::Underscore => out.push('_'),
                TexToken::Ampersand => out.push('&'),
                TexToken::Newline => out.push(' '),
            }
        }
        out
    }

    fn parse_delimiter(&mut self) -> String {
        match self.next() {
            Some(TexToken::Symbol('.')) => String::new(),
            Some(TexToken::Symbol(c)) => c.to_string(),
            Some(TexToken::OpenBracket) => "[".to_owned(),
            Some(TexToken::CloseBracket) => "]".to_owned(),
            Some(TexToken::Command(c)) => match c.as_str() {
                "{" | "lbrace" => "{".to_owned(),
                "}" | "rbrace" => "}".to_owned(),
                "|" | "Vert" | "lVert" | "rVert" => "‖".to_owned(),
                "vert" | "lvert" | "rvert" => "|".to_owned(),
                "langle" => "⟨".to_owned(),
                "rangle" => "⟩".to_owned(),
                "lfloor" => "⌊".to_owned(),
                "rfloor" => "⌋".to_owned(),
                "lceil" => "⌈".to_owned(),
                "rceil" => "⌉".to_owned(),
                "backslash" => "\\".to_owned(),
                other => tex_symbol(other).unwrap_or(other).to_owned(),
            },
            _ => String::new(),
        }
    }

    fn parse_atom(&mut self, depth: usize) -> (String, bool) {
        if depth > MAX_DEPTH {
            let _ = self.next();
            return (String::new(), false);
        }
        let Some(tok) = self.next().cloned() else {
            return (String::new(), false);
        };
        match tok {
            TexToken::OpenBrace => {
                let inner = self.parse_sequence(depth + 1, &[]);
                if self.peek() == Some(&TexToken::CloseBrace) {
                    self.next();
                }
                (mrow_if_needed(inner), false)
            }
            TexToken::CloseBrace => (String::new(), false),
            TexToken::Number(n) => (tag("mn", &n), false),
            TexToken::Letter(c) => (tag("mi", &c.to_string()), false),
            TexToken::OpenBracket => (tag("mo", "["), false),
            TexToken::CloseBracket => (tag("mo", "]"), false),
            TexToken::Symbol('-') => (tag("mo", "−"), false),
            TexToken::Symbol(c) => (tag("mo", &c.to_string()), false),
            TexToken::Ampersand => (tag("mo", "&"), false),
            TexToken::Newline => ("<mspace width=\"1em\"/>".to_owned(), false),
            TexToken::Caret | TexToken::Underscore => (String::new(), false),
            TexToken::Command(cmd) => self.parse_command(&cmd, depth),
        }
    }

    fn parse_command(&mut self, cmd: &str, depth: usize) -> (String, bool) {
        match cmd {
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let num = self.parse_group_or_atom(depth + 1);
                let den = self.parse_group_or_atom(depth + 1);
                let frac = format!("<mfrac>{num}{den}</mfrac>");
                let out = match cmd {
                    "dfrac" | "cfrac" => format!("<mstyle displaystyle=\"true\">{frac}</mstyle>"),
                    "tfrac" => format!("<mstyle displaystyle=\"false\">{frac}</mstyle>"),
                    _ => frac,
                };
                (out, false)
            }
            "binom" | "dbinom" | "tbinom" => {
                let num = self.parse_group_or_atom(depth + 1);
                let den = self.parse_group_or_atom(depth + 1);
                (
                    format!(
                        "<mrow><mo stretchy=\"true\">(</mo><mfrac linethickness=\"0\">{num}{den}</mfrac><mo stretchy=\"true\">)</mo></mrow>"
                    ),
                    false,
                )
            }
            "sqrt" => {
                let idx = self.parse_bracket_arg(depth + 1);
                let rad = self.parse_group_or_atom(depth + 1);
                let out = match idx {
                    Some(index) => format!("<mroot>{rad}{index}</mroot>"),
                    None => format!("<msqrt>{rad}</msqrt>"),
                };
                (out, false)
            }
            "left" => {
                let open = self.parse_delimiter();
                let inner = self.parse_sequence(depth + 1, &["right"]);
                let close = if matches!(self.peek(), Some(TexToken::Command(c)) if c == "right") {
                    self.next();
                    self.parse_delimiter()
                } else {
                    String::new()
                };
                let mut row = String::from("<mrow>");
                if !open.is_empty() {
                    let _ = write!(row, "<mo stretchy=\"true\">{}</mo>", escape_text(&open));
                }
                row.push_str(&inner);
                if !close.is_empty() {
                    let _ = write!(row, "<mo stretchy=\"true\">{}</mo>", escape_text(&close));
                }
                row.push_str("</mrow>");
                (row, false)
            }
            "right" => {
                let delim = self.parse_delimiter();
                let out = if delim.is_empty() {
                    String::new()
                } else {
                    format!("<mo stretchy=\"true\">{}</mo>", escape_text(&delim))
                };
                (out, false)
            }
            "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr" | "biggl"
            | "biggr" | "Biggl" | "Biggr" => {
                let delim = self.parse_delimiter();
                let out = if delim.is_empty() {
                    String::new()
                } else {
                    format!("<mo stretchy=\"true\">{}</mo>", escape_text(&delim))
                };
                (out, false)
            }
            "begin" => (self.parse_environment(depth + 1), false),
            "end" => {
                let _ = self.parse_raw_group();
                (String::new(), false)
            }
            "text" | "textrm" | "mbox" | "hbox" => (tag("mtext", &self.parse_raw_group()), false),
            "textbf" => (
                format!(
                    "<mtext mathvariant=\"bold\">{}</mtext>",
                    escape_text(&self.parse_raw_group())
                ),
                false,
            ),
            "textit" => (
                format!(
                    "<mtext mathvariant=\"italic\">{}</mtext>",
                    escape_text(&self.parse_raw_group())
                ),
                false,
            ),
            "operatorname" => {
                let name = self.parse_raw_group();
                (
                    format!("<mi mathvariant=\"normal\">{}</mi>", escape_text(&name)),
                    false,
                )
            }
            "mathrm" | "mathbf" | "mathit" | "mathbb" | "mathcal" | "mathfrak" | "mathsf"
            | "mathtt" | "boldsymbol" | "bm" => {
                let variant = match cmd {
                    "mathrm" => "normal",
                    "mathbf" | "boldsymbol" | "bm" => "bold",
                    "mathit" => "italic",
                    "mathbb" => "double-struck",
                    "mathcal" => "script",
                    "mathfrak" => "fraktur",
                    "mathsf" => "sans-serif",
                    _ => "monospace",
                };
                let text = self.parse_raw_group();
                (
                    format!("<mi mathvariant=\"{variant}\">{}</mi>", escape_text(&text)),
                    false,
                )
            }
            "displaystyle" => ("<mstyle displaystyle=\"true\"></mstyle>".to_owned(), false),
            "textstyle" | "scriptstyle" | "scriptscriptstyle" => {
                ("<mstyle displaystyle=\"false\"></mstyle>".to_owned(), false)
            }
            "hat" | "widehat" | "tilde" | "widetilde" | "bar" | "overline" | "vec" | "dot"
            | "ddot" | "acute" | "grave" | "breve" | "check" | "overbrace" | "overrightarrow"
            | "overleftarrow" => {
                let base = self.parse_group_or_atom(depth + 1);
                let mark = match cmd {
                    "hat" | "widehat" => "^",
                    "tilde" | "widetilde" => "~",
                    "bar" | "overline" => "¯",
                    "vec" | "overrightarrow" => "→",
                    "overleftarrow" => "←",
                    "dot" => "˙",
                    "ddot" => "¨",
                    "acute" => "´",
                    "grave" => "`",
                    "breve" => "˘",
                    "check" => "ˇ",
                    _ => "⏞",
                };
                (
                    format!("<mover accent=\"true\">{base}<mo>{mark}</mo></mover>"),
                    cmd == "overbrace",
                )
            }
            "underline" | "underbrace" => {
                let base = self.parse_group_or_atom(depth + 1);
                let mark = if cmd == "underbrace" { "⏟" } else { "_" };
                (
                    format!("<munder accentunder=\"true\">{base}<mo>{mark}</mo></munder>"),
                    cmd == "underbrace",
                )
            }
            "overset" | "stackrel" => {
                let over = self.parse_group_or_atom(depth + 1);
                let base = self.parse_group_or_atom(depth + 1);
                (format!("<mover>{base}{over}</mover>"), false)
            }
            "underset" => {
                let under = self.parse_group_or_atom(depth + 1);
                let base = self.parse_group_or_atom(depth + 1);
                (format!("<munder>{base}{under}</munder>"), false)
            }
            "phantom" | "hphantom" | "vphantom" => {
                let inner = self.parse_group_or_atom(depth + 1);
                (format!("<mphantom>{inner}</mphantom>"), false)
            }
            "not" => {
                let next = match self.peek() {
                    Some(TexToken::Symbol('=')) => {
                        self.next();
                        "≠"
                    }
                    Some(TexToken::Command(c)) if c == "in" => {
                        self.next();
                        "∉"
                    }
                    Some(TexToken::Command(c)) if c == "equiv" => {
                        self.next();
                        "≢"
                    }
                    Some(TexToken::Command(c)) if c == "subset" => {
                        self.next();
                        "⊄"
                    }
                    _ => "̸",
                };
                (tag("mo", next), false)
            }
            "," => ("<mspace width=\"0.17em\"/>".to_owned(), false),
            ":" | ">" => ("<mspace width=\"0.22em\"/>".to_owned(), false),
            ";" => ("<mspace width=\"0.28em\"/>".to_owned(), false),
            "!" => ("<mspace width=\"-0.17em\"/>".to_owned(), false),
            " " => ("<mspace width=\"0.33em\"/>".to_owned(), false),
            "quad" => ("<mspace width=\"1em\"/>".to_owned(), false),
            "qquad" => ("<mspace width=\"2em\"/>".to_owned(), false),
            "hspace" => {
                let width = self.parse_raw_group();
                (
                    format!("<mspace width=\"{}\"/>", escape_attribute(&width)),
                    false,
                )
            }
            "color" | "textcolor" => {
                let _color = self.parse_raw_group();
                if cmd == "textcolor" {
                    (self.parse_group_or_atom(depth + 1), false)
                } else {
                    (String::new(), false)
                }
            }
            _ => {
                if let Some((sym, is_big)) = tex_big_operator(cmd) {
                    return (tag("mo", sym), is_big);
                }
                if let Some(op) = tex_named_operator(cmd) {
                    let is_limit = matches!(
                        cmd,
                        "lim" | "limsup" | "liminf" | "max" | "min" | "sup" | "inf" | "det" | "Pr"
                    );
                    return (format!("<mi mathvariant=\"normal\">{op}</mi>"), is_limit);
                }
                if let Some(greek) = tex_greek(cmd) {
                    return (tag("mi", greek), false);
                }
                if let Some(sym) = tex_symbol(cmd) {
                    return (tag("mo", sym), false);
                }
                // Unknown control sequence degrades gracefully to an identifier.
                (tag("mi", cmd), false)
            }
        }
    }

    fn parse_environment(&mut self, depth: usize) -> String {
        let env = self.parse_raw_group();
        let align = if env == "array" {
            let spec = self.parse_raw_group();
            let cols: Vec<&str> = spec
                .chars()
                .filter_map(|c| match c {
                    'l' => Some("left"),
                    'c' => Some("center"),
                    'r' => Some("right"),
                    _ => None,
                })
                .collect();
            if cols.is_empty() {
                None
            } else {
                Some(cols.join(" "))
            }
        } else if matches!(env.as_str(), "cases" | "dcases") {
            Some("left left".to_owned())
        } else if matches!(env.as_str(), "align" | "align*" | "aligned") {
            Some("right left".to_owned())
        } else {
            None
        };

        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut row: Vec<String> = Vec::new();
        while self.peek().is_some() {
            if matches!(self.peek(), Some(TexToken::Command(c)) if c == "end") {
                self.next();
                let _ = self.parse_raw_group();
                break;
            }
            let cell = self.parse_sequence(depth + 1, &["&", "\\\\", "end"]);
            row.push(cell);
            match self.peek() {
                Some(TexToken::Ampersand) => {
                    self.next();
                }
                Some(TexToken::Newline) => {
                    self.next();
                    rows.push(std::mem::take(&mut row));
                }
                Some(TexToken::Command(c)) if c == "end" => {
                    self.next();
                    let _ = self.parse_raw_group();
                    break;
                }
                _ => break,
            }
        }
        if !row.is_empty() && !(row.len() == 1 && row[0].is_empty()) {
            rows.push(row);
        }

        let mut table = String::from("<mtable");
        if let Some(col_align) = align {
            let _ = write!(table, " columnalign=\"{col_align}\"");
        }
        table.push('>');
        for cells in rows {
            table.push_str("<mtr>");
            for cell in cells {
                let _ = write!(table, "<mtd>{cell}</mtd>");
            }
            table.push_str("</mtr>");
        }
        table.push_str("</mtable>");

        let (open, close) = match env.as_str() {
            "pmatrix" => ("(", ")"),
            "bmatrix" => ("[", "]"),
            "Bmatrix" => ("{", "}"),
            "vmatrix" => ("|", "|"),
            "Vmatrix" => ("‖", "‖"),
            "cases" | "dcases" => ("{", ""),
            _ => ("", ""),
        };
        if open.is_empty() && close.is_empty() {
            return table;
        }
        let mut wrapped = String::from("<mrow>");
        if !open.is_empty() {
            let _ = write!(wrapped, "<mo stretchy=\"true\">{open}</mo>");
        }
        wrapped.push_str(&table);
        if !close.is_empty() {
            let _ = write!(wrapped, "<mo stretchy=\"true\">{close}</mo>");
        }
        wrapped.push_str("</mrow>");
        wrapped
    }
}

fn tex_big_operator(cmd: &str) -> Option<(&'static str, bool)> {
    Some(match cmd {
        "sum" => ("∑", true),
        "prod" => ("∏", true),
        "coprod" => ("∐", true),
        "int" => ("∫", false),
        "iint" => ("∬", false),
        "iiint" => ("∭", false),
        "oint" => ("∮", false),
        "bigcup" => ("⋃", true),
        "bigcap" => ("⋂", true),
        "bigvee" => ("⋁", true),
        "bigwedge" => ("⋀", true),
        "bigoplus" => ("⨁", true),
        "bigotimes" => ("⨂", true),
        "bigodot" => ("⨀", true),
        "biguplus" => ("⨄", true),
        _ => return None,
    })
}

fn tex_named_operator(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "cot" => "cot",
        "sec" => "sec",
        "csc" => "csc",
        "arcsin" => "arcsin",
        "arccos" => "arccos",
        "arctan" => "arctan",
        "sinh" => "sinh",
        "cosh" => "cosh",
        "tanh" => "tanh",
        "coth" => "coth",
        "exp" => "exp",
        "log" => "log",
        "ln" => "ln",
        "lg" => "lg",
        "lim" => "lim",
        "limsup" => "lim sup",
        "liminf" => "lim inf",
        "max" => "max",
        "min" => "min",
        "sup" => "sup",
        "inf" => "inf",
        "det" => "det",
        "gcd" => "gcd",
        "deg" => "deg",
        "arg" => "arg",
        "dim" => "dim",
        "hom" => "hom",
        "ker" => "ker",
        "Pr" => "Pr",
        "mod" | "bmod" => "mod",
        _ => return None,
    })
}

fn tex_greek(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "aleph" => "ℵ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "wp" => "℘",
        "emptyset" => "∅",
        "varnothing" => "∅",
        _ => return None,
    })
}

fn tex_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "{" | "lbrace" => "{",
        "}" | "rbrace" => "}",
        "|" | "Vert" => "‖",
        "vert" => "|",
        "%" => "%",
        "$" => "$",
        "#" => "#",
        "&" => "&",
        "_" => "_",
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "·",
        "cdots" => "⋯",
        "ldots" | "dots" => "…",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "odot" => "⊙",
        "cup" => "∪",
        "cap" => "∩",
        "setminus" | "backslash" => "∖",
        "leq" | "le" => "≤",
        "geq" | "ge" => "≥",
        "neq" | "ne" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "⪯",
        "succeq" => "⪰",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "longleftrightarrow" => "⟷",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "Longrightarrow" => "⟹",
        "Longleftarrow" => "⟸",
        "Longleftrightarrow" => "⟺",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "updownarrow" => "↕",
        "nearrow" => "↗",
        "searrow" => "↘",
        "swarrow" => "↙",
        "nwarrow" => "↖",
        "angle" => "∠",
        "perp" | "bot" => "⊥",
        "top" => "⊤",
        "parallel" => "∥",
        "mid" => "∣",
        "vdash" => "⊢",
        "models" => "⊨",
        "triangle" => "△",
        "square" => "□",
        "diamond" => "◇",
        "dagger" => "†",
        "ddagger" => "‡",
        "prime" => "′",
        "degree" => "°",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "colon" => ":",
        "therefore" => "∴",
        "because" => "∵",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// OMML (ECMA-376 Part 1 §22.1) -> Presentation MathML
// ---------------------------------------------------------------------------

fn omml_children(node: Node<'_>, out: &mut String, depth: usize) {
    if depth > MAX_DEPTH {
        out.push_str(&tag("mtext", &node.text()));
        return;
    }
    for child in node.elements() {
        omml_node(child, out, depth + 1);
    }
}

fn omml_arg(parent: Node<'_>, name: &str, depth: usize) -> String {
    let mut inner = String::new();
    if let Some(child) = parent.child(name) {
        omml_children(child, &mut inner, depth + 1);
    }
    mrow_if_needed(inner)
}

fn omml_val<'a>(parent: Node<'a>, prop: &str, child_name: &str) -> Option<&'a str> {
    let pr = parent.child(prop)?;
    let el = pr.child(child_name)?;
    el.attr("m:val")
        .or_else(|| el.attr("w:val"))
        .or_else(|| el.attr("val"))
}

fn omml_bool(parent: Node<'_>, prop: &str, child_name: &str) -> bool {
    let Some(pr) = parent.child(prop) else {
        return false;
    };
    let Some(el) = pr.child(child_name) else {
        return false;
    };
    !matches!(
        el.attr("m:val")
            .or_else(|| el.attr("w:val"))
            .or_else(|| el.attr("val")),
        Some("0" | "false" | "off")
    )
}

fn omml_node(node: Node<'_>, out: &mut String, depth: usize) {
    if depth > MAX_DEPTH {
        out.push_str(&tag("mtext", &node.text()));
        return;
    }
    match node.local_name() {
        "oMath" | "oMathPara" | "e" | "box" | "borderBox" => {
            let mut inner = String::new();
            omml_children(node, &mut inner, depth + 1);
            out.push_str(&mrow_if_needed(inner));
        }
        "r" => omml_run(node, out),
        "f" => {
            let num = omml_arg(node, "num", depth);
            let den = omml_arg(node, "den", depth);
            let kind = omml_val(node, "fPr", "type").unwrap_or("bar");
            match kind {
                "noBar" => {
                    let _ = write!(out, "<mfrac linethickness=\"0\">{num}{den}</mfrac>");
                }
                "lin" | "skw" => {
                    let _ = write!(out, "<mrow>{num}<mo>/</mo>{den}</mrow>");
                }
                _ => {
                    let _ = write!(out, "<mfrac>{num}{den}</mfrac>");
                }
            }
        }
        "rad" => {
            let base = omml_arg(node, "e", depth);
            let deg_hidden = omml_bool(node, "radPr", "degHide");
            let deg_text = node.child("deg").map(Node::text).unwrap_or_default();
            if deg_hidden || deg_text.trim().is_empty() {
                let _ = write!(out, "<msqrt>{base}</msqrt>");
            } else {
                let deg = omml_arg(node, "deg", depth);
                let _ = write!(out, "<mroot>{base}{deg}</mroot>");
            }
        }
        "sSup" => {
            let base = omml_arg(node, "e", depth);
            let sup = omml_arg(node, "sup", depth);
            let _ = write!(out, "<msup>{base}{sup}</msup>");
        }
        "sSub" => {
            let base = omml_arg(node, "e", depth);
            let sub = omml_arg(node, "sub", depth);
            let _ = write!(out, "<msub>{base}{sub}</msub>");
        }
        "sSubSup" => {
            let base = omml_arg(node, "e", depth);
            let sub = omml_arg(node, "sub", depth);
            let sup = omml_arg(node, "sup", depth);
            let _ = write!(out, "<msubsup>{base}{sub}{sup}</msubsup>");
        }
        "sPre" => {
            let base = omml_arg(node, "e", depth);
            let sub = omml_arg(node, "sub", depth);
            let sup = omml_arg(node, "sup", depth);
            let _ = write!(
                out,
                "<mmultiscripts>{base}<mprescripts/>{sub}{sup}</mmultiscripts>"
            );
        }
        "nary" => {
            let op = omml_val(node, "naryPr", "chr").unwrap_or("∫");
            let op_el = tag("mo", op);
            let lim_loc = omml_val(node, "naryPr", "limLoc").unwrap_or("undOvr");
            let sub_hide = omml_bool(node, "naryPr", "subHide");
            let sup_hide = omml_bool(node, "naryPr", "supHide");
            let sub = (!sub_hide)
                .then(|| node.child("sub"))
                .flatten()
                .filter(|n| !n.text().is_empty() || n.elements().next().is_some())
                .map(|_| omml_arg(node, "sub", depth));
            let sup = (!sup_hide)
                .then(|| node.child("sup"))
                .flatten()
                .filter(|n| !n.text().is_empty() || n.elements().next().is_some())
                .map(|_| omml_arg(node, "sup", depth));
            let body = omml_arg(node, "e", depth);
            let is_und_ovr = lim_loc == "undOvr";
            let head = match (sub, sup, is_und_ovr) {
                (None, None, _) => op_el,
                (Some(s), None, true) => format!("<munder>{op_el}{s}</munder>"),
                (None, Some(p), true) => format!("<mover>{op_el}{p}</mover>"),
                (Some(s), Some(p), true) => format!("<munderover>{op_el}{s}{p}</munderover>"),
                (Some(s), None, false) => format!("<msub>{op_el}{s}</msub>"),
                (None, Some(p), false) => format!("<msup>{op_el}{p}</msup>"),
                (Some(s), Some(p), false) => format!("<msubsup>{op_el}{s}{p}</msubsup>"),
            };
            let _ = write!(out, "<mrow>{head}{body}</mrow>");
        }
        "d" => {
            let beg = omml_val(node, "dPr", "begChr").unwrap_or("(");
            let sep = omml_val(node, "dPr", "sepChr").unwrap_or("|");
            let end = omml_val(node, "dPr", "endChr").unwrap_or(")");
            out.push_str("<mrow>");
            if !beg.is_empty() {
                let _ = write!(out, "<mo stretchy=\"true\">{}</mo>", escape_text(beg));
            }
            let mut first = true;
            for child in node.elements().filter(|child| child.matches("e")) {
                if !first && !sep.is_empty() {
                    let _ = write!(out, "<mo stretchy=\"true\">{}</mo>", escape_text(sep));
                }
                first = false;
                let mut inner = String::new();
                omml_children(child, &mut inner, depth + 1);
                out.push_str(&mrow_if_needed(inner));
            }
            if !end.is_empty() {
                let _ = write!(out, "<mo stretchy=\"true\">{}</mo>", escape_text(end));
            }
            out.push_str("</mrow>");
        }
        "m" => {
            out.push_str("<mtable>");
            for mr in node.elements().filter(|child| child.matches("mr")) {
                out.push_str("<mtr>");
                for cell in mr.elements().filter(|child| child.matches("e")) {
                    out.push_str("<mtd>");
                    omml_children(cell, out, depth + 1);
                    out.push_str("</mtd>");
                }
                out.push_str("</mtr>");
            }
            out.push_str("</mtable>");
        }
        "eqArr" => {
            out.push_str("<mtable columnalign=\"left\">");
            for cell in node.elements().filter(|child| child.matches("e")) {
                out.push_str("<mtr><mtd>");
                omml_children(cell, out, depth + 1);
                out.push_str("</mtd></mtr>");
            }
            out.push_str("</mtable>");
        }
        "acc" => {
            let base = omml_arg(node, "e", depth);
            let chr = omml_val(node, "accPr", "chr").unwrap_or("^");
            let _ = write!(
                out,
                "<mover accent=\"true\">{base}<mo>{}</mo></mover>",
                escape_text(chr)
            );
        }
        "bar" => {
            let base = omml_arg(node, "e", depth);
            let pos = omml_val(node, "barPr", "pos").unwrap_or("top");
            if pos == "bot" {
                let _ = write!(
                    out,
                    "<munder accentunder=\"true\">{base}<mo>_</mo></munder>"
                );
            } else {
                let _ = write!(out, "<mover accent=\"true\">{base}<mo>¯</mo></mover>");
            }
        }
        "func" => {
            let name = omml_arg(node, "fName", depth);
            let arg = omml_arg(node, "e", depth);
            let _ = write!(out, "<mrow>{name}{arg}</mrow>");
        }
        "limLow" => {
            let base = omml_arg(node, "e", depth);
            let lim = omml_arg(node, "lim", depth);
            let _ = write!(out, "<munder>{base}{lim}</munder>");
        }
        "limUpp" => {
            let base = omml_arg(node, "e", depth);
            let lim = omml_arg(node, "lim", depth);
            let _ = write!(out, "<mover>{base}{lim}</mover>");
        }
        "groupChr" => {
            let base = omml_arg(node, "e", depth);
            let chr = omml_val(node, "groupChrPr", "chr").unwrap_or("⏟");
            let pos = omml_val(node, "groupChrPr", "pos").unwrap_or("bot");
            if pos == "top" {
                let _ = write!(
                    out,
                    "<mover accent=\"true\">{base}<mo>{}</mo></mover>",
                    escape_text(chr)
                );
            } else {
                let _ = write!(
                    out,
                    "<munder accentunder=\"true\">{base}<mo>{}</mo></munder>",
                    escape_text(chr)
                );
            }
        }
        "phant" => {
            let base = omml_arg(node, "e", depth);
            let _ = write!(out, "<mphantom>{base}</mphantom>");
        }
        "oMathParaPr" | "rPr" | "fPr" | "radPr" | "naryPr" | "dPr" | "mPr" | "accPr" | "barPr"
        | "funcPr" | "limLowPr" | "limUppPr" | "groupChrPr" | "phantPr" | "sSupPr" | "sSubPr"
        | "sSubSupPr" | "sPrePr" | "eqArrPr" | "boxPr" | "borderBoxPr" | "ctrlPr" => {}
        _ => omml_children(node, out, depth + 1),
    }
}

fn omml_run(node: Node<'_>, out: &mut String) {
    let text: String = node
        .elements()
        .filter(|child| child.matches("t"))
        .map(Node::text)
        .collect();
    if text.is_empty() {
        return;
    }
    let is_normal = omml_bool(node, "rPr", "nor");
    let sty = omml_val(node, "rPr", "sty");
    let scr = omml_val(node, "rPr", "scr");
    let variant = match (scr, sty) {
        (Some("double-struck"), _) => Some("double-struck"),
        (Some("script"), _) => Some("script"),
        (Some("fraktur"), _) => Some("fraktur"),
        (Some("sans-serif"), _) => Some("sans-serif"),
        (Some("monospace"), _) => Some("monospace"),
        (_, Some("p")) => Some("normal"),
        (_, Some("b")) => Some("bold"),
        (_, Some("bi")) => Some("bold-italic"),
        (_, Some("i")) => Some("italic"),
        _ => None,
    };
    if is_normal {
        let _ = write!(out, "<mtext>{}</mtext>", escape_text(&text));
        return;
    }
    emit_math_text(&text, variant, out);
}

/// Splits an OMML text run into `<mn>`, `<mi>`, and `<mo>` tokens.
fn emit_math_text(text: &str, variant: Option<&str>, out: &mut String) {
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c.is_ascii_digit() {
            let mut num = String::new();
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() || d == '.' {
                    num.push(d);
                    chars.next();
                } else {
                    break;
                }
            }
            let _ = write!(out, "<mn>{}</mn>", escape_text(&num));
        } else if c.is_alphabetic() {
            let mut word = String::new();
            while let Some(&w) = chars.peek() {
                if w.is_alphabetic() {
                    word.push(w);
                    chars.next();
                } else {
                    break;
                }
            }
            if let Some(v) = variant {
                let _ = write!(out, "<mi mathvariant=\"{v}\">{}</mi>", escape_text(&word));
            } else {
                let _ = write!(out, "<mi>{}</mi>", escape_text(&word));
            }
        } else {
            chars.next();
            let sym = if c == '-' { '−' } else { c };
            let mut buf = [0_u8; 4];
            let _ = write!(out, "<mo>{}</mo>", escape_text(sym.encode_utf8(&mut buf)));
        }
    }
}

// ---------------------------------------------------------------------------
// HWPX Equation Script -> Presentation MathML
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum HwpxToken {
    Word(String),
    Number(String),
    Quoted(String),
    Symbol(char),
    OpenBrace,
    CloseBrace,
    Hash,
    Ampersand,
    Caret,
    Underscore,
    Tilde,
    Backtick,
}

fn hwpx_tokenize(input: &str) -> Vec<HwpxToken> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() && tokens.len() < MAX_TOKENS {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '{' => {
                tokens.push(HwpxToken::OpenBrace);
                i += 1;
            }
            '}' => {
                tokens.push(HwpxToken::CloseBrace);
                i += 1;
            }
            '#' => {
                tokens.push(HwpxToken::Hash);
                i += 1;
            }
            '&' => {
                tokens.push(HwpxToken::Ampersand);
                i += 1;
            }
            '^' => {
                tokens.push(HwpxToken::Caret);
                i += 1;
            }
            '_' => {
                tokens.push(HwpxToken::Underscore);
                i += 1;
            }
            '~' => {
                tokens.push(HwpxToken::Tilde);
                i += 1;
            }
            '`' => {
                tokens.push(HwpxToken::Backtick);
                i += 1;
            }
            '"' => {
                i += 1;
                let start = i;
                while i < chars.len() && chars[i] != '"' {
                    i += 1;
                }
                let s: String = chars[start..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                }
                tokens.push(HwpxToken::Quoted(s));
            }
            c if c.is_ascii_digit() => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                tokens.push(HwpxToken::Number(chars[start..i].iter().collect()));
            }
            c if c.is_alphabetic() => {
                let start = i;
                while i < chars.len() && chars[i].is_alphabetic() {
                    i += 1;
                }
                tokens.push(HwpxToken::Word(chars[start..i].iter().collect()));
            }
            other => {
                tokens.push(HwpxToken::Symbol(other));
                i += 1;
            }
        }
    }
    tokens
}

struct HwpxParser<'t> {
    tokens: &'t [HwpxToken],
    pos: usize,
}

impl HwpxParser<'_> {
    fn peek(&self) -> Option<&HwpxToken> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&HwpxToken> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn peek_word_eq(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(HwpxToken::Word(w)) if w.eq_ignore_ascii_case(kw))
    }

    fn parse_list(&mut self, depth: usize, stop_at_cell: bool) -> String {
        if depth > MAX_DEPTH {
            return String::new();
        }
        let mut items: Vec<String> = Vec::new();
        while let Some(tok) = self.peek() {
            match tok {
                HwpxToken::CloseBrace => break,
                HwpxToken::Hash | HwpxToken::Ampersand if stop_at_cell => break,
                HwpxToken::Word(w) if w.eq_ignore_ascii_case("right") => break,
                HwpxToken::Word(w)
                    if w.eq_ignore_ascii_case("over") || w.eq_ignore_ascii_case("atop") =>
                {
                    let no_bar = w.eq_ignore_ascii_case("atop");
                    self.next();
                    let num = mrow_if_needed(items.pop().unwrap_or_default());
                    let den = self.parse_scripted(depth + 1);
                    let frac = if no_bar {
                        format!("<mfrac linethickness=\"0\">{num}{den}</mfrac>")
                    } else {
                        format!("<mfrac>{num}{den}</mfrac>")
                    };
                    items.push(frac);
                }
                _ => {
                    let item = self.parse_scripted(depth + 1);
                    if !item.is_empty() {
                        items.push(item);
                    }
                }
            }
        }
        items.concat()
    }

    fn parse_scripted(&mut self, depth: usize) -> String {
        let (base, is_big) = self.parse_atom(depth);
        let mut sub: Option<String> = None;
        let mut sup: Option<String> = None;
        let mut is_limits = is_big;

        loop {
            match self.peek() {
                Some(HwpxToken::Caret) => {
                    self.next();
                    sup = Some(self.parse_atom(depth + 1).0);
                }
                Some(HwpxToken::Underscore) => {
                    self.next();
                    sub = Some(self.parse_atom(depth + 1).0);
                }
                Some(HwpxToken::Word(w)) if w.eq_ignore_ascii_case("sup") => {
                    self.next();
                    sup = Some(self.parse_atom(depth + 1).0);
                }
                Some(HwpxToken::Word(w)) if w.eq_ignore_ascii_case("sub") => {
                    self.next();
                    sub = Some(self.parse_atom(depth + 1).0);
                }
                Some(HwpxToken::Word(w)) if w.eq_ignore_ascii_case("from") => {
                    self.next();
                    is_limits = true;
                    sub = Some(self.parse_atom(depth + 1).0);
                }
                Some(HwpxToken::Word(w)) if w.eq_ignore_ascii_case("to") => {
                    self.next();
                    is_limits = true;
                    sup = Some(self.parse_atom(depth + 1).0);
                }
                _ => break,
            }
        }

        match (sub, sup, is_limits) {
            (None, None, _) => base,
            (Some(s), None, true) => format!("<munder>{base}{s}</munder>"),
            (None, Some(p), true) => format!("<mover>{base}{p}</mover>"),
            (Some(s), Some(p), true) => format!("<munderover>{base}{s}{p}</munderover>"),
            (Some(s), None, false) => format!("<msub>{base}{s}</msub>"),
            (None, Some(p), false) => format!("<msup>{base}{p}</msup>"),
            (Some(s), Some(p), false) => format!("<msubsup>{base}{s}{p}</msubsup>"),
        }
    }

    fn parse_atom(&mut self, depth: usize) -> (String, bool) {
        if depth > MAX_DEPTH {
            let _ = self.next();
            return (String::new(), false);
        }
        let Some(tok) = self.next().cloned() else {
            return (String::new(), false);
        };
        match tok {
            HwpxToken::OpenBrace => {
                let inner = self.parse_list(depth + 1, false);
                if self.peek() == Some(&HwpxToken::CloseBrace) {
                    self.next();
                }
                (mrow_if_needed(inner), false)
            }
            HwpxToken::CloseBrace => (String::new(), false),
            HwpxToken::Number(n) => (tag("mn", &n), false),
            HwpxToken::Quoted(s) => (tag("mtext", &s), false),
            HwpxToken::Tilde => ("<mspace width=\"0.5em\"/>".to_owned(), false),
            HwpxToken::Backtick => ("<mspace width=\"0.2em\"/>".to_owned(), false),
            HwpxToken::Hash => ("<mspace width=\"1em\"/>".to_owned(), false),
            HwpxToken::Ampersand => (tag("mo", "&"), false),
            HwpxToken::Symbol('-') => (tag("mo", "−"), false),
            HwpxToken::Symbol(c) => (tag("mo", &c.to_string()), false),
            HwpxToken::Caret | HwpxToken::Underscore => (String::new(), false),
            HwpxToken::Word(w) => self.parse_word(&w, depth),
        }
    }

    fn parse_delim(&mut self) -> String {
        match self.next() {
            Some(HwpxToken::Word(w)) if w.eq_ignore_ascii_case("none") => String::new(),
            Some(HwpxToken::Symbol(c)) => c.to_string(),
            Some(HwpxToken::OpenBrace) => "{".to_owned(),
            Some(HwpxToken::CloseBrace) => "}".to_owned(),
            Some(HwpxToken::Word(w)) => match w.to_ascii_lowercase().as_str() {
                "lbrace" => "{".to_owned(),
                "rbrace" => "}".to_owned(),
                "langle" => "⟨".to_owned(),
                "rangle" => "⟩".to_owned(),
                "vert" | "bar" => "|".to_owned(),
                _ => w.clone(),
            },
            _ => String::new(),
        }
    }

    fn parse_word(&mut self, word: &str, depth: usize) -> (String, bool) {
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "sqrt" => {
                let rad = self.parse_atom(depth + 1).0;
                if self.peek_word_eq("of") {
                    self.next();
                    let body = self.parse_atom(depth + 1).0;
                    (format!("<mroot>{body}{rad}</mroot>"), false)
                } else {
                    (format!("<msqrt>{rad}</msqrt>"), false)
                }
            }
            "root" => {
                let idx = self.parse_atom(depth + 1).0;
                if self.peek_word_eq("of") {
                    self.next();
                }
                let body = self.parse_atom(depth + 1).0;
                (format!("<mroot>{body}{idx}</mroot>"), false)
            }
            "left" => {
                let open = self.parse_delim();
                let inner = self.parse_list(depth + 1, false);
                let close = if self.peek_word_eq("right") {
                    self.next();
                    self.parse_delim()
                } else {
                    String::new()
                };
                let mut out = String::from("<mrow>");
                if !open.is_empty() {
                    let _ = write!(out, "<mo stretchy=\"true\">{}</mo>", escape_text(&open));
                }
                out.push_str(&inner);
                if !close.is_empty() {
                    let _ = write!(out, "<mo stretchy=\"true\">{}</mo>", escape_text(&close));
                }
                out.push_str("</mrow>");
                (out, false)
            }
            "matrix" | "pmatrix" | "bmatrix" | "dmatrix" | "cases" | "eqalign" | "pile" => {
                (self.parse_matrix(&lower, depth + 1), false)
            }
            "hat" | "check" | "tilde" | "acute" | "grave" | "dot" | "ddot" | "bar" | "vec"
            | "dyad" => {
                let base = self.parse_atom(depth + 1).0;
                let mark = match lower.as_str() {
                    "hat" => "^",
                    "check" => "ˇ",
                    "tilde" => "~",
                    "acute" => "´",
                    "grave" => "`",
                    "dot" => "˙",
                    "ddot" => "¨",
                    "bar" => "¯",
                    "vec" => "→",
                    _ => "↔",
                };
                (
                    format!("<mover accent=\"true\">{base}<mo>{mark}</mo></mover>"),
                    false,
                )
            }
            "under" => {
                let base = self.parse_atom(depth + 1).0;
                (
                    format!("<munder accentunder=\"true\">{base}<mo>_</mo></munder>"),
                    false,
                )
            }
            "rm" | "it" | "bold" => {
                let variant = match lower.as_str() {
                    "rm" => "normal",
                    "bold" => "bold",
                    _ => "italic",
                };
                let arg = self.parse_atom(depth + 1).0;
                (
                    format!("<mstyle mathvariant=\"{variant}\">{arg}</mstyle>"),
                    false,
                )
            }
            "sum" => (tag("mo", "∑"), true),
            "prod" => (tag("mo", "∏"), true),
            "int" => (tag("mo", "∫"), false),
            "oint" => (tag("mo", "∮"), false),
            "union" => (tag("mo", "⋃"), true),
            "inter" => (tag("mo", "⋂"), true),
            "inf" | "infinity" => (tag("mi", "∞"), false),
            "times" => (tag("mo", "×"), false),
            "cdot" => (tag("mo", "·"), false),
            "pm" | "plusminus" => (tag("mo", "±"), false),
            "mp" | "minusplus" => (tag("mo", "∓"), false),
            "le" | "leq" => (tag("mo", "≤"), false),
            "ge" | "geq" => (tag("mo", "≥"), false),
            "ne" | "neq" => (tag("mo", "≠"), false),
            "approx" => (tag("mo", "≈"), false),
            "equiv" => (tag("mo", "≡"), false),
            "rarrow" => (tag("mo", "→"), false),
            "larrow" => (tag("mo", "←"), false),
            "lrarrow" => (tag("mo", "↔"), false),
            "darrow" => (tag("mo", "↓"), false),
            "uarrow" => (tag("mo", "↑"), false),
            _ => {
                if let Some(op) = tex_named_operator(&lower) {
                    let is_lim = matches!(lower.as_str(), "lim" | "max" | "min" | "sup" | "inf");
                    return (format!("<mi mathvariant=\"normal\">{op}</mi>"), is_lim);
                }
                if let Some(greek) = tex_greek(word).or_else(|| tex_greek(&lower)) {
                    return (tag("mi", greek), false);
                }
                if let Some(sym) = tex_symbol(&lower) {
                    return (tag("mo", sym), false);
                }
                (tag("mi", word), false)
            }
        }
    }

    fn parse_matrix(&mut self, kind: &str, depth: usize) -> String {
        if self.peek() != Some(&HwpxToken::OpenBrace) {
            return String::new();
        }
        self.next();
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut row: Vec<String> = Vec::new();
        while let Some(tok) = self.peek() {
            if *tok == HwpxToken::CloseBrace {
                self.next();
                break;
            }
            let cell = self.parse_list(depth + 1, true);
            row.push(cell);
            match self.peek() {
                Some(HwpxToken::Ampersand) => {
                    self.next();
                }
                Some(HwpxToken::Hash) => {
                    self.next();
                    rows.push(std::mem::take(&mut row));
                }
                Some(HwpxToken::CloseBrace) => {
                    self.next();
                    break;
                }
                _ => break,
            }
        }
        if !row.is_empty() {
            rows.push(row);
        }
        let mut table = String::from("<mtable>");
        for cells in rows {
            table.push_str("<mtr>");
            for cell in cells {
                let _ = write!(table, "<mtd>{cell}</mtd>");
            }
            table.push_str("</mtr>");
        }
        table.push_str("</mtable>");
        let (open, close) = match kind {
            "pmatrix" => ("(", ")"),
            "bmatrix" => ("[", "]"),
            "dmatrix" => ("|", "|"),
            "cases" => ("{", ""),
            _ => ("", ""),
        };
        if open.is_empty() && close.is_empty() {
            return table;
        }
        let mut out = String::from("<mrow>");
        if !open.is_empty() {
            let _ = write!(out, "<mo stretchy=\"true\">{open}</mo>");
        }
        out.push_str(&table);
        if !close.is_empty() {
            let _ = write!(out, "<mo stretchy=\"true\">{close}</mo>");
        }
        out.push_str("</mrow>");
        out
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::xml::Document;

    use super::*;

    fn assert_valid_mathml(xml: &str) {
        let doc = Document::parse(xml.as_bytes()).expect("well-formed MathML");
        assert_eq!(doc.root().map(Node::local_name), Some("math"));
    }

    #[test]
    fn tex_converts_fractions_roots_sums_and_matrices() {
        let quad = tex_to_mathml(r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}", true);
        assert_valid_mathml(&quad);
        assert!(quad.contains("<mfrac>"), "{quad}");
        assert!(quad.contains("<msqrt>"), "{quad}");
        assert!(quad.contains("±"), "{quad}");

        let sum = tex_to_mathml(r"\sum_{i=1}^{n} \alpha_i", false);
        assert_valid_mathml(&sum);
        assert!(sum.contains("<munderover>"), "{sum}");
        assert!(sum.contains("α"), "{sum}");

        let mat = tex_to_mathml(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}", true);
        assert_valid_mathml(&mat);
        assert!(mat.contains("<mtable>"), "{mat}");
        assert!(mat.contains("<mo stretchy=\"true\">(</mo>"), "{mat}");
    }

    #[test]
    fn omml_converts_fractions_radicals_and_scripts() {
        let omml = br#"<m:oMath xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
            <m:f><m:num><m:sSup><m:e><m:r><m:t>x</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup></m:num>
            <m:den><m:rad><m:radPr><m:degHide m:val="1"/></m:radPr><m:e><m:r><m:t>y</m:t></m:r></m:e></m:rad></m:den></m:f>
        </m:oMath>"#;
        let doc = Document::parse(omml).expect("valid XML");
        let mathml = omml_to_mathml(doc.root().expect("root"), false);
        assert_valid_mathml(&mathml);
        assert!(mathml.contains("<mfrac>"), "{mathml}");
        assert!(mathml.contains("<msup>"), "{mathml}");
        assert!(mathml.contains("<msqrt>"), "{mathml}");
    }

    #[test]
    fn hwpx_equation_script_converts_to_mathml() {
        let eq = hwpx_eq_to_mathml(
            "sum from {i=1} to n { 1 over { i^2 } } = { pi^2 } over 6",
            true,
        );
        assert_valid_mathml(&eq);
        assert!(eq.contains("<munderover>"), "{eq}");
        assert!(eq.contains("<mfrac>"), "{eq}");
        assert!(eq.contains("π"), "{eq}");
    }

    #[test]
    fn deeply_nested_formulas_stay_bounded() {
        let deep = format!("{}{}", "{".repeat(200), "x".to_owned() + &"}".repeat(200));
        let mathml = tex_to_mathml(&deep, false);
        assert_valid_mathml(&mathml);
    }
}
