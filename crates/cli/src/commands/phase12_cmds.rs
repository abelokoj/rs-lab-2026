//! Phase 12 CLI subcommands: `barcode` (20-symbology encode/decode) and `ocr` (selective/full parallel OCR).

use std::fs;
use std::path::Path;

use rupdf::{Document, OpenOptions};
use rupdf_barcode::{
    AsciiMode, AztecStyle, BarcodeColor, BarcodeFormat, BinarizerMode, ChecksumMode,
    DataMatrixShape, DecodeOptions, DecodedBarcode, EccLevel, EncodeOptions, Gs1Mode, HriMode,
    MaxiCodeMode, RotationMode, ScanEffort, StackedMode, decode_image, decode_page, encode,
};
use rupdf_codec::image::encode::{jpeg, png, pnm};
use rupdf_codec::image::{
    DecodeOptions as ImgDecodeOptions, decode_image as decode_raster, detect as detect_image,
};
use rupdf_core::{Limits, Rect};
use rupdf_ocr::{
    BinarizeMethod, CtcDecodeMode, DeskewMode, InvisibleTextPolicy, LanguageSpec, OcrEngineKind,
    OcrOptions, OcrOutputFormat, OcrScope, OcrWriteOptions, OrientationMode, PageOcrDecision,
    ocr_document, write_ocr_output,
};
use rupdf_pdf::writer::{PdfWriteOptions, PdfWriter};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::commands::draw::{
    CliOcrEngineRequest, build_ocr_engine, load_optional_ocr_font, resolve_ocr_model_dirs,
};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, apply_parsed_resource_dirs, parse_hex_rgb, write_output_bytes};
use crate::pages::parse_page_ranges;

