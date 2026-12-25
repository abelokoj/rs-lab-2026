//! Zero-dependency workspace automation runner (`cargo xtask <command>`).

use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// Standalone binding workspaces excluded from the root Cargo workspace.
const BINDING_MANIFESTS: [&str; 4] = [
    "bindings/cpp/Cargo.toml",
    "bindings/python/Cargo.toml",
    "bindings/java/Cargo.toml",
    "bindings/wasm/Cargo.toml",
];

/// Standalone .NET C# binding project checked when `dotnet` is available on `PATH`.
const CSHARP_PROJECT: &str = "bindings/csharp/RuPDF.csproj";

/// Failure returned by an `xtask` command.
#[derive(Debug)]
struct TaskError(String);

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for TaskError {}

/// Parsed `xtask` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TaskCommand {
    /// Run formatting, strict clippy, and workspace tests.
    Verify {
        /// Optional Cargo `-j <jobs>` concurrency override.
        jobs: Option<String>,
    },
    /// Check formatting across the root workspace and all standalone Rust bindings.
    FmtCheck,
    /// Check standalone bindings (`cpp`, `java`, `wasm`, and C# when `dotnet` is on `PATH`).
    CheckBindings {
        /// Optional Cargo `-j <jobs>` concurrency override.
        jobs: Option<String>,
    },
    /// Print CLI usage.
    Help,
}

fn parse_args<I, S>(args: I) -> Result<TaskCommand, TaskError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(cmd) = iter.next() else {
        return Ok(TaskCommand::Help);
    };
    match cmd.as_ref() {
        "verify" => {
            let jobs = parse_jobs(iter)?;
            Ok(TaskCommand::Verify { jobs })
        }
        "fmt" => Ok(TaskCommand::FmtCheck),
        "bindings" => {
            let jobs = parse_jobs(iter)?;
            Ok(TaskCommand::CheckBindings { jobs })
        }
        "help" | "-h" | "--help" => Ok(TaskCommand::Help),
        other => Err(TaskError(format!(
            "unknown xtask command `{other}` (run `cargo xtask help`)"
        ))),
    }
}

fn parse_jobs<I, S>(mut iter: I) -> Result<Option<String>, TaskError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    let mut jobs = None;
    while let Some(flag) = iter.next() {
        match flag.as_ref() {
            "-j" | "--jobs" => {
                let value = iter.next().ok_or_else(|| {
                    TaskError(String::from("expected integer value after `--jobs`"))
                })?;
                if value.as_ref().parse::<usize>().is_err() {
                    return Err(TaskError(format!(
                        "invalid `--jobs` count: `{}`",
                        value.as_ref()
                    )));
                }
                jobs = Some(value.as_ref().to_owned());
            }
            other => {
                return Err(TaskError(format!("unknown flag `{other}`")));
            }
        }
    }
    Ok(jobs)
}

fn workspace_root() -> Result<PathBuf, TaskError> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| TaskError(String::from("failed to locate workspace root")))
}

fn run_cargo(root: &Path, args: &[&str]) -> Result<(), TaskError> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(&cargo)
        .current_dir(root)
        .args(args)
        .status()
        .map_err(|err| TaskError(format!("failed to spawn cargo: {err}")))?;
    if !status.success() {
        return Err(TaskError(format!(
            "cargo {} failed with status {status}",
            args.join(" ")
        )));
    }
    Ok(())
}

fn run_fmt_check(root: &Path) -> Result<(), TaskError> {
    run_cargo(root, &["fmt", "--all", "--", "--check"])?;
    for manifest in BINDING_MANIFESTS {
        run_cargo(
            root,
            &["fmt", "--manifest-path", manifest, "--all", "--", "--check"],
        )?;
    }
    Ok(())
}

fn run_verify(root: &Path, jobs: Option<&str>) -> Result<(), TaskError> {
    run_fmt_check(root)?;

    let mut clippy_args = vec!["clippy", "--workspace", "--all-targets"];
    if let Some(j) = jobs {
        clippy_args.extend(["-j", j]);
    }
    clippy_args.extend(["--", "-D", "warnings"]);
    run_cargo(root, &clippy_args)?;

    let mut test_args = vec!["test", "--workspace", "--no-fail-fast"];
    if let Some(j) = jobs {
        test_args.extend(["-j", j]);
    }
    run_cargo(root, &test_args)
}

