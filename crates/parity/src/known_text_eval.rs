//! Pure-Rust known-text synthesis and Gate 6 accuracy scorer.
//!
//! Synthesizes all 200 deterministic known-text documents (150 tuning `kt-000`..`kt-149` and
//! 50 held-out `kt-150`..`kt-199`) directly into [`DisplayList`] pages using bundled URW fonts,
//! runs [`TextPage::from_display_list`] with [`StextOptions::semantic`], and enforces Gate 6
//! (`heldout_word_f1 >= 0.95` and `heldout_order_accuracy >= 0.95`) without any external binary.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_core::text::{BaseDirection, BidiParagraph, Script as TextScript, normalize_nfkc};
use rupdf_core::{CancelToken, Matrix, Path as GeomPath, Point, Rect};
use rupdf_display::{
    DisplayList, DisplayListBuilder, Event, Paint, StrokeStyle, Text, TextFont, TextSpan,
};
use rupdf_font::{Font, FontLibrary, WritingMode};
use rupdf_stext::{OutputFormat, OutputOptions, StextOptions, TextPage, TextWriter};

use crate::known_text::{self, KnownTextDoc, Layout, Script, Split, TOTAL_DOCUMENTS};
use crate::tsv;

/// Minimum held-out normalized word F1 required to pass Gate 6.
const GATE6_MIN_WORD_F1: f64 = 0.95;

/// Minimum held-out reading-order accuracy required to pass Gate 6.
const GATE6_MIN_ORDER_ACCURACY: f64 = 0.95;

const REPORT_COLUMNS: [&str; 9] = [
    "id",
    "split",
    "script",
    "layout",
    "ref_tokens",
    "hyp_tokens",
    "word_f1",
    "order_accuracy",
    "status",
];

/// Evaluation metrics recorded for one synthesized known-text document.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DocScore {
    pub(crate) id: String,
    pub(crate) split: Split,
    pub(crate) script: Script,
    pub(crate) layout: Layout,
    pub(crate) ref_tokens: usize,
    pub(crate) hyp_tokens: usize,
    pub(crate) word_f1: f64,
    pub(crate) order_accuracy: f64,
}

/// Aggregate evaluation summary across tuning and held-out partitions.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EvalSummary {
    pub(crate) tuning_count: usize,
    pub(crate) tuning_word_f1: f64,
    pub(crate) tuning_order_accuracy: f64,
    pub(crate) heldout_count: usize,
    pub(crate) heldout_word_f1: f64,
    pub(crate) heldout_order_accuracy: f64,
    pub(crate) scores: Vec<DocScore>,
}

impl EvalSummary {
    /// Returns `true` when the held-out metrics satisfy Gate 6 thresholds.
    #[must_use]
    pub(crate) fn passes_gate6(&self) -> bool {
        self.heldout_count > 0
            && self.heldout_word_f1 >= GATE6_MIN_WORD_F1
            && self.heldout_order_accuracy >= GATE6_MIN_ORDER_ACCURACY
    }
}

/// Entry point for `rupdf-parity score-known-text [--out-dir <DIR>]`.
///
/// Synthesizes all 200 deterministic known-text documents in pure Rust, runs `rupdf-stext`
/// extraction with [`StextOptions::semantic`], writes `known-text-report.tsv` and
/// `known-text-summary.txt` when `--out-dir` is given, prints a summary line, and enforces Gate 6.
///
/// # Errors
///
/// Fails on invalid arguments, I/O errors, extraction failure, or if Gate 6 thresholds are missed.
pub(crate) fn score_command(root: &Path, args: &[&str]) -> Result<(), String> {
    let out_dir = parse_out_dir(root, args)?;
    let indices: Vec<usize> = (0..TOTAL_DOCUMENTS).collect();
    let summary = evaluate_indices(&indices)?;

    if let Some(dir) = &out_dir {
        write_reports(dir, &summary)?;
    }

    println!(
        "known-text Gate 6: tuning({}) word_f1={:.4} order={:.4} | \
         heldout({}) word_f1={:.4} order={:.4} | {}",
        summary.tuning_count,
        summary.tuning_word_f1,
        summary.tuning_order_accuracy,
        summary.heldout_count,
        summary.heldout_word_f1,
        summary.heldout_order_accuracy,
        if summary.passes_gate6() {
            "PASS"
        } else {
            "FAIL"
        },
    );

    if summary.passes_gate6() {
        Ok(())
    } else {
        Err(format!(
            "Gate 6 failed: held-out word_f1={:.4} (need >= {:.2}), \
             order_accuracy={:.4} (need >= {:.2})",
            summary.heldout_word_f1,
            GATE6_MIN_WORD_F1,
            summary.heldout_order_accuracy,
            GATE6_MIN_ORDER_ACCURACY,
        ))
    }
}

fn parse_out_dir(root: &Path, args: &[&str]) -> Result<Option<PathBuf>, String> {
    let resolve = |dir: &str| {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            path
        } else {
            root.join(path)
        }
    };
    match args {
        [] => Ok(None),
        ["--out-dir", dir] if !dir.is_empty() => Ok(Some(resolve(dir))),
        [single] => match single.strip_prefix("--out-dir=") {
            Some("") => Err("expected a directory after --out-dir=".to_owned()),
            Some(dir) => Ok(Some(resolve(dir))),
            None => Err("usage: rupdf-parity score-known-text [--out-dir <DIR>]".to_owned()),
        },
        _ => Err("usage: rupdf-parity score-known-text [--out-dir <DIR>]".to_owned()),
    }
}

