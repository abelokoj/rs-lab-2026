//! `CMap` files: character codes to CIDs and Unicode.
//!
//! A `CMap` says how many bytes each character code of a string has and which glyph (CID) or text
//! it stands for. [`CMap::parse`] reads the embedded and predefined kind and `ToUnicode` maps
//! alike. [`write_to_unicode`] makes the `ToUnicode` map of a font being embedded.

mod bundled;
pub(crate) mod lexer;
mod ranges;

pub use bundled::BundledCMaps;

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::iter;
use std::sync::Arc;

use crate::encoding;
use crate::{FontError, WritingMode};
use lexer::{Lexer, Token};
use ranges::{Range, Ranges, RangesBuilder, Target};

/// How many `CMaps` may build on each other through `usecmap`.
const MAX_NESTING: usize = 8;

/// The most codespace ranges kept from one file. Real files have fewer than 20.
const MAX_CODESPACES: usize = 256;

/// The most warnings kept for one `CMap`.
const MAX_WARNINGS: usize = 16;

/// The most mappings the PDF and `CMap` standards allow in one `beginbfchar` or `beginbfrange`.
const MAX_BLOCK: usize = 100;

/// Supplies predefined `CMap` files, such as `UniJIS-UTF16-H`, by name.
pub trait CMapSource {
    /// Returns the text of the `CMap` file called `name`, or `None` if it is not available.
    fn cmap(&self, name: &str) -> Option<Cow<'_, [u8]>>;
}

/// A [`CMapSource`] without any files. `Identity-H` and `Identity-V` still work.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoCMaps;

impl CMapSource for NoCMaps {
    fn cmap(&self, _name: &str) -> Option<Cow<'_, [u8]>> {
        None
    }
}

/// The character collection whose CIDs a `CMap` selects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CidSystemInfo {
    /// Who issued the collection, usually `Adobe`.
    pub registry: String,
    /// The collection within the registry, such as `Japan1`.
    pub ordering: String,
    /// The version of the collection.
    pub supplement: i32,
}

/// A mapping from character codes to CIDs, Unicode text, or both.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CMap {
    name: Option<String>,
    system_info: Option<CidSystemInfo>,
    writing_mode: Option<WritingMode>,
    codespaces: Vec<Codespace>,
    cids: Ranges<Cid>,
    undefined: Ranges<UndefinedCid>,
    /// The code length of these is always 0, because producers often get it wrong.
    text: Ranges<Text>,
    base: Option<Arc<Self>>,
    warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cid(u32);

impl Target for Cid {
    fn advanced(&self, steps: u32) -> Option<Self> {
        self.0.checked_add(steps).map(Self)
    }
}

/// The CID that every code of a `notdef` range shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UndefinedCid(u32);

