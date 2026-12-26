//! `MuPDF`-compatible `JavaScript` scripting runtime (`rupdf run` / `mutool run`) built on `rupdf-js`.

pub(crate) mod archive_ext;
pub(crate) mod dom;
pub(crate) mod draw;
pub(crate) mod geometry;
pub(crate) mod pdf;
pub(crate) mod pdf_annot;
pub(crate) mod state;
pub(crate) mod stext;

use std::io::BufRead;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;

use rupdf_barcode::{
    AsciiMode, AztecStyle, BarcodeFormat, BinarizerMode, ChecksumMode, DataMatrixShape,
    DecodeOptions, DecodedBarcode, EccLevel, EncodeOptions, Gs1Mode, HriMode, RotationMode,
    ScanEffort, decode_image, decode_page, decode_pixmap, encode,
};
use rupdf_codec::image::{DecodeOptions as ImgDecodeOptions, decode_image as decode_raster};
use rupdf_core::{Limits, Rect};
use rupdf_js::{ConsoleAction, Runtime, Scope, ScriptError, ScriptHost, Value};
use serde_json::Value as JsonValue;

use crate::commands::VERSION;
use crate::error::{CliError, CliResult, EXIT_OK};
use crate::output_fmt::RunIo;
use crate::script::draw::{JsDisplayList, JsImage, JsPixmap};
use crate::script::geometry::JsBuffer;
use crate::script::pdf::{JsPage, JsPdfPage};
use crate::script::state::{
    QUIT_SENTINEL, ScriptState, SharedScriptState, aa_from_level, aa_to_level, arg,
    js_value_to_json, quad_to_js_array, set_fn, val_to_bool, val_to_bytes, val_to_f32, val_to_i32,
    val_to_string, val_to_usize,
};

pub use state::FileAccess;

/// Configuration passed to [`run_script`] and [`run_repl_lines`].
#[derive(Debug, Clone)]
pub struct ScriptConfig {
    /// Filesystem sandboxing policy for `read`, `write`, `load`, and document I/O.
    pub file_access: FileAccess,
    /// Execution limits (steps, memory, nesting depth).
    pub limits: Limits,
    /// Command-line arguments exposed to the script via global `scriptArgs`.
    pub script_args: Vec<String>,
    /// Optional base directory for resolving relative paths inside scripts.
    pub base_dir: Option<PathBuf>,
}

impl Default for ScriptConfig {
    fn default() -> Self {
        let mut limits = Limits::default();
        limits.max_script_steps = 50_000_000;
        limits.max_script_memory = 256 * 1024 * 1024;
        Self {
            file_access: FileAccess::Unrestricted,
            limits,
            script_args: Vec::new(),
            base_dir: None,
        }
    }
}

/// Result of executing a `JavaScript` script via [`run_script`].
#[derive(Debug, Clone)]
pub struct ScriptOutcome {
    /// Process exit code (`0` unless `quit(code)` or `exit(code)` was called).
    pub exit_code: i32,
    /// Captured output written by `print(...)` / `console.log(...)`.
    pub stdout: String,
    /// JSON representation of the script's last evaluated expression.
    pub last_value: JsonValue,
}

/// Host bridging `rupdf-js` console output into [`ScriptState::stdout`].
struct CliScriptHost {
    state: SharedScriptState,
}

impl ScriptHost for CliScriptHost {
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0) as i64
    }

    fn console(&self, action: ConsoleAction<'_>) -> Result<(), ScriptError> {
        if let ConsoleAction::Print(text) = action {
            self.state.borrow_mut().stdout.push_str(text);
        }
        Ok(())
    }
}

/// All class constructors mirrored onto both the global object and the `mupdf` namespace.
pub(crate) const MUPDF_CLASSES: &[&str] = &[
    "Buffer",
    "Matrix",
    "Rect",
    "Quad",
    "ColorSpace",
    "DefaultColorSpaces",
    "DOM",
    "Path",
    "StrokeState",
    "Font",
    "Text",
    "Pixmap",
    "Image",
    "Shade",
    "DisplayList",
    "Device",
    "DrawDevice",
    "DisplayListDevice",
    "StructuredText",
    "Outline",
    "OutlineIterator",
    "Search",
    "Link",
    "Archive",
    "MultiArchive",
    "TreeArchive",
    "Story",
    "DocumentWriter",
    "Document",
    "Page",
    "PDFDocument",
    "PDFObject",
    "PDFPage",
    "PDFAnnotation",
    "PDFWidget",
    "PDFGraftMap",
    "PDFPKCS7Signer",
];

/// Global utility functions mirrored onto the `mupdf` namespace as well as global scope.
const MUPDF_FUNCTIONS: &[&str] = &[
    "validate",
    "enableICC",
    "isICCEnabled",
    "setAA",
    "getAA",
    "setTextAA",
    "getTextAA",
    "setGraphicsAA",
    "getGraphicsAA",
    "installLoadFontFunction",
    "encodeBarcode",
    "decodeBarcode",
    "readFile",
    "writeFile",
    "gc",
];

