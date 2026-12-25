//! Measures how much of `MuPDF` the cases run, so a missing feature cannot hide.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::cases::{self, Case};
use crate::program::{self, Ending, Launcher, Oracle, Program};
use crate::run::in_parallel;
use crate::tsv;

/// Share of each file that the cases must run, in percent.
const TARGET: f64 = 90.0;
const CASE_LIMIT: Duration = Duration::from_secs(600);
const REPORT_LIMIT: Duration = Duration::from_secs(1800);

/// Runs the cases due by `phase` on `MuPDF`'s coverage build and checks the phase's own files.
pub(crate) fn coverage(root: &Path, phase: u8) -> Result<(), String> {
    let files: Vec<String> = tsv::read(&root.join("parity/coverage.tsv"), ["phase", "file"])?
        .into_iter()
        .filter(|[file_phase, _]| file_phase.parse::<u8>() == Ok(phase))
        .map(|[_, file]| file)
        .collect();
    if files.is_empty() {
        return Err(format!(
            "parity/coverage.tsv lists no file for phase {phase}"
        ));
    }
    let cases = cases::read_cases(root, phase)?;
    cases::prepare(root, cases.iter().flat_map(Case::files))?;

    let oracle = Oracle::find(root)?;
    let mutool = oracle.mutool(root, "coverage")?;
    let probe = oracle.launcher(oracle.path("probe-coverage"));
    for built in ["mupdf/build/coverage", "."] {
        // Counts add up from run to run, so start from nothing.
        let folder = oracle.path(built);
        let depth = if built == "." { "1" } else { "20" };
        oracle.launcher("find").ask(
            root,
            &[&folder, "-maxdepth", depth, "-name", "*.gcda", "-delete"],
        )?;
    }
    println!("running {} cases on the coverage build", cases.len());
    let problems: Vec<String> = in_parallel(&cases, |case| {
        run_case(root, case, mutool.launcher(), &probe)
            .err()
            .map(|error| format!("{}: {error}", case.id))
    })
    .into_iter()
    .flatten()
    .collect();
    for problem in &problems {
        println!("{problem}");
    }

    let counts = read_counts(&report(root, &oracle)?)?;
    let mut below = 0_usize;
    for file in &files {
        let (run, all) = counts.get(file).copied().unwrap_or((0, 0));
        let percent = if all == 0 {
            0.0
        } else {
            100.0 * run as f64 / all as f64
        };
        let mark = if percent >= TARGET {
            "    "
        } else {
            below += 1;
            "LOW "
        };
        println!("{mark}{percent:5.1}%  {run:6} of {all:6} lines  {file}");
    }
    if below + problems.len() == 0 {
        Ok(())
    } else {
        Err(format!(
            "{below} of {} files are below {TARGET}%, and {} cases did not finish",
            files.len(),
            problems.len()
        ))
    }
}

/// Runs one case for its counts only; it may fail, but it must end by itself to record them.
fn run_case(root: &Path, case: &Case, mutool: &Launcher, probe: &Launcher) -> Result<(), String> {
    let folder = program::work_folder(root, &case.id)?;
    let output = format!("{}/coverage.out", program::work_path(&case.id));
    let arguments = case.arguments(&output);
    let (launcher, arguments) = match arguments.split_first() {
        Some((first, rest)) if first == "probe" => (probe, rest),
        _ => (mutool, arguments.as_slice()),
    };
    let finished = launcher.run(root, arguments, &folder.join("coverage"), CASE_LIMIT)?;
    match finished.ending {
        Ending::Succeeded | Ending::Failed => Ok(()),
        Ending::Crashed => Err("MuPDF crashed, so its counts are lost".to_owned()),
        Ending::TimedOut => Err(format!("MuPDF needs over {CASE_LIMIT:?}")),
    }
}

/// Collects the counts with gcovr and returns its JSON report.
fn report(root: &Path, oracle: &Oracle) -> Result<Vec<u8>, String> {
    let folder = program::work_folder(root, "coverage")?;
    let output = format!("{}/report.json", program::work_path("coverage"));
    let arguments = [
        "--json",
        "--output",
        &output,
        "--root",
        &oracle.path("mupdf"),
        &oracle.path("mupdf/build/coverage"),
    ]
    .map(str::to_owned);
    let stem = folder.join("gcovr");
    let finished = oracle
        .launcher("gcovr")
        .run(root, &arguments, &stem, REPORT_LIMIT)?;
    if finished.ending != Ending::Succeeded {
        return Err(format!("gcovr failed: {}", finished.stderr.trim()));
    }
    fs::read(root.join(&output)).map_err(|error| format!("cannot read {output}: {error}"))
}

/// Returns the lines run and all lines, by file.
fn read_counts(report: &[u8]) -> Result<BTreeMap<String, (usize, usize)>, String> {
    let report: Value =
        serde_json::from_slice(report).map_err(|error| format!("gcovr report: {error}"))?;
    let files = report
        .get("files")
        .and_then(Value::as_array)
        .ok_or("gcovr report: no list of files")?;
    let mut counts = BTreeMap::new();
    for file in files {
        let name = file
            .get("file")
            .and_then(Value::as_str)
            .ok_or("gcovr report: a file has no name")?;
        // A line can be listed once for each function that shares it.
        let mut lines: BTreeMap<u64, bool> = BTreeMap::new();
        for line in file
            .get("lines")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let excluded = ["gcovr/noncode", "gcovr/excluded"]
                .iter()
                .any(|key| line.get(key).and_then(Value::as_bool) == Some(true));
            let number = line.get("line_number").and_then(Value::as_u64);
            if let (false, Some(number)) = (excluded, number) {
                let ran = line
                    .get("count")
                    .and_then(Value::as_u64)
                    .is_some_and(|count| count > 0);
                *lines.entry(number).or_default() |= ran;
            }
        }
        let run = lines.values().filter(|ran| **ran).count();
        counts.insert(name.to_owned(), (run, lines.len()));
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_each_line_once() {
        let report = br#"{"gcovr/format_version": "0.6", "files": [{"file": "source/fitz/a.c", "lines": [
            {"line_number": 1, "count": 0}, {"line_number": 1, "count": 3},
            {"line_number": 2, "count": 0}, {"line_number": 3, "count": 9, "gcovr/noncode": true}]}]}"#;
        let counts = read_counts(report).unwrap();
        assert_eq!(counts.get("source/fitz/a.c"), Some(&(1, 2)));
        assert!(read_counts(b"{}").is_err());
    }
}
