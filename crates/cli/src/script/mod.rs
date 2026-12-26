//! `MuPDF`-compatible `JavaScript` scripting runtime (`rupdf run` / `mutool run`) built on `rupdf-js`.

pub(crate) mod draw;
pub(crate) mod geometry;
pub(crate) mod pdf;
pub(crate) mod state;
pub(crate) mod stext;

use std::path::PathBuf;
use std::rc::Rc;
use std::thread;

use rupdf_core::Limits;
use rupdf_js::{ConsoleAction, Runtime, ScriptError, ScriptHost, Value};
use serde_json::Value as JsonValue;

use crate::commands::VERSION;
use crate::error::{CliError, CliResult, EXIT_OK};
use crate::script::geometry::JsBuffer;
use crate::script::state::{
    QUIT_SENTINEL, ScriptState, SharedScriptState, arg, js_value_to_json, set_fn, val_to_bytes,
    val_to_i32, val_to_string,
};

pub use state::FileAccess;

/// Configuration passed to [`run_script`].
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
    /// Process exit code (`0` unless `quit(code)` was called).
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
const MUPDF_CLASSES: &[&str] = &[
    "Buffer",
    "Matrix",
    "Rect",
    "Quad",
    "ColorSpace",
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
    "StructuredText",
    "Outline",
    "Link",
    "Archive",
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

fn run_script_on_thread(
    name: &str,
    source: &str,
    config: ScriptConfig,
) -> (String, CliResult<ScriptOutcome>) {
    let state = ScriptState::new(config.file_access, config.base_dir, config.limits);
    let host = CliScriptHost {
        state: Rc::clone(&state),
    };
    let mut runtime = match Runtime::new(&config.limits, host) {
        Ok(rt) => rt,
        Err(err) => {
            return (
                String::new(),
                Err(CliError::runtime(format!(
                    "failed to initialize JS runtime: {err}"
                ))),
            );
        }
    };

    let init = (|| -> Result<(), ScriptError> {
        geometry::register(&mut runtime, Rc::clone(&state))?;
        draw::register(&mut runtime, Rc::clone(&state))?;
        stext::register(&mut runtime, Rc::clone(&state))?;
        pdf::register(&mut runtime, Rc::clone(&state))?;
        install_globals_and_namespace(&mut runtime, Rc::clone(&state), &config.script_args)?;
        Ok(())
    })();
    if let Err(err) = init {
        let partial = state.borrow().stdout.clone();
        return (partial, Err(CliError::runtime(err.to_string())));
    }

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

        // `gc()` is a deterministic no-op hook matching `mutool run`.
        set_fn(scope, &global, "gc", 0, |_, _| Ok(Value::Undefined))?;

        // `validate(doc, level?)` invokes structural syntax and PDF/A / PDF/UA conformance checks.
        set_fn(scope, &global, "validate", 2, pdf::js_validate_global)?;

        // `quit(code)` exits cleanly with the requested exit status.
        let quit_state = Rc::clone(&state);
        set_fn(scope, &global, "quit", 1, move |scope, args| {
            let code = val_to_i32(scope, arg(args, 0), 0)?;
            quit_state.borrow_mut().exit_code = Some(code);
            Err(ScriptError::thrown(QUIT_SENTINEL, "quit"))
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

        // `mupdf` namespace mirroring every registered class & convenience entry points
        let mupdf_ns = scope.object()?;
        for &name in MUPDF_CLASSES {
            let val = scope.get(&global, name)?;
            if !val.is_nullish() {
                scope.set(&mupdf_ns, name, &val)?;
            }
        }
        scope.set(&mupdf_ns, "Version", &Value::String(VERSION.to_owned()))?;
        scope.set(&mupdf_ns, "version", &Value::String(VERSION.to_owned()))?;
        if let Value::Object(doc_ctor) = scope.get(&global, "Document")? {
            let open_fn = scope.get(&doc_ctor, "openDocument")?;
            scope.set(&mupdf_ns, "openDocument", &open_fn)?;
        }
        let validate_fn = scope.get(&global, "validate")?;
        if !validate_fn.is_nullish() {
            scope.set(&mupdf_ns, "validate", &validate_fn)?;
        }
        scope.set(&global, "mupdf", &Value::Object(mupdf_ns))?;
        Ok(())
    })
}
