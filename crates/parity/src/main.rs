//! Test tool: coverage ledger, comparisons against reference programs, and benchmarks.

#![forbid(unsafe_code)]

mod bench;
mod cases;
mod ci_bench;
mod ci_report;
mod compare;
mod coverage;
mod fuzz_smoke;
mod golden;
mod known_text;
mod known_text_eval;
mod ledger;
mod make;
mod objects;
mod plant;
mod pnm;
mod probe;
mod probe_draw;
mod program;
mod review;
mod run;
mod soak;
mod tsv;

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::run::{RunOptions, VerificationMode};

const USAGE: &str = "usage:
  rupdf-parity ledger scan <include-dir>        add new MuPDF functions to parity/api.tsv
  rupdf-parity ledger check --phase N           fail if a row due by phase N is unfinished
  rupdf-parity run --phase N [--dpi N] [--paired-text]
                                                compare every case due by phase N (default 150 dpi)
  rupdf-parity coverage --phase N               measure how much of MuPDF the cases run
  rupdf-parity bench --phase N                  time RuPDF against the reference programs
  rupdf-parity review [--phase N] [--dpi N] [--paired-text]
                                                show differences that have no verdict yet
  rupdf-parity corpus make                      create the generated corpus files
  rupdf-parity ci-report [--dpi N] [--out-dir DIR]
                                                run live differential parity and qpdf validation
  rupdf-parity ci-bench [--out-dir DIR]         benchmark RuPDF against reference programs in CI
  rupdf-parity fuzz-smoke [--iterations N]      run deterministic bounded multi-parser fuzz smoke
  rupdf-parity score-known-text [--out-dir DIR] evaluate Gate 6 accuracy across 200 known-text docs
  rupdf-parity soak [--count N] [--out-dir DIR] run stratified multi-format stability soak suite
  rupdf-parity generate-known-text [--out DIR]  emit the 200 known-text Typst sources + ground truth
  rupdf-parity probe <file>                     answer the questions in a probe file
  rupdf-parity probe draw [--format FMT] [--dpi N] <file> <output>
                                                draw a probe shape script to PAM/PNM/PNG/text/trace";

/// The last phase of the plan, used when `review` gets no phase.
const LAST_PHASE: u8 = 15;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("rupdf-parity: {message}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["ledger", "scan", include] => ledger::scan(&find_root()?, Path::new(include)),
        ["ledger", "check", rest @ ..] => ledger::check_file(&find_root()?, phase(rest)?),
        ["run", rest @ ..] => {
            let (phase, options) = parse_run_args(rest, PhaseArg::Required)?;
            run::run(find_root()?, phase, options)
        }
        ["coverage", rest @ ..] => coverage::coverage(&find_root()?, phase(rest)?),
        ["bench", rest @ ..] => bench::bench(&find_root()?, phase(rest)?),
        ["review", rest @ ..] => {
            let (phase, options) = parse_run_args(rest, PhaseArg::Optional)?;
            review::review(find_root()?, phase, options)
        }
        ["corpus", "make"] => make::make(&find_root()?),
        ["ci-report", rest @ ..] => ci_report::run(&find_root()?, rest),
        ["ci-bench", rest @ ..] => ci_bench::run(&find_root()?, rest),
        ["fuzz-smoke", rest @ ..] => fuzz_smoke::run(&find_root()?, rest),
        ["score-known-text", rest @ ..] => known_text_eval::score_command(&find_root()?, rest),
        ["soak", rest @ ..] => soak::run(&find_root()?, rest),
        ["generate-known-text", rest @ ..] => known_text::generate_command(&find_root()?, rest),
        ["probe", rest @ ..] => probe::probe(rest),
        _ => Err(USAGE.to_owned()),
    }
}

fn phase(words: &[&str]) -> Result<u8, String> {
    match words {
        ["--phase", number] => number
            .parse()
            .map_err(|_| format!("'{number}' is not a phase number")),
        _ => Err("expected --phase N".to_owned()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhaseArg {
    Required,
    Optional,
}

fn parse_run_args(words: &[&str], requirement: PhaseArg) -> Result<(u8, RunOptions), String> {
    let mut selected_phase: Option<u8> = None;
    let mut options = RunOptions::from_env()?;
    let mut index = 0;
    while let Some(&word) = words.get(index) {
        match word {
            "--phase" => {
                let number = words
                    .get(index + 1)
                    .ok_or_else(|| "expected a phase number after --phase".to_owned())?;
                selected_phase = Some(
                    number
                        .parse()
                        .map_err(|_| format!("'{number}' is not a phase number"))?,
                );
                index += 2;
            }
            "--dpi" => {
                let value = words
                    .get(index + 1)
                    .ok_or_else(|| "expected a resolution after --dpi".to_owned())?;
                options.dpi = run::parse_dpi(value)?;
                index += 2;
            }
            "--paired-text" => {
                options.verification = VerificationMode::PairedTextAndRaster;
                index += 1;
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    let resolved_phase = match (selected_phase, requirement) {
        (Some(value), _) => value,
        (None, PhaseArg::Optional) => LAST_PHASE,
        (None, PhaseArg::Required) => return Err("expected --phase N".to_owned()),
    };
    Ok((resolved_phase, options))
}

/// Finds the repository root: the nearest folder upward that holds `parity/api.tsv`.
fn find_root() -> Result<PathBuf, String> {
    let start = env::current_dir().map_err(|error| format!("no current folder: {error}"))?;
    start
        .ancestors()
        .find(|folder| folder.join("parity/api.tsv").is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| "run this inside the RuPDF repository".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_run_and_review_flags() {
        let (p, opts) = parse_run_args(
            &["--phase", "5", "--dpi", "200", "--paired-text"],
            PhaseArg::Required,
        )
        .expect("valid run args");
        assert_eq!(p, 5);
        assert_eq!(opts.dpi, 200);
        assert_eq!(opts.verification, VerificationMode::PairedTextAndRaster);

        let (default_phase, _) =
            parse_run_args(&[], PhaseArg::Optional).expect("optional review phase");
        assert_eq!(default_phase, LAST_PHASE);
        assert!(parse_run_args(&[], PhaseArg::Required).is_err());
        assert!(parse_run_args(&["--dpi", "0", "--phase", "5"], PhaseArg::Required).is_err());
    }
}
