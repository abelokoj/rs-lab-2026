//! `rupdf` (and `mutool`-compatible) command-line interface binary.

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    rupdf_cli::run_process()
}
