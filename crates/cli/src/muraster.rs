//! Phase 7 dedicated streaming/banded printer rasterizer CLI (`muraster`).

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rupdf::{Document, OpenOptions, PagePattern, Sink, create_writer};
use rupdf_color::ColorSpace;
use rupdf_core::options::Options;
use rupdf_core::{CancelToken, IntRect, Limits, Matrix, Rect};
use rupdf_display::{
    DisplayList, Event, Group, Image, ImageKind, ImageRequest, ImageSource, ImageSourceError,
    Layout, Mask, Raster, RasterSamples, Tile,
};
use rupdf_output::{OutputFormat, WriterOptions};
use rupdf_render::{AntiAliasing, OverprintMode, RenderOptions, Renderer};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult, EXIT_OK};
use crate::output_fmt::{
    RunIo, apply_parsed_resource_dirs, hex_lower, is_null_output, parse_byte_size, parse_colorspace,
};
use crate::pages::parse_page_ranges;

const MURASTER_SHORT: &str = "p:o:F:r:w:h:fc:A:B:M:R:T:LG:PO:s:qviW:H:S:U:X";
const MURASTER_LONG: &[LongFlag] = &[
    LongFlag::value("overprint"),
    LongFlag::switch("version"),
    LongFlag::value("output"),
    LongFlag::value("format"),
    LongFlag::value("password"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum RotationSpec {
    Fixed(f32),
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffectiveColorMode {
    Mono,
    Gray,
    Rgb,
    Rgba,
    Cmyk,
}

impl EffectiveColorMode {
    /// Actual rendered bytes per pixel used per band row (`1` for mono/gray, `3` for RGB,
    /// `4` for RGBA/CMYK).
    const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Mono | Self::Gray => 1,
            Self::Rgb => 3,
            Self::Rgba | Self::Cmyk => 4,
        }
    }

    fn render_space(self) -> ColorSpace {
        match self {
            Self::Mono | Self::Gray => ColorSpace::device_gray(),
            Self::Rgb | Self::Rgba => ColorSpace::device_rgb(),
            Self::Cmyk => ColorSpace::device_cmyk(),
        }
    }
}

/// Pure-Rust incremental FIPS 180-4 SHA-256 state for `O(1)`-memory `-s 5` output hashing.
#[derive(Clone)]
struct StreamingSha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Default for StreamingSha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingSha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    const fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            block: [0; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let need = 64 - self.block_len;
            if data.len() < need {
                self.block[self.block_len..self.block_len + data.len()].copy_from_slice(data);
                self.block_len += data.len();
                return;
            }
            self.block[self.block_len..64].copy_from_slice(&data[..need]);
            let full = self.block;
            self.compress(&full);
            self.block_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let mut chunk = [0_u8; 64];
            chunk.copy_from_slice(&data[..64]);
            self.compress(&chunk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let full = self.block;
            self.compress(&full);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let last = self.block;
        self.compress(&last);

        let mut out = [0_u8; 32];
        for (i, &word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0_u32; 64];
        for (i, slot) in w[..16].iter_mut().enumerate() {
            let j = i * 4;
            *slot = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&wi, &ki) in w.iter().zip(&Self::K) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, add) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(add);
        }
    }
}

#[derive(Default)]
struct StreamMetrics {
    bytes_written: usize,
    hasher: Option<StreamingSha256>,
}

/// `'static` staging queue drained into `io.stdout` after every page so stdout output never
/// accumulates across a multi-page document.
#[derive(Clone, Default)]
struct StdoutStage(Arc<Mutex<Vec<u8>>>);

impl StdoutStage {
    fn drain_to(&self, out: &mut dyn Write) -> io::Result<()> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.is_empty() {
            out.write_all(&guard)?;
            guard.clear();
            if guard.capacity() > (4 << 20) {
                guard.shrink_to(256 << 10);
            }
        }
        Ok(())
    }
}

