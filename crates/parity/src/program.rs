//! Runs `RuPDF` and the reference programs: `MuPDF`, `qpdf`, `PDFium`, Poppler, and hayro.
//!
//! Programs start in the repository root and get relative paths with forward slashes. Windows and
//! the Linux system inside it (WSL) read those alike, so no path needs translating.

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Baseline `MuPDF` version enforced only when `RUPDF_REQUIRE_MUPDF_1_28_7=1` is set.
const MUPDF_VERSION: &str = "1.28.7";
const PDFIUM_SCRIPT: &str = "crates/parity/scripts/pdfium.py";
/// Exit code of a Rust program that panicked.
const PANIC_CODE: i32 = 101;
/// Exit code of `timeout` when the time ran out.
const TIMEOUT_CODE: i32 = 124;

/// Which system a program belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum System {
    /// The one this tool runs on.
    Native,
    /// Linux inside Windows, reached through `wsl.exe`.
    Wsl,
}

/// A program, and the arguments that always come first.
#[derive(Debug, Clone)]
pub(crate) struct Launcher {
    system: System,
    words: Vec<String>,
}

/// How a program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    Succeeded,
    Failed,
    /// It panicked or a signal stopped it.
    Crashed,
    TimedOut,
}

/// What a finished program left behind.
#[derive(Debug)]
pub(crate) struct Finished {
    pub(crate) ending: Ending,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
}

impl Launcher {
    fn native(program: impl Into<String>) -> Self {
        Self {
            system: System::Native,
            words: vec![program.into()],
        }
    }

    /// Runs the program in `root`, keeping its output in `stem` plus `.stdout` and `.stderr`.
    ///
    /// Output goes to files because a full pipe would block the program while we wait.
    ///
    /// # Errors
    ///
    /// Fails if the program cannot start or its output cannot be read.
    pub(crate) fn run(
        &self,
        root: &Path,
        arguments: &[String],
        stem: &Path,
        limit: Duration,
    ) -> Result<Finished, String> {
        let name = self.words.join(" ");
        let describe = |error: io::Error| format!("cannot run {name}: {error}");
        let (out_path, err_path) = (with_suffix(stem, ".stdout"), with_suffix(stem, ".stderr"));
        let mut command = match self.system {
            System::Native => Command::new(&self.words[0]),
            System::Wsl => {
                // Stopping wsl.exe can leave the Linux program running, so Linux stops it.
                let mut command = Command::new("wsl.exe");
                command
                    .args(["-e", "timeout", "-k", "1"])
                    .arg(limit.as_secs().to_string())
                    .arg(&self.words[0]);
                command
            }
        };
        let mut child = command
            .args(&self.words[1..])
            .args(arguments)
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(File::create(&out_path).map_err(describe)?)
            .stderr(File::create(&err_path).map_err(describe)?)
            .spawn()
            .map_err(describe)?;
        let grace = match self.system {
            System::Native => Duration::ZERO,
            System::Wsl => Duration::from_secs(15),
        };
        let deadline = Instant::now() + limit + grace;
        let (ending, exit_code) = loop {
            if let Some(status) = child.try_wait().map_err(describe)? {
                let code = status.code();
                let outcome = match code {
                    Some(0) => Ending::Succeeded,
                    Some(PANIC_CODE) | None => Ending::Crashed,
                    Some(TIMEOUT_CODE) if self.system == System::Wsl => Ending::TimedOut,
                    Some(value) if is_crash(value) => Ending::Crashed,
                    Some(_) => Ending::Failed,
                };
                break (outcome, code);
            }
            if Instant::now() >= deadline {
                child.kill().map_err(describe)?;
                child.wait().map_err(describe)?;
                break (Ending::TimedOut, None);
            }
            thread::sleep(Duration::from_millis(5));
        };
        Ok(Finished {
            ending,
            exit_code,
            stdout: fs::read(&out_path).map_err(describe)?,
            stderr: String::from_utf8_lossy(&fs::read(&err_path).map_err(describe)?).into_owned(),
        })
    }

