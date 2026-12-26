//! Self-contained CI benchmark runner (`rupdf-parity ci-bench`, gate `C-30`).
//!
//! Synthesizes representative multi-page benchmark PDFs (plus up to 3 real PDFs from
//! `parity/files` when present) and benchmarks `rupdf` (binary when built, otherwise in-process
//! `rupdf::Document`) and `mutool` (when available on `PATH`) across `info`, `draw` (`150 DPI`),
//! text extraction, and `clean`, computing median wall-clock milliseconds over 5 runs and writing
//! `ci-bench.tsv` to `--out-dir`.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use rupdf::{Document, OpenOptions, RenderConfig, WriteOptions};
use rupdf_codec::encode_flate;
use rupdf_display::MetadataKey;
use rupdf_font::FontLibrary;
use rupdf_stext::StextOptions;

use crate::cases::FILES;
use crate::tsv;

/// Default number of measured runs per `(fixture, operation)` cell.
const DEFAULT_RUNS: usize = 5;
/// DPI used for the `draw` benchmark operation.
const BENCH_DPI: u32 = 150;
/// Maximum number of leading pages rendered or text-extracted per fixture.
const MAX_BENCH_PAGES: usize = 3;
/// Maximum real corpus PDFs included alongside the synthetic fixtures.
const MAX_CORPUS_PDFS: usize = 3;
/// Maximum corpus PDF size included in the CI benchmark (10 MiB).
const MAX_CORPUS_PDF_BYTES: u64 = 10 * 1024 * 1024;

/// Parsed CLI options for `rupdf-parity ci-bench`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BenchOptions {
    out_dir: PathBuf,
    runs: usize,
}

/// One benchmark PDF fixture on disk.
#[derive(Debug, Clone)]
struct BenchFixture {
    name: String,
    path: PathBuf,
}

/// How `rupdf` is executed during this benchmark run.
#[derive(Debug, Clone)]
enum RupdfRunner {
    Binary(PathBuf),
    InProcess,
}

impl RupdfRunner {
    fn label(&self) -> &'static str {
        match self {
            Self::Binary(_) => "cli",
            Self::InProcess => "in-process",
        }
    }
}

/// One measured benchmark row written to `ci-bench.tsv`.
#[derive(Debug, Clone)]
struct BenchRow {
    fixture: String,
    operation: &'static str,
    rupdf_mode: &'static str,
    runs: usize,
    rupdf_median_ms: f64,
    mutool_median_ms: Option<f64>,
}

/// Runs the CI benchmark suite (`rupdf-parity ci-bench [--out-dir DIR]`).
///
/// # Errors
///
/// Fails if arguments are invalid, benchmark fixtures cannot be written, a benchmarked `rupdf`
/// operation fails, or `ci-bench.tsv` cannot be saved.
pub(crate) fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    let options = parse_args(root, args)?;
    run_with_options(root, &options)
}

fn parse_args(root: &Path, args: &[&str]) -> Result<BenchOptions, String> {
    let mut out_dir = root.join("target/parity");
    let mut runs = DEFAULT_RUNS;
    let mut idx = 0_usize;
    while let Some(&word) = args.get(idx) {
        match word {
            "--out-dir" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "expected a directory path after --out-dir".to_owned())?;
                let candidate = Path::new(raw);
                out_dir = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    root.join(candidate)
                };
                idx += 2;
            }
            "--runs" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| "expected a run count after --runs".to_owned())?;
                runs = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --runs value '{raw}'"))?;
                if runs == 0 {
                    return Err("--runs must be at least 1".to_owned());
                }
                idx += 2;
            }
            other => return Err(format!("unknown ci-bench option '{other}'")),
        }
    }
    Ok(BenchOptions { out_dir, runs })
}

