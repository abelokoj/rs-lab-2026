//! Multi-format 1,000-document soak runner (`rupdf-parity soak`, gate `C-29`).
//!
//! Assembles a stratified suite combining real corpus files (when present) with procedurally
//! synthesized unseen documents across every format supported by `RuPDF`, opens each via
//! `rupdf::Document::from_bytes` under bounded `Limits` and `FontLibrary::bundled()`, queries
//! metadata/outline/page count, renders page 0 at `36 DPI`, and extracts structured text via
//! `rupdf_stext::TextPage` inside `std::panic::catch_unwind`.

use std::fmt::Write as _;
use std::fs;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rupdf::{Document, OpenOptions, RenderConfig};
use rupdf_codec::encode_flate;
use rupdf_codec::image::encode::{jpeg, png, tiff};
use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_core::{CancelToken, Limits};
use rupdf_display::MetadataKey;
use rupdf_font::FontLibrary;
use rupdf_stext::{StextOptions, TextPage};

use crate::run::in_parallel;
use crate::tsv;

/// Default number of stratified documents executed by `rupdf-parity soak`.
const DEFAULT_COUNT: usize = 1_000;
/// Maximum wall-clock time allowed for any single document (`C-29`).
const DOC_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum real corpus file size loaded into the soak suite (32 MiB).
const MAX_CORPUS_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Low-DPI render resolution used during the soak pass.
const SOAK_DPI: f32 = 36.0;
/// Number of distinct procedural multi-format strata.
const STRATA_COUNT: usize = 36;

/// Parsed CLI options for `rupdf-parity soak`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SoakOptions {
    count: usize,
    out_dir: Option<PathBuf>,
}

/// One document scheduled for the soak pass.
#[derive(Debug, Clone)]
struct SoakItem {
    id: String,
    source: String,
    stratum: String,
    hint: String,
    bytes: Vec<u8>,
}

/// Recorded execution result for a single soak document.
#[derive(Debug, Clone)]
struct SoakOutcome {
    id: String,
    source: String,
    stratum: String,
    detected_format: String,
    opened: bool,
    pages: usize,
    outline_items: usize,
    rendered: bool,
    text_extracted: bool,
    panicked: bool,
    timed_out: bool,
    elapsed_ms: u64,
    note: String,
}

/// Runs the multi-format soak suite (`rupdf-parity soak [--count N] [--out-dir DIR]`).
///
/// # Errors
///
/// Fails if CLI arguments are invalid, output files cannot be written, or any document panics
/// or exceeds the 30-second per-document timeout (`C-29`).
pub(crate) fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    let options = parse_args(root, args)?;
    run_with_options(root, &options)
}

fn parse_args(root: &Path, args: &[&str]) -> Result<SoakOptions, String> {
    let mut count = DEFAULT_COUNT;
    let mut out_dir: Option<PathBuf> = None;
    let mut idx = 0_usize;
    while let Some(&word) = args.get(idx) {
        match word {
            "--count" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "expected a document count after --count".to_owned())?;
                count = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --count value '{raw}'"))?;
                if count == 0 {
                    return Err("--count must be at least 1".to_owned());
                }
                idx += 2;
            }
            "--out-dir" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "expected a directory path after --out-dir".to_owned())?;
                let path = Path::new(raw);
                out_dir = Some(if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    root.join(path)
                });
                idx += 2;
            }
            other => return Err(format!("unknown soak option '{other}'")),
        }
    }
    Ok(SoakOptions { count, out_dir })
}