    /// Runs a short command and returns its output, or an error if it failed.
    pub(crate) fn ask(&self, root: &Path, arguments: &[&str]) -> Result<String, String> {
        let folder = work_folder(root, "ask")?;
        let arguments: Vec<String> = arguments.iter().map(|word| (*word).to_owned()).collect();
        let limit = Duration::from_secs(60);
        let finished = self.run(root, &arguments, &folder.join("ask"), limit)?;
        if finished.ending == Ending::Succeeded {
            Ok(String::from_utf8_lossy(&finished.stdout).trim().to_owned())
        } else {
            Err(format!(
                "{} {}: {}",
                self.words.join(" "),
                arguments.join(" "),
                finished.stderr.trim()
            ))
        }
    }

    /// The same program started by another one, such as a measuring script.
    pub(crate) fn under(&self, wrapper: &[&str]) -> Self {
        let wrapper = wrapper.iter().map(|word| (*word).to_owned());
        Self {
            system: self.system,
            words: wrapper.chain(self.words.iter().cloned()).collect(),
        }
    }
}

/// Exit codes that mean a crash: Windows exception numbers, and signals reported by a shell.
fn is_crash(code: i32) -> bool {
    code < 0 || (129..=159).contains(&code)
}

fn with_suffix(stem: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(stem);
    name.push(suffix);
    PathBuf::from(name)
}

/// Creates and returns `target/parity/<name>`, which holds temporary files.
pub(crate) fn work_folder(root: &Path, name: &str) -> Result<PathBuf, String> {
    let folder = root.join(work_path(name));
    fs::create_dir_all(&folder)
        .map_err(|error| format!("cannot create {}: {error}", folder.display()))?;
    Ok(folder)
}

/// The same folder as [`work_folder`], relative to the root, for use in arguments.
pub(crate) fn work_path(name: &str) -> String {
    format!("target/parity/{name}")
}

/// One page to draw into a PNM file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageRequest<'a> {
    pub(crate) input: &'a str,
    /// Counted from 1.
    pub(crate) page: u32,
    pub(crate) dpi: u32,
    pub(crate) output: &'a str,
}

/// A program that can draw a page of a document.
pub(crate) trait Program: Sync {
    fn name(&self) -> &'static str;

    fn launcher(&self) -> &Launcher;

    /// Whether it reads documents other than PDF.
    fn reads_other_formats(&self) -> bool;

    /// The arguments that draw one page.
    fn draw_page(&self, request: &PageRequest<'_>) -> Vec<String>;
}

/// `rupdf` or `mutool`, which take the same commands.
#[derive(Debug, Clone)]
pub(crate) struct Tool {
    name: &'static str,
    launcher: Launcher,
    /// Arguments that make `draw` use one thread.
    single_thread: &'static [&'static str],
    version: String,
}

impl Tool {
    /// Detected single-line version banner for reporting.
    pub(crate) fn version(&self) -> &str {
        &self.version
    }
}

impl Program for Tool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn launcher(&self) -> &Launcher {
        &self.launcher
    }

    fn reads_other_formats(&self) -> bool {
        true
    }

    fn draw_page(&self, request: &PageRequest<'_>) -> Vec<String> {
        let (dpi, page) = (request.dpi.to_string(), request.page.to_string());
        ["draw", "-q", "-r", &dpi, "-F", "ppm", "-o", request.output]
            .iter()
            .chain(self.single_thread)
            .chain(&[request.input, &page])
            .map(|word| (*word).to_owned())
            .collect()
    }
}

/// Discovered `qpdf` structural validator binary and its version string.
#[derive(Debug, Clone)]
pub(crate) struct Qpdf {
    launcher: Launcher,
    version: String,
}

impl Qpdf {
    pub(crate) fn launcher(&self) -> &Launcher {
        &self.launcher
    }

    pub(crate) fn version(&self) -> &str {
        &self.version
    }
}

#[derive(Debug)]
struct Poppler {
    launcher: Launcher,
}

impl Program for Poppler {
    fn name(&self) -> &'static str {
        "Poppler"
    }

    fn launcher(&self) -> &Launcher {
        &self.launcher
    }

    fn reads_other_formats(&self) -> bool {
        false
    }

    fn draw_page(&self, request: &PageRequest<'_>) -> Vec<String> {
        let (dpi, page) = (request.dpi.to_string(), request.page.to_string());
        let mut words = vec!["-singlefile", "-r", &dpi, "-f", &page, "-l", &page];
        words.push(request.input);
        // It adds ".ppm" itself. Without an output name it writes to standard output.
        words.extend(request.output.strip_suffix(".ppm"));
        words.into_iter().map(str::to_owned).collect()
    }
}

