//! The coverage ledger: one row in `parity/api.tsv` for everything `MuPDF` offers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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
pub(crate) fn check(rows: &[Row], phase: u8) -> Result<(), Vec<String>> {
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
            Status::Done | Status::Na => {}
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
    let due = rows.iter().filter(|row| row.phase <= phase).count();
    match check(&rows, phase) {
        Ok(()) => {
            println!("ledger: all {due} rows due by phase {phase} are finished");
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