/// Evaluates the deterministic known-text documents at `indices` in pure Rust.
pub(crate) fn evaluate_indices(indices: &[usize]) -> Result<EvalSummary, String> {
    let fonts = FontLibrary::bundled();
    let regular = fonts
        .standard14("Times-Roman")
        .or_else(|| fonts.standard14("Helvetica"))
        .ok_or_else(|| "bundled standard PDF fonts are unavailable".to_owned())?;
    let bold = fonts
        .standard14("Times-Bold")
        .unwrap_or_else(|| regular.clone());
    let options = StextOptions::semantic();
    let cancel = CancelToken::new();

    let mut scores = Vec::with_capacity(indices.len());
    for &index in indices {
        let doc = known_text::build_document(index);
        let pages = synthesize_document(&doc, &regular, &bold);
        let extracted = extract_pages(&pages, &options, &cancel)?;
        let (ref_tokens, hyp_tokens, word_f1, order_accuracy) =
            score_texts(&doc.ground_truth, &extracted);
        scores.push(DocScore {
            id: doc.id,
            split: doc.split,
            script: doc.script,
            layout: doc.layout,
            ref_tokens,
            hyp_tokens,
            word_f1,
            order_accuracy,
        });
    }

    let (tuning_count, tuning_word_f1, tuning_order_accuracy) =
        aggregate_split(&scores, Split::Tuning);
    let (heldout_count, heldout_word_f1, heldout_order_accuracy) =
        aggregate_split(&scores, Split::HeldOut);

    Ok(EvalSummary {
        tuning_count,
        tuning_word_f1,
        tuning_order_accuracy,
        heldout_count,
        heldout_word_f1,
        heldout_order_accuracy,
        scores,
    })
}

fn aggregate_split(scores: &[DocScore], split: Split) -> (usize, f64, f64) {
    let mut count = 0_usize;
    let mut sum_f1 = 0.0_f64;
    let mut sum_order = 0.0_f64;
    for score in scores.iter().filter(|entry| entry.split == split) {
        count += 1;
        sum_f1 += score.word_f1;
        sum_order += score.order_accuracy;
    }
    if count == 0 {
        (0, 0.0, 0.0)
    } else {
        (count, sum_f1 / count as f64, sum_order / count as f64)
    }
}

fn write_reports(out_dir: &Path, summary: &EvalSummary) -> Result<(), String> {
    fs::create_dir_all(out_dir)
        .map_err(|error| format!("cannot create {}: {error}", out_dir.display()))?;

    let rows = summary.scores.iter().map(|entry| {
        let passed =
            entry.word_f1 >= GATE6_MIN_WORD_F1 && entry.order_accuracy >= GATE6_MIN_ORDER_ACCURACY;
        [
            entry.id.clone(),
            split_label(entry.split).to_owned(),
            script_name(entry.script).to_owned(),
            layout_name(entry.layout).to_owned(),
            entry.ref_tokens.to_string(),
            entry.hyp_tokens.to_string(),
            format!("{:.4}", entry.word_f1),
            format!("{:.4}", entry.order_accuracy),
            if passed { "pass" } else { "fail" }.to_owned(),
        ]
    });
    tsv::write(&out_dir.join("known-text-report.tsv"), REPORT_COLUMNS, rows)?;

    let mut text = String::with_capacity(1024);
    let _ = writeln!(text, "Known-Text Extraction Evaluation (Gate 6)");
    let _ = writeln!(
        text,
        "Tuning  ({:3} docs): word_f1={:.4}, order_accuracy={:.4}",
        summary.tuning_count, summary.tuning_word_f1, summary.tuning_order_accuracy
    );
    let _ = writeln!(
        text,
        "HeldOut ({:3} docs): word_f1={:.4}, order_accuracy={:.4}",
        summary.heldout_count, summary.heldout_word_f1, summary.heldout_order_accuracy
    );
    let _ = writeln!(
        text,
        "Gate 6 Thresholds  : word_f1>={:.2}, order_accuracy>={:.2} -> {}",
        GATE6_MIN_WORD_F1,
        GATE6_MIN_ORDER_ACCURACY,
        if summary.passes_gate6() {
            "PASS"
        } else {
            "FAIL"
        }
    );

    let mut by_layout: BTreeMap<&'static str, (usize, f64, f64)> = BTreeMap::new();
    let mut by_script: BTreeMap<&'static str, (usize, f64, f64)> = BTreeMap::new();
    for entry in summary
        .scores
        .iter()
        .filter(|entry| entry.split == Split::HeldOut)
    {
        let l = by_layout
            .entry(layout_name(entry.layout))
            .or_insert((0, 0.0, 0.0));
        l.0 += 1;
        l.1 += entry.word_f1;
        l.2 += entry.order_accuracy;

        let s = by_script
            .entry(script_name(entry.script))
            .or_insert((0, 0.0, 0.0));
        s.0 += 1;
        s.1 += entry.word_f1;
        s.2 += entry.order_accuracy;
    }

    if !by_layout.is_empty() {
        let _ = writeln!(text, "\nHeld-Out By Layout:");
        for (name, (n, f1, ord)) in by_layout {
            let _ = writeln!(
                text,
                "  {name:<22} ({n:2}): word_f1={:.4}, order_accuracy={:.4}",
                f1 / n as f64,
                ord / n as f64
            );
        }
    }
    if !by_script.is_empty() {
        let _ = writeln!(text, "\nHeld-Out By Script:");
        for (name, (n, f1, ord)) in by_script {
            let _ = writeln!(
                text,
                "  {name:<22} ({n:2}): word_f1={:.4}, order_accuracy={:.4}",
                f1 / n as f64,
                ord / n as f64
            );
        }
    }

    let summary_path = out_dir.join("known-text-summary.txt");
    fs::write(&summary_path, text)
        .map_err(|error| format!("cannot write {}: {error}", summary_path.display()))
}

fn extract_pages(
    pages: &[DisplayList],
    options: &StextOptions,
    cancel: &CancelToken,
) -> Result<String, String> {
    let mut writer = TextWriter::new(Vec::new(), OutputFormat::Text, OutputOptions::default())
        .map_err(|error| format!("cannot initialize text writer: {error}"))?;
    for (number, list) in pages.iter().enumerate() {
        let page = TextPage::from_display_list(list, options, cancel)
            .map_err(|error| format!("stext extraction failed on page {}: {error}", number + 1))?;
        writer.write_page(&page, number).map_err(|error| {
            format!(
                "cannot write extracted text for page {}: {error}",
                number + 1
            )
        })?;
    }
    let bytes = writer
        .finish()
        .map_err(|error| format!("cannot finish text writer: {error}"))?;
    String::from_utf8(bytes).map_err(|error| format!("extracted text is not valid UTF-8: {error}"))
}

