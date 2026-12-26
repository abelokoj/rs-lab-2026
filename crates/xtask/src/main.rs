//! Zero-dependency workspace automation runner (`cargo xtask <command>`).

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read};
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

/// Relative path to the SHA-256 external test corpus lock manifest.
const CORPUS_MANIFEST: &str = "parity/external_corpus.tsv";

/// Relative directory where external test corpus files are cached locally.
const CORPUS_CACHE_DIR: &str = "parity/files";

/// Failure returned by an `xtask` command.
#[derive(Debug)]
struct TaskError(String);

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for TaskError {}

/// Operation mode for `cargo xtask fetch-corpus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchCorpusMode {
    /// Download any missing files into `parity/files/` and verify SHA-256 digests.
    Fetch,
    /// Print manifest entries and whether each file is cached in `parity/files/`.
    List,
    /// Verify SHA-256 digests of cached files in `parity/files/`.
    Verify,
}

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
    /// Fetch, list, or verify external parity corpus files pinned in `parity/external_corpus.tsv`.
    FetchCorpus {
        /// Corpus action mode.
        mode: FetchCorpusMode,
    },
    /// Print CLI usage.
    Help,
}

/// Single row from `parity/external_corpus.tsv`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CorpusEntry {
    /// Unique stable identifier for the test document.
    id: String,
    /// Upstream corpus suite name.
    suite: String,
    /// SPDX or upstream license identifier.
    license: String,
    /// Expected lowercase 64-character hex SHA-256 digest.
    sha256: String,
    /// Canonical HTTPS download URL.
    url: String,
    /// Relative destination path inside `parity/files/`.
    rel_path: String,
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
        "fetch-corpus" => {
            let mode = parse_fetch_corpus_mode(iter)?;
            Ok(TaskCommand::FetchCorpus { mode })
        }
        "help" | "-h" | "--help" => Ok(TaskCommand::Help),
        other => Err(TaskError(format!(
            "unknown xtask command `{other}` (run `cargo xtask help`)"
        ))),
    }
}

fn parse_fetch_corpus_mode<I, S>(iter: I) -> Result<FetchCorpusMode, TaskError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut mode: Option<FetchCorpusMode> = None;
    for flag in iter {
        let next = match flag.as_ref() {
            "--list" => FetchCorpusMode::List,
            "--verify" => FetchCorpusMode::Verify,
            other => {
                return Err(TaskError(format!(
                    "unknown `fetch-corpus` flag `{other}` (expected `--list` or `--verify`)"
                )));
            }
        };
        if let Some(prev) = mode
            && prev != next
        {
            return Err(TaskError(String::from(
                "`--list` and `--verify` cannot be combined",
            )));
        }
        mode = Some(next);
    }
    Ok(mode.unwrap_or(FetchCorpusMode::Fetch))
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

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 implementation (zero external dependencies)
// ---------------------------------------------------------------------------

const SHA256_H0: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: SHA256_H0,
            buf: [0_u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        let added = u64::try_from(data.len()).unwrap_or(u64::MAX);
        self.total_bytes = self.total_bytes.saturating_add(added);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                sha256_compress(&mut self.state, &self.buf);
                self.buf_len = 0;
            }
        }

        while let Some((block, rest)) = data.split_first_chunk::<64>() {
            sha256_compress(&mut self.state, block);
            data = rest;
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            sha256_compress(&mut self.state, &self.buf);
            self.buf_len = 0;
        }

        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        sha256_compress(&mut self.state, &self.buf);

        let mut out = [0_u8; 32];
        for (dst, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *dst = word.to_be_bytes();
        }
        out
    }
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0_u32; 64];
    for (slot, chunk) in w.iter_mut().take(16).zip(block.as_chunks::<4>().0) {
        *slot = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

#[cfg(test)]
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    encode_hex_32(&hasher.finalize())
}

