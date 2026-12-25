//! `rupdf-viewer` desktop binary entry point.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use rupdf_viewer::{ViewerConfig, run_desktop, usage_text};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = match ViewerConfig::parse_args(&args) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("rupdf-viewer: {err}\n");
            eprintln!("{}", usage_text());
            return ExitCode::from(2);
        }
    };

    if config.show_help {
        println!("{}", usage_text());
        return ExitCode::SUCCESS;
    }
    if config.show_version {
        println!("rupdf-viewer {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    if let Err(err) = run_desktop(config) {
        eprintln!("rupdf-viewer: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
