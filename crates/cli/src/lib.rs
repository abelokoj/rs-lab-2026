//! `MuPDF`-compatible and superset command-line tools (`rupdf` and `muraster`) plus the
//! `mutool run` `JavaScript` scripting host.
//!
//! All 20 `MuPDF` `mutool` subcommands (`draw`, `convert`, `clean`, `extract`, `info`, `pages`,
//! `poster`, `show`, `create`, `merge`, `sign`, `audit`, `bake`, `recolor`, `trim`, `trace`,
//! `grep`, `cmapdump`, `barcode`, `run`) and 3 `RuPDF` superset subcommands (`compare`,
//! `validate`, `ocr`) are exposed through [`run_cli`] and [`run_cli_with_io`], while the
//! streaming/banded printer rasterizer is exposed through [`run_muraster`] and
//! [`run_muraster_with_io`].

#![forbid(unsafe_code)]

mod args;
mod commands;
mod error;
mod muraster;
mod output_fmt;
mod pages;
mod pdf_fmt;
pub mod script;

use std::env;
use std::io;
use std::path::Path;
use std::process::ExitCode;

pub use error::{CliError, CliResult, EXIT_CHECK_FAILED, EXIT_OK, EXIT_RUNTIME, EXIT_USAGE};
pub use output_fmt::RunIo;

/// Process entry point for the `rupdf` (or `mutool`) binary.
///
/// Recognizes `argv[0]` ending in `mutool` (or `mutool.exe`) seamlessly so symlinking or renaming
/// the executable works identically to `MuPDF`'s `mutool`.
pub fn run_process() -> ExitCode {
    let raw_args: Vec<String> = env::args().collect();
    let program = detect_program_name(raw_args.first().map(String::as_str));
    let tail = raw_args.get(1..).unwrap_or(&[]);

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut io_streams = RunIo::new(&mut stdout, &mut stderr, program);

    ExitCode::from(run_cli_with_io(tail, &mut io_streams))
}

/// Process entry point for the `muraster` printer rasterizer binary.
pub fn run_muraster_process() -> ExitCode {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut io_streams = RunIo::new(&mut stdout, &mut stderr, "muraster");

    ExitCode::from(run_muraster_with_io(&raw_args, &mut io_streams))
}

/// Runs the `rupdf` CLI with explicit arguments and returns the exit code (`0..=255`).
#[must_use]
pub fn run_cli(args: &[String]) -> u8 {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut io_streams = RunIo::new(&mut stdout, &mut stderr, "rupdf");
    run_cli_with_io(args, &mut io_streams)
}

/// Runs the `rupdf` CLI against caller-provided stdout/stderr streams and returns the exit code.
pub fn run_cli_with_io(args: &[String], io: &mut RunIo<'_>) -> u8 {
    let mut slice = args;
    while let Some((first, rest)) = slice.split_first() {
        if first == "--json" {
            io.global_json = true;
            slice = rest;
        } else {
            break;
        }
    }

    let Some((first, rest)) = slice.split_first() else {
        let _ = write!(io.stdout, "{}", commands::top_level_usage(&io.program));
        return EXIT_USAGE;
    };
    match commands::dispatch(first, rest, io) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io.stderr, "error: {err}");
            err.exit_code()
        }
    }
}

/// Runs the `muraster` CLI with explicit arguments and returns the exit code (`0..=255`).
#[must_use]
pub fn run_muraster(args: &[String]) -> u8 {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut io_streams = RunIo::new(&mut stdout, &mut stderr, "muraster");
    run_muraster_with_io(args, &mut io_streams)
}

/// Runs the `muraster` CLI against caller-provided stdout/stderr streams and returns the exit code.
pub fn run_muraster_with_io(args: &[String], io: &mut RunIo<'_>) -> u8 {
    match muraster::run(args, io) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io.stderr, "error: {err}");
            err.exit_code()
        }
    }
}