impl Write for StdoutStage {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CountingHashWriter<W> {
    inner: W,
    metrics: Arc<Mutex<StreamMetrics>>,
}

impl<W> CountingHashWriter<W> {
    fn new(inner: W, metrics: Arc<Mutex<StreamMetrics>>) -> Self {
        Self { inner, metrics }
    }
}

impl<W: Write> Write for CountingHashWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            let mut m = self
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.bytes_written = m.bytes_written.saturating_add(n);
            if let Some(ref mut h) = m.hasher {
                h.update(&buf[..n]);
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// On-demand band image source that rasterizes only a single horizontal band of `list` with
/// configured overprint behavior and optional 256-entry `sample.powf(1.0 / gamma)` LUT.
struct GammaBandSource {
    list: Arc<DisplayList>,
    renderer: Renderer,
    band_area: IntRect,
    lut: Option<Arc<[u8; 256]>>,
}

impl ImageSource for GammaBandSource {
    fn decode(
        &self,
        _request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check().map_err(|_| ImageSourceError::Cancelled)?;
        let mut opts = self.renderer.options().clone();
        opts.area = Some(self.band_area);
        opts.cancel = cancel.clone();
        let band_renderer = Renderer::new(opts);
        let pixmap = band_renderer
            .render(&self.list)
            .map_err(|_| ImageSourceError::Invalid("band rasterization failed"))?;
        let area = pixmap.area();
        let w = pixmap.width();
        let h = pixmap.height();
        let comps = u8::try_from(pixmap.channels()).unwrap_or(3);
        let has_alpha = pixmap.has_alpha();
        let colorants = usize::from(comps) - usize::from(has_alpha);
        let mut samples = Vec::with_capacity(w as usize * h as usize * usize::from(comps));
        for y in area.y0..area.y1 {
            if let Some(row) = pixmap.row_8(y) {
                if let Some(ref lut) = self.lut {
                    for pixel in row.chunks_exact(usize::from(comps)) {
                        for &c in &pixel[..colorants] {
                            samples.push(lut[usize::from(c)]);
                        }
                        if has_alpha {
                            samples.push(pixel[colorants]);
                        }
                    }
                } else {
                    samples.extend_from_slice(row);
                }
            }
        }
        Ok(Arc::new(Raster {
            width: w,
            height: h,
            components: comps,
            has_alpha,
            samples: RasterSamples::Eight(samples),
        }))
    }
}

/// Runs the `muraster` printer rasterizer CLI.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    if args.is_empty() {
        write_help(io)?;
        return Ok(EXIT_OK);
    }
    let spec = FlagSpec {
        short: MURASTER_SHORT,
        long: MURASTER_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help {
        write_help(io)?;
        return Ok(EXIT_OK);
    }
    if parsed.has('v') || parsed.has_long("version") {
        writeln!(
            io.stdout,
            "muraster version {} (RuPDF)",
            crate::commands::VERSION
        )?;
        return Ok(EXIT_OK);
    }
    if parsed.positionals().is_empty() {
        return Err(CliError::usage(
            "muraster requires an input file (pass --help for usage)",
        ));
    }

    let input = &parsed.positionals()[0];
    let page_specs = &parsed.positionals()[1..];
    let quiet = parsed.has('q');
    let ignore_errors = parsed.has('i');
    let fit_to_paper = parsed.has('f');
    let pipeline_pages = parsed.has('P');
    let output_path = parsed.value('o').or_else(|| parsed.long_value("output"));

    let format = if let Some(fmt_str) = parsed.value('F').or_else(|| parsed.long_value("format")) {
        parse_printer_format(fmt_str)?
    } else if let Some(out) = output_path
        && !is_null_output(out)
        && out != "-"
    {
        OutputFormat::from_path(Path::new(out)).unwrap_or(OutputFormat::Pwg)
    } else {
        OutputFormat::Pwg
    };

    let (xdpi, ydpi) = parse_dpi_pair(parsed.value('r').unwrap_or("300"))?;
    let rotation_spec = parse_rotation_spec(parsed.value('R'))?;
    let raw_gamma = parsed.parse_f32('G')?;
    let gamma = parse_gamma(raw_gamma)?;

    let width_in = parse_positive_inches(parsed.value('w'), "media width")?;
    let height_in = parse_positive_inches(parsed.value('h'), "media height")?;
    let width_px = width_in.map(|inches| (inches * xdpi).round().max(1.0) as u32);
    let _height_px = height_in.map(|inches| (inches * ydpi).round().max(1.0) as u32);

    let extra_opts_joined = parsed.values('O').join(",");
    let color_mode = resolve_effective_color_mode(format, parsed.value('c'), &extra_opts_joined)?;
    let bytes_per_pixel = color_mode.bytes_per_pixel();

    let mut band_height = parsed.parse_u32('B')?;
    if band_height == Some(0) {
        return Err(CliError::usage("band height -B must be at least 1"));
    }

    if band_height.is_none()
        && let Some(mem_str) = parsed.value('M')
    {
        let budget = parse_byte_size(mem_str)?;
        let est_w = width_px.unwrap_or_else(|| (8.5 * xdpi).round().max(64.0) as u32) as usize;
        let derived = compute_band_height_for_budget(budget, est_w, bytes_per_pixel);
        band_height = Some(derived);
    }

    let mut open_opts = OpenOptions::default();
    if let Some(pw) = parsed.value('p').or_else(|| parsed.long_value("password")) {
        open_opts = open_opts.with_password(pw);
    }
    if parsed.has('L') {
        let mut lim = Limits::default();
        lim.max_cache = 8 * 1024 * 1024;
        lim.max_bitmap = 64 * 1024 * 1024;
        open_opts = open_opts.with_limits(lim);
    }
    let mut layout = Layout::default();
    if let Some(lw) = parsed.parse_f32('W')? {
        layout.width = lw;
    }
    if let Some(lh) = parsed.parse_f32('H')? {
        layout.height = lh;
    }
    if let Some(fs_pt) = parsed.parse_f32('S')? {
        layout.font_size = fs_pt;
    }
    if let Some(css_arg) = parsed.value('U') {
        let css_content = if Path::new(css_arg).is_file() {
            fs::read_to_string(css_arg)?
        } else {
            css_arg.to_owned()
        };
        layout.user_css = css_content;
    }
    if parsed.has('X') {
        layout.document_css = false;
    }
    open_opts = open_opts.with_layout(layout);
    open_opts = apply_parsed_resource_dirs(open_opts, &parsed)?;

    let doc = Document::open_with(input, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(format!(
            "document {input:?} requires a password (pass -p)"
        )));
    }
    let cancel = CancelToken::new();
    let page_count = doc.try_page_count(&cancel)?;
    let pages = parse_page_ranges(page_specs, page_count)?;