/// A program that takes `INPUT PAGE DPI OUTPUT`: the `PDFium` script, or a hayro wrapper.
#[derive(Debug)]
struct Script {
    name: &'static str,
    launcher: Launcher,
}

impl Program for Script {
    fn name(&self) -> &'static str {
        self.name
    }

    fn launcher(&self) -> &Launcher {
        &self.launcher
    }

    fn reads_other_formats(&self) -> bool {
        false
    }

    fn draw_page(&self, request: &PageRequest<'_>) -> Vec<String> {
        vec![
            request.input.to_owned(),
            request.page.to_string(),
            request.dpi.to_string(),
            request.output.to_owned(),
        ]
    }
}

/// The system and folder where `tools/oracle/build.sh` put the reference programs.
#[derive(Debug, Clone)]
pub(crate) struct Oracle {
    system: System,
    folder: String,
}

impl Oracle {
    /// Finds the folder: `RUPDF_ORACLE`, or `rupdf-oracle` in the Linux home folder.
    ///
    /// # Errors
    ///
    /// Fails on Windows without WSL, or if there is no home folder.
    pub(crate) fn find(root: &Path) -> Result<Self, String> {
        let system = if cfg!(windows) {
            System::Wsl
        } else {
            System::Native
        };
        let folder = match env::var("RUPDF_ORACLE") {
            Ok(folder) if !folder.trim().is_empty() => folder,
            _ if system == System::Native => {
                if let Ok(home) = env::var("HOME")
                    && !home.trim().is_empty()
                {
                    format!("{home}/rupdf-oracle")
                } else {
                    let printenv = Launcher {
                        system,
                        words: vec!["printenv".to_owned()],
                    };
                    format!("{}/rupdf-oracle", printenv.ask(root, &["HOME"])?)
                }
            }
            _ => {
                let printenv = Launcher {
                    system,
                    words: vec!["printenv".to_owned()],
                };
                format!("{}/rupdf-oracle", printenv.ask(root, &["HOME"])?)
            }
        };
        Ok(Self { system, folder })
    }

    /// The path of something in the oracle's folder.
    pub(crate) fn path(&self, inside: &str) -> String {
        format!("{}/{inside}", self.folder)
    }

    /// Starts a program on the system of the reference programs.
    pub(crate) fn launcher(&self, program: impl Into<String>) -> Launcher {
        Launcher {
            system: self.system,
            words: vec![program.into()],
        }
    }

