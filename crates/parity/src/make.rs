//! Creates the corpus files that public test suites lack: `rupdf-parity corpus make`.
//!
//! `MuPDF` (falling back to `RuPDF` when a distro `mutool` omits encryption or `mutool run`) makes
//! the encrypted, annotated, and long files. The damaged files are made here deterministically.

use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::cases::{self, FILES};
use crate::program::{self, Ending, Program, Tool};

/// How many damaged files to make; `parity/corpus.tsv` lists them all.
const DAMAGED: usize = 200;
/// Preferred plain base file when `tests/corpus/` is present.
const PLAIN: &str = "zlib-manual.pdf";
const NON_ASCII_NAME: &str = "\u{442}\u{435}\u{441}\u{442}_\u{444}\u{430}\u{439}\u{43b}.pdf";
const SCRIPT: &str = "crates/parity/scripts/make.js";
const LIMIT: Duration = Duration::from_secs(300);
/// Prefix marking files in the corpus table that this tool generates locally.
const MADE_HERE_PREFIX: &str = "rupdf-parity ";
const EXPECTED_MADE: [&str; 3] = [
    "made/hundred.pdf",
    "made/thousand.pdf",
    "made/annotations.pdf",
];

/// Makes all generated files, replacing older ones.
pub(crate) fn make(root: &Path) -> Result<(), String> {
    let require_local = root.join("tests/corpus").is_dir();
    let originals: Vec<String> = cases::read_corpus(root)?
        .into_iter()
        .filter(|row| row.file.ends_with(".pdf") && !row.url.starts_with(MADE_HERE_PREFIX))
        .filter(|row| require_local || cases::is_corpus_row_available(root, row))
        .map(|row| row.file)
        .collect();
    if originals.is_empty() {
        return Err(
            "no base PDF corpus files are available; run `cargo xtask fetch-corpus` first"
                .to_owned(),
        );
    }
    cases::prepare(root, originals.iter().map(String::as_str))?;
    let files = root.join(FILES);
    for folder in ["damaged", "encrypted", "made"] {
        fs::create_dir_all(files.join(folder))
            .map_err(|error| format!("cannot create {folder}: {error}"))?;
    }

    let plain_rel = if files.join(PLAIN).is_file() {
        PLAIN
    } else {
        originals[0].as_str()
    };
    fs::copy(files.join(plain_rel), files.join(NON_ASCII_NAME))
        .map_err(|error| format!("cannot copy {plain_rel}: {error}"))?;

    let mut sources = Vec::with_capacity(originals.len());
    for name in &originals {
        let bytes = fs::read(files.join(name)).map_err(|error| format!("{name}: {error}"))?;
        sources.push(bytes);
    }
    for (index, source) in sources.iter().cycle().take(DAMAGED).enumerate() {
        let name = format!("damaged/{index:03}.pdf");
        fs::write(files.join(&name), damage(source, index))
            .map_err(|error| format!("cannot write {name}: {error}"))?;
    }

    let mutool = program::find_mutool(root).ok();
    let mut fallback_ours: Option<Tool> = None;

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
            format!("{FILES}/{plain_rel}"),
            format!("{FILES}/encrypted/{name}.pdf"),
        );
        let _ = fs::remove_file(root.join(&to));
        let mut made_with_mutool = false;
        if let Some(ref ref_tool) = mutool {
            let args = ["clean", "-E", method, "-U", user, "-O", "owner", &from, &to];
            if run_tool(root, ref_tool, "mutool-enc", &args).is_ok() && root.join(&to).is_file() {
                made_with_mutool = true;
            }
        }
        if !made_with_mutool {
            let ours = ensure_our_tool(root, &mut fallback_ours)?;
            let args = ["clean", "-E", method, "-u", user, "-O", "owner", &from, &to];
            run_tool(root, ours, "rupdf-enc", &args)?;
        }
    }

    for rel in EXPECTED_MADE {
        let _ = fs::remove_file(files.join(rel));
    }
    let made_folder = format!("{FILES}/made");
    let mut made_js_ok = false;
    if let Some(ref ref_tool) = mutool
        && run_tool(root, ref_tool, "mutool-js", &["run", SCRIPT, &made_folder]).is_ok()
        && EXPECTED_MADE.iter().all(|rel| files.join(rel).is_file())
    {
        made_js_ok = true;
    }
    if !made_js_ok {
        println!(
            "note: mutool run unavailable or incomplete; generating made/*.pdf with rupdf run"
        );
        let ours = ensure_our_tool(root, &mut fallback_ours)?;
        run_tool(
            root,
            ours,
            "rupdf-js",
            &[
                "run",
                "--max-steps",
                "200000000",
                "--max-memory",
                "512",
                SCRIPT,
                &made_folder,
            ],
        )?;
        for rel in EXPECTED_MADE {
            if !files.join(rel).is_file() {
                return Err(format!("expected generated file {FILES}/{rel} is missing"));
            }
        }
    }

    println!("made {DAMAGED} damaged, 5 encrypted, and 4 other files in {FILES}");
    Ok(())
}

fn ensure_our_tool<'a>(root: &Path, slot: &'a mut Option<Tool>) -> Result<&'a Tool, String> {
    if slot.is_none() {
        *slot = Some(program::our_tool(root)?);
    }
    slot.as_ref()
        .ok_or_else(|| "failed to initialize rupdf fallback tool".to_owned())
}

fn run_tool(root: &Path, tool: &Tool, tag: &str, arguments: &[&str]) -> Result<(), String> {
    let stem = program::work_folder(root, "make")?.join(tag);
    let words: Vec<String> = arguments.iter().map(|word| (*word).to_owned()).collect();
    let finished = tool.launcher().run(root, &words, &stem, LIMIT)?;
    let messages = finished.stderr.trim();
    if finished.ending == Ending::Succeeded {
        if !messages.is_empty() {
            println!("{messages}");
        }
        Ok(())
    } else {
        Err(format!(
            "{} {} failed: {messages}",
            tool.name(),
            words.join(" ")
        ))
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