/// Normalizes `argv[0]` so invocations as `mutool` or `mutool.exe` present themselves as `mutool`.
fn detect_program_name(argv0: Option<&str>) -> String {
    let Some(raw) = argv0 else {
        return "rupdf".to_owned();
    };
    let stem = Path::new(raw)
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if stem == "mutool" {
        "mutool".to_owned()
    } else {
        "rupdf".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::Value;

    use super::*;
    use crate::script::{FileAccess, ScriptConfig, run_script};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "rupdf_cli_test_{}_{}_{}",
                label,
                std::process::id(),
                id
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self { path: dir }
        }

        fn file(&self, name: &str) -> String {
            self.path.join(name).to_string_lossy().into_owned()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn exec(args: &[&str]) -> (u8, String, String) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            run_cli_with_io(&owned, &mut io)
        };
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    fn exec_muraster(args: &[&str]) -> (u8, String, String) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = {
            let mut io = RunIo::new(&mut out, &mut err, "muraster");
            run_muraster_with_io(&owned, &mut io)
        };
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    #[test]
    fn argv0_recognizes_mutool_alias() {
        assert_eq!(detect_program_name(Some("/usr/local/bin/mutool")), "mutool");
        assert_eq!(detect_program_name(Some(r"C:\tools\mutool.exe")), "mutool");
        assert_eq!(detect_program_name(Some("rupdf.exe")), "rupdf");
        assert_eq!(detect_program_name(None), "rupdf");
    }

    #[test]
    fn create_then_inspect_transform_compare_validate_pipeline() {
        let tmp = TempDir::new("pipeline");
        let markup_path = tmp.file("page1.txt");
        let pdf_a = tmp.file("a.pdf");
        let pdf_b = tmp.file("b.pdf");
        let cleaned = tmp.file("cleaned.pdf");
        let merged = tmp.file("merged.pdf");
        let baked = tmp.file("baked.pdf");
        let trimmed = tmp.file("trimmed.pdf");
        let recolored = tmp.file("recolored.pdf");
        let poster_pdf = tmp.file("poster.pdf");

        fs::write(
            &markup_path,
            "%%MediaBox 0 0 300 200\n\
             %%Font F1 Helvetica\n\
             0.1 0.2 0.8 rg\n\
             20 20 80 40 re f\n\
             BT /F1 18 Tf 20 140 Td (Hello RuPDF World) Tj ET\n",
        )
        .expect("write markup");

        // 1. create
        let (code, out, err) = exec(&["create", "--json", "-o", &pdf_a, &markup_path]);
        assert_eq!(code, EXIT_OK, "create stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("create json");
        assert_eq!(j["command"], "create");
        assert_eq!(j["pages"], 1);

        // 2. info
        let (code, out, err) = exec(&["info", "--json", &pdf_a]);
        assert_eq!(code, EXIT_OK, "info stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("info json");
        assert_eq!(j["command"], "info");
        assert_eq!(j["pages"], 1);

        // 3. pages
        let (code, out, err) = exec(&["pages", "--json", &pdf_a]);
        assert_eq!(code, EXIT_OK, "pages stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("pages json");
        assert_eq!(j["pages"].as_array().expect("pages arr").len(), 1);

        // 4. show
        let (code, out, err) = exec(&["show", "--json", &pdf_a, "trailer"]);
        assert_eq!(code, EXIT_OK, "show stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("show json");
        assert_eq!(j["command"], "show");

        // 5. clean (-gggg -z)
        let (code, out, err) = exec(&["clean", "-gggg", "-z", "--json", &pdf_a, &cleaned]);
        assert_eq!(code, EXIT_OK, "clean stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("clean json");
        assert_eq!(j["command"], "clean");

        // 6. merge
        let (code, out, err) = exec(&["merge", "--json", "-o", &merged, &pdf_a, &cleaned]);
        assert_eq!(code, EXIT_OK, "merge stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("merge json");
        assert_eq!(j["total_pages"], 2);

        // 7. audit
        let (code, out, err) = exec(&["audit", "--json", &merged]);
        assert_eq!(code, EXIT_OK, "audit stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("audit json");
        assert_eq!(j["command"], "audit");

        // 8. bake / trim / recolor / poster
        let (code, _, err) = exec(&["bake", "--json", &pdf_a, &baked]);
        assert_eq!(code, EXIT_OK, "bake stderr: {err}");
        let (code, _, err) = exec(&["trim", "--json", &pdf_a, &trimmed]);
        assert_eq!(code, EXIT_OK, "trim stderr: {err}");
        let (code, _, err) = exec(&["recolor", "-c", "gray", "--json", &pdf_a, &recolored]);
        assert_eq!(code, EXIT_OK, "recolor stderr: {err}");
        let (code, out, err) = exec(&[
            "poster",
            "-x",
            "2",
            "-y",
            "2",
            "--json",
            &pdf_a,
            &poster_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "poster stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("poster json");
        assert_eq!(j["output_pages"], 4);

        // 9. trace & grep
        let (code, out, err) = exec(&["trace", "--json", &pdf_a]);
        assert_eq!(code, EXIT_OK, "trace stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("trace json");
        assert!(j["stats"]["total"].as_u64().unwrap_or(0) > 0);

        let (code, out, err) = exec(&["grep", "--json", "RuPDF", &pdf_a, &merged]);
        assert_eq!(code, EXIT_OK, "grep stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("grep json");
        assert!(j["total_matches"].as_u64().unwrap_or(0) >= 2);

        // 10. compare (equal => exit 0, different => exit 3)
        let (code, out, err) = exec(&["compare", "--json", &pdf_a, &pdf_a]);
        assert_eq!(code, EXIT_OK, "compare equal stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("compare json");
        assert_eq!(j["equal"], true);

        let markup_b = tmp.file("page2.txt");
        fs::write(
            &markup_b,
            "%%MediaBox 0 0 300 200\n\
             %%Font F1 Helvetica\n\
             BT /F1 18 Tf 20 140 Td (Completely Different Text) Tj ET\n",
        )
        .expect("write markup b");
        let (code, _, err) = exec(&["create", "-o", &pdf_b, &markup_b]);
        assert_eq!(code, EXIT_OK, "create b stderr: {err}");

        let (code, out, _) = exec(&["compare", "--json", &pdf_a, &pdf_b]);
        assert_eq!(code, EXIT_CHECK_FAILED);
        let j: Value = serde_json::from_str(&out).expect("compare diff json");
        assert_eq!(j["equal"], false);

        // 11. validate (structural valid => exit 0; strict PDF/A-2u without output intent => exit 3)
        let (code, out, err) = exec(&["validate", "--json", &pdf_a]);
        assert_eq!(code, EXIT_OK, "validate stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("validate json");
        assert_eq!(j["valid"], true);

        let (code, _, _) = exec(&["validate", "--pdfa", "2u", "--json", &pdf_a]);
        assert_eq!(code, EXIT_CHECK_FAILED);

        // 12. muraster banded PWG output
        let pwg_out = tmp.file("out.pwg");
        let (code, out, err) = exec_muraster(&[
            "-r", "72", "-B", "64", "-F", "pwg", "-s", "5", "--json", "-o", &pwg_out, &pdf_a,
        ]);
        assert_eq!(code, EXIT_OK, "muraster stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("muraster json");
        assert_eq!(j["command"], "muraster");
        assert_eq!(j["pages_rendered"], 1);
        assert!(fs::metadata(&pwg_out).expect("pwg exists").len() > 0);
    }

    #[test]
    fn barcode_encode_and_decode_round_trip() {
        let tmp = TempDir::new("barcode");
        let png_path = tmp.file("qr.png");
        let svg_path = tmp.file("code128.svg");

        let (code, out, err) = exec(&[
            "barcode",
            "-c",
            "RUPDF-PHASE12",
            "-F",
            "qrcode",
            "-s",
            "6",
            "-o",
            &png_path,
            "--json",
        ]);
        assert_eq!(code, EXIT_OK, "barcode encode stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("barcode encode json");
        assert_eq!(j["format"], "qrcode");

        let (code, out, err) = exec(&["barcode", "-d", "--json", &png_path]);
        assert_eq!(code, EXIT_OK, "barcode decode stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("barcode decode json");
        assert_eq!(j["count"], 1);
        assert_eq!(j["barcodes"][0]["text"], "RUPDF-PHASE12");

        let (code, _, err) = exec(&["barcode", "-c", "ABC-123", "-F", "code128", "-o", &svg_path]);
        assert_eq!(code, EXIT_OK, "barcode svg stderr: {err}");
        assert!(fs::read_to_string(&svg_path).expect("svg").contains("<svg"));
    }

    #[test]
    fn js_run_creates_pdf_draws_pixmap_and_extracts_stext() {
        let tmp = TempDir::new("jsrun");
        let out_pdf = tmp.file("scripted.pdf");
        let out_png = tmp.file("drawn.png");

        let script = r#"
            var doc = new PDFDocument();
            var font = doc.addSimpleFont("Helvetica");
            var res = doc.newDictionary();
            var fonts = doc.newDictionary();
            fonts.put("F1", font);
            res.put("Font", fonts);
            var pageObj = doc.addPage([0, 0, 200, 100], 0, res, "BT /F1 16 Tf 10 60 Td (Scripted PDF Text) Tj ET");
            doc.insertPage(-1, pageObj);
            doc.save(scriptArgs[0], "compress");

            var loaded = Document.openDocument(scriptArgs[0]);
            var page = loaded.loadPage(0);
            var stext = page.toStructuredText();
            var txt = stext.asText();

            var pm = new Pixmap(ColorSpace.DeviceRGB, [0, 0, 64, 64], false);
            pm.clear(255);
            var dev = new DrawDevice(Matrix.identity, pm);
            var path = new Path();
            path.rect(8, 8, 48, 48);
            dev.fillPath(path, false, Matrix.identity, ColorSpace.DeviceRGB, [0.9, 0.1, 0.1], 1.0);
            dev.close();
            pm.saveAsPNG(scriptArgs[1]);

            print("PAGES=" + loaded.countPages());
            print("TEXT=" + txt.trim());
            print("PIX=" + pm.getWidth() + "x" + pm.getHeight());
        "#;

        let config = ScriptConfig {
            file_access: FileAccess::AllowedDirs(vec![tmp.path.clone()]),
            script_args: vec![out_pdf.clone(), out_png.clone()],
            ..ScriptConfig::default()
        };
        let outcome = run_script("test.js", script, config).expect("script succeeds");
        assert_eq!(outcome.exit_code, 0);
        assert!(
            outcome.stdout.contains("PAGES=1"),
            "stdout: {}",
            outcome.stdout
        );
        assert!(
            outcome.stdout.contains("Scripted PDF Text"),
            "stdout: {}",
            outcome.stdout
        );
        assert!(
            outcome.stdout.contains("PIX=64x64"),
            "stdout: {}",
            outcome.stdout
        );
        assert!(fs::metadata(&out_pdf).expect("pdf exists").len() > 50);
        assert!(
            fs::read(&out_png)
                .expect("png exists")
                .starts_with(b"\x89PNG")
        );
    }

    #[test]
    fn js_sandbox_blocks_host_file_access() {
        let config = ScriptConfig {
            file_access: FileAccess::Denied,
            ..ScriptConfig::default()
        };
        let err = run_script("blocked.js", r#"read("Cargo.toml")"#, config)
            .expect_err("sandbox must reject read()");
        assert!(
            err.to_string().contains("not allowed"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn cmapdump_compiles_adobe_cmap_to_rust_and_binary() {
        let tmp = TempDir::new("cmapdump");
        let cmap_path = tmp.file("Test-H");
        let rs_out = tmp.file("test_cmap.rs");
        let bin_out = tmp.file("test_cmap.bin");

        fs::write(
            &cmap_path,
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
             /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> def\n\
             /CMapName /Test-H def /WMode 0 def\n\
             1 begincodespacerange <00> <7F> endcodespacerange\n\
             1 begincidrange <20> <7E> 1 endcidrange\n\
             endcmap CMapName currentdict /CMap defineresource pop end end\n",
        )
        .expect("write cmap");

        let (code, _, err) = exec(&["cmapdump", "-F", "rust", "-o", &rs_out, &cmap_path]);
        assert_eq!(code, EXIT_OK, "cmapdump rust stderr: {err}");
        let generated = fs::read_to_string(&rs_out).expect("read rs");
        assert!(generated.contains("CMAP_TEST_H"));

        let (code, _, err) = exec(&["cmapdump", "-F", "bin", "-o", &bin_out, &cmap_path]);
        assert_eq!(code, EXIT_OK, "cmapdump bin stderr: {err}");
        assert!(fs::read(&bin_out).expect("read bin").starts_with(b"RCM1"));
    }
}
