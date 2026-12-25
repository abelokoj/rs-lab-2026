//! `rupdf sign` -- list, verify, clear, and apply PDF digital signatures (SHA-256 default,
//! CMS and `PAdES` B-B/B-T/B-LT/B-LTA, visible appearance).

use std::fs::{self, OpenOptions as FsOpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rupdf_core::Rect;
use rupdf_pdf::protect::{
    ByteRangeCoverage, Certificate, CertificateChain, Certification, ExternalError, KeySigner,
    SignOptions, SignatureCheck, SignatureLevel, SignatureReport, TimestampSource, VerifyOptions,
    VisibleAppearance, clear_signature, sign_document, verify,
};
use rupdf_pdf::syntax::write::{WriteMode, WriteOptions, save};
use rupdf_pdf::syntax::{File, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::RunIo;

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

const SIGN_SHORT: &str = "vlcs:p:P:o:";
const SIGN_LONG: &[LongFlag] = &[
    LongFlag::value("level"),
    LongFlag::value("field"),
    LongFlag::value("reason"),
    LongFlag::value("location"),
    LongFlag::value("contact"),
    LongFlag::value("visible"),
    LongFlag::value("tsa"),
    LongFlag::value("tsa-file"),
    LongFlag::value("ca"),
    LongFlag::value("certify"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs the `sign` command.
///
/// Returns exit code `3` ([`CliError::CheckFailed`]) when `-v` verification finds any invalid
/// digest, invalid cryptographic signature, incomplete byte range, or unauthorized post-signing
/// modification.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, key errors, I/O errors, or verification failures.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: SIGN_SHORT,
        long: SIGN_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let field_args = &parsed.positionals()[1..];
    let doc_password = parsed.value('P').map(str::to_owned);

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: doc_password.clone(),
            ..OpenOptions::default()
        },
    )?;

    if let Some(pfx_path) = parsed.value('s') {
        return run_sign(
            &file,
            input_path,
            pfx_path,
            &parsed,
            doc_password,
            json_mode,
            io,
        );
    }
    if parsed.has('c') {
        return run_clear(&file, input_path, field_args, &parsed, json_mode, io);
    }

    // Default to verify (-v) or list (-l).
    let list_only = parsed.has('l') && !parsed.has('v');
    let mut verify_opts = VerifyOptions::default();
    verify_opts.password = doc_password;
    for ca_path in parsed.long_values("ca") {
        let ca_bytes = fs::read(ca_path)
            .map_err(|err| CliError::runtime(format!("cannot read CA file {ca_path:?}: {err}")))?;
        let certs = Certificate::all_from_pem(&ca_bytes);
        if certs.is_empty() {
            verify_opts.roots.push(Certificate::from_bytes(&ca_bytes)?);
        } else {
            verify_opts.roots.extend(certs);
        }
    }

    let reports = verify(&file, &verify_opts)?;
    let filtered: Vec<&SignatureReport> = if field_args.is_empty() {
        reports.iter().collect()
    } else {
        reports
            .iter()
            .filter(|r| field_args.iter().any(|f| f == &r.field_name))
            .collect()
    };

    let mut all_valid = true;
    let mut json_sigs: Vec<Value> = Vec::with_capacity(filtered.len());

    for report in &filtered {
        let coverage_ok = matches!(
            report.coverage,
            ByteRangeCoverage::WholeFile | ByteRangeCoverage::SignedRevision { .. }
        );
        let crypto_intact = report.digest_matches
            && report.signature_check == SignatureCheck::Valid
            && coverage_ok
            && (!report.later_changes.has_changes || report.later_changes.allowed_by_locks);

        let chain_eval = evaluate_chain(report.chain.as_ref());
        let sig_ok = crypto_intact && chain_eval.trusted && chain_eval.clean;
        let status_label = if sig_ok {
            "VALID"
        } else if crypto_intact && chain_eval.clean && !chain_eval.trusted {
            "UNTRUSTED"
        } else {
            "INVALID"
        };
        if !sig_ok {
            all_valid = false;
        }

        if !json_mode {
            if list_only {
                writeln!(
                    io.stdout,
                    "{}: {} ({})",
                    report.field_name,
                    report.signer_name.as_deref().unwrap_or("unknown"),
                    report.subfilter
                )?;
            } else {
                writeln!(io.stdout, "Signature: {}", report.field_name)?;
                writeln!(
                    io.stdout,
                    "  Signer:    {}",
                    report.signer_name.as_deref().unwrap_or("unknown")
                )?;
                writeln!(io.stdout, "  SubFilter: {}", report.subfilter)?;
                writeln!(
                    io.stdout,
                    "  Digest:    {:?} (matches={})",
                    report.digest_algorithm, report.digest_matches
                )?;
                writeln!(io.stdout, "  Crypto:    {:?}", report.signature_check)?;
                writeln!(io.stdout, "  Coverage:  {:?}", report.coverage)?;
                writeln!(io.stdout, "  Chain:     {}", chain_eval.summary)?;
                for problem in &chain_eval.problems {
                    writeln!(io.stdout, "  Problem:   {problem}")?;
                }
                if report.later_changes.has_changes {
                    writeln!(
                        io.stdout,
                        "  Changes:   {} change(s), allowed_by_locks={}",
                        report.later_changes.changes.len(),
                        report.later_changes.allowed_by_locks
                    )?;
                }
                for warn in &report.warnings {
                    writeln!(io.stdout, "  Warning:   {warn}")?;
                }
                writeln!(io.stdout, "  Status:    {status_label}")?;
            }
        }

        json_sigs.push(json!({
            "field_name": report.field_name,
            "signer_name": report.signer_name,
            "subfilter": report.subfilter,
            "is_document_timestamp": report.is_document_timestamp,
            "reason": report.reason,
            "location": report.location,
            "digest_algorithm": report.digest_algorithm.map(|d| d.pdf_name()),
            "digest_matches": report.digest_matches,
            "signature_check": format!("{:?}", report.signature_check),
            "coverage": format!("{:?}", report.coverage),
            "has_later_changes": report.later_changes.has_changes,
            "later_changes_allowed": report.later_changes.allowed_by_locks,
            "chain": chain_eval.json,
            "status": status_label,
            "valid": sig_ok,
            "warnings": report.warnings,
        }));
    }

    if !json_mode && filtered.is_empty() {
        writeln!(io.stdout, "No digital signatures found.")?;
    }

    if json_mode {
        io.write_json(&json!({
            "command": "sign",
            "mode": if list_only { "list" } else { "verify" },
            "input": input_path,
            "signature_count": filtered.len(),
            "all_valid": all_valid,
            "signatures": json_sigs,
        }))?;
    }

    if !list_only && !all_valid {
        return Err(CliError::check_failed(
            "one or more digital signatures failed verification",
        ));
    }
    Ok(())
}

fn run_clear(
    file: &File,
    input_path: &str,
    field_args: &[String],
    parsed: &ParsedArgs,
    json_mode: bool,
    io: &mut RunIo<'_>,
) -> CliResult<()> {
    let output_path = parsed.value('o').unwrap_or(input_path);
    let targets: Vec<String> = if field_args.is_empty() {
        verify(file, &VerifyOptions::default())?
            .into_iter()
            .map(|r| r.field_name)
            .collect()
    } else {
        field_args.to_vec()
    };

    let mut current = file.clone();
    for field_name in &targets {
        current = clear_signature(&current, field_name)?;
    }

    save(
        &current,
        output_path,
        &WriteOptions {
            mode: WriteMode::Rewrite,
            ..WriteOptions::default()
        },
    )?;

    if json_mode {
        io.write_json(&json!({
            "command": "sign",
            "mode": "clear",
            "input": input_path,
            "output": output_path,
            "cleared_fields": targets,
        }))?;
    }
    Ok(())
}

fn run_sign(
    file: &File,
    input_path: &str,
    pfx_path: &str,
    parsed: &ParsedArgs,
    doc_password: Option<String>,
    json_mode: bool,
    io: &mut RunIo<'_>,
) -> CliResult<()> {
    let pfx_bytes = fs::read(pfx_path)
        .map_err(|err| CliError::runtime(format!("cannot read certificate {pfx_path:?}: {err}")))?;
    let key_pw = parsed.value('p').unwrap_or("");
    let signer = KeySigner::from_pkcs12(&pfx_bytes, key_pw)?;

    let level = match parsed.long_value("level") {
        None => SignatureLevel::PadesBB,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "cms" => SignatureLevel::Cms,
            "b-b" | "bb" | "pades-b-b" => SignatureLevel::PadesBB,
            "b-t" | "bt" | "pades-b-t" => SignatureLevel::PadesBT,
            "b-lt" | "lt" | "pades-b-lt" => SignatureLevel::PadesLt,
            "b-lta" | "lta" | "pades-b-lta" => SignatureLevel::PadesLta,
            other => {
                return Err(CliError::usage(format!(
                    "unknown PAdES level {other:?}; expected cms, b-b, b-t, b-lt, or b-lta"
                )));
            }
        },
    };

    let static_tsa = if let Some(tsa_file) = parsed.long_value("tsa-file") {
        let der = fs::read(tsa_file).map_err(|err| {
            CliError::runtime(format!("cannot read TSA response {tsa_file:?}: {err}"))
        })?;
        Some(StaticTimestampSource { response: der })
    } else if let Some(tsa_url) = parsed.long_value("tsa") {
        return Err(CliError::runtime(format!(
            "live HTTP TSA requests to {tsa_url:?} are disabled in offline CLI mode; supply \
             --tsa-file <response.tsr> or use --level b-b"
        )));
    } else {
        None
    };

    let mut sign_opts = SignOptions::default();
    sign_opts.level = level;
    sign_opts.field_name = parsed
        .long_value("field")
        .or_else(|| parsed.positionals().get(1).map(String::as_str))
        .map(str::to_owned);
    sign_opts.reason = parsed.long_value("reason").map(str::to_owned);
    sign_opts.location = parsed.long_value("location").map(str::to_owned);
    sign_opts.contact = parsed.long_value("contact").map(str::to_owned);
    sign_opts.password = doc_password;
    if let Some(ref tsa) = static_tsa {
        sign_opts.timestamps = Some(tsa);
    }
    if let Some(vis) = parsed.long_value("visible") {
        sign_opts.appearance = Some(parse_visible_appearance(vis)?);
    }
    if let Some(cert_lvl) = parsed.long_value("certify") {
        sign_opts.certification = Some(match cert_lvl.trim() {
            "1" | "no-changes" => Certification::NoChanges,
            "2" | "fill-and-sign" => Certification::FillAndSign,
            "3" | "annotate" => Certification::AnnotateFillAndSign,
            other => {
                return Err(CliError::usage(format!(
                    "invalid --certify level {other:?}; expected 1, 2, or 3"
                )));
            }
        });
    }

    let signed = sign_document(file, &signer, &sign_opts)?;
    let output_path = parsed.value('o').unwrap_or(input_path);
    atomic_write_file(Path::new(output_path), signed.source().as_ref())?;

    if json_mode {
        io.write_json(&json!({
            "command": "sign",
            "mode": "sign",
            "input": input_path,
            "output": output_path,
            "level": format!("{level:?}"),
            "digest": "SHA-256",
            "bytes": signed.source().len(),
        }))?;
    }
    Ok(())
}