/// Executes a `MuPDF`-compatible `JavaScript` script on a dedicated 8 MiB stack worker thread.
///
/// # Errors
///
/// Returns [`CliError`] if the script fails to parse, throws an uncaught exception, violates
/// sandbox rules, or exceeds execution limits.
pub fn run_script(name: &str, source: &str, config: ScriptConfig) -> CliResult<ScriptOutcome> {
    run_script_capturing_stdout(name, source, config).1
}

/// Executes a `JavaScript` script and returns any `print()` / `console.log()` output accumulated
/// prior to completion or an uncaught error alongside the [`ScriptOutcome`] result.
pub fn run_script_capturing_stdout(
    name: &str,
    source: &str,
    config: ScriptConfig,
) -> (String, CliResult<ScriptOutcome>) {
    let script_name = name.to_owned();
    let script_source = source.to_owned();

    let handle = match thread::Builder::new()
        .name("rupdf-js".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || run_script_on_thread(&script_name, &script_source, config))
    {
        Ok(h) => h,
        Err(err) => {
            return (
                String::new(),
                Err(CliError::runtime(format!(
                    "failed to spawn JavaScript thread: {err}"
                ))),
            );
        }
    };

    match handle.join() {
        Ok(pair) => pair,
        Err(_) => (
            String::new(),
            Err(CliError::runtime("JavaScript execution thread panicked")),
        ),
    }
}

/// Evaluates a sequence of interactive REPL lines inside a single persistent `JavaScript` runtime.
///
/// # Errors
///
/// Returns [`CliError`] if the runtime cannot be initialized or a worker thread panics.
pub fn run_repl_lines(lines: &[&str], config: ScriptConfig) -> CliResult<ScriptOutcome> {
    let owned_lines: Vec<String> = lines.iter().map(|&s| s.to_owned()).collect();
    let handle = thread::Builder::new()
        .name("rupdf-js-repl".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let (mut runtime, state) = init_runtime(config).map_err(|(_, e)| e)?;
            let mut last_value = JsonValue::Null;
            for (idx, line) in owned_lines.iter().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let label = format!("<repl:{}>", idx + 1);
                let step = runtime.enter(|scope| {
                    let val = scope.evaluate(&label, line)?;
                    let display = if matches!(val, Value::Undefined) {
                        None
                    } else {
                        Some(val_to_string(scope, &val)?)
                    };
                    let j = js_value_to_json(scope, &val, 0);
                    Ok::<(Option<String>, JsonValue), ScriptError>((display, j))
                });
                match step {
                    Ok((display, j)) => {
                        last_value = j;
                        if let Some(text) = display {
                            let mut st = state.borrow_mut();
                            st.stdout.push_str(&text);
                            st.stdout.push('\n');
                        }
                    }
                    Err(ScriptError::Thrown { name, .. }) if name == QUIT_SENTINEL => {
                        break;
                    }
                    Err(err) => {
                        return Err(CliError::runtime(format!("JavaScript error: {err}")));
                    }
                }
            }
            let stdout = state.borrow().stdout.clone();
            let exit_code = state.borrow().exit_code.unwrap_or(i32::from(EXIT_OK));
            Ok(ScriptOutcome {
                exit_code,
                stdout,
                last_value,
            })
        })
        .map_err(|err| CliError::runtime(format!("failed to spawn JavaScript thread: {err}")))?;

    handle
        .join()
        .map_err(|_| CliError::runtime("JavaScript REPL thread panicked"))?
}

enum ReplReply {
    Ready,
    InitError(String, CliError),
    Step {
        stdout_chunk: String,
        result_line: Option<String>,
    },
    Error {
        stdout_chunk: String,
        message: String,
    },
    Quit {
        stdout_chunk: String,
        exit_code: i32,
    },
}

