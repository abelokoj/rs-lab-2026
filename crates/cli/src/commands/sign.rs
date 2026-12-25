//! `rupdf sign` — list, verify, clear, and apply PDF digital signatures (SHA-256 default,
//! CMS and `PAdES` B-B/B-T/B-LT/B-LTA, visible appearance).

use std::fs;
use std::sync::Arc;

use rupdf_core::Rect;
use rupdf_pdf::protect::{
    ByteRangeCoverage, Certificate, Certification, ExternalError, KeySigner, SignOptions,
    SignatureCheck, SignatureLevel, SignatureReport, TimestampSource, VerifyOptions,
    VisibleAppearance, clear_signature, sign_document, verify,
};
use rupdf_pdf::syntax::write::{WriteMode, WriteOptions, save};
use rupdf_pdf::syntax::{File, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::RunIo;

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
        let sig_ok = report.digest_matches
            && report.signature_check == SignatureCheck::Valid
            && coverage_ok
            && (!report.later_changes.has_changes || report.later_changes.allowed_by_locks);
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
                writeln!(
                    io.stdout,
                    "  Status:    {}",
                    if sig_ok { "VALID" } else { "INVALID" }
                )?;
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
    fs::write(output_path, signed.source().as_ref())?;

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
