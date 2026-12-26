//! `rupdf run`: `MuPDF`-compatible `JavaScript` scripting runtime (`mutool run`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rupdf_core::Limits;
use serde_json::json;

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult, EXIT_OK};
use crate::output_fmt::RunIo;
use crate::script::{FileAccess, ScriptConfig, run_interactive_repl, run_script_capturing_stdout};

const RUN_SHORT: &str = "ie:";
const RUN_LONG: &[LongFlag] = &[
    LongFlag::switch("interactive"),
    LongFlag::value("eval"),
    LongFlag::switch("sandbox"),
    LongFlag::value("allow-dir"),
    LongFlag::value("max-steps"),
    LongFlag::value("max-memory"),
    LongFlag::value("max-depth"),
];

/// Runs `rupdf run`.
///
/// Stops parsing options at the first positional script filename so every subsequent flag or
/// argument is forwarded verbatim into `JavaScript` `scriptArgs`.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: RUN_SHORT,
        long: RUN_LONG,
        stop_at_first_positional: true,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help {
        write_help(io)?;
        return Ok(EXIT_OK);
    }

    let interactive = parsed.has('i') || parsed.has_long("interactive");
    let snippets: Vec<&str> = parsed
        .values('e')
        .iter()
        .chain(parsed.long_values("eval").iter())
        .map(String::as_str)
        .collect();

    let (script_path, script_args): (Option<&str>, Vec<String>) = if snippets.is_empty() {
        match parsed.positionals().split_first() {
            Some((first, rest)) => (Some(first.as_str()), rest.to_vec()),
            None if interactive => (None, Vec::new()),
            None => {
                write_help(io)?;
                return Ok(EXIT_OK);
            }
        }
    } else {
        match parsed.positionals().split_first() {
            Some((first, rest))
                if Path::new(first).extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs")
                }) && Path::new(first).is_file() =>
            {
                (Some(first.as_str()), rest.to_vec())
            }
            _ => (None, parsed.positionals().to_vec()),
        }
    };

    let initial_source: Option<(String, String)> = if !snippets.is_empty() {
        let mut combined = snippets.join("\n");
        if let Some(path) = script_path {
            let file_code = fs::read_to_string(path)
                .map_err(|err| CliError::runtime(format!("cannot read script {path:?}: {err}")))?;
            combined.push('\n');
            combined.push_str(&file_code);
            Some((path.to_owned(), combined))
        } else {
            Some(("<eval>".to_owned(), combined))
        }
    } else if let Some(path) = script_path {
        let code = fs::read_to_string(path)
            .map_err(|err| CliError::runtime(format!("cannot read script {path:?}: {err}")))?;
        Some((path.to_owned(), code))
    } else {
        None
    };

    let file_access = if parsed.has_long("sandbox") {
        FileAccess::Denied
    } else if !parsed.long_values("allow-dir").is_empty() {
        FileAccess::AllowedDirs(
            parsed
                .long_values("allow-dir")
                .iter()
                .map(PathBuf::from)
                .collect(),
        )
    } else {
        FileAccess::Unrestricted
    };

    let mut limits = Limits::default();
    limits.max_script_steps = parsed
        .long_value("max-steps")
        .map(|s| {
            s.parse::<u64>()
                .map_err(|_| CliError::usage(format!("invalid --max-steps {s:?}")))
        })
        .transpose()?
        .unwrap_or(50_000_000);
    let max_mem_mb = parsed
        .long_value("max-memory")
        .map(|s| {
            s.parse::<usize>()
                .ok()
                .filter(|&m| m > 0)
                .ok_or_else(|| CliError::usage(format!("invalid --max-memory {s:?}")))
        })
        .transpose()?
        .unwrap_or(256);
    limits.max_script_memory = max_mem_mb.saturating_mul(1024 * 1024);
    if let Some(depth_s) = parsed.long_value("max-depth") {
        limits.max_depth = depth_s
            .parse::<usize>()
            .ok()
            .filter(|&d| (16..=256).contains(&d))
            .ok_or_else(|| {
                CliError::usage(format!("invalid --max-depth {depth_s:?} (16..=256)"))
            })?;
    }

    let config = ScriptConfig {
        file_access,
        limits,
        script_args,
        base_dir: script_path
            .and_then(|p| Path::new(p).parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from),
    };

    if interactive {
        let init_ref = initial_source
            .as_ref()
            .map(|(name, code)| (name.as_str(), code.as_str()));
        let stdin = io::stdin();
        return run_interactive_repl(init_ref, config, stdin.lock(), io);
    }

    let (source_name, source_code) = initial_source.unwrap_or_default();
    let (partial_stdout, result) = run_script_capturing_stdout(&source_name, &source_code, config);
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(err) => {
            if !partial_stdout.is_empty() {
                if json_mode {
                    write!(io.stderr, "{partial_stdout}")?;
                    io.stderr.flush()?;
                } else {
                    write!(io.stdout, "{partial_stdout}")?;
                    io.stdout.flush()?;
                }
            }
            return Err(err);
        }
    };

    if json_mode {
        io.write_json(&json!({
            "command": "run",
            "script": source_name,
            "exit_code": outcome.exit_code,
            "stdout": outcome.stdout,
            "result": outcome.last_value,
        }))?;
    } else if !outcome.stdout.is_empty() {
        write!(io.stdout, "{}", outcome.stdout)?;
        io.stdout.flush()?;
    }

    Ok(u8::try_from(outcome.exit_code).unwrap_or(1))
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} run [options] <script.js> [scriptArgs...]\n\
           or: {} run [options] -e '<javascript>' [-- scriptArgs...]\n\
           or: {} run -i [options] [script.js]\n\
         \n\
         Run MuPDF-compatible JavaScript scripts with configurable sandboxing and limits.\n\
         \n\
         Options:\n\
           -i / --interactive Start interactive JavaScript REPL (after optional script)\n\
           -e / --eval <js>   Evaluate inline JavaScript snippet (repeatable)\n\
           --sandbox          Disable all host filesystem access\n\
           --allow-dir <dir>  Restrict host filesystem access to directory (repeatable)\n\
           --max-steps <N>    Maximum JS execution steps (default 50000000)\n\
           --max-memory <MB>  Maximum JS memory in MiB (default 256)\n\
           --max-depth <N>    Maximum call recursion depth (16..256)\n\
           --json             Emit JSON execution summary and captured stdout",
        io.program, io.program, io.program
    )?;
    Ok(())
}
