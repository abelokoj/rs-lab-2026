//! The tables of cases, corpus files, and verdicts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::compare::{Rule, Verdict};
use crate::tsv;

/// Where corpus files are, relative to the root.
pub(crate) const FILES: &str = "parity/files";

/// One command that `RuPDF` and `MuPDF` both run.
///
/// In the command, `{files}` stands for the corpus folder, `{parity}` for the data folder, and
/// `{out}` for the output file. Without `{out}`, standard output is the result.
#[derive(Debug, Clone)]
pub(crate) struct Case {
    pub(crate) id: String,
    pub(crate) phase: u8,
    pub(crate) rule: Rule,
    pub(crate) command: String,
}

/// A page that other programs can draw too, to help judge a difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageInput {
    pub(crate) file: String,
    pub(crate) first_page: u32,
    pub(crate) dpi: u32,
}

/// Resolution of `draw` when the command does not say.
const DEFAULT_DPI: u32 = 72;

impl Case {
    /// The arguments, with `output` in place of `{out}`.
    pub(crate) fn arguments(&self, output: &str) -> Vec<String> {
        self.command
            .split_whitespace()
            .map(|word| {
                word.replace("{files}", FILES)
                    .replace("{parity}", "parity")
                    .replace("{out}", output)
            })
            .collect()
    }

    pub(crate) fn has_output_file(&self) -> bool {
        self.command.contains("{out}")
    }

    /// The corpus files it reads.
    pub(crate) fn files(&self) -> impl Iterator<Item = &str> {
        self.command
            .split_whitespace()
            .filter_map(|word| word.strip_prefix("{files}/"))
    }

    /// Builds a paired `draw -q -F txt -o <output>` command for a raster `draw` case, preserving
    /// decryption, layout, and page-selection flags so text can be checked alongside pixels.
    pub(crate) fn text_pair_arguments(&self, output: &str) -> Option<Vec<String>> {
        if self.rule != Rule::Raster {
            return None;
        }
        let words = self.arguments(output);
        if words.first().map(String::as_str) != Some("draw") {
            return None;
        }
        let mut out = vec![
            "draw".to_owned(),
            "-q".to_owned(),
            "-F".to_owned(),
            "txt".to_owned(),
            "-o".to_owned(),
            output.to_owned(),
        ];
        // Flags taking an argument that affect document decryption or reflowable layout.
        const KEEP_WITH_VALUE: [&str; 6] = ["-p", "-W", "-H", "-S", "-U", "-l"];
        const KEEP_STANDALONE: [&str; 2] = ["-X", "-L"];
        // Flags taking an argument that are raster-only and skipped for text extraction.
        const SKIP_WITH_VALUE: [&str; 17] = [
            "-o", "-F", "-R", "-r", "-w", "-h", "-B", "-c", "-e", "-G", "-s", "-A", "-T", "-t",
            "-d", "-y", "-z",
        ];
        let mut index = 1;
        let mut positional = Vec::new();
        while let Some(word) = words.get(index) {
            let arg = word.as_str();
            if KEEP_WITH_VALUE.contains(&arg) {
                if let Some(value) = words.get(index + 1) {
                    out.push(word.clone());
                    out.push(value.clone());
                }
                index += 2;
            } else if KEEP_STANDALONE.contains(&arg) {
                out.push(word.clone());
                index += 1;
            } else if SKIP_WITH_VALUE.contains(&arg)
                || matches!(arg, "-M" | "-O" | "-m" | "-b" | "-k")
            {
                index += 2;
            } else if arg.starts_with('-') {
                index += 1;
            } else {
                positional.push(word.clone());
                index += 1;
            }
        }
        let input = positional.first()?;
        // Images have no embedded text layer unless OCR is explicitly run.
        if input.ends_with(".png") || input.ends_with(".jpg") || input.ends_with(".cbz") {
            return None;
        }
        out.extend(positional);
        Some(out)
    }

    /// What a `draw` command draws, if it reads a PDF file without a password.
    pub(crate) fn page_input(&self) -> Option<PageInput> {
        let mut words = self.command.split_whitespace();
        if words.next() != Some("draw") {
            return None;
        }
        let mut dpi = DEFAULT_DPI;
        while let Some(word) = words.next() {
            if word == "-p" {
                return None;
            }
            if word == "-r" {
                dpi = words.next()?.parse().ok()?;
            }
            if let Some(file) = word.strip_prefix("{files}/") {
                let first_page = words
                    .next()
                    .and_then(|pages| pages.split([',', '-']).next()?.parse().ok())
                    .unwrap_or(1);
                return file.ends_with(".pdf").then(|| PageInput {
                    file: format!("{FILES}/{file}"),
                    first_page,
                    dpi,
                });
            }
        }
        None
    }
}

