//! Measures time and peak memory from outside the programs, and checks the targets.
//!
//! All programs run on the system of the reference programs. On Windows that is WSL, so `RuPDF`
//! needs a Linux build there; comparing a Windows program with a Linux one would mean nothing.

use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::cases;
use crate::program::{self, Ending, Launcher, Oracle, PageRequest, Program};
use crate::tsv;

const RUNS: usize = 10;
const RUN_LIMIT: Duration = Duration::from_secs(300);
const MEASURE_SCRIPT: &str = "crates/parity/scripts/measure.sh";
/// Drawing goes nowhere, so the speed of the disk does not count.
const NOWHERE: &str = "/dev/null";

/// Targets from section 3 of the plan, as shares of what `MuPDF` needs.
const MEDIAN_TIME: f64 = 0.8;
const WORST_TIME: f64 = 2.0;
const MEDIAN_MEMORY: f64 = 1.0;
const FIRST_PAGE_TIME: f64 = 1.0;
/// How much faster `TARGET_CORES` threads must be than one.
const SPEEDUP: f64 = 5.0;
const TARGET_CORES: usize = 8;

/// What a row of `parity/bench.tsv` measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// One page, against the other programs.
    Page,
    /// The first page of a long file, against the other programs.
    Open,
    /// The whole file with 8 threads, against `RuPDF` with one.
    Threads,
}

#[derive(Debug)]
struct Row {
    id: String,
    kind: Kind,
    file: String,
    page: u32,
    dpi: u32,
}

/// The middle values of several runs.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Medians {
    milliseconds: f64,
    megabytes: f64,
}

fn read(root: &Path, phase: u8) -> Result<Vec<Row>, String> {
    let columns = ["id", "phase", "kind", "file", "page", "dpi"];
    let mut rows = Vec::new();
    for [id, row_phase, kind, file, page, dpi] in
        tsv::read(&root.join("parity/bench.tsv"), columns)?
    {
        let number = |text: &str| {
            text.parse::<u32>()
                .map_err(|_| format!("bench '{id}': '{text}' is not a number"))
        };
        let kind = match kind.as_str() {
            "page" => Kind::Page,
            "open" => Kind::Open,
            "threads" => Kind::Threads,
            _ => return Err(format!("bench '{id}': unknown kind '{kind}'")),
        };
        let (row_phase, page, dpi) = (number(&row_phase)?, number(&page)?, number(&dpi)?);
        if row_phase <= u32::from(phase) {
            rows.push(Row {
                id,
                kind,
                file,
                page,
                dpi,
            });
        }
    }
    Ok(rows)
}

/// Measures every row due by `phase`.
///
/// # Errors
///
/// Fails if a program cannot be measured or `RuPDF` misses a target.
pub(crate) fn bench(root: &Path, phase: u8) -> Result<(), String> {
    let rows = read(root, phase)?;
    if rows.is_empty() {
        println!("nothing to time before phase {phase} ends");
        return Ok(());
    }
    cases::prepare(root, rows.iter().map(|row| row.file.as_str()))?;
    let oracle = Oracle::find(root)?;
    let mupdf = oracle.mutool(root, "release")?;
    let folder = oracle.path("bench");
    oracle.launcher("mkdir").ask(root, &["-p", &folder])?;
    // Files on the Windows disk are slow to reach from Linux, which would hide the difference.
    let rupdf = format!("{folder}/rupdf");
    copy(root, &oracle, &our_binary(root)?, &rupdf)?;
    let rupdf = oracle.rupdf(rupdf);
    let others = oracle.others(root);

    let mut targets = Targets::default();
    for row in &rows {
        let input = format!("{folder}/{}", row.file.replace('/', "-"));
        copy(
            root,
            &oracle,
            &format!("{}/{}", cases::FILES, row.file),
            &input,
        )?;
        println!(
            "{} ({}, page {}, {} dpi)",
            row.id, row.file, row.page, row.dpi
        );
        if row.kind == Kind::Threads {
            targets
                .speedups
                .extend(speedup(root, &rupdf, &input, row.dpi)?);
            continue;
        }
        let request = PageRequest {
            input: &input,
            page: row.page,
            dpi: row.dpi,
            output: NOWHERE,
        };
        let ours = measure_page(root, &rupdf, &request)?;
        let theirs = measure_page(root, &mupdf, &request)?;
        for other in &others {
            // These only add context, so one that cannot read the file does not matter.
            let reads = other.reads_other_formats() || row.file.ends_with(".pdf");
            if reads && let Err(error) = measure_page(root, other.as_ref(), &request) {
                println!("  {error}");
            }
        }
        let ratio = ours.milliseconds / theirs.milliseconds;
        if row.kind == Kind::Open {
            targets.first_pages.push((ratio, row.id.clone()));
        } else {
            targets.pages.push((ratio, row.id.clone()));
            targets.our_memory.push(ours.megabytes);
            targets.their_memory.push(theirs.megabytes);
        }
    }
    targets.report()
}

