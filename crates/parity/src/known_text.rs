//! Deterministic generator for 200 known-text Typst documents and ground-truth text files.
//!
//! Produces 150 tuning documents (`tuning/kt-000`..`kt-149`) and 50 held-out test documents
//! (`heldout/kt-150`..`kt-199`) covering eight script families and ten challenging page layouts,
//! using procedural public-domain-style prose so zero external downloads are needed.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::cases::sha256;
use crate::tsv;

/// Total number of generated known-text documents.
pub(crate) const TOTAL_DOCUMENTS: usize = 200;

/// Number of documents reserved for tuning text-extraction thresholds.
pub(crate) const TUNING_DOCUMENTS: usize = 150;

/// Number of held-out documents reserved exclusively for Gate 6 evaluation.
pub(crate) const HELDOUT_DOCUMENTS: usize = TOTAL_DOCUMENTS - TUNING_DOCUMENTS;

const MANIFEST_COLUMNS: [&str; 9] = [
    "id",
    "split",
    "script",
    "layout",
    "typ_file",
    "txt_file",
    "pdf_file",
    "typ_sha256",
    "txt_sha256",
];

/// Dataset partition for Phase 6 tuning vs. held-out verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Split {
    Tuning,
    HeldOut,
}

impl Split {
    const fn folder(self) -> &'static str {
        match self {
            Self::Tuning => "tuning",
            Self::HeldOut => "heldout",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Tuning => "tuning",
            Self::HeldOut => "heldout",
        }
    }
}

/// Script families covered across the 200 known-text documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Script {
    Latin,
    European,
    Greek,
    Cyrillic,
    Arabic,
    Hebrew,
    Devanagari,
    Cjk,
}

impl Script {
    const ALL: [Self; 8] = [
        Self::Latin,
        Self::European,
        Self::Greek,
        Self::Cyrillic,
        Self::Arabic,
        Self::Hebrew,
        Self::Devanagari,
        Self::Cjk,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Latin => "latin",
            Self::European => "european",
            Self::Greek => "greek",
            Self::Cyrillic => "cyrillic",
            Self::Arabic => "arabic",
            Self::Hebrew => "hebrew",
            Self::Devanagari => "devanagari",
            Self::Cjk => "cjk",
        }
    }

    const fn typst_lang(self) -> &'static str {
        match self {
            Self::Latin => "en",
            Self::European => "de",
            Self::Greek => "el",
            Self::Cyrillic => "ru",
            Self::Arabic => "ar",
            Self::Hebrew => "he",
            Self::Devanagari => "hi",
            Self::Cjk => "zh",
        }
    }

    const fn is_rtl(self) -> bool {
        matches!(self, Self::Arabic | Self::Hebrew)
    }

    const fn font_stack(self) -> &'static str {
        match self {
            Self::Latin | Self::European => {
                r#"("Linux Libertine", "Liberation Serif", "Noto Serif", "DejaVu Serif")"#
            }
            Self::Greek | Self::Cyrillic => {
                r#"("Noto Serif", "DejaVu Serif", "Liberation Serif", "Linux Libertine")"#
            }
            Self::Arabic => r#"("Noto Naskh Arabic", "Noto Sans Arabic", "Amiri", "DejaVu Sans")"#,
            Self::Hebrew => {
                r#"("Noto Serif Hebrew", "Noto Sans Hebrew", "Frank Ruhl Libre", "DejaVu Sans")"#
            }
            Self::Devanagari => {
                r#"("Noto Serif Devanagari", "Noto Sans Devanagari", "Lohit Devanagari", "DejaVu Sans")"#
            }
            Self::Cjk => {
                r#"("Noto Serif CJK SC", "Noto Sans CJK SC", "Noto Serif CJK JP", "Source Han Serif SC", "Droid Sans Fallback")"#
            }
        }
    }
}

/// Page layout patterns stressed across the 200 known-text documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Layout {
    SingleProse,
    TwoColumn,
    ThreeColumn,
    MergedTable,
    Footnotes,
    Sidebar,
    HyphenatedJustified,
    RotatedText,
    MathEquations,
    HeadersFootersLists,
}

impl Layout {
    const ALL: [Self; 10] = [
        Self::SingleProse,
        Self::TwoColumn,
        Self::ThreeColumn,
        Self::MergedTable,
        Self::Footnotes,
        Self::Sidebar,
        Self::HyphenatedJustified,
        Self::RotatedText,
        Self::MathEquations,
        Self::HeadersFootersLists,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::SingleProse => "single-prose",
            Self::TwoColumn => "two-column",
            Self::ThreeColumn => "three-column",
            Self::MergedTable => "merged-table",
            Self::Footnotes => "footnotes",
            Self::Sidebar => "sidebar",
            Self::HyphenatedJustified => "hyphenated-justified",
            Self::RotatedText => "rotated-text",
            Self::MathEquations => "math-equations",
            Self::HeadersFootersLists => "headers-footers-lists",
        }
    }
}

/// Complete specification and rendered source/ground-truth pair for one known-text document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownTextDoc {
    pub(crate) id: String,
    pub(crate) split: Split,
    pub(crate) script: Script,
    pub(crate) layout: Layout,
    pub(crate) typst_source: String,
    pub(crate) ground_truth: String,
}

/// Entry point for `rupdf-parity generate-known-text [--out DIR]`.
pub(crate) fn generate_command(root: &Path, args: &[&str]) -> Result<(), String> {
    let out_dir = match args {
        [] => root.join("parity/files/known-text"),
        ["--out", dir] => {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        }
        _ => {
            return Err("usage: rupdf-parity generate-known-text [--out <dir>]".to_owned());
        }
    };
    let count = write_all(&out_dir)?;
    println!(
        "generated {count} known-text Typst documents ({TUNING_DOCUMENTS} tuning, \
         {HELDOUT_DOCUMENTS} held-out) in {}",
        out_dir.display()
    );
    Ok(())
}