impl Target for UndefinedCid {
    fn advanced(&self, _steps: u32) -> Option<Self> {
        Some(*self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Text {
    Char(char),
    /// Two or more characters.
    Long(Box<str>),
}

impl Text {
    /// Reads UTF-16BE, skipping lone surrogates. A single byte is taken as one character.
    fn from_utf16_be(bytes: &[u8]) -> Option<Self> {
        if let [byte] = bytes {
            return Some(Self::Char(char::from(*byte)));
        }
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
        let text: String = char::decode_utf16(units).filter_map(Result::ok).collect();
        Self::from_str(text.trim_start_matches('\u{FEFF}'))
    }

    fn from_str(text: &str) -> Option<Self> {
        let mut chars = text.chars();
        let first = chars.next()?;
        Some(if chars.next().is_none() {
            Self::Char(first)
        } else {
            Self::Long(text.into())
        })
    }
}

impl Target for Text {
    fn advanced(&self, steps: u32) -> Option<Self> {
        let step = |c: char| u32::from(c).checked_add(steps).and_then(char::from_u32);
        match self {
            Self::Char(c) => step(*c).map(Self::Char),
            Self::Long(text) if steps == 0 => Some(Self::Long(text.clone())),
            Self::Long(text) => {
                let last = text.chars().next_back()?;
                let mut text = String::from(text.get(..text.len() - last.len_utf8())?);
                text.push(step(last)?);
                Some(Self::Long(text.into()))
            }
        }
    }
}

/// Codes of one length, given by the lowest and highest value of each byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Codespace {
    len: u8,
    low: [u8; 4],
    high: [u8; 4],
}

impl Codespace {
    /// Every code of `len` bytes.
    const fn full(len: u8) -> Self {
        Self {
            len,
            low: [0; 4],
            high: [0xFF; 4],
        }
    }

    fn new(low: &[u8], high: &[u8]) -> Option<Self> {
        if low.len() != high.len() {
            return None;
        }
        let mut space = Self::full(code_from_bytes(low)?.1);
        for (slot, byte) in space.low.iter_mut().zip(low) {
            *slot = *byte;
        }
        for (slot, byte) in space.high.iter_mut().zip(high) {
            *slot = *byte;
        }
        Some(space)
    }

    /// Counts how many bytes at the start of `bytes` fit this range.
    fn matching_bytes(&self, bytes: &[u8]) -> u8 {
        let mut count = 0;
        for ((byte, low), high) in bytes.iter().zip(&self.low).zip(&self.high) {
            if count == self.len || !(low..=high).contains(&byte) {
                break;
            }
            count += 1;
        }
        count
    }
}

/// Reads a code of one to four bytes and returns it with its length.
fn code_from_bytes(bytes: &[u8]) -> Option<(u32, u8)> {
    let len = u8::try_from(bytes.len()).ok()?;
    if !(1..=4).contains(&len) {
        return None;
    }
    let code = bytes
        .iter()
        .fold(0, |code, &byte| (code << 8) | u32::from(byte));
    Some((code, len))
}

impl CMap {
    /// Parses a `CMap` file or the decoded contents of a `CMap` stream.
    ///
    /// Damaged parts are skipped; see [`Self::warnings`]. `source` supplies the files that the
    /// `usecmap` operator refers to.
    ///
    /// # Errors
    ///
    /// Returns [`FontError::Corrupt`] if the data contains nothing that belongs to a `CMap`.
    pub fn parse(data: &[u8], source: &dyn CMapSource) -> Result<Self, FontError> {
        Parser::new(source, 0).parse(data)
    }

    /// Loads a predefined `CMap` by name.
    ///
    /// # Errors
    ///
    /// Returns [`FontError::Unsupported`] if `source` does not have the file, and the errors of
    /// [`Self::parse`] if it is damaged.
    pub fn predefined(name: &str, source: &dyn CMapSource) -> Result<Self, FontError> {
        load(name, source, 0)?.ok_or(FontError::Unsupported("CMap that is not installed"))
    }

    /// Creates `Identity-H` or `Identity-V`, where two-byte codes are the CIDs themselves.
    #[must_use]
    pub fn identity(writing_mode: WritingMode) -> Self {
        let name = match writing_mode {
            WritingMode::Horizontal => "Identity-H",
            WritingMode::Vertical => "Identity-V",
        };
        Self {
            name: Some(name.to_owned()),
            system_info: Some(CidSystemInfo {
                registry: "Adobe".to_owned(),
                ordering: "Identity".to_owned(),
                supplement: 0,
            }),
            writing_mode: Some(writing_mode),
            codespaces: vec![Codespace::full(2)],
            cids: Ranges::single(Range {
                low: 0,
                high: 0xFFFF,
                len: 2,
                target: Cid(0),
            }),
            ..Self::default()
        }
    }

    /// Makes this `CMap` fall back to `base`, as the `/UseCMap` entry of a `CMap` stream asks.
    ///
    /// Nothing changes if the file itself already named a base with `usecmap`.
    #[must_use]
    pub fn with_base(mut self, base: Self) -> Self {
        if self.base.is_none() {
            self.adopt(base);
        }
        self
    }

    fn adopt(&mut self, base: Self) {
        for space in &base.codespaces {
            if !self.codespaces.contains(space) {
                self.codespaces.push(*space);
            }
        }
        self.base = Some(Arc::new(base));
    }

    /// Returns the name the file gives itself.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the character collection of the CIDs, if it is known.
    #[must_use]
    pub fn system_info(&self) -> Option<&CidSystemInfo> {
        self.chain().find_map(|cmap| cmap.system_info.as_ref())
    }

    /// Returns the writing mode, which is horizontal unless the file says otherwise.
    #[must_use]
    pub fn writing_mode(&self) -> WritingMode {
        self.chain()
            .find_map(|cmap| cmap.writing_mode)
            .unwrap_or_default()
    }

    /// Returns what was wrong with the file, for people to read.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// This `CMap`, then the ones it builds on.
    fn chain(&self) -> impl Iterator<Item = &Self> {
        iter::successors(Some(self), |cmap| cmap.base.as_deref())
    }

    /// Splits the next character code off a string, returning the code and its length in bytes.
    ///
    /// Invalid codes consume as many bytes as PDF 32000 section 9.7.6.3 says, so that the codes
    /// after them are read correctly. The length is 0 only if `bytes` is empty.
    #[must_use]
    pub fn next_code(&self, bytes: &[u8]) -> (u32, usize) {
        // A complete match wins. Otherwise the longest partial match does, then the shortest code.
        let len = self
            .codespaces
            .iter()
            .max_by_key(|space| {
                let matching = space.matching_bytes(bytes);
                let is_complete = matching == space.len;
                let partial = if is_complete { 0 } else { matching };
                (is_complete, partial, Reverse(space.len))
            })
            .map_or(1, |space| usize::from(space.len));
        let bytes = bytes.get(..len).unwrap_or(bytes);
        let code = code_from_bytes(bytes).map_or(0, |(code, _)| code);
        (code, bytes.len())
    }

    /// Returns the CID for `code`, or `None` if the `CMap` does not define the code.
    ///
    /// If codes of different lengths have the same number, the shortest wins; use
    /// [`Self::cid_with_len`] to be exact.
    #[must_use]
    pub fn cid(&self, code: u32) -> Option<u32> {
        (1..=4)
            .find_map(|len| self.defined_cid(code, len))
            .or_else(|| (1..=4).find_map(|len| self.undefined_cid(code, len)))
            .or_else(|| self.cid_from_text(code))
    }

    /// Returns the CID for a `code` of `len` bytes, as [`Self::next_code`] returns them.
    #[must_use]
    pub fn cid_with_len(&self, code: u32, len: usize) -> Option<u32> {
        let len = u8::try_from(len).ok()?;
        self.defined_cid(code, len)
            .or_else(|| self.undefined_cid(code, len))
            .or_else(|| self.cid_from_text(code))
    }

    fn defined_cid(&self, code: u32, len: u8) -> Option<u32> {
        let cid = self.chain().find_map(|cmap| cmap.cids.lookup(len, code));
        cid.map(|cid| cid.0)
    }

    fn undefined_cid(&self, code: u32, len: u8) -> Option<u32> {
        let cid = self
            .chain()
            .find_map(|cmap| cmap.undefined.lookup(len, code));
        cid.map(|cid| cid.0)
    }

    /// Some producers write the CIDs of an encoding `CMap` with the operators meant for text.
    fn cid_from_text(&self, code: u32) -> Option<u32> {
        if self.chain().any(|cmap| !cmap.cids.is_empty()) {
            return None;
        }
        match self.lookup_text(code)? {
            Text::Char(c) => Some(c.into()),
            Text::Long(_) => None,
        }
    }

    fn lookup_text(&self, code: u32) -> Option<Text> {
        self.chain().find_map(|cmap| cmap.text.lookup(0, code))
    }

    /// Returns the Unicode text for `code`, or `None` if the `CMap` does not give any.
    #[must_use]
    pub fn unicode(&self, code: u32) -> Option<String> {
        self.lookup_text(code).map(|text| match text {
            Text::Char(c) => c.into(),
            Text::Long(text) => text.into(),
        })
    }

    /// Returns a code whose text is exactly `character`.
    ///
    /// This looks through every range, so keep the result when asking often.
    #[must_use]
    pub fn code_for_char(&self, character: char) -> Option<u32> {
        self.chain()
            .flat_map(|cmap| cmap.text.iter())
            .filter_map(|range| match range.target {
                Text::Char(first) => {
                    let steps = u32::from(character).checked_sub(first.into())?;
                    (steps <= range.high - range.low).then(|| range.low + steps)
                }
                Text::Long(_) => None,
            })
            .find(|&code| self.lookup_text(code) == Some(Text::Char(character)))
    }

    /// Returns a code that selects `cid`, with its length in bytes.
    ///
    /// This looks through every range, so keep the result when asking often.
    #[must_use]
    pub fn code_for_cid(&self, cid: u32) -> Option<(u32, usize)> {
        self.chain()
            .flat_map(|cmap| cmap.cids.iter())
            .filter_map(|range| {
                let steps = cid.checked_sub(range.target.0)?;
                (steps <= range.high - range.low).then(|| (range.low + steps, range.len))
            })
            .find(|&(code, len)| self.defined_cid(code, len) == Some(cid))
            .map(|(code, len)| (code, len.into()))
    }
}

/// Loads a `CMap` by name, or returns `None` if there is no such file.
fn load(name: &str, source: &dyn CMapSource, depth: usize) -> Result<Option<CMap>, FontError> {
    match name {
        "Identity-H" => Ok(Some(CMap::identity(WritingMode::Horizontal))),
        "Identity-V" => Ok(Some(CMap::identity(WritingMode::Vertical))),
        _ => source
            .cmap(name)
            .map(|data| Parser::new(source, depth).parse(&data))
            .transpose(),
    }
}

/// One operand of a mapping section.
enum Operand<'a> {
    Bytes(Vec<u8>),
    Number(i64),
    Name(&'a [u8]),
    Array(Vec<Self>),
}

struct Parser<'s> {
    source: &'s dyn CMapSource,
    depth: usize,
    cmap: CMap,
    cids: RangesBuilder<Cid>,
    undefined: RangesBuilder<UndefinedCid>,
    text: RangesBuilder<Text>,
    /// The length of the longest code in any mapping.
    longest_code: u8,
}

impl<'s> Parser<'s> {
    fn new(source: &'s dyn CMapSource, depth: usize) -> Self {
        Self {
            source,
            depth,
            cmap: CMap::default(),
            cids: RangesBuilder::new(),
            undefined: RangesBuilder::new(),
            text: RangesBuilder::new(),
            longest_code: 0,
        }
    }