const BARCODE_SHORT: &str = "dcF:o:r:R:e:s:qtp:";
const BARCODE_LONG: &[LongFlag] = &[
    LongFlag::switch("decode"),
    LongFlag::value("create"),
    LongFlag::value("content"),
    LongFlag::switch("stdout"),
    LongFlag::value("format"),
    LongFlag::value("output"),
    LongFlag::value("dpi"),
    LongFlag::value("rotation"),
    LongFlag::value("ecc"),
    LongFlag::value("scale"),
    LongFlag::value("quiet-zone"),
    LongFlag::switch("no-quiet-zone"),
    LongFlag::value("hri"),
    LongFlag::value("effort"),
    LongFlag::value("binarizer"),
    LongFlag::value("fg"),
    LongFlag::value("bg"),
    LongFlag::value("bar-height"),
    LongFlag::switch("gs1"),
    LongFlag::switch("full-ascii"),
    LongFlag::switch("stacked"),
    LongFlag::value("checksum"),
    LongFlag::value("aztec"),
    LongFlag::value("dm-shape"),
    LongFlag::value("maxicode-mode"),
    LongFlag::value("pdf417-cols"),
    LongFlag::value("addon"),
    LongFlag::value("eci"),
    LongFlag::value("max"),
    LongFlag::value("password"),
    LongFlag::switch("list-formats"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

const OCR_SHORT: &str = "o:F:l:d:r:p:T:O:";
const OCR_LONG: &[LongFlag] = &[
    LongFlag::value("output"),
    LongFlag::value("format"),
    LongFlag::value("lang"),
    LongFlag::value("language"),
    LongFlag::value("models"),
    LongFlag::value("model-dir"),
    LongFlag::value("scope"),
    LongFlag::value("engine"),
    LongFlag::switch("template-ocr"),
    LongFlag::value("font"),
    LongFlag::switch("ignore-invisible"),
    LongFlag::value("min-chars"),
    LongFlag::value("min-confidence"),
    LongFlag::value("binarize"),
    LongFlag::switch("no-deskew"),
    LongFlag::switch("no-orientation"),
    LongFlag::value("ctc-beam"),
    LongFlag::value("password"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs `rupdf barcode`.
pub(crate) fn run_barcode(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: BARCODE_SHORT,
        long: BARCODE_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help {
        write_barcode_help(io)?;
        return Ok(());
    }

    if parsed.has_long("list-formats") {
        if json_mode {
            let formats: Vec<Value> = BarcodeFormat::ALL
                .iter()
                .map(|f| {
                    json!({
                        "name": f.mutool_name(),
                        "canonical": f.canonical_name(),
                        "is_2d": f.is_two_dimensional(),
                        "default_quiet_zone": f.default_quiet_zone(),
                    })
                })
                .collect();
            io.write_json(&json!({
                "command": "barcode",
                "formats": formats,
            }))?;
        } else {
            for f in BarcodeFormat::ALL {
                writeln!(
                    io.stdout,
                    "{:<18} {:<24} {}",
                    f.mutool_name(),
                    f.canonical_name(),
                    if f.is_two_dimensional() { "2D" } else { "1D" }
                )?;
            }
        }
        return Ok(());
    }

    let is_create = parsed.has('c')
        || parsed.long_value("content").is_some()
        || parsed.long_value("create").is_some();
    if is_create {
        let payload = parsed
            .long_value("content")
            .or_else(|| parsed.long_value("create"))
            .or_else(|| parsed.positionals().first().map(String::as_str))
            .ok_or_else(|| {
                CliError::usage(
                    "barcode create mode (-c) requires payload text (positional or --content <text>)",
                )
            })?;
        return run_barcode_encode(payload, &parsed, json_mode, io);
    }
    if parsed.has('d') || parsed.has_long("decode") || !parsed.positionals().is_empty() {
        return run_barcode_decode(&parsed, json_mode, io);
    }

    write_barcode_help(io)?;
    Ok(())
}

fn run_barcode_encode(
    payload: &str,
    parsed: &ParsedArgs,
    json_mode: bool,
    io: &mut RunIo<'_>,
) -> CliResult<()> {
    let format_name = parsed
        .value('F')
        .or_else(|| parsed.long_value("format"))
        .unwrap_or("qrcode");
    let format = BarcodeFormat::from_name(format_name)
        .ok_or_else(|| CliError::usage(format!("unknown barcode format {format_name:?}")))?;

    let mut opts = EncodeOptions::default();
    if let Some(ecc) = parsed.value('e').or_else(|| parsed.long_value("ecc")) {
        opts.ecc = parse_ecc(ecc)?;
    }
    if let Some(scale) = parsed.value('s').or_else(|| parsed.long_value("scale")) {
        opts.module_size = scale
            .parse::<u32>()
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| CliError::usage(format!("invalid module scale {scale:?}")))?;
    }
    if let Some(qz) = parsed.long_value("quiet-zone") {
        opts.quiet_zone = Some(
            qz.parse::<u32>()
                .map_err(|_| CliError::usage(format!("invalid quiet zone {qz:?}")))?,
        );
    } else if parsed.has_long("no-quiet-zone") {
        opts.quiet_zone = Some(0);
    } else if parsed.has('q') {
        opts.quiet_zone = Some(format.default_quiet_zone().max(4));
    }
    if let Some(h) = parsed.long_value("bar-height") {
        opts.bar_height = h
            .parse::<u32>()
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| CliError::usage(format!("invalid bar-height {h:?}")))?;
    }
    if let Some(hri) = parsed.long_value("hri") {
        opts.hri = match hri.to_ascii_lowercase().as_str() {
            "none" | "off" | "0" => HriMode::None,
            "below" | "bottom" => HriMode::Below,
            "above" | "top" => HriMode::Above,
            _ => {
                return Err(CliError::usage(format!(
                    "invalid --hri {hri:?}; expected none, below, or above"
                )));
            }
        };
    } else if parsed.has('t') {
        opts.hri = HriMode::Below;
    }
    if parsed.has_long("gs1") {
        opts.gs1 = Gs1Mode::Gs1;
    }
    if parsed.has_long("full-ascii") {
        opts.ascii = AsciiMode::FullAscii;
    }
    if parsed.has_long("stacked") {
        opts.stacked = StackedMode::Stacked;
    }
    if let Some(cs) = parsed.long_value("checksum") {
        opts.checksum = parse_checksum(cs)?;
    }
    if let Some(fg) = parsed.long_value("fg") {
        opts.foreground = BarcodeColor::from_rgba8(parse_hex_rgb(fg)?);
    }
    if let Some(bg) = parsed.long_value("bg") {
        opts.background = BarcodeColor::from_rgba8(parse_hex_rgb(bg)?);
    }
    if let Some(az) = parsed.long_value("aztec") {
        opts.aztec_style = match az.to_ascii_lowercase().as_str() {
            "auto" => AztecStyle::Auto,
            "compact" => AztecStyle::Compact,
            "full" | "full-range" => AztecStyle::FullRange,
            _ => return Err(CliError::usage(format!("invalid --aztec {az:?}"))),
        };
    }
    if let Some(dm) = parsed.long_value("dm-shape") {
        opts.data_matrix_shape = match dm.to_ascii_lowercase().as_str() {
            "auto" => DataMatrixShape::Auto,
            "square" => DataMatrixShape::Square,
            "rect" | "rectangular" => DataMatrixShape::Rectangular,
            _ => return Err(CliError::usage(format!("invalid --dm-shape {dm:?}"))),
        };
    }
    if let Some(mode) = parsed.long_value("maxicode-mode") {
        let num = mode
            .parse::<u8>()
            .ok()
            .and_then(MaxiCodeMode::from_number)
            .ok_or_else(|| CliError::usage(format!("invalid --maxicode-mode {mode:?}")))?;
        opts.maxicode_mode = num;
    }
    if let Some(cols) = parsed.long_value("pdf417-cols") {
        let num = cols
            .parse::<u8>()
            .ok()
            .filter(|&v| (1..=30).contains(&v))
            .ok_or_else(|| CliError::usage(format!("invalid --pdf417-cols {cols:?}")))?;
        opts.pdf417_columns = Some(num);
    }
    if let Some(addon) = parsed.long_value("addon") {
        opts.addon = Some(addon.to_owned());
    }
    if let Some(eci) = parsed.long_value("eci") {
        opts.eci = Some(
            eci.parse::<u32>()
                .map_err(|_| CliError::usage(format!("invalid --eci {eci:?}")))?,
        );
    }

    let symbol = encode(format, payload, &opts)?;

    let raw_output = parsed.value('o').or_else(|| parsed.long_value("output"));
    let to_stdout = parsed.has_long("stdout") || raw_output == Some("-");
    let output_path = if to_stdout {
        None
    } else {
        Some(raw_output.unwrap_or("out.png"))
    };
    let ext = output_path
        .and_then(|p| Path::new(p).extension())
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "png".to_owned());

    let bytes: Vec<u8> = match ext.as_str() {
        "svg" => symbol.to_svg(opts.module_size as f32).into_bytes(),
        "pdf" => {
            let w = (symbol.total_width() as f32) * (opts.module_size as f32);
            let h = (symbol.total_height() as f32) * (opts.module_size as f32);
            let list = symbol.to_display_list(Rect::new(0.0, 0.0, w, h));
            let mut writer = PdfWriter::new(Vec::new(), PdfWriteOptions::default())?;
            writer.add_page(&list)?;
            writer.finish()?
        }
        "png" => {
            let img = symbol.to_image_data(opts.module_size)?;
            png(&img)?
        }
        "jpg" | "jpeg" => {
            let img = symbol.to_image_data(opts.module_size)?;
            jpeg(&img, 95)?
        }
        "pnm" | "ppm" | "pgm" => {
            let img = symbol.to_image_data(opts.module_size)?;
            pnm(&img)?
        }
        other => {
            return Err(CliError::usage(format!(
                "unsupported barcode output extension {other:?}; use .png, .svg, .pdf, .jpg, or .ppm"
            )));
        }
    };

    if output_path.is_some() {
        write_output_bytes(io, output_path, &bytes)?;
    } else if !json_mode {
        io.stdout.write_all(&bytes)?;
    }

    if json_mode {
        io.write_json(&json!({
            "command": "barcode",
            "mode": "encode",
            "format": symbol.format().mutool_name(),
            "canonical_format": symbol.format().canonical_name(),
            "payload": symbol.payload_text(),
            "width_modules": symbol.width(),
            "height_modules": symbol.height(),
            "total_width_modules": symbol.total_width(),
            "total_height_modules": symbol.total_height(),
            "version": symbol.version(),
            "output": output_path,
            "bytes": bytes.len(),
        }))?;
    } else if let Some(out) = output_path {
        writeln!(
            io.stdout,
            "encoded {} ({}x{} modules) -> {out}",
            symbol.format().canonical_name(),
            symbol.total_width(),
            symbol.total_height()
        )?;
    }

    Ok(())
}

fn run_barcode_decode(parsed: &ParsedArgs, json_mode: bool, io: &mut RunIo<'_>) -> CliResult<()> {
    if parsed.positionals().is_empty() {
        return Err(CliError::usage("barcode decode requires an input file"));
    }
    let input = &parsed.positionals()[0];
    let page_specs = &parsed.positionals()[1..];

    let mut opts = DecodeOptions::default();
    if let Some(fmt_str) = parsed.value('F').or_else(|| parsed.long_value("format")) {
        for part in fmt_str.split(',').filter(|s| !s.trim().is_empty()) {
            let fmt = BarcodeFormat::from_name(part)
                .ok_or_else(|| CliError::usage(format!("unknown barcode format {part:?}")))?;
            opts.formats.push(fmt);
        }
    }
    if let Some(dpi_str) = parsed.value('r').or_else(|| parsed.long_value("dpi")) {
        opts.render_dpi = dpi_str
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 36.0)
            .ok_or_else(|| CliError::usage(format!("invalid DPI {dpi_str:?}")))?;
    }
    if let Some(rot) = parsed.value('R').or_else(|| parsed.long_value("rotation")) {
        opts.rotation = match rot.to_ascii_lowercase().as_str() {
            "auto" => RotationMode::Auto,
            "cardinal" | "90" => RotationMode::Cardinal,
            "upright" | "0" | "none" => RotationMode::UprightOnly,
            _ => return Err(CliError::usage(format!("invalid rotation mode {rot:?}"))),
        };
    }
    if let Some(effort) = parsed.long_value("effort") {
        opts.effort = match effort.to_ascii_lowercase().as_str() {
            "fast" => ScanEffort::Fast,
            "normal" => ScanEffort::Normal,
            "try-harder" | "hard" | "exhaustive" => ScanEffort::TryHarder,
            _ => return Err(CliError::usage(format!("invalid --effort {effort:?}"))),
        };
    }
    if let Some(bin) = parsed.long_value("binarizer") {
        opts.binarizer = match bin.to_ascii_lowercase().as_str() {
            "auto" => BinarizerMode::Auto,
            "otsu" | "global" => BinarizerMode::GlobalOtsu,
            "adaptive" | "local" => BinarizerMode::LocalAdaptive,
            _ => return Err(CliError::usage(format!("invalid --binarizer {bin:?}"))),
        };
    }
    if let Some(max_s) = parsed.long_value("max") {
        opts.max_results = max_s
            .parse::<usize>()
            .map_err(|_| CliError::usage(format!("invalid --max {max_s:?}")))?;
    }
    if parsed.has_long("full-ascii") {
        opts.ascii = AsciiMode::FullAscii;
    }
    if let Some(cs) = parsed.long_value("checksum") {
        opts.verify_code39_checksum = parse_checksum(cs)?;
    }

    let raw_bytes = fs::read(input)
        .map_err(|err| CliError::runtime(format!("cannot read {input:?}: {err}")))?;
    let mut entries: Vec<(usize, DecodedBarcode)> = Vec::new();

    if detect_image(&raw_bytes).is_some() && page_specs.is_empty() {
        let img = decode_raster(&raw_bytes, &ImgDecodeOptions::default())?;
        let found = decode_image(&img, &opts)?;
        for item in found {
            entries.push((1, item));
        }
    } else {
        let mut open_opts = OpenOptions::default();
        if let Some(pw) = parsed.value('p').or_else(|| parsed.long_value("password")) {
            open_opts = open_opts.with_password(pw);
        }
        open_opts = apply_parsed_resource_dirs(open_opts, parsed)?;
        let doc = Document::open_with(input, &open_opts)?;
        if doc.needs_password() {
            return Err(CliError::runtime(format!(
                "document {input:?} requires a password (pass -p)"
            )));
        }
        let page_count = doc.try_page_count(doc.cancel_token())?;
        let pages = parse_page_ranges(page_specs, page_count)?;
        for &page_index in &pages {
            let page = doc.page(page_index)?;
            let list = page.display_list()?;
            let found = decode_page(&list, &opts)?;
            for item in found {
                entries.push((page_index + 1, item));
            }
        }
    }

    if json_mode {
        let decoded_json: Vec<Value> = entries
            .iter()
            .map(|(page, b)| {
                json!({
                    "page": page,
                    "format": b.format.mutool_name(),
                    "canonical_format": b.format.canonical_name(),
                    "text": b.text,
                    "orientation_degrees": b.orientation.degrees(),
                    "version": b.version,
                    "eci": b.eci,
                    "addon": b.addon,
                    "errors_corrected": b.errors_corrected,
                    "quad": [
                        b.quad.ul.x, b.quad.ul.y,
                        b.quad.ur.x, b.quad.ur.y,
                        b.quad.ll.x, b.quad.ll.y,
                        b.quad.lr.x, b.quad.lr.y,
                    ],
                })
            })
            .collect();
        io.write_json(&json!({
            "command": "barcode",
            "mode": "decode",
            "input": input,
            "count": decoded_json.len(),
            "barcodes": decoded_json,
        }))?;
    } else {
        for (page, b) in &entries {
            writeln!(
                io.stdout,
                "page {page}: {} ({:.0}deg): {}",
                b.format.mutool_name(),
                b.orientation.degrees(),
                b.text
            )?;
        }
    }

    Ok(())
}

