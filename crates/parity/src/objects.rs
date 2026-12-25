//! Compares the object graphs of two PDF files, whatever numbers their objects have.
//!
//! The input is the output of `mutool show FILE grep`: one object on each line, after its number.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use crate::compare::Difference;

/// Number that stands for the trailer. Object 0 is never in use.
const TRAILER: u32 = 0;
/// Nesting beyond which a line is not read as an object.
const MAX_DEPTH: usize = 256;
/// How many references away a difference in structure is noticed.
const ROUNDS: usize = 32;
/// Trailer entries that belong to the document; the others describe the file.
const TRAILER_KEYS: [&str; 3] = ["/Root", "/Info", "/Encrypt"];
/// Entries that depend on the writer and on the time, not on the content.
const IGNORED_KEYS: [&str; 7] = [
    "/Length",
    "/Filter",
    "/DecodeParms",
    "/ID",
    "/Producer",
    "/CreationDate",
    "/ModDate",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Part {
    Text(String),
    Reference(u32),
}

type Graph = BTreeMap<u32, Vec<Part>>;

/// Compares two listings; `x` of the result is the number of an object that has no counterpart.
pub(crate) fn compare(ours: &[u8], oracle: &[u8]) -> Result<(), Difference> {
    let (Some(ours), Some(oracle)) = (read(ours), read(oracle)) else {
        // Not a listing, so nothing shows that the files agree.
        return Err(Difference::default());
    };
    let mut our_colors = Colors::new(&ours);
    let mut oracle_colors = Colors::new(&oracle);
    // The first round sees contents only, so it names the object that really differs.
    for _ in 0..ROUNDS {
        our_colors.refine();
        oracle_colors.refine();
        let unmatched = unmatched(&our_colors.sorted(), &oracle_colors.sorted());
        if let Some(object) = unmatched.first() {
            return Err(Difference {
                x: *object,
                pixels: u32::try_from(unmatched.len()).unwrap_or(u32::MAX),
                ..Difference::default()
            });
        }
    }
    Ok(())
}

/// Gives equal objects equal colors: each round mixes in the colors of the objects referred to.
struct Colors<'a> {
    graph: &'a Graph,
    reachable: BTreeSet<u32>,
    colors: BTreeMap<u32, u64>,
}

impl<'a> Colors<'a> {
    fn new(graph: &'a Graph) -> Self {
        let mut reachable = BTreeSet::new();
        let mut waiting = vec![TRAILER];
        while let Some(number) = waiting.pop() {
            let Some(parts) = graph.get(&number) else {
                continue;
            };
            if reachable.insert(number) {
                waiting.extend(parts.iter().filter_map(|part| match part {
                    Part::Reference(target) => Some(*target),
                    Part::Text(_) => None,
                }));
            }
        }
        Self {
            graph,
            reachable,
            colors: BTreeMap::new(),
        }
    }

    fn refine(&mut self) {
        self.colors = self
            .reachable
            .iter()
            .filter_map(|number| Some((*number, self.color(self.graph.get(number)?))))
            .collect();
    }

    fn color(&self, parts: &[Part]) -> u64 {
        let mut hasher = DefaultHasher::new();
        for part in parts {
            match part {
                Part::Text(text) => text.hash(&mut hasher),
                Part::Reference(target) => self.colors.get(target).hash(&mut hasher),
            }
        }
        hasher.finish()
    }

    fn sorted(&self) -> Vec<(u64, u32)> {
        let mut colors: Vec<_> = self.colors.iter().map(|(n, color)| (*color, *n)).collect();
        colors.sort_unstable();
        colors
    }
}