/// Writes all 200 `.typ` sources, `.txt` ground truths, and `manifest.tsv` under `out_dir`.
pub(crate) fn write_all(out_dir: &Path) -> Result<usize, String> {
    for sub in [Split::Tuning.folder(), Split::HeldOut.folder()] {
        let dir = out_dir.join(sub);
        fs::create_dir_all(&dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    }
    let docs = build_all();
    let mut manifest_rows = Vec::with_capacity(docs.len());
    for doc in &docs {
        let folder = doc.split.folder();
        let typ_rel = format!("{folder}/{}.typ", doc.id);
        let txt_rel = format!("{folder}/{}.txt", doc.id);
        let pdf_rel = format!("{folder}/{}.pdf", doc.id);
        let typ_path = out_dir.join(&typ_rel);
        let txt_path = out_dir.join(&txt_rel);
        fs::write(&typ_path, &doc.typst_source)
            .map_err(|error| format!("cannot write {}: {error}", typ_path.display()))?;
        fs::write(&txt_path, &doc.ground_truth)
            .map_err(|error| format!("cannot write {}: {error}", txt_path.display()))?;
        manifest_rows.push([
            doc.id.clone(),
            doc.split.label().to_owned(),
            doc.script.name().to_owned(),
            doc.layout.name().to_owned(),
            typ_rel,
            txt_rel,
            pdf_rel,
            sha256(doc.typst_source.as_bytes()),
            sha256(doc.ground_truth.as_bytes()),
        ]);
    }
    tsv::write(
        &out_dir.join("manifest.tsv"),
        MANIFEST_COLUMNS,
        manifest_rows,
    )?;
    Ok(docs.len())
}

/// Deterministically builds all 200 known-text documents in memory.
#[must_use]
pub(crate) fn build_all() -> Vec<KnownTextDoc> {
    (0..TOTAL_DOCUMENTS).map(build_document).collect()
}

/// Deterministically builds document `index` (`0..200`).
#[must_use]
pub(crate) fn build_document(index: usize) -> KnownTextDoc {
    let split = if index < TUNING_DOCUMENTS {
        Split::Tuning
    } else {
        Split::HeldOut
    };
    let (script, layout) = assign_script_and_layout(index);
    let mut rng = Rng::new(index, split);
    let page_spec = choose_page_spec(index, layout);
    let id = format!("kt-{index:03}");
    let bank = prose_bank(script, split);

    let mut typ = String::with_capacity(4096);
    let mut truth = String::with_capacity(2048);

    let header_footer = (layout == Layout::HeadersFootersLists).then(|| {
        (
            format!("{} | {id}", bank.headings[index % bank.headings.len()]),
            format!("{} - {id}", bank.footer_label),
        )
    });
    write_preamble(&mut typ, script, layout, &page_spec, header_footer.as_ref());

    if let Some((header_text, _)) = &header_footer {
        let _ = writeln!(truth, "{header_text}");
    }

    let title = format!(
        "{} - {} #{:03}",
        bank.titles[rng.pick(bank.titles.len())],
        layout.name(),
        index
    );
    let _ = writeln!(typ, "= {}\n", escape_typst(&title));
    let _ = writeln!(truth, "{title}\n");

    match layout {
        Layout::SingleProse => emit_single_prose(&mut typ, &mut truth, bank, &mut rng, index),
        Layout::TwoColumn => emit_columns(&mut typ, &mut truth, bank, &mut rng, 2, index),
        Layout::ThreeColumn => emit_columns(&mut typ, &mut truth, bank, &mut rng, 3, index),
        Layout::MergedTable => emit_merged_table(&mut typ, &mut truth, bank, &mut rng, index),
        Layout::Footnotes => emit_footnotes(&mut typ, &mut truth, bank, &mut rng, index),
        Layout::Sidebar => emit_sidebar(&mut typ, &mut truth, bank, &mut rng, index),
        Layout::HyphenatedJustified => {
            emit_hyphenated_justified(&mut typ, &mut truth, bank, &mut rng, index);
        }
        Layout::RotatedText => emit_rotated_text(&mut typ, &mut truth, bank, &mut rng, index),
        Layout::MathEquations => emit_math_equations(&mut typ, &mut truth, bank, &mut rng, index),
        Layout::HeadersFootersLists => {
            emit_headers_footers_lists(&mut typ, &mut truth, bank, &mut rng, index);
        }
    }

    if let Some((_, footer_text)) = &header_footer {
        let _ = writeln!(truth, "{footer_text}");
    }

    // For indices 80..150 (tuning compound set) and even held-out indices, add a second page with
    // an orthogonal secondary structure so multi-page reading order and page breaks are stressed.
    if (80..TUNING_DOCUMENTS).contains(&index) || (index >= TUNING_DOCUMENTS && index % 2 == 0) {
        let _ = writeln!(typ, "\n#pagebreak()\n");
        truth.push('\u{c}');
        if let Some((header_text, _)) = &header_footer {
            let _ = writeln!(truth, "{header_text}");
        }
        emit_secondary_page(&mut typ, &mut truth, bank, &mut rng, index);
        if let Some((_, footer_text)) = &header_footer {
            let _ = writeln!(truth, "{footer_text}");
        }
    }

    KnownTextDoc {
        id,
        split,
        script,
        layout,
        typst_source: typ,
        ground_truth: truth,
    }
}

/// Assigns script and layout so:
/// - `0..80` covers the full 8 x 10 Cartesian product once.
/// - `80..150` adds 70 compound tuning variants distributed evenly across scripts and layouts.
/// - `150..200` stratifies 50 held-out tests evenly (5 per layout, 6-7 per script).
fn assign_script_and_layout(index: usize) -> (Script, Layout) {
    if index < 80 {
        let script = Script::ALL[index / Layout::ALL.len()];
        let layout = Layout::ALL[index % Layout::ALL.len()];
        (script, layout)
    } else if index < TUNING_DOCUMENTS {
        let offset = index - 80;
        let script = Script::ALL[(offset * 3 + offset / 8) % Script::ALL.len()];
        let layout = Layout::ALL[(offset + 2) % Layout::ALL.len()];
        (script, layout)
    } else {
        let offset = index - TUNING_DOCUMENTS;
        let layout = Layout::ALL[offset % Layout::ALL.len()];
        // Coprime stride guarantees balanced script distribution inside every layout bucket.
        let script = Script::ALL[(offset + (offset / 10) * 3) % Script::ALL.len()];
        (script, layout)
    }
}

struct PageSpec {
    paper: &'static str,
    flipped: bool,
    margin_pt: u32,
    font_size_pt: f32,
}

fn choose_page_spec(index: usize, layout: Layout) -> PageSpec {
    let paper = match index % 4 {
        0 => "a4",
        1 => "us-letter",
        2 => "a5",
        _ => "a4",
    };
    let flipped = layout == Layout::ThreeColumn && index % 3 == 0;
    let margin_pt = match layout {
        Layout::HyphenatedJustified => 72,
        Layout::ThreeColumn => 36,
        _ => 48 + u32::try_from((index % 3) * 6).unwrap_or(0),
    };
    let font_size_pt = match layout {
        Layout::ThreeColumn => 9.0,
        Layout::HyphenatedJustified => 10.5,
        _ => 9.5 + (index % 4) as f32,
    };
    PageSpec {
        paper,
        flipped,
        margin_pt,
        font_size_pt,
    }
}

fn write_preamble(
    typ: &mut String,
    script: Script,
    layout: Layout,
    spec: &PageSpec,
    header_footer: Option<&(String, String)>,
) {
    let _ = writeln!(
        typ,
        "// Auto-generated by `rupdf-parity generate-known-text` (deterministic)."
    );
    if let Some((header_text, footer_text)) = header_footer {
        let _ = writeln!(
            typ,
            "#set page(paper: \"{}\", flipped: {}, margin: {}pt, \
             header: align(right)[#text(size: 8pt, fill: luma(100))[{}]], \
             footer: align(center)[#text(size: 8pt, fill: luma(100))[{}]])",
            spec.paper,
            spec.flipped,
            spec.margin_pt,
            escape_typst(header_text),
            escape_typst(footer_text)
        );
    } else {
        let _ = writeln!(
            typ,
            "#set page(paper: \"{}\", flipped: {}, margin: {}pt)",
            spec.paper, spec.flipped, spec.margin_pt
        );
    }
    let dir = if script.is_rtl() { "rtl" } else { "ltr" };
    let hyphenate = matches!(layout, Layout::HyphenatedJustified | Layout::TwoColumn);
    let _ = writeln!(
        typ,
        "#set text(font: {}, size: {}pt, lang: \"{}\", dir: {}, hyphenate: {})",
        script.font_stack(),
        spec.font_size_pt,
        script.typst_lang(),
        dir,
        hyphenate
    );
    let justify = matches!(
        layout,
        Layout::HyphenatedJustified | Layout::TwoColumn | Layout::ThreeColumn
    );
    let _ = writeln!(typ, "#set par(justify: {justify}, leading: 0.65em)\n");
}

fn emit_single_prose(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    for section in 0..3 {
        let heading = format!(
            "{} {}",
            bank.headings[(index + section) % bank.headings.len()],
            section + 1
        );
        let _ = writeln!(typ, "== {}\n", escape_typst(&heading));
        let _ = writeln!(truth, "{heading}");

        for _ in 0..2 {
            let para = build_paragraph(bank, rng, 3);
            let _ = writeln!(typ, "{}\n", escape_typst(&para));
            let _ = writeln!(truth, "{para}");
        }
    }
}

fn emit_columns(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    cols: usize,
    index: usize,
) {
    let gutter = if cols == 3 { 14 } else { 18 };
    let _ = writeln!(typ, "#columns({cols}, gutter: {gutter}pt)[");
    for block in 0..(cols * 2) {
        let sub = format!(
            "{} {}.{}",
            bank.headings[(index + block) % bank.headings.len()],
            block + 1,
            cols
        );
        let _ = writeln!(typ, "== {}\n", escape_typst(&sub));
        let _ = writeln!(truth, "{sub}");

        let para = build_paragraph(bank, rng, 3);
        let _ = writeln!(typ, "{}\n", escape_typst(&para));
        let _ = writeln!(truth, "{para}");
    }
    let _ = writeln!(typ, "]");
}

fn emit_merged_table(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let lead = build_paragraph(bank, rng, 2);
    let _ = writeln!(typ, "{}\n", escape_typst(&lead));
    let _ = writeln!(truth, "{lead}\n");

    let h0 = bank.table_headers[0];
    let h1 = bank.table_headers[1];
    let h2 = bank.table_headers[2];
    let h3 = bank.table_headers[3];
    let group_a = bank.headings[index % bank.headings.len()];
    let group_b = bank.headings[(index + 1) % bank.headings.len()];
    let span_label = bank.table_span_label;

    let r1 = (
        bank.terms[rng.pick(bank.terms.len())],
        format!("{}", 120 + (index * 7) % 800),
        format!("{:.1}%", 42.5 + (index % 40) as f32),
    );
    let r2 = (
        bank.terms[rng.pick(bank.terms.len())],
        format!("{}", 240 + (index * 11) % 700),
        format!("{:.1}%", 18.2 + (index % 50) as f32),
    );
    let r3 = (
        bank.terms[rng.pick(bank.terms.len())],
        format!("{}", 360 + (index * 13) % 600),
        format!("{:.1}%", 61.8 + (index % 30) as f32),
    );
    let total = format!("{}", 720 + (index * 31) % 2100);

    let _ = writeln!(typ, "#table(");
    let _ = writeln!(typ, "  columns: (1.2fr, 1.4fr, 0.9fr, 0.9fr),");
    let _ = writeln!(typ, "  stroke: 0.6pt + luma(140),");
    let _ = writeln!(typ, "  inset: 6pt,");
    let _ = writeln!(
        typ,
        "  [*{}*], [*{}*], table.cell(colspan: 2)[*{}*],",
        escape_typst(h0),
        escape_typst(h1),
        escape_typst(span_label)
    );
    let _ = writeln!(
        typ,
        "  [], [], [_{}_], [_{}_],",
        escape_typst(h2),
        escape_typst(h3)
    );
    let _ = writeln!(
        typ,
        "  table.cell(rowspan: 2)[{}], [{}], [{}], [{}],",
        escape_typst(group_a),
        escape_typst(r1.0),
        r1.1,
        r1.2
    );
    let _ = writeln!(typ, "  [{}], [{}], [{}],", escape_typst(r2.0), r2.1, r2.2);
    let _ = writeln!(
        typ,
        "  [{}], [{}], [{}], [{}],",
        escape_typst(group_b),
        escape_typst(r3.0),
        r3.1,
        r3.2
    );
    let _ = writeln!(
        typ,
        "  table.cell(colspan: 3)[*{}*], [*{}*],",
        escape_typst(bank.total_label),
        total
    );
    let _ = writeln!(typ, ")\n");

    let _ = writeln!(truth, "{h0} {h1} {span_label}");
    let _ = writeln!(truth, "{h2} {h3}");
    let _ = writeln!(truth, "{group_a} {} {} {}", r1.0, r1.1, r1.2);
    let _ = writeln!(truth, "{} {} {}", r2.0, r2.1, r2.2);
    let _ = writeln!(truth, "{group_b} {} {} {}", r3.0, r3.1, r3.2);
    let _ = writeln!(truth, "{} {total}\n", bank.total_label);

    let follow = build_paragraph(bank, rng, 2);
    let _ = writeln!(typ, "{}\n", escape_typst(&follow));
    let _ = writeln!(truth, "{follow}");
}

fn emit_footnotes(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let mut notes = Vec::new();
    for i in 0..3 {
        let s1 = bank.sentences[rng.pick(bank.sentences.len())];
        let s2 = bank.sentences[rng.pick(bank.sentences.len())];
        let note = format!(
            "{} ({})",
            bank.footnotes[(index + i) % bank.footnotes.len()],
            i + 1
        );
        let _ = writeln!(
            typ,
            "{}#footnote[{}] {}\n",
            escape_typst(s1),
            escape_typst(&note),
            escape_typst(s2)
        );
        let _ = writeln!(truth, "{s1} {s2}");
        notes.push(note);
    }
    truth.push('\n');
    for (idx, note) in notes.iter().enumerate() {
        let _ = writeln!(truth, "{} {note}", idx + 1);
    }
}

fn emit_sidebar(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let main_p1 = build_paragraph(bank, rng, 3);
    let main_p2 = build_paragraph(bank, rng, 3);
    let side_title = bank.headings[(index + 2) % bank.headings.len()];
    let side_body = build_paragraph(bank, rng, 2);

    let _ = writeln!(typ, "#grid(");
    let _ = writeln!(typ, "  columns: (2.5fr, 1fr),");
    let _ = writeln!(typ, "  column-gutter: 16pt,");
    let _ = writeln!(typ, "  [");
    let _ = writeln!(typ, "    {}\n", escape_typst(&main_p1));
    let _ = writeln!(typ, "    {}", escape_typst(&main_p2));
    let _ = writeln!(typ, "  ],");
    let _ = writeln!(
        typ,
        "  block(fill: luma(242), stroke: 0.5pt + luma(180), inset: 10pt, radius: 3pt)["
    );
    let _ = writeln!(typ, "    *{}*\n", escape_typst(side_title));
    let _ = writeln!(typ, "    {}", escape_typst(&side_body));
    let _ = writeln!(typ, "  ]");
    let _ = writeln!(typ, ")\n");

    let _ = writeln!(truth, "{main_p1}");
    let _ = writeln!(truth, "{main_p2}");
    let _ = writeln!(truth, "{side_title}");
    let _ = writeln!(truth, "{side_body}");
}

fn emit_hyphenated_justified(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let _ = writeln!(typ, "#columns(2, gutter: 14pt)[");
    for block in 0..4 {
        let long_word = bank.long_words[(index + block) % bank.long_words.len()];
        let s1 = bank.sentences[rng.pick(bank.sentences.len())];
        let s2 = bank.sentences[rng.pick(bank.sentences.len())];
        let combined = format!("{s1} {long_word} {s2}");
        let _ = writeln!(typ, "{}\n", escape_typst(&combined));
        let _ = writeln!(truth, "{combined}");
    }
    let _ = writeln!(typ, "]");
}

fn emit_rotated_text(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let intro = build_paragraph(bank, rng, 2);
    let label_90 = format!("{} 90", bank.terms[index % bank.terms.len()]);
    let label_neg90 = format!("{} -90", bank.terms[(index + 1) % bank.terms.len()]);
    let label_tilt = format!("{} 15", bank.terms[(index + 2) % bank.terms.len()]);
    let outro = build_paragraph(bank, rng, 2);

    let _ = writeln!(typ, "{}\n", escape_typst(&intro));
    let _ = writeln!(
        typ,
        "#grid(columns: (auto, 1fr, auto), column-gutter: 12pt, align: horizon,"
    );
    let _ = writeln!(
        typ,
        "  rotate(-90deg, reflow: true)[*{}*],",
        escape_typst(&label_neg90)
    );
    let _ = writeln!(
        typ,
        "  align(center)[#rotate(15deg, reflow: true)[_{}_]],",
        escape_typst(&label_tilt)
    );
    let _ = writeln!(
        typ,
        "  rotate(90deg, reflow: true)[*{}*],",
        escape_typst(&label_90)
    );
    let _ = writeln!(typ, ")\n");
    let _ = writeln!(typ, "{}\n", escape_typst(&outro));

    let _ = writeln!(truth, "{intro}");
    let _ = writeln!(truth, "{label_neg90}");
    let _ = writeln!(truth, "{label_tilt}");
    let _ = writeln!(truth, "{label_90}");
    let _ = writeln!(truth, "{outro}");
}

fn emit_math_equations(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let n = 3 + (index % 7);
    let a = 2 + (index % 5);
    let p1 = build_paragraph(bank, rng, 2);
    let p2 = build_paragraph(bank, rng, 2);

    let _ = writeln!(typ, "{} ($a^2 + b^2 = c^2$).\n", escape_typst(&p1));
    let _ = writeln!(
        typ,
        "$ sum_(k=1)^({n}) k = ({n}({n} + 1)) / 2, quad integral_0^{a} x^2 dif x = {a}^3 / 3 $\n"
    );
    let _ = writeln!(typ, "{}\n", escape_typst(&p2));

    let _ = writeln!(truth, "{p1} (a2 + b2 = c2).");
    let _ = writeln!(
        truth,
        "sum k=1 {n} k = ({n}({n} + 1)) / 2, integral 0 {a} x2 dx = {a}3 / 3"
    );
    let _ = writeln!(truth, "{p2}");
}

fn emit_headers_footers_lists(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let intro = build_paragraph(bank, rng, 2);
    let _ = writeln!(typ, "{}\n", escape_typst(&intro));
    let _ = writeln!(truth, "{intro}");

    for item in 0..4 {
        let line = bank.sentences[rng.pick(bank.sentences.len())];
        let _ = writeln!(typ, "- {}", escape_typst(line));
        let _ = writeln!(truth, "{line}");
        if item == 1 {
            let sub = bank.terms[(index + item) % bank.terms.len()];
            let _ = writeln!(typ, "  - {}", escape_typst(sub));
            let _ = writeln!(truth, "{sub}");
        }
    }
    typ.push('\n');
    for step in 0..3 {
        let line = bank.sentences[rng.pick(bank.sentences.len())];
        let _ = writeln!(typ, "+ {}", escape_typst(line));
        let _ = writeln!(truth, "{}. {line}", step + 1);
    }
    typ.push('\n');
}

fn emit_secondary_page(
    typ: &mut String,
    truth: &mut String,
    bank: &ProseBank,
    rng: &mut Rng,
    index: usize,
) {
    let sub = format!("{} II", bank.headings[(index + 3) % bank.headings.len()]);
    let _ = writeln!(typ, "== {}\n", escape_typst(&sub));
    let _ = writeln!(truth, "{sub}");
    let p1 = build_paragraph(bank, rng, 3);
    let p2 = build_paragraph(bank, rng, 2);
    let _ = writeln!(typ, "{}\n\n{}\n", escape_typst(&p1), escape_typst(&p2));
    let _ = writeln!(truth, "{p1}\n{p2}");
}

fn build_paragraph(bank: &ProseBank, rng: &mut Rng, count: usize) -> String {
    let mut parts = Vec::with_capacity(count);
    for _ in 0..count {
        parts.push(bank.sentences[rng.pick(bank.sentences.len())]);
    }
    parts.join(" ")
}

/// Escapes Typst markup metacharacters inside generated prose strings.
fn escape_typst(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '#' | '$' | '*' | '_' | '<' | '>' | '@' | '[' | ']' | '`'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Deterministic xorshift64* PRNG seeded from `(index, split)`.
struct Rng(u64);

impl Rng {
    fn new(index: usize, split: Split) -> Self {
        let salt = match split {
            Split::Tuning => 0x243F_6A88_85A3_08D3_u64,
            Split::HeldOut => 0xB7E1_5162_8AED_2A6B_u64,
        };
        let seed = (index as u64)
            .wrapping_add(1)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ salt;
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn pick(&mut self, len: usize) -> usize {
        if len == 0 {
            0
        } else {
            usize::try_from(self.next() % (len as u64)).unwrap_or(0)
        }
    }
}

/// Script- and split-specific prose vocabulary so tuning and held-out sets never share sentences.
struct ProseBank {
    titles: &'static [&'static str],
    headings: &'static [&'static str],
    sentences: &'static [&'static str],
    terms: &'static [&'static str],
    long_words: &'static [&'static str],
    footnotes: &'static [&'static str],
    table_headers: [&'static str; 4],
    table_span_label: &'static str,
    total_label: &'static str,
    footer_label: &'static str,
}