fn parse_visible_appearance(spec: &str) -> CliResult<VisibleAppearance> {
    let (page_str, coords_str) = spec
        .split_once(':')
        .ok_or_else(|| CliError::usage("--visible expects '<page>:<x0>,<y0>,<x1>,<y1>'"))?;
    let page_one: usize = page_str
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid page number in --visible {spec:?}")))?;
    if page_one == 0 {
        return Err(CliError::usage("--visible page number must be >= 1"));
    }
    let nums: Vec<f32> = coords_str
        .split(',')
        .map(|s| s.trim().parse::<f32>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| CliError::usage(format!("invalid rectangle in --visible {spec:?}")))?;
    if nums.len() != 4 || nums.iter().any(|v| !v.is_finite()) {
        return Err(CliError::usage(
            "--visible rectangle requires 4 finite coordinates",
        ));
    }
    Ok(VisibleAppearance::new(
        page_one - 1,
        Rect::new(nums[0], nums[1], nums[2], nums[3]),
    ))
}

struct StaticTimestampSource {
    response: Vec<u8>,
}

impl TimestampSource for StaticTimestampSource {
    fn timestamp(&self, _request: &[u8]) -> Result<Vec<u8>, ExternalError> {
        Ok(self.response.clone())
    }
}

struct ChainEvaluation {
    trusted: bool,
    clean: bool,
    problems: Vec<String>,
    summary: String,
    json: Value,
}

