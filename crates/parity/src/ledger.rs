//! The coverage ledger: one row in `parity/api.tsv` for everything `MuPDF` offers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::tsv;

const COLUMNS: [&str; 6] = ["name", "header", "phase", "status", "rust_item", "reason"];

/// Prefixes of the names that belong to `MuPDF`'s public interface.
const PREFIXES: [&str; 9] = [
    "fz_", "pdf_", "xps_", "svg_", "ucdn_", "pkcs7_", "mu_", "Memento_", "so_",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Todo,
    Done,
    Na,
}

impl FromStr for Status {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "todo" => Ok(Self::Todo),
            "done" => Ok(Self::Done),
            "na" => Ok(Self::Na),
            _ => Err(format!("unknown status '{text}'")),
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Todo => "todo",
            Self::Done => "done",
            Self::Na => "na",
        })
    }
}

/// One `MuPDF` function, command, flag, format, or binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) name: String,
    /// Header path below `include/mupdf`, or the kind of a row that is not a function.
    pub(crate) header: String,
    pub(crate) phase: u8,
    pub(crate) status: Status,
    /// What does the same job in `RuPDF`. Until the row is done, where it is planned.
    pub(crate) rust_item: String,
    pub(crate) reason: String,
}

/// Indexed symbols and modules defined across workspace crates and language bindings.
#[derive(Debug, Default)]
pub(crate) struct SymbolIndex {
    crates: HashMap<String, CrateSymbols>,
    bindings: HashMap<String, HashSet<String>>,
}

#[derive(Debug, Default)]
struct CrateSymbols {
    symbols: HashSet<String>,
    modules: HashSet<String>,
}

/// Lightweight lexical token produced after stripping comments and string literals.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Punct(char),
    Newline,
}

impl SymbolIndex {
    /// Scans `root/crates` and `root/bindings` to index all real Rust and binding symbols.
    pub(crate) fn scan(root: &Path) -> Result<Self, String> {
        let mut index = Self::default();
        let crates_dir = root.join("crates");
        if crates_dir.is_dir() {
            index.scan_crates(&crates_dir)?;
        }
        let bindings_dir = root.join("bindings");
        if bindings_dir.is_dir() {
            index.scan_bindings(root, &bindings_dir)?;
        }
        Ok(index)
    }

    fn scan_crates(&mut self, crates_dir: &Path) -> Result<(), String> {
        let describe = |error| format!("cannot list {}: {error}", crates_dir.display());
        for entry in fs::read_dir(crates_dir).map_err(describe)? {
            let entry = entry.map_err(describe)?;
            if !entry.file_type().map_err(describe)?.is_dir() {
                continue;
            }
            let crate_dir = entry.path();
            let manifest = crate_dir.join("Cargo.toml");
            if !manifest.is_file() {
                continue;
            }
            let manifest_text = fs::read_to_string(&manifest)
                .map_err(|error| format!("cannot read {}: {error}", manifest.display()))?;
            let Some(crate_name) = parse_package_name(&manifest_text) else {
                continue;
            };
            let mut info = CrateSymbols::default();
            let src_dir = crate_dir.join("src");
            if src_dir.is_dir() {
                let mut files = Vec::new();
                collect_files(&src_dir, &["rs"], &mut files)?;
                for path in files {
                    if let Ok(rel) = path.strip_prefix(&src_dir) {
                        for ancestor in rel.parent().into_iter().flat_map(Path::components) {
                            if let Some(name) = ancestor.as_os_str().to_str()
                                && is_valid_ident(name)
                            {
                                info.modules.insert(name.to_owned());
                            }
                        }
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                            && !matches!(stem, "lib" | "main" | "mod")
                            && is_valid_ident(stem)
                        {
                            info.modules.insert(stem.to_owned());
                        }
                    }
                    let source = fs::read_to_string(&path)
                        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                    index_rust_source(&source, &mut info);
                }
            }
            self.crates.insert(crate_name, info);
        }
        Ok(())
    }