fn run_with_options(root: &Path, options: &SoakOptions) -> Result<(), String> {
    let started = Instant::now();
    let suite = assemble_suite(root, options.count);
    let open_opts = build_soak_open_options();
    let outcomes = in_parallel(&suite, |item| evaluate_item(item, &open_opts));

    if let Some(ref dir) = options.out_dir {
        fs::create_dir_all(dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
        write_report_tsv(&dir.join("soak-report.tsv"), &outcomes)?;
    }

    let total = outcomes.len();
    let opened = outcomes.iter().filter(|row| row.opened).count();
    let rendered = outcomes.iter().filter(|row| row.rendered).count();
    let text_ok = outcomes.iter().filter(|row| row.text_extracted).count();
    let panics: Vec<&SoakOutcome> = outcomes.iter().filter(|row| row.panicked).collect();
    let timeouts: Vec<&SoakOutcome> = outcomes.iter().filter(|row| row.timed_out).collect();
    let max_ms = outcomes.iter().map(|row| row.elapsed_ms).max().unwrap_or(0);

    println!(
        "soak complete: {total} docs in {:.2}s (opened={opened}, rendered={rendered}, \
         text={text_ok}, panics={}, timeouts={}, max={}ms)",
        started.elapsed().as_secs_f64(),
        panics.len(),
        timeouts.len(),
        max_ms
    );

    if let Some(ref dir) = options.out_dir {
        println!(
            "soak report written to {}",
            dir.join("soak-report.tsv").display()
        );
    }

    if !panics.is_empty() || !timeouts.is_empty() {
        let mut detail = String::new();
        for item in panics.iter().take(10) {
            let _ = writeln!(detail, "  PANIC {}: {}", item.id, item.note);
        }
        for item in timeouts.iter().take(10) {
            let _ = writeln!(detail, "  TIMEOUT {}: {}ms", item.id, item.elapsed_ms);
        }
        return Err(format!(
            "soak gate C-29 failed: {} panic(s), {} timeout(s) > {}s\n{detail}",
            panics.len(),
            timeouts.len(),
            DOC_TIMEOUT.as_secs()
        ));
    }

    Ok(())
}

fn build_soak_open_options() -> OpenOptions {
    let mut limits = Limits::default();
    limits.max_decoded_stream = 32 * 1024 * 1024;
    limits.max_bitmap = 32 * 1024 * 1024;
    limits.max_cache = 16 * 1024 * 1024;
    limits.max_depth = 64;
    limits.max_function_samples = 8 * 1024 * 1024;
    limits.max_script_steps = 1_000_000;
    limits.max_script_memory = 16 * 1024 * 1024;
    OpenOptions::new()
        .with_limits(limits)
        .with_fonts(Arc::new(FontLibrary::bundled()))
}

fn assemble_suite(root: &Path, count: usize) -> Vec<SoakItem> {
    let mut items = Vec::with_capacity(count);
    let mut real_paths = Vec::new();
    for dir in [root.join("parity/files"), root.join("target/parity-corpus")] {
        collect_files_recursive(&dir, &mut real_paths);
    }
    real_paths.sort();

    for path in real_paths {
        if items.len() >= count {
            break;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CORPUS_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let hint = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file.bin")
            .to_owned();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map_or_else(|| "bin".to_owned(), str::to_ascii_lowercase);
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        items.push(SoakItem {
            id: format!("corpus-{:04}", items.len()),
            source: rel,
            stratum: format!("corpus-{ext}"),
            hint,
            bytes,
        });
    }

    let mut synth_index = 0_usize;
    while items.len() < count {
        items.push(synthesize_document(synth_index));
        synth_index += 1;
    }

    items
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with('.')
        {
            continue;
        }
        if path.is_dir() {
            collect_files_recursive(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn evaluate_item(item: &SoakItem, open_opts: &OpenOptions) -> SoakOutcome {
    let started = Instant::now();
    let result = panic::catch_unwind(AssertUnwindSafe(|| run_single_document(item, open_opts)));
    let elapsed = started.elapsed();
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let timed_out = elapsed > DOC_TIMEOUT;

    match result {
        Ok(stats) => SoakOutcome {
            id: item.id.clone(),
            source: item.source.clone(),
            stratum: item.stratum.clone(),
            detected_format: stats.detected_format,
            opened: stats.opened,
            pages: stats.pages,
            outline_items: stats.outline_items,
            rendered: stats.rendered,
            text_extracted: stats.text_extracted,
            panicked: false,
            timed_out,
            elapsed_ms,
            note: stats.note,
        },
        Err(payload) => {
            let reason = payload
                .downcast_ref::<&str>()
                .map(|msg| (*msg).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_owned());
            SoakOutcome {
                id: item.id.clone(),
                source: item.source.clone(),
                stratum: item.stratum.clone(),
                detected_format: "panic".to_owned(),
                opened: false,
                pages: 0,
                outline_items: 0,
                rendered: false,
                text_extracted: false,
                panicked: true,
                timed_out,
                elapsed_ms,
                note: sanitize_tsv(&reason),
            }
        }
    }
}

struct DocRunStats {
    detected_format: String,
    opened: bool,
    pages: usize,
    outline_items: usize,
    rendered: bool,
    text_extracted: bool,
    note: String,
}

fn run_single_document(item: &SoakItem, open_opts: &OpenOptions) -> DocRunStats {
    let bytes: Arc<[u8]> = Arc::from(item.bytes.as_slice());
    let doc = match Document::from_bytes(bytes, Some(&item.hint), open_opts) {
        Ok(doc) => doc,
        Err(err) => {
            return DocRunStats {
                detected_format: "-".to_owned(),
                opened: false,
                pages: 0,
                outline_items: 0,
                rendered: false,
                text_extracted: false,
                note: sanitize_tsv(&err.to_string()),
            };
        }
    };

    let detected_format = format!("{:?}", doc.format());
    let _title = doc.metadata(MetadataKey::Title);
    let _author = doc.metadata(MetadataKey::Author);
    let _fmt = doc.metadata(MetadataKey::Format);
    let outline_items = doc.outline().len();
    let pages = doc.page_count();

    let mut rendered = false;
    let mut text_extracted = false;
    let mut note = String::from("ok");

    if pages > 0 && !doc.needs_password() {
        match doc.page(0) {
            Ok(page) => {
                let render_cfg = RenderConfig::for_dpi(SOAK_DPI);
                match page.render(&render_cfg) {
                    Ok(pixmap) => {
                        rendered = pixmap.width() > 0 && pixmap.height() > 0;
                    }
                    Err(err) => {
                        note = sanitize_tsv(&format!("render-err: {err}"));
                    }
                }
                if let Ok(list) = page.display_list() {
                    let cancel = CancelToken::new();
                    match TextPage::from_display_list(&list, &StextOptions::default(), &cancel) {
                        Ok(text_page) => {
                            let _blocks = text_page.blocks().len();
                            text_extracted = true;
                        }
                        Err(err) => {
                            if note == "ok" {
                                note = sanitize_tsv(&format!("text-err: {err}"));
                            }
                        }
                    }
                }
            }
            Err(err) => {
                note = sanitize_tsv(&format!("page0-err: {err}"));
            }
        }
    } else if doc.needs_password() {
        note = "locked".to_owned();
    }

    DocRunStats {
        detected_format,
        opened: true,
        pages,
        outline_items,
        rendered,
        text_extracted,
        note,
    }
}

fn write_report_tsv(path: &Path, outcomes: &[SoakOutcome]) -> Result<(), String> {
    let columns = [
        "id",
        "source",
        "stratum",
        "detected_format",
        "opened",
        "pages",
        "outline_items",
        "rendered",
        "text_extracted",
        "panicked",
        "timed_out",
        "elapsed_ms",
        "note",
    ];
    let rows = outcomes.iter().map(|row| {
        [
            row.id.clone(),
            sanitize_tsv(&row.source),
            row.stratum.clone(),
            row.detected_format.clone(),
            row.opened.to_string(),
            row.pages.to_string(),
            row.outline_items.to_string(),
            row.rendered.to_string(),
            row.text_extracted.to_string(),
            row.panicked.to_string(),
            row.timed_out.to_string(),
            row.elapsed_ms.to_string(),
            sanitize_tsv(&row.note),
        ]
    });
    tsv::write(path, columns, rows)
}

fn sanitize_tsv(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(160));
    for ch in text.chars() {
        if out.len() >= 160 {
            break;
        }
        match ch {
            '\t' | '\r' | '\n' => out.push(' '),
            other => out.push(other),
        }
    }
    out.trim().to_owned()
}

// =========================================================================
// Procedural Multi-Format Document Synthesizer (36 Strata)
// =========================================================================

fn synthesize_document(seed: usize) -> SoakItem {
    let (stratum, ext, bytes) = match seed % STRATA_COUNT {
        0 => ("pdf-multipage", "pdf", synth_pdf_multipage(seed)),
        1 => ("pdf-forms", "pdf", synth_pdf_forms(seed)),
        2 => ("pdf-annotations", "pdf", synth_pdf_annotations(seed)),
        3 => ("pdf-vectors", "pdf", synth_pdf_vectors(seed)),
        4 => ("pdf-image", "pdf", synth_pdf_image(seed)),
        5 => ("pdf-compressed", "pdf", synth_pdf_compressed(seed)),
        6 => ("pdf-encrypted", "pdf", synth_pdf_encrypted(seed)),
        7 => ("pdf-corrupt", "pdf", synth_pdf_corrupt(seed)),
        8 => ("svg", "svg", synth_svg(seed)),
        9 => ("xps", "xps", synth_xps(seed)),
        10 => ("html", "html", synth_html(seed)),
        11 => ("markdown", "md", synth_markdown(seed)),
        12 => ("epub", "epub", synth_epub(seed)),
        13 => ("fb2", "fb2", synth_fb2(seed)),
        14 => ("docx", "docx", synth_docx(seed)),
        15 => ("xlsx", "xlsx", synth_xlsx(seed)),
        16 => ("pptx", "pptx", synth_pptx(seed)),
        17 => ("odt", "odt", synth_odt(seed)),
        18 => ("ods", "ods", synth_ods(seed)),
        19 => ("odp", "odp", synth_odp(seed)),
        20 => ("hwpx", "hwpx", synth_hwpx(seed)),
        21 => ("djvu", "djvu", synth_djvu(seed)),
        22 => ("ofd", "ofd", synth_ofd(seed)),
        23 => ("chm", "chm", synth_chm(seed)),
        24 => ("rtf", "rtf", synth_rtf(seed)),
        25 => ("eml", "eml", synth_eml(seed)),
        26 => ("cbz", "cbz", synth_cbz(seed)),
        27 => ("tar", "tar", synth_tar(seed)),
        28 => ("png", "png", synth_png(seed)),
        29 => ("jpeg", "jpg", synth_jpeg(seed)),
        30 => ("tiff", "tif", synth_tiff(seed)),
        31 => ("gif", "gif", synth_gif(seed)),
        32 => ("bmp", "bmp", synth_bmp(seed)),
        33 => ("pnm", "ppm", synth_pnm(seed)),
        34 => ("webp", "webp", synth_webp(seed)),
        _ => ("avif", "avif", synth_avif(seed)),
    };
    SoakItem {
        id: format!("synth-{seed:04}-{stratum}"),
        source: format!("synthetic:{stratum}:{seed}"),
        stratum: stratum.to_owned(),
        hint: format!("soak_{seed:04}.{ext}"),
        bytes,
    }
}

/// Assembles a spec-valid PDF 1.7 file from 1-indexed indirect object bodies.
fn assemble_pdf(objects: &[Vec<u8>], catalog_id: usize, encrypt_id: Option<usize>) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len() + 1);
    offsets.push(0_usize);
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        let obj_num = idx + 1;
        out.extend_from_slice(format!("{obj_num} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        if !body.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(b"endobj\n");
    }
    let xref_offset = out.len();
    let count = objects.len() + 1;
    out.extend_from_slice(format!("xref\n0 {count}\n0000000000 65535 f \n").as_bytes());
    for &offset in &offsets[1..] {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {count} /Root {catalog_id} 0 R").as_bytes());
    if let Some(enc) = encrypt_id {
        out.extend_from_slice(
            format!(" /Encrypt {enc} 0 R /ID [<0123456789ABCDEF> <0123456789ABCDEF>]").as_bytes(),
        );
    }
    out.extend_from_slice(format!(" >>\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    out
}

fn synth_pdf_multipage(seed: usize) -> Vec<u8> {
    let pages = 2 + (seed % 3);
    let mut objects: Vec<Vec<u8>> = Vec::new();
    // 1: Catalog, 2: Pages, 3: Helvetica font
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    let mut kids = String::new();
    for p in 0..pages {
        let page_id = 4 + p * 2;
        let _ = write!(kids, "{page_id} 0 R ");
    }
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>").into_bytes());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
    for p in 0..pages {
        let content_id = 5 + p * 2;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] \
                 /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        );
        let stream = format!(
            "BT /F1 14 Tf 36 540 Td (Soak Multipage Seed {seed} Page {}) Tj ET\n",
            p + 1
        );
        objects.push(
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()).into_bytes(),
        );
    }
    assemble_pdf(&objects, 1, None)
}

fn synth_pdf_forms(seed: usize) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 36 520 Td (Form Seed {seed}) Tj ET\n");
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R 7 0 R] \
          /DR << /Font << /F1 3 0 R >> >> >> >>"
            .to_vec(),
        b"<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] \
          /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R /Annots [6 0 R 7 0 R] >>"
            .to_vec(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()).into_bytes(),
        format!(
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (Field{seed}) /V (Value {seed}) \
             /Rect [36 460 240 486] /DA (/F1 12 Tf 0 g) /P 4 0 R >>"
        )
        .into_bytes(),
        format!(
            "<< /Type /Annot /Subtype /Widget /FT /Btn /T (Check{seed}) /V /Yes /AS /Yes \
             /Rect [36 420 54 438] /P 4 0 R >>"
        )
        .into_bytes(),
    ];
    assemble_pdf(&objects, 1, None)
}