/// Runs an interactive line-by-line `JavaScript` REPL reading from `reader` and writing to `io`.
pub(crate) fn run_interactive_repl(
    initial_script: Option<(&str, &str)>,
    config: ScriptConfig,
    mut reader: impl BufRead,
    io: &mut RunIo<'_>,
) -> CliResult<u8> {
    let init_pair = initial_script.map(|(n, s)| (n.to_owned(), s.to_owned()));
    let (cmd_tx, cmd_rx) = mpsc::channel::<Option<String>>();
    let (rep_tx, rep_rx) = mpsc::channel::<ReplReply>();

    let worker = thread::Builder::new()
        .name("rupdf-js-repl".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let (mut runtime, state) = match init_runtime(config) {
                Ok(pair) => pair,
                Err((partial, err)) => {
                    let _ = rep_tx.send(ReplReply::InitError(partial, err));
                    return;
                }
            };

            if let Some((name, src)) = init_pair {
                let res = runtime.enter(|scope| scope.evaluate(&name, &src));
                let chunk = std::mem::take(&mut state.borrow_mut().stdout);
                match res {
                    Ok(_) => {
                        let _ = rep_tx.send(ReplReply::Step {
                            stdout_chunk: chunk,
                            result_line: None,
                        });
                    }
                    Err(ScriptError::Thrown { name: ename, .. }) if ename == QUIT_SENTINEL => {
                        let code = state.borrow().exit_code.unwrap_or(i32::from(EXIT_OK));
                        let _ = rep_tx.send(ReplReply::Quit {
                            stdout_chunk: chunk,
                            exit_code: code,
                        });
                        return;
                    }
                    Err(err) => {
                        let _ = rep_tx.send(ReplReply::InitError(
                            chunk,
                            CliError::runtime(format!("JavaScript error: {err}")),
                        ));
                        return;
                    }
                }
            } else {
                let _ = rep_tx.send(ReplReply::Ready);
            }

            let mut line_no = 0_usize;
            while let Ok(Some(line)) = cmd_rx.recv() {
                line_no += 1;
                let label = format!("<stdin:{line_no}>");
                let step = runtime.enter(|scope| {
                    let val = scope.evaluate(&label, &line)?;
                    if matches!(val, Value::Undefined) {
                        Ok(None)
                    } else {
                        Ok(Some(val_to_string(scope, &val)?))
                    }
                });
                let chunk = std::mem::take(&mut state.borrow_mut().stdout);
                match step {
                    Ok(result_line) => {
                        let _ = rep_tx.send(ReplReply::Step {
                            stdout_chunk: chunk,
                            result_line,
                        });
                    }
                    Err(ScriptError::Thrown { name: ename, .. }) if ename == QUIT_SENTINEL => {
                        let code = state.borrow().exit_code.unwrap_or(i32::from(EXIT_OK));
                        let _ = rep_tx.send(ReplReply::Quit {
                            stdout_chunk: chunk,
                            exit_code: code,
                        });
                        return;
                    }
                    Err(err) => {
                        let _ = rep_tx.send(ReplReply::Error {
                            stdout_chunk: chunk,
                            message: err.to_string(),
                        });
                    }
                }
            }
            let chunk = std::mem::take(&mut state.borrow_mut().stdout);
            let code = state.borrow().exit_code.unwrap_or(i32::from(EXIT_OK));
            let _ = rep_tx.send(ReplReply::Quit {
                stdout_chunk: chunk,
                exit_code: code,
            });
        })
        .map_err(|err| CliError::runtime(format!("failed to spawn REPL thread: {err}")))?;

    match rep_rx.recv() {
        Ok(ReplReply::Ready) => {}
        Ok(ReplReply::Step { stdout_chunk, .. }) => {
            if !stdout_chunk.is_empty() {
                write!(io.stdout, "{stdout_chunk}")?;
                io.stdout.flush()?;
            }
        }
        Ok(ReplReply::Quit {
            stdout_chunk,
            exit_code,
        }) => {
            if !stdout_chunk.is_empty() {
                write!(io.stdout, "{stdout_chunk}")?;
                io.stdout.flush()?;
            }
            let _ = worker.join();
            return Ok(u8::try_from(exit_code).unwrap_or(1));
        }
        Ok(ReplReply::InitError(partial, err)) => {
            if !partial.is_empty() {
                write!(io.stdout, "{partial}")?;
                io.stdout.flush()?;
            }
            let _ = worker.join();
            return Err(err);
        }
        Ok(ReplReply::Error { message, .. }) => {
            let _ = worker.join();
            return Err(CliError::runtime(message));
        }
        Err(_) => {
            let _ = worker.join();
            return Err(CliError::runtime("JavaScript REPL worker disconnected"));
        }
    }

    let mut exit_code = i32::from(EXIT_OK);
    let mut buf = String::new();
    loop {
        write!(io.stdout, "> ")?;
        io.stdout.flush()?;
        buf.clear();
        let read_bytes = reader.read_line(&mut buf)?;
        if read_bytes == 0 {
            let _ = cmd_tx.send(None);
            if let Ok(ReplReply::Quit {
                stdout_chunk,
                exit_code: code,
            }) = rep_rx.recv()
            {
                if !stdout_chunk.is_empty() {
                    write!(io.stdout, "{stdout_chunk}")?;
                }
                exit_code = code;
            }
            writeln!(io.stdout)?;
            io.stdout.flush()?;
            break;
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        if cmd_tx.send(Some(buf.clone())).is_err() {
            break;
        }
        match rep_rx.recv() {
            Ok(ReplReply::Step {
                stdout_chunk,
                result_line,
            }) => {
                if !stdout_chunk.is_empty() {
                    write!(io.stdout, "{stdout_chunk}")?;
                }
                if let Some(res) = result_line {
                    writeln!(io.stdout, "{res}")?;
                }
                io.stdout.flush()?;
            }
            Ok(ReplReply::Error {
                stdout_chunk,
                message,
            }) => {
                if !stdout_chunk.is_empty() {
                    write!(io.stdout, "{stdout_chunk}")?;
                    io.stdout.flush()?;
                }
                writeln!(io.stderr, "error: {message}")?;
                io.stderr.flush()?;
            }
            Ok(ReplReply::Quit {
                stdout_chunk,
                exit_code: code,
            }) => {
                if !stdout_chunk.is_empty() {
                    write!(io.stdout, "{stdout_chunk}")?;
                    io.stdout.flush()?;
                }
                exit_code = code;
                break;
            }
            _ => break,
        }
    }

    let _ = worker.join();
    Ok(u8::try_from(exit_code).unwrap_or(1))
}

