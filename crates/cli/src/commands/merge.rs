//! `rupdf merge` -- combine pages from multiple PDF files using [`rupdf_pdf::syntax::Graft`].

use std::fs;
use std::path::Path;
use std::sync::Arc;

use rupdf_pdf::syntax::write::{Garbage, StreamMode, WriteOptions, save};
use rupdf_pdf::syntax::{Edit, File, Graft, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::RunIo;
use crate::pages::parse_page_range;

const MERGE_SHORT: &str = "o:O:p:gzlS";
const MERGE_LONG: &[LongFlag] = &[
    LongFlag::switch("deterministic"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs the `merge` command.
///
/// Arguments follow `mutool merge -o out.pdf file1.pdf [pages] file2.pdf [pages] ...`.
///
/// # Errors
///
/// Returns [`CliError`] if inputs are missing, unreadable, or page specs are invalid.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: MERGE_SHORT,
        long: MERGE_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let output_path = parsed.value('o').unwrap_or("out.pdf");
    let password = parsed.value('p').map(str::to_owned);
    let sources = group_input_specs(parsed.positionals());

    let mut edit = Edit::new(&File::empty());
    let mut source_reports: Vec<Value> = Vec::new();
    let mut total_pages = 0_usize;

    for (path, range_opt) in &sources {
        let bytes: Arc<[u8]> = fs::read(path)
            .map_err(|err| CliError::runtime(format!("cannot read {path:?}: {err}")))?
            .into();
        let src_file = File::open(
            bytes,
            &OpenOptions {
                password: password.clone(),
                ..OpenOptions::default()
            },
        )?;
        let src_count = src_file.page_count();
        let selected = match range_opt {
            Some(spec_str) => parse_page_range(spec_str, src_count)?,
            None => (0..src_count).collect(),
        };
        let mut graft = Graft::new(&src_file);
        graft.pages(&mut edit, &selected, total_pages)?;
        total_pages += selected.len();
        source_reports.push(json!({
            "input": path,
            "source_pages": src_count,
            "merged_pages": selected.len(),
        }));
    }

    let file = edit.commit();
    let garbage = match parsed.count('g') {
        0 => Garbage::None,
        1 => Garbage::Unused,
        2 => Garbage::Compact,
        3 => Garbage::MergeDuplicates,
        _ => Garbage::MergeStreams,
    };
    let linearize = parsed.has('l');
    let write_opts = WriteOptions {
        streams: if parsed.has('z') {
            StreamMode::Compress
        } else {
            StreamMode::Keep
        },
        garbage,
        object_streams: parsed.has('S') && !linearize,
        linearize,
        deterministic: parsed.has_long("deterministic"),
        ..WriteOptions::default()
    };
    save(&file, output_path, &write_opts)?;

    if json_mode {
        io.write_json(&json!({
            "command": "merge",
            "output": output_path,
            "total_pages": total_pages,
            "sources": source_reports,
        }))?;
    }

    Ok(())
}

/// Pairs each input PDF path with its optional following page-range argument.
fn group_input_specs(args: &[String]) -> Vec<(String, Option<String>)> {
    let mut groups: Vec<(String, Option<String>)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let path = args[i].clone();
        i += 1;
        let range = if let Some(next) = args.get(i)
            && !Path::new(next).exists()
            && looks_like_page_spec(next)
        {
            i += 1;
            Some(next.clone())
        } else {
            None
        };
        groups.push((path, range));
    }
    groups
}

fn looks_like_page_spec(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if matches!(lower.as_str(), "all" | "odd" | "even" | "n" | "end") {
        return true;
    }
    if lower.ends_with(".pdf") {
        return false;
    }
    token.chars().all(|c| {
        c.is_ascii_digit()
            || matches!(
                c,
                ',' | '-' | 'n' | 'N' | 'r' | 'R' | ':' | 'o' | 'd' | 'e' | 'v' | 'a' | 'l'
            )
    })
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} merge [options] -o <out.pdf> <in1.pdf> [pages] [<in2.pdf> [pages] ...]\n\
         \n\
         Merge pages from multiple PDF files, deduplicating shared resources per source.\n\
         \n\
         Options:\n\
           -o <out.pdf>     Output PDF path (default out.pdf)\n\
           -p <password>    Password for encrypted input PDFs\n\
           -g               Garbage collect (-g..-gggg)\n\
           -z               Compress streams\n\
           -l               Linearize output PDF\n\
           -S               Use PDF 1.5 object streams\n\
           --deterministic  Produce byte-identical output\n\
           --json           Emit JSON summary",
        io.program
    )?;
    Ok(())
}
