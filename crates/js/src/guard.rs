//! Rewrites a script so that every loop, call, and growing operation is counted.
//!
//! The engine offers no step or memory accounting that covers a whole script, and its parser is
//! recursive. This module therefore parses the source first, with a bound on nesting, and inserts
//! calls to checked helpers, which `helpers.rs` describes. Line numbers stay correct, unless the
//! target of a `+=` spans several lines.

use crate::regex::Program;

/// Allocation units, of 16 bytes each, charged for one evaluation of a construct.
mod cost {
    pub(super) const OBJECT: usize = 4;
    pub(super) const FUNCTION: usize = 12;
    pub(super) const CLASS: usize = 32;
    pub(super) const NEW: usize = 8;
    pub(super) const REGEX: usize = 32;
}

/// Nesting units for a construct that costs the engine's parser many stack frames.
const DEEP: usize = 4;

/// Why a script was refused, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GuardError {
    pub(crate) message: String,
    /// Byte offset in the source.
    pub(crate) offset: usize,
}

/// Rewrites `source`, naming the helpers `prefix` plus one letter.
///
/// `max_depth` bounds the nesting. An expression nested in brackets counts as four levels, because
/// the engine's parser needs about that much more stack for it than for a nested statement.
pub(crate) fn rewrite(source: &str, prefix: &str, max_depth: usize) -> Result<String, GuardError> {
    let mut parser = Parser {
        source,
        prefix,
        max_depth,
        position: 0,
        token: Token::default(),
        previous_end: 0,
        depth: 0,
        units: 0,
        spreads: 0,
        edits: Vec::new(),
    };
    parser.advance()?;
    parser.function_body(End::Source, 0)?;
    Ok(parser.apply())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TokenKind {
    #[default]
    End,
    Name,
    Private,
    Number,
    String,
    /// The opening back quote of a template.
    Template,
    Punctuator,
}

#[derive(Clone, Copy, Debug, Default)]
struct Token<'s> {
    kind: TokenKind,
    text: &'s str,
    start: usize,
    end: usize,
    after_newline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// Closing text belongs to the token before it; inner constructs close first.
    Close,
    /// Opening text belongs to the token after it; outer constructs are recorded last.
    Open,
    /// Replaces the source up to this offset.
    Replace(usize),
}

#[derive(Debug)]
struct Edit {
    offset: usize,
    place: Place,
    text: String,
}

/// What an expression can still become.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Other,
    /// A plain name.
    Name,
    /// `a.b`, `a[0]`, `this.b[i]`: cheap and safe to repeat.
    SimpleMember,
    /// Any other member; carries what is needed to split it.
    Member(Last),
    PrivateMember,
    SuperMember,
    /// An array or object literal, which may be a pattern.
    Literal,
    /// A string literal standing alone.
    Text,
    /// An arrow function, after which no operator may follow.
    Arrow,
}

/// The last part of a member expression, as byte offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
    Dot { dot: usize, name: usize, end: usize },
    Index { open: usize, close: usize },
}

#[derive(Clone, Copy, Debug)]
struct Expr {
    kind: Kind,
    height: usize,
}

impl Expr {
    const LEAF: Self = Self {
        kind: Kind::Other,
        height: 1,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Source,
    Brace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum In {
    Allowed,
    /// In the head of a `for`, where `in` separates the parts.
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Members {
    Object,
    Class,
}

type Parsed<T> = Result<T, GuardError>;

struct Parser<'s> {
    source: &'s str,
    prefix: &'s str,
    max_depth: usize,
    position: usize,
    token: Token<'s>,
    previous_end: usize,
    depth: usize,
    /// Allocation units of the function or loop being read.
    units: usize,
    /// How many `...` were seen in literals, to refuse them in patterns.
    spreads: usize,
    edits: Vec<Edit>,
}

/// Longest first, so that the first match is the right one.
const PUNCTUATORS: &[&str] = &[
    ">>>=", "...", "===", "!==", "**=", "<<=", ">>=", ">>>", "&&=", "||=", "??=", "=>", "==", "!=",
    "<=", ">=", "&&", "||", "??", "?.", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
    "<<", ">>", "**", "{", "}", "(", ")", "[", "]", ";", ",", "<", ">", "+", "-", "*", "/", "%",
    "&", "|", "^", "!", "~", "?", ":", "=", ".", "@",
];

const RESERVED: &[&str] = &[
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "let",
    "new",
    "null",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
];

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '$' || c == '_'
}

fn is_name_part(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '$' | '_' | '\u{200C}' | '\u{200D}')
        // Combining marks are legal inside names. The engine checks the exact set.
        || (!c.is_ascii() && !c.is_whitespace() && !c.is_control() && c != '\u{FEFF}')
}