fn evaluate_chain(chain: Option<&CertificateChain>) -> ChainEvaluation {
    let Some(chain) = chain else {
        return ChainEvaluation {
            trusted: false,
            clean: false,
            problems: vec!["no signer certificate chain present".to_owned()],
            summary: "Missing (no signer certificate chain present)".to_owned(),
            json: json!({
                "present": false,
                "trusted": false,
                "valid": false,
                "end": Value::Null,
                "certificates": 0,
                "problems": ["no signer certificate chain present"],
                "revocation": [],
            }),
        };
    };

    let trusted = chain.leads_to_supplied_root();
    let mut problems: Vec<String> = chain.problems.iter().map(|p| format!("{p:?}")).collect();
    let revocation: Vec<String> = chain.revocation.iter().map(|r| format!("{r:?}")).collect();
    for rev in &revocation {
        if rev.starts_with("Revoked") && !problems.iter().any(|p| p.contains("Revoked")) {
            problems.push(rev.clone());
        }
    }
    let clean = problems.is_empty();
    let valid = trusted && clean;
    let end_str = format!("{:?}", chain.end);
    let cert_count = chain.certificates.len();

    let summary = if valid {
        format!("Trusted ({end_str}, {cert_count} certificate(s))")
    } else if clean && !trusted {
        format!("Untrusted ({end_str}; signature intact, signer not trusted)")
    } else {
        format!(
            "Invalid ({end_str}, {} problem(s): {})",
            problems.len(),
            problems.join("; ")
        )
    };

    ChainEvaluation {
        trusted,
        clean,
        json: json!({
            "present": true,
            "trusted": trusted,
            "valid": valid,
            "end": end_str,
            "certificates": cert_count,
            "problems": problems,
            "revocation": revocation,
        }),
        problems,
        summary,
    }
}