/// Returns the objects whose color has no partner on the other side, ours first.
fn unmatched(ours: &[(u64, u32)], oracle: &[(u64, u32)]) -> Vec<u32> {
    let (mut ours, mut oracle) = (ours.iter().peekable(), oracle.iter().peekable());
    let (mut only_ours, mut only_oracle) = (Vec::new(), Vec::new());
    loop {
        match (ours.peek(), oracle.peek()) {
            (Some((a, _)), Some((b, _))) if a == b => {
                ours.next();
                oracle.next();
            }
            (Some((a, number)), other) if other.is_none_or(|(b, _)| a < b) => {
                only_ours.push(*number);
                ours.next();
            }
            (_, Some((_, number))) => {
                only_oracle.push(*number);
                oracle.next();
            }
            _ => break,
        }
    }
    only_ours.append(&mut only_oracle);
    only_ours
}

/// Reads a listing. Returns `None` when a line is not an object or there is no trailer.
fn read(bytes: &[u8]) -> Option<Graph> {
    let text = String::from_utf8_lossy(bytes);
    let mut graph = Graph::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (number, body) = split_label(line)?;
        let mut tokens = Tokens { rest: body };
        let mut parts = tokens.value(number == TRAILER, 0)?;
        // Whatever follows, such as the word "stream", belongs to the object too.
        parts.push(Part::Text(tokens.rest.trim().to_owned()));
        graph.insert(number, parts);
    }
    graph.contains_key(&TRAILER).then_some(graph)
}

/// Splits `file.pdf:12: <<...` or `12 0 obj <<...` into the number and the object.
fn split_label(line: &str) -> Option<(u32, &str)> {
    for (at, _) in line.match_indices(':') {
        let (label, body) = (line.get(..at)?, line.get(at + 1..)?);
        let word = label.rsplit([':', ' ']).next().unwrap_or(label);
        if word == "trailer" {
            return Some((TRAILER, body));
        }
        if let Ok(number) = word.parse() {
            return Some((number, body));
        }
    }
    if let Some(body) = line.strip_prefix("trailer") {
        return Some((TRAILER, body));
    }
    let (label, body) = line.split_once(" obj")?;
    Some((label.split_whitespace().next()?.parse().ok()?, body))
}

struct Tokens<'a> {
    rest: &'a str,
}

impl<'a> Tokens<'a> {
    /// Reads the next token: a bracket, string, name, number, or word.
    fn next(&mut self) -> Option<&'a str> {
        self.rest = self.rest.trim_start();
        let first = self.rest.chars().next()?;
        let length = match first {
            '(' => string_length(self.rest)?,
            '<' if self.rest.starts_with("<<") => 2,
            '<' => self.rest.find('>')? + 1,
            '>' if self.rest.starts_with(">>") => 2,
            '[' | ']' | '>' => 1,
            _ => {
                let from = first.len_utf8();
                self.rest
                    .get(from..)?
                    .find(|ch: char| ch.is_whitespace() || "()<>[]/".contains(ch))
                    .map_or(self.rest.len(), |end| from + end)
            }
        };
        let (token, rest) = self.rest.split_at_checked(length)?;
        self.rest = rest;
        Some(token)
    }

    /// Reads an object, with the entries of dictionaries in alphabetical order.
    fn value(&mut self, is_trailer: bool, depth: usize) -> Option<Vec<Part>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let token = self.next()?;
        let mut parts = Vec::new();
        match token {
            "<<" => {
                let mut entries = Vec::new();
                loop {
                    let key = self.next()?;
                    if key == ">>" {
                        break;
                    }
                    let value = self.value(false, depth + 1)?;
                    let ignored = if is_trailer {
                        !TRAILER_KEYS.contains(&key)
                    } else {
                        IGNORED_KEYS.contains(&key)
                    };
                    if !ignored {
                        entries.push((key, value));
                    }
                }
                entries.sort_by_key(|(key, _)| *key);
                parts.push(Part::Text(token.to_owned()));
                for (key, value) in entries {
                    parts.push(Part::Text(key.to_owned()));
                    parts.extend(value);
                }
                parts.push(Part::Text(">>".to_owned()));
            }
            "[" => {
                parts.push(Part::Text(token.to_owned()));
                loop {
                    self.rest = self.rest.trim_start();
                    if let Some(rest) = self.rest.strip_prefix(']') {
                        self.rest = rest;
                        break;
                    }
                    parts.extend(self.value(false, depth + 1)?);
                }
                parts.push(Part::Text("]".to_owned()));
            }
            ">>" | "]" | ">" => return None,
            _ => parts.push(self.simple(token)),
        }
        Some(parts)
    }

    /// Reads the rest of `12 0 R`, or gives a number its shortest form.
    fn simple(&mut self, token: &str) -> Part {
        if let Ok(number) = token.parse() {
            let mut ahead = Tokens { rest: self.rest };
            let generation = ahead.next().map(str::parse::<u32>);
            if matches!(generation, Some(Ok(_))) && ahead.next() == Some("R") {
                self.rest = ahead.rest;
                return Part::Reference(number);
            }
        }
        let is_number = token.starts_with(|ch: char| ch.is_ascii_digit() || "+-.".contains(ch));
        Part::Text(match token.parse::<f64>() {
            Ok(number) if is_number => number.to_string(),
            _ => token.to_owned(),
        })
    }
}

