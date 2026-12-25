//! A backtracking matcher for `JavaScript` regular expressions that can be interrupted.
//!
//! The engine's own matcher runs without any limit, so one short pattern could block a page for
//! ever. This one counts its instructions and keeps its backtracking stack on the heap, bounded.
//! It covers the language of ES2018 with these exceptions, which are refused with a clear message:
//! lookbehind, `\p{...}`, and the `v` flag. Letter case is compared through Rust's one-to-one case
//! mappings.

use std::collections::HashSet;

const MAX_PATTERN: usize = 1 << 16;
const MAX_INSTRUCTIONS: usize = 1 << 16;
/// Groups inside groups. Reading, compiling, and dropping a pattern recurse this deep.
const MAX_NESTING: usize = 64;
/// Entries of the backtracking stack, 32 bytes each.
const MAX_BACKTRACK: usize = 1 << 20;
/// Instructions between two reports to the budget.
const REPORT_EVERY: u64 = 1024;
/// A capture that did not take part, or a loop that was not entered.
const NONE: usize = usize::MAX;

/// Counts the work of a match and decides when it must stop.
pub(crate) trait Budget {
    type Error;

    /// Charges some matcher instructions.
    fn spend(&mut self, instructions: u64) -> Result<(), Self::Error>;

    /// The error for a match that needs too much memory.
    fn too_large(&mut self) -> Self::Error;
}

/// The text to search, as the engine stores it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Text<'t> {
    Latin1(&'t [u8]),
    Utf16(&'t [u16]),
}

impl Text<'_> {
    fn unit(self, at: usize) -> Option<u32> {
        match self {
            Self::Latin1(units) => units.get(at).copied().map(u32::from),
            Self::Utf16(units) => units.get(at).copied().map(u32::from),
        }
    }

    fn len(self) -> usize {
        match self {
            Self::Latin1(units) => units.len(),
            Self::Utf16(units) => units.len(),
        }
    }
}

/// The start and end of each group; group 0 is the whole match.
pub(crate) type Captures = Vec<Option<(usize, usize)>>;

#[derive(Clone, Copy, Debug, Default)]
struct Flags {
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
    unicode: bool,
    sticky: bool,
}

/// A compiled pattern.
#[derive(Debug)]
pub(crate) struct Program {
    code: Vec<Step>,
    classes: Vec<Class>,
    flags: Flags,
    groups: usize,
    slots: usize,
    /// Names of groups and their numbers, in order.
    pub(crate) names: Vec<(String, usize)>,
}

#[derive(Clone, Copy, Debug)]
enum One {
    Char(u32),
    Any,
    NotLineEnd,
    Class(usize),
}

#[derive(Clone, Copy, Debug)]
enum Step {
    One(One),
    /// Repeats a single character without one stack entry for each.
    Many {
        one: One,
        min: u32,
        max: u32,
        lazy: bool,
    },
    /// Tries the next step, then the given one.
    Split(usize),
    Jump(usize),
    Save(usize),
    /// Forgets the groups from the first up to but not including the second.
    Forget(usize, usize),
    LineStart,
    LineEnd,
    WordEdge {
        wanted: bool,
    },
    Back(usize),
    /// Runs the steps up to `end`, which holds `Found`, without consuming text.
    Look {
        end: usize,
        negative: bool,
    },
    /// Starts a loop whose counter is in this slot, and its last position in the next one.
    Begin(usize),
    /// Decides whether to enter the next step or leave to `exit`.
    Loop {
        slot: usize,
        min: u32,
        max: u32,
        lazy: bool,
        exit: usize,
    },
    Enter(usize),
    Again {
        slot: usize,
        min: u32,
        start: usize,
    },
    Found,
}

#[derive(Clone, Debug)]
struct Class {
    ranges: Vec<(u32, u32)>,
    negative: bool,
}

const DIGITS: &[(u32, u32)] = &[(0x30, 0x39)];
const WORD: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];
const SPACE: &[(u32, u32)] = &[
    (0x09, 0x0D),
    (0x20, 0x20),
    (0xA0, 0xA0),
    (0x1680, 0x1680),
    (0x2000, 0x200A),
    (0x2028, 0x2029),
    (0x202F, 0x202F),
    (0x205F, 0x205F),
    (0x3000, 0x3000),
    (0xFEFF, 0xFEFF),
];

/// The gaps between sorted, separate ranges.
fn complement(ranges: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::with_capacity(ranges.len() + 1);
    let mut next = 0;
    for &(low, high) in ranges {
        if low > next {
            out.push((next, low - 1));
        }
        next = high + 1;
    }
    out.push((next, 0x0010_FFFF));
    out
}