// =========================================================================
// Pure-Rust DisplayList Synthesis
// =========================================================================

fn synthesize_document(doc: &KnownTextDoc, regular: &Font, bold: &Font) -> Vec<DisplayList> {
    let raw_pages: Vec<&str> = doc.ground_truth.split('\u{c}').collect();
    let mut lists = Vec::with_capacity(raw_pages.len());
    for (page_idx, page_text) in raw_pages.iter().enumerate() {
        let lines: Vec<&str> = page_text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        if page_idx == 0 {
            lists.push(synthesize_primary_page(doc, &lines, regular, bold));
        } else {
            lists.push(synthesize_secondary_page(doc, &lines, regular, bold));
        }
    }
    lists
}

fn synthesize_primary_page(
    doc: &KnownTextDoc,
    lines: &[&str],
    regular: &Font,
    bold: &Font,
) -> DisplayList {
    let rtl = is_rtl(doc.script);
    match doc.layout {
        Layout::SingleProse => render_single_prose(lines, rtl, regular, bold),
        Layout::TwoColumn => render_columns(lines, 2, rtl, regular, bold),
        Layout::ThreeColumn => render_columns(lines, 3, rtl, regular, bold),
        Layout::MergedTable => render_merged_table(lines, rtl, regular, bold),
        Layout::Footnotes => render_footnotes(lines, rtl, regular, bold),
        Layout::Sidebar => render_sidebar(lines, rtl, regular, bold),
        Layout::HyphenatedJustified => render_hyphenated_justified(lines, rtl, regular, bold),
        Layout::RotatedText => render_rotated_text(lines, rtl, regular, bold),
        Layout::MathEquations => render_math_equations(lines, rtl, regular, bold),
        Layout::HeadersFootersLists => render_headers_footers_lists(lines, rtl, regular, bold),
    }
}

fn synthesize_secondary_page(
    doc: &KnownTextDoc,
    lines: &[&str],
    regular: &Font,
    bold: &Font,
) -> DisplayList {
    let rtl = is_rtl(doc.script);
    let bounds = Rect::new(0.0, 0.0, 595.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let mut body = lines;

    if doc.layout == Layout::HeadersFootersLists && body.len() >= 2 {
        emit_line(&mut builder, body[0], 54.0, 34.0, 8.0, rtl, regular, None);
        if let Some(&footer) = body.last() {
            emit_line(&mut builder, footer, 54.0, 812.0, 8.0, rtl, regular, None);
        }
        body = &body[1..body.len() - 1];
    }

    let mut y = 104.0;
    if let Some(&sub) = body.first() {
        y = emit_wrapped(&mut builder, sub, 54.0, y, 487.0, 12.5, 1.35, rtl, bold);
        y += 10.0;
    }
    for &para in body.iter().skip(1) {
        y = emit_wrapped(&mut builder, para, 54.0, y, 487.0, 10.0, 1.35, rtl, regular);
        y += 10.0;
    }
    builder.finish()
}

fn render_single_prose(lines: &[&str], rtl: bool, regular: &Font, bold: &Font) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 595.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let mut y = 64.0;
    if let Some(&title) = lines.first() {
        y = emit_wrapped(&mut builder, title, 54.0, y, 487.0, 14.5, 1.35, rtl, bold);
        y += 12.0;
    }
    for (idx, &line) in lines.iter().skip(1).enumerate() {
        let is_heading = idx % 3 == 0;
        let (size, font) = if is_heading {
            (12.0, bold)
        } else {
            (10.0, regular)
        };
        y = emit_wrapped(&mut builder, line, 54.0, y, 487.0, size, 1.35, rtl, font);
        y += if is_heading { 6.0 } else { 10.0 };
    }
    builder.finish()
}

fn render_columns(
    lines: &[&str],
    cols: usize,
    rtl: bool,
    regular: &Font,
    bold: &Font,
) -> DisplayList {
    let (page_w, page_h, margin, gutter, font_size) = if cols == 3 {
        (792.0, 842.0, 36.0, 24.0, 9.0)
    } else {
        (612.0, 842.0, 48.0, 24.0, 9.5)
    };
    let bounds = Rect::new(0.0, 0.0, page_w, page_h);
    let mut builder = DisplayList::builder(bounds);

    let title_y = 60.0;
    let body_top = if let Some(&title) = lines.first() {
        emit_wrapped(
            &mut builder,
            title,
            margin,
            title_y,
            page_w - 2.0 * margin,
            14.0,
            1.35,
            rtl,
            bold,
        ) + 16.0
    } else {
        96.0
    };

    let body = lines.get(1..).unwrap_or_default();
    let pairs: Vec<&[&str]> = body.chunks(2).collect();
    let per_col = pairs.len().div_ceil(cols).max(1);
    let col_w = (page_w - 2.0 * margin - gutter * (cols.saturating_sub(1) as f32)) / cols as f32;

    for (col_idx, col_pairs) in pairs.chunks(per_col).enumerate() {
        let visual_col = if rtl {
            cols.saturating_sub(1).saturating_sub(col_idx)
        } else {
            col_idx
        };
        let col_x = margin + visual_col as f32 * (col_w + gutter);
        let mut y = body_top;
        for pair in col_pairs {
            if let Some(&heading) = pair.first() {
                y = emit_wrapped(
                    &mut builder,
                    heading,
                    col_x,
                    y,
                    col_w,
                    font_size + 1.5,
                    1.35,
                    rtl,
                    bold,
                );
                y += 5.0;
            }
            if let Some(&para) = pair.get(1) {
                y = emit_wrapped(
                    &mut builder,
                    para,
                    col_x,
                    y,
                    col_w,
                    font_size,
                    1.35,
                    rtl,
                    regular,
                );
                y += 10.0;
            }
        }
    }
    builder.finish()
}