    /// Discovers `MuPDF`'s `mutool`:
    /// 1. `MUTOOL_BIN` environment variable if set,
    /// 2. `$RUPDF_ORACLE/mupdf/build/{build}/mutool` (or `~/rupdf-oracle/...`),
    /// 3. `mutool` on `PATH` (for non-coverage builds, e.g. `/usr/bin/mutool` from `mupdf-tools`).
    ///
    /// System `mutool` versions other than `1.28.7` are accepted unless
    /// `RUPDF_REQUIRE_MUPDF_1_28_7=1` is set.
    ///
    /// # Errors
    ///
    /// Explains which locations were checked or why the strict version requirement failed.
    pub(crate) fn mutool(&self, root: &Path, build: &str) -> Result<Tool, String> {
        let mut candidates = Vec::new();
        if let Ok(explicit) = env::var("MUTOOL_BIN") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                if Path::new(trimmed).is_file() {
                    candidates.push(Launcher::native(trimmed));
                } else {
                    candidates.push(self.launcher(trimmed));
                }
            }
        }
        let oracle_bin = self.path(&format!("mupdf/build/{build}/mutool"));
        candidates.push(self.launcher(oracle_bin.clone()));
        if build != "coverage" {
            if self.system == System::Wsl {
                candidates.push(Launcher::native("mutool"));
            }
            candidates.push(self.launcher("mutool"));
        }

        let folder = work_folder(root, "ask")?;
        let require_1_28_7 = env_flag("RUPDF_REQUIRE_MUPDF_1_28_7");
        let mut version_mismatch: Option<String> = None;

        for (idx, launcher) in candidates.into_iter().enumerate() {
            let stem = folder.join(format!("mutool-version-{idx}"));
            let Ok(finished) =
                launcher.run(root, &["-v".to_owned()], &stem, Duration::from_secs(30))
            else {
                continue;
            };
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&finished.stdout),
                finished.stderr
            );
            let Some(banner) = parse_mutool_banner(&combined) else {
                continue;
            };
            if require_1_28_7 && !combined.contains(MUPDF_VERSION) {
                version_mismatch = Some(banner);
                continue;
            }
            println!("detected mutool ({build}): {banner}");
            return Ok(Tool {
                name: "MuPDF",
                launcher,
                single_thread: &[],
                version: banner,
            });
        }

        if let Some(found) = version_mismatch {
            return Err(format!(
                "MuPDF {MUPDF_VERSION} is required (RUPDF_REQUIRE_MUPDF_1_28_7=1), found '{found}'"
            ));
        }
        Err(format!(
            "mutool not found (checked MUTOOL_BIN, {oracle_bin}, and PATH)"
        ))
    }

    /// The other programs that are installed; they only help to judge a difference.
    pub(crate) fn others(&self, root: &Path) -> Vec<Box<dyn Program>> {
        let mut programs: Vec<Box<dyn Program>> = Vec::new();
        let python = self.launcher("python3");
        let pdfium = Launcher {
            system: python.system,
            words: vec!["python3".to_owned(), PDFIUM_SCRIPT.to_owned()],
        };
        if python.ask(root, &[PDFIUM_SCRIPT, "--check"]).is_ok() {
            programs.push(Box::new(Script {
                name: "PDFium",
                launcher: pdfium,
            }));
        }
        let poppler = self.launcher("pdftoppm");
        if poppler.ask(root, &["-v"]).is_ok() {
            programs.push(Box::new(Poppler { launcher: poppler }));
        }
        if let Ok(program) = env::var("RUPDF_HAYRO") {
            programs.push(Box::new(Script {
                name: "hayro",
                launcher: self.launcher(program),
            }));
        }
        programs
    }

    /// `RuPDF` as seen from the system of the reference programs.
    pub(crate) fn rupdf(&self, program: impl Into<String>) -> Tool {
        rupdf(self.launcher(program), "rupdf".to_owned())
    }
}

/// Discovers `mutool` for release/CI comparisons, checking native `MUTOOL_BIN` before [`Oracle`].
pub(crate) fn find_mutool(root: &Path) -> Result<Tool, String> {
    if let Ok(explicit) = env::var("MUTOOL_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_file() {
            let folder = work_folder(root, "ask")?;
            let launcher = Launcher::native(trimmed);
            if let Ok(finished) = launcher.run(
                root,
                &["-v".to_owned()],
                &folder.join("mutool-explicit"),
                Duration::from_secs(30),
            ) {
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&finished.stdout),
                    finished.stderr
                );
                if let Some(banner) = parse_mutool_banner(&combined) {
                    if env_flag("RUPDF_REQUIRE_MUPDF_1_28_7") && !combined.contains(MUPDF_VERSION) {
                        return Err(format!(
                            "MuPDF {MUPDF_VERSION} is required (RUPDF_REQUIRE_MUPDF_1_28_7=1), found '{banner}'"
                        ));
                    }
                    println!("detected mutool: {banner}");
                    return Ok(Tool {
                        name: "MuPDF",
                        launcher,
                        single_thread: &[],
                        version: banner,
                    });
                }
            }
        }
    }
    Oracle::find(root)?.mutool(root, "release")
}

/// Discovers `qpdf` via `QPDF_BIN`, native `PATH`, or WSL.
pub(crate) fn find_qpdf(root: &Path) -> Result<Qpdf, String> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = env::var("QPDF_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            candidates.push(Launcher::native(trimmed));
        }
    }
    candidates.push(Launcher::native("qpdf"));
    if cfg!(windows)
        && let Ok(oracle) = Oracle::find(root)
    {
        candidates.push(oracle.launcher("qpdf"));
    }

    let folder = work_folder(root, "ask")?;
    for (idx, launcher) in candidates.into_iter().enumerate() {
        let stem = folder.join(format!("qpdf-version-{idx}"));
        let Ok(finished) = launcher.run(
            root,
            &["--version".to_owned()],
            &stem,
            Duration::from_secs(30),
        ) else {
            continue;
        };
        if finished.ending != Ending::Succeeded {
            continue;
        }
        let text = String::from_utf8_lossy(&finished.stdout);
        let Some(first_line) = text.lines().map(str::trim).find(|line| !line.is_empty()) else {
            continue;
        };
        if !first_line.to_ascii_lowercase().contains("qpdf") {
            continue;
        }
        let banner = first_line.to_owned();
        println!("detected qpdf: {banner}");
        return Ok(Qpdf {
            launcher,
            version: banner,
        });
    }
    Err("qpdf not found (checked QPDF_BIN and PATH)".to_owned())
}