fn synth_pdf_annotations(seed: usize) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 40 500 Td (Annotated Page {seed}) Tj ET\n");
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R /Outlines 8 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] \
          /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R /Annots [6 0 R 7 0 R] >>"
            .to_vec(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()).into_bytes(),
        format!(
            "<< /Type /Annot /Subtype /Text /Rect [40 460 64 484] \
             /Contents (Note {seed}) /C [1 0.9 0.2] >>"
        )
        .into_bytes(),
        b"<< /Type /Annot /Subtype /Highlight /Rect [40 495 200 515] \
          /QuadPoints [40 515 200 515 40 495 200 495] /C [1 1 0] >>"
            .to_vec(),
        b"<< /Type /Outlines /First 9 0 R /Last 9 0 R /Count 1 >>".to_vec(),
        format!("<< /Title (Section {seed}) /Parent 8 0 R /Dest [4 0 R /Fit] >>").into_bytes(),
    ];
    assemble_pdf(&objects, 1, None)
}

fn synth_pdf_vectors(seed: usize) -> Vec<u8> {
    let r = f32::from((seed % 200) as u8) / 255.0;
    let g = f32::from(((seed.wrapping_mul(37)) % 200) as u8) / 255.0;
    let b = f32::from(((seed.wrapping_mul(73)) % 200) as u8) / 255.0;
    let stream = format!(
        "q {r:.2} {g:.2} {b:.2} rg 40 400 180 120 re f \
         0.1 0.2 0.8 RG 2.5 w [6 3] 0 d 40 360 m 120 420 200 300 340 360 c S Q\n"
    );
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] /Contents 4 0 R >>".to_vec(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()).into_bytes(),
    ];
    assemble_pdf(&objects, 1, None)
}