    let mut opt_parts: Vec<String> = Vec::new();
    for extra in parsed.values('O') {
        if !extra.trim().is_empty() {
            opt_parts.push(extra.clone());
        }
    }
    opt_parts.push(format!("x-resolution={xdpi}"));
    opt_parts.push(format!("y-resolution={ydpi}"));
    if let Some(bh) = band_height {
        opt_parts.push(format!("band-height={bh}"));
    }
    if parsed.value('c').is_some() {
        let normalized = match color_mode {
            EffectiveColorMode::Mono => "mono",
            EffectiveColorMode::Gray => "gray",
            EffectiveColorMode::Cmyk => "cmyk",
            EffectiveColorMode::Rgb | EffectiveColorMode::Rgba => "rgb",
        };
        opt_parts.push(format!("colorspace={normalized}"));
        if color_mode == EffectiveColorMode::Rgba {
            opt_parts.push("alpha=yes".to_owned());
        }
    }
    let mut aa_level_for_gamma = AntiAliasing::Full;
    if let Some(aa) = parsed.value('A') {
        let (graphics_aa, text_aa) = parse_muraster_aa(aa)?;
        if graphics_aa == "aa0" {
            aa_level_for_gamma = AntiAliasing::Off;
        }
        opt_parts.push(format!("graphics={graphics_aa}"));
        if let Some(text_level) = text_aa {
            opt_parts.push(format!("text={text_level}"));
        }
    }
    if let Some(g_val) = raw_gamma {
        opt_parts.push(format!("gamma={g_val}"));
    }
    if let Some(op) = parsed.long_value("overprint") {
        let mode = match op.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "no" => "off",
            "2" | "simulate" | "sim" => "simulate",
            "1" | "on" | "yes" => "on",
            _ => {
                return Err(CliError::usage(format!(
                    "invalid --overprint {op:?}; expected 0, 1, or 2"
                )));
            }
        };
        opt_parts.push(format!("overprint={mode}"));
    }
    if pipeline_pages {
        opt_parts.push("parallel=yes".to_owned());
    }

    let combined_opts = opt_parts.join(",");
    let mut writer_opts = WriterOptions::from(Options::parse(&combined_opts)?);
    writer_opts.limits = doc.limits();
    writer_opts.cancel = cancel.clone();

    // Extract muraster-level raster pipeline options (`gamma`, `overprint`, `parallel`) from
    // `writer_opts.options` so both CLI flags (`-G`, `--overprint`, `-P`) and `-O` equivalents are
    // honored while `Options::finish()` still reports genuine unknown options to `diagnostics`.
    let effective_gamma = match writer_opts.options.take_number("gamma")? {
        Some(g) => parse_gamma(Some(g as f32))?,
        None => gamma,
    };
    let effective_overprint = match writer_opts.options.take_string("overprint") {
        None => OverprintMode::Follow,
        Some(mode) => match mode.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "no" | "false" => OverprintMode::Ignore,
            "1" | "on" | "yes" | "true" | "2" | "simulate" | "sim" => OverprintMode::Follow,
            other => {
                return Err(CliError::usage(format!(
                    "invalid overprint option {other:?}; expected off, on, or simulate"
                )));
            }
        },
    };
    let effective_parallel = writer_opts
        .options
        .take_bool("parallel")?
        .unwrap_or(pipeline_pages);
    let writer_diagnostics = writer_opts.diagnostics.clone();

    let stats_flags = parsed.values('s').join("");
    let want_time = stats_flags.contains('t');
    let want_hash = stats_flags.contains('5');
    let want_mem = stats_flags.contains('m');
    let threads = parsed.parse_u32('T')?.map(|n| n as usize);

    let pool = if let Some(num_threads) = threads.filter(|&n| n >= 1) {
        Some(
            rayon::ThreadPoolBuilder::new()
                .num_threads(num_threads)
                .build()
                .map_err(|err| CliError::runtime(format!("thread pool error: {err}")))?,
        )
    } else if effective_parallel {
        Some(
            rayon::ThreadPoolBuilder::new()
                .build()
                .map_err(|err| CliError::runtime(format!("thread pool error: {err}")))?,
        )
    } else {
        None
    };

    let metrics = Arc::new(Mutex::new(StreamMetrics {
        bytes_written: 0,
        hasher: want_hash.then(StreamingSha256::new),
    }));
    let mut stdout_stage: Option<StdoutStage> = None;
    let mut pattern_output_paths: Option<PagePattern> = None;

    let sink = match output_path {
        Some(path) if is_null_output(path) => {
            if want_hash || want_mem || json_mode {
                Sink::stream(CountingHashWriter::new(io::sink(), Arc::clone(&metrics)))
            } else {
                Sink::stream(io::sink())
            }
        }
        Some("-") => {
            let stage = StdoutStage::default();
            stdout_stage = Some(stage.clone());
            Sink::stream(CountingHashWriter::new(stage, Arc::clone(&metrics)))
        }
        Some(path) => {
            let pat = PagePattern::new(path);
            let has_d_pattern = pat.page(1) != Path::new(path);
            let is_multi_page_stream_fmt = matches!(
                format,
                OutputFormat::Pwg
                    | OutputFormat::Urf
                    | OutputFormat::Pcl
                    | OutputFormat::Pclm
                    | OutputFormat::PostScript
                    | OutputFormat::Pam
                    | OutputFormat::Tiff
            );
            if has_d_pattern || (!is_multi_page_stream_fmt && pages.len() > 1) {
                pattern_output_paths = Some(pat);
                Sink::path(path)
            } else {
                if let Some(parent) = Path::new(path).parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                let file = BufWriter::new(File::create(path)?);
                Sink::stream(CountingHashWriter::new(file, Arc::clone(&metrics)))
            }
        }
        None if json_mode => {
            Sink::stream(CountingHashWriter::new(io::sink(), Arc::clone(&metrics)))
        }
        None => {
            let stage = StdoutStage::default();
            stdout_stage = Some(stage.clone());
            Sink::stream(CountingHashWriter::new(stage, Arc::clone(&metrics)))
        }
    };

    let gamma_lut: Option<Arc<[u8; 256]>> = effective_gamma.map(|g| Arc::new(build_gamma_lut(g)));

    let started = Instant::now();
    let mut writer = create_writer(format, writer_opts, sink)?;
    let mut pages_rendered = 0_usize;
    let mut pages_failed = 0_usize;
    let mut peak_band_bytes = 0_usize;
    let mut total_bands_rendered = 0_usize;

    let mut process_page =
        |page_idx: usize, list_res: CliResult<Arc<DisplayList>>| -> CliResult<()> {
            let raw_list = match list_res {
                Ok(l) => l,
                Err(err) if ignore_errors => {
                    pages_failed += 1;
                    if !quiet {
                        writeln!(io.stderr, "warning: page {}: {err}", page_idx + 1)?;
                    }
                    return Ok(());
                }
                Err(err) => return Err(err),
            };

            let prepared = prepare_page_display_list(
                raw_list,
                rotation_spec,
                width_in,
                height_in,
                fit_to_paper,
                (xdpi, ydpi),
                color_mode,
                aa_level_for_gamma,
                effective_overprint,
                band_height,
                gamma_lut.as_ref(),
                doc.limits(),
            );

            let b_bounds = prepared.bounds();
            let page_px_w = ((f64::from(b_bounds.width()) * xdpi / 72.0) - 0.01)
                .ceil()
                .max(1.0) as usize;
            let page_px_h = ((f64::from(b_bounds.height()) * ydpi / 72.0) - 0.01)
                .ceil()
                .max(1.0) as usize;
            let eff_band_rows = band_height
                .map_or_else(|| page_px_h.clamp(1, 256), |bh| bh as usize)
                .min(page_px_h.max(1));
            let page_band_bytes = page_px_w
                .saturating_mul(eff_band_rows)
                .saturating_mul(bytes_per_pixel);
            peak_band_bytes = peak_band_bytes.max(page_band_bytes);
            total_bands_rendered =
                total_bands_rendered.saturating_add(page_px_h.div_ceil(eff_band_rows.max(1)));

            let add_res = if let Some(ref p) = pool {
                p.install(|| writer.add_page(&prepared))
            } else {
                writer.add_page(&prepared)
            };
            drop(prepared);

            match add_res {
                Ok(()) => {
                    pages_rendered += 1;
                    if let Some(ref stage) = stdout_stage {
                        stage.drain_to(io.stdout)?;
                    }
                    Ok(())
                }
                Err(err) if ignore_errors => {
                    pages_failed += 1;
                    if !quiet {
                        writeln!(io.stderr, "warning: page {}: {err}", page_idx + 1)?;
                    }
                    Ok(())
                }
                Err(err) => Err(err.into()),
            }
        };

    if effective_parallel && pages.len() > 1 {
        // Bounded 1-page lookahead channel: producer interprets page `i + 1` while the main
        // thread rasterizes and streams bands of page `i`, holding at most 2 DisplayLists.
        std::thread::scope(|scope| -> CliResult<()> {
            let (tx, rx) = sync_channel::<(usize, CliResult<Arc<DisplayList>>)>(1);
            let doc_ref = &doc;
            let pages_slice = pages.as_slice();
            scope.spawn(move || {
                for &idx in pages_slice {
                    let res = doc_ref
                        .page(idx)
                        .and_then(|p| p.display_list())
                        .map_err(CliError::from);
                    if tx.send((idx, res)).is_err() {
                        break;
                    }
                }
            });
            for (idx, res) in rx {
                process_page(idx, res)?;
            }
            Ok(())
        })?;
    } else {
        for &idx in &pages {
            let res = doc
                .page(idx)
                .and_then(|p| p.display_list())
                .map_err(CliError::from);
            process_page(idx, res)?;
        }
    }

    writer.finish()?;
    if let Some(ref stage) = stdout_stage {
        stage.drain_to(io.stdout)?;
    }
    if !quiet {
        for warning in writer_diagnostics.take() {
            writeln!(io.stderr, "warning: {warning}")?;
        }
    }

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (mut written_bytes, mut digest_hex) = {
        let mut m = metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes = Some(m.bytes_written);
        let digest = m.hasher.take().map(|h| hex_lower(&h.finalize()));
        (bytes, digest)
    };

    if let Some(pat) = pattern_output_paths {
        let mut total_file_bytes = 0_usize;
        let mut file_hasher = want_hash.then(StreamingSha256::new);
        for seq in 1..=pages_rendered {
            let p = pat.page(seq);
            if let Ok(data) = fs::read(&p) {
                total_file_bytes = total_file_bytes.saturating_add(data.len());
                if let Some(ref mut h) = file_hasher {
                    h.update(&data);
                }
            }
        }
        written_bytes = Some(total_file_bytes);
        if let Some(h) = file_hasher {
            digest_hex = Some(hex_lower(&h.finalize()));
        }
    }

    if want_time && !quiet {
        writeln!(
            io.stderr,
            "muraster: {} page(s) in {:.2} ms ({:.2} ms/page)",
            pages_rendered,
            elapsed_ms,
            elapsed_ms / (pages_rendered.max(1) as f64)
        )?;
    }
    if want_mem && !quiet {
        writeln!(
            io.stderr,
            "muraster memory: bpp={} band_rows={} peak_band_bytes={} bands={} output_bytes={}",
            bytes_per_pixel,
            band_height.unwrap_or(0),
            peak_band_bytes,
            total_bands_rendered,
            written_bytes.unwrap_or(0),
        )?;
    }
    if let Some(ref hex) = digest_hex
        && !json_mode
    {
        writeln!(io.stderr, "sha256: {hex}")?;
    }

    if json_mode {
        let report: Value = json!({
            "command": "muraster",
            "input": input,
            "output": output_path,
            "format": format.name(),
            "resolution": [xdpi, ydpi],
            "band_height": band_height,
            "bytes_per_pixel": bytes_per_pixel,
            "pages_rendered": pages_rendered,
            "pages_failed": pages_failed,
            "elapsed_ms": elapsed_ms,
            "bytes": written_bytes,
            "sha256": digest_hex,
            "memory": {
                "bytes_per_pixel": bytes_per_pixel,
                "peak_band_bytes": peak_band_bytes,
                "bands_rendered": total_bands_rendered,
            }
        });
        io.write_json(&report)?;
    }

    Ok(EXIT_OK)
}

