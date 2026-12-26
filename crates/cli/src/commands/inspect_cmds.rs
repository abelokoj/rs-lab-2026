//! Inspection and utility subcommands: `trace`, `grep`, and `cmapdump`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File as FsFile};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rupdf::{Document, OpenOptions};
use rupdf_codec::crypto::md5;
use rupdf_core::CancelToken;
use rupdf_core::number::format_real_f32;
use rupdf_display::{Device, DisplayList, Event, ReplayOptions, TraceDevice};
use rupdf_font::WritingMode;
use rupdf_font::cmap::CMap;
use rupdf_stext::{
    FlattenOptions, NeedleSyntax, SearchIndex, SearchOptions, Searcher, StextOptions, TextPage,
};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{
    DirCMapSource, OpenOptionFlags, RunIo, apply_parsed_resource_dirs, build_open_options,
    hex_lower, write_output_bytes,
};
use crate::pages::parse_page_ranges;

const TRACE_SHORT: &str = "p:o:W:H:S:U:Xd";
const TRACE_LONG: &[LongFlag] = &[
    LongFlag::value("password"),
    LongFlag::value("output"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

const GREP_SHORT: &str = "p:iIrESwclnoHm:qO:P:T:";
const GREP_LONG: &[LongFlag] = &[
    LongFlag::switch("whole-words"),
    LongFlag::switch("regex"),
    LongFlag::switch("exact"),
    LongFlag::switch("ignore-case"),
    LongFlag::switch("case-sensitive"),
    LongFlag::switch("ignore-diacritics"),
    LongFlag::switch("keep-lines"),
    LongFlag::switch("keep-paragraphs"),
    LongFlag::switch("keep-hyphens"),
    LongFlag::value("index"),
    LongFlag::switch("count"),
    LongFlag::switch("files-with-matches"),
    LongFlag::switch("page-number"),
    LongFlag::switch("line-number"),
    LongFlag::switch("only-matching"),
    LongFlag::switch("with-filename"),
    LongFlag::switch("no-filename"),
    LongFlag::value("max-count"),
    LongFlag::switch("quiet"),
    LongFlag::value("stext-options"),
    LongFlag::value("pages"),
    LongFlag::value("threads"),
    LongFlag::value("password"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

const CMAPDUMP_SHORT: &str = "o:F:I:";
const CMAPDUMP_LONG: &[LongFlag] = &[
    LongFlag::value("format"),
    LongFlag::value("output"),
    LongFlag::value("include"),
];

/// Counters summarizing every [`Event`] kind emitted on a page.
#[derive(Debug, Default, Clone)]
struct EventStats {
    total: usize,
    fill_path: usize,
    stroke_path: usize,
    clip_path: usize,
    fill_text: usize,
    stroke_text: usize,
    clip_text: usize,
    ignore_text: usize,
    fill_shading: usize,
    fill_image: usize,
    fill_stencil: usize,
    clip_stencil: usize,
    groups: usize,
    masks: usize,
    tiles: usize,
    layers: usize,
    structures: usize,
}

impl EventStats {
    fn record(&mut self, list: &DisplayList) {
        for event in list.events() {
            self.total += 1;
            match event {
                Event::FillPath { .. } => self.fill_path += 1,
                Event::StrokePath { .. } => self.stroke_path += 1,
                Event::ClipPath { .. } | Event::ClipStrokePath { .. } => self.clip_path += 1,
                Event::FillText { .. } => self.fill_text += 1,
                Event::StrokeText { .. } => self.stroke_text += 1,
                Event::ClipText { .. } | Event::ClipStrokeText { .. } => self.clip_text += 1,
                Event::IgnoreText { .. } => self.ignore_text += 1,
                Event::FillShading { .. } => self.fill_shading += 1,
                Event::FillImage { .. } => self.fill_image += 1,
                Event::FillStencil { .. } => self.fill_stencil += 1,
                Event::ClipStencil { .. } => self.clip_stencil += 1,
                Event::BeginGroup(_) => self.groups += 1,
                Event::BeginMask(_) => self.masks += 1,
                Event::BeginTile(_) => self.tiles += 1,
                Event::BeginLayer(_) => self.layers += 1,
                Event::BeginStructure { .. } => self.structures += 1,
                _ => {}
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        self.total += other.total;
        self.fill_path += other.fill_path;
        self.stroke_path += other.stroke_path;
        self.clip_path += other.clip_path;
        self.fill_text += other.fill_text;
        self.stroke_text += other.stroke_text;
        self.clip_text += other.clip_text;
        self.ignore_text += other.ignore_text;
        self.fill_shading += other.fill_shading;
        self.fill_image += other.fill_image;
        self.fill_stencil += other.fill_stencil;
        self.clip_stencil += other.clip_stencil;
        self.groups += other.groups;
        self.masks += other.masks;
        self.tiles += other.tiles;
        self.layers += other.layers;
        self.structures += other.structures;
    }

    fn to_json(&self) -> Value {
        json!({
            "total": self.total,
            "fill_path": self.fill_path,
            "stroke_path": self.stroke_path,
            "clip_path": self.clip_path,
            "fill_text": self.fill_text,
            "stroke_text": self.stroke_text,
            "clip_text": self.clip_text,
            "ignore_text": self.ignore_text,
            "fill_shading": self.fill_shading,
            "fill_image": self.fill_image,
            "fill_stencil": self.fill_stencil,
            "clip_stencil": self.clip_stencil,
            "groups": self.groups,
            "masks": self.masks,
            "tiles": self.tiles,
            "layers": self.layers,
            "structures": self.structures,
        })
    }
}

/// Runs `rupdf trace`.
pub(crate) fn run_trace(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: TRACE_SHORT,
        long: TRACE_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} trace [options] <file> [pages...]\n\
             \n\
             Dump deterministic XML display-list drawing events and event count statistics.\n\
             \n\
             Options:\n\
               -p <password>  Password for encrypted PDFs\n\
               -o <file>      Output file (default: stdout)\n\
               -W <pt>        Page width for reflowable layout\n\
               -H <pt>        Page height for reflowable layout\n\
               -S <pt>        Base font size for reflowable layout\n\
               -U <css>       User CSS stylesheet\n\
               -X             Disable document CSS styles\n\
               -d             Print event count summary to stderr\n\
               --json         Emit JSON trace metadata and event summary",
            io.program
        )?;
        return Ok(());
    }

    let input = &parsed.positionals()[0];
    let page_specs = &parsed.positionals()[1..];
    let show_stats = parsed.has('d');
    let password = parsed.value('p').or_else(|| parsed.long_value("password"));
    let output_path = parsed.value('o').or_else(|| parsed.long_value("output"));

    let open_opts = build_open_options(&OpenOptionFlags {
        password,
        width: parsed.parse_f32('W')?,
        height: parsed.parse_f32('H')?,
        font_size: parsed.parse_f32('S')?,
        user_css_path: parsed.value('U'),
        disable_doc_css: parsed.has('X'),
        low_memory: false,
        memory_limit: None,
        font_dirs: parsed.long_values("font-dir"),
        cmap_dirs: parsed.long_values("cmap-dir"),
        ..OpenOptionFlags::default()
    })?;

    let doc = Document::open_with(input, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(format!(
            "document {input:?} requires a password (pass -p)"
        )));
    }
    let page_count = doc.try_page_count(doc.cancel_token())?;
    let pages = parse_page_ranges(page_specs, page_count)?;

    let mut xml = Vec::new();
    xml.extend_from_slice(b"<?xml version=\"1.0\"?>\n<document>\n");

    let mut total_stats = EventStats::default();
    let mut page_json = Vec::with_capacity(pages.len());

    for &page_index in &pages {
        let page = doc.page(page_index)?;
        let list = page.display_list()?;
        let bounds = list.bounds();
        let mut stats = EventStats::default();
        stats.record(&list);
        total_stats.merge(&stats);

        let mediabox = if bounds.is_infinite() {
            "infinite".to_owned()
        } else {
            format!(
                "{} {} {} {}",
                format_real_f32(bounds.x0),
                format_real_f32(bounds.y0),
                format_real_f32(bounds.x1),
                format_real_f32(bounds.y1),
            )
        };
        let mut page_xml = Vec::new();
        writeln!(
            page_xml,
            "<page number=\"{}\" mediabox=\"{mediabox}\">",
            page_index + 1
        )?;
        let mut device = TraceDevice::new(&mut page_xml);
        list.replay(&mut device, &ReplayOptions::default())?;
        device.finish()?;
        page_xml.extend_from_slice(b"</page>\n");

        if json_mode {
            page_json.push(json!({
                "page": page_index + 1,
                "mediabox": [bounds.x0, bounds.y0, bounds.x1, bounds.y1],
                "stats": stats.to_json(),
                "xml": String::from_utf8_lossy(&page_xml),
            }));
        }
        xml.extend_from_slice(&page_xml);
    }
    xml.extend_from_slice(b"</document>\n");

    if output_path.is_some() {
        write_output_bytes(io, output_path, &xml)?;
    } else if !json_mode {
        io.stdout.write_all(&xml)?;
    }

    if show_stats {
        writeln!(
            io.stderr,
            "trace: {} pages, {} events (fill_path={}, stroke_path={}, fill_text={}, images={})",
            pages.len(),
            total_stats.total,
            total_stats.fill_path,
            total_stats.stroke_path,
            total_stats.fill_text,
            total_stats.fill_image
        )?;
    }

    if json_mode {
        io.write_json(&json!({
            "command": "trace",
            "input": input,
            "output": output_path,
            "page_count": page_count,
            "traced_pages": pages.len(),
            "stats": total_stats.to_json(),
            "pages": page_json,
        }))?;
    }

    Ok(())
}

/// One grep hit within a single file.
#[derive(Debug, Clone)]
struct GrepMatch {
    page: usize,
    line_text: String,
    matched: String,
    quads: Vec<[f32; 8]>,
}

/// Per-file grep outcome.
#[derive(Debug, Clone)]
struct FileGrepResult {
    file: String,
    matches: Vec<GrepMatch>,
}

/// Runs `rupdf grep`.
pub(crate) fn run_grep(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: GREP_SHORT,
        long: GREP_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help {
        write_grep_help(io)?;
        return Ok(());
    }
    if parsed.positionals().len() < 2 {
        return Err(CliError::usage(
            "grep requires a pattern and at least one input file (pass -h for help)",
        ));
    }

    let pattern = &parsed.positionals()[0];
    let files = &parsed.positionals()[1..];
    let count_only = parsed.has('c') || parsed.has_long("count");
    let files_only = parsed.has('l') || parsed.has_long("files-with-matches");
    let only_matching = parsed.has('o') || parsed.has_long("only-matching");
    let quiet = parsed.has('q') || parsed.has_long("quiet");
    let show_page_numbers = parsed.has('n')
        || parsed.has_long("page-number")
        || parsed.has_long("line-number")
        || !count_only;
    let max_count = match parsed.value('m').or_else(|| parsed.long_value("max-count")) {
        Some(s) => Some(
            s.parse::<usize>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| CliError::usage(format!("invalid --max-count {s:?}")))?,
        ),
        None => None,
    };
    let stext_opts = match parsed
        .value('O')
        .or_else(|| parsed.long_value("stext-options"))
    {
        Some(raw) => StextOptions::parse(raw)?.0,
        None => StextOptions::default(),
    };
    let password = parsed
        .value('p')
        .or_else(|| parsed.long_value("password"))
        .map(str::to_owned);
    let page_spec = parsed
        .value('P')
        .or_else(|| parsed.long_value("pages"))
        .map(str::to_owned);

    let use_regex = parsed.has('r') || parsed.has_long("regex");
    let use_exact = parsed.has('E') || parsed.has_long("exact");
    let ignore_case = if parsed.has('I') || parsed.has_long("case-sensitive") {
        false
    } else if parsed.has('i') || parsed.has_long("ignore-case") {
        true
    } else {
        !use_regex && !use_exact
    };
    let ignore_diacritics = if parsed.has('S') || parsed.has_long("ignore-diacritics") {
        true
    } else {
        !use_exact && !use_regex
    };
    let whole_words = parsed.has('w') || parsed.has_long("whole-words");
    let keep_lines = parsed.has_long("keep-lines");
    let keep_paragraphs = parsed.has_long("keep-paragraphs");
    let keep_hyphens = parsed.has_long("keep-hyphens");
    let index_arg = parsed.long_value("index").map(str::to_owned);
    if let Some(ref idx_target) = index_arg
        && files.len() > 1
        && !Path::new(idx_target).is_dir()
    {
        return Err(CliError::usage(
            "--index <file> with multiple input documents requires an existing directory path",
        ));
    }

    let search_opts = SearchOptions {
        syntax: if use_regex {
            NeedleSyntax::Regexp
        } else if use_exact {
            NeedleSyntax::Exact
        } else {
            NeedleSyntax::Text
        },
        ignore_case,
        ignore_diacritics,
        whole_words,
        flatten: FlattenOptions {
            keep_lines,
            keep_paragraphs,
            keep_hyphens,
        },
    };

    let searcher = Searcher::new([pattern.as_str()], &search_opts)
        .map_err(|err| CliError::usage(format!("invalid search pattern {pattern:?}: {err}")))?;

    let threads = match parsed.value('T').or_else(|| parsed.long_value("threads")) {
        Some(s) => Some(
            s.parse::<usize>()
                .map_err(|_| CliError::usage(format!("invalid thread count {s:?}")))?,
        ),
        None => None,
    };

    let mut base_open_opts = OpenOptions::default();
    if let Some(ref pw) = password {
        base_open_opts = base_open_opts.with_password(pw.as_str());
    }
    base_open_opts = apply_parsed_resource_dirs(base_open_opts, &parsed)?;

    let search_one = |file_path: &String| -> CliResult<FileGrepResult> {
        let doc = Document::open_with(file_path, &base_open_opts)?;
        if doc.needs_password() {
            return Err(CliError::runtime(format!(
                "document {file_path:?} requires a password (pass -p)"
            )));
        }
        let page_count = doc.try_page_count(doc.cancel_token())?;
        let selected = match &page_spec {
            Some(spec_str) => parse_page_ranges(std::slice::from_ref(spec_str), page_count)?,
            None => (0..page_count).collect(),
        };
        let cancel = CancelToken::new();

        let (candidate_pages, cached_pages): (Vec<usize>, BTreeMap<usize, TextPage>) =
            if let Some(ref idx_target) = index_arg {
                let raw_doc_bytes = fs::read(file_path)?;
                let doc_hash = md5(&raw_doc_bytes);
                drop(raw_doc_bytes);
                let idx_path = if Path::new(idx_target).is_dir() {
                    Path::new(idx_target).join(format!("{}.idx", hex_lower(&doc_hash)))
                } else {
                    PathBuf::from(idx_target)
                };

                let existing_index = if idx_path.is_file() {
                    FsFile::open(&idx_path)
                        .ok()
                        .and_then(|f| SearchIndex::read_from(doc_hash, BufReader::new(f)).ok())
                } else {
                    None
                };

                if let Some(index) = existing_index {
                    let filtered = selected
                        .into_iter()
                        .filter(|&page_index| index.may_match(page_index, &searcher))
                        .collect();
                    (filtered, BTreeMap::new())
                } else {
                    let all_indices: Vec<usize> = (0..page_count).collect();
                    let extracted: Vec<(usize, TextPage)> = all_indices
                        .par_iter()
                        .map(|&p_idx| -> CliResult<(usize, TextPage)> {
                            let page = doc.page(p_idx)?;
                            let list = page.display_list()?;
                            let tp = TextPage::from_display_list(&list, &stext_opts, &cancel)?;
                            Ok((p_idx, tp))
                        })
                        .collect::<CliResult<Vec<_>>>()?;

                    let mut built_index = SearchIndex::new();
                    let mut cache = BTreeMap::new();
                    for (p_idx, tp) in extracted {
                        built_index.insert(p_idx, &tp);
                        if selected.binary_search(&p_idx).is_ok() || selected.contains(&p_idx) {
                            cache.insert(p_idx, tp);
                        }
                    }
                    if let Some(parent) = idx_path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        fs::create_dir_all(parent)?;
                    }
                    let mut out_idx = BufWriter::new(FsFile::create(&idx_path)?);
                    built_index.write_to(doc_hash, &mut out_idx)?;
                    out_idx.flush()?;

                    let filtered: Vec<usize> = selected
                        .into_iter()
                        .filter(|&page_index| built_index.may_match(page_index, &searcher))
                        .collect();
                    cache.retain(|k, _| filtered.contains(k));
                    (filtered, cache)
                }
            } else {
                (selected, BTreeMap::new())
            };

        let collect_page_hits = |page_index: usize, text_page: &TextPage| -> Vec<GrepMatch> {
            let hits = searcher.search_page(text_page, page_index);
            let mut out = Vec::with_capacity(hits.len());
            for hit in hits {
                let matched = text_page.copy(hit.chars.clone());
                let line_text = text_page
                    .line_of(hit.chars.start)
                    .and_then(|i| text_page.lines().get(i))
                    .map(|line| text_page.line_text(line))
                    .unwrap_or_default();
                let quads = hit
                    .quads
                    .iter()
                    .map(|q| {
                        [
                            q.ul.x, q.ul.y, q.ur.x, q.ur.y, q.ll.x, q.ll.y, q.lr.x, q.lr.y,
                        ]
                    })
                    .collect();
                out.push(GrepMatch {
                    page: page_index + 1,
                    line_text,
                    matched,
                    quads,
                });
            }
            out
        };

        let per_page: Vec<Vec<GrepMatch>> = candidate_pages
            .par_iter()
            .map(|&page_index| -> CliResult<Vec<GrepMatch>> {
                if let Some(cached) = cached_pages.get(&page_index) {
                    return Ok(collect_page_hits(page_index, cached));
                }
                let page = doc.page(page_index)?;
                let list = page.display_list()?;
                let text_page = TextPage::from_display_list(&list, &stext_opts, &cancel)?;
                Ok(collect_page_hits(page_index, &text_page))
            })
            .collect::<CliResult<Vec<_>>>()?;

        let mut matches: Vec<GrepMatch> = per_page.into_iter().flatten().collect();
        if let Some(limit) = max_count {
            matches.truncate(limit);
        }
        Ok(FileGrepResult {
            file: file_path.clone(),
            matches,
        })
    };

    let results: Vec<FileGrepResult> = if let Some(num_threads) = threads.filter(|&n| n > 0) {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .build()
            .map_err(|err| CliError::runtime(format!("failed to create thread pool: {err}")))?;
        pool.install(|| {
            files
                .par_iter()
                .map(search_one)
                .collect::<CliResult<Vec<_>>>()
        })?
    } else if files.len() > 1 {
        files
            .par_iter()
            .map(search_one)
            .collect::<CliResult<Vec<_>>>()?
    } else {
        files
            .iter()
            .map(search_one)
            .collect::<CliResult<Vec<_>>>()?
    };

    let total_matches: usize = results.iter().map(|r| r.matches.len()).sum();
    let show_filename = if parsed.has_long("no-filename") {
        false
    } else if parsed.has('H') || parsed.has_long("with-filename") {
        true
    } else {
        files.len() > 1
    };

    if json_mode {
        let files_json: Vec<Value> = results
            .iter()
            .map(|res| {
                let hits: Vec<Value> = res
                    .matches
                    .iter()
                    .map(|m| {
                        json!({
                            "page": m.page,
                            "match": m.matched,
                            "line": m.line_text,
                            "quads": m.quads,
                        })
                    })
                    .collect();
                json!({
                    "file": res.file,
                    "match_count": res.matches.len(),
                    "matches": hits,
                })
            })
            .collect();
        io.write_json(&json!({
            "command": "grep",
            "pattern": pattern,
            "regex": use_regex,
            "ignore_case": ignore_case,
            "ignore_diacritics": ignore_diacritics,
            "whole_words": whole_words,
            "total_matches": total_matches,
            "files": files_json,
        }))?;
    } else if quiet {
        // Quiet mode suppresses standard match output.
    } else if files_only {
        for res in &results {
            if !res.matches.is_empty() {
                writeln!(io.stdout, "{}", res.file)?;
            }
        }
    } else if count_only {
        for res in &results {
            if show_filename {
                writeln!(io.stdout, "{}:{}", res.file, res.matches.len())?;
            } else {
                writeln!(io.stdout, "{}", res.matches.len())?;
            }
        }
    } else {
        for res in &results {
            for hit in &res.matches {
                let text = if only_matching || hit.line_text.is_empty() {
                    &hit.matched
                } else {
                    &hit.line_text
                };
                match (show_filename, show_page_numbers) {
                    (true, true) => writeln!(io.stdout, "{}:{}:{}", res.file, hit.page, text)?,
                    (true, false) => writeln!(io.stdout, "{}:{}", res.file, text)?,
                    (false, true) => writeln!(io.stdout, "{}:{}", hit.page, text)?,
                    (false, false) => writeln!(io.stdout, "{text}")?,
                }
            }
        }
    }

    Ok(())
}