    fn scan_bindings(&mut self, root: &Path, bindings_dir: &Path) -> Result<(), String> {
        const EXTS: [&str; 8] = ["h", "hpp", "cs", "py", "pyi", "java", "ts", "rs"];
        let mut files = Vec::new();
        collect_files(bindings_dir, &EXTS, &mut files)?;
        for path in files {
            let ext = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let source = fs::read_to_string(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            let symbols = index_binding_source(&source, &ext);
            self.bindings.insert(rel, symbols);
        }
        Ok(())
    }

    /// Verifies that `item` resolves to a real crate/file and symbol identifier in this index.
    pub(crate) fn verify_item(&self, item: &str) -> Result<(), String> {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            return Err("empty rust_item".to_owned());
        }
        if trimmed.chars().any(char::is_whitespace) {
            return Err(format!(
                "rust_item '{trimmed}' must be a concrete symbol path, not prose"
            ));
        }
        if trimmed.starts_with("bindings/") {
            let Some((rel_path, symbol_path)) = trimmed.split_once("::") else {
                return Err(format!(
                    "binding rust_item '{trimmed}' must include '::<Symbol>'"
                ));
            };
            let Some(file_symbols) = self.bindings.get(rel_path) else {
                return Err(format!(
                    "binding file '{rel_path}' not found in repository (from '{trimmed}')"
                ));
            };
            let segments: Vec<&str> = symbol_path.split("::").collect();
            if segments.is_empty() || segments.iter().any(|seg| !is_valid_ident(seg)) {
                return Err(format!(
                    "binding rust_item '{trimmed}' has invalid symbol segment"
                ));
            }
            for segment in segments {
                if !file_symbols.contains(segment) {
                    return Err(format!(
                        "binding symbol '{segment}' not defined in '{rel_path}' (from '{trimmed}')"
                    ));
                }
            }
            return Ok(());
        }

        let segments: Vec<&str> = trimmed.split("::").collect();
        if segments.len() < 2 {
            return Err(format!(
                "rust_item '{trimmed}' must specify at least '<crate>::<symbol>'"
            ));
        }
        if segments.iter().any(|seg| !is_valid_ident(seg)) {
            return Err(format!(
                "rust_item '{trimmed}' contains an invalid Rust identifier"
            ));
        }
        let crate_name = segments[0];
        let Some(info) = self.crates.get(crate_name) else {
            return Err(format!(
                "crate '{crate_name}' not found under crates/ (from '{trimmed}')"
            ));
        };
        let last_index = segments.len() - 1;
        for (index, segment) in segments.iter().enumerate().skip(1) {
            if index == last_index {
                if !info.symbols.contains(*segment) {
                    return Err(format!(
                        "symbol '{segment}' not defined in crate '{crate_name}' (from '{trimmed}')"
                    ));
                }
            } else if !info.symbols.contains(*segment) && !info.modules.contains(*segment) {
                return Err(format!(
                    "module or symbol '{segment}' not found in crate '{crate_name}' (from '{trimmed}')"
                ));
            }
        }
        Ok(())
    }
}

fn is_valid_ident(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn parse_package_name(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for raw_line in manifest.lines() {
        let line = raw_line
            .split_once('#')
            .map_or(raw_line, |(head, _)| head)
            .trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_package = line == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = line.strip_prefix("name")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let quoted = value.trim();
            if let Some(inner) = quoted.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                return Some(inner.replace('-', "_"));
            }
        }
    }
    None
}

fn collect_files(
    folder: &Path,
    extensions: &[&str],
    found: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let describe = |error| format!("cannot list {}: {error}", folder.display());
    for entry in fs::read_dir(folder).map_err(describe)? {
        let entry = entry.map_err(describe)?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(describe)?;
        if file_type.is_dir() {
            collect_files(&path, extensions, found)?;
        } else if file_type.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    extensions
                        .iter()
                        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
                })
        {
            found.push(path);
        }
    }
    Ok(())
}