/// Builds a 256-entry gamma correction table `((i / 255.0).powf(1.0 / gamma) * 255.0).round()`.
pub(crate) fn build_gamma_lut(gamma: f32) -> [u8; 256] {
    let inv = 1.0 / gamma;
    std::array::from_fn(|i| {
        let unit = i as f32 / 255.0;
        (unit.powf(inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    })
}

pub(crate) fn compute_band_height_for_budget(
    budget: usize,
    est_width_px: usize,
    bytes_per_pixel: usize,
) -> u32 {
    let row_bytes = est_width_px.saturating_mul(bytes_per_pixel.max(1)).max(1);
    (budget / row_bytes).clamp(16, 4096) as u32
}

fn parse_rotation_spec(raw: Option<&str>) -> CliResult<RotationSpec> {
    let Some(s) = raw else {
        return Ok(RotationSpec::Fixed(0.0));
    };
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok(RotationSpec::Auto);
    }
    let deg: f32 = trimmed
        .parse()
        .ok()
        .filter(|v: &f32| v.is_finite())
        .ok_or_else(|| {
            CliError::usage(format!(
                "invalid rotation {s:?}; expected degrees or 'auto'"
            ))
        })?;
    Ok(RotationSpec::Fixed(deg.rem_euclid(360.0)))
}

fn parse_gamma(raw: Option<f32>) -> CliResult<Option<f32>> {
    match raw {
        None => Ok(None),
        Some(g) if !g.is_finite() || g <= 0.0 => Err(CliError::usage(format!(
            "invalid gamma {g}; expected a positive number"
        ))),
        Some(g) if (g - 1.0).abs() <= 1e-4 => Ok(None),
        Some(g) => Ok(Some(g)),
    }
}

fn parse_positive_inches(raw: Option<&str>, label: &str) -> CliResult<Option<f64>> {
    raw.map(|s| {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| CliError::usage(format!("invalid {label} {s:?}")))
    })
    .transpose()
}