fn init_runtime(config: ScriptConfig) -> Result<(Runtime, SharedScriptState), (String, CliError)> {
    let state = ScriptState::new(config.file_access, config.base_dir, config.limits);
    let host = CliScriptHost {
        state: Rc::clone(&state),
    };
    let mut runtime = Runtime::new(&config.limits, host).map_err(|err| {
        (
            String::new(),
            CliError::runtime(format!("failed to initialize JS runtime: {err}")),
        )
    })?;

    let init = (|| -> Result<(), ScriptError> {
        geometry::register(&mut runtime, Rc::clone(&state))?;
        dom::register(&mut runtime, Rc::clone(&state))?;
        draw::register(&mut runtime, Rc::clone(&state))?;
        stext::register(&mut runtime, Rc::clone(&state))?;
        pdf::register(&mut runtime, Rc::clone(&state))?;
        archive_ext::register(&mut runtime, Rc::clone(&state))?;
        install_globals_and_namespace(&mut runtime, Rc::clone(&state), &config.script_args)?;
        Ok(())
    })();
    if let Err(err) = init {
        let partial = state.borrow().stdout.clone();
        return Err((partial, CliError::runtime(err.to_string())));
    }
    Ok((runtime, state))
}

fn run_script_on_thread(
    name: &str,
    source: &str,
    config: ScriptConfig,
) -> (String, CliResult<ScriptOutcome>) {
    let (mut runtime, state) = match init_runtime(config) {
        Ok(pair) => pair,
        Err((partial, err)) => return (partial, Err(err)),
    };

    let eval_result = runtime.enter(|scope| {
        let value = scope.evaluate(name, source)?;
        let json_val = js_value_to_json(scope, &value, 0);
        Ok::<JsonValue, ScriptError>(json_val)
    });

    match eval_result {
        Ok(last_value) => {
            let stdout = state.borrow().stdout.clone();
            let exit_code = state.borrow().exit_code.unwrap_or(i32::from(EXIT_OK));
            (
                stdout.clone(),
                Ok(ScriptOutcome {
                    exit_code,
                    stdout,
                    last_value,
                }),
            )
        }
        Err(ScriptError::Thrown { name: err_name, .. }) if err_name == QUIT_SENTINEL => {
            let stdout = state.borrow().stdout.clone();
            let exit_code = state.borrow().exit_code.unwrap_or(i32::from(EXIT_OK));
            (
                stdout.clone(),
                Ok(ScriptOutcome {
                    exit_code,
                    stdout,
                    last_value: JsonValue::Null,
                }),
            )
        }
        Err(err) => {
            let partial = state.borrow().stdout.clone();
            (
                partial,
                Err(CliError::runtime(format!("JavaScript error: {err}"))),
            )
        }
    }
}