fn is_line_end(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

fn is_word(c: Option<u32>) -> bool {
    c.is_some_and(|c| WORD.iter().any(|(low, high)| (*low..=*high).contains(&c)))
}

/// The one character a case mapping gives, or `None` when it gives several.
fn single(mut mapped: impl Iterator<Item = char>) -> Option<u32> {
    let first = mapped.next()?;
    mapped.next().is_none().then_some(u32::from(first))
}

fn upper(c: u32) -> u32 {
    let mapped = char::from_u32(c)
        .and_then(|c| single(c.to_uppercase()))
        .unwrap_or(c);
    // A letter outside ASCII never equals one inside it.
    if c >= 0x80 && mapped < 0x80 {
        c
    } else {
        mapped
    }
}

fn lower(c: u32) -> u32 {
    let mapped = char::from_u32(c)
        .and_then(|c| single(c.to_lowercase()))
        .unwrap_or(c);
    if c >= 0x80 && mapped < 0x80 {
        c
    } else {
        mapped
    }
}

impl Class {
    /// Sorts and joins the ranges, so that looking a character up takes few steps.
    fn new(mut ranges: Vec<(u32, u32)>, negative: bool) -> Self {
        ranges.sort_unstable();
        let mut joined: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (low, high) in ranges {
            match joined.last_mut() {
                Some(last) if low <= last.1 => last.1 = last.1.max(high),
                _ => joined.push((low, high)),
            }
        }
        Self {
            ranges: joined,
            negative,
        }
    }

    fn has(&self, c: u32) -> bool {
        let after = self.ranges.partition_point(|(low, _)| *low <= c);
        after
            .checked_sub(1)
            .and_then(|at| self.ranges.get(at))
            .is_some_and(|(_, high)| c <= *high)
    }

    fn matches(&self, c: u32, ignore_case: bool) -> bool {
        let found = self.has(c)
            || (ignore_case
                && (self.has(upper(c)) || self.has(lower(c)) || self.has(lower(upper(c)))));
        found != self.negative
    }
}

// ----- Reading the pattern -----

#[derive(Debug)]
enum Node {
    One(One),
    LineStart,
    LineEnd,
    WordEdge {
        wanted: bool,
    },
    Group {
        inner: Box<Self>,
        number: Option<usize>,
    },
    Back(usize),
    NamedBack(String),
    Look {
        inner: Box<Self>,
        negative: bool,
    },
    Repeat {
        inner: Box<Self>,
        min: u32,
        max: u32,
        lazy: bool,
        groups: (usize, usize),
    },
    Sequence(Vec<Self>),
    Either(Vec<Self>),
}

struct Reader {
    /// Code points with the `u` flag, code units without it.
    pattern: Vec<u32>,
    at: usize,
    flags: Flags,
    /// Groups opened so far, counting group 0.
    groups: usize,
    total_groups: usize,
    has_names: bool,
    names: Vec<(String, usize)>,
    classes: Vec<Class>,
}

type Read<T> = Result<T, String>;

fn error<T>(message: &str) -> Read<T> {
    Err(format!("invalid regular expression: {message}"))
}

fn is(c: Option<u32>, expected: char) -> bool {
    c == Some(u32::from(expected))
}

impl Reader {
    fn new(pattern: &[u16], flags: Flags) -> Self {
        let pattern: Vec<u32> = if flags.unicode {
            char::decode_utf16(pattern.iter().copied())
                .map(|c| c.map_or_else(|e| u32::from(e.unpaired_surrogate()), u32::from))
                .collect()
        } else {
            pattern.iter().copied().map(u32::from).collect()
        };
        let mut reader = Self {
            pattern,
            at: 0,
            flags,
            groups: 1,
            total_groups: 1,
            has_names: false,
            names: Vec::new(),
            classes: Vec::new(),
        };
        reader.count_groups();
        reader
    }

    /// Counts groups in advance, because `\2` may come before the second group.
    fn count_groups(&mut self) {
        let mut in_class = false;
        let mut at = 0;
        while let Some(c) = self.pattern.get(at).copied().and_then(char::from_u32) {
            match c {
                '\\' => at += 1,
                '[' => in_class = true,
                ']' => in_class = false,
                '(' if !in_class => {
                    let next = |ahead: usize| self.pattern.get(at + ahead).copied();
                    let is_named = is(next(1), '?')
                        && is(next(2), '<')
                        && !is(next(3), '=')
                        && !is(next(3), '!');
                    self.has_names |= is_named;
                    if is_named || !is(next(1), '?') {
                        self.total_groups += 1;
                    }
                }
                _ => {}
            }
            at += 1;
        }
    }

    fn peek(&self) -> Option<u32> {
        self.pattern.get(self.at).copied()
    }

    fn ahead(&self, distance: usize) -> Option<u32> {
        self.pattern.get(self.at + distance).copied()
    }

    fn take(&mut self, c: char) -> bool {
        let found = is(self.peek(), c);
        self.at += usize::from(found);
        found
    }

    fn take_text(&mut self, text: &str) -> bool {
        let found = text.chars().enumerate().all(|(i, c)| is(self.ahead(i), c));
        if found {
            self.at += text.chars().count();
        }
        found
    }

    fn either(&mut self, depth: usize) -> Read<Node> {
        if depth > MAX_NESTING {
            return error("too many nested groups");
        }
        let mut options = vec![self.sequence(depth)?];
        while self.take('|') {
            options.push(self.sequence(depth)?);
        }
        Ok(if options.len() == 1 {
            options.remove(0)
        } else {
            Node::Either(options)
        })
    }

    fn sequence(&mut self, depth: usize) -> Read<Node> {
        let mut parts = Vec::new();
        while let Some(c) = self.peek() {
            if is(Some(c), '|') || is(Some(c), ')') {
                break;
            }
            let first_group = self.groups;
            let term = self.term(depth)?;
            let can_repeat = match term {
                Node::LineStart | Node::LineEnd | Node::WordEdge { .. } => false,
                Node::Look { .. } => !self.flags.unicode,
                _ => true,
            };
            let Some((min, max)) = self.quantifier()? else {
                parts.push(term);
                continue;
            };
            if !can_repeat {
                return error("nothing to repeat");
            }
            let lazy = self.take('?');
            let groups = (first_group, self.groups);
            parts.push(Node::Repeat {
                inner: Box::new(term),
                min,
                max,
                lazy,
                groups,
            });
        }
        Ok(Node::Sequence(parts))
    }

    /// Reads `*`, `+`, `?`, or `{min,max}`, if one is next.
    fn quantifier(&mut self) -> Read<Option<(u32, u32)>> {
        if self.take('*') {
            return Ok(Some((0, u32::MAX)));
        }
        if self.take('+') {
            return Ok(Some((1, u32::MAX)));
        }
        if self.take('?') {
            return Ok(Some((0, 1)));
        }
        let start = self.at;
        if !self.take('{') {
            return Ok(None);
        }
        if let Some(min) = self.decimal() {
            let max = if self.take(',') {
                self.decimal().unwrap_or(u32::MAX)
            } else {
                min
            };
            if self.take('}') {
                return if min > max {
                    error("numbers out of order")
                } else {
                    Ok(Some((min, max)))
                };
            }
        }
        if self.flags.unicode {
            return error("incomplete quantifier");
        }
        // Without `u`, a brace that starts no quantifier stands for itself.
        self.at = start;
        Ok(None)
    }

    fn decimal(&mut self) -> Option<u32> {
        let mut value: Option<u32> = None;
        while let Some(digit) = self
            .peek()
            .and_then(char::from_u32)
            .and_then(|c| c.to_digit(10))
        {
            value = Some(value.unwrap_or(0).saturating_mul(10).saturating_add(digit));
            self.at += 1;
        }
        value
    }

    fn term(&mut self, depth: usize) -> Read<Node> {
        let Some(c) = self.peek() else {
            return error("unexpected end");
        };
        self.at += 1;
        Ok(match char::from_u32(c) {
            Some('^') => Node::LineStart,
            Some('$') => Node::LineEnd,
            Some('.') if self.flags.dot_all => Node::One(One::Any),
            Some('.') => Node::One(One::NotLineEnd),
            Some('(') => return self.group(depth),
            Some('[') => {
                let class = self.class()?;
                self.class_node(class)
            }
            Some('\\') => return self.escape(),
            Some('*' | '+' | '?') => return error("nothing to repeat"),
            Some('{') => {
                self.at -= 1;
                if self.quantifier()?.is_some() {
                    return error("nothing to repeat");
                }
                self.at += 1;
                Node::One(One::Char(c))
            }
            Some(']' | '}') if self.flags.unicode => return error("unmatched bracket"),
            _ => Node::One(One::Char(c)),
        })
    }

    fn group(&mut self, depth: usize) -> Read<Node> {
        if self.take_text("?=") || self.take_text("?!") {
            let negative = is(self.pattern.get(self.at - 1).copied(), '!');
            let inner = Box::new(self.group_body(depth)?);
            return Ok(Node::Look { inner, negative });
        }
        if self.take_text("?<=") || self.take_text("?<!") {
            return error("lookbehind is not supported");
        }
        let number = if self.take_text("?:") {
            None
        } else {
            if self.take_text("?<") {
                let name = self.group_name()?;
                if self.names.iter().any(|(known, _)| *known == name) {
                    return error("two groups have the same name");
                }
                self.names.push((name, self.groups));
            } else if is(self.peek(), '?') {
                return error("unknown kind of group");
            }
            self.groups += 1;
            Some(self.groups - 1)
        };
        let inner = Box::new(self.group_body(depth)?);
        Ok(Node::Group { inner, number })
    }

    fn group_body(&mut self, depth: usize) -> Read<Node> {
        let inner = self.either(depth + 1)?;
        if self.take(')') {
            Ok(inner)
        } else {
            error("unfinished group")
        }
    }

    fn group_name(&mut self) -> Read<String> {
        let mut units = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return error("unfinished group name");
            };
            self.at += 1;
            if is(Some(c), '>') {
                break;
            }
            match char::from_u32(c) {
                Some(c) if c.is_alphanumeric() || matches!(c, '$' | '_') => {
                    units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
                }
                // Without `u`, letters outside the first plane come as surrogate pairs.
                None => units.push(u16::try_from(c).unwrap_or(0xFFFD)),
                Some(_) => return error("invalid group name"),
            }
        }
        match String::from_utf16(&units) {
            Ok(name) if !name.is_empty() && !name.starts_with(|c: char| c.is_numeric()) => Ok(name),
            _ => error("invalid group name"),
        }
    }

    fn class_node(&mut self, class: Class) -> Node {
        self.classes.push(class);
        Node::One(One::Class(self.classes.len() - 1))
    }

    /// The set of `\d`, `\w`, `\s`, and their opposites.
    fn shorthand(c: Option<u32>) -> Option<Vec<(u32, u32)>> {
        Some(match char::from_u32(c?)? {
            'd' => DIGITS.to_vec(),
            'D' => complement(DIGITS),
            'w' => WORD.to_vec(),
            'W' => complement(WORD),
            's' => SPACE.to_vec(),
            'S' => complement(SPACE),
            _ => return None,
        })
    }

    /// Reads what follows a backslash outside a class.
    fn escape(&mut self) -> Read<Node> {
        if self.take('b') {
            return Ok(Node::WordEdge { wanted: true });
        }
        if self.take('B') {
            return Ok(Node::WordEdge { wanted: false });
        }
        if let Some(ranges) = Self::shorthand(self.peek()) {
            self.at += 1;
            return Ok(self.class_node(Class::new(ranges, false)));
        }
        if is(self.peek(), 'k') && (self.flags.unicode || self.has_names) {
            self.at += 1;
            if !self.take('<') {
                return error("invalid reference to a group");
            }
            return Ok(Node::NamedBack(self.group_name()?));
        }
        let start = self.at;
        if !is(self.peek(), '0')
            && let Some(number) = self.decimal()
        {
            let number = usize::try_from(number).unwrap_or(NONE);
            if number < self.total_groups {
                return Ok(Node::Back(number));
            }
            if self.flags.unicode {
                return error("reference to a missing group");
            }
            self.at = start;
        }
        Ok(Node::One(One::Char(self.escaped_char()?)))
    }

    /// Reads an escape that stands for one character.
    fn escaped_char(&mut self) -> Read<u32> {
        let Some(c) = self.peek() else {
            return error("backslash at the end");
        };
        self.at += 1;
        let Some(letter) = char::from_u32(c) else {
            return Ok(c);
        };
        Ok(match letter {
            't' => 0x09,
            'n' => 0x0A,
            'v' => 0x0B,
            'f' => 0x0C,
            'r' => 0x0D,
            'c' => match self.peek().and_then(char::from_u32) {
                Some(control) if control.is_ascii_alphabetic() => {
                    self.at += 1;
                    u32::from(control) % 32
                }
                _ if self.flags.unicode => return error("invalid control character"),
                _ => {
                    // The backslash stands for itself, and the `c` is read again.
                    self.at -= 1;
                    0x5C
                }
            },
            'x' => match self.hex(2) {
                Some(value) => value,
                None if self.flags.unicode => return error("invalid escape"),
                None => c,
            },
            'u' => match self.unicode_escape() {
                Some(value) => value,
                None if self.flags.unicode => return error("invalid Unicode escape"),
                None => c,
            },
            '0' if !self.flags.unicode || !matches!(self.peek(), Some(0x30..=0x39)) => {
                if self.flags.unicode { 0 } else { self.octal(0) }
            }
            '1'..='7' if !self.flags.unicode => self.octal(c - 0x30),
            'p' | 'P' if self.flags.unicode => {
                return error("Unicode property classes are not supported");
            }
            _ if self.flags.unicode && !"^$\\.*+?()[]{}|/-".contains(letter) => {
                return error("invalid escape");
            }
            _ => c,
        })
    }

    fn octal(&mut self, first: u32) -> u32 {
        let mut value = first;
        while let Some(digit @ 0x30..=0x37) = self.peek() {
            let next = value * 8 + (digit - 0x30);
            if next > 0xFF {
                break;
            }
            value = next;
            self.at += 1;
        }
        value
    }

    fn hex(&mut self, length: usize) -> Option<u32> {
        let mut value = 0;
        for i in 0..length {
            value = value * 16 + self.ahead(i).and_then(char::from_u32)?.to_digit(16)?;
        }
        self.at += length;
        Some(value)
    }

    fn unicode_escape(&mut self) -> Option<u32> {
        if !self.flags.unicode {
            return self.hex(4);
        }
        if self.take('{') {
            let mut value: u32 = 0;
            let mut has_digits = false;
            while !self.take('}') {
                let digit = self.peek().and_then(char::from_u32)?.to_digit(16)?;
                value = value.checked_mul(16)?.checked_add(digit)?;
                has_digits = true;
                self.at += 1;
            }
            return (has_digits && value <= 0x0010_FFFF).then_some(value);
        }
        let high = self.hex(4)?;
        let start = self.at;
        if (0xD800..0xDC00).contains(&high) && self.take_text("\\u") {
            if let Some(low @ 0xDC00..=0xDFFF) = self.hex(4) {
                return Some(0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00));
            }
            self.at = start;
        }
        Some(high)
    }

    /// Reads a class. The opening bracket is already read.
    fn class(&mut self) -> Read<Class> {
        let negative = self.take('^');
        let mut ranges = Vec::new();
        while !self.take(']') {
            let low = self.class_part()?;
            let has_range = is(self.peek(), '-') && !is(self.ahead(1), ']');
            if !has_range {
                match low {
                    Ok(c) => ranges.push((c, c)),
                    Err(set) => ranges.extend(set),
                }
                continue;
            }
            self.at += 1;
            match (low, self.class_part()?) {
                (Ok(low), Ok(high)) if low <= high => ranges.push((low, high)),
                (Ok(_), Ok(_)) => return error("range out of order"),
                _ if self.flags.unicode => return error("invalid range"),
                (low, high) => {
                    ranges.push((0x2D, 0x2D));
                    for part in [low, high] {
                        match part {
                            Ok(c) => ranges.push((c, c)),
                            Err(set) => ranges.extend(set),
                        }
                    }
                }
            }
        }
        Ok(Class::new(ranges, negative))
    }

    /// Reads one character of a class, or a set such as `\d`.
    fn class_part(&mut self) -> Read<Result<u32, Vec<(u32, u32)>>> {
        let Some(c) = self.peek() else {
            return error("unfinished class");
        };
        self.at += 1;
        if !is(Some(c), '\\') {
            return Ok(Ok(c));
        }
        if let Some(set) = Self::shorthand(self.peek()) {
            self.at += 1;
            return Ok(Err(set));
        }
        if self.take('b') {
            return Ok(Ok(0x08));
        }
        self.escaped_char().map(Ok)
    }
}