fn write_grep_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} grep [options] <pattern> <file> [file...]\n\
         \n\
         Search text or regular expressions across pages and multiple documents in parallel.\n\
         \n\
         Options:\n\
           -p / --password <pw>       Password for encrypted PDFs\n\
           -i / --ignore-case         Ignore case (default for plain text)\n\
           -I / --case-sensitive      Case-sensitive search\n\
           -r / --regex               Regular expression search\n\
           -E / --exact               Exact literal match\n\
           -S / --ignore-diacritics   Ignore diacritics / accents\n\
           -w / --whole-words         Whole words only\n\
           --keep-lines               Preserve line breaks instead of joining lines with spaces\n\
           --keep-paragraphs          Preserve paragraph breaks during text flattening\n\
           --keep-hyphens             Preserve trailing line-break hyphens without dehyphenating\n\
           --index <file>             Load or build a persistent trigram SearchIndex file\n\
           -c / --count               Print match count per file\n\
           -l / --files-with-matches  Print only matching file paths\n\
           -n / --page-number         Prefix output with 1-based page numbers\n\
           -o / --only-matching       Print only the matched substring\n\
           -H / --with-filename       Always prefix output lines with filename\n\
           --no-filename              Never prefix output lines with filename\n\
           -m / --max-count <N>       Stop after N matches per file\n\
           -q / --quiet               Suppress normal match output\n\
           -O / --stext-options <o>   Structured-text options (e.g. recover-text,dehyphenate)\n\
           -P / --pages <pages>       Restrict search to page range\n\
           -T / --threads <threads>   Worker threads for parallel search\n\
           --json                     Emit JSON match report",
        io.program
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
struct CodespaceEntry {
    len: u8,
    low: u32,
    high: u32,
}