fn env_flag(name: &str) -> bool {
    env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn parse_mutool_banner(output: &str) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    if lower.contains("failed to run command") || lower.contains("no such file") {
        return None;
    }
    if !(lower.contains("mutool") || lower.contains("mupdf")) {
        return None;
    }
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn rupdf(launcher: Launcher, version: String) -> Tool {
    Tool {
        name: "RuPDF",
        launcher,
        single_thread: &["-T", "1"],
        version,
    }
}

/// The `RuPDF` program built for this system: `RUPDF_BIN`, or the release build.
///
/// # Errors
///
/// Fails if it has not been built.
pub(crate) fn our_tool(root: &Path) -> Result<Tool, String> {
    let path = env::var_os("RUPDF_BIN").map_or_else(
        || root.join(format!("target/release/rupdf{}", env::consts::EXE_SUFFIX)),
        PathBuf::from,
    );
    if !path.is_file() {
        return Err(format!(
            "{} does not exist; build it with: cargo build --release -p rupdf-cli",
            path.display()
        ));
    }
    let launcher = Launcher::native(path.to_string_lossy());
    let version = work_folder(root, "ask")
        .and_then(|folder| {
            launcher.run(
                root,
                &["-v".to_owned()],
                &folder.join("rupdf-version"),
                Duration::from_secs(15),
            )
        })
        .ok()
        .and_then(|done| {
            String::from_utf8_lossy(&done.stdout)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "rupdf (workspace build)".to_owned());
    Ok(rupdf(launcher, version))
}

/// This tool's own `probe` command, which answers for `RuPDF`'s libraries.
///
/// # Errors
///
/// Fails if the system does not say where this program is.
pub(crate) fn our_probe() -> Result<Launcher, String> {
    let path = env::current_exe().map_err(|error| format!("cannot find this program: {error}"))?;
    let mut launcher = Launcher::native(path.to_string_lossy());
    launcher.words.push("probe".to_owned());
    Ok(launcher)
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Launcher>();
    assert_send_sync::<Ending>();
    assert_send_sync::<Finished>();
    assert_send_sync::<PageRequest<'static>>();
    assert_send_sync::<Tool>();
    assert_send_sync::<Qpdf>();
    assert_send_sync::<Oracle>();
};

#[cfg(test)]
mod tests {
    use super::*;

    fn request(output: &str) -> PageRequest<'_> {
        PageRequest {
            input: "in.pdf",
            page: 3,
            dpi: 72,
            output,
        }
    }

    #[test]
    fn rupdf_draws_with_one_thread() {
        let tool = rupdf(Launcher::native("rupdf"), "rupdf 0.1.0".to_owned());
        assert_eq!(tool.version(), "rupdf 0.1.0");
        let words = tool.draw_page(&request("out.ppm"));
        assert_eq!(
            words.join(" "),
            "draw -q -r 72 -F ppm -o out.ppm -T 1 in.pdf 3"
        );
    }

    #[test]
    fn poppler_gets_the_output_name_without_its_ending() {
        let poppler = Poppler {
            launcher: Launcher::native("pdftoppm"),
        };
        let words = poppler.draw_page(&request("out.ppm")).join(" ");
        assert_eq!(words, "-singlefile -r 72 -f 3 -l 3 in.pdf out");
        let words = poppler.draw_page(&request("/dev/null")).join(" ");
        assert_eq!(words, "-singlefile -r 72 -f 3 -l 3 in.pdf");
    }

    #[test]
    fn parses_mutool_version_banners_and_rejects_missing_binary_errors() {
        assert_eq!(
            parse_mutool_banner("mutool version 1.23.10\n"),
            Some("mutool version 1.23.10".to_owned())
        );
        assert_eq!(
            parse_mutool_banner("mutool version 1.28.7\nusage: mutool ...\n"),
            Some("mutool version 1.28.7".to_owned())
        );
        assert_eq!(
            parse_mutool_banner(
                "timeout: failed to run command 'mutool': No such file or directory\n"
            ),
            None
        );
        assert_eq!(parse_mutool_banner(""), None);
    }
}