fn prose_bank(script: Script, split: Split) -> &'static ProseBank {
    match (script, split) {
        (Script::Latin, Split::Tuning) => &LATIN_TUNING,
        (Script::Latin, Split::HeldOut) => &LATIN_HELDOUT,
        (Script::European, Split::Tuning) => &EUROPEAN_TUNING,
        (Script::European, Split::HeldOut) => &EUROPEAN_HELDOUT,
        (Script::Greek, Split::Tuning) => &GREEK_TUNING,
        (Script::Greek, Split::HeldOut) => &GREEK_HELDOUT,
        (Script::Cyrillic, Split::Tuning) => &CYRILLIC_TUNING,
        (Script::Cyrillic, Split::HeldOut) => &CYRILLIC_HELDOUT,
        (Script::Arabic, Split::Tuning) => &ARABIC_TUNING,
        (Script::Arabic, Split::HeldOut) => &ARABIC_HELDOUT,
        (Script::Hebrew, Split::Tuning) => &HEBREW_TUNING,
        (Script::Hebrew, Split::HeldOut) => &HEBREW_HELDOUT,
        (Script::Devanagari, Split::Tuning) => &DEVANAGARI_TUNING,
        (Script::Devanagari, Split::HeldOut) => &DEVANAGARI_HELDOUT,
        (Script::Cjk, Split::Tuning) => &CJK_TUNING,
        (Script::Cjk, Split::HeldOut) => &CJK_HELDOUT,
    }
}