fn render_merged_table(lines: &[&str], rtl: bool, regular: &Font, bold: &Font) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 640.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let mut y = 56.0;

    if let Some(&title) = lines.first() {
        y = emit_wrapped(&mut builder, title, 40.0, y, 560.0, 14.0, 1.35, rtl, bold);
        y += 10.0;
    }
    if let Some(&lead) = lines.get(1) {
        y = emit_wrapped(&mut builder, lead, 40.0, y, 560.0, 9.5, 1.35, rtl, regular);
        y += 16.0;
    }

    // 4-column x 6-row ruled grid matching `emit_merged_table` in `known_text.rs`.
    let col_x = [40.0_f32, 175.0, 345.0, 472.0, 600.0];
    let row_h = 34.0_f32;
    let table_top = y;
    let row_y = |r: usize| table_top + r as f32 * row_h;

    // Horizontal borders (omitting col 0 interior border between rows 2 and 3 for rowspan=2).
    for r in 0..=6 {
        let ry = row_y(r);
        if r == 3 {
            push_rule(&mut builder, col_x[1], ry, col_x[4], ry);
        } else {
            push_rule(&mut builder, col_x[0], ry, col_x[4], ry);
        }
    }
    // Vertical borders (omitting interior borders on merged colspans).
    push_rule(&mut builder, col_x[0], row_y(0), col_x[0], row_y(6));
    push_rule(&mut builder, col_x[4], row_y(0), col_x[4], row_y(6));
    push_rule(&mut builder, col_x[1], row_y(0), col_x[1], row_y(5));
    push_rule(&mut builder, col_x[2], row_y(0), col_x[2], row_y(5));
    push_rule(&mut builder, col_x[3], row_y(1), col_x[3], row_y(6));

    let cell_size = 9.0_f32;
    let put_cell = |builder: &mut DisplayListBuilder,
                    r: usize,
                    c0: usize,
                    c1: usize,
                    text: &str,
                    font: &Font| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let x0 = col_x[c0] + 5.0;
        let max_w = (col_x[c1] - col_x[c0] - 10.0).max(20.0);
        let baseline = row_y(r) + 14.0;
        let line_rtl = has_rtl_chars(trimmed);
        let _ = emit_wrapped(
            builder, trimmed, x0, baseline, max_w, cell_size, 1.25, line_rtl, font,
        );
    };

    if let Some(&r0) = lines.get(2) {
        let (c0, c1, rest) = split_first_two_words(r0);
        put_cell(&mut builder, 0, 0, 1, c0, bold);
        put_cell(&mut builder, 0, 1, 2, c1, bold);
        put_cell(&mut builder, 0, 2, 4, rest, bold);
    }
    if let Some(&r1) = lines.get(3) {
        let (c2, c3) = split_last_word(r1);
        put_cell(&mut builder, 1, 2, 3, c2, regular);
        put_cell(&mut builder, 1, 3, 4, c3, regular);
    }
    if let Some(&r2) = lines.get(4) {
        let (prefix, n1, pct) = split_last_two_words(r2);
        let (g_a, term) = split_first_word(prefix);
        put_cell(&mut builder, 2, 0, 1, g_a, regular);
        put_cell(&mut builder, 2, 1, 2, term, regular);
        put_cell(&mut builder, 2, 2, 3, n1, regular);
        put_cell(&mut builder, 2, 3, 4, pct, regular);
    }
    if let Some(&r3) = lines.get(5) {
        let (term, n2, pct) = split_last_two_words(r3);
        put_cell(&mut builder, 3, 1, 2, term, regular);
        put_cell(&mut builder, 3, 2, 3, n2, regular);
        put_cell(&mut builder, 3, 3, 4, pct, regular);
    }
    if let Some(&r4) = lines.get(6) {
        let (prefix, n3, pct) = split_last_two_words(r4);
        let (g_b, term) = split_first_word(prefix);
        put_cell(&mut builder, 4, 0, 1, g_b, regular);
        put_cell(&mut builder, 4, 1, 2, term, regular);
        put_cell(&mut builder, 4, 2, 3, n3, regular);
        put_cell(&mut builder, 4, 3, 4, pct, regular);
    }
    if let Some(&r5) = lines.get(7) {
        let (label, total) = split_last_word(r5);
        put_cell(&mut builder, 5, 0, 3, label, bold);
        put_cell(&mut builder, 5, 3, 4, total, bold);
    }

    if let Some(&follow) = lines.get(8) {
        let follow_y = row_y(6) + 22.0;
        let _ = emit_wrapped(
            &mut builder,
            follow,
            40.0,
            follow_y,
            560.0,
            9.5,
            1.35,
            rtl,
            regular,
        );
    }

    builder.finish()
}

fn render_footnotes(lines: &[&str], rtl: bool, regular: &Font, bold: &Font) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 595.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let mut y = 64.0;

    if let Some(&title) = lines.first() {
        y = emit_wrapped(&mut builder, title, 54.0, y, 487.0, 14.5, 1.35, rtl, bold);
        y += 14.0;
    }

    // 3 body paragraphs followed by 3 footnotes (`1 ...`, `2 ...`, `3 ...`).
    let body_count = lines.len().saturating_sub(1).min(3);
    for &para in lines.iter().skip(1).take(body_count) {
        y = emit_wrapped(&mut builder, para, 54.0, y, 487.0, 10.5, 1.38, rtl, regular);
        y += 12.0;
    }

    let rule_y = (y + 36.0).max(620.0);
    push_rule(&mut builder, 54.0, rule_y, 220.0, rule_y);

    let mut note_y = rule_y + 18.0;
    for &note in lines.iter().skip(1 + body_count) {
        note_y = emit_wrapped(
            &mut builder,
            note,
            54.0,
            note_y,
            487.0,
            8.5,
            1.35,
            rtl,
            regular,
        );
        note_y += 6.0;
    }
    builder.finish()
}