fn synth_pdf_image(seed: usize) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(8 * 8 * 3);
    for y in 0..8_u8 {
        for x in 0..8_u8 {
            pixels.push(x.wrapping_mul(31).wrapping_add(seed as u8));
            pixels.push(y.wrapping_mul(29));
            pixels.push(x.wrapping_add(y).wrapping_mul(17));
        }
    }
    let compressed = encode_flate(&pixels, 6);
    let mut img_obj = format!(
        "<< /Type /XObject /Subtype /Image /Width 8 /Height 8 /ColorSpace /DeviceRGB \
         /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    )
    .into_bytes();
    img_obj.extend_from_slice(&compressed);
    img_obj.extend_from_slice(b"\nendstream");

    let stream = "q 200 0 0 200 100 300 cm /Im1 Do Q\n";
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] \
          /Resources << /XObject << /Im1 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()).into_bytes(),
        img_obj,
    ];
    assemble_pdf(&objects, 1, None)
}

fn synth_pdf_compressed(seed: usize) -> Vec<u8> {
    let raw = format!(
        "BT /F1 13 Tf 40 520 Td (Compressed Stream Seed {seed}) Tj 0 -18 Td (FlateDecode OK) Tj ET\n"
    );
    let compressed = encode_flate(raw.as_bytes(), 6);
    let mut stm = format!(
        "<< /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    )
    .into_bytes();
    stm.extend_from_slice(&compressed);
    stm.extend_from_slice(b"\nendstream");

    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] \
          /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R >>"
            .to_vec(),
        stm,
    ];
    assemble_pdf(&objects, 1, None)
}

fn synth_pdf_encrypted(seed: usize) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 36 500 Td (Locked {seed}) Tj ET\n");
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] \
          /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R >>"
            .to_vec(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()).into_bytes(),
        b"<< /Filter /Standard /V 2 /R 3 /Length 128 /P -4 \
          /O <00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF> \
          /U <FFEEDDCCBBAA99887766554433221100FFEEDDCCBBAA99887766554433221100> >>"
            .to_vec(),
    ];
    assemble_pdf(&objects, 1, Some(6))
}

fn synth_pdf_corrupt(seed: usize) -> Vec<u8> {
    let mut base = synth_pdf_multipage(seed);
    match seed % 4 {
        0 => {
            let cut = base.len() / 2;
            base.truncate(cut);
        }
        1 => {
            for pos in (16..base.len()).step_by(29) {
                base[pos] ^= 0x5A;
            }
        }
        2 => {
            base.extend_from_slice(b"\n999 0 obj << /Broken [1 2 3 >> endobj\n");
        }
        _ => {
            base = format!("%PDF-1.7\n1 0 obj << /Kids [1 0 R] /Count {seed} >> endobj\n")
                .into_bytes();
        }
    }
    base
}

fn synth_svg(seed: usize) -> Vec<u8> {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"240\" height=\"160\" viewBox=\"0 0 240 160\">\
         <rect x=\"10\" y=\"10\" width=\"220\" height=\"140\" fill=\"#eef4ff\" stroke=\"#2255aa\" stroke-width=\"2\"/>\
         <circle cx=\"{}\" cy=\"80\" r=\"28\" fill=\"#dd5533\"/>\
         <text x=\"24\" y=\"42\" font-size=\"16\">SVG Seed {seed}</text>\
         </svg>",
        60 + (seed % 100)
    )
    .into_bytes()
}

fn synth_xps(seed: usize) -> Vec<u8> {
    let fdseq = br#"<?xml version="1.0" encoding="utf-8"?>
<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">
  <DocumentReference Source="/Documents/1/FixedDocument.fdoc"/>
</FixedDocumentSequence>"#;
    let fdoc = br#"<?xml version="1.0" encoding="utf-8"?>
<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">
  <PageContent Source="/Documents/1/Pages/1.fpage"/>
</FixedDocument>"#;
    let fpage = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <FixedPage xmlns=\"http://schemas.microsoft.com/xps/2005/06\" Width=\"420\" Height=\"595\">\
         <Path Data=\"M 20,20 L 200,20 L 200,120 L 20,120 Z\" Fill=\"#FF336699\"/>\
         <Path Data=\"M 30,{} L 350,180\" Stroke=\"#FF111111\" StrokeThickness=\"2\"/>\
         </FixedPage>",
        140 + (seed % 40)
    );
    build_stored_zip(&[
        ("FixedDocumentSequence.fdseq", fdseq),
        ("Documents/1/FixedDocument.fdoc", fdoc),
        ("Documents/1/Pages/1.fpage", fpage.as_bytes()),
    ])
}