fn install_globals_and_namespace(
    runtime: &mut Runtime,
    state: SharedScriptState,
    script_args: &[String],
) -> Result<(), ScriptError> {
    let args_val = Value::Array(script_args.iter().cloned().map(Value::String).collect());

    runtime.enter(|scope| {
        let global = scope.global();
        scope.set(&global, "scriptArgs", &args_val)?;
        scope.set(&global, "argv", &args_val)?;

        // `print(...args)`
        let print_state = Rc::clone(&state);
        set_fn(scope, &global, "print", 1, move |scope, args| {
            let mut line = String::new();
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    line.push(' ');
                }
                line.push_str(&val_to_string(scope, a)?);
            }
            line.push('\n');
            print_state.borrow_mut().stdout.push_str(&line);
            Ok(Value::Undefined)
        })?;

        // `repr(value)` helper (matches MuPDF's REPL/run helper)
        set_fn(scope, &global, "repr", 1, |scope, args| {
            let j = js_value_to_json(scope, arg(args, 0), 0);
            let s = serde_json::to_string_pretty(&j).unwrap_or_else(|_| "null".to_owned());
            Ok(Value::String(s))
        })?;

        // `read(path)` -> UTF-8 string
        let read_state = Rc::clone(&state);
        set_fn(scope, &global, "read", 1, move |scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let bytes = read_state.borrow().read_file(&path)?;
            scope.charge(bytes.len())?;
            Ok(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        })?;

        // `readBuffer(path)` -> Buffer
        let read_buf_state = Rc::clone(&state);
        set_fn(scope, &global, "readBuffer", 1, move |scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let bytes = read_buf_state.borrow().read_file(&path)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })?;

        // `readFile(path)` -> Buffer
        let read_file_state = Rc::clone(&state);
        set_fn(scope, &global, "readFile", 1, move |scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let bytes = read_file_state.borrow().read_file(&path)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })?;

        // `write(data, filename)` writes `data` bytes to `filename` (matching `mutool run`).
        let write_state = Rc::clone(&state);
        set_fn(scope, &global, "write", 2, move |scope, args| {
            if args.len() < 2 {
                return Err(ScriptError::type_error(
                    "write(data, filename) requires two arguments",
                ));
            }
            let bytes = val_to_bytes(scope, &args[0])?;
            let path = val_to_string(scope, &args[1])?;
            write_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })?;

        // `writeFile(path, buf)` writes `buf` bytes to `path`.
        let write_file_state = Rc::clone(&state);
        set_fn(scope, &global, "writeFile", 2, move |scope, args| {
            if args.len() < 2 {
                return Err(ScriptError::type_error(
                    "writeFile(path, buf) requires two arguments",
                ));
            }
            let path = val_to_string(scope, &args[0])?;
            let bytes = val_to_bytes(scope, &args[1])?;
            write_file_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })?;

        // `load(path)` reads and evaluates another JS file in the current scope.
        let load_state = Rc::clone(&state);
        set_fn(scope, &global, "load", 1, move |scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let bytes = load_state.borrow().read_file(&path)?;
            let code = String::from_utf8(bytes).map_err(|err| {
                ScriptError::error(format!("script {path:?} is not UTF-8: {err}"))
            })?;
            scope.evaluate(&path, &code)
        })?;

        // `gc()` deterministic hook matching `mutool run`.
        set_fn(scope, &global, "gc", 0, |_, _| Ok(Value::Undefined))?;

        // `enableICC(enabled?)` / `isICCEnabled()`
        let icc_set_state = Rc::clone(&state);
        set_fn(scope, &global, "enableICC", 1, move |_, args| {
            let on = val_to_bool(arg(args, 0), true);
            icc_set_state.borrow_mut().icc_enabled = on;
            Ok(Value::Bool(on))
        })?;
        let icc_get_state = Rc::clone(&state);
        set_fn(scope, &global, "isICCEnabled", 0, move |_, _| {
            Ok(Value::Bool(icc_get_state.borrow().icc_enabled))
        })?;

        // `setAA(level)` / `setTextAA(level)` / `setGraphicsAA(level)` + getters
        let aa_set_state = Rc::clone(&state);
        set_fn(scope, &global, "setAA", 1, move |scope, args| {
            let lvl = val_to_i32(scope, arg(args, 0), 8)?;
            let aa = aa_from_level(lvl)?;
            let mut st = aa_set_state.borrow_mut();
            st.graphics_aa = aa;
            st.text_aa = aa;
            Ok(Value::Undefined)
        })?;
        let aa_get_state = Rc::clone(&state);
        set_fn(scope, &global, "getAA", 0, move |_, _| {
            Ok(Value::Number(f64::from(aa_to_level(
                aa_get_state.borrow().graphics_aa,
            ))))
        })?;
        let taa_set_state = Rc::clone(&state);
        set_fn(scope, &global, "setTextAA", 1, move |scope, args| {
            let lvl = val_to_i32(scope, arg(args, 0), 8)?;
            let aa = aa_from_level(lvl)?;
            taa_set_state.borrow_mut().text_aa = aa;
            Ok(Value::Undefined)
        })?;
        let taa_get_state = Rc::clone(&state);
        set_fn(scope, &global, "getTextAA", 0, move |_, _| {
            Ok(Value::Number(f64::from(aa_to_level(
                taa_get_state.borrow().text_aa,
            ))))
        })?;
        let gaa_set_state = Rc::clone(&state);
        set_fn(scope, &global, "setGraphicsAA", 1, move |scope, args| {
            let lvl = val_to_i32(scope, arg(args, 0), 8)?;
            let aa = aa_from_level(lvl)?;
            gaa_set_state.borrow_mut().graphics_aa = aa;
            Ok(Value::Undefined)
        })?;
        let gaa_get_state = Rc::clone(&state);
        set_fn(scope, &global, "getGraphicsAA", 0, move |_, _| {
            Ok(Value::Number(f64::from(aa_to_level(
                gaa_get_state.borrow().graphics_aa,
            ))))
        })?;

        // `installLoadFontFunction(fn)`
        let font_fn_state = Rc::clone(&state);
        set_fn(
            scope,
            &global,
            "installLoadFontFunction",
            1,
            move |scope, args| {
                let first = arg(args, 0);
                if first.is_nullish() {
                    font_fn_state.borrow_mut().load_font_callback = None;
                    return Ok(Value::Undefined);
                }
                let Value::Object(obj) = first else {
                    return Err(ScriptError::type_error(
                        "installLoadFontFunction expects a function or null",
                    ));
                };
                if !scope.is_function(obj) {
                    return Err(ScriptError::type_error(
                        "installLoadFontFunction expects a function or null",
                    ));
                }
                font_fn_state.borrow_mut().load_font_callback = Some(obj.clone());
                Ok(Value::Undefined)
            },
        )?;

        // `encodeBarcode(format, text, options?)`
        let enc_bc_state = Rc::clone(&state);
        set_fn(scope, &global, "encodeBarcode", 3, move |scope, args| {
            js_encode_barcode(scope, args, &enc_bc_state)
        })?;

        // `decodeBarcode(pixmap_or_image, options?)`
        let dec_bc_state = Rc::clone(&state);
        set_fn(scope, &global, "decodeBarcode", 2, move |scope, args| {
            js_decode_barcode(scope, args, &dec_bc_state)
        })?;

        // `validate(doc, level?)` invokes structural syntax and PDF/A / PDF/UA conformance checks.
        set_fn(scope, &global, "validate", 2, pdf::js_validate_global)?;

        // `quit(code?)` and `exit(code?)` exit cleanly with the requested exit status.
        let quit_state = Rc::clone(&state);
        set_fn(scope, &global, "quit", 1, move |scope, args| {
            let code = val_to_i32(scope, arg(args, 0), 0)?;
            quit_state.borrow_mut().exit_code = Some(code);
            Err(ScriptError::thrown(QUIT_SENTINEL, "quit"))
        })?;
        let exit_state = Rc::clone(&state);
        set_fn(scope, &global, "exit", 1, move |scope, args| {
            let code = val_to_i32(scope, arg(args, 0), 0)?;
            exit_state.borrow_mut().exit_code = Some(code);
            Err(ScriptError::thrown(QUIT_SENTINEL, "exit"))
        })?;

        // `console.log` / `console.error` / `console.warn`
        let console = scope.object()?;
        let log_state = Rc::clone(&state);
        set_fn(scope, &console, "log", 1, move |scope, args| {
            let mut line = String::new();
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    line.push(' ');
                }
                line.push_str(&val_to_string(scope, a)?);
            }
            line.push('\n');
            log_state.borrow_mut().stdout.push_str(&line);
            Ok(Value::Undefined)
        })?;
        let log_fn = scope.get(&console, "log")?;
        scope.set(&console, "info", &log_fn)?;
        scope.set(&console, "warn", &log_fn)?;
        scope.set(&console, "error", &log_fn)?;
        scope.set(&global, "console", &Value::Object(console))?;

        // `mupdf` namespace mirroring every registered class & utility function
        let mupdf_ns = scope.object()?;
        for &name in MUPDF_CLASSES {
            let val = scope.get(&global, name)?;
            if !val.is_nullish() {
                scope.set(&mupdf_ns, name, &val)?;
            }
        }
        for &fn_name in MUPDF_FUNCTIONS {
            let val = scope.get(&global, fn_name)?;
            if !val.is_nullish() {
                scope.set(&mupdf_ns, fn_name, &val)?;
            }
        }
        scope.set(&mupdf_ns, "Version", &Value::String(VERSION.to_owned()))?;
        scope.set(&mupdf_ns, "version", &Value::String(VERSION.to_owned()))?;
        if let Value::Object(doc_ctor) = scope.get(&global, "Document")? {
            let open_fn = scope.get(&doc_ctor, "openDocument")?;
            scope.set(&mupdf_ns, "openDocument", &open_fn)?;
        }
        scope.set(&global, "mupdf", &Value::Object(mupdf_ns))?;
        Ok(())
    })
}