fn render_sidebar(lines: &[&str], rtl: bool, regular: &Font, bold: &Font) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 595.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let body_top = if let Some(&title) = lines.first() {
        emit_wrapped(
            &mut builder,
            title,
            54.0,
            64.0,
            487.0,
            14.5,
            1.35,
            rtl,
            bold,
        ) + 16.0
    } else {
        104.0
    };

    let (main_x, main_w, side_x, side_w) = if rtl {
        (221.0_f32, 320.0_f32, 54.0_f32, 143.0_f32)
    } else {
        (54.0_f32, 320.0_f32, 398.0_f32, 143.0_f32)
    };

    let mut main_y = body_top;
    for &para in lines.iter().skip(1).take(2) {
        main_y = emit_wrapped(
            &mut builder,
            para,
            main_x,
            main_y,
            main_w,
            9.5,
            1.35,
            rtl,
            regular,
        );
        main_y += 10.0;
    }

    let mut side_y = body_top;
    if let Some(&side_title) = lines.get(3) {
        side_y = emit_wrapped(
            &mut builder,
            side_title,
            side_x,
            side_y,
            side_w,
            10.0,
            1.35,
            rtl,
            bold,
        );
        side_y += 6.0;
    }
    if let Some(&side_body) = lines.get(4) {
        let _ = emit_wrapped(
            &mut builder,
            side_body,
            side_x,
            side_y,
            side_w,
            9.5,
            1.35,
            rtl,
            regular,
        );
    }
    builder.finish()
}

fn render_hyphenated_justified(
    lines: &[&str],
    rtl: bool,
    regular: &Font,
    bold: &Font,
) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 612.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let margin = 48.0_f32;
    let gutter = 24.0_f32;
    let col_w = (612.0 - 2.0 * margin - gutter) * 0.5;

    let body_top = if let Some(&title) = lines.first() {
        emit_wrapped(
            &mut builder,
            title,
            margin,
            60.0,
            612.0 - 2.0 * margin,
            14.0,
            1.35,
            rtl,
            bold,
        ) + 16.0
    } else {
        96.0
    };

    let body = lines.get(1..).unwrap_or_default();
    let per_col = body.len().div_ceil(2).max(1);
    for (col_idx, col_paras) in body.chunks(per_col).enumerate() {
        let visual_col = if rtl { 1 - col_idx.min(1) } else { col_idx };
        let col_x = margin + visual_col as f32 * (col_w + gutter);
        let mut y = body_top;
        for &para in col_paras {
            let wrapped = wrap_with_hyphenation(para, col_w, 9.5, regular);
            for wrapped_line in wrapped {
                emit_line(
                    &mut builder,
                    &wrapped_line,
                    col_x,
                    y,
                    9.5,
                    rtl,
                    regular,
                    None,
                );
                y += 9.5 * 1.35;
            }
            y += 10.0;
        }
    }
    builder.finish()
}

fn render_rotated_text(lines: &[&str], rtl: bool, regular: &Font, bold: &Font) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 595.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let mut y = 64.0;

    if let Some(&title) = lines.first() {
        y = emit_wrapped(&mut builder, title, 54.0, y, 487.0, 14.5, 1.35, rtl, bold);
        y += 12.0;
    }
    if let Some(&intro) = lines.get(1) {
        y = emit_wrapped(
            &mut builder,
            intro,
            54.0,
            y,
            487.0,
            10.0,
            1.35,
            rtl,
            regular,
        );
        y += 28.0;
    }

    let band_top = y.max(250.0);
    let (x_neg90, x_tilt, x_pos90) = if rtl {
        (460.0_f32, 260.0_f32, 120.0_f32)
    } else {
        (120.0_f32, 240.0_f32, 460.0_f32)
    };

    let w_neg90 = lines
        .get(2)
        .map_or(60.0, |text| measure_text(text, 10.0, bold));
    let w_pos90 = lines
        .get(4)
        .map_or(60.0, |text| measure_text(text, 10.0, bold));
    let band_height = w_neg90.max(w_pos90).max(50.0);

    if let Some(&label_neg90) = lines.get(2) {
        let xform = Matrix::rotate(-90.0).concat(Matrix::translate(x_neg90, band_top + w_neg90));
        emit_line(
            &mut builder,
            label_neg90,
            0.0,
            0.0,
            10.0,
            rtl,
            bold,
            Some(xform),
        );
    }
    if let Some(&label_tilt) = lines.get(3) {
        let xform = Matrix::rotate(15.0).concat(Matrix::translate(x_tilt, band_top + 16.0));
        emit_line(
            &mut builder,
            label_tilt,
            0.0,
            0.0,
            10.0,
            rtl,
            regular,
            Some(xform),
        );
    }
    if let Some(&label_pos90) = lines.get(4) {
        let xform = Matrix::rotate(90.0).concat(Matrix::translate(x_pos90, band_top));
        emit_line(
            &mut builder,
            label_pos90,
            0.0,
            0.0,
            10.0,
            rtl,
            bold,
            Some(xform),
        );
    }

    if let Some(&outro) = lines.get(5) {
        let _ = emit_wrapped(
            &mut builder,
            outro,
            54.0,
            band_top + band_height + 48.0,
            487.0,
            10.0,
            1.35,
            rtl,
            regular,
        );
    }
    builder.finish()
}

fn render_math_equations(lines: &[&str], rtl: bool, regular: &Font, bold: &Font) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 595.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    let mut y = 64.0;

    if let Some(&title) = lines.first() {
        y = emit_wrapped(&mut builder, title, 54.0, y, 487.0, 14.5, 1.35, rtl, bold);
        y += 12.0;
    }
    if let Some(&p1) = lines.get(1) {
        y = emit_wrapped(&mut builder, p1, 54.0, y, 487.0, 10.0, 1.35, rtl, regular);
        y += 16.0;
    }
    if let Some(&eq) = lines.get(2) {
        // Mathematical equations are left-to-right across all scripts.
        emit_line(&mut builder, eq, 72.0, y, 10.0, false, regular, None);
        y += 28.0;
    }
    if let Some(&p2) = lines.get(3) {
        let _ = emit_wrapped(&mut builder, p2, 54.0, y, 487.0, 10.0, 1.35, rtl, regular);
    }
    builder.finish()
}