static LATIN_TUNING: ProseBank = ProseBank {
    titles: &[
        "Observations on Coastal Cartography",
        "Notes on Mechanical Horology",
        "Elements of Botanical Classification",
    ],
    headings: &["Survey", "Method", "Instruments", "Field Records"],
    sentences: &[
        "Clear typography relies on measured spacing between adjacent glyphs and balanced line heights.",
        "Fifty-five brass instruments were calibrated before the autumn tidal survey began.",
        "Observers verified each coastline profile against earlier trigonometric triangulation sheets.",
        "Careful drafting avoids optical crowding where fine hairlines cross dense hatching.",
        "Diffused daylight revealed subtle elevation contours across the northern limestone ridge.",
        "Archival notebooks preserve reliable figure tables, specimen counts, and barometric readings.",
    ],
    terms: &[
        "Meridian",
        "Theodolite",
        "Barometer",
        "Sextant",
        "Chronometer",
    ],
    long_words: &[
        "counterbalancing",
        "photolithography",
        "interdepartmental",
        "microcrystallography",
    ],
    footnotes: &[
        "Measured at sea level under standard atmospheric pressure.",
        "Cross-checked against the 1894 harbor triangulation register.",
        "Rounded to one decimal place for uniform tabular alignment.",
    ],
    table_headers: ["Region", "Instrument", "Count", "Share"],
    table_span_label: "Measurements",
    total_label: "Combined Total",
    footer_label: "Archival Survey Series",
};