fn parse_ecc(raw: &str) -> CliResult<EccLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(EccLevel::Auto),
        "l" | "low" => Ok(EccLevel::Low),
        "m" | "medium" => Ok(EccLevel::Medium),
        "q" | "quartile" => Ok(EccLevel::Quartile),
        "h" | "high" => Ok(EccLevel::High),
        other => other
            .parse::<u8>()
            .map(EccLevel::Level)
            .map_err(|_| CliError::usage(format!("invalid ECC level {raw:?}"))),
    }
}

fn parse_checksum(raw: &str) -> CliResult<ChecksumMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(ChecksumMode::Auto),
        "include" | "yes" | "on" => Ok(ChecksumMode::Include),
        "omit" | "no" | "off" => Ok(ChecksumMode::Omit),
        _ => Err(CliError::usage(format!("invalid --checksum {raw:?}"))),
    }
}

fn write_barcode_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} barcode [options] [file [pages...]]\n\
           or: {} barcode -c [options] <text>\n\
         \n\
         Decode or encode 20 1D and 2D barcode symbologies.\n\
         \n\
         Options:\n\
           -d / --decode           Decode barcodes from a document or raster image\n\
           -c                      Create/encode mode (takes positional text or --content <text>)\n\
           --content <text>        Explicit payload text to encode (alias: --create)\n\
           -F / --format <fmt>     Symbology format(s) (qrcode, code128, ean13, pdf417, datamatrix, aztec, maxicode, ...)\n\
           -o / --output <path>    Output file for create mode (.png, .svg, .pdf, .jpg, .ppm; default out.png; '-' for stdout)\n\
           --stdout                Write encoded barcode bytes to stdout instead of out.png\n\
           -q                      Include quiet zone border around created barcode\n\
           --quiet-zone <mods>     Explicit quiet zone width in modules (or --no-quiet-zone)\n\
           -t                      Render human-readable text below 1D barcode\n\
           --hri <pos>             Human-readable text placement: none, below, above\n\
           -r / --dpi <dpi>        Render DPI when decoding pages (default 200)\n\
           -R / --rotation <mode>  Decode rotation mode: auto, cardinal, upright\n\
           -e / --ecc <ecc>        ECC level: auto, L, M, Q, H, or numeric\n\
           -s / --scale <px>       Module size in pixels (default 4)\n\
           --bar-height <px>       1D bar height in modules/pixels\n\
           --addon <digits>        2- or 5-digit UPC/EAN supplemental add-on\n\
           --eci <num>             Extended Channel Interpretation designator\n\
           --checksum <mode>       Checksum mode: auto, include, omit\n\
           --aztec <style>         Aztec symbol style: auto, compact, full\n\
           --dm-shape <shape>      Data Matrix shape: auto, square, rect\n\
           --maxicode-mode <2..6>  MaxiCode structured mode (2..6)\n\
           --pdf417-cols <1..30>   PDF417 data column count (1..30)\n\
           --effort <lvl>          Decode effort: fast, normal, try-harder\n\
           --binarizer <m>         Decode binarizer: auto, otsu, adaptive\n\
           --max <N>               Maximum decoded barcodes to return\n\
           --fg / --bg <hex>       Foreground / background hex RGB (#RRGGBB)\n\
           --gs1                   Encode in GS1 application-identifier mode (FNC1)\n\
           --full-ascii            Enable Code 39 / Code 93 full ASCII mode\n\
           --stacked               Use stacked GS1 DataBar layout\n\
           --list-formats          List all supported 1D and 2D barcode formats\n\
           -p / --password <pw>    Password for encrypted documents\n\
           --json                  Emit JSON output",
        io.program, io.program
    )?;
    Ok(())
}