    fn warn(&mut self, message: impl Into<String>) {
        if self.cmap.warnings.len() < MAX_WARNINGS {
            self.cmap.warnings.push(message.into());
        }
    }

    fn parse(mut self, data: &[u8]) -> Result<CMap, FontError> {
        let mut lexer = Lexer::new(data);
        let mut last_name: Option<&[u8]> = None;
        let mut info = CidSystemInfo::default();
        while let Some(token) = lexer.next() {
            let word = match token {
                Token::Name(name) => {
                    self.header_entry(name, &mut lexer, &mut info);
                    last_name = Some(name);
                    continue;
                }
                Token::Word(word) => word,
                _ => continue,
            };
            match word {
                b"usecmap" => {
                    if let Some(name) = last_name {
                        self.use_cmap(&String::from_utf8_lossy(name));
                    }
                }
                b"begincodespacerange" => self.codespace_ranges(&mut lexer),
                b"begincidchar" => {
                    self.section(&mut lexer, |this, [code, cid]| this.cid(&code, &code, &cid));
                }
                b"begincidrange" => {
                    self.section(&mut lexer, |this, [low, high, cid]| {
                        this.cid(&low, &high, &cid)
                    });
                }
                b"beginnotdefchar" => {
                    self.section(&mut lexer, |this, [code, cid]| {
                        this.undefined_cid(&code, &code, &cid)
                    });
                }
                b"beginnotdefrange" => {
                    self.section(&mut lexer, |this, [low, high, cid]| {
                        this.undefined_cid(&low, &high, &cid)
                    });
                }
                b"beginbfchar" => {
                    self.section(&mut lexer, |this, [code, text]| {
                        this.text(&code, &code, &text)
                    });
                }
                b"beginbfrange" => {
                    self.section(&mut lexer, |this, [low, high, text]| {
                        this.text(&low, &high, &text)
                    });
                }
                _ => {}
            }
        }
        if !info.ordering.is_empty() {
            self.cmap.system_info = Some(info);
        }
        self.finish()
    }