static LATIN_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "Treatise on River Navigation",
        "Catalogue of Mineral Specimens",
        "Manual of Optical Surveying",
    ],
    headings: &["Overview", "Apparatus", "Findings", "Appendix"],
    sentences: &[
        "Highland streams carve narrow basalt channels that shift after every winter thaw.",
        "Quartz prisms disperse parallel beams into sharp spectral bands across darkened chambers.",
        "Inspectors logged bridge clearances, timber grades, and masonry bearings along both banks.",
        "Steady pendulum clocks keep dependable intervals when shielded from rapid thermal drift.",
        "Flint nodules embedded within chalk cliffs mark ancient marine sedimentation layers.",
        "Clean editorial layout separates running marginalia from the main scholarly argument.",
    ],
    terms: &[
        "Azimuth",
        "Plumbline",
        "Refraction",
        "Altimeter",
        "Goniometer",
    ],
    long_words: &[
        "electroplating",
        "thermodynamically",
        "paleogeographical",
        "spectrofluorometry",
    ],
    footnotes: &[
        "Recorded independently by two field teams during dry weather.",
        "Verified with calibrated invar baseline rods.",
        "Compiled from public observatory ledgers.",
    ],
    table_headers: ["Basin", "Specimen", "Samples", "Yield"],
    table_span_label: "Assay Results",
    total_label: "Aggregate",
    footer_label: "Independent Test Monograph",
};

static EUROPEAN_TUNING: ProseBank = ProseBank {
    titles: &[
        "Études sur la typographie européenne",
        "Übersicht über alpine Kartographie",
        "Crónica de navegación atlántica",
    ],
    headings: &["Résumé", "Übung", "Sección", "Przegląd"],
    sentences: &[
        "Le café littéraire réunissait des imprimeurs naïfs et des graveurs d'œuvres soignées.",
        "Die ältere Straße führte über Brücken, Ölquellen und verschneite Gebirgspässe.",
        "¿Qué precisión exige la composición tipográfica en ediciones bilingües de acción rápida?",
        "Gęsta żółć i łódź na rzece tworzą wyraźny test znaków diakrytycznych w druku.",
        "Příliš žluťoučký kůň úpěl ďábelské ódy během podzimní zkoušky písma.",
        "Ångström och ø-tecken kräver noggrann kerning i vetenskapliga tabeller.",
    ],
    terms: &["Façade", "Größe", "Niño", "Łódź", "Ångström"],
    long_words: &[
        "Donaudampfschifffahrtsgesellschaft",
        "anticonstitutionnellement",
        "elektroencefalograficzny",
        "incomprensiblemente",
    ],
    footnotes: &[
        "Vérifié selon les normes typographiques européennes.",
        "Überprüft anhand historischer Messprotokolle.",
        "Incluye caracteres acentuados en seis idiomas.",
    ],
    table_headers: ["Zone", "Élément", "Nombre", "Part"],
    table_span_label: "Données",
    total_label: "Somme totale",
    footer_label: "Cahier Européen",
};

static EUROPEAN_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "Mémoire sur les phares côtiers",
        "Beiträge zur Akustik und Optik",
        "Ensayo de arquitectura vernácula",
    ],
    headings: &["Chapitre", "Abschnitt", "Capítulo", "Rozdział"],
    sentences: &[
        "L'éclair du phare traverse la brume épaisse près de la côte bretonne.",
        "Stürmische Böen prüfen die Belastbarkeit hölzerner Gewölbe im Hochgebirge.",
        "La bóveda acústica refleja cada sílaba con nitidez hacia la galería superior.",
        "Źródła historyczne opisują kształt żagli oraz sposób łączenia dębowych belek.",
        "Vědecký výzkum vyžaduje přesné měření úhlů a důsledné ověření výsledků.",
        "Fjordlandskapet ændrer farve når morgensolen rammer højdedraget.",
    ],
    terms: &["Éclair", "Gewölbe", "Bóveda", "Źródło", "Věda"],
    long_words: &[
        "Geschwindigkeitsbegrenzung",
        "intergouvernementalisation",
        "desoxirribonucleótidos",
        "nieprawdopodobieństwo",
    ],
    footnotes: &[
        "Échantillon indépendant réservé à la validation finale.",
        "Gemessen bei konstanter Raumtemperatur.",
        "Anotación complementaria al margen inferior.",
    ],
    table_headers: ["Région", "Indice", "Valeur", "Taux"],
    table_span_label: "Résultats",
    total_label: "Total général",
    footer_label: "Série de Validation",
};

static GREEK_TUNING: ProseBank = ProseBank {
    titles: &[
        "Ελληνική τυπογραφία και γεωμετρία",
        "Σημειώσεις αστρονομικής παρατήρησης",
        "Αρχές χαρτογράφησης του Αιγαίου",
    ],
    headings: &["Εισαγωγή", "Μέθοδος", "Όργανα", "Συμπεράσματα"],
    sentences: &[
        "Η καθαρή ελληνική στοιχειοθεσία διατηρεί σωστές αποστάσεις ανάμεσα στα γράμματα και τους τόνους.",
        "Οι ναυτικοί χάρτες του αρχιπελάγους βασίζονται σε ακριβείς γωνιακές μετρήσεις.",
        "Κάθε θεώρημα γεωμετρίας συνοδεύεται από σαφείς ορισμούς και αριθμητικά παραδείγματα.",
        "Το παρατηρητήριο κατέγραψε τις θέσεις των αστέρων με σταθερή ακρίβεια.",
        "Η ανάγνωση πολλαπλών στηλών απαιτεί ξεκάθαρη διάταξη παραγράφων.",
    ],
    terms: &["Αλφάβητο", "Γεωμετρία", "Παράλλαξη", "Ορίζοντας", "Κλίμακα"],
    long_words: &[
        "ηλεκτρομαγνητισμός",
        "φωτογραμμετρικός",
        "τριγωνομετρικός",
        "αστροφυσικός",
    ],
    footnotes: &[
        "Υπολογισμός βάσει πρότυπης γεωδαιτικής αναφοράς.",
        "Επαληθεύτηκε από ανεξάρτητες μετρήσεις.",
        "Στρογγυλοποίηση στο πρώτο δεκαδικό ψηφίο.",
    ],
    table_headers: ["Περιοχή", "Όργανο", "Πλήθος", "Ποσοστό"],
    table_span_label: "Μετρήσεις",
    total_label: "Σύνολο",
    footer_label: "Τυπογραφική Σειρά",
};