/// Length of the string at the start of `text`, with its brackets.
fn string_length(text: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut escaped = false;
    for (at, ch) in text.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORACLE: &str = "f.pdf:1: <</Type/Catalog/Pages 2 0 R>>\n\
        f.pdf:2: <</Type/Pages/Count 1/Kids[3 0 R]>>\n\
        f.pdf:3: <</Type/Page/Parent 2 0 R/MediaBox[0 0 100 50.0]/Contents 4 0 R>>\n\
        f.pdf:4: <</Length 10>> stream\n\
        f.pdf:trailer: <</Size 5/Root 1 0 R/ID[<00><01>]>>\n";

    #[test]
    fn numbers_order_and_unused_objects_do_not_matter() {
        let ours = "g.pdf:9: <</Pages 7 0 R/Type/Catalog>>\n\
            g.pdf:7: <</Kids[1 0 R]/Type/Pages/Count 1>>\n\
            g.pdf:1: <</Type/Page/Contents 2 0 R/Parent 7 0 R/MediaBox[0 0 100 50]>>\n\
            g.pdf:2: <</Length 99/Filter/FlateDecode>> stream\n\
            g.pdf:5: (nobody refers to this)\n\
            g.pdf:trailer: <</Root 9 0 R/Size 10>>\n";
        assert_eq!(compare(ours.as_bytes(), ORACLE.as_bytes()), Ok(()));
    }

    #[test]
    fn a_changed_value_names_the_object() {
        let ours = ORACLE.replace("100 50.0", "100 60");
        let err = compare(ours.as_bytes(), ORACLE.as_bytes()).unwrap_err();
        assert_eq!((err.x, err.pixels), (3, 2));
    }

    #[test]
    fn a_link_to_the_wrong_object_is_a_difference() {
        let two = "1:a\n2:b\ntrailer: <</Root 1 0 R/Info 2 0 R>>\n";
        let swapped = "1:a\n2:b\ntrailer: <</Root 2 0 R/Info 1 0 R>>\n";
        assert!(compare(swapped.as_bytes(), two.as_bytes()).is_err());
    }

    #[test]
    fn text_that_is_not_a_listing_never_passes() {
        assert!(compare(b"error", ORACLE.as_bytes()).is_err());
        assert!(compare(b"x", b"y").is_err());
        let deep = format!("1: {}\ntrailer: <<>>", "[".repeat(100_000));
        assert!(compare(deep.as_bytes(), b"y").is_err());
    }

    #[test]
    fn strings_may_hold_brackets() {
        assert_eq!(string_length(r"(a\)b(c)) x"), Some(9));
        assert_eq!(string_length("(a"), None);
    }
}