    fn finish(mut self) -> Result<CMap, FontError> {
        if self.cmap.codespaces.is_empty() {
            if self.longest_code > 0 {
                self.warn("the CMap does not say how long its codes are");
                self.cmap
                    .codespaces
                    .push(Codespace::full(self.longest_code));
            } else if self.cmap.name.is_none() && self.cmap.base.is_none() {
                return Err(FontError::Corrupt("no CMap found in the data"));
            }
        }
        self.cmap.cids = self.cids.finish();
        self.cmap.undefined = self.undefined.finish();
        self.cmap.text = self.text.finish();
        Ok(self.cmap)
    }

    /// Reads the value after a key such as `/WMode`, if the key means something here.
    fn header_entry(&mut self, key: &[u8], lexer: &mut Lexer<'_>, info: &mut CidSystemInfo) {
        if !matches!(
            key,
            b"CMapName" | b"WMode" | b"Registry" | b"Ordering" | b"Supplement"
        ) {
            return;
        }
        let start = lexer.offset();
        match (key, lexer.next()) {
            (b"CMapName", Some(Token::Name(name))) => {
                self.cmap.name = Some(String::from_utf8_lossy(name).into_owned());
            }
            (b"WMode", Some(Token::Int(mode))) => {
                self.cmap.writing_mode = Some(if mode == 1 {
                    WritingMode::Vertical
                } else {
                    WritingMode::Horizontal
                });
            }
            (b"Registry", Some(Token::Str(text))) => {
                info.registry = String::from_utf8_lossy(&text).into_owned();
            }
            (b"Registry", Some(Token::Name(text))) => {
                info.registry = String::from_utf8_lossy(text).into_owned();
            }
            (b"Ordering", Some(Token::Str(text))) => {
                info.ordering = String::from_utf8_lossy(&text).into_owned();
            }
            (b"Ordering", Some(Token::Name(text))) => {
                info.ordering = String::from_utf8_lossy(text).into_owned();
            }
            (b"Supplement", Some(Token::Int(number))) => {
                info.supplement = i32::try_from(number).unwrap_or_default();
            }
            _ => lexer.seek(start),
        }
    }

    fn use_cmap(&mut self, name: &str) {
        if self.cmap.base.is_some() {
            return;
        }
        if self.depth >= MAX_NESTING {
            self.warn("too many CMaps build on each other");
            return;
        }
        match load(name, self.source, self.depth + 1) {
            Ok(Some(base)) => self.cmap.adopt(base),
            Ok(None) => self.warn(format!("the CMap {name} is not installed")),
            Err(error) => self.warn(format!("the CMap {name} cannot be used: {error}")),
        }
    }