fn resolve_effective_color_mode(
    format: OutputFormat,
    cs_arg: Option<&str>,
    extra_opts: &str,
) -> CliResult<EffectiveColorMode> {
    let extra_alpha = extra_opts
        .split(',')
        .map(str::trim)
        .any(|tok| tok.eq_ignore_ascii_case("alpha") || tok.eq_ignore_ascii_case("alpha=yes"));
    if let Some(cs_str) = cs_arg {
        let lower = cs_str.trim().to_ascii_lowercase();
        return match lower.as_str() {
            "mono" | "1" | "bw" | "bilevel" => Ok(EffectiveColorMode::Mono),
            "rgba" => Ok(EffectiveColorMode::Rgba),
            other => {
                let _ = parse_colorspace(other)?;
                match other {
                    "g" | "grey" | "gray" | "devicegray" => Ok(EffectiveColorMode::Gray),
                    "cmyk" | "devicecmyk" => Ok(EffectiveColorMode::Cmyk),
                    _ if extra_alpha => Ok(EffectiveColorMode::Rgba),
                    _ => Ok(EffectiveColorMode::Rgb),
                }
            }
        };
    }
    Ok(match format {
        OutputFormat::Pbm => EffectiveColorMode::Mono,
        OutputFormat::Pgm => EffectiveColorMode::Gray,
        OutputFormat::Pkm => EffectiveColorMode::Cmyk,
        _ if extra_alpha => EffectiveColorMode::Rgba,
        _ => EffectiveColorMode::Rgb,
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_page_display_list(
    list: Arc<DisplayList>,
    rotation_spec: RotationSpec,
    width_in: Option<f64>,
    height_in: Option<f64>,
    fit_to_paper: bool,
    dpi: (f64, f64),
    color_mode: EffectiveColorMode,
    aa: AntiAliasing,
    overprint: OverprintMode,
    band_height: Option<u32>,
    gamma_lut: Option<&Arc<[u8; 256]>>,
    limits: Limits,
) -> Arc<DisplayList> {
    let bounds = list.bounds();
    let pw = bounds.width();
    let ph = bounds.height();

    let rot_deg = match rotation_spec {
        RotationSpec::Fixed(deg) => deg,
        RotationSpec::Auto => {
            let target_w = width_in.unwrap_or(8.5);
            let target_h = height_in.unwrap_or(11.0);
            let target_landscape = target_w > target_h;
            let page_landscape = pw > ph;
            if pw > 0.0 && ph > 0.0 && (page_landscape != target_landscape) {
                90.0
            } else {
                0.0
            }
        }
    };

    let mut matrix = Matrix::IDENTITY;
    let mut cur_bounds = bounds;

    if rot_deg != 0.0 && bounds.is_valid() && !bounds.is_infinite() {
        let turn = Matrix::rotate(rot_deg);
        let turned = turn.transform_rect(bounds);
        matrix = turn.concat(Matrix::translate(-turned.x0, -turned.y0));
        cur_bounds = Rect::new(0.0, 0.0, turned.width(), turned.height());
    }

    let has_paper = fit_to_paper || width_in.is_some() || height_in.is_some();
    if has_paper && cur_bounds.is_valid() && !cur_bounds.is_infinite() && !cur_bounds.is_empty() {
        let paper_w_pt = width_in.map_or_else(
            || {
                if fit_to_paper && height_in.is_none() {
                    8.5 * 72.0
                } else if let Some(h) = height_in
                    && fit_to_paper
                {
                    (h * 72.0) * f64::from(cur_bounds.width()) / f64::from(cur_bounds.height())
                } else {
                    f64::from(cur_bounds.width())
                }
            },
            |w| w * 72.0,
        ) as f32;
        let paper_h_pt = height_in.map_or_else(
            || {
                if fit_to_paper && width_in.is_none() {
                    11.0 * 72.0
                } else if let Some(w) = width_in
                    && fit_to_paper
                {
                    (w * 72.0) * f64::from(cur_bounds.height()) / f64::from(cur_bounds.width())
                } else {
                    f64::from(cur_bounds.height())
                }
            },
            |h| h * 72.0,
        ) as f32;

        if fit_to_paper {
            let sx = paper_w_pt / cur_bounds.width().max(1e-3);
            let sy = paper_h_pt / cur_bounds.height().max(1e-3);
            let scale = sx.min(sy);
            let dx = (paper_w_pt - cur_bounds.width() * scale) * 0.5 - cur_bounds.x0 * scale;
            let dy = (paper_h_pt - cur_bounds.height() * scale) * 0.5 - cur_bounds.y0 * scale;
            let fit_mat = Matrix::scale(scale, scale).concat(Matrix::translate(dx, dy));
            matrix = matrix.concat(fit_mat);
        } else if cur_bounds.x0 != 0.0 || cur_bounds.y0 != 0.0 {
            matrix = matrix.concat(Matrix::translate(-cur_bounds.x0, -cur_bounds.y0));
        }
        cur_bounds = Rect::new(0.0, 0.0, paper_w_pt.max(1.0), paper_h_pt.max(1.0));
    }

    let transformed = if matrix != Matrix::IDENTITY || cur_bounds != bounds {
        Arc::new(transform_display_list(&list, cur_bounds, matrix))
    } else {
        list
    };

    if gamma_lut.is_none() && overprint == OverprintMode::Follow {
        return transformed;
    }

    wrap_display_list_with_gamma_bands(
        transformed,
        dpi,
        color_mode,
        aa,
        overprint,
        band_height,
        gamma_lut.cloned(),
        limits,
    )
}

fn transform_display_list(list: &DisplayList, new_bounds: Rect, outer: Matrix) -> DisplayList {
    let mut builder = DisplayList::builder(new_bounds);
    let mut tile_depth = 0_usize;

    for event in list.events() {
        if tile_depth > 0 {
            match event {
                Event::BeginTile(_) => tile_depth += 1,
                Event::EndTile => tile_depth -= 1,
                _ => {}
            }
            builder.push(event.clone());
            continue;
        }
        let mapped = match event {
            Event::FillPath {
                path,
                rule,
                transform,
                paint,
            } => Event::FillPath {
                path: Arc::clone(path),
                rule: *rule,
                transform: transform.concat(outer),
                paint: paint.clone(),
            },
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => Event::StrokePath {
                path: Arc::clone(path),
                style: Arc::clone(style),
                transform: transform.concat(outer),
                paint: paint.clone(),
            },
            Event::ClipPath {
                path,
                rule,
                transform,
            } => Event::ClipPath {
                path: Arc::clone(path),
                rule: *rule,
                transform: transform.concat(outer),
            },
            Event::ClipStrokePath {
                path,
                style,
                transform,
            } => Event::ClipStrokePath {
                path: Arc::clone(path),
                style: Arc::clone(style),
                transform: transform.concat(outer),
            },
            Event::FillText {
                text,
                transform,
                paint,
            } => Event::FillText {
                text: Arc::clone(text),
                transform: transform.concat(outer),
                paint: paint.clone(),
            },
            Event::StrokeText {
                text,
                style,
                transform,
                paint,
            } => Event::StrokeText {
                text: Arc::clone(text),
                style: Arc::clone(style),
                transform: transform.concat(outer),
                paint: paint.clone(),
            },
            Event::ClipText { text, transform } => Event::ClipText {
                text: Arc::clone(text),
                transform: transform.concat(outer),
            },
            Event::ClipStrokeText {
                text,
                style,
                transform,
            } => Event::ClipStrokeText {
                text: Arc::clone(text),
                style: Arc::clone(style),
                transform: transform.concat(outer),
            },
            Event::IgnoreText { text, transform } => Event::IgnoreText {
                text: Arc::clone(text),
                transform: transform.concat(outer),
            },
            Event::FillShading {
                shading,
                transform,
                alpha,
                params,
            } => Event::FillShading {
                shading: Arc::clone(shading),
                transform: transform.concat(outer),
                alpha: *alpha,
                params: *params,
            },
            Event::FillImage {
                image,
                transform,
                alpha,
                params,
            } => Event::FillImage {
                image: image.clone(),
                transform: transform.concat(outer),
                alpha: *alpha,
                params: *params,
            },
            Event::FillStencil {
                image,
                transform,
                paint,
            } => Event::FillStencil {
                image: image.clone(),
                transform: transform.concat(outer),
                paint: paint.clone(),
            },
            Event::ClipStencil { image, transform } => Event::ClipStencil {
                image: image.clone(),
                transform: transform.concat(outer),
            },
            Event::BeginMask(mask) => Event::BeginMask(Arc::new(Mask {
                area: mask.area,
                transform: mask.transform.concat(outer),
                kind: mask.kind.clone(),
                transfer: mask.transfer.clone(),
            })),
            Event::BeginGroup(group) => Event::BeginGroup(Arc::new(Group {
                area: group.area,
                transform: group.transform.concat(outer),
                space: group.space.clone(),
                isolated: group.isolated,
                knockout: group.knockout,
                blend_mode: group.blend_mode,
                alpha: group.alpha,
            })),
            Event::BeginTile(tile) => {
                tile_depth = 1;
                Event::BeginTile(Arc::new(Tile {
                    area: tile.area,
                    cell: tile.cell,
                    x_step: tile.x_step,
                    y_step: tile.y_step,
                    transform: tile.transform.concat(outer),
                    id: tile.id,
                }))
            }
            other => other.clone(),
        };
        builder.push(mapped);
    }
    builder.finish()
}

#[expect(
    clippy::too_many_arguments,
    reason = "banded raster pipeline configuration"
)]
fn wrap_display_list_with_gamma_bands(
    list: Arc<DisplayList>,
    dpi: (f64, f64),
    color_mode: EffectiveColorMode,
    aa: AntiAliasing,
    overprint: OverprintMode,
    band_height: Option<u32>,
    lut: Option<Arc<[u8; 256]>>,
    limits: Limits,
) -> Arc<DisplayList> {
    let bounds = list.bounds();
    if !bounds.is_valid() || bounds.is_infinite() || bounds.is_empty() {
        return list;
    }
    let px_w = ((f64::from(bounds.width()) * dpi.0 / 72.0) - 0.01)
        .ceil()
        .max(1.0) as u32;
    let px_h = ((f64::from(bounds.height()) * dpi.1 / 72.0) - 0.01)
        .ceil()
        .max(1.0) as u32;
    let bh = band_height.unwrap_or(128).max(1).min(px_h);
    let space = color_mode.render_space();

    let mut base_opts = RenderOptions::default();
    base_opts.space = space.clone();
    base_opts.anti_aliasing = aa;
    base_opts.text_anti_aliasing = aa;
    base_opts.overprint = overprint;
    base_opts.limits = limits;
    base_opts.resolution = (dpi.0 as f32, dpi.1 as f32);
    base_opts.transform = Matrix::translate(-bounds.x0, -bounds.y0)
        .concat(Matrix::scale((dpi.0 / 72.0) as f32, (dpi.1 / 72.0) as f32));
    let base_renderer = Renderer::new(base_opts);

    let inv_sx = 72.0 / dpi.0 as f32;
    let inv_sy = 72.0 / dpi.1 as f32;
    let mut out = DisplayList::builder(bounds);
    let mut y0 = 0_u32;
    while y0 < px_h {
        let y1 = (y0 + bh).min(px_h);
        let band_h = y1 - y0;
        let band_area = IntRect::new(0, y0 as i32, px_w as i32, y1 as i32);
        let source = GammaBandSource {
            list: Arc::clone(&list),
            renderer: base_renderer.clone(),
            band_area,
            lut: lut.clone(),
        };
        let image = Image::new(
            (px_w, band_h),
            8,
            ImageKind::Color(space.clone()),
            Arc::new(source),
        );
        let pt_x0 = bounds.x0;
        let pt_y0 = bounds.y0 + y0 as f32 * inv_sy;
        let pt_w = px_w as f32 * inv_sx;
        let pt_h = band_h as f32 * inv_sy;
        // FillImage maps the unit square (0,0)-(1,1) with image top at y=1 in PDF/display space.
        let transform = Matrix::new(pt_w, 0.0, 0.0, -pt_h, pt_x0, pt_y0 + pt_h);
        out.push(Event::FillImage {
            image,
            transform,
            alpha: 1.0,
            params: rupdf_color::ColorParams::default(),
        });
        y0 = y1;
    }
    Arc::new(out.finish())
}

/// Parses a `-A <bits>` or `-A <graphics>/<text>` flag into writer `aa0..aa8` tokens.
pub(crate) fn parse_muraster_aa(raw: &str) -> CliResult<(String, Option<String>)> {
    let parse_component = |part: &str| -> CliResult<String> {
        let token = part.trim().to_ascii_lowercase();
        match token.as_str() {
            "off" | "none" => Ok("aa0".to_owned()),
            "cop" => Ok("cop".to_owned()),
            "app" => Ok("app".to_owned()),
            _ => {
                let digits = token.strip_prefix("aa").unwrap_or(token.as_str());
                let bits: u32 = digits.parse().map_err(|_| {
                    CliError::usage(format!("invalid anti-aliasing level {raw:?} for '-A'"))
                })?;
                Ok(match bits {
                    0..=8 => format!("aa{bits}"),
                    9 => "cop".to_owned(),
                    10 => "app".to_owned(),
                    _ => "aa8".to_owned(),
                })
            }
        }
    };

    if let Some((g_raw, t_raw)) = raw.split_once('/') {
        if t_raw.contains('/') {
            return Err(CliError::usage(format!(
                "invalid anti-aliasing level {raw:?} for '-A'"
            )));
        }
        Ok((parse_component(g_raw)?, Some(parse_component(t_raw)?)))
    } else {
        Ok((parse_component(raw)?, None))
    }
}

fn parse_printer_format(raw: &str) -> CliResult<OutputFormat> {
    let lower = raw.trim().to_ascii_lowercase();
    let fmt = match lower.as_str() {
        "pwg" => OutputFormat::Pwg,
        "urf" | "apple" => OutputFormat::Urf,
        "pcl" | "pcl5" => OutputFormat::Pcl,
        "pclm" => OutputFormat::Pclm,
        "ps" | "postscript" => OutputFormat::PostScript,
        "pam" => OutputFormat::Pam,
        "png" => OutputFormat::Png,
        "pbm" => OutputFormat::Pbm,
        "pkm" => OutputFormat::Pkm,
        "pnm" => OutputFormat::Pnm,
        "pgm" => OutputFormat::Pgm,
        "ppm" => OutputFormat::Ppm,
        "psd" => OutputFormat::Psd,
        "tif" | "tiff" => OutputFormat::Tiff,
        "jpg" | "jpeg" => OutputFormat::Jpeg,
        _ => OutputFormat::from_name(&lower)
            .map_err(|_| CliError::usage(format!("unknown muraster format {raw:?}")))?,
    };
    Ok(fmt)
}

fn parse_dpi_pair(raw: &str) -> CliResult<(f64, f64)> {
    let parts: Vec<&str> = raw.split([',', 'x', 'X']).collect();
    let parse_one = |s: &str| {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 1.0 && *v <= 100_000.0)
            .ok_or_else(|| CliError::usage(format!("invalid DPI {raw:?}")))
    };
    match parts.as_slice() {
        [both] => {
            let d = parse_one(both)?;
            Ok((d, d))
        }
        [x, y] => Ok((parse_one(x)?, parse_one(y)?)),
        _ => Err(CliError::usage(format!(
            "invalid DPI specification {raw:?}"
        ))),
    }
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} [options] <file> [pages...]\n\
         \n\
         Streaming/banded printer rasterizer (PWG, URF, PCL, PCLm, PS, PAM, PNG, PBM, PKM, PNM, PSD, TIFF).\n\
         \n\
         Options:\n\
           -p <password>     Password for encrypted PDF\n\
           -o <path>         Output file (supports %d patterns, '-' for stdout, or /dev/null)\n\
           -F <format>       pwg, urf, pcl, pclm, ps, pam, png, pbm, pkm, pnm, pgm, ppm, psd, tiff\n\
           -r <dpi[,ydpi]>   Resolution in DPI (default 300)\n\
           -w / -h <in>      Media width / height in inches\n\
           -f                Fit page to target -w / -h paper dimensions\n\
           -c <space>        Colorspace: mono, gray, rgb, rgba, cmyk\n\
           -A <bits>         Anti-aliasing bits (0..8 or graphics/text)\n\
           -B <rows>         Band height in scanlines\n\
           -M <bytes>        Max band memory budget (e.g. 16M)\n\
           -R <deg|auto>     Clockwise rotation in degrees, or 'auto' to match paper aspect\n\
           -G <gamma>        Apply gamma correction (sample^(1/gamma)) to rendered band pixels\n\
           -T <threads>      Worker threads for parallel band rendering\n\
           -P                Overlap page interpretation with band rasterization\n\
           -L                Low-memory mode\n\
           -i                Ignore per-page errors and continue to remaining pages\n\
           -W / -H <pts>     Page width / height in points for reflowable documents\n\
           -S <pts>          Base font size in points for reflowable documents\n\
           -U <css>          User CSS stylesheet file or rule string\n\
           -X                Disable document styles for reflowable documents\n\
           -O <options>      Comma-separated printer/raster options\n\
           --overprint <m>   Overprint mode: 0 (off), 1 (on), 2 (simulate)\n\
           -s <t|m|5>        Statistics: t (timing), m (memory/band summary), 5 (SHA-256 digest)\n\
           -q                Quiet mode\n\
           --json            Emit JSON rasterization report",
        io.program
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rupdf_codec::crypto::sha256;

    use super::*;

    #[test]
    fn muraster_aa_maps_bits_and_split_graphics_text() {
        assert_eq!(parse_muraster_aa("8").expect("8"), ("aa8".to_owned(), None));
        assert_eq!(parse_muraster_aa("0").expect("0"), ("aa0".to_owned(), None));
        assert_eq!(
            parse_muraster_aa("12").expect("clamped"),
            ("aa8".to_owned(), None)
        );
        assert_eq!(
            parse_muraster_aa("4/8").expect("4/8"),
            ("aa4".to_owned(), Some("aa8".to_owned()))
        );
        assert_eq!(
            parse_muraster_aa("0/6").expect("0/6"),
            ("aa0".to_owned(), Some("aa6".to_owned()))
        );
        assert!(parse_muraster_aa("invalid").is_err());
        assert!(parse_muraster_aa("4/8/2").is_err());
    }

    #[test]
    fn streaming_sha256_matches_one_shot_across_block_boundaries() {
        for len in [0_usize, 1, 55, 56, 63, 64, 65, 128, 1029] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(37) ^ 0x5A) as u8)
                .collect();
            let mut streaming = StreamingSha256::new();
            for chunk in data.chunks(13) {
                streaming.update(chunk);
            }
            assert_eq!(streaming.finalize(), sha256(&data), "mismatch at len={len}");
        }
    }

    #[test]
    fn memory_budget_band_sizing_uses_actual_bytes_per_pixel() {
        // 1000 px wide, 128 KiB budget:
        // - gray/mono (1 Bpp): 131072 / 1000 = 131 rows
        // - rgb (3 Bpp): 131072 / 3000 = 43 rows
        // - cmyk/rgba (4 Bpp): 131072 / 4000 = 32 rows
        let budget = 128 * 1024;
        assert_eq!(
            compute_band_height_for_budget(
                budget,
                1000,
                EffectiveColorMode::Gray.bytes_per_pixel()
            ),
            131
        );
        assert_eq!(
            compute_band_height_for_budget(
                budget,
                1000,
                EffectiveColorMode::Mono.bytes_per_pixel()
            ),
            131
        );
        assert_eq!(
            compute_band_height_for_budget(budget, 1000, EffectiveColorMode::Rgb.bytes_per_pixel()),
            43
        );
        assert_eq!(
            compute_band_height_for_budget(
                budget,
                1000,
                EffectiveColorMode::Cmyk.bytes_per_pixel()
            ),
            32
        );
    }

    #[test]
    fn gamma_lut_and_auto_rotation_and_fit_to_paper() {
        let lut = build_gamma_lut(2.0);
        assert_eq!(lut[0], 0);
        assert_eq!(lut[255], 255);
        // (64 / 255)^0.5 * 255 = 127.75 -> 128
        assert!((i32::from(lut[64]) - 128).abs() <= 1);

        assert_eq!(
            parse_rotation_spec(Some("auto")).expect("auto"),
            RotationSpec::Auto
        );
        assert_eq!(
            parse_rotation_spec(Some("90")).expect("90"),
            RotationSpec::Fixed(90.0)
        );

        // Landscape page (800 x 400 pt) with `-R auto -f -w 8.5 -h 11` rotates 90 deg and fits to 612 x 792 pt.
        let landscape = Arc::new(DisplayList::builder(Rect::new(0.0, 0.0, 800.0, 400.0)).finish());
        let fitted = prepare_page_display_list(
            landscape,
            RotationSpec::Auto,
            Some(8.5),
            Some(11.0),
            true,
            (72.0, 72.0),
            EffectiveColorMode::Rgb,
            AntiAliasing::Full,
            OverprintMode::Follow,
            Some(64),
            None,
            Limits::default(),
        );
        assert_eq!(fitted.bounds(), Rect::new(0.0, 0.0, 612.0, 792.0));
    }
}