fn synth_html(seed: usize) -> Vec<u8> {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>HTML {seed}</title>\
         <style>body {{ font-family: sans-serif; }} h1 {{ color: #1f4e79; }}</style></head>\
         <body><h1>Soak HTML {seed}</h1><p>Paragraph with <b>bold</b> and <i>italic</i> text.</p>\
         <table><tr><th>Key</th><th>Value</th></tr><tr><td>Seed</td><td>{seed}</td></tr></table>\
         </body></html>"
    )
    .into_bytes()
}

fn synth_markdown(seed: usize) -> Vec<u8> {
    format!(
        "# Soak Markdown {seed}\n\n\
         - Item one for seed `{seed}`\n\
         - Item two with **emphasis**\n\n\
         | Column A | Column B |\n\
         | --- | --- |\n\
         | Alpha | {seed} |\n"
    )
    .into_bytes()
}

fn synth_epub(seed: usize) -> Vec<u8> {
    let container = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    let opf = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <package xmlns=\"http://www.idpf.org/2007/opf\" version=\"2.0\" unique-identifier=\"id\">\
         <metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\
         <dc:title>EPUB Soak {seed}</dc:title><dc:language>en</dc:language>\
         <dc:identifier id=\"id\">urn:uuid:soak-{seed}</dc:identifier></metadata>\
         <manifest><item id=\"ch1\" href=\"ch1.xhtml\" media-type=\"application/xhtml+xml\"/></manifest>\
         <spine><itemref idref=\"ch1\"/></spine></package>"
    );
    let chapter = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>Ch 1</title></head>\
         <body><h1>EPUB Chapter {seed}</h1><p>Synthetic EPUB body paragraph.</p></body></html>"
    );
    build_stored_zip(&[
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/ch1.xhtml", chapter.as_bytes()),
    ])
}

fn synth_fb2(seed: usize) -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <FictionBook xmlns=\"http://www.gribuser.ru/xml/fictionbook/2.0\">\
         <description><title-info><book-title>FB2 Seed {seed}</book-title>\
         <author><first-name>Soak</first-name><last-name>Runner</last-name></author>\
         <lang>en</lang></title-info></description>\
         <body><section><title><p>Chapter 1</p></title><p>FictionBook body {seed}.</p></section></body>\
         </FictionBook>"
    )
    .into_bytes()
}

fn synth_docx(seed: usize) -> Vec<u8> {
    let ct = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
    let doc = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
         <w:body><w:p><w:r><w:t>DOCX Soak Document {seed}</w:t></w:r></w:p></w:body></w:document>"
    );
    build_stored_zip(&[
        ("[Content_Types].xml", ct),
        ("_rels/.rels", rels),
        ("word/document.xml", doc.as_bytes()),
    ])
}

fn synth_xlsx(seed: usize) -> Vec<u8> {
    let ct = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;
    let wb = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
    let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
    let sheet = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
         <sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>Seed</t></is></c>\
         <c r=\"B1\"><v>{seed}</v></c></row></sheetData></worksheet>"
    );
    build_stored_zip(&[
        ("[Content_Types].xml", ct),
        ("xl/workbook.xml", wb),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
    ])
}

fn synth_pptx(seed: usize) -> Vec<u8> {
    let ct = br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  <Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
</Types>"#;
    let pres = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst>
  <p:sldSz cx="9144000" cy="6858000"/>
</p:presentation>"#;
    let pres_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
</Relationships>"#;
    let slide = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <p:sld xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\" \
         xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\">\
         <p:cSld><p:spTree><p:sp><p:txBody><a:bodyPr/><a:p><a:r><a:t>PPTX Slide {seed}</a:t></a:r></a:p>\
         </p:txBody></p:sp></p:spTree></p:cSld></p:sld>"
    );
    build_stored_zip(&[
        ("[Content_Types].xml", ct),
        ("ppt/presentation.xml", pres),
        ("ppt/_rels/presentation.xml.rels", pres_rels),
        ("ppt/slides/slide1.xml", slide.as_bytes()),
    ])
}

fn synth_odt(seed: usize) -> Vec<u8> {
    let manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:media-type="application/vnd.oasis.opendocument.text" manifest:full-path="/"/>
  <manifest:file-entry manifest:media-type="text/xml" manifest:full-path="content.xml"/>
</manifest:manifest>"#;
    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <office:document-content xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
         xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\">\
         <office:body><office:text><text:p>ODT Document {seed}</text:p></office:text></office:body>\
         </office:document-content>"
    );
    build_stored_zip(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text"),
        ("META-INF/manifest.xml", manifest),
        ("content.xml", content.as_bytes()),
    ])
}

fn synth_ods(seed: usize) -> Vec<u8> {
    let manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:media-type="application/vnd.oasis.opendocument.spreadsheet" manifest:full-path="/"/>
  <manifest:file-entry manifest:media-type="text/xml" manifest:full-path="content.xml"/>
</manifest:manifest>"#;
    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <office:document-content xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
         xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" \
         xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\">\
         <office:body><office:spreadsheet><table:table table:name=\"Data\">\
         <table:table-row><table:table-cell><text:p>ODS {seed}</text:p></table:table-cell></table:table-row>\
         </table:table></office:spreadsheet></office:body></office:document-content>"
    );
    build_stored_zip(&[
        (
            "mimetype",
            b"application/vnd.oasis.opendocument.spreadsheet",
        ),
        ("META-INF/manifest.xml", manifest),
        ("content.xml", content.as_bytes()),
    ])
}

fn synth_odp(seed: usize) -> Vec<u8> {
    let manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:media-type="application/vnd.oasis.opendocument.presentation" manifest:full-path="/"/>
  <manifest:file-entry manifest:media-type="text/xml" manifest:full-path="content.xml"/>
</manifest:manifest>"#;
    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <office:document-content xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
         xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" \
         xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\">\
         <office:body><office:presentation><draw:page draw:name=\"Slide1\">\
         <draw:frame><draw:text-box><text:p>ODP Slide {seed}</text:p></draw:text-box></draw:frame>\
         </draw:page></office:presentation></office:body></office:document-content>"
    );
    build_stored_zip(&[
        (
            "mimetype",
            b"application/vnd.oasis.opendocument.presentation",
        ),
        ("META-INF/manifest.xml", manifest),
        ("content.xml", content.as_bytes()),
    ])
}