fn run_with_options(root: &Path, options: &BenchOptions) -> Result<(), String> {
    fs::create_dir_all(&options.out_dir)
        .map_err(|err| format!("cannot create {}: {err}", options.out_dir.display()))?;
    let work_dir = options.out_dir.join("ci-bench-work");
    fs::create_dir_all(&work_dir)
        .map_err(|err| format!("cannot create {}: {err}", work_dir.display()))?;

    let fixtures = prepare_fixtures(root, &work_dir)?;
    let rupdf_runner = detect_rupdf_runner(root);
    let mutool_bin = detect_mutool_binary();
    let open_opts = OpenOptions::new().with_fonts(Arc::new(FontLibrary::bundled()));

    println!(
        "ci-bench: {} fixture(s), {} run(s)/op, rupdf={}, mutool={}",
        fixtures.len(),
        options.runs,
        rupdf_runner.label(),
        mutool_bin
            .as_ref()
            .map_or("unavailable", |p| p.to_str().unwrap_or("mutool"))
    );

    let operations: [(&'static str, BenchOp); 4] = [
        ("info", BenchOp::Info),
        ("draw-150dpi", BenchOp::Draw150),
        ("text", BenchOp::Text),
        ("clean", BenchOp::Clean),
    ];

    let mut rows = Vec::with_capacity(fixtures.len() * operations.len());
    for fixture in &fixtures {
        for &(op_name, op) in &operations {
            let rupdf_median_ms = measure_rupdf(
                &rupdf_runner,
                &open_opts,
                fixture,
                op,
                &work_dir,
                options.runs,
            )?;
            let mutool_median_ms = mutool_bin.as_deref().and_then(|bin| {
                measure_cli_tool(bin, false, fixture, op, &work_dir, options.runs).ok()
            });
            rows.push(BenchRow {
                fixture: fixture.name.clone(),
                operation: op_name,
                rupdf_mode: rupdf_runner.label(),
                runs: options.runs,
                rupdf_median_ms,
                mutool_median_ms,
            });
        }
    }

    let tsv_path = options.out_dir.join("ci-bench.tsv");
    write_bench_tsv(&tsv_path, &rows)?;
    print_summary_table(&rows);
    println!("ci-bench report written to {}", tsv_path.display());

    let _ = fs::remove_dir_all(&work_dir);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BenchOp {
    Info,
    Draw150,
    Text,
    Clean,
}

fn detect_rupdf_runner(root: &Path) -> RupdfRunner {
    if let Some(explicit) = env::var_os("RUPDF_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return RupdfRunner::Binary(path);
        }
    }
    let suffix = env::consts::EXE_SUFFIX;
    for candidate in [
        root.join(format!("target/release/rupdf{suffix}")),
        root.join(format!("target/debug/rupdf{suffix}")),
    ] {
        if candidate.is_file() {
            return RupdfRunner::Binary(candidate);
        }
    }
    RupdfRunner::InProcess
}

fn detect_mutool_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = env::var("MUTOOL_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(PathBuf::from("mutool"));

    for candidate in candidates {
        let Ok(output) = Command::new(&candidate)
            .arg("-v")
            .stdin(Stdio::null())
            .output()
        else {
            continue;
        };
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .to_ascii_lowercase();
        if combined.contains("mutool") || combined.contains("mupdf") {
            return Some(candidate);
        }
    }
    None
}

fn prepare_fixtures(root: &Path, work_dir: &Path) -> Result<Vec<BenchFixture>, String> {
    let mut fixtures = Vec::new();

    let synthetic: [(&str, Vec<u8>); 3] = [
        ("synth-text-12p", build_text_benchmark_pdf(12)),
        ("synth-vector-8p", build_vector_benchmark_pdf(8)),
        ("synth-mixed-6p", build_mixed_benchmark_pdf(6)),
    ];
    for (name, bytes) in synthetic {
        let path = work_dir.join(format!("{name}.pdf"));
        fs::write(&path, bytes).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
        fixtures.push(BenchFixture {
            name: name.to_owned(),
            path,
        });
    }

    let corpus_dir = root.join(FILES);
    if corpus_dir.is_dir() {
        let mut pdfs = Vec::new();
        collect_valid_corpus_pdfs(&corpus_dir, &mut pdfs);
        pdfs.sort();
        for path in pdfs.into_iter().take(MAX_CORPUS_PDFS) {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("corpus")
                .to_owned();
            fixtures.push(BenchFixture {
                name: format!("corpus-{stem}"),
                path,
            });
        }
    }

    Ok(fixtures)
}

fn collect_valid_corpus_pdfs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if matches!(name, "damaged" | "encrypted") || name.starts_with('.') {
                continue;
            }
            collect_valid_corpus_pdfs(&path, out);
        } else if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            && let Ok(meta) = fs::metadata(&path)
            && meta.len() > 0
            && meta.len() <= MAX_CORPUS_PDF_BYTES
        {
            out.push(path);
        }
    }
}

fn measure_rupdf(
    runner: &RupdfRunner,
    open_opts: &OpenOptions,
    fixture: &BenchFixture,
    op: BenchOp,
    work_dir: &Path,
    runs: usize,
) -> Result<f64, String> {
    match runner {
        RupdfRunner::Binary(bin) => measure_cli_tool(bin, true, fixture, op, work_dir, runs),
        RupdfRunner::InProcess => measure_in_process(open_opts, fixture, op, runs),
    }
}

