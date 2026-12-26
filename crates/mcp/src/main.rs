//! Binary entry point for `rupdf-mcp` (`E-32`), serving `MCP` `JSON-RPC` 2.0 over stdio.

#![forbid(unsafe_code)]

use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use rupdf_mcp::{AllowedRoot, McpConfig, McpServer};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut root_paths: Vec<PathBuf> = Vec::new();
    let mut max_render_dpi = 300.0_f32;
    let mut max_pages_per_call = 200_usize;

    let mut idx = 0_usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: rupdf-mcp [--root <dir>]... [--max-dpi <dpi>] [--max-pages <N>]\n\
                     \n\
                     Runs the RuPDF Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.\n\
                     When no --root is passed, RUPDF_MCP_ROOTS or the current directory is used."
                );
                return ExitCode::SUCCESS;
            }
            "-v" | "--version" => {
                println!("rupdf-mcp {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--root" => {
                let Some(dir) = args.get(idx + 1) else {
                    eprintln!("error: --root requires a directory path");
                    return ExitCode::from(2);
                };
                root_paths.push(PathBuf::from(dir));
                idx += 2;
            }
            "--max-dpi" => {
                let Some(raw) = args.get(idx + 1) else {
                    eprintln!("error: --max-dpi requires a numeric value");
                    return ExitCode::from(2);
                };
                match raw.parse::<f32>() {
                    Ok(v) if v.is_finite() && v >= 18.0 => max_render_dpi = v,
                    _ => {
                        eprintln!("error: invalid --max-dpi value {raw:?}");
                        return ExitCode::from(2);
                    }
                }
                idx += 2;
            }
            "--max-pages" => {
                let Some(raw) = args.get(idx + 1) else {
                    eprintln!("error: --max-pages requires a positive integer");
                    return ExitCode::from(2);
                };
                match raw.parse::<usize>() {
                    Ok(v) if v > 0 => max_pages_per_call = v,
                    _ => {
                        eprintln!("error: invalid --max-pages value {raw:?}");
                        return ExitCode::from(2);
                    }
                }
                idx += 2;
            }
            other => {
                eprintln!("error: unknown argument {other:?}");
                return ExitCode::from(2);
            }
        }
    }

    if root_paths.is_empty()
        && let Some(env_roots) = env::var_os("RUPDF_MCP_ROOTS")
    {
        for p in env::split_paths(&env_roots) {
            if !p.as_os_str().is_empty() {
                root_paths.push(p);
            }
        }
    }

    if root_paths.is_empty() {
        match env::current_dir() {
            Ok(cwd) => root_paths.push(cwd),
            Err(err) => {
                eprintln!("error: cannot determine working directory: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let mut allowed_roots = Vec::with_capacity(root_paths.len());
    for root in &root_paths {
        match AllowedRoot::new(root) {
            Ok(allowed) => allowed_roots.push(allowed),
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(2);
            }
        }
    }

    let mut config = McpConfig::default();
    config.allowed_roots = allowed_roots;
    config.max_render_dpi = max_render_dpi;
    config.max_pages_per_call = max_pages_per_call;

    let mut server = McpServer::new(config);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out_lock = stdout.lock();

    if let Err(err) = server.run_stdio(stdin.lock(), &mut out_lock) {
        eprintln!("error: stdio server failed: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