/// Reads the cases due by `phase`.
pub(crate) fn read_cases(root: &Path, phase: u8) -> Result<Vec<Case>, String> {
    let path = root.join("parity/cases.tsv");
    let mut ids = BTreeSet::new();
    let mut cases = Vec::new();
    for [id, case_phase, rule, command] in tsv::read(&path, ["id", "phase", "rule", "command"])? {
        // The name becomes a file name, so keep it plain.
        let is_plain = id.starts_with(|ch: char| ch.is_ascii_alphanumeric())
            && id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || "-_.".contains(ch));
        if !is_plain {
            return Err(format!("case '{id}': use a-z, 0-9, '-', '_', and '.'"));
        }
        if !ids.insert(id.clone()) {
            return Err(format!("case '{id}' is listed twice"));
        }
        let case = Case {
            phase: case_phase
                .parse()
                .map_err(|_| format!("case '{id}': bad phase '{case_phase}'"))?,
            rule: rule
                .parse::<Rule>()
                .map_err(|error| format!("case '{id}': {error}"))?,
            id,
            command,
        };
        if case.phase <= phase {
            cases.push(case);
        }
    }
    Ok(cases)
}

/// One row of `parity/corpus.tsv`.
#[derive(Debug, Clone)]
pub(crate) struct CorpusFile {
    pub(crate) file: String,
    /// Empty for files that `corpus make` creates, because they can differ from run to run.
    pub(crate) sha256: String,
    /// Where to get it: a web address, a `local:` path in the repository, or the command that makes it.
    pub(crate) url: String,
}

/// One row of `parity/external_corpus.tsv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalCorpusEntry {
    pub(crate) id: String,
    pub(crate) suite: String,
    pub(crate) license: String,
    pub(crate) sha256: String,
    pub(crate) url: String,
    pub(crate) rel_path: String,
}

pub(crate) fn read_corpus(root: &Path) -> Result<Vec<CorpusFile>, String> {
    let columns = ["file", "sha256", "url", "license", "phase"];
    let rows = tsv::read(&root.join("parity/corpus.tsv"), columns)?;
    Ok(rows
        .into_iter()
        .map(|[file, sha256, url, _, _]| CorpusFile { file, sha256, url })
        .collect())
}

/// Reads and validates `parity/external_corpus.tsv`.
pub(crate) fn read_external_corpus(root: &Path) -> Result<Vec<ExternalCorpusEntry>, String> {
    let path = root.join("parity/external_corpus.tsv");
    let raw = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut entries = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();
    for (index, raw_line) in raw.lines().enumerate() {
        let line_no = index + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = raw_line.split('\t').map(str::trim).collect();
        if entries.is_empty()
            && cols.as_slice() == ["id", "suite", "license", "sha256", "url", "rel_path"]
        {
            continue;
        }
        let [id, suite, license, digest, url, rel_path] = cols.as_slice() else {
            return Err(format!(
                "parity/external_corpus.tsv:{line_no}: expected 6 columns, found {}",
                cols.len()
            ));
        };
        if id.is_empty() || suite.is_empty() || license.is_empty() {
            return Err(format!(
                "parity/external_corpus.tsv:{line_no}: id, suite, and license must be non-empty"
            ));
        }
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "parity/external_corpus.tsv:{line_no}: invalid SHA-256 '{digest}'"
            ));
        }
        if !url.starts_with("https://") {
            return Err(format!(
                "parity/external_corpus.tsv:{line_no}: URL must start with https:// ('{url}')"
            ));
        }
        if rel_path.is_empty()
            || rel_path.starts_with('/')
            || rel_path.contains('\\')
            || rel_path.contains(':')
            || rel_path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(format!(
                "parity/external_corpus.tsv:{line_no}: invalid rel_path '{rel_path}'"
            ));
        }
        if !seen_ids.insert((*id).to_owned()) {
            return Err(format!(
                "parity/external_corpus.tsv:{line_no}: duplicate id '{id}'"
            ));
        }
        if !seen_paths.insert((*rel_path).to_owned()) {
            return Err(format!(
                "parity/external_corpus.tsv:{line_no}: duplicate rel_path '{rel_path}'"
            ));
        }
        entries.push(ExternalCorpusEntry {
            id: (*id).to_owned(),
            suite: (*suite).to_owned(),
            license: (*license).to_owned(),
            sha256: digest.to_ascii_lowercase(),
            url: (*url).to_owned(),
            rel_path: (*rel_path).to_owned(),
        });
    }
    Ok(entries)
}