fn js_encode_barcode(
    scope: &mut Scope<'_>,
    args: &[Value],
    state: &SharedScriptState,
) -> Result<Value, ScriptError> {
    let fmt_str = val_to_string(scope, arg(args, 0))?;
    let format = BarcodeFormat::from_name(&fmt_str)
        .ok_or_else(|| ScriptError::type_error(format!("unknown barcode format {fmt_str:?}")))?;
    let payload = val_to_string(scope, arg(args, 1))?;

    let mut opts = EncodeOptions::default();
    opts.limits = state.borrow().limits;
    let mut output_mode = String::new();

    if let Value::Object(opt_obj) = arg(args, 2) {
        let scale_v = scope.get(opt_obj, "scale")?;
        if !scale_v.is_nullish() {
            opts.module_size = val_to_usize(scope, &scale_v, 4)?.max(1) as u32;
        }
        let qz_v = scope.get(opt_obj, "quietZone")?;
        if !qz_v.is_nullish() {
            opts.quiet_zone = Some(val_to_usize(scope, &qz_v, 0)? as u32);
        }
        let bh_v = scope.get(opt_obj, "barHeight")?;
        if !bh_v.is_nullish() {
            opts.bar_height = val_to_usize(scope, &bh_v, 30)?.max(1) as u32;
        }
        let ecc_v = scope.get(opt_obj, "ecc")?;
        if !ecc_v.is_nullish() {
            let s = val_to_string(scope, &ecc_v)?;
            opts.ecc = match s.trim().to_ascii_lowercase().as_str() {
                "l" | "low" => EccLevel::Low,
                "m" | "medium" => EccLevel::Medium,
                "q" | "quartile" => EccLevel::Quartile,
                "h" | "high" => EccLevel::High,
                other => other.parse::<u8>().map_or(EccLevel::Auto, EccLevel::Level),
            };
        }
        let hri_v = scope.get(opt_obj, "hri")?;
        if !hri_v.is_nullish() {
            opts.hri = match val_to_string(scope, &hri_v)?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "below" | "bottom" | "true" => HriMode::Below,
                "above" | "top" => HriMode::Above,
                _ => HriMode::None,
            };
        }
        let gs1_v = scope.get(opt_obj, "gs1")?;
        if val_to_bool(&gs1_v, false) {
            opts.gs1 = Gs1Mode::Gs1;
        }
        let ascii_v = scope.get(opt_obj, "fullAscii")?;
        if val_to_bool(&ascii_v, false) {
            opts.ascii = AsciiMode::FullAscii;
        }
        let chk_v = scope.get(opt_obj, "checksum")?;
        if !chk_v.is_nullish() {
            opts.checksum = match val_to_string(scope, &chk_v)?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "include" | "yes" | "true" => ChecksumMode::Include,
                "omit" | "no" | "false" => ChecksumMode::Omit,
                _ => ChecksumMode::Auto,
            };
        }
        let aztec_v = scope.get(opt_obj, "aztec")?;
        if !aztec_v.is_nullish() {
            opts.aztec_style = match val_to_string(scope, &aztec_v)?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "compact" => AztecStyle::Compact,
                "full" | "full-range" => AztecStyle::FullRange,
                _ => AztecStyle::Auto,
            };
        }
        let dm_v = scope.get(opt_obj, "dmShape")?;
        if !dm_v.is_nullish() {
            opts.data_matrix_shape = match val_to_string(scope, &dm_v)?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "square" => DataMatrixShape::Square,
                "rect" | "rectangular" => DataMatrixShape::Rectangular,
                _ => DataMatrixShape::Auto,
            };
        }
        let cols_v = scope.get(opt_obj, "pdf417Cols")?;
        if !cols_v.is_nullish() {
            opts.pdf417_columns = Some(val_to_usize(scope, &cols_v, 4)?.clamp(1, 30) as u8);
        }
        let eci_v = scope.get(opt_obj, "eci")?;
        if !eci_v.is_nullish() {
            opts.eci = Some(val_to_usize(scope, &eci_v, 0)? as u32);
        }
        let addon_v = scope.get(opt_obj, "addon")?;
        if !addon_v.is_nullish() {
            let s = val_to_string(scope, &addon_v)?;
            if !s.is_empty() {
                opts.addon = Some(s);
            }
        }
        let out_v = scope.get(opt_obj, "output")?;
        if !out_v.is_nullish() {
            output_mode = val_to_string(scope, &out_v)?.to_ascii_lowercase();
        }
        let as_svg_v = scope.get(opt_obj, "asSVG")?;
        if val_to_bool(&as_svg_v, false) {
            output_mode = "svg".to_owned();
        }
    } else if let Some(scale_num) = arg(args, 2).as_number()
        && scale_num >= 1.0
    {
        opts.module_size = (scale_num.trunc() as u32).max(1);
    }

    let symbol =
        encode(format, &payload, &opts).map_err(|err| ScriptError::error(err.to_string()))?;

    match output_mode.as_str() {
        "svg" => Ok(Value::String(symbol.to_svg(opts.module_size as f32))),
        "displaylist" | "dl" => {
            let w = (symbol.total_width() * opts.module_size.max(1)) as f32;
            let h = (symbol.total_height() * opts.module_size.max(1)) as f32;
            let dl = symbol.to_display_list(Rect::new(0.0, 0.0, w, h));
            Ok(Value::Object(scope.create(JsDisplayList::from_arc(
                std::sync::Arc::new(dl),
            ))?))
        }
        _ => {
            let pm = symbol
                .to_pixmap(opts.module_size)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let pm_obj = scope.create(JsPixmap::new(pm))?;
            scope.set(
                &pm_obj,
                "format",
                &Value::String(symbol.format().mutool_name().to_owned()),
            )?;
            scope.set(
                &pm_obj,
                "text",
                &Value::String(symbol.payload_text().to_owned()),
            )?;
            scope.set(
                &pm_obj,
                "svg",
                &Value::String(symbol.to_svg(opts.module_size as f32)),
            )?;
            Ok(Value::Object(pm_obj))
        }
    }
}

