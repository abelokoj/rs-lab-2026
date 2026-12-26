//! `rupdf merge` -- combine pages from multiple PDF files using [`rupdf_pdf::syntax::Graft`].

use std::fs;
use std::path::Path;
use std::sync::Arc;

use rupdf_core::CancelToken;
use rupdf_pdf::content::{Sanitizer, rewrite_pages};
use rupdf_pdf::protect::{
    CollateOptions, CollateOrder, DeduplicateOptions, ResubsetOptions, collate_interleave,
    collect_pages, deduplicate, resubset_fonts,
};
use rupdf_pdf::resource::Loader;
use rupdf_pdf::syntax::write::{Garbage, StreamMode, save};
use rupdf_pdf::syntax::{Edit, File, Graft, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, build_loader_options};
use crate::pages::parse_page_range;
use crate::pdf_fmt::parse_pdf_write_options;

const MERGE_SHORT: &str = "o:O:p:gzlS";
const MERGE_LONG: &[LongFlag] = &[
    LongFlag::switch("collate"),
    LongFlag::switch("reverse-second"),
    LongFlag::value("group-size"),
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
    let parsed_write = parse_pdf_write_options(parsed.values('O'))?;
    let password = parsed.value('p').map(str::to_owned);
    let reverse_second = parsed.has_long("reverse-second");
    let collate = parsed.has_long("collate") || reverse_second;
    let group_size = match parsed.long_value("group-size") {
        Some(raw) => {
            let n: usize = raw.parse().map_err(|_| {
                CliError::usage(format!(
                    "invalid --group-size {raw:?}; expected positive int"
                ))
            })?;
            if n == 0 {
                return Err(CliError::usage("--group-size must be at least 1"));
            }
            n
        }
        None => 1,
    };
    let sources = group_input_specs(parsed.positionals());

    let mut source_reports: Vec<Value> = Vec::new();
    let total_pages: usize;
    let mut file = if collate {
        let mut prepared_files: Vec<File> = Vec::with_capacity(sources.len());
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
            let (selected_file, merged_count) = match range_opt {
                Some(spec_str) => {
                    let selected = parse_page_range(spec_str, src_count)?;
                    let count = selected.len();
                    (collect_pages(&src_file, &selected)?, count)
                }
                None => (src_file, src_count),
            };
            prepared_files.push(selected_file);
            source_reports.push(json!({
                "input": path,
                "source_pages": src_count,
                "merged_pages": merged_count,
            }));
        }
        let file_refs: Vec<&File> = prepared_files.iter().collect();
        let mut opts = CollateOptions::default();
        opts.order = if reverse_second {
            CollateOrder::ReverseSecond
        } else {
            CollateOrder::Forward
        };
        opts.group_size = group_size;
        let collated = collate_interleave(&file_refs, &opts)?;
        total_pages = collated.page_count();
        collated
    } else {
        let mut edit = Edit::new(&File::empty());
        let mut running_pages = 0_usize;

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
            graft.merge_pages(&mut edit, &selected, running_pages)?;
            running_pages += selected.len();
            source_reports.push(json!({
                "input": path,
                "source_pages": src_count,
                "merged_pages": selected.len(),
            }));
        }
        total_pages = running_pages;
        edit.commit()
    };
    let cancel = CancelToken::new();

    if parsed_write.sanitize {
        let loader = Loader::new(file.clone(), build_loader_options(&parsed)?);
        let all_pages: Vec<usize> = (0..file.page_count()).collect();
        let mut clean_edit = Edit::new(&file);
        let mut sanitizer = Sanitizer::new();
        rewrite_pages(
            &mut clean_edit,
            &loader,
            &all_pages,
            &mut sanitizer,
            &cancel,
        )?;
        file = clean_edit.commit();
    }
    if parsed_write.subset_fonts {
        let loader = Loader::new(file.clone(), build_loader_options(&parsed)?);
        let (resub, _) = resubset_fonts(&file, &loader, &ResubsetOptions::default(), &cancel)?;
        file = resub;
    }
    if parsed_write.deduplicate {
        let (deduped, _) = deduplicate(&file, &DeduplicateOptions::default(), &cancel)?;
        file = deduped;
    }

    let flag_garbage = match parsed.count('g') {
        0 => Garbage::None,
        1 => Garbage::Unused,
        2 => Garbage::Compact,
        3 => Garbage::MergeDuplicates,
        _ => Garbage::MergeStreams,
    };
    let mut write_opts = parsed_write.write;
    write_opts.garbage = write_opts.garbage.max(flag_garbage);
    if parsed.has('z') {
        write_opts.streams = StreamMode::Compress;
    }
    if parsed.has('l') {
        write_opts.linearize = true;
    }
    if parsed.has('S') {
        write_opts.object_streams = true;
    }
    if write_opts.linearize {
        write_opts.object_streams = false;
        write_opts.ascii = false;
        write_opts.pretty = false;
    }
    if parsed.has_long("deterministic") {
        write_opts.deterministic = true;
    }
    save(&file, output_path, &write_opts)?;

    if json_mode {
        io.write_json(&json!({
            "command": "merge",
            "output": output_path,
            "total_pages": total_pages,
            "collated": collate,
            "reverse_second": reverse_second,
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
         Merge pages from multiple PDF files, preserving forms, outlines, layers, page labels,\n\
         and named destinations.\n\
         \n\
         Options:\n\
           -o <out.pdf>       Output PDF path (default out.pdf)\n\
           -O <options>       Comma-separated PDF write options (compress, compress-fonts,\n\
                              compress-images, decompress, ascii, pretty, linearize, clean,\n\
                              sanitize, garbage, compact, deduplicate, object-streams)\n\
           -p <password>      Password for encrypted input PDFs\n\
           -g                 Garbage collect (-g..-gggg)\n\
           -z                 Compress streams\n\
           -l                 Linearize output PDF\n\
           -S                 Use PDF 1.5 object streams\n\
           --collate          Interleave pages from input files round-robin\n\
           --reverse-second   Reverse the second input file while collating (duplex scan merge)\n\
           --group-size <N>   Consecutive pages taken per file each round when collating (default 1)\n\
           --deterministic    Produce byte-identical output\n\
           --json             Emit JSON summary",
        io.program
    )?;
    Ok(())
}