// ----- Compiling -----

struct Writer {
    code: Vec<Step>,
    slots: usize,
    names: Vec<(String, usize)>,
}

impl Writer {
    fn push(&mut self, step: Step) -> Read<usize> {
        if self.code.len() >= MAX_INSTRUCTIONS {
            return error("too large");
        }
        self.code.push(step);
        Ok(self.code.len() - 1)
    }

    fn set(&mut self, at: usize, step: Step) {
        if let Some(slot) = self.code.get_mut(at) {
            *slot = step;
        }
    }

    fn write(&mut self, node: &Node) -> Read<()> {
        match node {
            Node::One(one) => {
                self.push(Step::One(*one))?;
            }
            Node::LineStart => {
                self.push(Step::LineStart)?;
            }
            Node::LineEnd => {
                self.push(Step::LineEnd)?;
            }
            Node::WordEdge { wanted } => {
                self.push(Step::WordEdge { wanted: *wanted })?;
            }
            Node::Group { inner, number } => {
                if let Some(number) = number {
                    self.push(Step::Save(number * 2))?;
                }
                self.write(inner)?;
                if let Some(number) = number {
                    self.push(Step::Save(number * 2 + 1))?;
                }
            }
            Node::Back(number) => {
                self.push(Step::Back(*number))?;
            }
            Node::NamedBack(name) => {
                let Some(number) = self.names.iter().find(|(n, _)| n == name).map(|(_, n)| *n)
                else {
                    return error("reference to a missing group");
                };
                self.push(Step::Back(number))?;
            }
            Node::Look { inner, negative } => {
                let look = self.push(Step::Found)?;
                self.write(inner)?;
                let end = self.push(Step::Found)?;
                self.set(
                    look,
                    Step::Look {
                        end,
                        negative: *negative,
                    },
                );
            }
            Node::Sequence(parts) => {
                for part in parts {
                    self.write(part)?;
                }
            }
            Node::Either(options) => {
                let mut jumps = Vec::new();
                for (i, option) in options.iter().enumerate() {
                    if i + 1 == options.len() {
                        self.write(option)?;
                        break;
                    }
                    let split = self.push(Step::Found)?;
                    self.write(option)?;
                    jumps.push(self.push(Step::Found)?);
                    self.set(split, Step::Split(self.code.len()));
                }
                for jump in jumps {
                    self.set(jump, Step::Jump(self.code.len()));
                }
            }
            Node::Repeat {
                inner,
                min,
                max,
                lazy,
                groups,
            } => {
                let (min, max, lazy) = (*min, *max, *lazy);
                if let Node::One(one) = **inner {
                    self.push(Step::Many {
                        one,
                        min,
                        max,
                        lazy,
                    })?;
                    return Ok(());
                }
                let slot = self.slots;
                self.slots += 2;
                self.push(Step::Begin(slot))?;
                let start = self.push(Step::Found)?;
                self.push(Step::Enter(slot))?;
                if groups.0 < groups.1 {
                    self.push(Step::Forget(groups.0, groups.1))?;
                }
                self.write(inner)?;
                let exit = self.push(Step::Again { slot, min, start })? + 1;
                self.set(
                    start,
                    Step::Loop {
                        slot,
                        min,
                        max,
                        lazy,
                        exit,
                    },
                );
            }
        }
        Ok(())
    }
}