fn sha256_file_hex(path: &Path) -> Result<String, TaskError> {
    let mut file = File::open(path)
        .map_err(|err| TaskError(format!("failed to open `{}`: {err}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| TaskError(format!("failed to read `{}`: {err}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode_hex_32(&hasher.finalize()))
}

fn encode_hex_32(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// ---------------------------------------------------------------------------
// External corpus manifest parser and fetcher (`parity/external_corpus.tsv`)
// ---------------------------------------------------------------------------

fn parse_corpus_manifest(tsv: &str) -> Result<Vec<CorpusEntry>, TaskError> {
    let mut entries = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_paths = HashSet::new();

    for (idx, raw_line) in tsv.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = raw_line.split('\t').map(str::trim).collect();
        if entries.is_empty()
            && cols.as_slice() == ["id", "suite", "license", "sha256", "url", "rel_path"]
        {
            continue;
        }
        if cols.len() != 6 {
            return Err(TaskError(format!(
                "{CORPUS_MANIFEST}:{line_no}: expected 6 tab-separated columns, found {}",
                cols.len()
            )));
        }
        let [id, suite, license, sha256_raw, url, rel_path] =
            [cols[0], cols[1], cols[2], cols[3], cols[4], cols[5]];
        if id.is_empty() || suite.is_empty() || license.is_empty() {
            return Err(TaskError(format!(
                "{CORPUS_MANIFEST}:{line_no}: `id`, `suite`, and `license` must be non-empty"
            )));
        }
        if sha256_raw.len() != 64 || !sha256_raw.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(TaskError(format!(
                "{CORPUS_MANIFEST}:{line_no}: invalid SHA-256 hex digest `{sha256_raw}`"
            )));
        }
        if !url.starts_with("https://") {
            return Err(TaskError(format!(
                "{CORPUS_MANIFEST}:{line_no}: corpus URL must use `https://` (`{url}`)"
            )));
        }
        validate_relative_cache_path(rel_path, line_no)?;

        if !seen_ids.insert(id.to_owned()) {
            return Err(TaskError(format!(
                "{CORPUS_MANIFEST}:{line_no}: duplicate corpus id `{id}`"
            )));
        }
        if !seen_paths.insert(rel_path.to_owned()) {
            return Err(TaskError(format!(
                "{CORPUS_MANIFEST}:{line_no}: duplicate corpus rel_path `{rel_path}`"
            )));
        }

        entries.push(CorpusEntry {
            id: id.to_owned(),
            suite: suite.to_owned(),
            license: license.to_owned(),
            sha256: sha256_raw.to_ascii_lowercase(),
            url: url.to_owned(),
            rel_path: rel_path.to_owned(),
        });
    }

    Ok(entries)
}

fn validate_relative_cache_path(rel_path: &str, line_no: usize) -> Result<(), TaskError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.contains('\\')
        || rel_path.contains(':')
    {
        return Err(TaskError(format!(
            "{CORPUS_MANIFEST}:{line_no}: invalid relative cache path `{rel_path}`"
        )));
    }
    for segment in rel_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(TaskError(format!(
                "{CORPUS_MANIFEST}:{line_no}: unsafe relative cache path `{rel_path}`"
            )));
        }
    }
    Ok(())
}

fn resolve_cache_path(cache_dir: &Path, rel_path: &str) -> PathBuf {
    let mut out = cache_dir.to_path_buf();
    for segment in rel_path.split('/') {
        out.push(segment);
    }
    out
}

fn download_with_curl(url: &str, dest: &Path) -> Result<(), TaskError> {
    let curl = env::var_os("CURL").unwrap_or_else(|| "curl".into());
    let mut last_status = None;
    for attempt in 0..4_u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(1_u64 << attempt));
        }
        let status = Command::new(&curl)
            .args([
                "-fsSL",
                "--retry",
                "6",
                "--retry-delay",
                "2",
                "--retry-all-errors",
                "-o",
            ])
            .arg(dest)
            .arg(url)
            .status()
            .map_err(|err| TaskError(format!("failed to spawn curl for `{url}`: {err}")))?;
        if status.success() {
            return Ok(());
        }
        last_status = Some(status);
    }
    Err(TaskError(format!(
        "curl download failed for `{url}` with status {}",
        last_status.map_or_else(|| String::from("unknown"), |s| s.to_string())
    )))
}