fn synth_hwpx(seed: usize) -> Vec<u8> {
    let hpf = br#"<?xml version="1.0" encoding="UTF-8"?>
<opf:package xmlns:opf="http://www.idpf.org/2007/opf/">
  <opf:manifest><opf:item id="section0" href="section0.xml" media-type="application/xml"/></opf:manifest>
  <opf:spine><opf:itemref idref="section0"/></opf:spine>
</opf:package>"#;
    let section = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <hs:sec xmlns:hs=\"http://www.hancom.co.kr/hwpml/2011/section\" \
         xmlns:hp=\"http://www.hancom.co.kr/hwpml/2011/paragraph\">\
         <hp:p><hp:run><hp:t>HWPX Soak {seed}</hp:t></hp:run></hp:p></hs:sec>"
    );
    build_stored_zip(&[
        ("mimetype", b"application/hwp+zip"),
        ("Contents/content.hpf", hpf),
        ("Contents/section0.xml", section.as_bytes()),
    ])
}

fn synth_djvu(seed: usize) -> Vec<u8> {
    let mut info = Vec::with_capacity(10);
    info.extend_from_slice(&300_u16.to_be_bytes());
    info.extend_from_slice(&400_u16.to_be_bytes());
    info.push(24);
    info.push(0);
    info.extend_from_slice(&300_u16.to_le_bytes());
    info.push(22);
    info.push(1);

    let txta = format!("(page 0 0 300 400 (word 20 340 160 370 \"DjVuSeed{seed}\"))");
    let info_chunk = iff_chunk(b"INFO", &info);
    let txta_chunk = iff_chunk(b"TXTa", txta.as_bytes());
    let mut body = b"DJVU".to_vec();
    body.extend_from_slice(&info_chunk);
    body.extend_from_slice(&txta_chunk);

    let mut out = b"AT&TFORM".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

fn iff_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len() + 1);
    out.extend_from_slice(id);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    if !payload.len().is_multiple_of(2) {
        out.push(0);
    }
    out
}

fn synth_ofd(seed: usize) -> Vec<u8> {
    let ofd_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <ofd:OFD xmlns:ofd=\"http://www.ofdspec.org/2016\" DocType=\"OFD\" Version=\"1.1\">\
         <ofd:DocBody><ofd:DocInfo><ofd:Title>OFD Seed {seed}</ofd:Title></ofd:DocInfo>\
         <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot></ofd:DocBody></ofd:OFD>"
    );
    let doc_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:PageArea><ofd:PhysicalBox>0 0 210 140</ofd:PhysicalBox></ofd:PageArea>
    <ofd:PublicRes>PublicRes.xml</ofd:PublicRes>
  </ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#;
    let public_res = br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Res xmlns:ofd="http://www.ofdspec.org/2016" BaseLoc="Res">
  <ofd:Fonts><ofd:Font ID="1" FontName="SimSun" FamilyName="SimSun"/></ofd:Fonts>
  <ofd:ColorSpaces><ofd:ColorSpace ID="2" Type="RGB"/></ofd:ColorSpaces>
</ofd:Res>"#;
    let page_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <ofd:Page xmlns:ofd=\"http://www.ofdspec.org/2016\"><ofd:Content><ofd:Layer ID=\"1\" Type=\"Body\">\
         <ofd:TextObject ID=\"2\" Boundary=\"20 20 120 12\" Font=\"1\" Size=\"5\">\
         <ofd:FillColor Value=\"0 0 0\" ColorSpace=\"2\"/>\
         <ofd:TextCode X=\"0\" Y=\"5\">OFD {seed}</ofd:TextCode>\
         </ofd:TextObject></ofd:Layer></ofd:Content></ofd:Page>"
    );
    build_stored_zip(&[
        ("OFD.xml", ofd_xml.as_bytes()),
        ("Doc_0/Document.xml", doc_xml),
        ("Doc_0/PublicRes.xml", public_res),
        ("Doc_0/Pages/Page_0/Content.xml", page_xml.as_bytes()),
    ])
}

fn synth_chm(seed: usize) -> Vec<u8> {
    let topic = format!(
        "<html><head><title>CHM {seed}</title></head>\
         <body><h1>CHM Topic {seed}</h1><p>Uncompressed Section 0 help page.</p></body></html>"
    );
    let path = "/index.html";
    let mut pmgl_entries = Vec::new();
    write_chm_encint(&mut pmgl_entries, path.len() as u64);
    pmgl_entries.extend_from_slice(path.as_bytes());
    write_chm_encint(&mut pmgl_entries, 0);
    write_chm_encint(&mut pmgl_entries, 0);
    write_chm_encint(&mut pmgl_entries, topic.len() as u64);

    let chunk_size = 4096_usize;
    let free_space = (chunk_size - 20 - pmgl_entries.len()) as u32;
    let mut pmgl = Vec::with_capacity(chunk_size);
    pmgl.extend_from_slice(b"PMGL");
    pmgl.extend_from_slice(&free_space.to_le_bytes());
    pmgl.extend_from_slice(&0_u32.to_le_bytes());
    pmgl.extend_from_slice(&(-1_i32).to_le_bytes());
    pmgl.extend_from_slice(&(-1_i32).to_le_bytes());
    pmgl.extend_from_slice(&pmgl_entries);
    pmgl.resize(chunk_size, 0);

    let mut itsp = Vec::with_capacity(84 + chunk_size);
    itsp.extend_from_slice(b"ITSP");
    itsp.extend_from_slice(&1_u32.to_le_bytes());
    itsp.extend_from_slice(&84_u32.to_le_bytes());
    itsp.extend_from_slice(&10_u32.to_le_bytes());
    itsp.extend_from_slice(&(chunk_size as u32).to_le_bytes());
    itsp.extend_from_slice(&2_u32.to_le_bytes());
    itsp.extend_from_slice(&1_u32.to_le_bytes());
    itsp.extend_from_slice(&(-1_i32).to_le_bytes());
    itsp.extend_from_slice(&0_i32.to_le_bytes());
    itsp.extend_from_slice(&0_i32.to_le_bytes());
    itsp.extend_from_slice(&(-1_i32).to_le_bytes());
    itsp.extend_from_slice(&1_u32.to_le_bytes());
    itsp.resize(84, 0);
    itsp.extend_from_slice(&pmgl);

    let dir_offset = 96_u64;
    let dir_len = itsp.len() as u64;
    let content_offset = dir_offset + dir_len;

    let mut itsf = Vec::with_capacity(96);
    itsf.extend_from_slice(b"ITSF");
    itsf.extend_from_slice(&3_u32.to_le_bytes());
    itsf.extend_from_slice(&96_u32.to_le_bytes());
    itsf.extend_from_slice(&1_u32.to_le_bytes());
    itsf.resize(56, 0);
    itsf.extend_from_slice(&0_u64.to_le_bytes());
    itsf.extend_from_slice(&0_u64.to_le_bytes());
    itsf.extend_from_slice(&dir_offset.to_le_bytes());
    itsf.extend_from_slice(&dir_len.to_le_bytes());
    itsf.extend_from_slice(&content_offset.to_le_bytes());

    let mut out = itsf;
    out.extend_from_slice(&itsp);
    out.extend_from_slice(topic.as_bytes());
    out
}