impl Program {
    /// Compiles a pattern given in code units, as between the slashes of a literal.
    pub(crate) fn compile(pattern: &[u16], flags: &str) -> Result<Self, String> {
        if pattern.len() > MAX_PATTERN {
            return error("pattern is too long");
        }
        let mut parsed = Flags::default();
        let mut seen = HashSet::new();
        for flag in flags.chars() {
            match flag {
                'd' | 'g' => {}
                'i' => parsed.ignore_case = true,
                'm' => parsed.multiline = true,
                's' => parsed.dot_all = true,
                'u' => parsed.unicode = true,
                'y' => parsed.sticky = true,
                'v' => return error("the 'v' flag is not supported"),
                _ => return error("unknown flag"),
            }
            if !seen.insert(flag) {
                return error("a flag is given twice");
            }
        }
        let mut reader = Reader::new(pattern, parsed);
        let node = reader.either(0)?;
        if reader.peek().is_some() {
            return error("unmatched parenthesis");
        }
        let groups = reader.groups;
        let mut writer = Writer {
            code: Vec::new(),
            slots: groups * 2,
            names: reader.names,
        };
        writer.write(&node)?;
        writer.push(Step::Found)?;
        Ok(Self {
            code: writer.code,
            classes: reader.classes,
            flags: parsed,
            groups,
            slots: writer.slots,
            names: writer.names,
        })
    }