fn is_line_end(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

impl<'s> Parser<'s> {
    // ----- Reading tokens -----

    fn fail<T>(&self, offset: usize, message: impl Into<String>) -> Parsed<T> {
        Err(GuardError {
            message: message.into(),
            offset,
        })
    }

    fn unexpected<T>(&self) -> Parsed<T> {
        if self.token.kind == TokenKind::End {
            return self.fail(self.token.start, "unexpected end of script");
        }
        self.fail(
            self.token.start,
            format!("unexpected '{}'", self.token.text),
        )
    }

    fn rest(&self) -> &'s str {
        self.source.get(self.position..).unwrap_or_default()
    }

    /// Reads the next token. A `/` is read as an operator; `regex` reads it again if needed.
    fn advance(&mut self) -> Parsed<()> {
        self.previous_end = self.token.end;
        let after_newline = self.skip_blank()?;
        let start = self.position;
        let rest = self.rest();
        let Some(first) = rest.chars().next() else {
            self.token = Token {
                kind: TokenKind::End,
                text: "",
                start,
                end: start,
                after_newline,
            };
            return Ok(());
        };
        let kind = if is_name_start(first) {
            self.position += name_length(rest);
            TokenKind::Name
        } else if first == '#' {
            let length = name_length(&rest[1..]);
            if length == 0 {
                return self.fail(start, "unexpected '#'");
            }
            self.position += 1 + length;
            TokenKind::Private
        } else if first.is_ascii_digit()
            || (first == '.' && rest[1..].starts_with(|c: char| c.is_ascii_digit()))
        {
            self.number()?;
            TokenKind::Number
        } else if matches!(first, '"' | '\'') {
            self.string(first)?;
            TokenKind::String
        } else if first == '`' {
            self.position += 1;
            TokenKind::Template
        } else {
            let line_start = after_newline || self.previous_end == 0;
            if rest.starts_with("<!--") || (line_start && rest.starts_with("-->")) {
                return self.fail(start, "HTML-style comments are not supported");
            }
            let Some(mark) = PUNCTUATORS.iter().find(|mark| rest.starts_with(**mark)) else {
                return self.fail(
                    start,
                    format!("unexpected character '{}'", first.escape_debug()),
                );
            };
            let digit_follows = rest[mark.len()..].starts_with(|c: char| c.is_ascii_digit());
            // `a?.5:b` is a condition, not an optional chain.
            self.position += if *mark == "?." && digit_follows {
                1
            } else {
                mark.len()
            };
            TokenKind::Punctuator
        };
        self.token = Token {
            kind,
            text: self.source.get(start..self.position).unwrap_or_default(),
            start,
            end: self.position,
            after_newline,
        };
        if kind == TokenKind::Name && self.token.text.starts_with(self.prefix) {
            return self.fail(start, "this name is reserved");
        }
        if kind == TokenKind::Name && self.rest().starts_with('\\') {
            return self.fail(self.position, "escapes in names are not supported");
        }
        Ok(())
    }

    /// Skips spaces and comments, and tells whether a line ended.
    fn skip_blank(&mut self) -> Parsed<bool> {
        let mut newline = false;
        loop {
            let rest = self.rest();
            let Some(c) = rest.chars().next() else {
                return Ok(newline);
            };
            if c.is_whitespace() || matches!(c, '\u{FEFF}' | '\u{2028}' | '\u{2029}') {
                newline |= is_line_end(c);
                self.position += c.len_utf8();
            } else if rest.starts_with("//") {
                self.position += rest.find(is_line_end).unwrap_or(rest.len());
            } else if let Some(comment) = rest.strip_prefix("/*") {
                let Some(length) = comment.find("*/") else {
                    return self.fail(self.position, "unfinished comment");
                };
                newline |= comment[..length].contains(is_line_end);
                self.position += length + 4;
            } else {
                return Ok(newline);
            }
        }
    }

    fn number(&mut self) -> Parsed<()> {
        let start = self.position;
        let bytes = self.rest().as_bytes();
        let digits = |mut at: usize| {
            while bytes
                .get(at)
                .is_some_and(|b| b.is_ascii_digit() || *b == b'_')
            {
                at += 1;
            }
            at
        };
        let based = bytes.first() == Some(&b'0')
            && matches!(bytes.get(1), Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B'));
        let mut at = if based {
            let mut at = 2;
            while bytes
                .get(at)
                .is_some_and(|b| b.is_ascii_hexdigit() || *b == b'_')
            {
                at += 1;
            }
            at
        } else {
            let mut at = digits(0);
            if bytes.get(at) == Some(&b'.') {
                at = digits(at + 1);
            }
            if matches!(bytes.get(at), Some(b'e' | b'E')) {
                let sign = usize::from(matches!(bytes.get(at + 1), Some(b'+' | b'-')));
                at = digits(at + 1 + sign);
            }
            at
        };
        if bytes.get(at) == Some(&b'n') {
            return self.fail(start, "big integers are not supported");
        }
        at = at.min(bytes.len());
        self.position += at;
        if self
            .rest()
            .starts_with(|c: char| is_name_part(c) || c == '\\')
        {
            return self.fail(start, "invalid number");
        }
        Ok(())
    }

    fn string(&mut self, quote: char) -> Parsed<()> {
        let start = self.position;
        let mut chars = self.rest().char_indices().skip(1);
        while let Some((at, c)) = chars.next() {
            if c == quote {
                self.position += at + 1;
                return Ok(());
            }
            match c {
                '\\' => {
                    if let Some((_, '\r')) = chars.next()
                        && self
                            .source
                            .get(start + at + 2..)
                            .is_some_and(|r| r.starts_with('\n'))
                    {
                        chars.next();
                    }
                }
                '\n' | '\r' => break,
                _ => {}
            }
        }
        self.fail(start, "unfinished string")
    }

    fn is(&self, text: &str) -> bool {
        self.token.text == text
            && matches!(self.token.kind, TokenKind::Punctuator | TokenKind::Name)
    }

    fn take(&mut self, text: &str) -> Parsed<bool> {
        let found = self.is(text);
        if found {
            self.advance()?;
        }
        Ok(found)
    }

    fn expect(&mut self, text: &str) -> Parsed<()> {
        if self.take(text)? {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    /// What follows the current token, without reading it.
    fn peek(&self) -> &'s str {
        let mut ahead = Parser {
            edits: Vec::new(),
            ..*self
        };
        // A mistake ahead is reported when the token is really read.
        if ahead.advance().is_err() {
            ""
        } else {
            ahead.token.text
        }
    }

    // ----- Recording changes -----

    fn close(&mut self, text: impl Into<String>) {
        let offset = self.previous_end;
        self.edits.push(Edit {
            offset,
            place: Place::Close,
            text: text.into(),
        });
    }

    /// Opens a helper call before `offset`. The space keeps it apart from a keyword.
    fn open(&mut self, offset: usize, before: &str, helper: char, after: &str) {
        let text = format!(" {before}{}{helper}{after}", self.prefix);
        self.edits.push(Edit {
            offset,
            place: Place::Open,
            text,
        });
    }

    fn replace(&mut self, start: usize, end: usize, text: impl Into<String>) {
        self.edits.push(Edit {
            offset: start,
            place: Place::Replace(end),
            text: text.into(),
        });
    }

    /// Wraps the source from `start` to the last token read in a helper call.
    fn wrap(&mut self, start: usize, helper: char) {
        self.open(start, "", helper, "(");
        self.close(")");
    }

    fn apply(self) -> String {
        let mut edits: Vec<(usize, Edit)> = self.edits.into_iter().enumerate().collect();
        edits.sort_by_key(|(order, edit)| {
            let rank = match edit.place {
                Place::Close => (0, *order),
                Place::Open => (1, usize::MAX - order),
                Place::Replace(_) => (2, *order),
            };
            (edit.offset, rank)
        });
        let added: usize = edits.iter().map(|(_, edit)| edit.text.len()).sum();
        let mut out = String::with_capacity(self.source.len() + added);
        let mut done = 0;
        for (_, edit) in edits {
            out.push_str(self.source.get(done..edit.offset).unwrap_or_default());
            out.push_str(&edit.text);
            done = match edit.place {
                Place::Replace(end) => end,
                Place::Close | Place::Open => edit.offset,
            };
        }
        out.push_str(self.source.get(done..).unwrap_or_default());
        out
    }

    // ----- Bounding depth -----

    /// Runs `read` some levels deeper.
    fn nested<T>(&mut self, levels: usize, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        if self.depth + levels > self.max_depth {
            return self.fail(self.token.start, "script is nested too deeply");
        }
        self.depth += levels;
        let result = read(self);
        self.depth -= levels;
        result
    }

    /// The height of a node above parts of the given height. Long operator chains nest in the
    /// engine's tree although they are not nested in the source.
    fn above(&self, height: usize) -> Parsed<usize> {
        if height >= self.max_depth.saturating_mul(2) {
            return self.fail(self.token.start, "expression is too long");
        }
        Ok(height + 1)
    }

    /// Reads a part whose allocations are charged by its own counter, not by the enclosing one.
    fn region<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<(T, usize)> {
        let outer = std::mem::take(&mut self.units);
        let result = read(self)?;
        Ok((result, std::mem::replace(&mut self.units, outer)))
    }

    // ----- Statements -----

    /// Reads statements up to `end` and inserts the counter after the directives. `defaults` are
    /// the units of the parameters, which are evaluated with each call.
    fn function_body(&mut self, end: End, defaults: usize) -> Parsed<usize> {
        let mut counter_at = self.token.start;
        let mut separator = "";
        let mut in_directives = true;
        let (height, units) = self.region(|p| {
            let mut height = 0;
            while !p.at(end) {
                let is_text = p.token.kind == TokenKind::String;
                let (h, kind) = p.statement()?;
                height = height.max(h);
                in_directives &= is_text && kind == Kind::Text;
                if in_directives {
                    counter_at = p.previous_end;
                    let ended = p.source.get(..counter_at).is_some_and(|s| s.ends_with(';'));
                    separator = if ended { "" } else { ";" };
                }
            }
            Ok(height)
        })?;
        self.open(
            counter_at,
            separator,
            'T',
            &format!("({});", units + defaults),
        );
        self.above(height)
    }

    fn at(&self, end: End) -> bool {
        match end {
            End::Source => self.token.kind == TokenKind::End,
            End::Brace => self.is("}"),
        }
    }

    fn semicolon(&mut self) -> Parsed<()> {
        if self.is(";") {
            return self.advance();
        }
        if self.is("}") || self.token.kind == TokenKind::End || self.token.after_newline {
            return Ok(());
        }
        self.unexpected()
    }

    /// Reads one statement and returns its height, and the kind of an expression statement.
    fn statement(&mut self) -> Parsed<(usize, Kind)> {
        self.nested(2, |p| {
            if p.token.kind == TokenKind::Name {
                if let Some(height) = p.keyword_statement()? {
                    return Ok((p.above(height)?, Kind::Other));
                }
            } else if p.is("{") {
                let height = p.block()?;
                return Ok((p.above(height)?, Kind::Other));
            } else if p.take(";")? {
                return Ok((1, Kind::Other));
            }
            let expression = p.expression(In::Allowed)?;
            p.semicolon()?;
            Ok((p.above(expression.height)?, expression.kind))
        })
    }

    fn block(&mut self) -> Parsed<usize> {
        self.expect("{")?;
        let mut height = 0;
        while !self.is("}") {
            height = height.max(self.statement()?.0);
        }
        self.advance()?;
        Ok(height)
    }

    /// Reads a statement that starts with a keyword or a label, or returns `None`.
    fn keyword_statement(&mut self) -> Parsed<Option<usize>> {
        let height = match self.token.text {
            "var" | "let" | "const" => {
                let height = self.declaration(In::Allowed)?;
                self.semicolon()?;
                height
            }
            "function" => self.function()?,
            "class" => self.class()?,
            "if" => {
                self.advance()?;
                let mut height = self.condition()?;
                height = height.max(self.statement()?.0);
                if self.take("else")? {
                    height = height.max(self.statement()?.0);
                }
                height
            }
            "for" => self.for_loop()?,
            "while" => {
                self.advance()?;
                self.loop_with(Self::condition)?
            }
            "do" => {
                self.advance()?;
                let start = self.token.start;
                let (height, units) = self.region(|p| {
                    let body = p.statement()?.0;
                    p.close("}");
                    p.expect("while")?;
                    Ok(body.max(p.condition()?))
                })?;
                self.open(start, "{", 'T', &format!("({units});"));
                self.take(";")?;
                height
            }
            "return" | "throw" => {
                let is_throw = self.is("throw");
                self.advance()?;
                let bare = self.is(";")
                    || self.is("}")
                    || self.token.kind == TokenKind::End
                    || self.token.after_newline;
                if bare && is_throw {
                    return self.unexpected();
                }
                let height = if bare {
                    0
                } else {
                    self.expression(In::Allowed)?.height
                };
                self.semicolon()?;
                height
            }
            "break" | "continue" => {
                self.advance()?;
                if self.token.kind == TokenKind::Name
                    && !self.token.after_newline
                    && !RESERVED.contains(&self.token.text)
                {
                    self.advance()?;
                }
                self.semicolon()?;
                0
            }
            "debugger" => {
                self.advance()?;
                self.semicolon()?;
                0
            }
            "try" => self.try_statement()?,
            "switch" => self.switch()?,
            "with" => {
                // An object could give its own meaning to the names of the helpers.
                return self.fail(self.token.start, "the 'with' statement is not supported");
            }
            "import" | "export" => {
                return self.fail(self.token.start, "modules are not supported");
            }
            "async" if self.peek() == "function" => return self.refuse_async(),
            name if !RESERVED.contains(&name) && self.peek() == ":" => {
                self.advance()?;
                self.advance()?;
                self.statement()?.0
            }
            _ => return Ok(None),
        };
        Ok(Some(height))
    }

    fn refuse_async<T>(&self) -> Parsed<T> {
        self.fail(self.token.start, "asynchronous functions are not supported")
    }

    fn condition(&mut self) -> Parsed<usize> {
        self.expect("(")?;
        let height = self.nested(DEEP, |p| p.expression(In::Allowed))?.height;
        self.expect(")")?;
        Ok(height)
    }

    /// Reads a loop head and its body, and counts one step for each turn.
    fn loop_with(&mut self, head: impl FnOnce(&mut Self) -> Parsed<usize>) -> Parsed<usize> {
        let mut start = 0;
        let (height, units) = self.region(|p| {
            let head = head(p)?;
            start = p.token.start;
            Ok(head.max(p.statement()?.0))
        })?;
        self.open(start, "{", 'T', &format!("({units});"));
        self.close("}");
        self.above(height)
    }

    fn for_loop(&mut self) -> Parsed<usize> {
        self.advance()?;
        if self.is("await") {
            return self.refuse_async();
        }
        self.loop_with(|p| {
            p.expect("(")?;
            let height = p.nested(DEEP, Self::for_head)?;
            p.expect(")")?;
            Ok(height)
        })
    }

    fn for_head(&mut self) -> Parsed<usize> {
        let mut height = 0;
        if !self.is(";") {
            if matches!(self.token.text, "var" | "let" | "const") {
                height = self.declaration(In::Refused)?;
            } else {
                let spreads = self.spreads;
                let start = self.token.start;
                let first = self.expression(In::Refused)?;
                height = first.height;
                if self.is("of") || self.is("in") {
                    self.check_target(first.kind, spreads, start)?;
                }
            }
            if self.take("of")? {
                return Ok(height.max(self.assignment(In::Allowed)?.height));
            }
            if self.take("in")? {
                let start = self.token.start;
                let object = self.expression(In::Allowed)?;
                self.open(start, "", 'N', "((");
                self.close("))");
                return Ok(height.max(object.height));
            }
        }
        self.expect(";")?;
        if !self.is(";") {
            height = height.max(self.expression(In::Allowed)?.height);
        }
        self.expect(";")?;
        if !self.is(")") {
            height = height.max(self.expression(In::Allowed)?.height);
        }
        Ok(height)
    }

    fn try_statement(&mut self) -> Parsed<usize> {
        self.advance()?;
        let mut height = self.block()?;
        if self.take("catch")? {
            if self.take("(")? {
                height = height.max(self.binding()?);
                self.expect(")")?;
            }
            height = height.max(self.block()?);
        }
        if self.take("finally")? {
            height = height.max(self.block()?);
        }
        Ok(height)
    }

    fn switch(&mut self) -> Parsed<usize> {
        self.advance()?;
        let mut height = self.condition()?;
        self.expect("{")?;
        while !self.take("}")? {
            if self.take("case")? {
                height = height.max(self.expression(In::Allowed)?.height);
                self.expect(":")?;
            } else if self.take("default")? {
                self.expect(":")?;
            } else {
                height = height.max(self.statement()?.0);
            }
        }
        Ok(height)
    }

    /// Reads `var`, `let`, or `const` and its bindings, without the semicolon.
    fn declaration(&mut self, r#in: In) -> Parsed<usize> {
        self.advance()?;
        let mut height = 0;
        loop {
            height = height.max(self.binding()?);
            if self.take("=")? {
                height = height.max(self.assignment(r#in)?.height);
            }
            if !self.take(",")? {
                return self.above(height);
            }
        }
    }

    /// Reads a name or a pattern that declares names.
    fn binding(&mut self) -> Parsed<usize> {
        if self.token.kind == TokenKind::Name {
            self.name()?;
            return Ok(1);
        }
        self.nested(DEEP, |p| {
            let mut height = 0;
            if p.take("[")? {
                while !p.take("]")? {
                    if p.take(",")? {
                        continue;
                    }
                    p.refuse_rest()?;
                    height = height.max(p.binding_with_default()?);
                    if !p.is("]") {
                        p.expect(",")?;
                    }
                }
            } else {
                p.expect("{")?;
                while !p.take("}")? {
                    p.refuse_rest()?;
                    if p.token.kind == TokenKind::Name && p.peek() != ":" {
                        height = height.max(p.binding_with_default()?);
                    } else {
                        height = height.max(p.property_name(Members::Object)?.height);
                        p.expect(":")?;
                        height = height.max(p.binding_with_default()?);
                    }
                    if !p.is("}") {
                        p.expect(",")?;
                    }
                }
            }
            p.above(height)
        })
    }

    fn binding_with_default(&mut self) -> Parsed<usize> {
        let height = self.binding()?;
        if self.take("=")? {
            return Ok(height.max(self.assignment(In::Allowed)?.height));
        }
        Ok(height)
    }

    /// A rest element runs an iterator inside the engine, where nothing is counted.
    fn refuse_rest(&self) -> Parsed<()> {
        if self.is("...") {
            return self.fail(
                self.token.start,
                "rest elements in patterns are not supported",
            );
        }
        Ok(())
    }

    fn name(&mut self) -> Parsed<()> {
        if self.token.kind != TokenKind::Name || RESERVED.contains(&self.token.text) {
            return self.unexpected();
        }
        if self.is("yield") {
            return self.fail(self.token.start, "generators are not supported");
        }
        self.advance()
    }

    // ----- Functions and classes -----

    /// Reads `function name(parameters) { body }`.
    fn function(&mut self) -> Parsed<usize> {
        self.advance()?;
        if self.is("*") {
            return self.fail(self.token.start, "generators are not supported");
        }
        if !self.is("(") {
            self.name()?;
        }
        self.method()
    }

    /// Reads parameters and a body.
    fn method(&mut self) -> Parsed<usize> {
        self.units += cost::FUNCTION;
        self.nested(DEEP, |p| {
            let (height, defaults) = p.region(|p| {
                let mut height = 0;
                p.expect("(")?;
                while !p.take(")")? {
                    if p.take("...")? {
                        height = height.max(p.binding()?);
                    } else {
                        height = height.max(p.binding_with_default()?);
                    }
                    if !p.is(")") {
                        p.expect(",")?;
                    }
                }
                Ok(height)
            })?;
            Ok(height.max(p.braced_body(defaults)?))
        })
    }

    fn braced_body(&mut self, defaults: usize) -> Parsed<usize> {
        self.expect("{")?;
        let height = self.function_body(End::Brace, defaults)?;
        self.expect("}")?;
        Ok(height)
    }

    /// Reads what follows `=>`.
    fn arrow_body(&mut self, defaults: usize) -> Parsed<usize> {
        self.units += cost::FUNCTION;
        self.nested(DEEP, |p| {
            if p.is("{") {
                return p.braced_body(defaults);
            }
            let height = p.counted_expression(defaults)?;
            p.above(height)
        })
    }

    /// Reads an expression that runs on its own, and counts it: `(T(units),expression)`.
    fn counted_expression(&mut self, defaults: usize) -> Parsed<usize> {
        let start = self.token.start;
        let (expression, units) = self.region(|p| p.assignment(In::Allowed))?;
        self.open(start, "(", 'T', &format!("({}),", units + defaults));
        self.close(")");
        Ok(expression.height)
    }

    fn class(&mut self) -> Parsed<usize> {
        self.advance()?;
        self.units += cost::CLASS;
        if !self.is("{") && !self.is("extends") {
            self.name()?;
        }
        self.nested(DEEP, |p| {
            let mut height = 0;
            if p.take("extends")? {
                let start = p.token.start;
                height = p.left_hand_side()?.height;
                p.wrap(start, 'V');
            }
            p.expect("{")?;
            while !p.take("}")? {
                if !p.take(";")? {
                    height = height.max(p.class_member()?);
                }
            }
            p.above(height)
        })
    }

    fn class_member(&mut self) -> Parsed<usize> {
        if self.is("static") {
            match self.peek() {
                "{" => {
                    self.advance()?;
                    return self.nested(DEEP, |p| p.braced_body(0));
                }
                "(" | "=" | ";" | "}" => {}
                _ => self.advance()?,
            }
        }
        let mut height = self.member_head(Members::Class)?;
        if self.is("(") {
            return Ok(height.max(self.method()?));
        }
        if self.take("=")? {
            height = height.max(self.nested(DEEP, |p| p.counted_expression(0))?);
        }
        self.semicolon()?;
        Ok(height)
    }

    /// Reads the name of a method, accessor, or property, with a leading `get` or `set`.
    fn member_head(&mut self, members: Members) -> Parsed<usize> {
        if self.is("*") {
            return self.fail(self.token.start, "generators are not supported");
        }
        if matches!(self.token.text, "get" | "set" | "async")
            && self.token.kind == TokenKind::Name
            && !matches!(self.peek(), "(" | "=" | ";" | "}" | "," | ":" | "")
        {
            if self.is("async") {
                return self.refuse_async();
            }
            self.advance()?;
        }
        Ok(self.property_name(members)?.height)
    }

    fn property_name(&mut self, members: Members) -> Parsed<Expr> {
        match self.token.kind {
            TokenKind::Name | TokenKind::Number | TokenKind::String => self.advance()?,
            TokenKind::Private if members == Members::Class => self.advance()?,
            _ => {
                self.expect("[")?;
                let start = self.token.start;
                let key = self.nested(DEEP, |p| p.assignment(In::Allowed))?;
                // An accessor is named after its key, in a string that nothing else counts.
                self.wrap(start, 'K');
                self.expect("]")?;
                return Ok(key);
            }
        }
        Ok(Expr::LEAF)
    }

    // ----- Expressions -----

    fn expression(&mut self, r#in: In) -> Parsed<Expr> {
        let mut first = self.assignment(r#in)?;
        while self.take(",")? {
            let next = self.assignment(r#in)?;
            first = Expr {
                kind: Kind::Other,
                height: self.above(first.height.max(next.height))?,
            };
        }
        Ok(first)
    }

    fn assignment(&mut self, r#in: In) -> Parsed<Expr> {
        self.nested(1, |p| {
            let start = p.token.start;
            let spreads = p.spreads;
            let left = p.conditional(r#in)?;
            if left.kind == Kind::Arrow || p.token.kind != TokenKind::Punctuator {
                return Ok(left);
            }
            match p.token.text {
                "=" => {
                    p.check_target(left.kind, spreads, start)?;
                    if p.ends_index() {
                        p.units += 1;
                    }
                    p.advance()?;
                }
                "+=" => return p.append(left, start, r#in),
                "-=" | "*=" | "/=" | "%=" | "**=" | "<<=" | ">>=" | ">>>=" | "&=" | "|=" | "^="
                | "&&=" | "||=" | "??=" => p.advance()?,
                _ => return Ok(left),
            }
            let right = p.assignment(r#in)?;
            let height = p.above(left.height.max(right.height))?;
            Ok(Expr {
                kind: Kind::Other,
                height,
            })
        })
    }

    /// Whether the last token was a `]`: storing to an index can grow an array.
    fn ends_index(&self) -> bool {
        self.source
            .get(..self.previous_end)
            .is_some_and(|s| s.ends_with(']'))
    }

    fn check_target(&self, kind: Kind, spreads: usize, start: usize) -> Parsed<()> {
        if kind == Kind::Literal && self.spreads != spreads {
            return self.fail(start, "rest elements in patterns are not supported");
        }
        Ok(())
    }

    /// Rewrites `target += value`, which may build an ever longer string.
    fn append(&mut self, target: Expr, start: usize, r#in: In) -> Parsed<Expr> {
        let operator = self.token;
        match target.kind {
            Kind::Name | Kind::SimpleMember => {
                let text = self
                    .source
                    .get(start..self.previous_end)
                    .unwrap_or_default();
                let call = format!("= {}A({text},", self.prefix);
                self.replace(operator.start, operator.end, call);
                if self.ends_index() {
                    self.units += 1;
                }
            }
            Kind::Member(last) => {
                self.units += 1;
                match last {
                    Last::Dot { dot, name, end } => {
                        let key = self.source.get(name..end).unwrap_or_default();
                        let key = format!("\"{key}\")");
                        self.replace(dot, dot + 1, ",");
                        self.replace(name, end, key);
                    }
                    Last::Index { open, close } => {
                        self.replace(open, open + 1, ",(");
                        self.replace(close, close + 1, "))");
                    }
                }
                let read = format!("({}R(", self.prefix);
                self.open(start, "", 'W', &read);
                self.replace(operator.start, operator.end, ",");
            }
            _ => return self.fail(operator.start, "this target of '+=' is not supported"),
        }
        self.advance()?;
        let value = self.assignment(r#in)?;
        self.close(")");
        let height = self.above(target.height.max(value.height))?;
        Ok(Expr {
            kind: Kind::Other,
            height,
        })
    }

    fn conditional(&mut self, r#in: In) -> Parsed<Expr> {
        let test = self.binary(0, r#in)?;
        if test.kind == Kind::Arrow || !self.take("?")? {
            return Ok(test);
        }
        let yes = self.assignment(In::Allowed)?;
        self.expect(":")?;
        let no = self.assignment(r#in)?;
        let height = self.above(test.height.max(yes.height).max(no.height))?;
        Ok(Expr {
            kind: Kind::Other,
            height,
        })
    }

    fn precedence(&self, r#in: In) -> Option<u8> {
        if !matches!(self.token.kind, TokenKind::Punctuator | TokenKind::Name) {
            return None;
        }
        Some(match self.token.text {
            "??" => 1,
            "||" => 2,
            "&&" => 3,
            "|" => 4,
            "^" => 5,
            "&" => 6,
            "==" | "!=" | "===" | "!==" => 7,
            "<" | ">" | "<=" | ">=" | "instanceof" => 8,
            "in" if r#in == In::Allowed => 8,
            "<<" | ">>" | ">>>" => 9,
            "+" | "-" => 10,
            "*" | "/" | "%" => 11,
            "**" => 12,
            _ => return None,
        })
    }

    /// Reads binary operators of at least the given precedence. A run of `+` becomes one call.
    fn binary(&mut self, least: u8, r#in: In) -> Parsed<Expr> {
        let start = self.token.start;
        let mut left = self.unary()?;
        if left.kind == Kind::Arrow {
            return Ok(left);
        }
        let mut in_sum = false;
        while let Some(precedence) = self.precedence(r#in).filter(|p| *p >= least) {
            let operator = self.token;
            let is_sum = operator.text == "+";
            if in_sum && !is_sum {
                self.wrap(start, 'A');
            }
            if is_sum {
                self.replace(operator.start, operator.end, ",");
            }
            self.advance()?;
            let right = if operator.text == "**" {
                self.nested(1, |p| p.binary(precedence, r#in))?
            } else {
                self.binary(precedence + 1, r#in)?
            };
            // Further terms of a sum are arguments of the same call.
            let height = if in_sum && is_sum {
                left.height.max(self.above(right.height)?)
            } else {
                self.above(left.height.max(right.height))?
            };
            left = Expr {
                kind: Kind::Other,
                height,
            };
            in_sum = is_sum;
        }
        if in_sum {
            self.wrap(start, 'A');
        }
        Ok(left)
    }

    fn unary(&mut self) -> Parsed<Expr> {
        let is_prefix = match self.token.kind {
            TokenKind::Name => matches!(self.token.text, "delete" | "void" | "typeof"),
            TokenKind::Punctuator => {
                matches!(self.token.text, "+" | "-" | "~" | "!" | "++" | "--")
            }
            _ => false,
        };
        if is_prefix {
            self.advance()?;
            let operand = self.nested(1, Self::unary)?;
            return Ok(Expr {
                kind: Kind::Other,
                height: self.above(operand.height)?,
            });
        }
        let mut operand = self.left_hand_side()?;
        if (self.is("++") || self.is("--"))
            && !self.token.after_newline
            && operand.kind != Kind::Arrow
        {
            self.advance()?;
            operand = Expr {
                kind: Kind::Other,
                height: self.above(operand.height)?,
            };
        }
        Ok(operand)
    }

    /// Reads members, calls, and tagged templates.
    fn left_hand_side(&mut self) -> Parsed<Expr> {
        let is_eval = self.is("eval");
        let mut left = if self.is("new") {
            self.construct()?
        } else {
            self.primary()?
        };
        if left.kind == Kind::Arrow {
            return Ok(left);
        }
        let mut is_first = true;
        loop {
            let next = if self.is("(") {
                Some(self.arguments(is_eval && is_first)?)
            } else if self.is("?.") {
                self.advance()?;
                match self.token.text {
                    "(" => Some(self.arguments(false)?),
                    "[" => Some(self.index()?.1),
                    _ if self.token.kind == TokenKind::Template => {
                        return self.unexpected();
                    }
                    _ => {
                        self.member_name()?;
                        Some(1)
                    }
                }
            } else {
                None
            };
            if let Some(height) = next {
                let height = self.above(left.height.max(height))?;
                left = Expr {
                    kind: Kind::Other,
                    height,
                };
            } else if !self.member(&mut left)? {
                return Ok(left);
            }
            is_first = false;
        }
    }

    /// Reads one `.name`, `[index]`, or template after an expression, if there is one.
    fn member(&mut self, left: &mut Expr) -> Parsed<bool> {
        let is_simple = matches!(left.kind, Kind::Name | Kind::SimpleMember);
        let is_super = left.kind == Kind::SuperMember;
        let mut inner = 1;
        let kind = if self.is(".") {
            let dot = self.token.start;
            self.advance()?;
            let name = self.token;
            self.member_name()?;
            if is_super {
                Kind::SuperMember
            } else if is_simple {
                Kind::SimpleMember
            } else if name.kind == TokenKind::Private {
                Kind::PrivateMember
            } else {
                Kind::Member(Last::Dot {
                    dot,
                    name: name.start,
                    end: name.end,
                })
            }
        } else if self.is("[") {
            let (last, height, is_plain) = self.index()?;
            inner = height;
            if is_super {
                Kind::SuperMember
            } else if is_simple && is_plain {
                Kind::SimpleMember
            } else {
                Kind::Member(last)
            }
        } else if self.token.kind == TokenKind::Template {
            inner = self.template()?.0;
            Kind::Other
        } else {
            return Ok(false);
        };
        // `super.a.b` is an ordinary member of `super.a`, but the difference is not worth telling.
        *left = Expr {
            kind,
            height: self.above(left.height.max(inner))?,
        };
        Ok(true)
    }

    fn member_name(&mut self) -> Parsed<()> {
        if !matches!(self.token.kind, TokenKind::Name | TokenKind::Private) {
            return self.unexpected();
        }
        self.advance()
    }

    /// Reads `[index]`, and tells whether the index is a single name or literal.
    fn index(&mut self) -> Parsed<(Last, usize, bool)> {
        let open = self.token.start;
        self.advance()?;
        let first = self.token;
        let index = self.nested(DEEP, |p| p.expression(In::Allowed))?;
        let is_literal = matches!(first.kind, TokenKind::Number | TokenKind::String);
        let is_plain = first.end == self.previous_end && (is_literal || index.kind == Kind::Name);
        let close = self.token.start;
        self.expect("]")?;
        Ok((Last::Index { open, close }, index.height, is_plain))
    }

    fn arguments(&mut self, is_eval: bool) -> Parsed<usize> {
        self.advance()?;
        let start = self.token.start;
        let height = self.nested(DEEP, |p| {
            let mut height = 0;
            while !p.is(")") {
                if p.take("...")? {
                    height = height.max(p.spread('Q')?);
                } else {
                    height = height.max(p.assignment(In::Allowed)?.height);
                }
                if !p.is(")") {
                    p.expect(",")?;
                }
            }
            Ok(height)
        })?;
        if is_eval {
            if self.token.start == start {
                self.open(start, "", 'E', "()");
            } else {
                self.wrap(start, 'E');
            }
        }
        self.expect(")")?;
        Ok(height)
    }

    /// Reads the operand of `...` and passes it through a helper.
    fn spread(&mut self, helper: char) -> Parsed<usize> {
        let start = self.token.start;
        let operand = self.assignment(In::Allowed)?;
        self.wrap(start, helper);
        Ok(operand.height)
    }

    fn construct(&mut self) -> Parsed<Expr> {
        self.advance()?;
        if self.take(".")? {
            self.expect("target")?;
            return Ok(Expr::LEAF);
        }
        self.units += cost::NEW;
        self.nested(DEEP, |p| {
            let start = p.token.start;
            let mut callee = if p.is("new") {
                p.construct()?
            } else {
                p.primary()?
            };
            while p.member(&mut callee)? {}
            p.open(start, "(", 'V', "(");
            p.close("))");
            let mut height = callee.height;
            if p.is("(") {
                height = height.max(p.arguments(false)?);
            }
            Ok(Expr {
                kind: Kind::Other,
                height: p.above(height)?,
            })
        })
    }

    fn primary(&mut self) -> Parsed<Expr> {
        let token = self.token;
        match token.kind {
            TokenKind::Number => {
                self.advance()?;
                Ok(Expr::LEAF)
            }
            TokenKind::String => {
                self.advance()?;
                Ok(Expr {
                    kind: Kind::Text,
                    height: 1,
                })
            }
            TokenKind::Template => {
                let (height, has_parts) = self.template()?;
                if has_parts {
                    self.open(token.start, "", 'J', "");
                }
                Ok(Expr {
                    kind: Kind::Other,
                    height: self.above(height)?,
                })
            }
            TokenKind::Private => {
                // `#name in object`
                self.advance()?;
                if self.is("in") {
                    Ok(Expr::LEAF)
                } else {
                    self.unexpected()
                }
            }
            TokenKind::Name => self.name_or_keyword(),
            TokenKind::Punctuator => match token.text {
                "(" => self.parenthesized(),
                "[" => self.array(),
                "{" => self.object(),
                "/" | "/=" => self.regex(),
                _ => self.unexpected(),
            },
            TokenKind::End => self.unexpected(),
        }
    }

    fn name_or_keyword(&mut self) -> Parsed<Expr> {
        let height = match self.token.text {
            "function" => self.function()?,
            "class" => self.class()?,
            "this" => {
                self.advance()?;
                return Ok(Expr {
                    kind: Kind::Name,
                    height: 1,
                });
            }
            "null" | "true" | "false" => {
                self.advance()?;
                return Ok(Expr::LEAF);
            }
            "super" => {
                self.advance()?;
                return Ok(Expr {
                    kind: Kind::SuperMember,
                    height: 1,
                });
            }
            "import" => return self.fail(self.token.start, "modules are not supported"),
            _ => {
                let is_async = self.is("async");
                self.name()?;
                if is_async && !self.token.after_newline && self.token.kind == TokenKind::Name {
                    return self.refuse_async();
                }
                if self.is("=>") && !self.token.after_newline {
                    self.advance()?;
                    let height = self.arrow_body(0)?;
                    return Ok(Expr {
                        kind: Kind::Arrow,
                        height,
                    });
                }
                return Ok(Expr {
                    kind: Kind::Name,
                    height: 1,
                });
            }
        };
        Ok(Expr {
            kind: Kind::Other,
            height,
        })
    }

    /// Reads a parenthesized expression, or the parameters of an arrow function.
    fn parenthesized(&mut self) -> Parsed<Expr> {
        let start = self.token.start;
        let spreads = self.spreads;
        let units = self.units;
        self.advance()?;
        // Each of these is only legal before `=>`.
        let mut only_parameters = self.is(")");
        let height = self.nested(DEEP, |p| {
            let mut height = 0;
            while !p.is(")") {
                if p.take("...")? {
                    only_parameters = true;
                    height = height.max(p.binding()?);
                    break;
                }
                let part = p.assignment(In::Allowed)?.height;
                height = p.above(height.max(part))?;
                if !p.take(",")? {
                    break;
                }
                only_parameters |= p.is(")");
            }
            Ok(height)
        })?;
        self.expect(")")?;
        if self.is("=>") && !self.token.after_newline {
            if self.spreads != spreads {
                return self.fail(start, "rest elements in patterns are not supported");
            }
            self.advance()?;
            let defaults = std::mem::replace(&mut self.units, units).saturating_sub(units);
            let body = self.arrow_body(defaults)?;
            return Ok(Expr {
                kind: Kind::Arrow,
                height: self.above(height.max(body))?,
            });
        }
        if only_parameters {
            return self.unexpected();
        }
        Ok(Expr {
            kind: Kind::Other,
            height: self.above(height)?,
        })
    }

    fn array(&mut self) -> Parsed<Expr> {
        self.advance()?;
        let mut count = 0;
        let height = self.nested(DEEP, |p| {
            let mut height = 0;
            while !p.take("]")? {
                count += 1;
                if p.take(",")? {
                    continue;
                }
                if p.take("...")? {
                    p.spreads += 1;
                    height = height.max(p.spread('Q')?);
                } else {
                    height = height.max(p.assignment(In::Allowed)?.height);
                }
                if !p.is("]") {
                    p.expect(",")?;
                }
            }
            Ok(height)
        })?;
        self.units += cost::OBJECT + count / 2;
        Ok(Expr {
            kind: Kind::Literal,
            height: self.above(height)?,
        })
    }

    fn object(&mut self) -> Parsed<Expr> {
        self.advance()?;
        let mut count = 0;
        let height = self.nested(DEEP, |p| {
            let mut height = 0;
            while !p.take("}")? {
                count += 1;
                height = height.max(p.object_member()?);
                if !p.is("}") {
                    p.expect(",")?;
                }
            }
            Ok(height)
        })?;
        self.units += cost::OBJECT + count;
        Ok(Expr {
            kind: Kind::Literal,
            height: self.above(height)?,
        })
    }

    fn object_member(&mut self) -> Parsed<usize> {
        if self.take("...")? {
            self.spreads += 1;
            return self.spread('P');
        }
        let key = self.token;
        let height = self.member_head(Members::Object)?;
        if self.is("(") {
            return Ok(height.max(self.method()?));
        }
        if self.take(":")? {
            let start = self.token.start;
            let value = self.assignment(In::Allowed)?;
            // An escaped key may spell the same name, and the check does no harm.
            let is_text = key.kind == TokenKind::String;
            let sets_prototype = key.text.trim_matches(['"', '\'']) == "__proto__"
                || (is_text && key.text.contains('\\'));
            if sets_prototype {
                self.wrap(start, 'V');
            }
            return Ok(height.max(value.height));
        }
        if key.kind != TokenKind::Name
            || key.end != self.previous_end
            || RESERVED.contains(&key.text)
        {
            return self.unexpected();
        }
        // `{ name = value }` is only legal in a pattern; the engine reports other uses.
        if self.take("=")? {
            return Ok(height.max(self.assignment(In::Allowed)?.height));
        }
        Ok(height)
    }

    /// Reads a template, and tells whether it has parts. The current token is its opening quote.
    fn template(&mut self) -> Parsed<(usize, bool)> {
        let start = self.token.start;
        let mut height = 0;
        let mut has_parts = false;
        loop {
            // `position` is just after the back quote or the closing brace.
            let mut chars = self.rest().char_indices().peekable();
            let mut end = None;
            while let Some((at, c)) = chars.next() {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '`' => {
                        end = Some((at + 1, true));
                        break;
                    }
                    '$' if chars.peek().is_some_and(|(_, c)| *c == '{') => {
                        end = Some((at + 2, false));
                        break;
                    }
                    _ => {}
                }
            }
            let Some((length, is_last)) = end else {
                return self.fail(start, "unfinished template");
            };
            self.position += length;
            self.token.end = self.position;
            self.advance()?;
            if is_last {
                return Ok((height, has_parts));
            }
            has_parts = true;
            let part = self.nested(DEEP, |p| p.expression(In::Allowed))?;
            height = height.max(part.height);
            if !self.is("}") {
                return self.unexpected();
            }
        }
    }

    /// Reads the current `/` again as the start of a regular expression.
    fn regex(&mut self) -> Parsed<Expr> {
        let start = self.token.start;
        self.position = start + 1;
        let mut in_class = false;
        let mut length = None;
        let mut chars = self.rest().char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                '\\' => {
                    if chars.next().is_none_or(|(_, c)| is_line_end(c)) {
                        break;
                    }
                }
                '[' => in_class = true,
                ']' => in_class = false,
                '/' if !in_class => {
                    length = Some(at);
                    break;
                }
                c if is_line_end(c) => break,
                _ => {}
            }
        }
        let Some(length) = length else {
            return self.fail(start, "unfinished regular expression");
        };
        let pattern = self.rest().get(..length).unwrap_or_default();
        self.position += length + 1;
        let flags_length = name_length(self.rest());
        let flags = self.rest().get(..flags_length).unwrap_or_default();
        self.position += flags_length;
        if self.rest().starts_with('\\') {
            return self.fail(start, "invalid flags of a regular expression");
        }
        let units: Vec<u16> = pattern.encode_utf16().collect();
        if let Err(message) = Program::compile(&units, flags) {
            return self.fail(start, message);
        }
        self.units += cost::REGEX + pattern.len() / 4;
        self.token.end = self.position;
        self.advance()?;
        Ok(Expr::LEAF)
    }
}

fn name_length(text: &str) -> usize {
    if !text.starts_with(is_name_start) {
        return 0;
    }
    text.find(|c| !is_name_part(c)).unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rewrites with the prefix `$` and drops the spaces.
    fn rewritten(source: &str) -> String {
        rewrite(source, "$", 64).unwrap().replace(' ', "")
    }

    #[test]
    fn counts_and_checks() {
        for (source, wanted) in [
            ("a + b - c + d", "$T(0);$A($A(a,b)-c,d)"),
            ("s += t", "$T(0);s=$A(s,t)"),
            ("f().x += 1", "$T(1);$W($R(f(),\"x\"),1)"),
            ("while (x) y;", "$T(0);while(x){$T(0);y;}"),
            ("for (k in o) y;", "$T(0);for(kin$N((o))){$T(0);y;}"),
            ("x => x + 1", "$T(12);x=>($T(0),$A(x,1))"),
            ("function f() { g(); }", "$T(12);functionf(){$T(0);g();}"),
            ("eval(s)", "$T(0);eval($E(s))"),
            ("f(...a)", "$T(0);f(...$Q(a))"),
            ("new F(1)", "$T(8);new($V(F))(1)"),
            ("`a${b}`", "$T(0);$J`a${b}`"),
            ("'use strict'; f()", "'usestrict';$T(0);f()"),
            ("a / b / c", "$T(0);a/b/c"),
        ] {
            assert_eq!(rewritten(source), wanted, "{source}");
        }
        assert_eq!(rewritten("a\n\nb").matches('\n').count(), 2);
    }

    #[test]
    fn refuses_what_it_cannot_count() {
        for source in [
            "async function f() {}",
            "function* g() {}",
            "with (a) b",
            "1n",
            "import 'x'",
            "[...a] = b",
            "let {...r} = x",
            "$T(1)",
            "<!-- x",
            "let \\u0061 = 1",
            "/(?<=a)b/",
        ] {
            assert!(rewrite(source, "$", 64).is_err(), "{source}");
        }
    }

    #[test]
    fn bounds_nesting() {
        for (open, middle, close) in [
            ("(", "1", ")"),
            ("[", "", "]"),
            ("{", "", "}"),
            ("!", "1", ""),
            ("a=>", "1", ""),
        ] {
            let source = format!("{}{middle}{}", open.repeat(50_000), close.repeat(50_000));
            assert!(rewrite(&source, "$", 256).is_err(), "{open}");
        }
        assert!(rewrite(&"1-".repeat(50_000), "$", 256).is_err());
        assert!(rewrite(&format!("{}1", "a+".repeat(5000)), "$", 256).is_ok());
    }

    #[test]
    fn tells_where_a_mistake_is() {
        let error = rewrite("a;\nb c", "$", 64).unwrap_err();
        assert_eq!(error.offset, 5);
        assert_eq!(error.message, "unexpected 'c'");
    }
}
