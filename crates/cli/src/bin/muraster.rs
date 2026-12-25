//! Dedicated streaming/banded printer rasterizer CLI (`muraster`).

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    rupdf_cli::run_muraster_process()
}