    /// Reads groups of `N` operands until the section ends, and hands each to `add`.
    fn section<const N: usize>(
        &mut self,
        lexer: &mut Lexer<'_>,
        add: impl Fn(&mut Self, [Operand<'_>; N]) -> Option<()>,
    ) {
        let mut bad = 0_usize;
        while let Some(operands) = operands(lexer) {
            if add(self, operands).is_none() {
                bad += 1;
            }
        }
        if bad > 0 {
            self.warn(format!("skipped {bad} damaged mappings"));
        }
    }

    fn codespace_ranges(&mut self, lexer: &mut Lexer<'_>) {
        self.section(lexer, |this, [low, high]| {
            let (Operand::Bytes(low), Operand::Bytes(high)) = (low, high) else {
                return None;
            };
            let space = Codespace::new(&low, &high)?;
            if this.cmap.codespaces.len() < MAX_CODESPACES && !this.cmap.codespaces.contains(&space)
            {
                this.cmap.codespaces.push(space);
            }
            Some(())
        });
    }

    /// Reads the first and last code of a range.
    fn code_range(&mut self, low: &Operand<'_>, high: &Operand<'_>) -> Option<(u32, u32, u8)> {
        let (Operand::Bytes(low), Operand::Bytes(high)) = (low, high) else {
            return None;
        };
        let (low, len) = code_from_bytes(low)?;
        let (high, _) = code_from_bytes(high)?;
        if low > high {
            return None;
        }
        self.longest_code = self.longest_code.max(len);
        Some((low, high, len))
    }

    fn cid(&mut self, low: &Operand<'_>, high: &Operand<'_>, cid: &Operand<'_>) -> Option<()> {
        let Operand::Number(cid) = cid else {
            return None;
        };
        let target = Cid(u32::try_from(*cid).ok()?);
        let (low, high, len) = self.code_range(low, high)?;
        self.cids.insert(Range {
            low,
            high,
            len,
            target,
        });
        Some(())
    }

    fn undefined_cid(
        &mut self,
        low: &Operand<'_>,
        high: &Operand<'_>,
        cid: &Operand<'_>,
    ) -> Option<()> {
        let Operand::Number(cid) = cid else {
            return None;
        };
        let target = UndefinedCid(u32::try_from(*cid).ok()?);
        let (low, high, len) = self.code_range(low, high)?;
        self.undefined.insert(Range {
            low,
            high,
            len,
            target,
        });
        Some(())
    }

    fn text(&mut self, low: &Operand<'_>, high: &Operand<'_>, text: &Operand<'_>) -> Option<()> {
        let (low, high, _) = self.code_range(low, high)?;
        if let Operand::Array(items) = text {
            for (code, item) in (low..=high).zip(items) {
                self.insert_text(code, code, text_target(item));
            }
        } else {
            self.insert_text(low, high, Some(text_target(text)?));
        }
        Some(())
    }

    fn insert_text(&mut self, low: u32, high: u32, target: Option<Text>) {
        let (low, target) = match target {
            // U+0000 is how producers say that a glyph has no text.
            Some(Text::Char('\0')) if low < high => (low + 1, Text::Char('\u{1}')),
            Some(Text::Char('\0')) | None => return,
            Some(target) => (low, target),
        };
        self.text.insert(Range {
            low,
            high,
            len: 0,
            target,
        });
    }
}

fn text_target(operand: &Operand<'_>) -> Option<Text> {
    match operand {
        Operand::Bytes(bytes) => Text::from_utf16_be(bytes),
        Operand::Name(name) => {
            let text = encoding::glyph_name_to_unicode_lenient(str_or_empty(name))?;
            Text::from_str(&text)
        }
        Operand::Number(_) | Operand::Array(_) => None,
    }
}

fn str_or_empty(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap_or_default()
}

/// Reads `N` operands. At an operator or the end it stops in front of it and returns `None`.
fn operands<'a, const N: usize>(lexer: &mut Lexer<'a>) -> Option<[Operand<'a>; N]> {
    let mut operands = Vec::with_capacity(N);
    while operands.len() < N {
        let start = lexer.offset();
        let token = lexer.next()?;
        if token == Token::Word(b"[") {
            operands.push(Operand::Array(array_items(lexer)));
        } else if let Some(operand) = simple_operand(token) {
            operands.push(operand);
        } else {
            lexer.seek(start);
            return None;
        }
    }
    operands.try_into().ok()
}

fn array_items<'a>(lexer: &mut Lexer<'a>) -> Vec<Operand<'a>> {
    let mut items = Vec::new();
    loop {
        let start = lexer.offset();
        match lexer.next() {
            None | Some(Token::Word(b"]")) => return items,
            Some(token) => {
                let Some(item) = simple_operand(token) else {
                    lexer.seek(start);
                    return items;
                };
                items.push(item);
            }
        }
    }
}