#[derive(Debug, Clone)]
struct CidRangeEntry {
    low: u32,
    high: u32,
    len: u8,
    cid: u32,
    is_notdef: bool,
}

#[derive(Debug, Clone)]
struct BfEntry {
    low: u32,
    high: u32,
    unicode: String,
}

#[derive(Debug, Clone)]
struct CompiledCMap {
    source_path: String,
    name: String,
    registry: String,
    ordering: String,
    supplement: i32,
    wmode: u8,
    use_cmap: Option<String>,
    codespaces: Vec<CodespaceEntry>,
    cid_ranges: Vec<CidRangeEntry>,
    bf_ranges: Vec<BfEntry>,
    warnings: Vec<String>,
}

/// Runs `rupdf cmapdump`.
pub(crate) fn run_cmapdump(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: CMAPDUMP_SHORT,
        long: CMAPDUMP_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} cmapdump [options] <cmap> [cmap...]\n\
             \n\
             Validate Adobe CMap files and compile them into compact Rust or binary lookup tables.\n\
             \n\
             Options:\n\
               -o <file>      Output file (default: stdout)\n\
               -F <fmt>       Output format: rust (default), bin, json (alias: --format)\n\
               -I <dir>       Additional search directory for usecmap (alias: --include)\n\
               --json         Emit JSON summary of compiled CMaps",
            io.program
        )?;
        return Ok(());
    }

    let output_path = parsed.value('o').or_else(|| parsed.long_value("output"));
    let format_arg = parsed
        .value('F')
        .or_else(|| parsed.long_value("format"))
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            if json_mode {
                "json".to_owned()
            } else if output_path.is_some_and(|p| p.ends_with(".bin") || p.ends_with(".rcm")) {
                "bin".to_owned()
            } else {
                "rust".to_owned()
            }
        });

    let mut search_dirs: Vec<PathBuf> = parsed
        .values('I')
        .iter()
        .chain(parsed.long_values("include").iter())
        .map(PathBuf::from)
        .collect();
    for path in parsed.positionals() {
        if let Some(parent) = Path::new(path).parent()
            && !parent.as_os_str().is_empty()
            && !search_dirs.iter().any(|d| d == parent)
        {
            search_dirs.push(parent.to_path_buf());
        }
    }
    let source = DirCMapSource { dirs: search_dirs };

    let mut compiled = Vec::with_capacity(parsed.positionals().len());
    for path in parsed.positionals() {
        let bytes = fs::read(path)
            .map_err(|err| CliError::runtime(format!("cannot read CMap {path:?}: {err}")))?;
        let cmap = CMap::parse(&bytes, &source)
            .map_err(|err| CliError::runtime(format!("cannot parse CMap {path:?}: {err}")))?;
        compiled.push(compile_cmap_file(path, &bytes, &cmap));
    }

    let payload: Vec<u8> = match format_arg.as_str() {
        "rust" | "rs" => emit_cmaps_rust(&compiled).into_bytes(),
        "bin" | "binary" => emit_cmaps_binary(&compiled),
        "json" => serde_json::to_vec_pretty(&cmaps_to_json(&compiled))?,
        other => {
            return Err(CliError::usage(format!(
                "unknown cmapdump format {other:?}; expected rust, bin, or json"
            )));
        }
    };

    if output_path.is_some() {
        write_output_bytes(io, output_path, &payload)?;
        if json_mode {
            io.write_json(&json!({
                "command": "cmapdump",
                "format": format_arg,
                "output": output_path,
                "bytes": payload.len(),
                "cmaps": cmaps_to_json(&compiled),
            }))?;
        }
    } else if json_mode && format_arg != "json" {
        io.write_json(&json!({
            "command": "cmapdump",
            "format": format_arg,
            "bytes": payload.len(),
            "cmaps": cmaps_to_json(&compiled),
        }))?;
    } else {
        io.stdout.write_all(&payload)?;
    }

    Ok(())
}