fn run_fetch_corpus(root: &Path, mode: FetchCorpusMode) -> Result<(), TaskError> {
    let manifest_path = root.join(CORPUS_MANIFEST);
    let raw = fs::read_to_string(&manifest_path).map_err(|err| {
        TaskError(format!(
            "failed to read `{}`: {err}",
            manifest_path.display()
        ))
    })?;
    let entries = parse_corpus_manifest(&raw)?;
    let cache_dir = root.join(CORPUS_CACHE_DIR);

    match mode {
        FetchCorpusMode::List => {
            let mut cached_count = 0_usize;
            for entry in &entries {
                let path = resolve_cache_path(&cache_dir, &entry.rel_path);
                let state = if path.is_file() {
                    cached_count += 1;
                    "cached"
                } else {
                    "missing"
                };
                println!(
                    "[{state:7}] {:32} {:16} {:13} {}",
                    entry.id, entry.suite, entry.license, entry.rel_path
                );
            }
            println!(
                "xtask: {cached_count}/{} external corpus files cached in {CORPUS_CACHE_DIR}/",
                entries.len()
            );
            Ok(())
        }
        FetchCorpusMode::Verify => {
            for entry in &entries {
                let path = resolve_cache_path(&cache_dir, &entry.rel_path);
                if !path.is_file() {
                    return Err(TaskError(format!(
                        "missing cached corpus file `{CORPUS_CACHE_DIR}/{}` for `{}` \
                         (run `cargo xtask fetch-corpus` first)",
                        entry.rel_path, entry.id
                    )));
                }
                let actual = sha256_file_hex(&path)?;
                if actual != entry.sha256 {
                    return Err(TaskError(format!(
                        "SHA-256 mismatch for `{}` (`{CORPUS_CACHE_DIR}/{}`): \
                         expected {}, got {actual}",
                        entry.id, entry.rel_path, entry.sha256
                    )));
                }
                println!("verified {} ({})", entry.id, entry.rel_path);
            }
            println!(
                "xtask: verified {}/{} external corpus SHA-256 digests",
                entries.len(),
                entries.len()
            );
            Ok(())
        }
        FetchCorpusMode::Fetch => {
            let mut downloaded = 0_usize;
            let mut reused = 0_usize;
            for entry in &entries {
                let dest = resolve_cache_path(&cache_dir, &entry.rel_path);
                if dest.is_file() && sha256_file_hex(&dest)? == entry.sha256 {
                    reused += 1;
                    println!("cached   {} ({})", entry.id, entry.rel_path);
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        TaskError(format!(
                            "failed to create directory `{}`: {err}",
                            parent.display()
                        ))
                    })?;
                }
                let part_path = dest.with_extension("part");
                if let Err(err) = download_with_curl(&entry.url, &part_path) {
                    let _ = fs::remove_file(&part_path);
                    return Err(err);
                }
                let actual = match sha256_file_hex(&part_path) {
                    Ok(digest) => digest,
                    Err(err) => {
                        let _ = fs::remove_file(&part_path);
                        return Err(err);
                    }
                };
                if actual != entry.sha256 {
                    let _ = fs::remove_file(&part_path);
                    return Err(TaskError(format!(
                        "SHA-256 mismatch after downloading `{}` from `{}`: \
                         expected {}, got {actual}",
                        entry.id, entry.url, entry.sha256
                    )));
                }
                fs::rename(&part_path, &dest).map_err(|err| {
                    let _ = fs::remove_file(&part_path);
                    TaskError(format!(
                        "failed to move `{}` into `{}`: {err}",
                        part_path.display(),
                        dest.display()
                    ))
                })?;
                downloaded += 1;
                println!("fetched  {} ({})", entry.id, entry.rel_path);
            }
            println!(
                "xtask: corpus ready ({downloaded} fetched, {reused} cached, {} total)",
                entries.len()
            );
            Ok(())
        }
    }
}