fn render_headers_footers_lists(
    lines: &[&str],
    rtl: bool,
    regular: &Font,
    bold: &Font,
) -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 595.0, 842.0);
    let mut builder = DisplayList::builder(bounds);
    if lines.is_empty() {
        return builder.finish();
    }

    // Header in top 10% margin band, footer in bottom 10% margin band.
    emit_line(&mut builder, lines[0], 54.0, 34.0, 8.0, rtl, regular, None);
    let body_end = if lines.len() >= 2 {
        emit_line(
            &mut builder,
            lines[lines.len() - 1],
            54.0,
            812.0,
            8.0,
            rtl,
            regular,
            None,
        );
        lines.len() - 1
    } else {
        lines.len()
    };

    let mut y = 104.0;
    if let Some(&title) = lines.get(1).filter(|_| 1 < body_end) {
        y = emit_wrapped(&mut builder, title, 54.0, y, 487.0, 14.0, 1.35, rtl, bold);
        y += 10.0;
    }
    if let Some(&intro) = lines.get(2).filter(|_| 2 < body_end) {
        y = emit_wrapped(&mut builder, intro, 54.0, y, 487.0, 9.5, 1.35, rtl, regular);
        y += 10.0;
    }
    for (idx, &item) in lines[3.min(body_end)..body_end].iter().enumerate() {
        let indent = if idx == 2 { 92.0_f32 } else { 72.0_f32 };
        let width = (541.0_f32 - indent).max(120.0_f32);
        y = emit_wrapped(
            &mut builder,
            item,
            indent,
            y,
            width,
            9.5,
            1.32,
            rtl,
            regular,
        );
        y += 4.0;
    }
    builder.finish()
}