fn simple_operand(token: Token<'_>) -> Option<Operand<'_>> {
    match token {
        Token::Str(bytes) => Some(Operand::Bytes(bytes)),
        Token::Int(number) => Some(Operand::Number(number)),
        Token::Name(name) => Some(Operand::Name(name)),
        Token::Word(_) | Token::Real(_) => None,
    }
}

/// Writes the `ToUnicode` `CMap` that gives each code its text.
///
/// `code_len` is the number of bytes in every code: 1 for simple fonts and 2 for composite fonts
/// with an `Identity` encoding. Codes that do not fit and empty texts are left out.
#[must_use]
pub fn write_to_unicode(map: &BTreeMap<u32, String>, code_len: usize) -> Vec<u8> {
    /// Codes that differ in their last byte only, with texts that count up along with them.
    struct Run<'a> {
        low: u32,
        high: u32,
        text: &'a str,
        /// The text as one character, if it is just one.
        first: Option<char>,
    }

    let code_len = code_len.clamp(1, 4);
    let last_code = u32::MAX >> (32 - 8 * code_len);
    let mut runs: Vec<Run<'_>> = Vec::new();
    for (&code, text) in map.range(..=last_code) {
        let mut chars = text.chars();
        let first = match (chars.next(), chars.next()) {
            (None, _) => continue,
            (first, None) => first,
            _ => None,
        };
        if let (Some(run), Some(character)) = (runs.last_mut(), first) {
            let steps = code - run.low;
            let continues = code == run.high + 1
                && code >> 8 == run.low >> 8
                && run.first.is_some_and(|start| {
                    let start = u32::from(start);
                    start + steps == u32::from(character) && (start & 0xFF) + steps <= 0xFF
                });
            if continues {
                run.high = code;
                continue;
            }
        }
        runs.push(Run {
            low: code,
            high: code,
            text,
            first,
        });
    }

    let digits = code_len * 2;
    let mut out = format!(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n\
         <{:0digits$X}> <{last_code:0digits$X}>\n\
         endcodespacerange\n",
        0,
    );
    let (chars, ranges): (Vec<Run<'_>>, Vec<Run<'_>>) =
        runs.into_iter().partition(|run| run.low == run.high);
    for block in chars.chunks(MAX_BLOCK) {
        out.push_str(&format!("{} beginbfchar\n", block.len()));
        for run in block {
            let text = utf16_hex(run.text);
            out.push_str(&format!("<{:0digits$X}> <{text}>\n", run.low));
        }
        out.push_str("endbfchar\n");
    }
    for block in ranges.chunks(MAX_BLOCK) {
        out.push_str(&format!("{} beginbfrange\n", block.len()));
        for run in block {
            let text = utf16_hex(run.text);
            out.push_str(&format!(
                "<{:0digits$X}> <{:0digits$X}> <{text}>\n",
                run.low, run.high
            ));
        }
        out.push_str("endbfrange\n");
    }
    out.push_str(
        "endcmap\n\
         CMapName currentdict /CMap defineresource pop\n\
         end\n\
         end\n",
    );
    out.into_bytes()
}