fn measure_cli_tool(
    binary: &Path,
    is_rupdf: bool,
    fixture: &BenchFixture,
    op: BenchOp,
    work_dir: &Path,
    runs: usize,
) -> Result<f64, String> {
    let input = fixture.path.to_string_lossy().into_owned();
    let tag = if is_rupdf { "rupdf" } else { "mutool" };
    let ppm_out = work_dir
        .join(format!("{tag}-{}-%d.ppm", fixture.name))
        .to_string_lossy()
        .into_owned();
    let txt_out = work_dir
        .join(format!("{tag}-{}.txt", fixture.name))
        .to_string_lossy()
        .into_owned();
    let clean_out = work_dir
        .join(format!("{tag}-{}-clean.pdf", fixture.name))
        .to_string_lossy()
        .into_owned();
    let dpi_str = BENCH_DPI.to_string();
    let range = format!("1-{MAX_BENCH_PAGES}");

    let args: Vec<String> = match op {
        BenchOp::Info => vec!["info".to_owned(), input],
        BenchOp::Draw150 => {
            let mut cmd = vec![
                "draw".to_owned(),
                "-q".to_owned(),
                "-r".to_owned(),
                dpi_str,
                "-F".to_owned(),
                "ppm".to_owned(),
                "-o".to_owned(),
                ppm_out,
            ];
            if is_rupdf {
                cmd.push("-T".to_owned());
                cmd.push("1".to_owned());
            }
            cmd.push(input);
            cmd.push(range);
            cmd
        }
        BenchOp::Text => vec![
            "draw".to_owned(),
            "-q".to_owned(),
            "-F".to_owned(),
            "txt".to_owned(),
            "-o".to_owned(),
            txt_out,
            input,
            range,
        ],
        BenchOp::Clean => vec!["clean".to_owned(), input, clean_out],
    };

    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let status = Command::new(binary)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|err| format!("failed to run {}: {err}", binary.display()))?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !status.success() {
            return Err(format!(
                "{} exited with {:?} on {} ({op:?})",
                binary.display(),
                status.code(),
                fixture.name
            ));
        }
        samples.push(elapsed_ms);
    }
    Ok(median_ms(&mut samples))
}

fn measure_in_process(
    open_opts: &OpenOptions,
    fixture: &BenchFixture,
    op: BenchOp,
    runs: usize,
) -> Result<f64, String> {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let doc = Document::open_with(&fixture.path, open_opts)
            .map_err(|err| format!("in-process open {} failed: {err}", fixture.name))?;
        match op {
            BenchOp::Info => {
                let _pages = doc.page_count();
                let _title = doc.metadata(MetadataKey::Title);
                let _fmt = doc.metadata(MetadataKey::Format);
                let _outline = doc.outline();
            }
            BenchOp::Draw150 => {
                let limit = doc.page_count().min(MAX_BENCH_PAGES);
                let cfg = RenderConfig::for_dpi(BENCH_DPI as f32);
                for page_idx in 0..limit {
                    let page = doc
                        .page(page_idx)
                        .map_err(|err| format!("page {page_idx} failed: {err}"))?;
                    let pixmap = page
                        .render(&cfg)
                        .map_err(|err| format!("render page {page_idx} failed: {err}"))?;
                    if pixmap.width() == 0 || pixmap.height() == 0 {
                        return Err(format!("empty pixmap for {} page {page_idx}", fixture.name));
                    }
                }
            }
            BenchOp::Text => {
                let limit = doc.page_count().min(MAX_BENCH_PAGES);
                let text_opts = StextOptions::default();
                for page_idx in 0..limit {
                    let page = doc
                        .page(page_idx)
                        .map_err(|err| format!("page {page_idx} failed: {err}"))?;
                    let text_page = page
                        .text(&text_opts)
                        .map_err(|err| format!("text page {page_idx} failed: {err}"))?;
                    let _blocks = text_page.blocks().len();
                }
            }
            BenchOp::Clean => {
                let saved = doc
                    .save_pdf(&WriteOptions::default())
                    .map_err(|err| format!("save_pdf {} failed: {err}", fixture.name))?;
                if saved.is_empty() {
                    return Err(format!("empty clean output for {}", fixture.name));
                }
            }
        }
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(median_ms(&mut samples))
}

fn median_ms(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    match (values.get(mid.wrapping_sub(1)), values.get(mid)) {
        (Some(low), Some(high)) if values.len().is_multiple_of(2) => f64::midpoint(*low, *high),
        (_, Some(high)) => *high,
        _ => 0.0,
    }
}