fn print_help() {
    println!(
        "Usage: cargo xtask <command> [options]\n\n\
         Commands:\n  \
           verify [--jobs N]                 Run rustfmt check, clippy -D warnings, and workspace tests\n  \
           fmt                               Check formatting across workspace and standalone bindings\n  \
           bindings [--jobs N]               Run checks/tests for standalone C/C++, C#, Java, and WASM bindings\n  \
           fetch-corpus [--list | --verify]  Download or verify external test corpus in parity/files/\n  \
           help                              Show this message"
    );
}

fn run() -> Result<(), TaskError> {
    let command = parse_args(env::args().skip(1))?;
    let root = workspace_root()?;
    match command {
        TaskCommand::Verify { jobs } => run_verify(&root, jobs.as_deref()),
        TaskCommand::FmtCheck => run_fmt_check(&root),
        TaskCommand::CheckBindings { jobs } => run_bindings(&root, jobs.as_deref()),
        TaskCommand::FetchCorpus { mode } => run_fetch_corpus(&root, mode),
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
    fn parses_fetch_corpus_modes() {
        assert_eq!(
            parse_args(["fetch-corpus"]).expect("default fetch-corpus"),
            TaskCommand::FetchCorpus {
                mode: FetchCorpusMode::Fetch,
            }
        );
        assert_eq!(
            parse_args(["fetch-corpus", "--list"]).expect("fetch-corpus --list"),
            TaskCommand::FetchCorpus {
                mode: FetchCorpusMode::List,
            }
        );
        assert_eq!(
            parse_args(["fetch-corpus", "--verify"]).expect("fetch-corpus --verify"),
            TaskCommand::FetchCorpus {
                mode: FetchCorpusMode::Verify,
            }
        );
        assert!(parse_args(["fetch-corpus", "--list", "--verify"]).is_err());
        assert!(parse_args(["fetch-corpus", "--unknown"]).is_err());
    }

    #[test]
    fn rejects_unknown_commands_and_invalid_jobs() {
        assert!(parse_args(["unknown"]).is_err());
        assert!(parse_args(["verify", "--jobs"]).is_err());
        assert!(parse_args(["verify", "--jobs", "abc"]).is_err());
        assert!(parse_args(["verify", "--bogus"]).is_err());
    }

    #[test]
    fn sha256_matches_nist_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        // Multi-chunk streaming equivalence check (>64 bytes across uneven update boundaries).
        let mut streaming = Sha256::new();
        streaming.update(b"abcdbcdecdefdefg");
        streaming.update(b"efghfghighijhijkijkljklmklmnlmno");
        streaming.update(b"mnopnopq");
        assert_eq!(
            encode_hex_32(&streaming.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn parses_external_corpus_manifest_and_rejects_bad_rows() {
        let root = workspace_root().expect("root");
        let raw = fs::read_to_string(root.join(CORPUS_MANIFEST)).expect("read external_corpus.tsv");
        let entries = parse_corpus_manifest(&raw).expect("valid workspace manifest");
        assert!(
            entries.len() >= 8,
            "expected at least 8 starter corpus entries, found {}",
            entries.len()
        );
        assert!(entries.iter().all(|e| e.sha256.len() == 64));

        // Reject path traversal and non-HTTPS URLs.
        let bad_traversal = "doc1\tsuite\tApache-2.0\t\
            ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\t\
            https://example.com/a.pdf\t../escape.pdf\n";
        assert!(parse_corpus_manifest(bad_traversal).is_err());

        let bad_scheme = "doc1\tsuite\tApache-2.0\t\
            ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\t\
            http://example.com/a.pdf\tsuite/a.pdf\n";
        assert!(parse_corpus_manifest(bad_scheme).is_err());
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