fn push_rule(builder: &mut DisplayListBuilder, x0: f32, y0: f32, x1: f32, y1: f32) {
    let mut path = GeomPath::new();
    path.move_to(Point::new(x0, y0));
    path.line_to(Point::new(x1, y1));
    builder.push(Event::StrokePath {
        path: Arc::new(path),
        style: Arc::new(StrokeStyle {
            width: 0.75,
            ..StrokeStyle::default()
        }),
        transform: Matrix::IDENTITY,
        paint: Paint::gray(0.45),
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_wrapped(
    builder: &mut DisplayListBuilder,
    text: &str,
    x: f32,
    mut y: f32,
    max_width: f32,
    size: f32,
    leading: f32,
    rtl: bool,
    font: &Font,
) -> f32 {
    for line in wrap_text(text, max_width, size, font) {
        emit_line(builder, &line, x, y, size, rtl, font, None);
        y += size * leading;
    }
    y
}

#[allow(clippy::too_many_arguments)]
fn emit_line(
    builder: &mut DisplayListBuilder,
    text: &str,
    x: f32,
    y: f32,
    size: f32,
    rtl_doc: bool,
    font: &Font,
    transform: Option<Matrix>,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let use_rtl = rtl_doc && has_rtl_chars(trimmed);
    let mut spans = Vec::new();
    let mut cursor_x = x;
    let matrix = Matrix::scale(size, -size);

    if use_rtl {
        let bidi = BidiParagraph::new(trimmed, BaseDirection::RightToLeft);
        for run in bidi.visual_runs(0..trimmed.len()) {
            let Some(slice) = trimmed.get(run.range.clone()) else {
                continue;
            };
            if slice.is_empty() {
                continue;
            }
            let mut span = TextSpan::new(
                TextFont::Font(font.clone()),
                matrix,
                WritingMode::Horizontal,
            );
            span.bidi_level = run.level;
            if run.is_rtl() {
                let clusters = split_mark_clusters(slice);
                for (base, marks) in clusters.into_iter().rev() {
                    let adv = char_advance(font, base);
                    push_char(&mut span, font, base, Point::new(cursor_x, y), adv);
                    for mark in marks {
                        push_char(&mut span, font, mark, Point::new(cursor_x, y), 0.0);
                    }
                    cursor_x += adv * size;
                }
            } else {
                for ch in slice.chars() {
                    let adv = char_advance(font, ch);
                    push_char(&mut span, font, ch, Point::new(cursor_x, y), adv);
                    cursor_x += adv * size;
                }
            }
            if !span.glyphs.is_empty() {
                spans.push(span);
            }
        }
    } else {
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            matrix,
            WritingMode::Horizontal,
        );
        for ch in trimmed.chars() {
            let adv = if is_stext_mark(ch) {
                0.0
            } else {
                char_advance(font, ch)
            };
            push_char(&mut span, font, ch, Point::new(cursor_x, y), adv);
            cursor_x += adv * size;
        }
        if !span.glyphs.is_empty() {
            spans.push(span);
        }
    }

    if !spans.is_empty() {
        builder.push(Event::FillText {
            text: Arc::new(Text { spans }),
            transform: transform.unwrap_or(Matrix::IDENTITY),
            paint: Paint::gray(0.0),
        });
    }
}

fn push_char(span: &mut TextSpan, font: &Font, ch: char, origin: Point, advance: f32) {
    let gid = font.glyph_for_char(ch);
    let mut buf = [0_u8; 4];
    let text = ch.encode_utf8(&mut buf);
    span.push(gid, origin, advance, u32::from(ch), text);
}

fn char_advance(font: &Font, ch: char) -> f32 {
    if ch == ' ' {
        return font
            .glyph_for_char(' ')
            .map(|gid| font.advance(gid, WritingMode::Horizontal))
            .filter(|&w| w >= 0.22)
            .unwrap_or(0.28);
    }
    if is_stext_mark(ch) {
        return 0.0;
    }
    if let Some(gid) = font.glyph_for_char(ch) {
        let adv = font.advance(gid, WritingMode::Horizontal);
        if adv.is_finite() && adv > 0.05 {
            return adv;
        }
    }
    if is_cjk_wide(ch) {
        1.0
    } else if is_devanagari_mark(ch) {
        0.18
    } else {
        0.55
    }
}

fn measure_text(text: &str, size: f32, font: &Font) -> f32 {
    text.chars().map(|ch| char_advance(font, ch) * size).sum()
}

fn wrap_text(text: &str, max_width: f32, size: f32, font: &Font) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() == 1 && measure_text(words[0], size, font) > max_width {
        return wrap_unspaced(words[0], max_width, size, font);
    }

    let space_w = char_advance(font, ' ') * size;
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_w = 0.0_f32;

    for word in words {
        let word_w = measure_text(word, size, font);
        if !current.is_empty() && current_w + space_w + word_w > max_width {
            lines.push(std::mem::take(&mut current));
            current_w = 0.0;
        }
        if current.is_empty() && word_w > max_width {
            let mut pieces = wrap_unspaced(word, max_width, size, font);
            if let Some(last) = pieces.pop() {
                lines.extend(pieces);
                current_w = measure_text(&last, size, font);
                current = last;
            }
            continue;
        }
        if !current.is_empty() {
            current.push(' ');
            current_w += space_w;
        }
        current.push_str(word);
        current_w += word_w;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn wrap_unspaced(text: &str, max_width: f32, size: f32, font: &Font) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut width = 0.0_f32;
    for ch in text.chars() {
        let cw = char_advance(font, ch) * size;
        if !current.is_empty()
            && width + cw > max_width
            && !is_stext_mark(ch)
            && !is_devanagari_mark(ch)
        {
            lines.push(std::mem::take(&mut current));
            width = 0.0;
        }
        current.push(ch);
        width += cw;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Wraps a paragraph while inserting a genuine soft-hyphenated break inside the longest
/// bicameral word so `rupdf-stext`'s dehyphenation pass is exercised on every applicable script.
fn wrap_with_hyphenation(text: &str, max_width: f32, size: f32, font: &Font) -> Vec<String> {
    let base = wrap_text(text, max_width, size, font);
    let mut out = Vec::with_capacity(base.len() + 1);
    let mut did_hyphenate = false;
    for line in base {
        if !did_hyphenate && let Some((first, second)) = split_line_with_hyphen(&line) {
            out.push(first);
            out.push(second);
            did_hyphenate = true;
        } else {
            out.push(line);
        }
    }
    out
}

fn split_line_with_hyphen(line: &str) -> Option<(String, String)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.len() < 2 {
        return None;
    }
    let (idx, target) = words
        .iter()
        .enumerate()
        .filter(|(_, w)| w.chars().count() >= 10 && w.chars().all(char::is_alphabetic))
        .max_by_key(|(_, w)| w.chars().count())?;
    let chars: Vec<char> = target.chars().collect();
    let mid = chars.len() / 2;
    let before = *chars.get(mid.saturating_sub(1))?;
    let after = *chars.get(mid)?;
    if !(before.is_alphabetic() && after.is_lowercase()) {
        return None;
    }
    let left_word: String = chars[..mid].iter().collect();
    let right_word: String = chars[mid..].iter().collect();

    let mut first = words[..idx].join(" ");
    if !first.is_empty() {
        first.push(' ');
    }
    first.push_str(&left_word);
    first.push('-');

    let mut second = right_word;
    if idx + 1 < words.len() {
        second.push(' ');
        second.push_str(&words[idx + 1..].join(" "));
    }
    Some((first, second))
}

fn split_mark_clusters(text: &str) -> Vec<(char, Vec<char>)> {
    let mut clusters: Vec<(char, Vec<char>)> = Vec::new();
    for ch in text.chars() {
        if is_stext_mark(ch)
            && let Some((_, marks)) = clusters.last_mut()
        {
            marks.push(ch);
        } else {
            clusters.push((ch, Vec::new()));
        }
    }
    clusters
}

fn split_first_word(text: &str) -> (&str, &str) {
    let trimmed = text.trim();
    match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
        None => (trimmed, ""),
    }
}

fn split_first_two_words(text: &str) -> (&str, &str, &str) {
    let (first, rest) = split_first_word(text);
    let (second, tail) = split_first_word(rest);
    (first, second, tail)
}

fn split_last_word(text: &str) -> (&str, &str) {
    let trimmed = text.trim();
    match trimmed.rfind(char::is_whitespace) {
        Some(idx) => (trimmed[..idx].trim_end(), trimmed[idx..].trim_start()),
        None => ("", trimmed),
    }
}

fn split_last_two_words(text: &str) -> (&str, &str, &str) {
    let (head, last) = split_last_word(text);
    let (prefix, second_last) = split_last_word(head);
    (prefix, second_last, last)
}

fn has_rtl_chars(text: &str) -> bool {
    text.chars().any(is_rtl_char)
}

const fn is_rtl_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0590}'..='\u{08FF}'
            | '\u{FB1D}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFE}'
            | '\u{10800}'..='\u{10FFF}'
            | '\u{1E800}'..='\u{1EFFF}'
    ) && !ch.is_ascii_digit()
        && !matches!(ch, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}')
}

const fn is_stext_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{0591}'..='\u{05BD}'
            | '\u{05BF}'
            | '\u{05C1}'
            | '\u{05C2}'
            | '\u{05C4}'
            | '\u{05C5}'
            | '\u{05C7}'
            | '\u{0610}'..='\u{061A}'
            | '\u{064B}'..='\u{065F}'
            | '\u{0670}'
            | '\u{06D6}'..='\u{06DC}'
            | '\u{06DF}'..='\u{06E4}'
            | '\u{06E7}'
            | '\u{06E8}'
            | '\u{06EA}'..='\u{06ED}'
            | '\u{08D3}'..='\u{08E1}'
            | '\u{08E3}'..='\u{08FF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FB1E}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

const fn is_devanagari_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0900}'..='\u{0903}'
            | '\u{093A}'..='\u{094F}'
            | '\u{0951}'..='\u{0957}'
            | '\u{0962}'..='\u{0963}'
    )
}

fn is_cjk_wide(ch: char) -> bool {
    if ch.is_ascii() {
        return false;
    }
    matches!(
        TextScript::of(ch),
        TextScript::HAN | TextScript::HIRAGANA | TextScript::KATAKANA | TextScript::HANGUL
    ) || matches!(ch, '\u{3000}'..='\u{303F}' | '\u{FF00}'..='\u{FF60}')
}

const fn is_rtl(script: Script) -> bool {
    matches!(script, Script::Arabic | Script::Hebrew)
}