    /// Finds the first match at or after `from`, or only at `from` with the `y` flag.
    pub(crate) fn find<B: Budget>(
        &self,
        text: Text<'_>,
        from: usize,
        budget: &mut B,
    ) -> Result<Option<Captures>, B::Error> {
        let mut matcher = Matcher {
            program: self,
            text,
            budget,
            unreported: 0,
            slots: vec![NONE; self.slots],
            stack: Vec::new(),
        };
        let mut start = from;
        while start <= text.len() {
            matcher.count(1 + self.slots as u64 / 8)?;
            matcher.slots.fill(NONE);
            matcher.stack.clear();
            if let Some(end) = matcher.run(0, start)? {
                let mut captures = vec![Some((start, end))];
                for group in 1..self.groups {
                    let first = matcher.slot(group * 2);
                    let last = matcher.slot(group * 2 + 1);
                    captures.push((first != NONE && last != NONE).then_some((first, last)));
                }
                matcher.report()?;
                return Ok(Some(captures));
            }
            if self.flags.sticky {
                break;
            }
            start += matcher.at(start).map_or(1, |(_, length)| length);
        }
        matcher.report()?;
        Ok(None)
    }
}

// ----- Matching -----

#[derive(Clone, Copy, Debug)]
enum Undo {
    /// Continue here.
    Branch { step: usize, at: usize },
    /// Put this value back, then undo further.
    Slot { slot: usize, value: usize },
    /// Give back one character of a run, down to `least`.
    Shorter {
        step: usize,
        least: usize,
        at: usize,
    },
    /// Take one more character.
    Longer { step: usize, at: usize, left: u32 },
}