static GREEK_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "Μελέτη οπτικών οργάνων και φακών",
        "Κλασική μηχανική και ταλαντώσεις",
        "Θαλάσσια ρεύματα της Μεσογείου",
    ],
    headings: &["Θεωρία", "Πείραμα", "Ανάλυση", "Παράρτημα"],
    sentences: &[
        "Οι συγκλίνοντες φακοί εστιάζουν τις παράλληλες ακτίνες σε ένα κοινό σημείο.",
        "Η περιοδική κίνηση του εκκρεμούς εξαρτάται από το μήκος του νήματος.",
        "Τα θαλάσσια ρεύματα μεταφέρουν θερμότητα ανάμεσα στις λεκάνες της θάλασσας.",
        "Οι πίνακες δεδομένων οργανώνουν τις παρατηρήσεις κατά ημερομηνία και βάθος.",
        "Η ακριβής εξαγωγή κειμένου διατηρεί τους ελληνικούς τόνους χωρίς αλλοίωση.",
    ],
    terms: &["Διάθλαση", "Εκκρεμές", "Φάσμα", "Βαθύμετρο", "Πυξίδα"],
    long_words: &[
        "συμβολομετρικός",
        "θερμοδυναμικός",
        "ωκεανογραφικός",
        "μικροσκοπικός",
    ],
    footnotes: &[
        "Δείγμα ελέγχου για την τελική αξιολόγηση ανάγνωσης.",
        "Καταγραφή σε σταθερή θερμοκρασία εργαστηρίου.",
        "Δεδομένα αναφοράς χωρίς εξωτερικές πηγές.",
    ],
    table_headers: ["Σταθμός", "Μέγεθος", "Δείγματα", "Απόδοση"],
    table_span_label: "Αποτελέσματα",
    total_label: "Γενικό Σύνολο",
    footer_label: "Σύνολο Ελέγχου",
};

static CYRILLIC_TUNING: ProseBank = ProseBank {
    titles: &[
        "Типографика и структура документа",
        "Основы практической астрономии",
        "Записки по картографии северных морей",
    ],
    headings: &["Введение", "Методика", "Приборы", "Итоги"],
    sentences: &[
        "Аккуратный кириллический набор сохраняет ровный ритм строк и чёткие межсловные пробелы.",
        "Геодезическая съёмка береговой линии проводилась с помощью оптических теодолитов.",
        "Українські літери ї, є та і перевіряють коректність кодування в таблицях і виносках.",
        "Многоколоночная вёрстка требует точного определения порядка чтения абзацев.",
        "Библиотечные каталоги фиксируют размеры шрифтов, поля страниц и нумерацию разделов.",
    ],
    terms: &["Меридиан", "Теодолит", "Азимут", "Каталог", "Шкала"],
    long_words: &[
        "сельскохозяйственный",
        "электрофотография",
        "высокопроизводительный",
        "кристаллографический",
    ],
    footnotes: &[
        "Измерения приведены к нормальному атмосферному давлению.",
        "Проверено по архивному журналу наблюдений.",
        "Значения округлены до десятых долей.",
    ],
    table_headers: ["Участок", "Прибор", "Число", "Доля"],
    table_span_label: "Показатели",
    total_label: "Итого",
    footer_label: "Архивная серия",
};

static CYRILLIC_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "Очерки по акустике и оптике",
        "Гидрология горных рек",
        "Справочник минералогических образцов",
    ],
    headings: &["Обзор", "Оборудование", "Наблюдения", "Приложение"],
    sentences: &[
        "Горные потоки быстро меняют уровень воды после весеннего таяния снега.",
        "Стеклянная призма раскладывает узкий луч света на чистый непрерывный спектр.",
        "Лабораторный журнал хранит точные показания маятниковых часов и термометров.",
        "Кварцевые кристаллы образуют правильные грани при медленном охлаждении раствора.",
        "Независимая проверка подтверждает порядок чтения сносок и боковых врезок.",
    ],
    terms: &["Спектр", "Маятник", "Кристалл", "Барометр", "Нивелир"],
    long_words: &[
        "гидрометеорологический",
        "спектрофотометрия",
        "термоэлектрический",
        "радиоастрономический",
    ],
    footnotes: &[
        "Контрольный набор для итоговой проверки извлечения текста.",
        "Регистрация выполнена двумя независимыми наблюдателями.",
        "Сводка синтетических данных без внешних загрузок.",
    ],
    table_headers: ["Бассейн", "Образец", "Пробы", "Выход"],
    table_span_label: "Сводка",
    total_label: "Общий итог",
    footer_label: "Контрольная серия",
};

static ARABIC_TUNING: ProseBank = ProseBank {
    titles: &[
        "الطباعة العربية الحديثة وتنظيم الصفحات",
        "مبادئ علم الفلك والهندسة العملية",
        "ملاحظات في رسم الخرائط البحرية",
    ],
    headings: &["مقدمة", "المنهج", "الأدوات", "الخلاصة"],
    sentences: &[
        "تعتمد الطباعة العربية الدقيقة على ترابط الحروف واتجاه القراءة من اليمين إلى اليسار.",
        "سجّل الرصد الفلكي مواقع النجوم بزاوية دقيقة خلال ليالي الخريف الصافية.",
        "يجمع هذا المستند بين النص العربي والأرقام 2026 ورموز القياس ISO بدقة متناسقة.",
        "تساعد الجداول المنظمة والهوامش الواضحة على استخراج النصوص بالترتيب الصحيح.",
        "تحافظ الصفحات متعددة الأعمدة على تسلسل الفقرات دون تداخل بين السطور.",
    ],
    terms: &["الإسطرلاب", "البوصلة", "الخطوط", "المقياس", "الأفق"],
    long_words: &["الاستشعارات", "المتوازيات", "الاختصاصات", "التطبيقات"],
    footnotes: &[
        "تم القياس عند مستوى سطح البحر وفق المعيار القياسي.",
        "مراجعة مستقلة لترتيب القراءة الثنائي الاتجاه.",
        "تقريب القيم إلى منزلة عشرية واحدة.",
    ],
    table_headers: ["المنطقة", "الأداة", "العدد", "النسبة"],
    table_span_label: "القياسات",
    total_label: "المجموع",
    footer_label: "سلسلة الوثائق العربية",
};

static ARABIC_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "دراسة في البصريات وانكسار الضوء",
        "هندسة المياه والقنوات الجبلية",
        "فهرس المعادن والصخور الطبيعية",
    ],
    headings: &["نظرة عامة", "التجربة", "النتائج", "ملحق"],
    sentences: &[
        "يعمل المنشور الزجاجي على تحليل الشعاع الضوئي إلى ألوان الطيف بوضوح تام.",
        "تتدفق الجداول الجبلية عبر صخور البازلت الصلبة بعد ذوبان الثلوج.",
        "تُحفظ السجلات العلمية مع الأرقام 480 والوحدات الدولية لضمان التحقق الدقيق.",
        "يختبر هذا المستند المستقل دقة استخراج النص العربي والفقرات الجانبية.",
        "تبقى الكلمات مرتبة منطقياً من اليمين إلى اليسار في جميع الجداول.",
    ],
    terms: &["المنشور", "الطيف", "البلورة", "المرصد", "الزاوية"],
    long_words: &["الانعكاسات", "الملاحظات", "التحليلات", "القياسات"],
    footnotes: &[
        "عينة اختبار مستقلة لتقييم البوابة السادسة.",
        "تم التسجيل في درجة حرارة ثابتة.",
        "بيانات مرجعية مولّدة آلياً.",
    ],
    table_headers: ["المحطة", "العينة", "القراءات", "الكفاءة"],
    table_span_label: "النتائج",
    total_label: "الإجمالي",
    footer_label: "مجموعة الاختبار",
};