fn run_bindings(root: &Path, jobs: Option<&str>) -> Result<(), TaskError> {
    for manifest in [
        "bindings/cpp/Cargo.toml",
        "bindings/java/Cargo.toml",
        "bindings/wasm/Cargo.toml",
    ] {
        let mut args = vec!["test", "--manifest-path", manifest, "--no-fail-fast"];
        if let Some(j) = jobs {
            args.extend(["-j", j]);
        }
        run_cargo(root, &args)?;
    }

    let dotnet = env::var_os("DOTNET").unwrap_or_else(|| "dotnet".into());
    let _ = run_csharp_check_with(root, &dotnet)?;
    Ok(())
}

fn is_dotnet_available(dotnet: &OsStr) -> Result<bool, TaskError> {
    match Command::new(dotnet)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => Ok(status.success()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(TaskError(format!("failed to probe dotnet: {err}"))),
    }
}

fn run_csharp_check_with(root: &Path, dotnet: &OsStr) -> Result<bool, TaskError> {
    if !is_dotnet_available(dotnet)? {
        println!("xtask: skipping C# binding check (`dotnet` not found on PATH)");
        return Ok(false);
    }
    let status = Command::new(dotnet)
        .current_dir(root)
        .args(["build", CSHARP_PROJECT, "--nologo"])
        .status()
        .map_err(|err| TaskError(format!("failed to spawn dotnet: {err}")))?;
    if !status.success() {
        return Err(TaskError(format!(
            "dotnet build {CSHARP_PROJECT} failed with status {status}"
        )));
    }
    Ok(true)
}

fn print_help() {
    println!(
        "Usage: cargo xtask <command> [options]\n\n\
         Commands:\n  \
           verify [--jobs N]    Run rustfmt check, clippy -D warnings, and workspace tests\n  \
           fmt                  Check formatting across workspace and standalone bindings\n  \
           bindings [--jobs N]  Run checks/tests for standalone C/C++, C#, Java, and WASM bindings\n  \
           help                 Show this message"
    );
}

fn run() -> Result<(), TaskError> {
    let command = parse_args(env::args().skip(1))?;
    let root = workspace_root()?;
    match command {
        TaskCommand::Verify { jobs } => run_verify(&root, jobs.as_deref()),
        TaskCommand::FmtCheck => run_fmt_check(&root),
        TaskCommand::CheckBindings { jobs } => run_bindings(&root, jobs.as_deref()),
        TaskCommand::Help => {
            print_help();
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verify_and_jobs_flag() {
        assert_eq!(
            parse_args(["verify", "--jobs", "2"]).expect("parse verify"),
            TaskCommand::Verify {
                jobs: Some(String::from("2")),
            }
        );
        assert_eq!(
            parse_args(["fmt"]).expect("parse fmt"),
            TaskCommand::FmtCheck
        );
        assert_eq!(
            parse_args(["bindings", "-j", "2"]).expect("parse bindings"),
            TaskCommand::CheckBindings {
                jobs: Some(String::from("2")),
            }
        );
        assert_eq!(
            parse_args(std::iter::empty::<&str>()).expect("empty args"),
            TaskCommand::Help
        );
    }

    #[test]
    fn rejects_unknown_commands_and_invalid_jobs() {
        assert!(parse_args(["unknown"]).is_err());
        assert!(parse_args(["verify", "--jobs"]).is_err());
        assert!(parse_args(["verify", "--jobs", "abc"]).is_err());
        assert!(parse_args(["verify", "--bogus"]).is_err());
    }

    #[test]
    fn workspace_root_contains_cargo_toml() {
        let root = workspace_root().expect("root");
        assert!(root.join("Cargo.toml").is_file());
        assert!(root.join(CSHARP_PROJECT).is_file());
    }

    #[test]
    fn csharp_check_skips_cleanly_when_dotnet_is_absent() {
        let root = workspace_root().expect("root");
        let ran = run_csharp_check_with(&root, OsStr::new("rupdf-nonexistent-dotnet-cli"))
            .expect("missing dotnet should skip cleanly");
        assert!(!ran);
    }
}