/// Strips `//` and `/* ... */` comments as well as string literals.
fn strip_c_style(source: &str, rust_raw_strings: bool, js_strings: bool) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(len);
            out.push(' ');
            continue;
        }
        if rust_raw_strings
            && b == b'r'
            && (i == 0 || !is_word(char::from(bytes[i - 1])))
            && let Some(end) = skip_rust_raw_string(bytes, i)
        {
            out.push(' ');
            i = end;
            continue;
        }
        if b == b'"' || (js_strings && (b == b'\'' || b == b'`')) {
            let quote = b;
            i += 1;
            while i < len && bytes[i] != quote {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else {
                    if quote == b'`' && bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            i = (i + 1).min(len);
            out.push(' ');
            continue;
        }
        if !js_strings && b == b'\'' {
            if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                out.push(' ');
                i += 4;
                continue;
            }
            if i + 2 < len && bytes[i + 1] != b'\n' && bytes[i + 2] == b'\'' {
                out.push(' ');
                i += 3;
                continue;
            }
        }
        if b.is_ascii() {
            out.push(char::from(b));
        } else {
            out.push(' ');
        }
        i += 1;
    }
    out
}

fn skip_rust_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start + 1;
    let mut hashes = 0_usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'"' {
            let mut matched = 0_usize;
            while matched < hashes && bytes.get(j + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(j + 1 + hashes);
            }
        }
        j += 1;
    }
    Some(bytes.len())
}

/// Strips `#` comments and Python single/double/triple-quoted string literals.
fn strip_python(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if (b == b'"' || b == b'\'') && i + 2 < len && bytes[i + 1] == b && bytes[i + 2] == b {
            let q = b;
            i += 3;
            while i + 2 < len && !(bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q) {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            i = (i + 3).min(len);
            out.push(' ');
            continue;
        }
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len && bytes[i] != q && bytes[i] != b'\n' {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else {
                    i += 1;
                }
            }
            if i < len && bytes[i] == q {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if b.is_ascii() {
            out.push(char::from(b));
        } else {
            out.push(' ');
        }
        i += 1;
    }
    out
}

fn tokenize(cleaned: &str) -> Vec<Token> {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            tokens.push(Token::Newline);
            i += 1;
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if let Some(word) = cleaned.get(start..i) {
                tokens.push(Token::Ident(word.to_owned()));
            }
        } else if b.is_ascii_whitespace() {
            i += 1;
        } else {
            tokens.push(Token::Punct(char::from(b)));
            i += 1;
        }
    }
    tokens
}

fn non_newline_tokens(tokens: &[Token]) -> Vec<&Token> {
    tokens
        .iter()
        .filter(|tok| !matches!(tok, Token::Newline))
        .collect()
}