static HEBREW_TUNING: ProseBank = ProseBank {
    titles: &[
        "דפוס עברי מודרני ועימוד מסמכים",
        "יסודות האסטרונומיה והגאומטריה",
        "רשימות במיפוי ימי ומדידות חוף",
    ],
    headings: &["מבוא", "שיטה", "מכשירים", "סיכום"],
    sentences: &[
        "שלום עולם: עימוד עברי תקין שומר על כיוון קריאה מימין לשמאל ועל ריווח אחיד.",
        "מדידות הזווית לאורך קו החוף תועדו בטבלאות מסודרות עם ערכים מדויקים.",
        "המסמך משלב טקסט עברי עם מספרים 2026 ומונחים טכניים כמו PDF בצורה ברורה.",
        "פריסה מרובת טורים והערות שוליים בודקות את סדר הקריאה הלוגי של המנוע.",
        "השוואת פלט החילוץ מול טקסט ייחוס מאתרת היפוך מילים או דילוג על שורות.",
    ],
    terms: &["מצפן", "אופק", "זווית", "קנה מידה", "מצפה"],
    long_words: &["התארגנויות", "הסתברויות", "השתקפויות", "התפתחויות"],
    footnotes: &[
        "נמדד בגובה פני הים בלחץ אטמוספירי תקני.",
        "נבדק מול טבלת כיול עצמאית.",
        "מעוגל לספרה אחת אחרי הנקודה.",
    ],
    table_headers: ["אזור", "מכשיר", "כמות", "אחוז"],
    table_span_label: "מדידות",
    total_label: "סך הכול",
    footer_label: "סדרת מסמכי עברית",
};

static HEBREW_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "מחקר באופטיקה ושבירת אור",
        "הידרולוגיה של נחלי הרים",
        "קטלוג מינרלים וגבישים",
    ],
    headings: &["סקירה", "ניסוי", "ממצאים", "נספח"],
    sentences: &[
        "מנסרה אופטית מפרקת קרן אור מקבילה לספקטרום חד וברור.",
        "נחלים הרריים משנים את ספיקת המים לאחר הפשרת השלגים בחורף.",
        "יומן המעבדה רושם נתוני זמן 150 וטמפרטורה ללא תלות במקורות חיצוניים.",
        "מסמך בדיקה זה שמור להערכה הסופית של דיוק חילוץ הטקסט.",
        "שורות בטבלאות ותיבות צד שומרות על סדר תווים לוגי תקין.",
    ],
    terms: &["מנסרה", "ספקטרום", "גביש", "מטוטלת", "מד גובה"],
    long_words: &["אלקטרומגנטיות", "התבוננויות", "הצטברויות", "התפלגויות"],
    footnotes: &[
        "דגימת מבחן עצמאית לשער השישי.",
        "תועד בטמפרטורת חדר קבועה.",
        "נתוני ייחוס דטרמיניסטיים.",
    ],
    table_headers: ["תחנה", "דגימה", "מדידות", "תשואה"],
    table_span_label: "תוצאות",
    total_label: "סיכום כולל",
    footer_label: "קבוצת מבחן",
};

static DEVANAGARI_TUNING: ProseBank = ProseBank {
    titles: &[
        "देवनागरी मुद्रण कला और पृष्ठ संरचना",
        "खगोल विज्ञान और ज्यामिति के मूल तत्व",
        "तटीय मानचित्रण के व्यावहारिक अभिलेख",
    ],
    headings: &["परिचय", "पद्धति", "उपकरण", "निष्कर्ष"],
    sentences: &[
        "स्पष्ट देवनागरी मुद्रण में मात्राओं और संयुक्ताक्षरों का सही क्रम अत्यंत आवश्यक होता है।",
        "खगोलीय वेधशाला ने स्वच्छ रात्रि में ग्रहों और नक्षत्रों के कोणों को सावधानी से दर्ज किया।",
        "इस दस्तावेज़ में हिंदी पाठ के साथ संख्याएँ 2026 और मानक इकाइयाँ स्पष्ट रूप से व्यवस्थित हैं।",
        "बहुस्तंभ पृष्ठ और पादटिप्पणियाँ पाठ निष्कर्षण के सही पठन क्रम की परीक्षा करती हैं।",
        "सारणियों और पार्श्व टिप्पणियों का क्रम मूल अर्थ को सुरक्षित रखता है।",
    ],
    terms: &["क्षितिज", "दिशासूचक", "कोणमापी", "मानचित्र", "वेधशाला"],
    long_words: &["अंतरराष्ट्रीयकरण", "विश्वविद्यालयों", "प्रयोगशालाओं", "समीक्षात्मक"],
    footnotes: &[
        "समुद्र तल पर मानक वायुदाब के अंतर्गत मापा गया।",
        "स्वतंत्र सर्वेक्षण पंजिका से सत्यापित।",
        "एक दशमलव स्थान तक पूर्णांकित मान।",
    ],
    table_headers: ["क्षेत्र", "उपकरण", "संख्या", "प्रतिशत"],
    table_span_label: "मापन",
    total_label: "कुल योग",
    footer_label: "देवनागरी अभिलेख श्रृंखला",
};

static DEVANAGARI_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "प्रकाशिकी और लेंस सिद्धांत का अध्ययन",
        "पर्वतीय नदियों का जल विज्ञान",
        "खनिज एवं क्रिस्टल नमूनों की सूची",
    ],
    headings: &["अवलोकन", "प्रयोग", "परिणाम", "परिशिष्ट"],
    sentences: &[
        "काँच का प्रिज्म समानांतर प्रकाश किरणों को स्पष्ट वर्णक्रम में विभाजित करता है।",
        "हिम पिघलने के बाद पर्वतीय धाराओं का प्रवाह और वेग दोनों बढ़ जाते हैं।",
        "प्रयोगशाला पुस्तिका में समय 300 और तापमान के सटीक माप सुरक्षित रखे जाते हैं।",
        "यह स्वतंत्र परीक्षण दस्तावेज़ अंतिम पाठ निष्कर्षण मूल्यांकन के लिए निर्धारित है।",
        "सारणी और पार्श्व खंडों में सभी अक्षर अपने तार्किक क्रम में रहते हैं।",
    ],
    terms: &["प्रिज्म", "वर्णक्रम", "क्रिस्टल", "लोलक", "उच्चतामापी"],
    long_words: &["विद्युतचुंबकीय", "ऊष्मागतिकी", "सूक्ष्मदर्शक", "जलवायुविज्ञान"],
    footnotes: &[
        "अंतिम परीक्षण समूह के लिए स्वतंत्र नमूना।",
        "नियत कक्ष तापमान पर अभिलेखित।",
        "स्वचालित रूप से निर्मित संदर्भ पाठ।",
    ],
    table_headers: ["केंद्र", "नमूना", "रीडिंग", "दक्षता"],
    table_span_label: "परीक्षण फल",
    total_label: "महायोग",
    footer_label: "परीक्षण श्रृंखला",
};