/// Returns whether `row` is already cached in `parity/files/` or has an existing local source.
pub(crate) fn is_corpus_row_available(root: &Path, row: &CorpusFile) -> bool {
    if root.join(FILES).join(&row.file).is_file() {
        return true;
    }
    if let Some(rel) = row.url.strip_prefix("local:") {
        return root.join(rel).is_file();
    }
    let source = Path::new(&row.url);
    source.is_absolute() && source.is_file()
}

/// Makes sure that corpus files are present and unchanged.
///
/// A missing file is copied if its `url` starts with `local:` or is an absolute path on this
/// computer. Remote `https://` files are expected to be fetched beforehand by
/// `cargo xtask fetch-corpus`.
///
/// # Errors
///
/// Lists every file that is missing, changed, or not in the table.
pub(crate) fn prepare<'a>(
    root: &Path,
    files: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    let corpus: BTreeMap<String, CorpusFile> = read_corpus(root)?
        .into_iter()
        .map(|row| (row.file.clone(), row))
        .collect();
    let wanted: BTreeSet<&str> = files.into_iter().collect();
    let problems: Vec<String> = wanted
        .into_iter()
        .filter_map(|name| {
            let result = corpus.get(name).map_or_else(
                || Err("not listed in parity/corpus.tsv".to_owned()),
                |row| prepare_file(root, row),
            );
            result.err().map(|error| format!("{name}: {error}"))
        })
        .collect();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "corpus files are not ready:\n  {}",
            problems.join("\n  ")
        ))
    }
}

pub(crate) fn prepare_file(root: &Path, row: &CorpusFile) -> Result<(), String> {
    let target = root.join(FILES).join(&row.file);
    if !target.is_file() {
        if let Some(rel) = row.url.strip_prefix("local:") {
            let source = root.join(rel);
            if !source.is_file() {
                return Err(format!("missing; get it from {}", row.url));
            }
            copy_into_cache(&source, &target)?;
        } else if row.url.starts_with("https://") {
            return Err(format!(
                "missing; run `cargo xtask fetch-corpus` or get it from {}",
                row.url
            ));
        } else {
            let source = Path::new(&row.url);
            if !(source.is_absolute() && source.is_file()) {
                return Err(format!("missing; get it from {}", row.url));
            }
            copy_into_cache(source, &target)?;
        }
    }
    if row.sha256.is_empty() {
        return Ok(());
    }
    let actual = sha256(&fs::read(&target).map_err(|error| error.to_string())?);
    if actual == row.sha256 {
        Ok(())
    } else {
        Err(format!("changed: expected {}, got {actual}", row.sha256))
    }
}

fn copy_into_cache(source: &Path, target: &Path) -> Result<(), String> {
    if let Some(folder) = target.parent() {
        fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    }
    fs::copy(source, target)
        .map(|_| ())
        .map_err(|error| format!("cannot copy it: {error}"))
}