fn write_bench_tsv(path: &Path, rows: &[BenchRow]) -> Result<(), String> {
    let columns = [
        "fixture",
        "operation",
        "rupdf_mode",
        "runs",
        "rupdf_median_ms",
        "mutool_median_ms",
        "ratio_rupdf_over_mutool",
    ];
    let formatted = rows.iter().map(|row| {
        let (mutool_col, ratio_col) = match row.mutool_median_ms {
            Some(ref_ms) if ref_ms > 0.0 => (
                format!("{ref_ms:.2}"),
                format!("{:.3}", row.rupdf_median_ms / ref_ms),
            ),
            Some(ref_ms) => (format!("{ref_ms:.2}"), "-".to_owned()),
            None => ("-".to_owned(), "-".to_owned()),
        };
        [
            row.fixture.clone(),
            row.operation.to_owned(),
            row.rupdf_mode.to_owned(),
            row.runs.to_string(),
            format!("{:.2}", row.rupdf_median_ms),
            mutool_col,
            ratio_col,
        ]
    });
    tsv::write(path, columns, formatted)
}

fn print_summary_table(rows: &[BenchRow]) {
    println!(
        "{:<24} {:<12} {:>12} {:>12} {:>10}",
        "fixture", "operation", "rupdf(ms)", "mutool(ms)", "ratio"
    );
    let mut ratios = Vec::new();
    for row in rows {
        let (mutool_text, ratio_text) = match row.mutool_median_ms {
            Some(ref_ms) if ref_ms > 0.0 => {
                let ratio = row.rupdf_median_ms / ref_ms;
                ratios.push(ratio);
                (format!("{ref_ms:.2}"), format!("{ratio:.2}x"))
            }
            Some(ref_ms) => (format!("{ref_ms:.2}"), "-".to_owned()),
            None => ("-".to_owned(), "-".to_owned()),
        };
        println!(
            "{:<24} {:<12} {:>12.2} {:>12} {:>10}",
            row.fixture, row.operation, row.rupdf_median_ms, mutool_text, ratio_text
        );
    }
    if !ratios.is_empty() {
        let overall = median_ms(&mut ratios);
        println!("overall median rupdf/mutool ratio: {overall:.2}x");
    }
}

// =========================================================================
// Synthetic Multi-Page Benchmark PDF Generators
// =========================================================================

fn assemble_pdf(objects: &[Vec<u8>], catalog_id: usize) -> Vec<u8> {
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
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {count} /Root {catalog_id} 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}

fn compressed_stream_obj(raw: &[u8]) -> Vec<u8> {
    let compressed = encode_flate(raw, 6);
    let mut obj = format!(
        "<< /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    )
    .into_bytes();
    obj.extend_from_slice(&compressed);
    obj.extend_from_slice(b"\nendstream");
    obj
}

fn build_text_benchmark_pdf(page_count: usize) -> Vec<u8> {
    let mut objects = Vec::with_capacity(4 + page_count * 2);
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    let mut kids = String::new();
    for page in 0..page_count {
        let _ = write!(kids, "{} 0 R ", 5 + page * 2);
    }
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").into_bytes());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>".to_vec());

    for page in 0..page_count {
        let content_id = 6 + page * 2;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        );
        let mut stream = String::new();
        let _ = writeln!(
            stream,
            "BT /F2 16 Tf 54 736 Td (RuPDF CI Benchmark Section {}) Tj ET",
            page + 1
        );
        stream.push_str("BT /F1 10 Tf 54 712 Td 14 TL\n");
        for line in 0..42_usize {
            let _ = writeln!(
                stream,
                "(Page {} Line {:02}: Deterministic typography throughput benchmark payload 0123456789.) Tj T*",
                page + 1,
                line + 1
            );
        }
        stream.push_str("ET\n");
        objects.push(compressed_stream_obj(stream.as_bytes()));
    }
    assemble_pdf(&objects, 1)
}

fn build_vector_benchmark_pdf(page_count: usize) -> Vec<u8> {
    let mut objects = Vec::with_capacity(3 + page_count * 2);
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    let mut kids = String::new();
    for page in 0..page_count {
        let _ = write!(kids, "{} 0 R ", 4 + page * 2);
    }
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").into_bytes());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());

    for page in 0..page_count {
        let content_id = 5 + page * 2;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        );
        let mut stream = String::new();
        let _ = writeln!(
            stream,
            "BT /F1 14 Tf 54 740 Td (Vector Benchmark Page {}) Tj ET",
            page + 1
        );
        for row in 0..16_usize {
            let y = 80 + row * 38;
            let shade = (row as f32) / 18.0;
            let _ = writeln!(
                stream,
                "q {shade:.2} 0.35 0.65 rg 54 {y} 504 22 re f \
                 0.1 0.1 0.1 RG 1.2 w 54 {y} m 220 {} 390 {} 558 {y} c S Q",
                y + 28,
                y.saturating_sub(14)
            );
        }
        objects.push(compressed_stream_obj(stream.as_bytes()));
    }
    assemble_pdf(&objects, 1)
}