static CJK_TUNING: ProseBank = ProseBank {
    titles: &[
        "中文排版与文档结构分析",
        "日本語組版と精密テキスト抽出",
        "한국어 조판과 문서 읽기 순서",
    ],
    headings: &["引言", "方法", "观测记录", "总结"],
    sentences: &[
        "清晰的中文排版依靠均衡的字距、行高以及准确的段落层次结构。",
        "日本語の文書レイアウトでは、漢字と仮名と数字 2026 が自然に混在します。",
        "한국어 문서는 다단 편집과 표 병합 셀에서도 논리적 읽기 순서를 유지해야 합니다.",
        "天文观测记录详细保存了经纬度坐标、气压读数和仪器校准参数。",
        "多栏版面、页脚注释与侧边栏共同检验文本提取引擎的还原精度。",
    ],
    terms: &["子午线", "经纬仪", "分度器", "方位角", "测高仪"],
    long_words: &[
        "高精度光学测量仪器校准规范",
        "多语言混排文档结构解析测试",
        "国際標準化機構文書形式検証",
        "다국어문서구조분석검증체계",
    ],
    footnotes: &[
        "在标准海平面气压条件下测得的数据。",
        "与独立观测日志核对后确认无误。",
        "数值保留一位小数以便表格对齐。",
    ],
    table_headers: ["区域", "仪器", "数量", "占比"],
    table_span_label: "测量统计",
    total_label: "合计",
    footer_label: "东亚文字测试集",
};

static CJK_HELDOUT: ProseBank = ProseBank {
    titles: &[
        "光学棱镜与光谱实验报告",
        "山地河流の水文観測記録",
        "광물 결정 표본 분류 목록",
    ],
    headings: &["概述", "实验装置", "分析结果", "附录"],
    sentences: &[
        "光学玻璃棱镜可将平行白光色散为边界清晰且连续分布的光谱带。",
        "春の雪解けとともに山岳河川の水位と流速は大きく変化します。",
        "실험실 기록부는 진자 시계와 온도계의 정밀 측정값을 150 단위로 보관합니다.",
        "本保留测试集仅用于第六阶段最终文本提取准确率的独立验证。",
        "合并单元格表格与旋转标注在输出纯文本时均应保持正确语序。",
    ],
    terms: &["棱镜", "光谱", "結晶", "진자", "气压计"],
    long_words: &[
        "分光光度测量系统校准实验报告",
        "水文気象観測記録解析標準手順",
        "열역학적평형상태측정실험자료",
        "高解像度画像文字認識評価基準",
    ],
    footnotes: &[
        "仅用于最终验收测试的独立保留样本。",
        "在恒温实验室环境下连续记录。",
        "确定性生成的无外部依赖基准文本。",
    ],
    table_headers: ["测站", "样本", "次数", "效率"],
    table_span_label: "实验结果",
    total_label: "总计",
    footer_label: "独立验证集",
};

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Split>();
    assert_send_sync::<Script>();
    assert_send_sync::<Layout>();
    assert_send_sync::<KnownTextDoc>();
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn generates_exactly_200_deterministic_documents_with_150_tuning_and_50_heldout() {
        let first = build_all();
        let second = build_all();
        assert_eq!(first.len(), 200);
        assert_eq!(first, second);

        let tuning = first
            .iter()
            .filter(|doc| doc.split == Split::Tuning)
            .count();
        let heldout = first
            .iter()
            .filter(|doc| doc.split == Split::HeldOut)
            .count();
        assert_eq!(tuning, 150);
        assert_eq!(heldout, 50);

        let ids: BTreeSet<&str> = first.iter().map(|doc| doc.id.as_str()).collect();
        assert_eq!(ids.len(), 200);
    }

    #[test]
    fn covers_all_scripts_and_layouts_in_both_splits() {
        let docs = build_all();
        for split in [Split::Tuning, Split::HeldOut] {
            let scripts: BTreeSet<Script> = docs
                .iter()
                .filter(|doc| doc.split == split)
                .map(|doc| doc.script)
                .collect();
            let layouts: BTreeSet<Layout> = docs
                .iter()
                .filter(|doc| doc.split == split)
                .map(|doc| doc.layout)
                .collect();
            assert_eq!(scripts.len(), Script::ALL.len(), "split {split:?}");
            assert_eq!(layouts.len(), Layout::ALL.len(), "split {split:?}");
        }
        // First 80 tuning docs cover the complete 8 x 10 Cartesian product.
        let pairs: BTreeSet<(Script, Layout)> = docs[..80]
            .iter()
            .map(|doc| (doc.script, doc.layout))
            .collect();
        assert_eq!(pairs.len(), 80);
    }

    #[test]
    fn emitted_typst_and_ground_truth_are_non_empty_and_well_formed() {
        for doc in build_all() {
            assert!(doc.typst_source.contains("#set page("), "{}", doc.id);
            assert!(doc.typst_source.contains("#set text("), "{}", doc.id);
            assert!(!doc.ground_truth.trim().is_empty(), "{}", doc.id);
            if doc.script.is_rtl() {
                assert!(doc.typst_source.contains("dir: rtl"), "{}", doc.id);
            }
            match doc.layout {
                Layout::TwoColumn => assert!(doc.typst_source.contains("#columns(2"), "{}", doc.id),
                Layout::ThreeColumn => {
                    assert!(doc.typst_source.contains("#columns(3"), "{}", doc.id);
                }
                Layout::MergedTable => {
                    assert!(doc.typst_source.contains("colspan: 2"), "{}", doc.id);
                    assert!(doc.typst_source.contains("rowspan: 2"), "{}", doc.id);
                }
                Layout::Footnotes => assert!(doc.typst_source.contains("#footnote["), "{}", doc.id),
                Layout::Sidebar => assert!(doc.typst_source.contains("#grid("), "{}", doc.id),
                Layout::HyphenatedJustified => {
                    assert!(doc.typst_source.contains("hyphenate: true"), "{}", doc.id);
                    assert!(doc.typst_source.contains("justify: true"), "{}", doc.id);
                }
                Layout::RotatedText => assert!(doc.typst_source.contains("rotate("), "{}", doc.id),
                Layout::MathEquations => {
                    assert!(doc.typst_source.contains("sum_(k=1)"), "{}", doc.id);
                }
                Layout::HeadersFootersLists => {
                    assert!(doc.typst_source.contains("header:"), "{}", doc.id);
                    assert!(doc.typst_source.contains("footer:"), "{}", doc.id);
                }
                Layout::SingleProse => {}
            }
        }
    }

    #[test]
    fn write_all_creates_manifest_and_all_files() {
        let dir = std::env::temp_dir().join(format!("rupdf-known-text-{}", std::process::id()));
        let count = write_all(&dir).expect("write known-text suite");
        assert_eq!(count, 200);
        let manifest = tsv::read(&dir.join("manifest.tsv"), MANIFEST_COLUMNS).expect("manifest");
        assert_eq!(manifest.len(), 200);
        assert!(dir.join("tuning/kt-000.typ").is_file());
        assert!(dir.join("tuning/kt-000.txt").is_file());
        assert!(dir.join("heldout/kt-199.typ").is_file());
        assert!(dir.join("heldout/kt-199.txt").is_file());
        fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }
}