/// Runs `rupdf ocr`.
pub(crate) fn run_ocr(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: OCR_SHORT,
        long: OCR_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} ocr [options] <file> [pages...]\n\
             \n\
             Run selective or full parallel OCR with local .rten / Safetensors models.\n\
             \n\
             Options:\n\
               -o <file>             Output file (default: stdout)\n\
               -F <fmt>              ocr.pdf, ocr.txt, ocr.html, ocr.xhtml, ocr.stext, ocr.stext.json, ocr.trace\n\
               -l <langs>            Languages (default: eng; e.g. eng+deu, chi_sim, jpn_vert, ara)\n\
               -d / --model-dir <d>  Local OCR model directory (repeatable; never downloads)\n\
               --scope <mode>        textless-regions (default), textless-pages, all\n\
               --engine <kind>       auto (default), ocrs, neural, template\n\
               --template-ocr        Explicitly run synthetic offline template OCR without .rten models\n\
               --font <ttf>          Font for template synthesis and/or invisible OCR layer\n\
               --ignore-invisible    Ignore existing 3 Tr text during selective OCR\n\
               --min-chars <N>       Existing char threshold for selective OCR\n\
               --min-confidence <f>  Drop words below confidence 0.0..1.0\n\
               --binarize <mode>     auto, otsu, sauvola, niblack\n\
               --no-deskew           Disable automatic skew correction\n\
               --no-orientation      Disable 0/90/180/270 orientation detection\n\
               --ctc-beam <N>        CTC beam width (1 = greedy, 2..64 = beam search)\n\
               -r <dpi>              Rasterization DPI (default 300)\n\
               -T <threads>          Parallel worker threads\n\
               -p <password>         Password for encrypted PDFs\n\
               -O <options>          Comma-separated OCR options\n\
               --json                Emit JSON OCR summary",
            io.program
        )?;
        return Ok(());
    }

    let input = &parsed.positionals()[0];
    let page_specs = &parsed.positionals()[1..];
    let output_path = parsed.value('o').or_else(|| parsed.long_value("output"));

    let mut ocr_opts = if let Some(opt_str) = parsed.value('O') {
        let (opts, warnings) = OcrOptions::parse(opt_str)?;
        for w in warnings {
            writeln!(io.stderr, "warning: {w}")?;
        }
        opts
    } else {
        OcrOptions::default()
    };

    if let Some(lang) = parsed
        .value('l')
        .or_else(|| parsed.long_value("lang"))
        .or_else(|| parsed.long_value("language"))
    {
        ocr_opts.language = LanguageSpec::parse(lang)?;
    }
    if let Some(dpi) = parsed.parse_f32('r')? {
        if !(18.0..=2400.0).contains(&dpi) {
            return Err(CliError::usage(format!(
                "OCR DPI {dpi} must be in 18..=2400"
            )));
        }
        ocr_opts.dpi = dpi;
    }
    if let Some(scope) = parsed.long_value("scope") {
        ocr_opts.selective.scope = OcrScope::parse(scope)?;
    }
    if parsed.has_long("ignore-invisible") {
        ocr_opts.selective.invisible_text = InvisibleTextPolicy::IgnoreInvisible;
    }
    if let Some(mc) = parsed.long_value("min-chars") {
        ocr_opts.selective.min_existing_chars = mc
            .parse::<usize>()
            .map_err(|_| CliError::usage(format!("invalid --min-chars {mc:?}")))?;
    }
    if let Some(conf) = parsed.long_value("min-confidence") {
        ocr_opts.min_confidence = conf
            .parse::<f32>()
            .ok()
            .filter(|v| (0.0..=1.0).contains(v))
            .ok_or_else(|| CliError::usage(format!("invalid --min-confidence {conf:?}")))?;
    }
    if let Some(bin) = parsed.long_value("binarize") {
        ocr_opts.binarize = match bin.to_ascii_lowercase().as_str() {
            "auto" => BinarizeMethod::Auto,
            "otsu" => BinarizeMethod::Otsu,
            "sauvola" => BinarizeMethod::Sauvola {
                window_size: 25,
                k: 0.28,
                r: 128.0,
            },
            "niblack" => BinarizeMethod::Niblack {
                window_size: 25,
                k: -0.2,
            },
            _ => return Err(CliError::usage(format!("invalid --binarize {bin:?}"))),
        };
    }
    if parsed.has_long("no-deskew") {
        ocr_opts.deskew = DeskewMode::Off;
    }
    if parsed.has_long("no-orientation") {
        ocr_opts.orientation = OrientationMode::Keep;
    }
    if let Some(beam) = parsed.long_value("ctc-beam") {
        let width = beam
            .parse::<usize>()
            .ok()
            .filter(|&w| (1..=64).contains(&w))
            .ok_or_else(|| CliError::usage(format!("invalid --ctc-beam {beam:?}")))?;
        ocr_opts.ctc_decode = if width == 1 {
            CtcDecodeMode::Greedy
        } else {
            CtcDecodeMode::BeamSearch { beam_width: width }
        };
    }

    let format = if let Some(fmt_str) = parsed.value('F').or_else(|| parsed.long_value("format")) {
        OcrOutputFormat::from_name(fmt_str)?
    } else if let Some(out) = output_path {
        OcrOutputFormat::from_path(out).unwrap_or_else(|_| {
            if out.to_ascii_lowercase().ends_with(".pdf") {
                OcrOutputFormat::OcrPdf
            } else {
                OcrOutputFormat::OcrTxt
            }
        })
    } else {
        OcrOutputFormat::OcrTxt
    };

    let custom_font = load_optional_ocr_font(parsed.long_value("font"))?;
    if let Some(eng_name) = parsed.long_value("engine") {
        ocr_opts.engine =
            OcrEngineKind::parse(eng_name).map_err(|err| CliError::usage(err.to_string()))?;
    }
    let explicit_template = parsed.has_long("template-ocr");
    if explicit_template {
        ocr_opts.engine = OcrEngineKind::Template;
    }

    let model_dirs = resolve_ocr_model_dirs(&parsed);
    let (engine, engine_kind) = build_ocr_engine(&CliOcrEngineRequest {
        model_dirs: &model_dirs,
        language: &ocr_opts.language,
        engine_kind: ocr_opts.engine,
        explicit_template,
        custom_font: custom_font.as_ref(),
        limits: &Limits::default(),
    })?;

    let mut open_opts = OpenOptions::default();
    if let Some(pw) = parsed.value('p').or_else(|| parsed.long_value("password")) {
        open_opts = open_opts.with_password(pw);
    }
    open_opts = apply_parsed_resource_dirs(open_opts, &parsed)?;
    let doc = Document::open_with(input, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(format!(
            "document {input:?} requires a password (pass -p)"
        )));
    }
    let page_count = doc.try_page_count(doc.cancel_token())?;
    let pages = parse_page_ranges(page_specs, page_count)?;

    let threads = parsed.parse_u32('T')?.map(|n| n as usize);
    let mut ocr_result = if let Some(num_threads) = threads.filter(|&n| n > 0) {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .build()
            .map_err(|err| CliError::runtime(format!("failed to create thread pool: {err}")))?;
        pool.install(|| {
            ocr_document(
                &doc,
                Some(&pages),
                engine.as_ref(),
                &ocr_opts,
                custom_font.as_ref(),
            )
        })?
    } else {
        ocr_document(
            &doc,
            Some(&pages),
            engine.as_ref(),
            &ocr_opts,
            custom_font.as_ref(),
        )?
    };
    for extra_warn in ocr_opts.diagnostics.take() {
        if !ocr_result.warnings.contains(&extra_warn) {
            ocr_result.warnings.push(extra_warn);
        }
    }

    let mut write_opts = OcrWriteOptions::default();
    write_opts.layer_font = custom_font;
    let payload = write_ocr_output(&ocr_result, format, Vec::new(), &write_opts)?;

    if output_path.is_some() {
        write_output_bytes(io, output_path, &payload)?;
    } else if !json_mode {
        io.stdout.write_all(&payload)?;
    }

    if json_mode {
        let pages_json: Vec<Value> = ocr_result
            .pages
            .iter()
            .map(|p| {
                let decision = match &p.decision {
                    PageOcrDecision::Skip => "skip",
                    PageOcrDecision::WholePage => "whole-page",
                    PageOcrDecision::Regions(_) => "regions",
                };
                let (word_count, text) = match &p.result {
                    Some(res) => {
                        let words: usize = res
                            .blocks
                            .iter()
                            .flat_map(|b| &b.lines)
                            .map(|l| l.words.len())
                            .sum();
                        (words, res.plain_text())
                    }
                    None => (0, String::new()),
                };
                json!({
                    "page": p.page_index + 1,
                    "decision": decision,
                    "words": word_count,
                    "text": text,
                })
            })
            .collect();
        io.write_json(&json!({
            "command": "ocr",
            "input": input,
            "output": output_path,
            "format": format.name(),
            "language": ocr_opts.language.canonical_string(),
            "engine": engine.name(),
            "engine_kind": engine_kind,
            "dpi": ocr_opts.dpi,
            "bytes": payload.len(),
            "warnings": ocr_result.warnings,
            "pages": pages_json,
        }))?;
    }

    Ok(())
}