struct Matcher<'m, B> {
    program: &'m Program,
    text: Text<'m>,
    budget: &'m mut B,
    unreported: u64,
    slots: Vec<usize>,
    stack: Vec<Undo>,
}

impl<B: Budget> Matcher<'_, B> {
    fn count(&mut self, instructions: u64) -> Result<(), B::Error> {
        self.unreported += instructions;
        if self.unreported >= REPORT_EVERY {
            self.report()
        } else {
            Ok(())
        }
    }

    fn report(&mut self) -> Result<(), B::Error> {
        self.budget.spend(std::mem::take(&mut self.unreported))
    }

    fn push(&mut self, undo: Undo) -> Result<(), B::Error> {
        if self.stack.len() >= MAX_BACKTRACK {
            return Err(self.budget.too_large());
        }
        self.stack.push(undo);
        Ok(())
    }

    fn slot(&self, slot: usize) -> usize {
        self.slots.get(slot).copied().unwrap_or(NONE)
    }

    /// Changes a slot so that backtracking restores it.
    fn set(&mut self, slot: usize, value: usize) -> Result<(), B::Error> {
        let old = self.slot(slot);
        if old != value {
            self.push(Undo::Slot { slot, value: old })?;
            if let Some(place) = self.slots.get_mut(slot) {
                *place = value;
            }
        }
        Ok(())
    }

    /// The character at a position and its length in units.
    fn at(&self, at: usize) -> Option<(u32, usize)> {
        let unit = self.text.unit(at)?;
        if self.program.flags.unicode
            && (0xD800..0xDC00).contains(&unit)
            && let Some(low @ 0xDC00..=0xDFFF) = self.text.unit(at + 1)
        {
            return Some((0x1_0000 + ((unit - 0xD800) << 10) + (low - 0xDC00), 2));
        }
        Some((unit, 1))
    }

    /// The start of the character that ends at `at`.
    fn before(&self, at: usize) -> usize {
        let one = at.saturating_sub(1);
        let two = at.saturating_sub(2);
        if self.at(two).is_some_and(|(_, length)| length == 2) && two + 2 == at {
            two
        } else {
            one
        }
    }

    /// Matches one character and returns the position after it.
    fn one(&self, one: One, at: usize) -> Option<usize> {
        let (c, length) = self.at(at)?;
        let ignore_case = self.program.flags.ignore_case;
        let found = match one {
            One::Any => true,
            One::NotLineEnd => !is_line_end(c),
            One::Char(wanted) => c == wanted || (ignore_case && upper(c) == upper(wanted)),
            One::Class(class) => self
                .program
                .classes
                .get(class)
                .is_some_and(|class| class.matches(c, ignore_case)),
        };
        found.then_some(at + length)
    }

    fn is_line_start(&self, at: usize) -> bool {
        at == 0 || (self.program.flags.multiline && self.text.unit(at - 1).is_some_and(is_line_end))
    }

    fn is_line_stop(&self, at: usize) -> bool {
        self.text
            .unit(at)
            .is_none_or(|c| self.program.flags.multiline && is_line_end(c))
    }

    fn is_word_edge(&self, at: usize) -> bool {
        let before = at.checked_sub(1).and_then(|at| self.text.unit(at));
        is_word(before) != is_word(self.text.unit(at))
    }

    /// Matches the text of a group again and returns the position after it.
    fn back(&mut self, group: usize, at: usize) -> Result<Option<usize>, B::Error> {
        let (start, end) = (self.slot(group * 2), self.slot(group * 2 + 1));
        if start == NONE || end == NONE {
            return Ok(Some(at));
        }
        self.count(end.abs_diff(start) as u64)?;
        let ignore_case = self.program.flags.ignore_case;
        let same = (start..end).enumerate().all(|(i, from)| {
            match (self.text.unit(from), self.text.unit(at + i)) {
                (Some(a), Some(b)) => a == b || (ignore_case && upper(a) == upper(b)),
                _ => false,
            }
        });
        Ok(same.then(|| at + (end - start)))
    }

    /// Runs from a step until it finds a match or has nothing left to try.
    fn run(&mut self, step: usize, at: usize) -> Result<Option<usize>, B::Error> {
        let base = self.stack.len();
        let (mut step, mut at) = (step, at);
        loop {
            self.count(1)?;
            // The compiler ends every program with `Found`, so a step is always there.
            let Some(current) = self.program.code.get(step).copied() else {
                return Ok(None);
            };
            let next = match current {
                Step::Found => return Ok(Some(at)),
                Step::One(one) => self.one(one, at).map(|at| (step + 1, at)),
                Step::Many {
                    one,
                    min,
                    max,
                    lazy,
                } => self
                    .many(one, (min, max, lazy), step + 1, at)?
                    .map(|at| (step + 1, at)),
                Step::Split(other) => {
                    self.push(Undo::Branch { step: other, at })?;
                    Some((step + 1, at))
                }
                Step::Jump(target) => Some((target, at)),
                Step::Save(slot) => {
                    self.set(slot, at)?;
                    Some((step + 1, at))
                }
                Step::Forget(first, last) => {
                    for slot in first * 2..last * 2 {
                        self.set(slot, NONE)?;
                    }
                    self.count((last - first) as u64)?;
                    Some((step + 1, at))
                }
                Step::LineStart => self.is_line_start(at).then_some((step + 1, at)),
                Step::LineEnd => self.is_line_stop(at).then_some((step + 1, at)),
                Step::WordEdge { wanted } => {
                    (self.is_word_edge(at) == wanted).then_some((step + 1, at))
                }
                Step::Back(group) => self.back(group, at)?.map(|at| (step + 1, at)),
                Step::Look { end, negative } => {
                    let mark = self.stack.len();
                    // Recursion is bounded by the nesting of groups.
                    let found = self.run(step + 1, at)?.is_some();
                    if found && negative {
                        self.unwind(mark);
                    } else if found {
                        // Keep the captures, but never try the inside again.
                        let mut kept = self.stack.split_off(mark);
                        kept.retain(|undo| matches!(undo, Undo::Slot { .. }));
                        self.stack.append(&mut kept);
                    }
                    (found != negative).then_some((end + 1, at))
                }
                Step::Begin(slot) => {
                    self.set(slot, 0)?;
                    self.set(slot + 1, NONE)?;
                    Some((step + 1, at))
                }
                Step::Loop {
                    slot,
                    min,
                    max,
                    lazy,
                    exit,
                } => {
                    let count = self.slot(slot);
                    if count < min as usize {
                        Some((step + 1, at))
                    } else if count >= max as usize {
                        Some((exit, at))
                    } else if lazy {
                        self.push(Undo::Branch { step: step + 1, at })?;
                        Some((exit, at))
                    } else {
                        self.push(Undo::Branch { step: exit, at })?;
                        Some((step + 1, at))
                    }
                }
                Step::Enter(slot) => {
                    let count = self.slot(slot);
                    self.set(slot, count.saturating_add(1))?;
                    self.set(slot + 1, at)?;
                    Some((step + 1, at))
                }
                Step::Again { slot, min, start } => {
                    // A turn that consumed nothing cannot help once the minimum is reached.
                    let is_empty = self.slot(slot + 1) == at && self.slot(slot) > min as usize;
                    (!is_empty).then_some((start, at))
                }
            };
            match next {
                Some(next) => (step, at) = next,
                None => match self.undo(base) {
                    Some(next) => (step, at) = next,
                    None => return Ok(None),
                },
            }
        }
    }

    /// Matches a run of one kind of character. `limits` are the least and most, and whether to
    /// prefer the least.
    fn many(
        &mut self,
        one: One,
        limits: (u32, u32, bool),
        next: usize,
        start: usize,
    ) -> Result<Option<usize>, B::Error> {
        let (min, max, lazy) = limits;
        let mut at = start;
        let mut count = 0;
        let mut least = start;
        let wanted = if lazy { min } else { max };
        while count < wanted {
            let Some(after) = self.one(one, at) else {
                break;
            };
            at = after;
            count += 1;
            self.count(1)?;
            if count == min {
                least = at;
            }
        }
        if count < min {
            return Ok(None);
        }
        if lazy && max > min {
            self.push(Undo::Longer {
                step: next,
                at,
                left: max - min,
            })?;
        } else if at > least {
            self.push(Undo::Shorter {
                step: next,
                least,
                at,
            })?;
        }
        Ok(Some(at))
    }

    /// Goes back to the last choice made since `base`.
    fn undo(&mut self, base: usize) -> Option<(usize, usize)> {
        while self.stack.len() > base {
            match self.stack.pop()? {
                Undo::Branch { step, at } => return Some((step, at)),
                Undo::Slot { slot, value } => {
                    if let Some(place) = self.slots.get_mut(slot) {
                        *place = value;
                    }
                }
                Undo::Shorter { step, least, at } => {
                    let at = self.before(at);
                    if at > least {
                        self.stack.push(Undo::Shorter { step, least, at });
                    }
                    return Some((step, at));
                }
                Undo::Longer { step, at, left } => {
                    // The step before `step` is the run itself.
                    let run = step
                        .checked_sub(1)
                        .and_then(|run| self.program.code.get(run));
                    let Some(Step::Many { one, .. }) = run.copied() else {
                        continue;
                    };
                    let Some(at) = self.one(one, at) else {
                        continue;
                    };
                    if left > 1 {
                        self.stack.push(Undo::Longer {
                            step,
                            at,
                            left: left - 1,
                        });
                    }
                    return Some((step, at));
                }
            }
        }
        None
    }

    /// Restores the slots changed since `mark` and drops the choices.
    fn unwind(&mut self, mark: usize) {
        for undo in self.stack.split_off(mark).into_iter().rev() {
            if let Undo::Slot { slot, value } = undo
                && let Some(place) = self.slots.get_mut(slot)
            {
                *place = value;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fuel(u64);

    impl Budget for Fuel {
        type Error = &'static str;

        fn spend(&mut self, instructions: u64) -> Result<(), Self::Error> {
            self.0 = self.0.checked_sub(instructions).ok_or("out of steps")?;
            Ok(())
        }

        fn too_large(&mut self) -> Self::Error {
            "too large"
        }
    }

    /// Finds a match and returns its groups as text, with `-` for a missing one.
    fn find(pattern: &str, flags: &str, text: &str) -> Option<Vec<String>> {
        let units: Vec<u16> = pattern.encode_utf16().collect();
        let program = Program::compile(&units, flags).unwrap();
        let text: Vec<u16> = text.encode_utf16().collect();
        let captures = program
            .find(Text::Utf16(&text), 0, &mut Fuel(1_000_000))
            .unwrap()?;
        let show = |c: &Option<(usize, usize)>| {
            c.map_or("-".to_owned(), |(a, b)| {
                String::from_utf16_lossy(&text[a..b])
            })
        };
        Some(captures.iter().map(show).collect())
    }

    fn groups(texts: &[&str]) -> Option<Vec<String>> {
        Some(texts.iter().map(|&t| t.to_owned()).collect())
    }

    #[test]
    fn follows_the_language() {
        let cases: &[(&str, &str, &str, Option<Vec<String>>)] = &[
            ("a|ab", "", "abc", groups(&["a"])),
            (
                "((a)|(ab))((c)|(bc))",
                "",
                "abc",
                groups(&["abc", "a", "a", "-", "bc", "-", "bc"]),
            ),
            ("a[a-z]{2,4}", "", "abcdefghi", groups(&["abcde"])),
            ("a[a-z]{2,4}?", "", "abcdefghi", groups(&["abc"])),
            (
                "(z)((a+)?(b+)?(c))*",
                "",
                "zaacbbbcac",
                groups(&["zaacbbbcac", "z", "ac", "a", "-", "c"]),
            ),
            ("(a*)*", "", "b", groups(&["", "-"])),
            ("(?=(a+))a*b\\1", "", "baaabac", groups(&["aba", "a"])),
            (
                "(.*?)a(?!(a+)b\\2c)\\2(.*)",
                "",
                "baaabaac",
                groups(&["baaabaac", "ba", "-", "abaac"]),
            ),
            (
                "^\\s*(\\d+)-(\\d+)\\s*$",
                "",
                " 12-345 ",
                groups(&[" 12-345 ", "12", "345"]),
            ),
            ("HELLO", "i", "say hello", groups(&["hello"])),
            ("[^a-c]+", "i", "ABCxyz", groups(&["xyz"])),
            ("^b", "m", "a\nb", groups(&["b"])),
            ("\\bcat\\b", "", "concat cat", groups(&["cat"])),
            (
                "(?<y>\\d{4})-\\k<y>",
                "",
                "1999-1999",
                groups(&["1999-1999", "1999"]),
            ),
            ("a{,2}", "", "a{,2}", groups(&["a{,2}"])),
            ("[\\d-x]+", "", "-1x", groups(&["-1x"])),
            ("^.$", "u", "\u{1F600}", groups(&["\u{1F600}"])),
            ("^.$", "", "\u{1F600}", None),
            ("\\u0041\\x42\\103", "", "ABC", groups(&["ABC"])),
            ("x*", "", "aaa", groups(&[""])),
            ("(?:ab){2}", "", "ababab", groups(&["abab"])),
            ("[x-zb-da-cm]+", "", "-abcdmxyz-", groups(&["abcdmxyz"])),
        ];
        for (pattern, flags, text, want) in cases {
            assert_eq!(
                find(pattern, flags, text),
                *want,
                "/{pattern}/{flags} on {text:?}"
            );
        }
    }

    #[test]
    fn refuses_bad_and_unsupported_patterns() {
        for (pattern, flags) in [
            ("(", ""),
            (")", ""),
            ("*a", ""),
            ("[b-a]", ""),
            ("a{2,1}", ""),
            ("(?<=a)b", ""),
            ("\\p{L}", "u"),
            ("a", "gg"),
            ("a", "v"),
            ("[", ""),
            ("\\", ""),
        ] {
            let units: Vec<u16> = pattern.encode_utf16().collect();
            assert!(
                Program::compile(&units, flags).is_err(),
                "/{pattern}/{flags}"
            );
        }
        let deep: Vec<u16> = "(".repeat(5000).encode_utf16().collect();
        assert!(Program::compile(&deep, "").is_err());
    }

    #[test]
    fn stops_runaway_backtracking() {
        let pattern: Vec<u16> = "(a+)+$".encode_utf16().collect();
        let program = Program::compile(&pattern, "").unwrap();
        let text = [b"a".repeat(60).as_slice(), b"!"].concat();
        assert_eq!(
            program.find(Text::Latin1(&text), 0, &mut Fuel(100_000)),
            Err("out of steps")
        );
    }
}