fn write_chm_encint(out: &mut Vec<u8>, mut value: u64) {
    let mut stack = [0_u8; 10];
    let mut count = 0_usize;
    loop {
        stack[count] = (value & 0x7F) as u8;
        value >>= 7;
        count += 1;
        if value == 0 {
            break;
        }
    }
    for idx in (0..count).rev() {
        let mut byte = stack[idx];
        if idx > 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

fn synth_rtf(seed: usize) -> Vec<u8> {
    format!(
        "{{\\rtf1\\ansi\\deff0 {{\\fonttbl {{\\f0 Helvetica;}}}} \
         \\f0\\fs24 \\b RTF Soak {seed}\\b0\\par Hello from synthetic RTF.}}"
    )
    .into_bytes()
}

fn synth_eml(seed: usize) -> Vec<u8> {
    format!(
        "From: sender{seed}@example.org\r\n\
         To: reader@example.org\r\n\
         Subject: EML Soak {seed}\r\n\
         Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         Hello from synthetic email {seed}.\r\n"
    )
    .into_bytes()
}

fn synth_cbz(seed: usize) -> Vec<u8> {
    let page_png = synth_png(seed);
    build_stored_zip(&[("page01.png", &page_png)])
}

fn synth_tar(seed: usize) -> Vec<u8> {
    let payload = synth_pnm(seed);
    build_ustar("page01.ppm", &payload)
}

fn build_ustar(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut header = [0_u8; 512];
    let name_bytes = name.as_bytes();
    let copy_len = name_bytes.len().min(100);
    header[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
    header[100..108].copy_from_slice(b"0000644\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size_octal = format!("{:011o}\0", payload.len());
    header[124..136].copy_from_slice(size_octal.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");

    let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(chk.as_bytes());

    let mut out = Vec::with_capacity(512 + payload.len().next_multiple_of(512) + 1024);
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    let rem = payload.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

fn synth_rgb_image(seed: usize, width: u32, height: u32) -> ImageData {
    let mut image = ImageData::new(
        width,
        height,
        8,
        SampleModel::Rgb,
        AlphaMode::None,
        1024 * 1024,
    )
    .unwrap_or_else(|_| ImageData {
        width,
        height,
        bits_per_component: 8,
        model: SampleModel::Rgb,
        alpha: AlphaMode::None,
        stride: (width as usize) * 3,
        data: vec![0; (width as usize) * (height as usize) * 3],
        icc: None,
        dpi: None,
        orientation: 1,
    });
    for y in 0..height as usize {
        for x in 0..width as usize {
            let off = y * image.stride + x * 3;
            if let Some(px) = image.data.get_mut(off..off + 3) {
                px[0] = ((x * 23 + seed * 7) & 0xFF) as u8;
                px[1] = ((y * 29 + seed * 11) & 0xFF) as u8;
                px[2] = (((x + y) * 19 + seed * 13) & 0xFF) as u8;
            }
        }
    }
    image
}

fn synth_png(seed: usize) -> Vec<u8> {
    let image = synth_rgb_image(seed, 8, 8);
    png(&image).unwrap_or_default()
}

fn synth_jpeg(seed: usize) -> Vec<u8> {
    let image = synth_rgb_image(seed, 8, 8);
    jpeg(&image, 85).unwrap_or_default()
}

fn synth_tiff(seed: usize) -> Vec<u8> {
    let image = synth_rgb_image(seed, 8, 8);
    tiff(&image).unwrap_or_default()
}

fn synth_gif(seed: usize) -> Vec<u8> {
    let r = (seed.wrapping_mul(37) & 0xFF) as u8;
    let g = (seed.wrapping_mul(73) & 0xFF) as u8;
    let b = (seed.wrapping_mul(113) & 0xFF) as u8;
    vec![
        b'G', b'I', b'F', b'8', b'9', b'a', // Header
        1, 0, 1, 0, // 1x1 logical screen
        0x80, 0, 0, // Global color table (2 entries)
        r, g, b, 0xFF, 0xFF, 0xFF, // Palette
        0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, // Image descriptor
        2, // LZW minimum code size
        2, 0x44, 0x01, // Sub-block: clear(4), idx(0), end(5)
        0,    // Block terminator
        0x3B, // Trailer
    ]
}

fn synth_bmp(seed: usize) -> Vec<u8> {
    let width = 4_u32;
    let height = 4_u32;
    let pixel_bytes = (width * height * 3) as usize;
    let total_size = (54 + pixel_bytes) as u32;
    let mut out = Vec::with_capacity(total_size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&total_size.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&54_u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40_u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&24_u16.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835_i32.to_le_bytes());
    out.extend_from_slice(&2835_i32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    for i in 0..(width * height) as usize {
        out.push(((i * 19 + seed) & 0xFF) as u8);
        out.push(((i * 37 + seed * 3) & 0xFF) as u8);
        out.push(((i * 53 + seed * 5) & 0xFF) as u8);
    }
    out
}

fn synth_pnm(seed: usize) -> Vec<u8> {
    let mut out = b"P6\n4 4\n255\n".to_vec();
    for i in 0..16_usize {
        out.push(((i * 17 + seed) & 0xFF) as u8);
        out.push(((i * 31 + seed * 5) & 0xFF) as u8);
        out.push(((i * 47 + seed * 9) & 0xFF) as u8);
    }
    out
}

fn synth_webp(seed: usize) -> Vec<u8> {
    let r = u32::from((seed.wrapping_mul(29) & 0xFF) as u8);
    let g = u32::from((seed.wrapping_mul(59) & 0xFF) as u8);
    let b = u32::from((seed.wrapping_mul(89) & 0xFF) as u8);
    let a = 255_u32;

    let mut bits: Vec<bool> = Vec::new();
    let mut put = |value: u32, count: u32| {
        for bit in 0..count {
            bits.push(((value >> bit) & 1) != 0);
        }
    };
    put(0x2F, 8);
    put(0, 14); // width - 1
    put(0, 14); // height - 1
    put(1, 1); // alpha used
    put(0, 3); // version
    put(0, 1); // no transforms
    put(0, 1); // no color cache
    put(0, 1); // single prefix code group
    for symbol in [g, r, b, a, 0] {
        put(1, 1); // simple code
        put(0, 1); // one symbol
        put(1, 1); // 8-bit symbol
        put(symbol, 8);
    }
    let mut vp8l = vec![0_u8; bits.len().div_ceil(8)];
    for (idx, bit) in bits.into_iter().enumerate() {
        if bit {
            vp8l[idx / 8] |= 1_u8 << (idx % 8);
        }
    }

    let mut chunk = b"VP8L".to_vec();
    chunk.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&vp8l);
    if !vp8l.len().is_multiple_of(2) {
        chunk.push(0);
    }

    let riff_size = (4 + chunk.len()) as u32;
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&chunk);
    out
}

fn synth_avif(seed: usize) -> Vec<u8> {
    let ftyp = isobmff_box(b"ftyp", b"avif\0\0\0\0avifmif1miaf");
    let hdlr = isobmff_full_box(b"hdlr", 0, 0, b"\0\0\0\0pict\0\0\0\0\0\0\0\0\0\0\0\0\0");
    let pitm = isobmff_full_box(b"pitm", 0, 0, &1_u16.to_be_bytes());
    let mut ispe_body = Vec::with_capacity(8);
    ispe_body.extend_from_slice(&4_u32.to_be_bytes());
    ispe_body.extend_from_slice(&4_u32.to_be_bytes());
    let ispe = isobmff_full_box(b"ispe", 0, 0, &ispe_body);
    let ipco = isobmff_box(b"ipco", &ispe);
    let iprp = isobmff_box(b"iprp", &ipco);
    let mut meta_children = Vec::new();
    meta_children.extend_from_slice(&hdlr);
    meta_children.extend_from_slice(&pitm);
    meta_children.extend_from_slice(&iprp);
    let meta = isobmff_full_box(b"meta", 0, 0, &meta_children);
    let mdat_payload = [(seed & 0xFF) as u8, 0x12, 0x00, 0x0A];
    let mdat = isobmff_box(b"mdat", &mdat_payload);

    let mut out = Vec::with_capacity(ftyp.len() + meta.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&meta);
    out.extend_from_slice(&mdat);
    out
}

fn isobmff_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn isobmff_full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.push(((flags >> 16) & 0xFF) as u8);
    body.push(((flags >> 8) & 0xFF) as u8);
    body.push((flags & 0xFF) as u8);
    body.extend_from_slice(payload);
    isobmff_box(kind, &body)
}

/// Builds a valid ZIP archive using stored (method 0) entries with IEEE CRC-32 checksums.
fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len() as u16;

        // Local file header
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0_u16.to_le_bytes()); // flags
        out.extend_from_slice(&0_u16.to_le_bytes()); // stored
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory entry
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20_u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0_u16.to_le_bytes()); // flags
        central.extend_from_slice(&0_u16.to_le_bytes()); // stored
        central.extend_from_slice(&0_u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0_u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0_u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0_u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0_u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0_u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_soak_cli_flags() {
        let root = Path::new("/repo");
        let defaults = parse_args(root, &[]).expect("default soak args");
        assert_eq!(defaults.count, DEFAULT_COUNT);
        assert_eq!(defaults.out_dir, None);

        let custom = parse_args(root, &["--count", "48", "--out-dir", "target/soak"])
            .expect("custom soak args");
        assert_eq!(custom.count, 48);
        assert_eq!(custom.out_dir, Some(root.join("target/soak")));

        assert!(parse_args(root, &["--count", "0"]).is_err());
        assert!(parse_args(root, &["--unknown"]).is_err());
    }

    #[test]
    fn soak_runs_32_stratified_documents() {
        let unique = std::process::id();
        let temp_root = std::env::temp_dir().join(format!("rupdf-soak-unit-{unique}"));
        let out_dir = temp_root.join("out");
        let _ = fs::remove_dir_all(&temp_root);
        fs::create_dir_all(&temp_root).expect("create temp root");

        let out_str = out_dir.to_string_lossy().into_owned();
        run(&temp_root, &["--count", "32", "--out-dir", &out_str])
            .expect("32-doc stratified soak must pass without panics or timeouts");

        let report = fs::read_to_string(out_dir.join("soak-report.tsv")).expect("soak report");
        let data_rows = report
            .lines()
            .skip(1)
            .filter(|line| !line.is_empty())
            .count();
        assert_eq!(data_rows, 32);

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn all_procedural_strata_produce_non_empty_documents() {
        for seed in 0..STRATA_COUNT {
            let item = synthesize_document(seed);
            assert!(
                !item.bytes.is_empty(),
                "stratum {} produced empty bytes",
                item.stratum
            );
        }
    }
}