fn build_mixed_benchmark_pdf(page_count: usize) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(32 * 32 * 3);
    for y in 0..32_u8 {
        for x in 0..32_u8 {
            pixels.push(x.wrapping_mul(8));
            pixels.push(y.wrapping_mul(8));
            pixels.push(x.wrapping_add(y).wrapping_mul(4));
        }
    }
    let compressed_img = encode_flate(&pixels, 6);
    let mut img_obj = format!(
        "<< /Type /XObject /Subtype /Image /Width 32 /Height 32 /ColorSpace /DeviceRGB \
         /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed_img.len()
    )
    .into_bytes();
    img_obj.extend_from_slice(&compressed_img);
    img_obj.extend_from_slice(b"\nendstream");

    let mut objects = Vec::with_capacity(4 + page_count * 2);
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    let mut kids = String::new();
    for page in 0..page_count {
        let _ = write!(kids, "{} 0 R ", 5 + page * 2);
    }
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").into_bytes());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
    objects.push(img_obj);

    for page in 0..page_count {
        let content_id = 6 + page * 2;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 3 0 R >> /XObject << /Im1 4 0 R >> >> \
                 /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        );
        let mut stream = String::new();
        let _ = writeln!(
            stream,
            "q 180 0 0 180 54 540 cm /Im1 Do Q\n\
             q 0.92 0.95 0.99 rg 260 540 298 180 re f Q\n\
             BT /F1 13 Tf 274 690 Td (Mixed Benchmark Page {}) Tj ET",
            page + 1
        );
        stream.push_str("BT /F1 10 Tf 54 500 Td 14 TL\n");
        for line in 0..24_usize {
            let _ = writeln!(
                stream,
                "(Row {:02}: Raster image + vector panel + compressed text stream.) Tj T*",
                line + 1
            );
        }
        stream.push_str("ET\n");
        objects.push(compressed_stream_obj(stream.as_bytes()));
    }
    assemble_pdf(&objects, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_median_ms_correctly() {
        assert_eq!(median_ms(&mut [9.0, 2.0, 5.0]), 5.0);
        assert_eq!(median_ms(&mut [10.0, 2.0, 4.0, 8.0]), 6.0);
        assert_eq!(median_ms(&mut []), 0.0);
    }

    #[test]
    fn parses_ci_bench_flags() {
        let root = Path::new("/repo");
        let defaults = parse_args(root, &[]).expect("default ci-bench args");
        assert_eq!(defaults.out_dir, root.join("target/parity"));
        assert_eq!(defaults.runs, DEFAULT_RUNS);

        let custom = parse_args(root, &["--out-dir", "target/out", "--runs", "3"])
            .expect("custom ci-bench args");
        assert_eq!(custom.out_dir, root.join("target/out"));
        assert_eq!(custom.runs, 3);
        assert!(parse_args(root, &["--runs", "0"]).is_err());
    }

    #[test]
    fn ci_bench_runs_and_writes_tsv() {
        let unique = std::process::id();
        let temp_root = env::temp_dir().join(format!("rupdf-ci-bench-unit-{unique}"));
        let out_dir = temp_root.join("out");
        let _ = fs::remove_dir_all(&temp_root);
        fs::create_dir_all(&temp_root).expect("create temp root");

        let out_str = out_dir.to_string_lossy().into_owned();
        run(&temp_root, &["--out-dir", &out_str, "--runs", "1"])
            .expect("ci-bench should complete and write ci-bench.tsv");

        let tsv_content =
            fs::read_to_string(out_dir.join("ci-bench.tsv")).expect("ci-bench.tsv exists");
        let lines: Vec<&str> = tsv_content.lines().filter(|l| !l.is_empty()).collect();
        // 1 header + 3 synthetic fixtures * 4 operations = 13 lines
        assert_eq!(lines.len(), 13);
        assert!(lines[0].starts_with("fixture\toperation\trupdf_mode\truns\t"));

        let _ = fs::remove_dir_all(&temp_root);
    }
}