/// The SHA-256 digest as lowercase hexadecimal.
pub(crate) fn sha256(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        // Writing to a String cannot fail.
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// A person's decision about one difference.
#[derive(Debug, Clone)]
pub(crate) struct Judgement {
    pub(crate) verdict: Verdict,
    /// Digest of our result when it was judged; another result needs another look.
    pub(crate) ours_sha256: String,
}

/// Reads the verdicts, by case.
pub(crate) fn read_verdicts(root: &Path) -> Result<BTreeMap<String, Judgement>, String> {
    let path = root.join("parity/verdicts.tsv");
    let mut verdicts = BTreeMap::new();
    for [case, verdict, evidence, ours_sha256] in
        tsv::read(&path, ["case", "verdict", "evidence", "ours_sha256"])?
    {
        let verdict = verdict
            .parse::<Verdict>()
            .map_err(|error| format!("verdict for {case}: {error}"))?;
        match verdict {
            Verdict::Same => {
                return Err(format!(
                    "verdict for {case}: only the thresholds can decide 'same'"
                ));
            }
            Verdict::Better | Verdict::Equal if evidence.trim().is_empty() => {
                return Err(format!("verdict for {case}: '{verdict}' needs evidence"));
            }
            _ => {}
        }
        let judgement = Judgement {
            verdict,
            ours_sha256,
        };
        if verdicts.insert(case.clone(), judgement).is_some() {
            return Err(format!("{case} has two verdicts"));
        }
    }
    Ok(verdicts)
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Case>();
    assert_send_sync::<PageInput>();
    assert_send_sync::<CorpusFile>();
    assert_send_sync::<Judgement>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_paired_text_arguments_for_raster_draw_cases() {
        let raster = case("draw -q -r 72 -c rgb -F pam -o {out} {files}/a.pdf 1-2");
        assert_eq!(
            raster
                .text_pair_arguments("pair.txt")
                .expect("paired")
                .join(" "),
            "draw -q -F txt -o pair.txt parity/files/a.pdf 1-2"
        );
        let reflow = case("draw -q -r 72 -W 300 -H 400 -S 12 -X -F pam -o {out} {files}/a.epub");
        assert_eq!(
            reflow
                .text_pair_arguments("pair.txt")
                .expect("paired")
                .join(" "),
            "draw -q -F txt -o pair.txt -W 300 -H 400 -S 12 -X parity/files/a.epub"
        );
        assert_eq!(
            case("draw -q -r 72 -F pam -o {out} {files}/a.png").text_pair_arguments("p.txt"),
            None
        );
        assert_eq!(
            case("info {files}/a.pdf").text_pair_arguments("p.txt"),
            None
        );
    }

    fn case(command: &str) -> Case {
        Case {
            id: "x".to_owned(),
            phase: 1,
            rule: Rule::Raster,
            command: command.to_owned(),
        }
    }

    #[test]
    fn finds_the_page_a_command_draws() {
        let input = case("draw -q -r 150 -F pam -o {out} {files}/a.pdf 3-5").page_input();
        let expected = PageInput {
            file: "parity/files/a.pdf".to_owned(),
            first_page: 3,
            dpi: 150,
        };
        assert_eq!(input, Some(expected));
        assert_eq!(case("draw {files}/a.svg").page_input(), None);
        assert_eq!(case("info {files}/a.pdf").page_input(), None);
    }

    #[test]
    fn fills_in_paths() {
        let case = case("draw -o {out} {files}/a.pdf");
        assert_eq!(
            case.arguments("o.pam").join(" "),
            "draw -o o.pam parity/files/a.pdf"
        );
        assert_eq!(case.files().collect::<Vec<_>>(), ["a.pdf"]);
    }

    #[test]
    fn hashes_match_the_standard() {
        assert!(sha256(b"abc").starts_with("ba7816bf8f01cfea"));
    }

    #[test]
    fn the_tables_in_the_repository_are_well_formed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let corpus_rows = read_corpus(&root).unwrap();
        let corpus_by_file: BTreeMap<String, CorpusFile> = corpus_rows
            .into_iter()
            .map(|row| (row.file.clone(), row))
            .collect();
        for case in read_cases(&root, u8::MAX).unwrap() {
            for file in case.files() {
                assert!(corpus_by_file.contains_key(file), "{}: {file}", case.id);
            }
        }
        let external = read_external_corpus(&root).unwrap();
        assert!(
            external.len() >= 42,
            "expected at least 42 external corpus entries, found {}",
            external.len()
        );
        for entry in &external {
            let registered = corpus_by_file.get(&entry.rel_path).unwrap_or_else(|| {
                panic!(
                    "external corpus entry '{}' ({}) missing from parity/corpus.tsv",
                    entry.id, entry.rel_path
                )
            });
            assert_eq!(registered.sha256, entry.sha256, "{}", entry.id);
            assert_eq!(registered.url, entry.url, "{}", entry.id);
        }
        read_verdicts(&root).unwrap();
    }

    #[test]
    fn prepare_file_resolves_local_and_https_sources() {
        let dir = std::env::temp_dir().join(format!("rupdf-cases-local-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tests/corpus")).unwrap();
        let payload = b"%PDF-1.4\n%%EOF\n";
        let digest = sha256(payload);
        fs::write(dir.join("tests/corpus/sample.pdf"), payload).unwrap();

        let local_row = CorpusFile {
            file: "sample.pdf".to_owned(),
            sha256: digest.clone(),
            url: "local:tests/corpus/sample.pdf".to_owned(),
        };
        assert!(is_corpus_row_available(&dir, &local_row));
        prepare_file(&dir, &local_row).unwrap();
        assert!(dir.join("parity/files/sample.pdf").is_file());

        let https_missing = CorpusFile {
            file: "remote/missing.pdf".to_owned(),
            sha256: digest.clone(),
            url: "https://example.com/missing.pdf".to_owned(),
        };
        assert!(!is_corpus_row_available(&dir, &https_missing));
        assert!(prepare_file(&dir, &https_missing).is_err());

        fs::create_dir_all(dir.join("parity/files/remote")).unwrap();
        fs::write(dir.join("parity/files/remote/cached.pdf"), payload).unwrap();
        let https_cached = CorpusFile {
            file: "remote/cached.pdf".to_owned(),
            sha256: digest,
            url: "https://example.com/cached.pdf".to_owned(),
        };
        assert!(is_corpus_row_available(&dir, &https_cached));
        prepare_file(&dir, &https_cached).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