const fn split_label(split: Split) -> &'static str {
    match split {
        Split::Tuning => "tuning",
        Split::HeldOut => "heldout",
    }
}

const fn script_name(script: Script) -> &'static str {
    match script {
        Script::Latin => "latin",
        Script::European => "european",
        Script::Greek => "greek",
        Script::Cyrillic => "cyrillic",
        Script::Arabic => "arabic",
        Script::Hebrew => "hebrew",
        Script::Devanagari => "devanagari",
        Script::Cjk => "cjk",
    }
}

const fn layout_name(layout: Layout) -> &'static str {
    match layout {
        Layout::SingleProse => "single-prose",
        Layout::TwoColumn => "two-column",
        Layout::ThreeColumn => "three-column",
        Layout::MergedTable => "merged-table",
        Layout::Footnotes => "footnotes",
        Layout::Sidebar => "sidebar",
        Layout::HyphenatedJustified => "hyphenated-justified",
        Layout::RotatedText => "rotated-text",
        Layout::MathEquations => "math-equations",
        Layout::HeadersFootersLists => "headers-footers-lists",
    }
}

// =========================================================================
// Normalized Word F1 & Reading-Order Scoring
// =========================================================================

fn score_texts(reference: &str, hypothesis: &str) -> (usize, usize, f64, f64) {
    let ref_tokens = tokenize_normalized(reference);
    let hyp_tokens = tokenize_normalized(hypothesis);
    let (word_f1, order_accuracy) = score_tokens(&ref_tokens, &hyp_tokens);
    (ref_tokens.len(), hyp_tokens.len(), word_f1, order_accuracy)
}

fn tokenize_normalized(text: &str) -> Vec<String> {
    let normalized = normalize_nfkc(text).to_lowercase();
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in normalized.chars() {
        let is_word_char = ch.is_alphanumeric() || is_stext_mark(ch) || is_devanagari_mark(ch);
        if !is_word_char {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        if matches!(
            TextScript::of(ch),
            TextScript::HAN | TextScript::HIRAGANA | TextScript::KATAKANA
        ) {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            tokens.push(ch.to_string());
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn score_tokens(reference: &[String], hypothesis: &[String]) -> (f64, f64) {
    if reference.is_empty() && hypothesis.is_empty() {
        return (1.0, 1.0);
    }
    if reference.is_empty() || hypothesis.is_empty() {
        return (0.0, 0.0);
    }

    let mut ref_counts: HashMap<&str, usize> = HashMap::with_capacity(reference.len());
    for token in reference {
        *ref_counts.entry(token.as_str()).or_insert(0) += 1;
    }
    let mut matched = 0_usize;
    for token in hypothesis {
        if let Some(remaining) = ref_counts.get_mut(token.as_str())
            && *remaining > 0
        {
            *remaining -= 1;
            matched += 1;
        }
    }
    let precision = matched as f64 / hypothesis.len() as f64;
    let recall = matched as f64 / reference.len() as f64;
    let word_f1 = if precision + recall > 0.0 {
        2.0 * precision * recall / (precision + recall)
    } else {
        0.0
    };

    let lcs = lcs_len(reference, hypothesis);
    let denom = reference.len().max(hypothesis.len()) as f64;
    let order_accuracy = lcs as f64 / denom;
    (word_f1, order_accuracy)
}

fn lcs_len(a: &[String], b: &[String]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let mut prev = vec![0_usize; b.len() + 1];
    let mut curr = vec![0_usize; b.len() + 1];
    for left in a {
        curr[0] = 0;
        for (j, right) in b.iter().enumerate() {
            curr[j + 1] = if left == right {
                prev[j] + 1
            } else {
                prev[j + 1].max(curr[j])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DocScore>();
    assert_send_sync::<EvalSummary>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scorer_penalizes_reordered_and_missing_tokens() {
        let reference: Vec<String> = ["alpha", "beta", "gamma", "delta"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let exact = reference.clone();
        assert_eq!(score_tokens(&reference, &exact), (1.0, 1.0));

        let swapped: Vec<String> = ["gamma", "delta", "alpha", "beta"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (f1, order) = score_tokens(&reference, &swapped);
        assert!((f1 - 1.0).abs() < 1e-9);
        assert!((order - 0.5).abs() < 1e-9);

        let partial: Vec<String> = ["alpha", "gamma"].into_iter().map(str::to_owned).collect();
        let (f1, order) = score_tokens(&reference, &partial);
        assert!(f1 < 0.7);
        assert!((order - 0.5).abs() < 1e-9);
    }

    #[test]
    fn evaluates_four_document_tuning_and_heldout_slice_above_gate6() {
        // 2 tuning documents (SingleProse + TwoColumn) and 2 held-out documents
        // (MergedTable + Footnotes) exercising pure-Rust DisplayList synthesis + stext.
        let summary = evaluate_indices(&[0, 11, 153, 154]).expect("evaluate 4-doc slice");
        assert_eq!(summary.tuning_count, 2);
        assert_eq!(summary.heldout_count, 2);
        assert_eq!(summary.scores.len(), 4);
        assert!(
            summary.passes_gate6(),
            "expected Gate 6 pass on 4-doc slice: {summary:?}"
        );
        for score in &summary.scores {
            assert!(
                score.word_f1 >= 0.95 && score.order_accuracy >= 0.95,
                "{} ({:?}/{:?}): word_f1={:.4}, order={:.4}",
                score.id,
                score.script,
                score.layout,
                score.word_f1,
                score.order_accuracy
            );
        }
    }

    #[test]
    fn parses_optional_out_dir_argument() {
        let root = Path::new("/repo");
        assert_eq!(parse_out_dir(root, &[]).expect("empty args"), None);
        assert_eq!(
            parse_out_dir(root, &["--out-dir", "out/kt"]).expect("out-dir flag"),
            Some(root.join("out/kt"))
        );
        assert_eq!(
            parse_out_dir(root, &["--out-dir=out/kt"]).expect("out-dir equals"),
            Some(root.join("out/kt"))
        );
        assert!(parse_out_dir(root, &["--unknown"]).is_err());
    }
}