/// The `RuPDF` program that runs beside the reference programs.
fn our_binary(root: &Path) -> Result<String, String> {
    if let Ok(path) = std::env::var("RUPDF_BENCH_BIN") {
        return Ok(path);
    }
    let (path, build) = if cfg!(windows) {
        (
            "target/wsl/release/rupdf",
            "inside WSL: cargo build --release -p rupdf-cli --target-dir target/wsl",
        )
    } else {
        ("target/release/rupdf", "cargo build --release -p rupdf-cli")
    };
    if root.join(path).is_file() {
        Ok(path.to_owned())
    } else {
        Err(format!("{path} does not exist; build it with: {build}"))
    }
}

fn copy(root: &Path, oracle: &Oracle, from: &str, to: &str) -> Result<(), String> {
    oracle.launcher("cp").ask(root, &[from, to]).map(drop)
}

fn measure_page(
    root: &Path,
    program: &dyn Program,
    request: &PageRequest<'_>,
) -> Result<Medians, String> {
    let arguments = program.draw_page(request);
    measure(root, program.name(), program.launcher(), &arguments)
}

/// Runs a program several times and prints the medians.
fn measure(
    root: &Path,
    name: &str,
    launcher: &Launcher,
    arguments: &[String],
) -> Result<Medians, String> {
    let folder = program::work_folder(root, "bench")?;
    let report = format!("{}/report", program::work_path("bench"));
    let measured = launcher.under(&["bash", MEASURE_SCRIPT, &report]);
    let mut times = Vec::with_capacity(RUNS);
    let mut memory = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let finished = measured.run(root, arguments, &folder.join("run"), RUN_LIMIT)?;
        if finished.ending != Ending::Succeeded {
            return Err(format!("{name} failed: {}", finished.stderr.trim()));
        }
        let text = fs::read_to_string(root.join(&report))
            .map_err(|error| format!("cannot read {report}: {error}"))?;
        let (microseconds, kilobytes) = parse_report(&text)?;
        times.push(microseconds / 1000.0);
        memory.push(kilobytes / 1024.0);
    }
    let medians = Medians {
        milliseconds: median(&mut times),
        megabytes: median(&mut memory),
    };
    println!(
        "  {name:8} {:9.1} ms {:8.1} MB",
        medians.milliseconds, medians.megabytes
    );
    Ok(medians)
}

fn parse_report(text: &str) -> Result<(f64, f64), String> {
    let parsed: Option<(f64, f64)> = text
        .split_once(' ')
        .and_then(|(time, memory)| Some((time.parse().ok()?, memory.trim().parse().ok()?)));
    match parsed {
        Some((time, memory)) if time > 0.0 && memory > 0.0 => Ok((time, memory)),
        _ => Err(format!("{MEASURE_SCRIPT} reported '{}'", text.trim())),
    }
}