fn compile_cmap_file(path: &str, bytes: &[u8], cmap: &CMap) -> CompiledCMap {
    let fallback_name = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unnamed".to_owned());
    let name = cmap.name().map(str::to_owned).unwrap_or(fallback_name);
    let (registry, ordering, supplement) = cmap.system_info().map_or_else(
        || (String::new(), String::new(), 0),
        |info| {
            (
                info.registry.clone(),
                info.ordering.clone(),
                info.supplement,
            )
        },
    );
    let wmode = match cmap.writing_mode() {
        WritingMode::Horizontal => 0,
        WritingMode::Vertical => 1,
    };

    let extracted = parse_cmap_sections(bytes);
    let cid_ranges = coalesce_cid_ranges(extracted.cid_ranges);

    CompiledCMap {
        source_path: path.to_owned(),
        name,
        registry,
        ordering,
        supplement,
        wmode,
        use_cmap: extracted.use_cmap,
        codespaces: extracted.codespaces,
        cid_ranges,
        bf_ranges: extracted.bf_ranges,
        warnings: cmap.warnings().to_vec(),
    }
}

struct ExtractedSections {
    use_cmap: Option<String>,
    codespaces: Vec<CodespaceEntry>,
    cid_ranges: Vec<CidRangeEntry>,
    bf_ranges: Vec<BfEntry>,
}

