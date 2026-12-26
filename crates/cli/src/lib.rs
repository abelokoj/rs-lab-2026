//! `MuPDF`-compatible and superset command-line tools (`rupdf` and `muraster`) plus the
//! `mutool run` `JavaScript` scripting host.
//!
//! All 20 `MuPDF` `mutool` subcommands (`draw`, `convert`, `clean`, `extract`, `info`, `pages`,
//! `poster`, `show`, `create`, `merge`, `sign`, `audit`, `bake`, `recolor`, `trim`, `trace`,
//! `grep`, `cmapdump`, `barcode`, `run`) and 5 `RuPDF` superset subcommands (`compare`,
//! `validate`, `ocr`, `form`, `attach`) are exposed through [`run_cli`] and [`run_cli_with_io`],
//! while the streaming/banded printer rasterizer is exposed through [`run_muraster`] and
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
    let mut forwarded_global: Vec<String> = Vec::new();
    while let Some((first, rest)) = slice.split_first() {
        if first == "--json" {
            io.global_json = true;
            slice = rest;
        } else if first == "--font-dir" || first == "--cmap-dir" {
            let Some((val, after)) = rest.split_first() else {
                let _ = writeln!(io.stderr, "error: option '{first}' requires an argument");
                return EXIT_USAGE;
            };
            forwarded_global.push(first.clone());
            forwarded_global.push(val.clone());
            slice = after;
        } else if first.starts_with("--font-dir=") || first.starts_with("--cmap-dir=") {
            forwarded_global.push(first.clone());
            slice = rest;
        } else if first == "--job" {
            let Some((job_path, _)) = rest.split_first() else {
                let _ = writeln!(io.stderr, "error: option '--job' requires a file path");
                return EXIT_USAGE;
            };
            return match commands::automation::run_job_json(job_path, io) {
                Ok(code) => code,
                Err(err) => {
                    let _ = writeln!(io.stderr, "error: {err}");
                    err.exit_code()
                }
            };
        } else if let Some(job_path) = first.strip_prefix("--job=") {
            return match commands::automation::run_job_json(job_path, io) {
                Ok(code) => code,
                Err(err) => {
                    let _ = writeln!(io.stderr, "error: {err}");
                    err.exit_code()
                }
            };
        } else {
            break;
        }
    }

    let Some((first, rest)) = slice.split_first() else {
        let _ = write!(io.stdout, "{}", commands::top_level_usage(&io.program));
        return EXIT_USAGE;
    };
    let merged_args: Vec<String>;
    let sub_args: &[String] = if forwarded_global.is_empty()
        || matches!(
            first.as_str(),
            "version" | "-v" | "--version" | "help" | "-h" | "--help"
        ) {
        rest
    } else {
        merged_args = forwarded_global
            .into_iter()
            .chain(rest.iter().cloned())
            .collect();
        &merged_args
    };
    match commands::dispatch(first, sub_args, io) {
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
    let trimmed = raw.trim_end_matches(['/', '\\']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let stem = match base.rfind('.') {
        Some(dot) if dot > 0 => &base[..dot],
        _ => base,
    };
    if stem.eq_ignore_ascii_case("mutool") {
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
        assert_eq!(
            detect_program_name(Some(r"C:\Program Files\Tools\MUTOOL.EXE")),
            "mutool"
        );
        assert_eq!(detect_program_name(Some(r"..\bin\mutool")), "mutool");
        assert_eq!(detect_program_name(Some("rupdf.exe")), "rupdf");
        assert_eq!(detect_program_name(Some(r"C:\tools\rupdf.exe")), "rupdf");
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

    const TEST_SIGNER_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIDJTCCAg2gAwIBAgIUQlxGBRqNWpKscRszPgCP7/5cGhgwDQYJKoZIhvcNAQEL
BQAwHDEaMBgGA1UEAwwRUnVQREYgVGVzdCBTaWduZXIwIBcNMjAwMTAxMDAwMDAw
WhgPMjA5OTEyMzEyMzU5NTlaMBwxGjAYBgNVBAMMEVJ1UERGIFRlc3QgU2lnbmVy
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAt4LgXjuDYIwOzsVfftV7
loPjYUyto8iAiDpqNUs69xuLwRwBsbXbGSjnmMRnG+vag7rJWkK5QeDAq4k21vl1
iuf5ysvrOCOgUJuiITvgWH+T8Z5MxacR/el8VleoitJXjsLGrNSfiouX11Kp5pjT
gNToyayVGViggl/e6jdDiDHG9J6iNDOm8sSocHrSHQzxv6R50gkaoV/fiENO0ym/
KqFVu/vexcFo4g2TBq0y6TytRNDjUhscyibGG5YKac8P6qDtJhuh4GrZMyNrJedg
e3fimH/tfubj5UcBhgnXJ70l9dwvcpLEO3V45O5D74rY+XHOJQHZg80w3WX8995a
/wIDAQABo10wWzAdBgNVHQ4EFgQUUZQ2iScrMOu2xVuKhMDZ0fLojyIwHwYDVR0j
BBgwFoAUUZQ2iScrMOu2xVuKhMDZ0fLojyIwDAYDVR0TBAUwAwEB/zALBgNVHQ8E
BAMCAcYwDQYJKoZIhvcNAQELBQADggEBAFAls1BYhyAnL5qSIqJRbORp9sRtCLi/
zoBzBOGKP6Du2Sa0wONMVLPV1KhggXnt9K4uPDqSgfE1TPLrMJjkJ1BUWkpfR+88
SN5IcBNGl7M1yPNRntyJFsEyrNWV6f/4otCWuhHFRvLNM+wuHBaDhANf7nQwLB+D
BPzZm530j1Qk305JTHjMcNcckkQ8FSnML21/JeTfU6ZRfjP82DhQXl/9f/rh1ElI
53j7nUHb+tlbms+xkeymD/Z7FyamsZDonFuNrPXJwMsCPlwrVBg9ikHzBkYGFkvb
4MlSbobjoCqZ+RDooFeesC0oX1bs3pXmL5BXWlVMFLHIDK25gLw7Zss=
-----END CERTIFICATE-----
";

    const TEST_OTHER_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIDHTCCAgWgAwIBAgIUN6FI3+7nDESu8nATUp5AckcvdW0wDQYJKoZIhvcNAQEL
BQAwGDEWMBQGA1UEAwwNT3RoZXIgUm9vdCBDQTAgFw0yMDAxMDEwMDAwMDBaGA8y
MDk5MTIzMTIzNTk1OVowGDEWMBQGA1UEAwwNT3RoZXIgUm9vdCBDQTCCASIwDQYJ
KoZIhvcNAQEBBQADggEPADCCAQoCggEBAL15NPBlQIWO1XUIVA9SPRfuG2EZoYxk
dpuEv/vbyvhb+n7SftCdsSQOmMpBEv7Bq5nTpqEeqZU7zhjrrDiD9Rx2Bpaf7DSI
jH/7w6n84W8TPyZb+VThjwf3Z64ofmmf2HzYEsULL87fp/TQZdm2DfwA2kEcWN8E
uLNAdjX7yOmeTiC6Boih/EINh57oYfPhMna+maAXVmX1bMbqT0U4kSQnUP9xnfhc
mRSLhwRoiDQYUDZ2lRT6Hi71ZCG0PPkXlziQfALUNzbeAADR5JgqaMuEHOI2gcFr
uWmm2kDDSrvAHFLMFGM2HR7rNurCw7VFSrOBhYLacBlrdqP5v9gOVkcCAwEAAaNd
MFswHQYDVR0OBBYEFMv7Edyoy69e1tJyaZKzlC7p0PiOMB8GA1UdIwQYMBaAFMv7
Edyoy69e1tJyaZKzlC7p0PiOMAwGA1UdEwQFMAMBAf8wCwYDVR0PBAQDAgEGMA0G
CSqGSIb3DQEBCwUAA4IBAQAtSOVAw0cP9Doz7WctKIV7aVzai7xpRfPJS0m9XyuP
Nqf8OcOLMxFZvYjHOZ3slElha65twuVdwx1mk5VCoI6Tt9+NpRzIs6fgLV2R60I0
QxndpADC7NQPDn5fbE0mf9vNeIrhmhQ/2QzUDvx1pAfs09PwPF8woJcUx7dJLSSJ
38VhcrsylU9YZizKuo7T4pbiM914ilBQ6nUIlA2F2eJOO3saNf0ksmj2XY+cKijC
wxE+HjxiAtUTOy9LZhjLy7pKaQOk9ZT8twfLm3c3umZBQWZFGKijr/y0753xE0tH
swq/AjzgMM+J8iPjEXzC4LVrF+6zryH76tCYVJjfsljk
-----END CERTIFICATE-----
";

    const TEST_SIGNER_PFX_B64: &str = "\
MIIKDwIBAzCCCcUGCSqGSIb3DQEHAaCCCbYEggmyMIIJrjCCBBoGCSqGSIb3DQEHBqCCBAswggQHAgEAMIIEAAYJKoZIhvcNAQcBMF8GCSqGSIb3DQEFDTBSMDEGCSqGSIb3DQEFDDAkBBA+pm/IBDDE+Q7XOn3BbENBAgIIADAMBggqhkiG9w0CCQUAMB0GCWCGSAFlAwQBKgQQruSDG65GKxmiZniytQPUYoCCA5C6rEkktoRqZ2bLWPrkfyVJ7eB7OwriNiCRDc/zqmfwBP+L004Ag+CEWFCRNBYKk1WBzZXlH/1TeF2cTPBJlyv5RaCeb7373EUhRZ6xB/ZuLk87H2Wp8j0pBtJ4a12jX1REi8QhZ9YunGW7gzf2vLesOlJiQtNk95QOvsgY0iD/ClBNAeaSLXBf38KrDc/ztjmbeFDP//JX/QXH7CLfsPZ7FAtExuC8jh1wT0BrzVkLOhwfKY74NRfUu/rsJ2APSudrsLheJBiSVia2sZrQ0cLjJIH1hMrZKiN7Sg5j/kp7s82J9csggDzP12jbMnvGN8cPM9iQGbKNkeDmq7nF0wQwlspfjL+yKESWB8WkQeZ9dNaqothNRTtmHRI+ZQZStbpfriFSF2dNGBlOgYC3ta/0QIZjBDuXN4K7Yv5HRKSei6gAGEQ2e1DWKQhrBt3uziU6IuV6myGPrOannoSuARgaT69YLpbpcj3UAGsY+g7TFZXH/CBpXWk/ztKgmLzrC4s7qu6tei6Te36Z9Rcr04esK0driMwMcJPxayX4W5QfREw+ItVenTIMUcoEqflK4AnQ/8t8TbsnMrFMtPW7xRhNsgUJ97yCH+vR0uhxtYB42jn/Xtlho8PcZF86jg+3YFL/iTGkRAG4KKeCEYm5RrI+vGll7BeGC+TwcwYAxESNdH52iKps34KNubGKwFozLohu9anaK7t5+KjEYp5XadZjgKlc/RX2k2tIV3s7RUiW5HtPCg3VzT/jHEc3+14LZhTDGGXeRY1PTWHYjRBiXUAM/9cm++dbl6gnR5KyPFe3c315ESNtEY+OCk2FCi9A7LaTMd+XBIe/+vnrqrrpCFcsNFtvFbnXvh7BtXR4IumaqgHffK+dgKkBrUC/BWpfsG7Hiv8Olq2vrV/rBmszMcBsXk9S8v620hF4hbJxHowq9OjlFCZ1JFv4rHUsdlv2brXqqwgD6fScYfbQt0U7aMUeGmePzLl3Y5pFOGf6VEE3DnGRlNBwY8SqUh+iiLPYaA0QcEY2EbfZy5r36McpyCdISi1Dny3N+mJe2mlIAErp0JwzZz/f2YgqppdXYldANM2C6KhyWHmlYPd16vKC+lj0ODOEd30xBHpPtxhxpmFM5B0qsFNyzLD12bdmiOkkoCRWGkugvCBwVSU1Ui/6S84mxRj0ECol8mR/fArK4EH/+B0RhHFzhiS+/mFwWU93XJYwggWMBgkqhkiG9w0BBwGgggV9BIIFeTCCBXUwggVxBgsqhkiG9w0BDAoBAqCCBTkwggU1MF8GCSqGSIb3DQEFDTBSMDEGCSqGSIb3DQEFDDAkBBCaOVd7313YYYd31Ikkdh8fAgIIADAMBggqhkiG9w0CCQUAMB0GCWCGSAFlAwQBKgQQw5amqM7rSEKPPOkmdI9oIQSCBNBxpN+T3XSiaDWyhJIzXT1Dr85ZhO+iEain+nQHEf/pvGxa9Xhg7oM5JevhT5SfXCFbX7YF6tq/E62DLmI6Qng5mT4+w9MyFNi3mS4z3mIHa4GE8SESr/ES1Q+NiImUMFHO4OXI/cJnMIIOnj7kqc++eNSh4MQGJkGguQ3G381LIvi3qIpCS2bOcfFR1ky4+mX37BNbJLdFN1al+hmPtYEwAsH4kaV4RfqdEhlZxZ1j8F22Lyw175ZuN7bnlQ/ifixF2CqfVeuPW116t1Gu6mYwFlGSQP4H3R1BfWKN6V/ugeZRGAtJIuo3cp9wDIWxX+/r/V3msRLZKvcBtt5MwrOksxo9n5fcFSuYV1ZZa8z5n5+NDOBafEJQiQhfcRRTtTxvWUHmqnHUt9UkF5Z3BPXsNK/qY+XpG7iTWom8/F1gkoINuIqz4D10066ZCs18f6gvDFZvFLdSBj+rZ7WE+AgBCYpQKEFzNmS+dkeQMF0nqobYqW8i3KEQ7tBADoqzz+fjYr8T/a+GFgClFBei5BRPEF2Nzgk2NSZd+FdI1+HljoW8Z78K0WXkT90TIp9Nz/KNfsMK7OlUa2Y4uFwlA/5wBK4e0KY9LMtajntiCUdHQhTzFjXouSGRSiaWYCPnMzBzXdYuoUt6J8HcVUX4m779rIIoOSQT5RcjoHUK/SGfRd20li65UAc6Nkh3HOS3K+W3/xFBvXaZVPzVQDygIN0nIB9yXs6V15Gz5WJmQ5XgfBZ3d3lHCsEkDahssadIs6US5BIXjMQLAPPBtwIZdDpfEQJEFPgkrHIcDsq4qQoChcy3VRVDNVBDTRvGl3Wv5ozv0fKznTZM3qfj/VfZGIU60fRzD7RiXo2yylEIBh0hRJitiFIdS1jN6la+FIFI4VlhR3CP6EL2YRlDivT5JOM5hoAyefkKx4FelQOK3TTN84tk6a68zPqyl6FIiJk8DOrnA5JeruuJ4imnYgtnb/vhBUJGDKkDvZ79Y0UrLxHj6946jfWWHKbDayztNE8KEf8V+KPR8PUMulkOMR7dgzi74RbjW4S9rW2aKqLLExl+vD2SGPd5059jDg2Sv1Ot+uXpS3taQiUV7WAMcLQmXjwE2qu+rw66t5YQV7DuF3AY/Wqh6rHoYvAKOVxuKfIZw5jghflnXHsw2p7eus+8W1465PiAA82LnxTSowkrtd0LUUwAp45t5w7Ue4+rxS6e9NYIczGzukWIuX9UN3oBwywYpyVeGjeDZlOejEe590qF82fQyZA5TbSbJ6ItkxIB3VFLa79qdqZRm13tOtEH7FdQBSnZichChrL8MSqSsD9WaU9/XZ+hTcm2Z1YmXy9Dzv+pAADQ5cENFXQFVrMu/Das2C90T2dpx4iP8Y6+CP97M0V3Vl9CZBh4ZS5gtIDO9bP6MkrSKHQvYvl799jI7/3kjUSgq5QO2G68gkj+iOO3492AFbjT/TAsECPeeZLf4HB2EUnWv/yuz/ojITPBwyOthfdhGeaMdsBA1rwbQtL7v53uYyv2kNGExqDJz8cY/WR98ke2xj04ropG8gNQlBu+uiPsIVjeYX7lvsbPhsPUGT3sGVxeWRgKlEX/fGno44I4GmoKDk5B2mJg2OdNdl2JfuB/28XS4X9OdOBHlRvWjzElMCMGCSqGSIb3DQEJFTEWBBTpQu1pwzxkk5T3KLg+f0p2vFPwyjBBMDEwDQYJYIZIAWUDBAIBBQAEILsiSlsKCig+gYBbpTKosWFOUIA+xlNnF89vX8ERv6yMBAjMAJAbFpzenAICCAA=";

    fn decode_base64_test(input: &str) -> Vec<u8> {
        fn val(b: u8) -> Option<u32> {
            match b {
                b'A'..=b'Z' => Some(u32::from(b - b'A')),
                b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
                b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        }
        let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        let mut out = Vec::with_capacity(clean.len() * 3 / 4);
        for chunk in clean.chunks(4) {
            if chunk.len() < 2 {
                break;
            }
            let a = val(chunk[0]).expect("b64");
            let b = val(chunk[1]).expect("b64");
            out.push(((a << 2) | (b >> 4)) as u8);
            if chunk.len() > 2 && chunk[2] != b'=' {
                let c = val(chunk[2]).expect("b64");
                out.push((((b & 0x0F) << 4) | (c >> 2)) as u8);
                if chunk.len() > 3 && chunk[3] != b'=' {
                    let d = val(chunk[3]).expect("b64");
                    out.push((((c & 0x03) << 6) | d) as u8);
                }
            }
        }
        out
    }

    /// Builds a minimal valid `TrueType` font file containing `.notdef` and `'A'` (solid rectangle).
    fn build_minimal_ttf(family: &str) -> Vec<u8> {
        fn pad4(mut v: Vec<u8>) -> Vec<u8> {
            while v.len() % 4 != 0 {
                v.push(0);
            }
            v
        }
        fn checksum(data: &[u8]) -> u32 {
            data.chunks(4).fold(0_u32, |acc, chunk| {
                let mut w = [0_u8; 4];
                w[..chunk.len()].copy_from_slice(chunk);
                acc.wrapping_add(u32::from_be_bytes(w))
            })
        }

        // glyf: glyph 0 empty, glyph 1 simple square contour (100,0)-(700,700)
        let mut glyf1 = Vec::new();
        glyf1.extend_from_slice(&1_i16.to_be_bytes()); // numberOfContours
        for v in [100_i16, 0, 700, 700] {
            glyf1.extend_from_slice(&v.to_be_bytes());
        }
        glyf1.extend_from_slice(&3_u16.to_be_bytes()); // endPtsOfContours[0] = 3
        glyf1.extend_from_slice(&0_u16.to_be_bytes()); // instructionLength = 0
        glyf1.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]); // 4 on-curve points, 16-bit deltas
        for dx in [100_i16, 600, 0, -600] {
            glyf1.extend_from_slice(&dx.to_be_bytes());
        }
        for dy in [0_i16, 0, 700, 0] {
            glyf1.extend_from_slice(&dy.to_be_bytes());
        }
        let glyf1 = pad4(glyf1);
        let mut loca = Vec::new();
        for off in [0_u16, 0, (glyf1.len() / 2) as u16] {
            loca.extend_from_slice(&off.to_be_bytes());
        }

        // head (54 bytes)
        let mut head = Vec::new();
        head.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        head.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        head.extend_from_slice(&0_u32.to_be_bytes()); // checkSumAdjustment
        head.extend_from_slice(&0x5F0F_3CF5_u32.to_be_bytes());
        head.extend_from_slice(&0x000B_u16.to_be_bytes());
        head.extend_from_slice(&1000_u16.to_be_bytes()); // unitsPerEm
        head.extend_from_slice(&[0_u8; 16]); // created, modified
        for v in [0_i16, 0, 700, 700] {
            head.extend_from_slice(&v.to_be_bytes());
        }
        head.extend_from_slice(&0_u16.to_be_bytes()); // macStyle
        head.extend_from_slice(&8_u16.to_be_bytes()); // lowestRecPPEM
        head.extend_from_slice(&2_i16.to_be_bytes());
        head.extend_from_slice(&0_i16.to_be_bytes()); // short loca
        head.extend_from_slice(&0_i16.to_be_bytes());

        // hhea (36 bytes)
        let mut hhea = Vec::new();
        hhea.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        for v in [800_i16, -200, 0] {
            hhea.extend_from_slice(&v.to_be_bytes());
        }
        hhea.extend_from_slice(&800_u16.to_be_bytes());
        hhea.extend_from_slice(&[0_u8; 22]);
        hhea.extend_from_slice(&2_u16.to_be_bytes()); // numberOfHMetrics = 2

        // hmtx (2 glyphs * 4 bytes)
        let mut hmtx = Vec::new();
        hmtx.extend_from_slice(&500_u16.to_be_bytes());
        hmtx.extend_from_slice(&0_i16.to_be_bytes());
        hmtx.extend_from_slice(&800_u16.to_be_bytes());
        hmtx.extend_from_slice(&100_i16.to_be_bytes());

        // maxp (version 1.0, 32 bytes)
        let mut maxp = Vec::new();
        maxp.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        maxp.extend_from_slice(&2_u16.to_be_bytes()); // numGlyphs = 2
        maxp.extend_from_slice(&4_u16.to_be_bytes()); // maxPoints
        maxp.extend_from_slice(&1_u16.to_be_bytes()); // maxContours
        maxp.extend_from_slice(&[0_u8; 22]);

        // cmap format 4 mapping 'A' (0x0041) -> glyph 1
        let mut sub4 = Vec::new();
        let seg_count_x2: u16 = 4;
        sub4.extend_from_slice(&4_u16.to_be_bytes());
        sub4.extend_from_slice(&32_u16.to_be_bytes());
        sub4.extend_from_slice(&0_u16.to_be_bytes());
        sub4.extend_from_slice(&seg_count_x2.to_be_bytes());
        sub4.extend_from_slice(&4_u16.to_be_bytes());
        sub4.extend_from_slice(&1_u16.to_be_bytes());
        sub4.extend_from_slice(&0_u16.to_be_bytes());
        // endCount: 0x0041, 0xFFFF
        sub4.extend_from_slice(&0x0041_u16.to_be_bytes());
        sub4.extend_from_slice(&0xFFFF_u16.to_be_bytes());
        sub4.extend_from_slice(&0_u16.to_be_bytes()); // reservedPad
        // startCount: 0x0041, 0xFFFF
        sub4.extend_from_slice(&0x0041_u16.to_be_bytes());
        sub4.extend_from_slice(&0xFFFF_u16.to_be_bytes());
        // idDelta: 1 - 65 = -64, 1
        sub4.extend_from_slice(&(-64_i16).to_be_bytes());
        sub4.extend_from_slice(&1_i16.to_be_bytes());
        // idRangeOffset: 0, 0
        sub4.extend_from_slice(&0_u16.to_be_bytes());
        sub4.extend_from_slice(&0_u16.to_be_bytes());

        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0_u16.to_be_bytes());
        cmap.extend_from_slice(&1_u16.to_be_bytes());
        cmap.extend_from_slice(&3_u16.to_be_bytes());
        cmap.extend_from_slice(&1_u16.to_be_bytes());
        cmap.extend_from_slice(&12_u32.to_be_bytes());
        cmap.extend_from_slice(&sub4);

        // name table (IDs 1, 2, 4, 6)
        let records = [(1_u16, family), (2, "Regular"), (4, family), (6, family)];
        let mut name_tbl = Vec::new();
        let mut str_pool = Vec::new();
        name_tbl.extend_from_slice(&0_u16.to_be_bytes());
        name_tbl.extend_from_slice(&(records.len() as u16).to_be_bytes());
        name_tbl.extend_from_slice(&(6 + 12 * records.len() as u16).to_be_bytes());
        for (name_id, val) in records {
            let start = str_pool.len() as u16;
            for u in val.encode_utf16() {
                str_pool.extend_from_slice(&u.to_be_bytes());
            }
            let len = (str_pool.len() as u16) - start;
            name_tbl.extend_from_slice(&3_u16.to_be_bytes());
            name_tbl.extend_from_slice(&1_u16.to_be_bytes());
            name_tbl.extend_from_slice(&0x0409_u16.to_be_bytes());
            name_tbl.extend_from_slice(&name_id.to_be_bytes());
            name_tbl.extend_from_slice(&len.to_be_bytes());
            name_tbl.extend_from_slice(&start.to_be_bytes());
        }
        name_tbl.extend_from_slice(&str_pool);

        // post version 3.0 (32 bytes)
        let mut post = Vec::new();
        post.extend_from_slice(&0x0003_0000_u32.to_be_bytes());
        post.extend_from_slice(&[0_u8; 28]);

        let tables: [(&[u8; 4], Vec<u8>); 9] = [
            (b"cmap", cmap),
            (b"glyf", glyf1),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", loca),
            (b"maxp", maxp),
            (b"name", name_tbl),
            (b"post", post),
        ];
        let num_tables = tables.len() as u16;
        let mut out = Vec::new();
        out.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        out.extend_from_slice(&num_tables.to_be_bytes());
        out.extend_from_slice(&128_u16.to_be_bytes());
        out.extend_from_slice(&3_u16.to_be_bytes());
        out.extend_from_slice(&16_u16.to_be_bytes());

        let mut offset = 12 + 16 * tables.len();
        let mut head_off = 0_usize;
        for (tag, data) in &tables {
            if *tag == b"head" {
                head_off = offset;
            }
            out.extend_from_slice(*tag);
            out.extend_from_slice(&checksum(data).to_be_bytes());
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len().next_multiple_of(4);
        }
        for (_, data) in tables {
            out.extend_from_slice(&pad4(data));
        }
        let adj = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&out));
        out[head_off + 8..head_off + 12].copy_from_slice(&adj.to_be_bytes());
        out
    }

    #[test]
    fn muraster_accepts_aa_single_and_split_levels() {
        let tmp = TempDir::new("muraster_aa");
        let markup = tmp.file("page.txt");
        let pdf = tmp.file("in.pdf");
        let pwg_a8 = tmp.file("a8.pwg");
        let pwg_split = tmp.file("split.pwg");

        fs::write(
            &markup,
            "%%MediaBox 0 0 100 100\n\
             %%Font F1 Helvetica\n\
             0 0 0 rg 10 10 80 80 re f\n\
             BT /F1 14 Tf 15 50 Td (AA) Tj ET\n",
        )
        .expect("write markup");
        let (code, _, err) = exec(&["create", "-o", &pdf, &markup]);
        assert_eq!(code, EXIT_OK, "create stderr: {err}");

        let (code, _, err) =
            exec_muraster(&["-r", "72", "-A", "8", "-F", "pwg", "-o", &pwg_a8, &pdf]);
        assert_eq!(code, EXIT_OK, "muraster -A 8 stderr: {err}");
        assert!(fs::metadata(&pwg_a8).expect("pwg_a8").len() > 0);

        let (code, _, err) =
            exec_muraster(&["-r", "72", "-A", "4/8", "-F", "pwg", "-o", &pwg_split, &pdf]);
        assert_eq!(code, EXIT_OK, "muraster -A 4/8 stderr: {err}");
        assert!(fs::metadata(&pwg_split).expect("pwg_split").len() > 0);
    }

    #[test]
    fn sign_verify_requires_trusted_ca_and_supports_atomic_inplace_updates() {
        let tmp = TempDir::new("sign_trust");
        let markup = tmp.file("doc.txt");
        let unsigned_pdf = tmp.file("unsigned.pdf");
        let signed_pdf = tmp.file("signed.pdf");
        let inplace_pdf = tmp.file("inplace.pdf");
        let pfx_path = tmp.file("signer.pfx");
        let ca_path = tmp.file("signer_ca.pem");
        let wrong_ca_path = tmp.file("other_ca.pem");

        fs::write(&pfx_path, decode_base64_test(TEST_SIGNER_PFX_B64)).expect("write pfx");
        fs::write(&ca_path, TEST_SIGNER_CA_PEM).expect("write ca");
        fs::write(&wrong_ca_path, TEST_OTHER_CA_PEM).expect("write wrong ca");
        fs::write(
            &markup,
            "%%MediaBox 0 0 200 100\n\
             %%Font F1 Helvetica\n\
             BT /F1 12 Tf 20 50 Td (Signed Contract) Tj ET\n",
        )
        .expect("write markup");
        let (code, _, err) = exec(&["create", "-o", &unsigned_pdf, &markup]);
        assert_eq!(code, EXIT_OK, "create stderr: {err}");

        // Sign into a separate output file (`-P` is PKCS#12 certificate password, `-p` is PDF password).
        let (code, _, err) = exec(&[
            "sign",
            "-s",
            &pfx_path,
            "-P",
            "testpass",
            "-o",
            &signed_pdf,
            &unsigned_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "sign stderr: {err}");

        // 1. Without --ca, self-signed certificate MUST NOT report VALID / exit 0.
        let (code, out, _) = exec(&["sign", "-v", &signed_pdf]);
        assert_eq!(code, EXIT_CHECK_FAILED, "untrusted text out: {out}");
        assert!(out.contains("Chain:"), "missing Chain line: {out}");
        assert!(out.contains("UNTRUSTED"), "expected UNTRUSTED: {out}");
        assert!(
            !out.contains("Status:    VALID"),
            "must not claim VALID without --ca: {out}"
        );

        let (code, json_out, _) = exec(&["sign", "-v", "--json", &signed_pdf]);
        assert_eq!(code, EXIT_CHECK_FAILED, "untrusted json: {json_out}");
        let j: Value = serde_json::from_str(&json_out).expect("verify json");
        assert_eq!(j["all_valid"], false);
        assert_eq!(j["signatures"][0]["valid"], false);
        assert_eq!(j["signatures"][0]["status"], "UNTRUSTED");
        assert_eq!(j["signatures"][0]["chain"]["trusted"], false);

        // 2. With a non-matching --ca root, verification must still fail as UNTRUSTED.
        let (code, out, _) = exec(&["sign", "-v", "--ca", &wrong_ca_path, &signed_pdf]);
        assert_eq!(code, EXIT_CHECK_FAILED, "wrong ca out: {out}");

        // 3. With the matching --ca root, verification passes with VALID and exit 0.
        let (code, out, err) = exec(&["sign", "-v", "--ca", &ca_path, &signed_pdf]);
        assert_eq!(code, EXIT_OK, "trusted verify stderr: {err}, out: {out}");
        assert!(out.contains("Chain:     Trusted"), "out: {out}");
        assert!(out.contains("Status:    VALID"), "out: {out}");

        let (code, json_out, err) = exec(&["sign", "-v", "--ca", &ca_path, "--json", &signed_pdf]);
        assert_eq!(code, EXIT_OK, "trusted json stderr: {err}");
        let j: Value = serde_json::from_str(&json_out).expect("trusted json");
        assert_eq!(j["all_valid"], true);
        assert_eq!(j["signatures"][0]["valid"], true);
        assert_eq!(j["signatures"][0]["status"], "VALID");
        assert_eq!(j["signatures"][0]["chain"]["trusted"], true);

        // 4. Atomic in-place signing (PRO-03): input and -o point to the exact same file.
        fs::copy(&unsigned_pdf, &inplace_pdf).expect("copy inplace");
        let (code, _, err) = exec(&[
            "sign",
            "-s",
            &pfx_path,
            "-P",
            "testpass",
            "-o",
            &inplace_pdf,
            &inplace_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "inplace sign stderr: {err}");
        let (code, _, err) = exec(&["sign", "-v", "--ca", &ca_path, &inplace_pdf]);
        assert_eq!(code, EXIT_OK, "inplace verify stderr: {err}");

        // Atomic in-place clearing (PRO-03).
        let (code, _, err) = exec(&["sign", "-c", "-o", &inplace_pdf, &inplace_pdf]);
        assert_eq!(code, EXIT_OK, "inplace clear stderr: {err}");
        let (code, list_json, err) = exec(&["sign", "-l", "--json", &inplace_pdf]);
        assert_eq!(code, EXIT_OK, "list after clear stderr: {err}");
        let j: Value = serde_json::from_str(&list_json).expect("list json");
        assert_eq!(j["signature_count"], 0);
    }

    #[test]
    fn font_dir_and_cmap_dir_supply_external_resources() {
        use std::ffi::OsStr;

        use rupdf_pdf::syntax::write::{WriteOptions, save};
        use rupdf_pdf::syntax::{Dict, Edit, File, Object, PdfString, Stream};

        let tmp = TempDir::new("font_cmap_dirs");
        let font_dir = tmp.path.join("fonts");
        let cmap_dir = tmp.path.join("cmaps");
        fs::create_dir_all(&font_dir).expect("font_dir");
        fs::create_dir_all(&cmap_dir).expect("cmap_dir");

        // Write a custom external TrueType font and verify --font-dir loads it.
        let ttf_bytes = build_minimal_ttf("CustomExtFont");
        fs::write(font_dir.join("CustomExtFont.ttf"), &ttf_bytes).expect("write ttf");

        // Write an external Adobe CMap `CustomTest-H` mapping 2-byte <0041> to CID 1 and 'A'.
        fs::write(
            cmap_dir.join("CustomTest-H"),
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
             /CIDSystemInfo << /Registry (Adobe) /Ordering (Test1) /Supplement 0 >> def\n\
             /CMapName /CustomTest-H def /WMode 0 def\n\
             1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
             1 begincidchar <0041> 1 endcidchar\n\
             1 beginbfchar <0041> <0041> endbfchar\n\
             endcmap CMapName currentdict /CMap defineresource pop end end\n",
        )
        .expect("write cmap");

        // Verify env-var search path helper (`RUPDF_FONT_DIR` / `RUPDF_CMAP_DIR`).
        let env_fonts =
            output_fmt::resolve_search_dirs_with_env(&[], Some(font_dir.as_os_str()), "font")
                .expect("resolve font env");
        assert_eq!(env_fonts, vec![font_dir.clone()]);
        let lib = output_fmt::build_font_library(&env_fonts).expect("load font lib");
        assert!(
            lib.find("CustomExtFont", &rupdf_font::FallbackQuery::default())
                .is_some(),
            "FontLibrary should find CustomExtFont from font_dir"
        );

        let env_cmaps =
            output_fmt::resolve_search_dirs_with_env(&[], Some(OsStr::new(&cmap_dir)), "CMap")
                .expect("resolve cmap env");
        assert_eq!(env_cmaps, vec![cmap_dir.clone()]);

        // Build a PDF referencing unembedded `CustomExtFont` via Type0 `/Encoding /CustomTest-H`
        // and ToUnicode mapping <0041> -> 'Z' when decoded through CustomTest-H's 2-byte codespace
        // (without CustomTest-H, 1-byte fallback reads 0x00 and 0x41 separately!).
        let custom_pdf = tmp.file("custom_cmap.pdf");
        let mut edit = Edit::new(&File::empty());

        let to_uni = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
            1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
            1 beginbfchar <0041> <005A> endbfchar\n\
            endcmap end end\n";
        let to_uni_ref = edit.add(Stream::new(Dict::new(), to_uni.to_vec()));

        let mut csi = Dict::new();
        csi.set("Registry", PdfString::new(b"Adobe"));
        csi.set("Ordering", PdfString::new(b"Test1"));
        csi.set("Supplement", 0_i64);

        let mut desc = Dict::new();
        desc.set("Type", Object::name("FontDescriptor"));
        desc.set("FontName", Object::name("CustomExtFont"));
        desc.set("Flags", 4_i64);
        desc.set(
            "FontBBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(1000),
                Object::Int(1000),
            ],
        );
        desc.set("Ascent", 800_i64);
        desc.set("Descent", -200_i64);
        desc.set("CapHeight", 700_i64);
        desc.set("StemV", 80_i64);
        let desc_ref = edit.add(desc);

        let mut cid_font = Dict::new();
        cid_font.set("Type", Object::name("Font"));
        cid_font.set("Subtype", Object::name("CIDFontType2"));
        cid_font.set("BaseFont", Object::name("CustomExtFont"));
        cid_font.set("CIDSystemInfo", csi);
        cid_font.set("FontDescriptor", desc_ref);
        cid_font.set("DW", 800_i64);
        let cid_ref = edit.add(cid_font);

        let mut type0 = Dict::new();
        type0.set("Type", Object::name("Font"));
        type0.set("Subtype", Object::name("Type0"));
        type0.set("BaseFont", Object::name("CustomExtFont"));
        type0.set("Encoding", Object::name("CustomTest-H"));
        type0.set("DescendantFonts", vec![Object::Reference(cid_ref)]);
        type0.set("ToUnicode", to_uni_ref);
        let font_ref = edit.add(type0);

        let mut fonts_dict = Dict::new();
        fonts_dict.set("F1", font_ref);
        let mut resources = Dict::new();
        resources.set("Font", fonts_dict);

        let content_ref = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 24 Tf 10 40 Td <0041> Tj ET".to_vec(),
        ));
        let mut page = Dict::new();
        page.set("Type", Object::name("Page"));
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(100),
                Object::Int(80),
            ],
        );
        page.set("Resources", resources);
        page.set("Contents", content_ref);
        edit.insert_page(0, page).expect("insert page");
        save(&edit.commit(), &custom_pdf, &WriteOptions::default()).expect("save custom pdf");

        let font_dir_s = font_dir.to_string_lossy().into_owned();
        let cmap_dir_s = cmap_dir.to_string_lossy().into_owned();
        let txt_out = tmp.file("extracted.txt");
        let png_out = tmp.file("rendered.png");
        let cleaned_out = tmp.file("cleaned.pdf");

        // `convert` with `--font-dir` and `--cmap-dir` decodes <0041> -> "Z" via CustomTest-H.
        let (code, _, err) = exec(&[
            "convert",
            "--font-dir",
            &font_dir_s,
            "--cmap-dir",
            &cmap_dir_s,
            "-F",
            "txt",
            "-o",
            &txt_out,
            &custom_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "convert stderr: {err}");
        let extracted = fs::read_to_string(&txt_out).expect("read txt");
        assert!(
            extracted.contains('Z'),
            "expected CustomTest-H CMap decoding to produce 'Z', got {extracted:?}"
        );

        // Global `--font-dir` / `--cmap-dir` before `draw` also works, as do `show` and `clean`.
        let (code, _, err) = exec(&[
            "--font-dir",
            &font_dir_s,
            "--cmap-dir",
            &cmap_dir_s,
            "draw",
            "-r",
            "72",
            "-o",
            &png_out,
            &custom_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "draw with dirs stderr: {err}");
        assert!(fs::metadata(&png_out).expect("png").len() > 0);

        let (code, _, err) = exec(&[
            "show",
            "--font-dir",
            &font_dir_s,
            "--cmap-dir",
            &cmap_dir_s,
            &custom_pdf,
            "outline",
        ]);
        assert_eq!(code, EXIT_OK, "show stderr: {err}");

        let (code, _, err) = exec(&[
            "clean",
            "-c",
            "--font-dir",
            &font_dir_s,
            "--cmap-dir",
            &cmap_dir_s,
            &custom_pdf,
            &cleaned_out,
        ]);
        assert_eq!(code, EXIT_OK, "clean stderr: {err}");
    }

    #[test]
    fn ocr_fails_fast_without_models_and_succeeds_with_explicit_template_or_bundle() {
        use std::collections::BTreeMap;

        use rupdf_ocr::{SafetensorsEntry, TensorDType, serialize_safetensors, sha256_hex};

        let tmp = TempDir::new("ocr_fail_fast");
        let markup = tmp.file("page.txt");
        let pdf = tmp.file("scan.pdf");
        let out_txt = tmp.file("ocr.txt");
        let draw_txt = tmp.file("draw_ocr.txt");
        let conv_txt = tmp.file("conv_ocr.txt");

        fs::write(
            &markup,
            "%%MediaBox 0 0 120 60\n\
             0 0 0 rg 10 10 40 20 re f\n",
        )
        .expect("write markup");
        let (code, _, err) = exec(&["create", "-o", &pdf, &markup]);
        assert_eq!(code, EXIT_OK, "create stderr: {err}");

        // 1. Fail-fast when no --model-dir / RUPDF_OCR_MODEL_DIR and no explicit template flag.
        let (code, _, err) = exec(&["ocr", "-o", &out_txt, &pdf]);
        assert_eq!(code, EXIT_RUNTIME, "ocr must fail fast: {err}");
        assert!(
            err.contains("OCR model directory required")
                && err.contains("--model-dir")
                && err.contains("text-detection.rten")
                && err.contains("text-recognition.rten"),
            "expected clear --model-dir error, got: {err:?}"
        );

        let (code, _, err) = exec(&["draw", "-F", "ocr.txt", "-o", &draw_txt, &pdf]);
        assert_eq!(code, EXIT_RUNTIME, "draw -F ocr.txt must fail fast: {err}");
        assert!(
            err.contains("--model-dir") && err.contains("text-detection.rten"),
            "draw stderr: {err:?}"
        );

        let (code, _, err) = exec(&["convert", "-F", "ocr.txt", "-o", &conv_txt, &pdf]);
        assert_eq!(
            code, EXIT_RUNTIME,
            "convert -F ocr.txt must fail fast: {err}"
        );
        assert!(err.contains("--model-dir"), "convert stderr: {err:?}");

        // 2. Empty --model-dir fails fast listing expected .rten model files.
        let empty_models = tmp.path.join("empty_models");
        fs::create_dir_all(&empty_models).expect("create empty_models");
        let empty_models_s = empty_models.to_string_lossy().into_owned();
        let (code, _, err) = exec(&["ocr", "--model-dir", &empty_models_s, "-o", &out_txt, &pdf]);
        assert_eq!(code, EXIT_RUNTIME, "empty --model-dir must fail: {err}");
        assert!(
            err.contains("text-detection.rten") && err.contains("text-recognition.rten"),
            "expected .rten filenames in error, got: {err:?}"
        );

        // 3. Explicit --template-ocr and -O engine=template succeed for synthetic offline tests.
        let (code, json_out, err) =
            exec(&["ocr", "--template-ocr", "--json", "-o", &out_txt, &pdf]);
        assert_eq!(code, EXIT_OK, "ocr --template-ocr stderr: {err}");
        let j: Value = serde_json::from_str(&json_out).expect("ocr json");
        assert_eq!(j["engine_kind"], "template");

        let (code, json_out, err) = exec(&[
            "ocr",
            "-O",
            "engine=template",
            "--json",
            "-o",
            &out_txt,
            &pdf,
        ]);
        assert_eq!(code, EXIT_OK, "ocr -O engine=template stderr: {err}");
        let j: Value = serde_json::from_str(&json_out).expect("ocr -O json");
        assert_eq!(j["engine_kind"], "template");

        let (code, _, err) = exec(&[
            "draw",
            "-F",
            "ocr.txt",
            "-O",
            "engine=template",
            "-o",
            &draw_txt,
            &pdf,
        ]);
        assert_eq!(code, EXIT_OK, "draw -O engine=template stderr: {err}");

        let (code, _, err) = exec(&[
            "convert",
            "-F",
            "ocr.txt",
            "--template-ocr",
            "-o",
            &conv_txt,
            &pdf,
        ]);
        assert_eq!(code, EXIT_OK, "convert --template-ocr stderr: {err}");

        // 4. --model-dir containing manifest.json (Safetensors bundle) loads NeuralOcrEngine.
        let bundle_dir = tmp.path.join("safetensors_bundle");
        fs::create_dir_all(&bundle_dir).expect("bundle_dir");
        let weights = serialize_safetensors(
            &[SafetensorsEntry {
                name: "fc.w",
                dtype: TensorDType::F32,
                shape: &[2, 4],
                bytes: &[0_u8; 32],
            }],
            &BTreeMap::new(),
        )
        .expect("safetensors");
        let digest = sha256_hex(&weights);
        let manifest = format!(
            r#"{{
                "schema_version": 1,
                "name": "cli-test-bundle",
                "license": "Apache-2.0",
                "languages": ["eng"],
                "recognizer": {{
                    "weights_file": "rec.safetensors",
                    "sha256": "{digest}",
                    "input_height": 4,
                    "input_width": 4,
                    "input_channels": 1,
                    "alphabet": ["", "A"],
                    "blank_index": 0,
                    "layers": [
                        {{"type": "flatten_to_sequence"}},
                        {{"type": "linear", "weight": "fc.w"}}
                    ]
                }}
            }}"#
        );
        fs::write(bundle_dir.join("manifest.json"), manifest).expect("write manifest");
        fs::write(bundle_dir.join("rec.safetensors"), weights).expect("write weights");
        let bundle_dir_s = bundle_dir.to_string_lossy().into_owned();
        let (code, json_out, err) = exec(&[
            "ocr",
            "--model-dir",
            &bundle_dir_s,
            "--json",
            "-o",
            &out_txt,
            &pdf,
        ]);
        assert_eq!(code, EXIT_OK, "ocr --model-dir bundle stderr: {err}");
        let j: Value = serde_json::from_str(&json_out).expect("bundle json");
        assert_eq!(j["engine_kind"], "neural");

        // 5. `RUPDF_OCR_MODEL_DIR` resolution helper when `--model-dir` is omitted.
        let spec = args::FlagSpec {
            short: "d:",
            long: &[
                args::LongFlag::value("models"),
                args::LongFlag::value("model-dir"),
            ],
            stop_at_first_positional: false,
        };
        let empty_parsed = args::ParsedArgs::parse(&[], &spec).expect("parse empty");
        let from_env = commands::draw::resolve_ocr_model_dirs_with_env(
            &empty_parsed,
            Some(tmp.path.as_os_str()),
        );
        assert_eq!(from_env, vec![tmp.path.clone()]);
    }

    #[test]
    fn draw_banded_raster_options_and_clockwise_rotation_are_consistent() {
        use rupdf_codec::image::{DecodeOptions, decode_image};

        let tmp = TempDir::new("draw_rot_band");
        let p1_txt = tmp.file("p1.txt");
        let p2_txt = tmp.file("p2.txt");
        let pdf = tmp.file("two.pdf");

        // 40x20 page whose left half [0..20, 0..20] is black and right half [20..40, 0..20] is white.
        fs::write(
            &p1_txt,
            "%%MediaBox 0 0 40 20\n\
             0 0 0 rg 0 0 20 20 re f\n",
        )
        .expect("p1");
        fs::write(
            &p2_txt,
            "%%MediaBox 0 0 40 20\n\
             0 0 0 rg 20 0 20 20 re f\n",
        )
        .expect("p2");
        let (code, _, err) = exec(&["create", "-o", &pdf, &p1_txt, &p2_txt]);
        assert_eq!(code, EXIT_OK, "create stderr: {err}");

        // 1. `draw -O depth=16` routes through raster writer and produces 16-bit PNG.
        let png16 = tmp.file("deep.png");
        let (code, _, err) = exec(&["draw", "-O", "depth=16", "-o", &png16, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw depth=16 stderr: {err}");
        let img16 = decode_image(
            &fs::read(&png16).expect("read png16"),
            &DecodeOptions::default(),
        )
        .expect("decode png16");
        assert_eq!(img16.bits_per_component, 16);

        // 2. `draw -B 4` streams multi-page banded PNGs page-by-page.
        let banded_pat = tmp.file("band-%02d.png");
        let (code, _, err) = exec(&["draw", "-B", "4", "-o", &banded_pat, &pdf]);
        assert_eq!(code, EXIT_OK, "draw -B 4 stderr: {err}");
        assert!(fs::metadata(tmp.file("band-01.png")).is_ok());
        assert!(fs::metadata(tmp.file("band-02.png")).is_ok());

        // 3. Clockwise 90-degree rotation parity across `draw`, `draw -B`, `convert`, and `muraster`:
        // rotating a 40x20 page with a black left half 90 degrees clockwise yields a 20x40 image
        // whose top half is black (0) and bottom half is white (255).
        let rot_draw = tmp.file("rot_draw.png");
        let rot_band = tmp.file("rot_band.png");
        let rot_conv = tmp.file("rot_conv.png");
        let rot_mur = tmp.file("rot_mur.png");

        let (code, _, err) = exec(&[
            "draw", "-r", "72", "-R", "90", "-c", "gray", "-o", &rot_draw, &pdf, "1",
        ]);
        assert_eq!(code, EXIT_OK, "draw -R 90 stderr: {err}");

        let (code, _, err) = exec(&[
            "draw", "-r", "72", "-B", "5", "-R", "90", "-c", "gray", "-o", &rot_band, &pdf, "1",
        ]);
        assert_eq!(code, EXIT_OK, "draw -B -R 90 stderr: {err}");

        let (code, _, err) = exec(&[
            "convert",
            "-O",
            "resolution=72,rotate=90,colorspace=gray",
            "-o",
            &rot_conv,
            &pdf,
            "1",
        ]);
        assert_eq!(code, EXIT_OK, "convert rotate=90 stderr: {err}");

        let (code, _, err) = exec_muraster(&[
            "-r", "72", "-R", "90", "-c", "gray", "-F", "png", "-o", &rot_mur, &pdf, "1",
        ]);
        assert_eq!(code, EXIT_OK, "muraster -R 90 stderr: {err}");

        for (label, path) in [
            ("draw", &rot_draw),
            ("draw -B", &rot_band),
            ("convert", &rot_conv),
            ("muraster", &rot_mur),
        ] {
            let decoded = decode_image(&fs::read(path).expect("read"), &DecodeOptions::default())
                .expect("decode");
            assert_eq!((decoded.width, decoded.height), (20, 40), "{label} size");
            let top_row = decoded.row(2).expect("top row");
            let bottom_row = decoded.row(35).expect("bottom row");
            assert_eq!(top_row[10], 0, "{label}: top half must be black");
            assert_eq!(bottom_row[10], 255, "{label}: bottom half must be white");
        }
    }

    #[test]
    fn cli_parity_poster_barcode_info_show_validate_and_js_flush() {
        use rupdf_pdf::interactive::{Appearances, FieldKind, FormEdit};
        use rupdf_pdf::syntax::write::{WriteOptions, save};
        use rupdf_pdf::syntax::{Dict, Edit, File, Object, PdfString, Stream};

        let tmp = TempDir::new("cli_parity_wave_c");

        // 1. `poster` default 2-piece split along longer edge and percentage `-m 5%`.
        let landscape_txt = tmp.file("landscape.txt");
        let portrait_txt = tmp.file("portrait.txt");
        let landscape_pdf = tmp.file("landscape.pdf");
        let portrait_pdf = tmp.file("portrait.pdf");
        let poster_land = tmp.file("poster_land.pdf");
        let poster_port = tmp.file("poster_port.pdf");

        fs::write(
            &landscape_txt,
            "%%MediaBox 0 0 300 200\n%%Font F1 Helvetica\nBT /F1 14 Tf 20 100 Td (Wide) Tj ET\n",
        )
        .expect("write landscape");
        fs::write(
            &portrait_txt,
            "%%MediaBox 0 0 200 400\n%%Font F1 Helvetica\nBT /F1 14 Tf 20 200 Td (Tall) Tj ET\n",
        )
        .expect("write portrait");
        assert_eq!(
            exec(&["create", "-o", &landscape_pdf, &landscape_txt]).0,
            EXIT_OK
        );
        assert_eq!(
            exec(&["create", "-o", &portrait_pdf, &portrait_txt]).0,
            EXIT_OK
        );

        let (code, out, err) =
            exec(&["poster", "-m", "5%", "--json", &landscape_pdf, &poster_land]);
        assert_eq!(code, EXIT_OK, "poster landscape stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("poster landscape json");
        assert_eq!(j["x_divisions"], 2);
        assert_eq!(j["y_divisions"], 1);
        assert_eq!(j["output_pages"], 2);
        assert!((j["overlap_pt"].as_f64().unwrap_or(0.0) - 7.5).abs() < 1e-3);

        let (code, out, err) = exec(&["poster", "--json", &portrait_pdf, &poster_port]);
        assert_eq!(code, EXIT_OK, "poster portrait stderr: {err}");
        let j: Value = serde_json::from_str(&out).expect("poster portrait json");
        assert_eq!(j["x_divisions"], 1);
        assert_eq!(j["y_divisions"], 2);
        assert_eq!(j["output_pages"], 2);

        // 2. `barcode` `-c` switch with `-q`, `-t`, positional text, `--content`, and `--stdout`.
        let bc_png = tmp.file("code128_qt.png");
        let (code, _, err) = exec(&[
            "barcode",
            "-c",
            "-q",
            "-t",
            "-F",
            "code128",
            "-o",
            &bc_png,
            "MUTOOL-128",
        ]);
        assert_eq!(code, EXIT_OK, "barcode -c -q -t stderr: {err}");
        assert!(fs::read(&bc_png).expect("bc png").starts_with(b"\x89PNG"));

        let bc_content_png = tmp.file("content_qr.png");
        let (code, _, err) = exec(&[
            "barcode",
            "--content",
            "CONTENT-FLAG",
            "-F",
            "qrcode",
            "-o",
            &bc_content_png,
        ]);
        assert_eq!(code, EXIT_OK, "barcode --content stderr: {err}");
        let (code, dec_out, err) = exec(&["barcode", "-d", "--json", &bc_content_png]);
        assert_eq!(code, EXIT_OK, "barcode decode content stderr: {err}");
        let dec_j: Value = serde_json::from_str(&dec_out).expect("dec json");
        assert_eq!(dec_j["barcodes"][0]["text"], "CONTENT-FLAG");

        // 3. Build a PDF with nested Form XObject font, outline item, and AcroForm field.
        let rich_pdf = tmp.file("rich.pdf");
        let mut edit = Edit::new(&File::empty());

        let mut nested_font = Dict::new();
        nested_font.set("Type", Object::name("Font"));
        nested_font.set("Subtype", Object::name("Type1"));
        nested_font.set("BaseFont", Object::name("Courier"));
        let nested_font_ref = edit.add(nested_font);

        let mut nested_fonts = Dict::new();
        nested_fonts.set("FNested", nested_font_ref);
        let mut nested_res = Dict::new();
        nested_res.set("Font", nested_fonts);

        let mut form_xobj_dict = Dict::new();
        form_xobj_dict.set("Type", Object::name("XObject"));
        form_xobj_dict.set("Subtype", Object::name("Form"));
        form_xobj_dict.set(
            "BBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(100),
                Object::Int(50),
            ],
        );
        form_xobj_dict.set("Resources", nested_res);
        let form_xobj_ref = edit.add(Stream::new(
            form_xobj_dict,
            b"BT /FNested 12 Tf 5 10 Td (Nested) Tj ET".to_vec(),
        ));

        let mut top_xobjs = Dict::new();
        top_xobjs.set("Fm1", form_xobj_ref);
        let mut top_res = Dict::new();
        top_res.set("XObject", top_xobjs);

        let content_ref = edit.add(Stream::new(Dict::new(), b"q /Fm1 Do Q".to_vec()));
        let mut page_dict = Dict::new();
        page_dict.set("Type", Object::name("Page"));
        page_dict.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(200),
                Object::Int(200),
            ],
        );
        page_dict.set("Resources", top_res);
        page_dict.set("Contents", content_ref);
        edit.insert_page(0, page_dict).expect("insert page");
        let page_ref = edit.file().page(0).expect("page 0").id().expect("page id");

        // Add outline entry pointing to page 1.
        let outline_item_id = edit.allocate();
        let outlines_root_id = edit.allocate();
        let mut item_dict = Dict::new();
        item_dict.set("Title", PdfString::from_text("Chapter One"));
        item_dict.set("Parent", outlines_root_id);
        item_dict.set(
            "Dest",
            vec![Object::Reference(page_ref), Object::name("Fit")],
        );
        edit.set(outline_item_id, item_dict);

        let mut outlines_dict = Dict::new();
        outlines_dict.set("Type", Object::name("Outlines"));
        outlines_dict.set("First", outline_item_id);
        outlines_dict.set("Last", outline_item_id);
        outlines_dict.set("Count", 1_i64);
        edit.set(outlines_root_id, outlines_dict);

        let mut root = edit.file().root();
        root.set("Outlines", outlines_root_id);
        if let Some(root_id) = edit
            .file()
            .trailer()
            .get("Root")
            .and_then(Object::as_reference)
        {
            edit.set(root_id, root);
        }

        // Add an interactive text field on page 0.
        let mut looks = Appearances::new(rupdf_pdf::resource::LoaderOptions::default());
        let _field_id = FormEdit::new(&mut edit)
            .create_field(
                0,
                "customer.email",
                FieldKind::Text,
                rupdf_core::Rect::new(10.0, 10.0, 150.0, 30.0),
                &mut looks,
            )
            .expect("create form field");
        looks.finish(&mut edit).expect("finish appearances");

        save(&edit.commit(), &rich_pdf, &WriteOptions::default()).expect("save rich pdf");

        // `info` finds Courier inside nested Form XObject `/Resources` and `-Z` reports no invoice.
        let (code, info_json_s, err) = exec(&["info", "--json", &rich_pdf]);
        assert_eq!(code, EXIT_OK, "info stderr: {err}");
        let info_j: Value = serde_json::from_str(&info_json_s).expect("info json");
        assert!(
            info_j["fonts"]
                .as_array()
                .expect("fonts")
                .iter()
                .any(|f| f["name"].as_str().unwrap_or("").contains("Courier")),
            "expected nested Form XObject font Courier in info: {info_json_s}"
        );
        let (code, info_z_out, err) = exec(&["info", "-Z", &rich_pdf]);
        assert_eq!(code, EXIT_OK, "info -Z stderr: {err}");
        assert!(
            info_z_out.contains("Invoice: none"),
            "info -Z: {info_z_out}"
        );

        // `show outline` prints human-readable `Chapter One -> page 1` without `Some(...)` Debug output.
        let (code, outline_out, err) = exec(&["show", &rich_pdf, "outline"]);
        assert_eq!(code, EXIT_OK, "show outline stderr: {err}");
        assert!(
            outline_out.contains("Chapter One -> page 1") && !outline_out.contains("Some("),
            "unexpected outline text: {outline_out:?}"
        );

        // `show form` lists `customer.email`, and `show -L` lists object lengths.
        let (code, form_out, err) = exec(&["show", &rich_pdf, "form"]);
        assert_eq!(code, EXIT_OK, "show form stderr: {err}");
        assert!(
            form_out.contains("customer.email"),
            "show form out: {form_out:?}"
        );

        let (code, len_out, err) = exec(&["show", "-L", "-r", &rich_pdf]);
        assert_eq!(code, EXIT_OK, "show -L -r stderr: {err}");
        assert!(len_out.contains("bytes"), "show -L out: {len_out:?}");

        // 4. `validate` plain-text output prints human-readable violations.
        let (code, val_txt, _) = exec(&["validate", "--pdfa", "2u", &rich_pdf]);
        assert_eq!(code, EXIT_CHECK_FAILED);
        assert!(
            val_txt.contains("invalid:") && val_txt.contains("Conformance violations"),
            "validate text: {val_txt:?}"
        );

        // 5. `run` JS `validate(doc, "pdfa-2u")` (`WRT-07`) and flushing `print()` before throw.
        let (code, js_out, js_err) = exec(&[
            "run",
            "-e",
            "var d = PDFDocument.openDocument(scriptArgs[0]); \
             var r1 = d.validate(); \
             var r2 = validate(d, 'pdfa-2u'); \
             print('OK=' + r1.valid + ',A2U=' + r2.valid + ',N=' + r2.violationCount);",
            &rich_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "run validate stderr: {js_err}");
        assert!(
            js_out.contains("OK=true,A2U=false") && !js_out.contains("N=0"),
            "run validate stdout: {js_out:?}"
        );

        let (code, partial_out, throw_err) = exec(&[
            "run",
            "-e",
            "print('BEFORE_THROW_LINE'); throw new Error('boom');",
        ]);
        assert_ne!(code, EXIT_OK);
        assert!(
            partial_out.contains("BEFORE_THROW_LINE"),
            "print() output before throw must be flushed: out={partial_out:?}, err={throw_err:?}"
        );
    }

    #[test]
    fn js_runtime_exposes_550_plus_functions_and_mirrors_mupdf_namespace() {
        let script = r#"
            var classes = [
                "Buffer", "Matrix", "Rect", "Quad", "ColorSpace", "DefaultColorSpaces",
                "DOM", "Path", "StrokeState", "Font", "Text", "Pixmap", "Image", "Shade",
                "DisplayList", "Device", "DrawDevice", "DisplayListDevice", "StructuredText",
                "Outline", "OutlineIterator", "Search", "Link", "Archive", "MultiArchive",
                "TreeArchive", "Story", "DocumentWriter", "Document", "Page", "PDFDocument",
                "PDFObject", "PDFPage", "PDFAnnotation", "PDFWidget", "PDFGraftMap",
                "PDFPKCS7Signer"
            ];
            var totalFns = 0;
            var missingNamespace = [];
            for (var i = 0; i < classes.length; i++) {
                var name = classes[i];
                var ctor = globalThis[name];
                if (typeof ctor !== "function" || mupdf[name] !== ctor) {
                    missingNamespace.push(name);
                    continue;
                }
                totalFns += 1;
                var staticKeys = Object.getOwnPropertyNames(ctor);
                for (var s = 0; s < staticKeys.length; s++) {
                    var sk = staticKeys[s];
                    if (sk !== "prototype" && sk !== "length" && sk !== "name" && typeof ctor[sk] === "function") {
                        totalFns += 1;
                    }
                }
                if (ctor.prototype) {
                    var protoKeys = Object.getOwnPropertyNames(ctor.prototype);
                    for (var p = 0; p < protoKeys.length; p++) {
                        var pk = protoKeys[p];
                        if (pk !== "constructor") {
                            var desc = Object.getOwnPropertyDescriptor(ctor.prototype, pk);
                            if (desc && typeof desc.value === "function") {
                                totalFns += 1;
                            }
                        }
                    }
                }
            }
            var globals = [
                "print", "repr", "read", "readBuffer", "readFile", "write", "writeFile",
                "load", "gc", "enableICC", "isICCEnabled", "setAA", "getAA", "setTextAA",
                "getTextAA", "setGraphicsAA", "getGraphicsAA", "installLoadFontFunction",
                "encodeBarcode", "decodeBarcode", "validate", "quit", "exit"
            ];
            for (var g = 0; g < globals.length; g++) {
                if (typeof globalThis[globals[g]] === "function") {
                    totalFns += 1;
                } else {
                    missingNamespace.push("global:" + globals[g]);
                }
            }
            print("MISSING=" + missingNamespace.join(","));
            print("TOTAL_FNS=" + totalFns);
            totalFns;
        "#;

        let outcome = run_script("count.js", script, ScriptConfig::default())
            .expect("introspection script succeeds");
        assert!(
            outcome.stdout.contains("MISSING=\n"),
            "missing classes or globals: {}",
            outcome.stdout
        );
        let count = outcome.last_value.as_i64().expect("numeric function count");
        assert!(
            count >= 550,
            "expected >= 550 MuPDF-compatible JS functions, got {count} ({})",
            outcome.stdout
        );
    }

    #[test]
    fn js_dom_default_colorspaces_archives_outline_iterator_and_search() {
        let tmp = TempDir::new("js_new_classes");
        let dom_xml_path = tmp.file("dom_saved.xml");
        let pdf_path = tmp.file("indexed.pdf");

        let script = r#"
            // 1. DOM (all 21+ methods)
            var dom = new DOM("<catalog><book id='b1'>First</book><book id='b2'>Second</book></catalog>");
            var root = dom.root();
            if (root.getTag() !== "catalog") throw new Error("bad root tag: " + root.getTag());
            var b1 = root.find("book", "id", "b1");
            var b2 = b1.findNext("book", "id", "b2");
            if (!b1 || !b2 || b2.getAttribute("id") !== "b2") throw new Error("find/findNext failed");
            b2.setAttribute("lang", "en");
            if (b2.getAttribute("lang") !== "en") throw new Error("setAttribute failed");
            b2.removeAttribute("lang");
            if (b2.getAttribute("lang") !== null) throw new Error("removeAttribute failed");
            var txtNode = b1.firstChild();
            if (!txtNode.isText() || txtNode.getText() !== "First") throw new Error("text child failed");
            if (root.lastChild().getAttribute("id") !== "b2") throw new Error("lastChild failed");
            if (b1.nextSibling().getAttribute("id") !== "b2") throw new Error("nextSibling failed");
            if (b2.previousSibling().getAttribute("id") !== "b1") throw new Error("previousSibling failed");
            if (b1.parent().getTag() !== "catalog") throw new Error("parent failed");
            var added = root.addChild("note");
            added.addText("Appendix");
            var pre = dom.createElement("header");
            pre.appendChild(dom.createTextNode("Title"));
            b1.insertBefore(pre);
            var post = dom.createElement("footer");
            b2.insertAfter(post);
            var cloned = added.clone();
            post.appendChild(cloned);
            added.remove();
            var xmlBuf = dom.toBuffer();
            if (xmlBuf.asString().indexOf("<header>Title</header>") < 0) throw new Error("missing header in DOM XML");
            dom.save(scriptArgs[0]);

            // 2. DefaultColorSpaces (all 8 methods)
            var dcs = new DefaultColorSpaces();
            if (dcs.getDefaultGray().getNumberOfComponents() !== 1) throw new Error("bad default gray");
            if (dcs.getDefaultRGB().getNumberOfComponents() !== 3) throw new Error("bad default rgb");
            if (dcs.getDefaultCMYK().getNumberOfComponents() !== 4) throw new Error("bad default cmyk");
            if (dcs.getOutputIntent() !== null) throw new Error("expected null initial output intent");
            dcs.setDefaultGray(ColorSpace.DeviceGray);
            dcs.setDefaultRGB(ColorSpace.DeviceRGB);
            dcs.setDefaultCMYK(ColorSpace.DeviceCMYK);
            dcs.setOutputIntent(ColorSpace.DeviceCMYK);
            if (dcs.getOutputIntent().getNumberOfComponents() !== 4) throw new Error("setOutputIntent failed");

            // 3. TreeArchive & MultiArchive
            var t1 = new TreeArchive();
            t1.add("alpha.txt", "Hello Alpha");
            t1.add("drop.txt", "Temporary");
            if (!t1.hasEntry("drop.txt") || t1.countEntries() !== 2) throw new Error("TreeArchive add failed");
            t1.remove("drop.txt");
            if (t1.hasEntry("drop.txt") || t1.countEntries() !== 1) throw new Error("TreeArchive remove failed");

            var t2 = new TreeArchive();
            t2.add("beta.txt", new Buffer("Hello Beta"));

            var multi = new MultiArchive();
            multi.mount(t1, "vol1/");
            multi.mount(t2, "vol2");
            if (multi.countEntries() !== 2) throw new Error("MultiArchive count failed: " + multi.countEntries());
            if (!multi.hasEntry("vol1/alpha.txt") || !multi.hasEntry("vol2/beta.txt")) {
                throw new Error("MultiArchive hasEntry failed: " + multi.listEntries().join(","));
            }
            if (multi.readEntry("vol2/beta.txt").asString() !== "Hello Beta") {
                throw new Error("MultiArchive readEntry failed");
            }

            // 4. PDFDocument + OutlineIterator + Search
            var pdf = new PDFDocument();
            var f1 = pdf.addSimpleFont("Helvetica");
            var res = pdf.newDictionary();
            var fonts = pdf.newDictionary();
            fonts.put("F1", f1);
            res.put("Font", fonts);
            var p1 = pdf.addPage([0, 0, 200, 100], 0, res, "BT /F1 12 Tf 10 60 Td (Alpha Searchable Token) Tj ET");
            var p2 = pdf.addPage([0, 0, 200, 100], 0, res, "BT /F1 12 Tf 10 60 Td (Beta Second Token) Tj ET");
            pdf.insertPage(-1, p1);
            pdf.insertPage(-1, p2);

            var it = pdf.outlineIterator();
            it.insert({ title: "Part 1", page: 0, open: true });
            it.reset();
            if (!it.valid() || it.item().title !== "Part 1") throw new Error("OutlineIterator insert failed");
            it.down();
            it.insert({ title: "Child Link", uri: "https://example.org" });
            it.up();
            it.update({ title: "Part One Updated", page: 0, open: true });
            it.next();
            it.insert({ title: "Temporary Chapter", page: 1 });
            it.reset();
            it.next();
            it.delete();
            pdf.save(scriptArgs[1]);

            var reopened = Document.openDocument(scriptArgs[1]);
            var oit2 = reopened.outlineIterator();
            if (!oit2.valid() || oit2.item().title !== "Part One Updated") {
                throw new Error("persisted outline mismatch");
            }
            var searcher = new Search(reopened, "token", { ignoreCase: true });
            var hits = searcher.search();
            if (searcher.count() !== 2 || hits.length !== 2 || searcher.pageHits(1).length !== 1) {
                throw new Error("Search hits mismatch: " + searcher.count());
            }
            print("ALL_NEW_CLASSES_OK");
        "#;

        let config = ScriptConfig {
            file_access: FileAccess::AllowedDirs(vec![tmp.path.clone()]),
            script_args: vec![dom_xml_path.clone(), pdf_path.clone()],
            ..ScriptConfig::default()
        };
        let outcome = run_script("new_classes.js", script, config).expect("new classes script");
        assert!(
            outcome.stdout.contains("ALL_NEW_CLASSES_OK"),
            "stdout: {}",
            outcome.stdout
        );
        let saved_xml = fs::read_to_string(&dom_xml_path).expect("read saved dom xml");
        assert!(saved_xml.contains("<header>Title</header>"));
    }

    #[test]
    fn js_display_list_device_annotations_widgets_signer_pdfdoc_and_barcodes() {
        let tmp = TempDir::new("js_pdf_full");
        let pfx_path = tmp.file("signer.pfx");
        let signed_out = tmp.file("signed_widget.pdf");
        let io_probe = tmp.file("probe.bin");
        fs::write(&pfx_path, decode_base64_test(TEST_SIGNER_PFX_B64)).expect("write pfx");

        let script = r#"
            // 1. DisplayListDevice + global AA/ICC + readFile/writeFile
            enableICC(false);
            if (isICCEnabled() !== false) throw new Error("enableICC(false) failed");
            enableICC(true);
            setAA(4);
            setTextAA(6);
            if (getGraphicsAA() !== 4 || getTextAA() !== 6) throw new Error("AA getters failed");
            setAA(8);

            writeFile(scriptArgs[2], new Buffer("file-io-ok"));
            if (readFile(scriptArgs[2]).asString() !== "file-io-ok") throw new Error("readFile/writeFile failed");

            var dl = new DisplayList([0, 0, 100, 80]);
            var dld = new DisplayListDevice(dl);
            var p = new Path();
            p.rect(10, 10, 60, 50);
            dld.fillPath(p, false, Matrix.identity, ColorSpace.DeviceRGB, [0.2, 0.4, 0.8], 1.0);
            dld.strokePath(p, new StrokeState({ lineWidth: 2 }), Matrix.identity, ColorSpace.DeviceRGB, [0, 0, 0], 1.0);
            dld.close();
            var dlPix = dl.toPixmap(Matrix.identity, ColorSpace.DeviceRGB, false);
            if (dlPix.getWidth() !== 100 || dlPix.getHeight() !== 80) throw new Error("DisplayListDevice pixmap size mismatch");

            // 2. Barcode encode/decode in JS
            var qrPix = encodeBarcode("qrcode", "RUPDF-JS-BARCODE", { scale: 5, quietZone: 4 });
            var decoded = decodeBarcode(qrPix);
            if (decoded.length !== 1 || decoded[0].text !== "RUPDF-JS-BARCODE") {
                throw new Error("JS barcode round-trip failed");
            }

            // 3. PDFDocument journal, FDF/XFDF, embedded files, portfolio, invoice, annotations, widgets & PKCS#7 signing
            var doc = new PDFDocument();
            doc.enableJournal();
            doc.beginOperation("init-page");
            var f1 = doc.addSimpleFont("Helvetica");
            var res = doc.newDictionary();
            var fonts = doc.newDictionary();
            fonts.put("F1", f1);
            res.put("Font", fonts);
            var pObj = doc.addPage([0, 0, 300, 200], 0, res, "BT /F1 12 Tf 20 160 Td (Form and Annot Page) Tj ET");
            doc.insertPage(-1, pObj);
            doc.endOperation();
            if (!doc.canUndo()) throw new Error("expected canUndo after operation");
            doc.undo();
            if (doc.countPages() !== 0 || !doc.canRedo()) throw new Error("undo failed");
            doc.redo();
            if (doc.countPages() !== 1) throw new Error("redo failed");

            var page = doc.loadPage(0);
            var annot = page.createAnnotation("Square");
            annot.setRect([20, 20, 120, 70]);
            annot.setContents("Box note");
            annot.setAuthor("Tester");
            annot.setModificationDateNow();
            annot.setColor([1, 0, 0]);
            annot.setInteriorColor([0, 1, 0]);
            annot.setOpacity(0.8);
            annot.setBorderWidth(2);
            annot.setLineDashPattern([3, 2], 1);
            if (annot.getType() !== "Square" || annot.getContents() !== "Box note" || annot.getAuthor() !== "Tester") {
                throw new Error("PDFAnnotation getters failed");
            }
            if (annot.getLineDashCount() !== 2 || !annot.hasInteriorColor()) {
                throw new Error("PDFAnnotation dash/interior failed");
            }
            annot.clearInteriorColor();
            annot.clearLineDashPattern();
            annot.eventEnter();
            annot.eventExit();
            annot.update();
            var annotPm = annot.toPixmap();
            if (annotPm.getWidth() < 1) throw new Error("annot.toPixmap failed");

            var lineAnnot = page.createAnnotation("Line");
            lineAnnot.setLine([10, 10], [80, 40]);
            lineAnnot.setLineEndingStyles("OpenArrow", "ClosedArrow");
            if (lineAnnot.getLineEndingStyles()[0] !== "OpenArrow") throw new Error("line endings failed");

            var inkAnnot = page.createAnnotation("Ink");
            inkAnnot.addInkListStroke([[10, 10], [20, 25], [35, 15]]);
            if (inkAnnot.getInkListCount() !== 1 || inkAnnot.getInkListStrokeCount(0) !== 3) {
                throw new Error("inkList failed");
            }

            // Widgets + FDF export/import
            var txWidget = page.createWidget("Text", "customer_name", [20, 80, 180, 105]);
            txWidget.setTextValue("Ada Lovelace");
            txWidget.setEditingState(true);
            if (!txWidget.editingState() || txWidget.getValue() !== "Ada Lovelace") {
                throw new Error("PDFWidget text state failed");
            }
            var layout = txWidget.layoutTextWidget();
            if (!layout || !Array.isArray(layout.lines)) throw new Error("layoutTextWidget failed");

            var fdfBuf = doc.exportFDF();
            txWidget.setTextValue("Changed");
            doc.importFDF(fdfBuf);
            var reloadedPage = doc.loadPage(0);
            var widgets = reloadedPage.getWidgets();
            if (widgets[0].getValue() !== "Ada Lovelace") {
                throw new Error("FDF round-trip failed: " + widgets[0].getValue());
            }

            // Embedded files, portfolio, and Factur-X invoice
            doc.addEmbeddedFile("readme.txt", "Attached readme", "text/plain", "Readme");
            if (doc.countEmbeddedFiles() !== 1) throw new Error("addEmbeddedFile failed");
            doc.setCollection("tile");
            if (doc.getCollection().view !== "tile") throw new Error("setCollection failed");

            var invDoc = new PDFDocument();
            var invPageObj = invDoc.addPage([0, 0, 300, 200], 0, invDoc.newDictionary(), "0.2 0.3 0.4 rg 20 20 100 50 re f");
            invDoc.insertPage(-1, invPageObj);
            var ciiXml = "<?xml version='1.0' encoding='UTF-8'?>" +
                "<rsm:CrossIndustryInvoice xmlns:rsm='urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100' " +
                "xmlns:ram='urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100'>" +
                "<rsm:ExchangedDocumentContext><ram:GuidelineSpecifiedDocumentContextParameter>" +
                "<ram:ID>urn:cen.eu:en16931:2017</ram:ID></ram:GuidelineSpecifiedDocumentContextParameter></rsm:ExchangedDocumentContext>" +
                "<rsm:ExchangedDocument><ram:ID>INV-2026-01</ram:ID></rsm:ExchangedDocument>" +
                "<rsm:SupplyChainTradeTransaction><ram:ApplicableHeaderTradeSettlement>" +
                "<ram:InvoiceCurrencyCode>EUR</ram:InvoiceCurrencyCode>" +
                "<ram:SpecifiedTradeSettlementHeaderMonetarySummation><ram:GrandTotalAmount>199.00</ram:GrandTotalAmount></ram:SpecifiedTradeSettlementHeaderMonetarySummation>" +
                "</ram:ApplicableHeaderTradeSettlement></rsm:SupplyChainTradeTransaction></rsm:CrossIndustryInvoice>";
            invDoc.embedInvoice(ciiXml);
            var inv = invDoc.getInvoice();
            if (!inv || inv.invoiceNumber !== "INV-2026-01") throw new Error("embedInvoice/getInvoice failed");

            // Signature widget + PDFPKCS7Signer
            var sigPage = doc.loadPage(0);
            var sigW = sigPage.createWidget("Signature", "SigField1", [20, 115, 180, 145]);
            var signer = new PDFPKCS7Signer(scriptArgs[0], "testpass");
            if (signer.maxDigestLen() < 1024 || !signer.checkCertificate()) {
                throw new Error("PDFPKCS7Signer check failed");
            }
            if (signer.getSubject().indexOf("RuPDF Test Signer") < 0) {
                throw new Error("PDFPKCS7Signer subject mismatch: " + signer.getSubject());
            }
            sigW.sign(signer);
            doc.save(scriptArgs[1]);

            var signedDoc = PDFDocument.openDocument(scriptArgs[1]);
            if (signedDoc.countSignatures() !== 1) throw new Error("countSignatures failed");
            var signedWidgets = signedDoc.loadPage(0).getWidgets();
            var foundSig = null;
            for (var w = 0; w < signedWidgets.length; w++) {
                if (signedWidgets[w].getFieldType() === "Signature") foundSig = signedWidgets[w];
            }
            if (!foundSig || !foundSig.isSigned() || !foundSig.checkDigest() || foundSig.incrementalChangeSinceSigning()) {
                throw new Error("signed widget digest check failed");
            }
            print("FULL_PDF_JS_OK");
        "#;

        let config = ScriptConfig {
            file_access: FileAccess::AllowedDirs(vec![tmp.path.clone()]),
            script_args: vec![pfx_path, signed_out.clone(), io_probe],
            ..ScriptConfig::default()
        };
        let outcome = run_script("pdf_full.js", script, config).expect("pdf_full script");
        assert!(
            outcome.stdout.contains("FULL_PDF_JS_OK"),
            "stdout: {}",
            outcome.stdout
        );
        assert!(fs::metadata(&signed_out).expect("signed pdf").len() > 100);

        // Test persistent multi-line REPL state (`run_repl_lines`) and `exit(code)`.
        let repl_out = script::run_repl_lines(
            &["var acc = 19;", "acc + 23", "exit(5)", "acc = 999"],
            ScriptConfig::default(),
        )
        .expect("repl lines");
        assert_eq!(repl_out.exit_code, 5);
        assert!(
            repl_out.stdout.contains("42"),
            "repl stdout: {}",
            repl_out.stdout
        );
    }

    #[test]
    fn cli_draw_options_aa_pbm_diagnostics_muraster_grep_index_and_wrt15() {
        use rupdf_pdf::interactive::{Appearances, FieldKind, FieldValue, FormEdit, WritePolicy};
        use rupdf_pdf::syntax::write::{WriteOptions, save};
        use rupdf_pdf::syntax::{Dict, Edit, File, Object, Stream};

        let tmp = TempDir::new("cli_wave_d_parity");
        let p1_txt = tmp.file("p1.txt");
        let p2_txt = tmp.file("p2.txt");
        let pdf = tmp.file("doc.pdf");

        fs::write(
            &p1_txt,
            "%%MediaBox 0 0 120 80\n\
             %%Font F1 Helvetica\n\
             0.8 0.1 0.1 rg 10 10 50 40 re f\n\
             BT /F1 12 Tf 10 60 Td (FirstPage needle-alpha) Tj ET\n",
        )
        .expect("write p1");
        fs::write(
            &p2_txt,
            "%%MediaBox 0 0 120 80\n\
             %%Font F1 Helvetica\n\
             0.1 0.6 0.2 rg 15 15 60 40 re f\n\
             BT /F1 12 Tf 10 60 Td (SecondPage needle-beta) Tj ET\n",
        )
        .expect("write p2");
        let (code, _, err) = exec(&["create", "-o", &pdf, &p1_txt, &p2_txt]);
        assert_eq!(code, EXIT_OK, "create stderr: {err}");

        // 1. `draw -O quality=50` vs `quality=95` (`OUT-02`, `OUT-06`).
        let jpg50 = tmp.file("q50.jpg");
        let jpg95 = tmp.file("q95.jpg");
        let (code, _, err) = exec(&["draw", "-O", "quality=50", "-o", &jpg50, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw quality=50 stderr: {err}");
        let (code, _, err) = exec(&["draw", "-O", "quality=95", "-o", &jpg95, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw quality=95 stderr: {err}");
        let len50 = fs::metadata(&jpg50).expect("jpg50").len();
        let len95 = fs::metadata(&jpg95).expect("jpg95").len();
        assert!(
            len50 < len95,
            "expected quality=50 ({len50} B) < quality=95 ({len95} B)"
        );

        // 2. `draw -A 4`, `-A 9` (cop), `-A 10` (app), and `-A 11` error (`OUT-09`).
        let aa4_png = tmp.file("aa4.png");
        let aa9_png = tmp.file("aa9.png");
        let aa10_png = tmp.file("aa10.png");
        assert_eq!(
            exec(&["draw", "-A", "4", "-o", &aa4_png, &pdf, "1"]).0,
            EXIT_OK
        );
        assert_eq!(
            exec(&["draw", "-A", "9", "-o", &aa9_png, &pdf, "1"]).0,
            EXIT_OK
        );
        assert_eq!(
            exec(&["draw", "-A", "10", "-o", &aa10_png, &pdf, "1"]).0,
            EXIT_OK
        );
        let (bad_aa_code, _, bad_aa_err) = exec(&["draw", "-A", "11", "-o", &aa4_png, &pdf, "1"]);
        assert_eq!(
            bad_aa_code, EXIT_USAGE,
            "expected -A 11 usage error: {bad_aa_err}"
        );

        // 3. `draw -F pbm`, `draw -F pgm`, `draw -F pkm -c cmyk`, `-c mono`, `-N`, `-M 2` (`OUT-08`, `OUT-14`).
        let pbm_path = tmp.file("out.pbm");
        let pgm_path = tmp.file("out.pgm");
        let pkm_path = tmp.file("out.pkm");
        let mono_png = tmp.file("mono.png");
        let spot_png = tmp.file("spot.png");

        let (code, _, err) = exec(&["draw", "-F", "pbm", "-o", &pbm_path, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw pbm stderr: {err}");
        assert!(
            fs::read(&pbm_path).expect("pbm").starts_with(b"P4\n"),
            "expected binary PBM (P4) header"
        );

        let (code, _, err) = exec(&["draw", "-F", "pgm", "-o", &pgm_path, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw pgm stderr: {err}");
        assert!(
            fs::read(&pgm_path).expect("pgm").starts_with(b"P5\n"),
            "expected binary PGM (P5) header"
        );

        let (code, _, err) = exec(&[
            "draw", "-F", "pkm", "-c", "cmyk", "-o", &pkm_path, &pdf, "1",
        ]);
        assert_eq!(code, EXIT_OK, "draw pkm stderr: {err}");
        assert!(fs::metadata(&pkm_path).expect("pkm").len() > 16);

        let (code, _, err) = exec(&["draw", "-c", "mono", "-o", &mono_png, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw -c mono stderr: {err}");
        assert!(
            fs::read(&mono_png)
                .expect("mono png")
                .starts_with(b"\x89PNG")
        );

        let (code, _, err) = exec(&["draw", "-N", "-M", "2", "-o", &spot_png, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw -N -M 2 stderr: {err}");

        // 4. Incompatible flag rejection on Office output (`OUT-07`) and SVG `-w`/`-r` forwarding.
        let docx_path = tmp.file("out.docx");
        let (bad_tint_code, _, bad_tint_err) = exec(&[
            "draw",
            "--tint",
            "000000,FFFFFF",
            "-F",
            "docx",
            "-o",
            &docx_path,
            &pdf,
        ]);
        assert_eq!(
            bad_tint_code, EXIT_USAGE,
            "expected --tint on docx to fail with usage error: {bad_tint_err}"
        );
        let svg_scaled = tmp.file("scaled.svg");
        let (code, _, err) = exec(&[
            "draw",
            "-w",
            "240",
            "-r",
            "144",
            "-F",
            "svg",
            "-o",
            &svg_scaled,
            &pdf,
            "1",
        ]);
        assert_eq!(code, EXIT_OK, "draw svg -w -r stderr: {err}");
        assert!(
            fs::read_to_string(&svg_scaled)
                .expect("svg")
                .contains("width=\"240pt\"")
        );

        // 5. Unknown-option diagnostics emitted to stderr across `draw`, `convert`, and `muraster` (`OUT-10`),
        //    plus `muraster -G 1.8 --overprint 0 -P` forwarding (`OUT-11`).
        let typo_jpg = tmp.file("typo.jpg");
        let (code, _, draw_warn) = exec(&["draw", "-O", "qualty=50", "-o", &typo_jpg, &pdf, "1"]);
        assert_eq!(code, EXIT_OK, "draw typo stderr: {draw_warn}");
        assert!(
            draw_warn.contains("warning:")
                && draw_warn.contains("qualty")
                && draw_warn.contains("quality"),
            "expected typo suggestion on draw stderr, got: {draw_warn:?}"
        );

        let conv_typo_jpg = tmp.file("conv_typo.jpg");
        let (code, _, conv_warn) = exec(&[
            "convert",
            "-O",
            "qualty=50",
            "-o",
            &conv_typo_jpg,
            &pdf,
            "1",
        ]);
        assert_eq!(code, EXIT_OK, "convert typo stderr: {conv_warn}");
        assert!(
            conv_warn.contains("warning:") && conv_warn.contains("quality"),
            "expected typo suggestion on convert stderr, got: {conv_warn:?}"
        );

        let mur_out = tmp.file("mur.pwg");
        let (code, _, mur_clean_err) = exec_muraster(&[
            "-r",
            "72",
            "-G",
            "1.8",
            "--overprint",
            "0",
            "-P",
            "-F",
            "pwg",
            "-o",
            &mur_out,
            &pdf,
        ]);
        assert_eq!(
            code, EXIT_OK,
            "muraster -G --overprint -P stderr: {mur_clean_err}"
        );
        assert!(
            !mur_clean_err.contains("unknown option"),
            "muraster flags must not emit unknown option warnings: {mur_clean_err:?}"
        );

        let mur_typo = tmp.file("mur_typo.jpg");
        let (code, _, mur_warn) = exec_muraster(&[
            "-r",
            "72",
            "-F",
            "jpg",
            "-O",
            "qualty=60",
            "-o",
            &mur_typo,
            &pdf,
            "1",
        ]);
        assert_eq!(code, EXIT_OK, "muraster typo stderr: {mur_warn}");
        assert!(
            mur_warn.contains("warning:") && mur_warn.contains("quality"),
            "expected typo suggestion on muraster stderr, got: {mur_warn:?}"
        );

        // 6. `grep --index <file>` + `--keep-lines` / `--keep-paragraphs` / `--keep-hyphens` (`TXT-02`, `TXT-04`).
        let idx_file = tmp.file("doc.sidx");
        let (code, grep_out_1, err) = exec(&[
            "grep",
            "--index",
            &idx_file,
            "--keep-lines",
            "--keep-paragraphs",
            "--keep-hyphens",
            "--json",
            "needle-beta",
            &pdf,
        ]);
        assert_eq!(code, EXIT_OK, "grep build index stderr: {err}");
        assert!(
            fs::read(&idx_file)
                .expect("read sidx")
                .starts_with(b"RuPDFsi\x01"),
            "expected persistent SearchIndex header"
        );
        let g1: Value = serde_json::from_str(&grep_out_1).expect("grep json 1");
        assert_eq!(g1["total_matches"], 1);
        assert_eq!(g1["files"][0]["matches"][0]["page"], 2);

        let (code, grep_out_2, err) =
            exec(&["grep", "--index", &idx_file, "--json", "needle-beta", &pdf]);
        assert_eq!(code, EXIT_OK, "grep reuse index stderr: {err}");
        let g2: Value = serde_json::from_str(&grep_out_2).expect("grep json 2");
        assert_eq!(g2["total_matches"], 1);
        assert_eq!(g2["files"][0]["matches"][0]["page"], 2);

        // 7. `barcode -h` documents all BAR-17 flags.
        let (code, bc_help, err) = exec(&["barcode", "-h"]);
        assert_eq!(code, EXIT_OK, "barcode -h stderr: {err}");
        for required_flag in [
            "--addon",
            "--eci",
            "--checksum",
            "--aztec",
            "--dm-shape",
            "--maxicode-mode",
            "--pdf417-cols",
            "--bar-height",
            "--max",
        ] {
            assert!(
                bc_help.contains(required_flag),
                "barcode -h missing {required_flag}: {bc_help}"
            );
        }

        // 8. CLI FDF import/export, Factur-X / ZUGFeRD invoice embedding, and PDF portfolio (`WRT-15`).
        let form_src_pdf = tmp.file("form_src.pdf");
        let form_dst_pdf = tmp.file("form_dst.pdf");
        let form_updated_pdf = tmp.file("form_updated.pdf");
        let exported_fdf = tmp.file("fields.fdf");

        let make_form_pdf = |path: &str, value: Option<&str>| {
            let mut edit = Edit::new(&File::empty());
            let content_ref = edit.add(Stream::new(Dict::new(), Vec::new()));
            let mut page_dict = Dict::new();
            page_dict.set("Type", Object::name("Page"));
            page_dict.set(
                "MediaBox",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(200),
                    Object::Int(120),
                ],
            );
            page_dict.set("Contents", content_ref);
            edit.insert_page(0, page_dict).expect("insert form page");
            let mut looks = Appearances::new(rupdf_pdf::resource::LoaderOptions::default());
            let field_id = FormEdit::new(&mut edit)
                .create_field(
                    0,
                    "applicant.name",
                    FieldKind::Text,
                    rupdf_core::Rect::new(10.0, 20.0, 160.0, 45.0),
                    &mut looks,
                )
                .expect("create text field");
            if let Some(val) = value {
                FormEdit::new(&mut edit)
                    .set_value(
                        field_id,
                        &FieldValue::Text(val.to_owned()),
                        WritePolicy::BypassReadOnly,
                        &mut looks,
                    )
                    .expect("set field text");
            }
            looks.finish(&mut edit).expect("finish form appearances");
            save(&edit.commit(), path, &WriteOptions::default()).expect("save form pdf");
        };
        make_form_pdf(&form_src_pdf, Some("Grace Hopper"));
        make_form_pdf(&form_dst_pdf, None);

        let (code, _, err) = exec(&["form", "--fdf", "-o", &exported_fdf, &form_src_pdf]);
        assert_eq!(code, EXIT_OK, "form --fdf export stderr: {err}");
        assert!(
            fs::read(&exported_fdf)
                .expect("read fdf")
                .starts_with(b"%FDF-1.2"),
            "expected %FDF-1.2 header"
        );

        let (code, imp_json, err) = exec(&[
            "form",
            "--fdf",
            "--import",
            &exported_fdf,
            "-o",
            &form_updated_pdf,
            "--json",
            &form_dst_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "form --fdf import stderr: {err}");
        let imp_j: Value = serde_json::from_str(&imp_json).expect("import json");
        assert_eq!(imp_j["fields_updated"], 1);
        let (code, show_form_out, err) = exec(&["show", &form_updated_pdf, "form"]);
        assert_eq!(code, EXIT_OK, "show form stderr: {err}");
        assert!(
            show_form_out.contains("Grace Hopper"),
            "expected imported FDF field value, got: {show_form_out}"
        );

        // Attach file + set portfolio layout, and embed Factur-X invoice on a PDF/A-3b-clean PDF (`attach` and `info`).
        let invoice_xml = tmp.file("factur-x.xml");
        let note_file = tmp.file("notes.txt");
        let attached_pdf = tmp.file("attached.pdf");
        let invoice_src_txt = tmp.file("invoice_src.txt");
        let invoice_src_pdf = tmp.file("invoice_src.pdf");
        let portfolio_pdf = tmp.file("portfolio.pdf");
        fs::write(&note_file, "Portfolio attachment payload").expect("write note");
        fs::write(
            &invoice_src_txt,
            "%%MediaBox 0 0 120 80\n0.2 0.3 0.4 rg 10 10 50 40 re f\n",
        )
        .expect("write invoice src");
        let (code, _, err) = exec(&["create", "-o", &invoice_src_pdf, &invoice_src_txt]);
        assert_eq!(code, EXIT_OK, "create invoice_src stderr: {err}");
        fs::write(
            &invoice_xml,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <rsm:CrossIndustryInvoice xmlns:rsm=\"urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100\" \
             xmlns:ram=\"urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100\">\
             <rsm:ExchangedDocumentContext><ram:GuidelineSpecifiedDocumentContextParameter>\
             <ram:ID>urn:cen.eu:en16931:2017</ram:ID></ram:GuidelineSpecifiedDocumentContextParameter></rsm:ExchangedDocumentContext>\
             <rsm:ExchangedDocument><ram:ID>INV-CLI-900</ram:ID></rsm:ExchangedDocument>\
             <rsm:SupplyChainTradeTransaction><ram:ApplicableHeaderTradeSettlement>\
             <ram:InvoiceCurrencyCode>USD</ram:InvoiceCurrencyCode>\
             <ram:SpecifiedTradeSettlementHeaderMonetarySummation><ram:GrandTotalAmount>450.00</ram:GrandTotalAmount></ram:SpecifiedTradeSettlementHeaderMonetarySummation>\
             </ram:ApplicableHeaderTradeSettlement></rsm:SupplyChainTradeTransaction></rsm:CrossIndustryInvoice>",
        )
        .expect("write invoice xml");

        let (code, _, err) = exec(&[
            "attach",
            "--add",
            &note_file,
            "--portfolio",
            "tile",
            "-o",
            &attached_pdf,
            "--json",
            &pdf,
        ]);
        assert_eq!(code, EXIT_OK, "attach --add stderr: {err}");

        let (code, attach_out, err) = exec(&[
            "attach",
            "--embed-invoice",
            &invoice_xml,
            "--portfolio",
            "tile",
            "-o",
            &portfolio_pdf,
            "--json",
            &invoice_src_pdf,
        ]);
        assert_eq!(code, EXIT_OK, "attach stderr: {err}");
        let att_j: Value = serde_json::from_str(&attach_out).expect("attach json");
        assert_eq!(att_j["portfolio"]["view"], "tile");
        assert_eq!(att_j["invoice"]["invoice_number"], "INV-CLI-900");

        let (code, info_port_out, err) = exec(&["info", "-Z", "--json", &portfolio_pdf]);
        assert_eq!(code, EXIT_OK, "info -Z portfolio stderr: {err}");
        let info_p: Value = serde_json::from_str(&info_port_out).expect("info portfolio json");
        assert_eq!(info_p["portfolio"]["view"], "tile");
        assert_eq!(info_p["invoice"]["invoice_number"], "INV-CLI-900");
        assert_eq!(info_p["invoice"]["grand_total"], "450.00");
    }
}