/// Atomically writes `data` to `dest` via a sibling temporary file + rename so in-place signing
/// or clearing never truncates or corrupts the input file.
fn atomic_write_file(dest: &Path, data: &[u8]) -> CliResult<()> {
    let resolved: PathBuf = if dest.exists() {
        fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf())
    } else {
        dest.to_path_buf()
    };
    let parent = match resolved.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => Path::new("."),
    };
    let base_name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out.pdf".to_owned());
    let pid = std::process::id();

    let (tmp_path, mut tmp_file) = loop {
        let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.rupdf-tmp-{pid}-{seq}"));
        match FsOpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(CliError::Io(err)),
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        tmp_file.write_all(data)?;
        tmp_file.sync_all()?;
        Ok(())
    })();
    drop(tmp_file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp_path, &resolved) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::Io(err));
    }
    Ok(())
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} sign [options] <file.pdf> [field-names...]\n\
         \n\
         List, verify, clear, or apply PDF digital signatures.\n\
         Note: RuPDF defaults to SHA-256 (PAdES B-B) for new signatures; SHA-1 signatures\n\
         are verified with a warning but refused for signing.\n\
         \n\
         Options:\n\
           -v                 Verify signatures (exits with code 3 if any signature is invalid)\n\
           -l                 List signature fields\n\
           -c                 Clear signatures from fields\n\
           -s <cert.pfx>      Sign using a PKCS#12 (.pfx/.p12) certificate and private key\n\
           -p <password>      Password for the PKCS#12 certificate\n\
           -P <password>      Password for encrypted input PDF\n\
           -o <out.pdf>       Output PDF path (defaults to updating input path)\n\
           --level <lvl>      Signature profile: cms, b-b (default), b-t, b-lt, b-lta\n\
           --field <name>     Signature field name to sign or create\n\
           --reason <text>    Signature /Reason\n\
           --location <text>  Signature /Location\n\
           --contact <text>   Signature /ContactInfo\n\
           --visible <spec>   Visible widget as '<page>:<x0>,<y0>,<x1>,<y1>'\n\
           --certify <1|2|3>  DocMDP certification level (1=none, 2=forms, 3=annots+forms)\n\
           --ca <roots.pem>   Trusted CA root certificate(s) for chain verification\n\
           --tsa <url>        RFC 3161 TSA URL (offline CLI reports network restriction)\n\
           --tsa-file <tsr>   Offline DER RFC 3161 TimeStampResp file\n\
           --json             Emit JSON verification or signing report",
        io.program
    )?;
    Ok(())
}