fn utf16_hex(text: &str) -> String {
    text.encode_utf16()
        .map(|unit| format!("{unit:04X}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Files(Vec<(&'static str, &'static str)>);

    impl CMapSource for Files {
        fn cmap(&self, name: &str) -> Option<Cow<'_, [u8]>> {
            let (_, text) = self.0.iter().find(|(file, _)| *file == name)?;
            Some(Cow::Borrowed(text.as_bytes()))
        }
    }

    fn parse(text: &str) -> CMap {
        CMap::parse(text.as_bytes(), &NoCMaps).unwrap()
    }

    const MIXED: &str = "
        /CIDInit /ProcSet findresource begin 12 dict begin begincmap
        /CIDSystemInfo 3 dict dup begin
          /Registry (Adobe) def /Ordering (Japan1) def /Supplement 2 def end def
        /CMapName /Test-V def /CMapVersion 1 def /WMode 1 def
        2 begincodespacerange <00> <80> <8140> <9FFC> endcodespacerange
        1 beginnotdefrange <00> <1F> 231 endnotdefrange
        2 begincidrange <20> <7E> 231 <8140> <817E> 633 endcidrange
        1 begincidchar <8180> 9 endcidchar
        endcmap CMapName currentdict /CMap defineresource pop end end";

    #[test]
    fn reads_header_and_cid_mappings() {
        let cmap = parse(MIXED);
        assert_eq!(cmap.name(), Some("Test-V"));
        assert_eq!(cmap.writing_mode(), WritingMode::Vertical);
        let info = cmap.system_info().unwrap();
        assert_eq!(
            (&*info.registry, &*info.ordering, info.supplement),
            ("Adobe", "Japan1", 2)
        );
        assert_eq!(cmap.cid(0x20), Some(231));
        assert_eq!(cmap.cid(0x05), Some(231));
        assert_eq!(cmap.cid(0x06), Some(231));
        assert_eq!(cmap.cid(0x8141), Some(634));
        assert_eq!(cmap.cid(0x8180), Some(9));
        assert_eq!(cmap.cid(0x817F), None);
        assert_eq!(cmap.cid_with_len(0x20, 2), None);
        assert_eq!(cmap.code_for_cid(634), Some((0x8141, 2)));
        assert!(cmap.warnings().is_empty());
    }

    #[test]
    fn splits_strings_by_codespace() {
        let cmap = parse(MIXED);
        assert_eq!(cmap.next_code(b"A\x81\x40"), (0x41, 1));
        assert_eq!(cmap.next_code(b"\x81\x40A"), (0x8140, 2));
        // The second byte is wrong, but the first belongs to a two-byte range.
        assert_eq!(cmap.next_code(b"\x81\x20A"), (0x8120, 2));
        // No range starts with this byte, so the shortest length is used.
        assert_eq!(cmap.next_code(b"\xFFA"), (0xFF, 1));
        assert_eq!(cmap.next_code(b"\x81"), (0x81, 1));
        assert_eq!(cmap.next_code(b""), (0, 0));
    }

    #[test]
    fn identity_maps_two_byte_codes_to_themselves() {
        let cmap = CMap::identity(WritingMode::Vertical);
        assert_eq!(cmap.next_code(b"\x12\x34\x56"), (0x1234, 2));
        assert_eq!(cmap.cid(0x1234), Some(0x1234));
        assert_eq!(cmap.cid(0x1_0000), None);
        assert_eq!(cmap.writing_mode(), WritingMode::Vertical);
        assert_eq!(cmap.unicode(0x41), None);
        assert_eq!(CMap::predefined("Identity-V", &NoCMaps).unwrap(), cmap);
        assert!(CMap::predefined("GBK-EUC-H", &NoCMaps).is_err());
    }

    #[test]
    fn reads_text_mappings() {
        let cmap = parse(
            "1 begincodespacerange <0000> <FFFF> endcodespacerange
             4 beginbfchar <0001> <0041> <0002> <00660066> <0003> <D83DDE00> <0004> /Euro
             endbfchar
             3 beginbfrange <0010> <0012> <0061>
             <0020> <0022> [<0078> /yen <00660069>]
             <0030> <0032> <00660061> endbfrange",
        );
        let text = |code| cmap.unicode(code);
        assert_eq!(text(1).as_deref(), Some("A"));
        assert_eq!(text(2).as_deref(), Some("ff"));
        assert_eq!(text(3).as_deref(), Some("\u{1F600}"));
        assert_eq!(text(4).as_deref(), Some("\u{20AC}"));
        assert_eq!(text(0x12).as_deref(), Some("c"));
        assert_eq!(text(0x13), None);
        assert_eq!(text(0x21).as_deref(), Some("\u{A5}"));
        assert_eq!(text(0x22).as_deref(), Some("fi"));
        assert_eq!(text(0x32).as_deref(), Some("fc"));
        assert_eq!(cmap.code_for_char('b'), Some(0x11));
        assert_eq!(cmap.code_for_char('f'), None);
    }

    #[test]
    fn null_means_no_text() {
        let cmap = parse(
            "1 beginbfrange <0000> <FFFF> <0000> endbfrange 1 beginbfchar <0041> <0000> endbfchar",
        );
        assert_eq!(cmap.unicode(0), None);
        assert_eq!(cmap.unicode(0x42).as_deref(), Some("B"));
        // A code point in the surrogate range is not a character.
        assert_eq!(cmap.unicode(0xD800), None);
        // Without a codespace the length comes from the codes.
        assert_eq!(cmap.next_code(b"\x00\x42").1, 2);
    }

    #[test]
    fn usecmap_inherits_and_overrides() {
        let files = Files(vec![
            (
                "Base",
                "1 begincodespacerange <00> <FF> endcodespacerange
                 1 begincidrange <00> <FF> 100 endcidrange",
            ),
            ("Loop", "/Loop usecmap /CMapName /Loop def"),
        ]);
        let text = b"/Base usecmap 1 begincidchar <41> 7 endcidchar";
        let cmap = CMap::parse(text, &files).unwrap();
        assert_eq!(cmap.cid(0x41), Some(7));
        assert_eq!(cmap.cid(0x42), Some(166));
        assert_eq!(cmap.code_for_cid(165), None);
        assert_eq!(cmap.next_code(b"AB"), (0x41, 1));

        // A file that uses itself stops at the nesting limit.
        assert!(CMap::parse(b"/Loop usecmap", &files).is_ok());
        let missing = CMap::parse(b"/CMapName /X def /Nowhere usecmap /Base usecmap", &files);
        let missing = missing.unwrap();
        assert_eq!(missing.warnings().len(), 1);
        assert_eq!(missing.cid(0), Some(100));
        let merged = parse("1 begincidchar <42> 1 endcidchar")
            .with_base(CMap::predefined("Base", &files).unwrap());
        assert_eq!((merged.cid(0x42), merged.cid(0x41)), (Some(1), Some(165)));
    }

    #[test]
    fn hostile_input_neither_panics_nor_grows() {
        assert!(CMap::parse(b"", &NoCMaps).is_err());
        assert!(CMap::parse(b"\xFF(((<<<[[[", &NoCMaps).is_err());
        for text in [
            "1 begincidrange <00000000> <FFFFFFFF> 4294967295 endcidrange",
            "1 begincidrange <00> <FF> -1 <0000000000> <00> 1 <FF> <00> 1 <41> <42> 5 endcidrange",
            "1 beginbfrange <00000000> <FFFFFFFF> <0041> <00> <01> [<41>",
            "1 beginbfrange <00> <FF> [ endbfrange 1 beginbfchar <41> <42> endbfchar",
            "1 beginbfrange <00> <10> [[[[ 1 beginbfchar <41>",
            "1 begincodespacerange <00> <FFFF> <> <> <41> <42",
        ] {
            let Ok(cmap) = CMap::parse(text.as_bytes(), &NoCMaps) else {
                continue;
            };
            for code in [0, 1, 0x41, 0xFF, u32::MAX] {
                let _ = (cmap.cid(code), cmap.unicode(code));
                let _ = (cmap.code_for_cid(code), cmap.code_for_char('\u{10FFFF}'));
            }
            let _ = cmap.next_code(&[0xFF; 8]);
        }
    }

    #[test]
    fn written_maps_read_back_the_same() {
        let mut map: BTreeMap<u32, String> = (0x20..0x7F)
            .map(|code| (code, char::from_u32(code).unwrap().to_string()))
            .collect();
        map.insert(0xF0, "ffi".to_owned());
        map.insert(0x1F0, "\u{1F600}".to_owned());
        map.insert(0x1F1, "\u{1F601}".to_owned());
        // This run crosses the last byte of both the codes and the characters.
        map.extend((0x2F0..0x310).map(|code| (code, char::from_u32(code + 8).unwrap().into())));
        let bytes = write_to_unicode(&map, 2);
        let cmap = CMap::parse(&bytes, &NoCMaps).unwrap();
        for code in 0..0x400 {
            assert_eq!(cmap.unicode(code).as_ref(), map.get(&code), "{code:#x}");
        }
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("<0020> <007E> <0020>"));
        assert!(text.contains("<01F0> <01F1> <D83DDE00>"));

        // Codes that do not fit into one byte are left out.
        let short = String::from_utf8(write_to_unicode(&map, 1)).unwrap();
        assert!(short.contains("<00> <FF>") && !short.contains("D83D"));
    }

    #[test]
    fn bundled_cjk_cmaps_resolve_and_map_codes_to_cids() {
        let cases: &[(&str, &[u8], WritingMode, &str)] = &[
            (
                "90ms-RKSJ-H",
                &[0x82, 0xA0],
                WritingMode::Horizontal,
                "Japan1",
            ),
            (
                "90ms-RKSJ-V",
                &[0x82, 0xA0],
                WritingMode::Vertical,
                "Japan1",
            ),
            (
                "UniJIS-UTF16-H",
                &[0x30, 0x42],
                WritingMode::Horizontal,
                "Japan1",
            ),
            (
                "UniJIS-UTF8-H",
                "\u{3042}".as_bytes(),
                WritingMode::Horizontal,
                "Japan1",
            ),
            ("GBK-EUC-H", &[0xB0, 0xA1], WritingMode::Horizontal, "GB1"),
            (
                "UniGB-UTF16-H",
                &[0x4E, 0x2D],
                WritingMode::Horizontal,
                "GB1",
            ),
            ("ETen-B5-H", &[0xA4, 0x40], WritingMode::Horizontal, "CNS1"),
            (
                "UniCNS-UTF16-H",
                &[0x4E, 0x2D],
                WritingMode::Horizontal,
                "CNS1",
            ),
            (
                "KSCms-UHC-H",
                &[0xB0, 0xA1],
                WritingMode::Horizontal,
                "Korea1",
            ),
            (
                "UniKS-UTF16-H",
                &[0xAC, 0x00],
                WritingMode::Horizontal,
                "Korea1",
            ),
        ];
        for &(name, sample, mode, ordering) in cases {
            let cmap =
                CMap::predefined(name, &BundledCMaps).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert!(cmap.warnings().is_empty(), "{name}: {:?}", cmap.warnings());
            assert_eq!(cmap.writing_mode(), mode, "{name}");
            let info = cmap.system_info().expect(name);
            assert_eq!(info.ordering, ordering, "{name}");
            let (code, len) = cmap.next_code(sample);
            assert_eq!(len, sample.len(), "{name}");
            let cid = cmap.cid_with_len(code, len).expect(name);
            assert!(cid > 0, "{name} mapped {sample:02X?} to CID 0");
        }

        for (ucs2_name, uni_name, sample_char) in [
            ("Adobe-Japan1-UCS2", "UniJIS-UTF16-H", '\u{3042}'),
            ("Adobe-GB1-UCS2", "UniGB-UTF16-H", '\u{4E2D}'),
            ("Adobe-CNS1-UCS2", "UniCNS-UTF16-H", '\u{4E2D}'),
            ("Adobe-Korea1-UCS2", "UniKS-UTF16-H", '\u{AC00}'),
        ] {
            let enc = CMap::predefined(uni_name, &BundledCMaps).expect(uni_name);
            let cid = enc.cid_with_len(u32::from(sample_char), 2).expect(uni_name);
            let to_uni = CMap::predefined(ucs2_name, &BundledCMaps).expect(ucs2_name);
            assert!(to_uni.warnings().is_empty(), "{ucs2_name}");
            assert_eq!(
                to_uni.unicode(cid).as_deref(),
                Some(sample_char.encode_utf8(&mut [0; 4]) as &str),
                "{ucs2_name} CID {cid}"
            );
        }
    }
}