/// Tokenizes a `PostScript` `CMap` stream to extract codespace, CID, notdef, and BF tables.
fn parse_cmap_sections(bytes: &[u8]) -> ExtractedSections {
    let tokens = tokenize_ps_cmap(bytes);
    let mut out = ExtractedSections {
        use_cmap: None,
        codespaces: Vec::new(),
        cid_ranges: Vec::new(),
        bf_ranges: Vec::new(),
    };

    let mut i = 0;
    let mut last_name: Option<String> = None;
    while i < tokens.len() {
        match &tokens[i] {
            PsTok::Name(n) => {
                last_name = Some(n.clone());
                i += 1;
            }
            PsTok::Word(w) if w == "usecmap" => {
                if out.use_cmap.is_none() {
                    out.use_cmap = last_name.clone();
                }
                i += 1;
            }
            PsTok::Word(w) if w == "begincodespacerange" => {
                i += 1;
                while i + 1 < tokens.len() {
                    if matches!(&tokens[i], PsTok::Word(end) if end == "endcodespacerange") {
                        i += 1;
                        break;
                    }
                    if let (PsTok::Hex(lo), PsTok::Hex(hi)) = (&tokens[i], &tokens[i + 1])
                        && let (Some((low, len)), Some((high, _))) = (hex_code(lo), hex_code(hi))
                    {
                        out.codespaces.push(CodespaceEntry { len, low, high });
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            PsTok::Word(w) if w == "begincidchar" || w == "beginnotdefchar" => {
                let is_notdef = w == "beginnotdefchar";
                let end_kw = if is_notdef {
                    "endnotdefchar"
                } else {
                    "endcidchar"
                };
                i += 1;
                while i + 1 < tokens.len() {
                    if matches!(&tokens[i], PsTok::Word(end) if end == end_kw) {
                        i += 1;
                        break;
                    }
                    if let (PsTok::Hex(code_b), PsTok::Int(cid)) = (&tokens[i], &tokens[i + 1])
                        && let Some((code, len)) = hex_code(code_b)
                        && let Ok(cid) = u32::try_from(*cid)
                    {
                        out.cid_ranges.push(CidRangeEntry {
                            low: code,
                            high: code,
                            len,
                            cid,
                            is_notdef,
                        });
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            PsTok::Word(w) if w == "begincidrange" || w == "beginnotdefrange" => {
                let is_notdef = w == "beginnotdefrange";
                let end_kw = if is_notdef {
                    "endnotdefrange"
                } else {
                    "endcidrange"
                };
                i += 1;
                while i + 2 < tokens.len() {
                    if matches!(&tokens[i], PsTok::Word(end) if end == end_kw) {
                        i += 1;
                        break;
                    }
                    if let (PsTok::Hex(lo_b), PsTok::Hex(hi_b), PsTok::Int(cid)) =
                        (&tokens[i], &tokens[i + 1], &tokens[i + 2])
                        && let (Some((low, len)), Some((high, _))) =
                            (hex_code(lo_b), hex_code(hi_b))
                        && let Ok(cid) = u32::try_from(*cid)
                    {
                        out.cid_ranges.push(CidRangeEntry {
                            low,
                            high,
                            len,
                            cid,
                            is_notdef,
                        });
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
            }
            PsTok::Word(w) if w == "beginbfchar" => {
                i += 1;
                while i + 1 < tokens.len() {
                    if matches!(&tokens[i], PsTok::Word(end) if end == "endbfchar") {
                        i += 1;
                        break;
                    }
                    if let (PsTok::Hex(code_b), PsTok::Hex(dst_b)) = (&tokens[i], &tokens[i + 1])
                        && let Some((code, _)) = hex_code(code_b)
                    {
                        out.bf_ranges.push(BfEntry {
                            low: code,
                            high: code,
                            unicode: utf16be_to_string(dst_b),
                        });
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            PsTok::Word(w) if w == "beginbfrange" => {
                i += 1;
                while i + 2 < tokens.len() {
                    if matches!(&tokens[i], PsTok::Word(end) if end == "endbfrange") {
                        i += 1;
                        break;
                    }
                    if let (PsTok::Hex(lo_b), PsTok::Hex(hi_b)) = (&tokens[i], &tokens[i + 1])
                        && let (Some((low, _)), Some((high, _))) = (hex_code(lo_b), hex_code(hi_b))
                    {
                        match &tokens[i + 2] {
                            PsTok::Hex(dst_b) => {
                                out.bf_ranges.push(BfEntry {
                                    low,
                                    high,
                                    unicode: utf16be_to_string(dst_b),
                                });
                                i += 3;
                            }
                            PsTok::Word(br) if br == "[" => {
                                i += 3;
                                let mut cur = low;
                                while i < tokens.len() {
                                    if matches!(&tokens[i], PsTok::Word(cl) if cl == "]") {
                                        i += 1;
                                        break;
                                    }
                                    if let PsTok::Hex(dst_b) = &tokens[i]
                                        && cur <= high
                                    {
                                        out.bf_ranges.push(BfEntry {
                                            low: cur,
                                            high: cur,
                                            unicode: utf16be_to_string(dst_b),
                                        });
                                        cur = cur.saturating_add(1);
                                    }
                                    i += 1;
                                }
                            }
                            _ => i += 1,
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }
    out
}

#[derive(Debug)]
enum PsTok {
    Name(String),
    Word(String),
    Hex(Vec<u8>),
    Int(i64),
}

fn tokenize_ps_cmap(bytes: &[u8]) -> Vec<PsTok> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'<' {
            if bytes.get(i + 1) == Some(&b'<') {
                out.push(PsTok::Word("<<".to_owned()));
                i += 2;
                continue;
            }
            i += 1;
            let mut nibbles = Vec::new();
            while i < bytes.len() && bytes[i] != b'>' {
                if let Some(v) = hex_nibble(bytes[i]) {
                    nibbles.push(v);
                }
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            if nibbles.len() % 2 == 1 {
                nibbles.push(0);
            }
            let decoded: Vec<u8> = nibbles
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| (pair[0] << 4) | pair[1])
                .collect();
            out.push(PsTok::Hex(decoded));
            continue;
        }
        if b == b'>' && bytes.get(i + 1) == Some(&b'>') {
            out.push(PsTok::Word(">>".to_owned()));
            i += 2;
            continue;
        }
        if b == b'[' || b == b']' {
            out.push(PsTok::Word(char::from(b).to_string()));
            i += 1;
            continue;
        }
        if b == b'(' {
            i += 1;
            let mut depth = 1_usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'(' {
                    depth += 1;
                } else if bytes[i] == b')' {
                    depth -= 1;
                }
                i += 1;
            }
            continue;
        }
        if b == b'/' {
            i += 1;
            let start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(
                    bytes[i],
                    b'<' | b'>' | b'[' | b']' | b'(' | b')' | b'/' | b'%'
                )
            {
                i += 1;
            }
            out.push(PsTok::Name(
                String::from_utf8_lossy(&bytes[start..i]).into_owned(),
            ));
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(
                bytes[i],
                b'<' | b'>' | b'[' | b']' | b'(' | b')' | b'/' | b'%'
            )
        {
            i += 1;
        }
        let word = String::from_utf8_lossy(&bytes[start..i]);
        if let Ok(num) = word.parse::<i64>() {
            out.push(PsTok::Int(num));
        } else {
            out.push(PsTok::Word(word.into_owned()));
        }
    }
    out
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_code(bytes: &[u8]) -> Option<(u32, u8)> {
    let len = u8::try_from(bytes.len()).ok()?;
    if !(1..=4).contains(&len) {
        return None;
    }
    let val = bytes
        .iter()
        .fold(0_u32, |acc, &byte| (acc << 8) | u32::from(byte));
    Some((val, len))
}

fn utf16be_to_string(bytes: &[u8]) -> String {
    if let [single] = bytes {
        return char::from(*single).to_string();
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
    char::decode_utf16(units).filter_map(Result::ok).collect()
}

fn coalesce_cid_ranges(mut ranges: Vec<CidRangeEntry>) -> Vec<CidRangeEntry> {
    ranges.sort_by_key(|r| (r.is_notdef, r.len, r.low));
    let mut merged: Vec<CidRangeEntry> = Vec::with_capacity(ranges.len());
    for entry in ranges {
        if let Some(prev) = merged.last_mut() {
            let contiguous = prev.is_notdef == entry.is_notdef
                && prev.len == entry.len
                && prev.high.checked_add(1) == Some(entry.low);
            let cid_matches = if prev.is_notdef {
                prev.cid == entry.cid
            } else {
                prev.cid.checked_add(prev.high - prev.low + 1) == Some(entry.cid)
            };
            if contiguous && cid_matches {
                prev.high = entry.high;
                continue;
            }
        }
        merged.push(entry);
    }
    merged
}

fn rust_ident(name: &str) -> String {
    let mut ident = String::with_capacity(name.len() + 6);
    ident.push_str("CMAP_");
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            ident.push(ch.to_ascii_uppercase());
        } else {
            ident.push('_');
        }
    }
    ident
}

fn emit_cmaps_rust(cmaps: &[CompiledCMap]) -> String {
    let mut out = String::from(
        "// Generated by `rupdf cmapdump` -- do not edit by hand.\n\n\
         #[derive(Debug, Clone, Copy, PartialEq, Eq)]\n\
         pub struct CompiledCodespace { pub len: u8, pub low: u32, pub high: u32 }\n\n\
         #[derive(Debug, Clone, Copy, PartialEq, Eq)]\n\
         pub struct CompiledCidRange { pub low: u32, pub high: u32, pub len: u8, pub cid: u32, pub notdef: bool }\n\n\
         #[derive(Debug, Clone, Copy, PartialEq, Eq)]\n\
         pub struct CompiledBfRange { pub low: u32, pub high: u32, pub unicode: &'static str }\n\n\
         #[derive(Debug, Clone, Copy)]\n\
         pub struct CompiledCMapTable {\n\
             pub name: &'static str,\n\
             pub registry: &'static str,\n\
             pub ordering: &'static str,\n\
             pub supplement: i32,\n\
             pub wmode: u8,\n\
             pub use_cmap: Option<&'static str>,\n\
             pub codespaces: &'static [CompiledCodespace],\n\
             pub cid_ranges: &'static [CompiledCidRange],\n\
             pub bf_ranges: &'static [CompiledBfRange],\n\
         }\n\n",
    );

    let mut seen_idents: BTreeMap<String, usize> = BTreeMap::new();
    let mut table_names = Vec::with_capacity(cmaps.len());

    for cmap in cmaps {
        let base = rust_ident(&cmap.name);
        let count = seen_idents.entry(base.clone()).or_insert(0);
        *count += 1;
        let ident = if *count == 1 {
            base
        } else {
            format!("{base}_{count}")
        };
        table_names.push(ident.clone());

        let _ = writeln!(
            out,
            "pub const {ident}: CompiledCMapTable = CompiledCMapTable {{"
        );
        let _ = writeln!(out, "    name: {:?},", cmap.name);
        let _ = writeln!(out, "    registry: {:?},", cmap.registry);
        let _ = writeln!(out, "    ordering: {:?},", cmap.ordering);
        let _ = writeln!(out, "    supplement: {},", cmap.supplement);
        let _ = writeln!(out, "    wmode: {},", cmap.wmode);
        let _ = writeln!(out, "    use_cmap: {:?},", cmap.use_cmap.as_deref());
        out.push_str("    codespaces: &[\n");
        for cs in &cmap.codespaces {
            let _ = writeln!(
                out,
                "        CompiledCodespace {{ len: {}, low: {:#X}, high: {:#X} }},",
                cs.len, cs.low, cs.high
            );
        }
        out.push_str("    ],\n    cid_ranges: &[\n");
        for r in &cmap.cid_ranges {
            let _ = writeln!(
                out,
                "        CompiledCidRange {{ low: {:#X}, high: {:#X}, len: {}, cid: {}, notdef: {} }},",
                r.low, r.high, r.len, r.cid, r.is_notdef
            );
        }
        out.push_str("    ],\n    bf_ranges: &[\n");
        for r in &cmap.bf_ranges {
            let _ = writeln!(
                out,
                "        CompiledBfRange {{ low: {:#X}, high: {:#X}, unicode: {:?} }},",
                r.low, r.high, r.unicode
            );
        }
        out.push_str("    ],\n};\n\n");
    }

    out.push_str("pub const ALL_CMAPS: &[&CompiledCMapTable] = &[\n");
    for ident in &table_names {
        let _ = writeln!(out, "    &{ident},");
    }
    out.push_str("];\n");
    out
}

/// Compact little-endian binary encoding (`RCM1` magic + count + serialized `CMap` records).
fn emit_cmaps_binary(cmaps: &[CompiledCMap]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"RCM1");
    out.extend_from_slice(&(cmaps.len() as u32).to_le_bytes());

    let push_str = |buf: &mut Vec<u8>, s: &str| {
        let b = s.as_bytes();
        buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
        buf.extend_from_slice(b);
    };

    for cmap in cmaps {
        push_str(&mut out, &cmap.name);
        push_str(&mut out, &cmap.registry);
        push_str(&mut out, &cmap.ordering);
        out.extend_from_slice(&cmap.supplement.to_le_bytes());
        out.push(cmap.wmode);
        push_str(&mut out, cmap.use_cmap.as_deref().unwrap_or(""));

        out.extend_from_slice(&(cmap.codespaces.len() as u32).to_le_bytes());
        for cs in &cmap.codespaces {
            out.push(cs.len);
            out.extend_from_slice(&cs.low.to_le_bytes());
            out.extend_from_slice(&cs.high.to_le_bytes());
        }

        out.extend_from_slice(&(cmap.cid_ranges.len() as u32).to_le_bytes());
        for r in &cmap.cid_ranges {
            out.extend_from_slice(&r.low.to_le_bytes());
            out.extend_from_slice(&r.high.to_le_bytes());
            out.push(r.len);
            out.push(u8::from(r.is_notdef));
            out.extend_from_slice(&r.cid.to_le_bytes());
        }

        out.extend_from_slice(&(cmap.bf_ranges.len() as u32).to_le_bytes());
        for r in &cmap.bf_ranges {
            out.extend_from_slice(&r.low.to_le_bytes());
            out.extend_from_slice(&r.high.to_le_bytes());
            push_str(&mut out, &r.unicode);
        }
    }
    out
}

fn cmaps_to_json(cmaps: &[CompiledCMap]) -> Value {
    let items: Vec<Value> = cmaps
        .iter()
        .map(|c| {
            json!({
                "source": c.source_path,
                "name": c.name,
                "registry": c.registry,
                "ordering": c.ordering,
                "supplement": c.supplement,
                "writing_mode": if c.wmode == 1 { "vertical" } else { "horizontal" },
                "use_cmap": c.use_cmap,
                "codespace_count": c.codespaces.len(),
                "cid_range_count": c.cid_ranges.len(),
                "bf_range_count": c.bf_ranges.len(),
                "warnings": c.warnings,
            })
        })
        .collect();
    Value::Array(items)
}