fn js_decode_barcode(
    scope: &mut Scope<'_>,
    args: &[Value],
    state: &SharedScriptState,
) -> Result<Value, ScriptError> {
    let mut opts = DecodeOptions::default();
    opts.limits = state.borrow().limits;

    if let Value::Object(opt_obj) = arg(args, 1) {
        let fmt_v = scope.get(opt_obj, "format")?;
        if !fmt_v.is_nullish() {
            let s = val_to_string(scope, &fmt_v)?;
            for tok in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if let Some(f) = BarcodeFormat::from_name(tok) {
                    opts.formats.push(f);
                }
            }
        }
        let fmts_v = scope.get(opt_obj, "formats")?;
        if let Value::Array(items) = fmts_v {
            for item in &items {
                let s = val_to_string(scope, item)?;
                if let Some(f) = BarcodeFormat::from_name(&s) {
                    opts.formats.push(f);
                }
            }
        }
        let eff_v = scope.get(opt_obj, "effort")?;
        if !eff_v.is_nullish() {
            opts.effort = match val_to_string(scope, &eff_v)?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "fast" => ScanEffort::Fast,
                "hard" | "try-harder" | "tryharder" => ScanEffort::TryHarder,
                _ => ScanEffort::Normal,
            };
        }
        let rot_v = scope.get(opt_obj, "rotation")?;
        if !rot_v.is_nullish() {
            opts.rotation = match val_to_string(scope, &rot_v)?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "upright" | "0" | "none" => RotationMode::UprightOnly,
                "cardinal" | "90" => RotationMode::Cardinal,
                _ => RotationMode::Auto,
            };
        }
        let bin_v = scope.get(opt_obj, "binarizer")?;
        if !bin_v.is_nullish() {
            opts.binarizer = match val_to_string(scope, &bin_v)?
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "otsu" | "global" => BinarizerMode::GlobalOtsu,
                "adaptive" | "local" => BinarizerMode::LocalAdaptive,
                _ => BinarizerMode::Auto,
            };
        }
        let max_v = scope.get(opt_obj, "maxResults")?;
        if !max_v.is_nullish() {
            opts.max_results = val_to_usize(scope, &max_v, 32)?.max(1);
        }
        let dpi_v = scope.get(opt_obj, "dpi")?;
        if !dpi_v.is_nullish() {
            opts.render_dpi = val_to_f32(scope, &dpi_v, 200.0)?.clamp(36.0, 1200.0);
        }
    } else if !arg(args, 1).is_nullish() {
        let fmt_s = val_to_string(scope, arg(args, 1))?;
        for tok in fmt_s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if let Some(f) = BarcodeFormat::from_name(tok) {
                opts.formats.push(f);
            }
        }
    }

    let first = arg(args, 0);
    let found: Vec<DecodedBarcode> = if let Value::Object(obj) = first {
        if let Some(pm) = scope.host_value::<JsPixmap>(obj) {
            let snap = pm.snapshot()?;
            decode_pixmap(&snap, &opts).map_err(|err| ScriptError::error(err.to_string()))?
        } else if let Some(img) = scope.host_value::<JsImage>(obj) {
            let snap = img.to_pixmap()?;
            decode_pixmap(&snap, &opts).map_err(|err| ScriptError::error(err.to_string()))?
        } else if let Some(dl) = scope.host_value::<JsDisplayList>(obj) {
            let list = dl.snapshot();
            decode_page(&list, &opts).map_err(|err| ScriptError::error(err.to_string()))?
        } else if let Some(pdf_page) = scope.host_value::<JsPdfPage>(obj) {
            let doc = pdf_page.doc.borrow().snapshot_doc();
            let page = doc
                .page(pdf_page.index)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let list = page
                .display_list()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            decode_page(&list, &opts).map_err(|err| ScriptError::error(err.to_string()))?
        } else if let Some(gen_page) = scope.host_value::<JsPage>(obj) {
            let list = {
                let global = scope.global();
                let Value::Object(p_ctor) = scope.get(&global, "Page")? else {
                    return Err(ScriptError::error("Page constructor unavailable"));
                };
                let Value::Object(proto) = scope.get(&p_ctor, "prototype")? else {
                    return Err(ScriptError::error("Page prototype unavailable"));
                };
                let Value::Object(to_dl) = scope.get(&proto, "toDisplayList")? else {
                    return Err(ScriptError::error("Page.toDisplayList unavailable"));
                };
                let dl_val = scope.call(&to_dl, &Value::Object(obj.clone()), &[])?;
                let _ = gen_page;
                let Value::Object(dl_obj) = dl_val else {
                    return Err(ScriptError::error("toDisplayList failed"));
                };
                scope
                    .host_value::<JsDisplayList>(&dl_obj)
                    .ok_or_else(|| ScriptError::error("expected DisplayList"))?
                    .snapshot()
            };
            decode_page(&list, &opts).map_err(|err| ScriptError::error(err.to_string()))?
        } else if let Some(buf) = scope.host_value::<JsBuffer>(obj) {
            let img_data = decode_raster(&buf.bytes(), &ImgDecodeOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            decode_image(&img_data, &opts).map_err(|err| ScriptError::error(err.to_string()))?
        } else {
            return Err(ScriptError::type_error(
                "decodeBarcode expects a Pixmap, Image, Page, PDFPage, DisplayList, Buffer, or image path",
            ));
        }
    } else {
        let path = val_to_string(scope, first)?;
        let bytes = state.borrow().read_file(&path)?;
        let img_data = decode_raster(&bytes, &ImgDecodeOptions::default())
            .map_err(|err| ScriptError::error(err.to_string()))?;
        decode_image(&img_data, &opts).map_err(|err| ScriptError::error(err.to_string()))?
    };

    let mut out = Vec::with_capacity(found.len());
    for item in found {
        let obj = scope.object()?;
        scope.set(
            &obj,
            "format",
            &Value::String(item.format.mutool_name().to_owned()),
        )?;
        scope.set(
            &obj,
            "canonicalFormat",
            &Value::String(item.format.canonical_name().to_owned()),
        )?;
        scope.set(&obj, "text", &Value::String(item.text))?;
        let raw_buf = scope.create(JsBuffer::new(item.raw_bytes))?;
        scope.set(&obj, "rawBytes", &Value::Object(raw_buf))?;
        scope.set(&obj, "quad", &quad_to_js_array(item.quad))?;
        scope.set(
            &obj,
            "orientation",
            &Value::Number(f64::from(item.orientation.degrees())),
        )?;
        scope.set(
            &obj,
            "version",
            &item.version.map_or(Value::Null, Value::String),
        )?;
        scope.set(
            &obj,
            "eci",
            &item
                .eci
                .map_or(Value::Null, |e| Value::Number(f64::from(e))),
        )?;
        scope.set(
            &obj,
            "addon",
            &item.addon.map_or(Value::Null, Value::String),
        )?;
        scope.set(
            &obj,
            "errorsCorrected",
            &Value::Number(item.errors_corrected as f64),
        )?;
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}