/// How many times faster 8 threads draw a whole file. `None` if there are too few cores.
fn speedup(root: &Path, rupdf: &dyn Program, input: &str, dpi: u32) -> Result<Option<f64>, String> {
    let cores = thread::available_parallelism().map_or(1, usize::from);
    if cores < TARGET_CORES {
        println!("  skipped: it needs {TARGET_CORES} cores, and there are {cores}");
        return Ok(None);
    }
    let time = |threads: usize| {
        let (dpi, threads) = (dpi.to_string(), threads.to_string());
        let arguments = [
            "draw", "-q", "-r", &dpi, "-B", "256", "-T", &threads, "-F", "ppm", "-o", NOWHERE,
            input,
        ]
        .map(str::to_owned);
        measure(
            root,
            &format!("{threads} thr."),
            rupdf.launcher(),
            &arguments,
        )
    };
    let ratio = time(1)?.milliseconds / time(TARGET_CORES)?.milliseconds;
    println!("  {ratio:.2} times faster");
    Ok(Some(ratio))
}

/// The middle value, or the mean of the two in the middle. Not a number if there are none.
fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    match (values.get(middle.wrapping_sub(1)), values.get(middle)) {
        (Some(low), Some(high)) if values.len() % 2 == 0 => f64::midpoint(*low, *high),
        (_, Some(high)) => *high,
        _ => f64::NAN,
    }
}

/// The measurements that the targets are about. Times are shares of `MuPDF`'s.
#[derive(Debug, Default)]
struct Targets {
    pages: Vec<(f64, String)>,
    our_memory: Vec<f64>,
    their_memory: Vec<f64>,
    first_pages: Vec<(f64, String)>,
    speedups: Vec<f64>,
}

impl Targets {
    fn report(mut self) -> Result<(), String> {
        let mut missed = 0_usize;
        let mut check = |what: String, is_met: bool| {
            println!("{} {what}", if is_met { "met:   " } else { "MISSED:" });
            missed += usize::from(!is_met);
        };
        if let Some((worst, id)) = self.pages.iter().max_by(|a, b| a.0.total_cmp(&b.0)) {
            check(
                format!("worst page {id}: {worst:.2} of MuPDF's time, at most {WORST_TIME}"),
                *worst <= WORST_TIME,
            );
            let mut ratios: Vec<f64> = self.pages.iter().map(|(ratio, _)| *ratio).collect();
            let time = median(&mut ratios);
            check(
                format!("median page: {time:.2} of MuPDF's time, at most {MEDIAN_TIME}"),
                time <= MEDIAN_TIME,
            );
            let memory = median(&mut self.our_memory) / median(&mut self.their_memory);
            check(
                format!("median memory: {memory:.2} of MuPDF's, at most {MEDIAN_MEMORY}"),
                memory <= MEDIAN_MEMORY,
            );
        }
        for (ratio, id) in &self.first_pages {
            check(
                format!(
                    "first page of {id}: {ratio:.2} of MuPDF's time, at most {FIRST_PAGE_TIME}"
                ),
                *ratio <= FIRST_PAGE_TIME,
            );
        }
        for ratio in &self.speedups {
            check(
                format!("{TARGET_CORES} threads: {ratio:.2} times faster, at least {SPEEDUP}"),
                *ratio >= SPEEDUP,
            );
        }
        if missed == 0 {
            Ok(())
        } else {
            Err(format!("{missed} targets missed"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn medians_and_reports() {
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&mut [4.0, 1.0, 2.0, 3.0]), 2.5);
        assert!(median(&mut []).is_nan());
        assert_eq!(parse_report("1500 2048\n"), Ok((1500.0, 2048.0)));
        assert!(parse_report("1500 \n").is_err());
        assert!(parse_report("0 0").is_err());
    }

    #[test]
    fn a_slow_page_misses_a_target() {
        let targets = |ratio| Targets {
            pages: vec![
                (0.5, "a".to_owned()),
                (0.6, "b".to_owned()),
                (ratio, "c".to_owned()),
            ],
            our_memory: vec![1.0; 3],
            their_memory: vec![2.0; 3],
            ..Targets::default()
        };
        assert!(targets(0.7).report().is_ok());
        assert!(targets(2.5).report().is_err());
    }

    #[test]
    fn the_table_in_the_repository_is_well_formed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert!(!read(&root, u8::MAX).unwrap().is_empty());
    }
}
