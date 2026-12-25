//! Creates the corpus files that public test suites lack: `rupdf-parity corpus make`.
//!
//! `MuPDF` makes the encrypted, annotated, and long files. The damaged files are made here, always
//! the same way, so everybody gets the same bytes.

use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::cases::{self, FILES};
use crate::program::{self, Ending, Oracle, Program, Tool};

/// How many damaged files to make; `parity/corpus.tsv` lists them all.
const DAMAGED: usize = 200;
/// The file that the encrypted ones are made from.
const PLAIN: &str = "zlib-manual.pdf";
const NON_ASCII_NAME: &str = "\u{442}\u{435}\u{441}\u{442}_\u{444}\u{430}\u{439}\u{43b}.pdf";
const SCRIPT: &str = "crates/parity/scripts/make.js";
const LIMIT: Duration = Duration::from_secs(300);
/// Prefix marking files in the corpus table that this tool generates locally.
const MADE_HERE_PREFIX: &str = "rupdf-parity ";

/// Makes all generated files, replacing older ones.
pub(crate) fn make(root: &Path) -> Result<(), String> {
    let originals: Vec<String> = cases::read_corpus(root)?
        .into_iter()
        .filter(|row| row.file.ends_with(".pdf") && !row.url.starts_with(MADE_HERE_PREFIX))
        .map(|row| row.file)
        .collect();
    cases::prepare(root, originals.iter().map(String::as_str))?;
    let files = root.join(FILES);
    for folder in ["damaged", "encrypted", "made"] {
        fs::create_dir_all(files.join(folder))
            .map_err(|error| format!("cannot create {folder}: {error}"))?;
    }
    fs::copy(files.join(PLAIN), files.join(NON_ASCII_NAME))
        .map_err(|error| format!("cannot copy {PLAIN}: {error}"))?;

    let mut sources = Vec::new();
    for name in &originals {
        let bytes = fs::read(files.join(name)).map_err(|error| format!("{name}: {error}"))?;
        sources.push(bytes);
    }
    for (index, source) in sources.iter().cycle().take(DAMAGED).enumerate() {
        let name = format!("damaged/{index:03}.pdf");
        fs::write(files.join(&name), damage(source, index))
            .map_err(|error| format!("cannot write {name}: {error}"))?;
    }

    let mutool = Oracle::find(root)?.mutool(root, "release")?;
    for (name, method, user) in [
        ("rc4-40", "rc4-40", "user"),
        ("rc4-128", "rc4-128", "user"),
        ("aes-128", "aes-128", "user"),
        ("aes-256", "aes-256", "user"),
        (
            "aes-256-unicode",
            "aes-256",
            "\u{43f}\u{430}\u{440}\u{43e}\u{43b}\u{44c}",
        ),
    ] {
        let (from, to) = (
            format!("{FILES}/{PLAIN}"),
            format!("{FILES}/encrypted/{name}.pdf"),
        );
        let arguments = ["clean", "-E", method, "-U", user, "-O", "owner", &from, &to];
        run_mutool(root, &mutool, &arguments)?;
    }
    run_mutool(root, &mutool, &["run", SCRIPT, &format!("{FILES}/made")])?;
    println!("made {DAMAGED} damaged, 5 encrypted, and 4 other files in {FILES}");
    Ok(())
}

fn run_mutool(root: &Path, mutool: &Tool, arguments: &[&str]) -> Result<(), String> {
    let stem = program::work_folder(root, "make")?.join("mutool");
    let words: Vec<String> = arguments.iter().map(|word| (*word).to_owned()).collect();
    let finished = mutool.launcher().run(root, &words, &stem, LIMIT)?;
    let messages = finished.stderr.trim();
    if !messages.is_empty() {
        println!("{messages}");
    }
    if finished.ending == Ending::Succeeded {
        Ok(())
    } else {
        Err(format!("mutool {} failed: {messages}", words.join(" ")))
    }
}

/// Damages a file in one of six ways. The same index always does the same.
fn damage(source: &[u8], index: usize) -> Vec<u8> {
    let mut random = Random::new(index);
    let mut bytes = source.to_vec();
    match index % 6 {
        // Cut short, after a tenth of the file or more.
        0 => {
            let tenth = bytes.len() / 10;
            bytes.truncate(tenth + random.below(bytes.len() - tenth));
        }
        // Wrong bytes here and there.
        1 => {
            for _ in 0..20 {
                let (at, value) = (random.below(bytes.len()), random.byte());
                if let Some(byte) = bytes.get_mut(at) {
                    *byte = value;
                }
            }
        }
        // A piece is missing.
        2 => {
            let start = random.below(bytes.len());
            let end = bytes.len().min(start + 1 + random.below(bytes.len() / 20));
            bytes.drain(start..end);
        }
        // The cross-reference table cannot be found.
        3 => overwrite_digits(&mut bytes, b"startxref", b'9'),
        // Every stream claims a wrong length.
        4 => overwrite_digits(&mut bytes, b"/Length", b'7'),
        // Something was inserted, so every later offset is wrong.
        _ => {
            let at = random.below(bytes.len());
            let extra: Vec<u8> = (0..50).map(|_| random.byte()).collect();
            bytes.splice(at..at, extra);
        }
    }
    bytes
}

/// Replaces the digits of the number that follows each `key`.
fn overwrite_digits(bytes: &mut [u8], key: &[u8], digit: u8) {
    let starts: Vec<usize> = bytes
        .windows(key.len())
        .enumerate()
        .filter(|(_, window)| *window == key)
        .map(|(at, _)| at + key.len())
        .collect();
    for start in starts {
        bytes
            .iter_mut()
            .skip(start)
            .skip_while(|byte| byte.is_ascii_whitespace())
            .take_while(|byte| byte.is_ascii_digit())
            .for_each(|byte| *byte = digit);
    }
}

/// A small repeatable generator (xorshift); its numbers only have to look irregular.
struct Random(u64);

impl Random {
    fn new(seed: usize) -> Self {
        // Any state but zero works, and the odd constant spreads neighboring seeds apart.
        let seed = u64::try_from(seed).unwrap_or(u64::MAX);
        Self(seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number below `limit`, or 0 if the limit is 0.
    fn below(&mut self, limit: usize) -> usize {
        let limit = u64::try_from(limit).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.next() % limit).unwrap_or(0)
    }

    fn byte(&mut self) -> u8 {
        self.next().to_be_bytes()[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &[u8] =
        b"%PDF-1.4\n1 0 obj <</Length 12>> stream\nendobj\nstartxref\n345\n%%EOF\n";

    #[test]
    fn damage_is_repeatable_and_changes_the_file() {
        for index in 0..60 {
            let damaged = damage(SOURCE, index);
            assert_eq!(damaged, damage(SOURCE, index));
            assert_ne!(damaged, SOURCE, "index {index}");
        }
    }

    #[test]
    fn digits_after_the_key_are_replaced() {
        let mut bytes = b"/Length 12>> /Length\n3 4".to_vec();
        overwrite_digits(&mut bytes, b"/Length", b'7');
        assert_eq!(bytes, b"/Length 77>> /Length\n7 4");
    }

    #[test]
    fn an_empty_file_is_no_problem() {
        for index in 0..6 {
            damage(b"", index);
        }
    }
}