fn index_rust_source(source: &str, info: &mut CrateSymbols) {
    let cleaned = strip_c_style(source, true, false);
    let raw_tokens = tokenize(&cleaned);
    let toks = non_newline_tokens(&raw_tokens);
    let len = toks.len();
    let mut i = 0;
    while i < len {
        match toks[i] {
            Token::Ident(word) if word == "mod" => {
                if let Some(Token::Ident(name)) = toks.get(i + 1) {
                    info.modules.insert(name.clone());
                }
            }
            Token::Ident(word)
                if matches!(
                    word.as_str(),
                    "fn" | "struct" | "enum" | "trait" | "type" | "const" | "static"
                ) =>
            {
                if let Some(Token::Ident(name)) = toks.get(i + 1)
                    && name != "_"
                {
                    info.symbols.insert(name.clone());
                    if word == "enum" {
                        index_rust_enum_variants(&toks, i + 2, &mut info.symbols);
                    }
                }
            }
            Token::Ident(word) if word == "macro_rules" => {
                if matches!(toks.get(i + 1), Some(Token::Punct('!')))
                    && let Some(Token::Ident(name)) = toks.get(i + 2)
                {
                    info.symbols.insert(name.clone());
                }
            }
            Token::Ident(word) if word == "pub" => {
                let mut j = i + 1;
                if matches!(toks.get(j), Some(Token::Punct('('))) {
                    let mut depth = 1_usize;
                    j += 1;
                    while j < len && depth > 0 {
                        match toks[j] {
                            Token::Punct('(') => depth += 1,
                            Token::Punct(')') => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                }
                if matches!(toks.get(j), Some(Token::Ident(u)) if u == "use") {
                    index_rust_pub_use(&toks, j + 1, &mut info.symbols);
                }
            }
            _ => {}
        }
        i += 1;
    }
}

fn index_rust_enum_variants(toks: &[&Token], mut start: usize, symbols: &mut HashSet<String>) {
    let len = toks.len();
    while start < len {
        match toks[start] {
            Token::Punct('{') => {
                start += 1;
                break;
            }
            Token::Punct(';') => return,
            _ => start += 1,
        }
    }
    let mut depth = 0_usize;
    let mut expect_variant = true;
    let mut i = start;
    while i < len {
        match toks[i] {
            Token::Punct('}') if depth == 0 => break,
            Token::Punct('{' | '(' | '[') => depth += 1,
            Token::Punct('}' | ')' | ']') => depth = depth.saturating_sub(1),
            Token::Punct(',') if depth == 0 => expect_variant = true,
            Token::Punct('#')
                if depth == 0 && matches!(toks.get(i + 1), Some(Token::Punct('['))) =>
            {
                let mut attr_depth = 1_usize;
                i += 2;
                while i < len && attr_depth > 0 {
                    match toks[i] {
                        Token::Punct('[') => attr_depth += 1,
                        Token::Punct(']') => attr_depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                continue;
            }
            Token::Ident(name) if depth == 0 && expect_variant => {
                symbols.insert(name.clone());
                expect_variant = false;
            }
            _ => {}
        }
        i += 1;
    }
}

fn index_rust_pub_use(toks: &[&Token], mut i: usize, symbols: &mut HashSet<String>) {
    let len = toks.len();
    while i < len {
        if matches!(toks[i], Token::Punct(';')) {
            break;
        }
        if let Token::Ident(word) = toks[i] {
            if word == "as" {
                if let Some(Token::Ident(alias)) = toks.get(i + 1)
                    && alias != "_"
                {
                    symbols.insert(alias.clone());
                }
            } else if !matches!(word.as_str(), "self" | "super" | "crate")
                && matches!(toks.get(i + 1), Some(Token::Punct(',' | '}' | ';')))
            {
                symbols.insert(word.clone());
            }
        }
        i += 1;
    }
}

fn index_binding_source(source: &str, ext: &str) -> HashSet<String> {
    if ext == "rs" {
        let mut info = CrateSymbols::default();
        index_rust_source(source, &mut info);
        info.symbols.extend(info.modules);
        return info.symbols;
    }
    let mut symbols = HashSet::new();
    if ext == "py" || ext == "pyi" {
        let cleaned = strip_python(source);
        let tokens = tokenize(&cleaned);
        let len = tokens.len();
        for i in 0..len {
            match &tokens[i] {
                Token::Ident(word) if word == "class" || word == "def" => {
                    if let Some(Token::Ident(name)) = tokens.get(i + 1) {
                        symbols.insert(name.clone());
                    }
                }
                Token::Ident(name)
                    if (i == 0 || matches!(tokens[i - 1], Token::Newline))
                        && matches!(tokens.get(i + 1), Some(Token::Punct('=' | ':'))) =>
                {
                    symbols.insert(name.clone());
                }
                _ => {}
            }
        }
        return symbols;
    }

    let cleaned = strip_c_style(source, false, ext == "ts");
    let raw_tokens = tokenize(&cleaned);
    let toks = non_newline_tokens(&raw_tokens);
    let len = toks.len();
    match ext {
        "h" | "hpp" => {
            const C_KEYWORDS: [&str; 12] = [
                "if",
                "while",
                "for",
                "switch",
                "return",
                "sizeof",
                "catch",
                "defined",
                "typeof",
                "alignof",
                "static_assert",
                "decltype",
            ];
            for i in 0..len {
                match toks[i] {
                    Token::Ident(word)
                        if matches!(
                            word.as_str(),
                            "struct" | "class" | "enum" | "union" | "using" | "namespace"
                        ) =>
                    {
                        let next_idx = if word == "enum"
                            && matches!(toks.get(i + 1), Some(Token::Ident(k)) if k == "class")
                        {
                            i + 2
                        } else {
                            i + 1
                        };
                        if let Some(Token::Ident(name)) = toks.get(next_idx) {
                            symbols.insert(name.clone());
                        }
                    }
                    Token::Ident(word) if word == "typedef" => {
                        let mut depth = 0_usize;
                        let mut last_ident: Option<&str> = None;
                        for tok in toks.iter().skip(i + 1) {
                            match tok {
                                Token::Punct('{' | '(') => depth += 1,
                                Token::Punct('}' | ')') => depth = depth.saturating_sub(1),
                                Token::Punct(';') if depth == 0 => {
                                    if let Some(name) = last_ident {
                                        symbols.insert(name.to_owned());
                                    }
                                    break;
                                }
                                Token::Ident(name) if depth == 0 => last_ident = Some(name),
                                _ => {}
                            }
                        }
                    }
                    Token::Punct('#') if matches!(toks.get(i + 1), Some(Token::Ident(d)) if d == "define") => {
                        if let Some(Token::Ident(name)) = toks.get(i + 2) {
                            symbols.insert(name.clone());
                        }
                    }
                    Token::Ident(name)
                        if matches!(toks.get(i + 1), Some(Token::Punct('(')))
                            && !C_KEYWORDS.contains(&name.as_str()) =>
                    {
                        symbols.insert(name.clone());
                    }
                    _ => {}
                }
            }
        }
        "cs" => {
            const CS_KEYWORDS: [&str; 20] = [
                "if",
                "for",
                "foreach",
                "while",
                "switch",
                "catch",
                "using",
                "lock",
                "nameof",
                "typeof",
                "sizeof",
                "default",
                "new",
                "return",
                "throw",
                "base",
                "this",
                "fixed",
                "checked",
                "unchecked",
            ];
            for i in 0..len {
                match toks[i] {
                    Token::Ident(word)
                        if matches!(
                            word.as_str(),
                            "class" | "struct" | "enum" | "interface" | "delegate"
                        ) =>
                    {
                        if let Some(Token::Ident(name)) = toks.get(i + 1) {
                            symbols.insert(name.clone());
                        }
                    }
                    Token::Ident(word) if word == "record" => {
                        let next_idx = if matches!(
                            toks.get(i + 1),
                            Some(Token::Ident(k)) if k == "class" || k == "struct"
                        ) {
                            i + 2
                        } else {
                            i + 1
                        };
                        if let Some(Token::Ident(name)) = toks.get(next_idx) {
                            symbols.insert(name.clone());
                        }
                    }
                    Token::Ident(name)
                        if matches!(toks.get(i + 1), Some(Token::Punct('(')))
                            && !CS_KEYWORDS.contains(&name.as_str()) =>
                    {
                        symbols.insert(name.clone());
                    }
                    _ => {}
                }
            }
        }
        "java" => {
            const JAVA_KEYWORDS: [&str; 12] = [
                "if",
                "for",
                "while",
                "switch",
                "catch",
                "synchronized",
                "return",
                "new",
                "super",
                "this",
                "assert",
                "throw",
            ];
            for i in 0..len {
                match toks[i] {
                    Token::Ident(word)
                        if matches!(word.as_str(), "class" | "interface" | "enum" | "record") =>
                    {
                        if let Some(Token::Ident(name)) = toks.get(i + 1) {
                            symbols.insert(name.clone());
                        }
                    }
                    Token::Ident(name)
                        if matches!(toks.get(i + 1), Some(Token::Punct('(')))
                            && !JAVA_KEYWORDS.contains(&name.as_str()) =>
                    {
                        symbols.insert(name.clone());
                    }
                    _ => {}
                }
            }
        }
        "ts" => {
            const TS_KEYWORDS: [&str; 13] = [
                "if", "for", "while", "switch", "catch", "return", "new", "super", "this",
                "typeof", "void", "throw", "delete",
            ];
            for i in 0..len {
                match toks[i] {
                    Token::Ident(word)
                        if matches!(
                            word.as_str(),
                            "class"
                                | "interface"
                                | "type"
                                | "enum"
                                | "function"
                                | "const"
                                | "let"
                                | "var"
                        ) =>
                    {
                        if let Some(Token::Ident(name)) = toks.get(i + 1) {
                            symbols.insert(name.clone());
                        }
                    }
                    Token::Ident(name)
                        if matches!(toks.get(i + 1), Some(Token::Punct('(')))
                            && !TS_KEYWORDS.contains(&name.as_str()) =>
                    {
                        symbols.insert(name.clone());
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    symbols
}

fn read(path: &Path) -> Result<Vec<Row>, String> {
    tsv::read(path, COLUMNS)?
        .into_iter()
        .map(|[name, header, phase, status, rust_item, reason]| {
            Ok(Row {
                phase: phase
                    .parse()
                    .map_err(|_| format!("{name}: bad phase '{phase}'"))?,
                status: status
                    .parse::<Status>()
                    .map_err(|error| format!("{name}: {error}"))?,
                name,
                header,
                rust_item,
                reason,
            })
        })
        .collect()
}

/// Lists the functions a C header declares, in order: prototypes and inline functions.
pub(crate) fn scan_header(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut add = |name: Option<&str>| {
        if let Some(name) = name.filter(|name| PREFIXES.iter().any(|p| name.starts_with(p)))
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    };
    let mut depth = 0_usize;
    let mut head = String::new();
    let mut current = String::new();
    for ch in declarations(source).chars() {
        match ch {
            '{' => {
                if depth == 0 {
                    head.clone_from(&current);
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && is_inline(&head) {
                    add(defined_name(&head));
                    head.clear();
                    current.clear();
                }
            }
            ';' if depth == 0 => {
                add(prototype_name(current.trim()));
                current.clear();
            }
            _ if depth == 0 => current.push(ch),
            _ => {}
        }
    }
    names
}

/// Removes comments, preprocessor lines, and the opening of `extern "C"` blocks.
fn declarations(source: &str) -> String {
    let mut code = String::with_capacity(source.len());
    let mut rest = source;
    while let Some((before, after)) = rest.split_once("/*") {
        code.push_str(before);
        rest = after.split_once("*/").map_or("", |(_, tail)| tail);
    }
    code.push_str(rest);

    let mut kept = String::with_capacity(code.len());
    let mut continued = false;
    for line in code.lines() {
        let line = line.split_once("//").map_or(line, |(before, _)| before);
        if continued || line.trim_start().starts_with('#') {
            continued = line.trim_end().ends_with('\\');
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }

    let mut parts = kept.split("extern \"C\"");
    let mut result = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let part = part.trim_start();
        result.push_str(part.strip_prefix('{').unwrap_or(part));
    }
    result
}

fn is_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_inline(head: &str) -> bool {
    head.split(|ch| !is_word(ch))
        .any(|word| word == "inline" || word == "FZ_INLINE")
}

/// The identifier that ends `text`, if any.
fn last_word(text: &str) -> Option<&str> {
    let text = text.trim_end();
    let word = text.trim_end_matches(is_word).len();
    text.get(word..).filter(|word| !word.is_empty())
}

fn prototype_name(declaration: &str) -> Option<&str> {
    let (before, after) = declaration.split_once('(')?;
    let is_type = declaration.starts_with("typedef") || after.trim_start().starts_with('*');
    if is_type { None } else { last_word(before) }
}

/// The name in `static inline int name(arguments)`.
fn defined_name(head: &str) -> Option<&str> {
    let signature = head.trim_end().strip_suffix(')')?;
    let signature = signature
        .rsplit_once(')')
        .map_or(signature, |(_, tail)| tail);
    last_word(signature.split_once('(')?.0)
}

/// Checks that every row due by `phase` is finished.
///
/// # Errors
///
/// Returns one message for each unfinished or unexplained row.
#[cfg(test)]
pub(crate) fn check(rows: &[Row], phase: u8) -> Result<(), Vec<String>> {
    check_inner(rows, phase, None)
}

/// Checks every row due by `phase`, verifying every `done` row against real source-tree symbols.
///
/// # Errors
///
/// Returns one message for each unfinished, unexplained, or unresolved row.
pub(crate) fn check_with_index(
    rows: &[Row],
    phase: u8,
    index: &SymbolIndex,
) -> Result<(), Vec<String>> {
    check_inner(rows, phase, Some(index))
}

fn check_inner(rows: &[Row], phase: u8, index: Option<&SymbolIndex>) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let Row { name, header, .. } = row;
        if !seen.insert((name, header)) {
            problems.push(format!("{name} ({header}): listed twice"));
        }
        if row.phase > phase {
            continue;
        }
        match row.status {
            Status::Todo => problems.push(format!("{name} ({header}): still todo")),
            Status::Na if row.reason.trim().is_empty() => {
                problems.push(format!("{name} ({header}): na needs a reason"));
            }
            Status::Done if row.rust_item.trim().is_empty() => {
                problems.push(format!("{name} ({header}): done needs a rust_item"));
            }
            Status::Done => {
                if let Some(symbols) = index
                    && let Err(detail) = symbols.verify_item(&row.rust_item)
                {
                    problems.push(format!("{name} ({header}): {detail}"));
                }
            }
            Status::Na => {}
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

pub(crate) fn check_file(root: &Path, phase: u8) -> Result<(), String> {
    let rows = read(&root.join("parity/api.tsv"))?;
    let index = SymbolIndex::scan(root)?;
    let due = rows.iter().filter(|row| row.phase <= phase).count();
    match check_with_index(&rows, phase, &index) {
        Ok(()) => {
            println!(
                "ledger: all {due} rows due by phase {phase} are finished and symbol-verified"
            );
            Ok(())
        }
        Err(problems) => {
            for problem in &problems {
                println!("{problem}");
            }
            Err(format!(
                "{} ledger problems among the {due} rows due by phase {phase}",
                problems.len()
            ))
        }
    }
}

/// Adds the functions declared below `include` that the ledger does not list yet.
pub(crate) fn scan(root: &Path, include: &Path) -> Result<(), String> {
    // Accept both `include` and `include/mupdf`.
    let nested = include.join("mupdf");
    let base = if nested.is_dir() {
        nested.as_path()
    } else {
        include
    };
    let mut headers = Vec::new();
    find_headers(base, &mut headers)?;
    if headers.is_empty() {
        return Err(format!("no .h files below {}", base.display()));
    }
    headers.sort();

    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    let mut order = Vec::new();
    for path in &headers {
        let bytes =
            fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let header = path
            .strip_prefix(base)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        for name in scan_header(&String::from_utf8_lossy(&bytes)) {
            declared.entry(name.clone()).or_insert_with(|| {
                order.push(name);
                header.clone()
            });
        }
    }

    let table = root.join("parity/api.tsv");
    let mut rows = read(&table)?;
    let phases: HashMap<String, u8> = rows
        .iter()
        .map(|row| (row.header.clone(), row.phase))
        .collect();
    let known: BTreeSet<String> = rows.iter().map(|row| row.name.clone()).collect();
    for row in rows.iter().filter(|row| row.header.ends_with(".h")) {
        if !declared.contains_key(&row.name) {
            println!("gone from the headers: {} ({})", row.name, row.header);
        }
    }
    let mut added = 0_usize;
    for name in order.into_iter().filter(|name| !known.contains(name)) {
        let header = declared.get(&name).cloned().unwrap_or_default();
        println!("new: {name} ({header})");
        added += 1;
        rows.push(Row {
            // An unknown header is due at once, so nobody overlooks it.
            phase: phases.get(&header).copied().unwrap_or(1),
            name,
            header,
            status: Status::Todo,
            rust_item: String::new(),
            reason: String::new(),
        });
    }
    println!("{} functions declared, {added} new", declared.len());
    if added == 0 {
        return Ok(());
    }
    tsv::write(
        &table,
        COLUMNS,
        rows.into_iter().map(|row| {
            [
                row.name,
                row.header,
                row.phase.to_string(),
                row.status.to_string(),
                row.rust_item,
                row.reason,
            ]
        }),
    )
}

fn find_headers(folder: &Path, found: &mut Vec<PathBuf>) -> Result<(), String> {
    let describe = |error| format!("cannot list {}: {error}", folder.display());
    for entry in fs::read_dir(folder).map_err(describe)? {
        let entry = entry.map_err(describe)?;
        let path = entry.path();
        // `file_type` does not follow links, so a link back to a parent cannot loop.
        if entry.file_type().map_err(describe)?.is_dir() {
            find_headers(&path, found)?;
        } else if path.extension().is_some_and(|extension| extension == "h") {
            found.push(path);
        }
    }
    Ok(())
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Status>();
    assert_send_sync::<Row>();
    assert_send_sync::<SymbolIndex>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_prototypes_and_inline_functions_but_not_types_or_macros() {
        let src = "#define fz_try(ctx) if (1)\n\
                   typedef void (fz_cb)(int);\n\
                   /* fz_commented(int); */\n\
                   fz_rect fz_union_rect(fz_rect a, fz_rect b);\n\
                   static inline int fz_is_empty_rect(fz_rect r) { return fz_width(r); }\n\
                   int pdf_count_pages(fz_context *ctx,\n    pdf_document *doc);";
        assert_eq!(
            scan_header(src),
            ["fz_union_rect", "fz_is_empty_rect", "pdf_count_pages"]
        );
    }

    #[test]
    fn skips_struct_members_and_long_macros() {
        let src = "#ifdef __cplusplus\nextern \"C\" {\n#endif\n\
                   #define fz_long(a) \\\n  fz_inner(a);\n\
                   typedef struct { void (*fz_member)(int); } fz_thing;\n\
                   struct fz_open { int fz_field; };\n\
                   void fz_last(void); // fz_comment(1);\n";
        assert_eq!(scan_header(src), ["fz_last"]);
    }

    #[test]
    fn na_without_a_reason_and_leftover_todo_both_fail() {
        let row = |status| Row {
            name: "fz_x".into(),
            header: "fitz/x.h".into(),
            phase: 1,
            status,
            rust_item: String::new(),
            reason: String::new(),
        };
        assert!(check(&[row(Status::Na)], 1).is_err());
        assert!(check(&[row(Status::Todo)], 1).is_err());
        assert!(check(&[row(Status::Todo)], 0).is_ok()); // a later phase is not due yet
    }

    #[test]
    fn done_row_with_fabricated_symbol_is_rejected() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let index = SymbolIndex::scan(&root).expect("scan repository symbols");
        let make_row = |rust_item: &str| Row {
            name: "fz_fake_check".into(),
            header: "fitz/fake.h".into(),
            phase: 1,
            status: Status::Done,
            rust_item: rust_item.to_owned(),
            reason: String::new(),
        };

        assert!(
            check_with_index(&[make_row("rupdf_core::archive::Archive::open")], 1, &index).is_ok()
        );
        for bad in [
            "rupdf_core::archive::Archive::does_not_exist_anywhere",
            "nonexistent_crate::SomeSymbol",
            "libarchive formats feature",
            "rupdf_core",
            "bindings/cpp/include/rupdf.h::rupdf_not_a_real_symbol",
            "bindings/cpp/include/missing_header.h::rupdf_document",
        ] {
            let result = check_with_index(&[make_row(bad)], 1, &index);
            assert!(result.is_err(), "expected '{bad}' to be rejected");
            if let Err(err) = result {
                assert_eq!(err.len(), 1, "expected 1 error for '{bad}': {err:?}");
            }
        }
    }

    #[test]
    fn check_file_verifies_every_row_in_repository_ledger_through_phase_15() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        check_file(&root, 15).expect("every row in parity/api.tsv must resolve");
    }

    #[test]
    fn the_ledger_in_the_repository_is_well_formed() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../parity/api.tsv");
        let rows = read(&path).expect("api.tsv is readable");
        let functions = rows.iter().filter(|row| row.header.ends_with(".h")).count();
        assert_eq!(functions, 2471);
        assert!(check(&rows, 0).is_ok());

        let count_kind = |kind: &str| rows.iter().filter(|row| row.header == kind).count();
        assert_eq!(count_kind("command"), 23);
        assert!(count_kind("cli flag") >= 1);
        for cmd in [
            "show", "info", "pages", "clean", "merge", "cmapdump", "draw", "trace", "grep",
            "convert", "muraster", "audit", "bake", "create", "extract", "poster", "recolor",
            "sign", "trim", "run", "barcode", "compare", "validate", "ocr",
        ] {
            let kind = format!("{cmd} flag");
            assert!(count_kind(&kind) >= 1, "missing flags for {cmd}");
        }
        assert!(count_kind("input format") >= 28);
        assert!(count_kind("output format") >= 43);
        assert_eq!(count_kind("java binding"), 64);
        assert_eq!(count_kind("wasm binding"), 27);
        assert!(count_kind("python binding") >= 20);
        assert!(count_kind("c binding") >= 15);
        assert!(count_kind("c++ binding") >= 15);
        assert!(count_kind("c# binding") >= 15);
    }
}
