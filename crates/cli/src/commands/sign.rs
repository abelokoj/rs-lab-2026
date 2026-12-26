//! `rupdf sign` -- list, verify, clear, and apply PDF digital signatures (SHA-256 default,
//! CMS and `PAdES` B-B/B-T/B-LT/B-LTA, visible appearance, live pure-Rust HTTPS RFC 3161 TSA and
//! OCSP/CRL/AIA LTV validation).

use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rupdf_core::Rect;
use rupdf_pdf::protect::{
    ByteRangeCoverage, Certificate, CertificateChain, Certification, ExternalError, KeySigner,
    SignOptions, SignatureCheck, SignatureLevel, SignatureReport, TimestampSource,
    ValidationRequest, ValidationSource, VerifyOptions, VisibleAppearance, add_document_timestamp,
    clear_signature, sign_document, verify,
};
use rupdf_pdf::syntax::write::{WriteMode, WriteOptions, replace_file, save, write as write_pdf};
use rupdf_pdf::syntax::{Dict, Edit, File, Object, OpenOptions, Stream};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::RunIo;

/// Maximum response body accepted from an HTTP(S) TSA, OCSP responder, CRL, or AIA endpoint.
const MAX_HTTP_RESPONSE_BYTES: u64 = 4 << 20;

const SIGN_SHORT: &str = "vlcs:p:P:w:o:";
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
    LongFlag::value("doc-password"),
    LongFlag::value("cert-password"),
    LongFlag::switch("revocation"),
    LongFlag::value("crl"),
    LongFlag::value("crl-file"),
    LongFlag::value("ocsp-response"),
    LongFlag::value("ocsp"),
    LongFlag::value("extra-cert"),
    LongFlag::switch("rewrite"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Builds a zero-C pure-Rust HTTP(S) [`ureq::Agent`] backed by `rustls` + `rustls_pure::provider()`
/// and `webpki-roots`.
pub(crate) fn build_pure_rust_http_agent() -> ureq::Agent {
    let cfg = ureq::config::Config::builder()
        .http_status_as_error(false)
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(20)))
        .timeout_per_call(Some(Duration::from_secs(30)))
        .user_agent(concat!("rupdf/", env!("CARGO_PKG_VERSION")))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .unversioned_rustls_crypto_provider(Arc::new(rustls_pure::provider()))
                .build(),
        )
        .build();
    ureq::Agent::new_with_config(cfg)
}

/// Live pure-Rust HTTP(S) RFC 3161 Time-Stamp Authority client implementing [`TimestampSource`].
pub(crate) struct HttpTimestampSource {
    url: String,
    agent: ureq::Agent,
}

impl HttpTimestampSource {
    pub(crate) fn new(url: impl Into<String>) -> CliResult<Self> {
        let url = url.into();
        validate_http_url(&url, "TSA")?;
        Ok(Self {
            url,
            agent: build_pure_rust_http_agent(),
        })
    }
}

impl TimestampSource for HttpTimestampSource {
    fn timestamp(&self, request: &[u8]) -> Result<Vec<u8>, ExternalError> {
        let mut resp = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/timestamp-query")
            .header("Accept", "application/timestamp-reply")
            .send(request)
            .map_err(|err| -> ExternalError {
                format!("RFC 3161 TSA POST to {:?} failed: {err}", self.url).into()
            })?;

        let status = resp.status().as_u16();
        if status != 200 {
            return Err(
                format!("RFC 3161 TSA {:?} returned HTTP status {status}", self.url).into(),
            );
        }

        let mut body = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(MAX_HTTP_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|err| -> ExternalError {
                format!(
                    "failed reading RFC 3161 TSA reply from {:?}: {err}",
                    self.url
                )
                .into()
            })?;
        if body.len() as u64 > MAX_HTTP_RESPONSE_BYTES {
            return Err("RFC 3161 TSA response exceeded 4 MiB limit".into());
        }

        normalize_rfc3161_timestamp_response(&body)
    }
}

/// Pure-Rust HTTP(S) + offline-file OCSP, CRL, and AIA issuer certificate resolver implementing
/// [`ValidationSource`].
pub(crate) struct HttpValidationSource {
    agent: ureq::Agent,
    allow_network: bool,
    offline_ocsps: Vec<Vec<u8>>,
    offline_crls: Vec<Vec<u8>>,
    offline_certs: Vec<Vec<u8>>,
}

impl HttpValidationSource {
    pub(crate) fn new(
        allow_network: bool,
        offline_ocsps: Vec<Vec<u8>>,
        offline_crls: Vec<Vec<u8>>,
        offline_certs: Vec<Vec<u8>>,
    ) -> Self {
        Self {
            agent: build_pure_rust_http_agent(),
            allow_network,
            offline_ocsps,
            offline_crls,
            offline_certs,
        }
    }

    fn http_get(&self, url: &str, role: &str) -> Result<Vec<u8>, ExternalError> {
        if !self.allow_network {
            return Err(format!("network {role} fetch disabled for {url:?}").into());
        }
        check_http_scheme(url, role)?;
        let mut resp = self.agent.get(url).call().map_err(|err| -> ExternalError {
            format!("{role} GET {url:?} failed: {err}").into()
        })?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(format!("{role} {url:?} returned HTTP status {status}").into());
        }
        let mut body = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(MAX_HTTP_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|err| -> ExternalError {
                format!("failed reading {role} body from {url:?}: {err}").into()
            })?;
        if body.len() as u64 > MAX_HTTP_RESPONSE_BYTES {
            return Err(format!("{role} response from {url:?} exceeded 4 MiB limit").into());
        }
        Ok(body)
    }

    fn http_post_ocsp(&self, url: &str, req_der: &[u8]) -> Result<Vec<u8>, ExternalError> {
        if !self.allow_network {
            return Err(format!("network OCSP fetch disabled for {url:?}").into());
        }
        check_http_scheme(url, "OCSP")?;
        let mut resp = self
            .agent
            .post(url)
            .header("Content-Type", "application/ocsp-request")
            .header("Accept", "application/ocsp-response")
            .send(req_der)
            .map_err(|err| -> ExternalError {
                format!("OCSP POST {url:?} failed: {err}").into()
            })?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(format!("OCSP responder {url:?} returned HTTP status {status}").into());
        }
        let mut body = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(MAX_HTTP_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|err| -> ExternalError {
                format!("failed reading OCSP response from {url:?}: {err}").into()
            })?;
        if body.len() as u64 > MAX_HTTP_RESPONSE_BYTES {
            return Err(format!("OCSP response from {url:?} exceeded 4 MiB limit").into());
        }
        if body.first() != Some(&0x30) {
            return Err(format!("OCSP response from {url:?} is not valid DER SEQUENCE").into());
        }
        Ok(body)
    }
}

impl ValidationSource for HttpValidationSource {
    fn fetch(&self, request: &ValidationRequest) -> Result<Vec<u8>, ExternalError> {
        match request {
            ValidationRequest::Ocsp { url, request } => {
                if let Some(first) = self.offline_ocsps.first() {
                    return Ok(first.clone());
                }
                self.http_post_ocsp(url, request)
            }
            ValidationRequest::RevocationList { url } => {
                if let Some(first) = self.offline_crls.first() {
                    return Ok(first.clone());
                }
                let raw = self.http_get(url, "CRL")?;
                decode_der_or_pem_blob(&raw, "CRL")
            }
            ValidationRequest::IssuerCertificate { url } => {
                if let Some(first) = self.offline_certs.first() {
                    return Ok(first.clone());
                }
                let raw = self.http_get(url, "AIA issuer certificate")?;
                decode_der_or_pem_blob(&raw, "certificate")
            }
            _ => Err("unsupported validation request variant".into()),
        }
    }
}

fn validate_http_url(url: &str, role: &str) -> CliResult<()> {
    check_http_scheme(url, role).map_err(|e| CliError::usage(e.to_string()))
}

fn check_http_scheme(url: &str, role: &str) -> Result<(), ExternalError> {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Ok(())
    } else {
        Err(format!("{role} URL {url:?} must start with http:// or https://").into())
    }
}

/// Validates and normalizes an RFC 3161 response:
/// - If `der` is a full `TimeStampResp ::= SEQUENCE { PKIStatusInfo, TimeStampToken }`, verifies
///   `PKIStatus` is `0` (`granted`) or `1` (`grantedWithMods`) and that `TimeStampToken` is
///   present, returning `der`.
/// - If `der` is a bare CMS `ContentInfo` `TimeStampToken` (`SEQUENCE { OID, [0] ... }`), wraps it
///   into a valid DER `TimeStampResp` with `PKIStatusInfo = 0` so `rupdf-pdf` accepts both forms.
pub(crate) fn normalize_rfc3161_timestamp_response(der: &[u8]) -> Result<Vec<u8>, ExternalError> {
    let (outer_tag, outer_body, _) = read_der_tlv(der)
        .ok_or_else(|| -> ExternalError { "RFC 3161 reply is not valid DER".into() })?;
    if outer_tag != 0x30 || outer_body.is_empty() {
        return Err("RFC 3161 reply outer element must be a non-empty DER SEQUENCE".into());
    }

    let (first_tag, first_body, rest) =
        read_der_tlv(outer_body).ok_or_else(|| -> ExternalError {
            "RFC 3161 reply contains truncated inner DER element".into()
        })?;

    if first_tag == 0x06 {
        // Bare CMS `ContentInfo` (`SEQUENCE { contentType OID, content [0] EXPLICIT ... }`):
        // wrap in `TimeStampResp ::= SEQUENCE { SEQUENCE { INTEGER(0) }, token }`.
        let status_info: [u8; 5] = [0x30, 0x03, 0x02, 0x01, 0x00];
        let mut inner = Vec::with_capacity(status_info.len() + der.len());
        inner.extend_from_slice(&status_info);
        inner.extend_from_slice(der);
        return Ok(encode_der_sequence(&inner));
    }

    if first_tag != 0x30 {
        return Err(
            format!("unexpected DER tag 0x{first_tag:02X} in RFC 3161 TimeStampResp").into(),
        );
    }

    // `first_body` is `PKIStatusInfo ::= SEQUENCE { status INTEGER, ... }`.
    let (status_tag, status_bytes, _) =
        read_der_tlv(first_body).ok_or_else(|| -> ExternalError {
            "RFC 3161 PKIStatusInfo missing status INTEGER".into()
        })?;
    if status_tag != 0x02 || status_bytes.is_empty() || status_bytes.len() > 4 {
        return Err("RFC 3161 PKIStatusInfo has invalid status INTEGER".into());
    }
    let status_val = status_bytes
        .iter()
        .fold(0_u32, |acc, &b| (acc << 8) | u32::from(b));
    if !matches!(status_val, 0 | 1) {
        return Err(
            format!("RFC 3161 TSA rejected timestamp request with PKIStatus={status_val}").into(),
        );
    }

    let (tok_tag, tok_body, _) = read_der_tlv(rest).ok_or_else(|| -> ExternalError {
        "RFC 3161 TimeStampResp granted status but omitted TimeStampToken".into()
    })?;
    if tok_tag != 0x30 || tok_body.is_empty() {
        return Err("RFC 3161 TimeStampToken is not a valid CMS ContentInfo SEQUENCE".into());
    }

    Ok(der.to_vec())
}

fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_b0 = input.get(1)?;
    let (len, hdr_len) = if len_b0 & 0x80 == 0 {
        (usize::from(len_b0), 2_usize)
    } else {
        let count = usize::from(len_b0 & 0x7F);
        if count == 0 || count > 4 || input.len() < 2 + count {
            return None;
        }
        let mut val = 0_usize;
        for &b in &input[2..2 + count] {
            val = (val << 8) | usize::from(b);
        }
        (val, 2 + count)
    };
    let end = hdr_len.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some((tag, &input[hdr_len..end], &input[end..]))
}

fn encode_der_sequence(content: &[u8]) -> Vec<u8> {
    let len = content.len();
    let mut out = Vec::with_capacity(len + 6);
    out.push(0x30);
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x83);
        let b = (len as u32).to_be_bytes();
        out.extend_from_slice(&b[1..4]);
    }
    out.extend_from_slice(content);
    out
}

fn decode_der_or_pem_blob(raw: &[u8], role: &str) -> Result<Vec<u8>, ExternalError> {
    if raw.first() == Some(&0x30) {
        return Ok(raw.to_vec());
    }
    if let Ok(text) = std::str::from_utf8(raw)
        && let Some(start_idx) = text.find("-----BEGIN ")
    {
        let after_header = &text[start_idx..];
        if let Some(nl) = after_header.find('\n') {
            let body_and_end = &after_header[nl + 1..];
            if let Some(end_marker) = body_and_end.find("-----END ") {
                let b64_section = &body_and_end[..end_marker];
                if let Some(decoded) = decode_pem_base64(b64_section)
                    && decoded.first() == Some(&0x30)
                {
                    return Ok(decoded);
                }
            }
        }
    }
    Err(format!("{role} data is neither valid DER nor PEM").into())
}

fn decode_pem_base64(text: &str) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0_u32;
    let mut bits = 0_u8;
    for b in text.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            buf.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(buf)
}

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
    // Match `mutool sign`: `-p` (or `--doc-password`) is the PDF document password, and `-P` / `-w`
    // (or `--cert-password`) is the PKCS#12 certificate password.
    let doc_password = parsed
        .value('p')
        .or_else(|| parsed.long_value("doc-password"))
        .map(str::to_owned);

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
    for crl_path in parsed
        .long_values("crl")
        .iter()
        .chain(parsed.long_values("crl-file"))
    {
        let raw_crl = fs::read(crl_path)
            .map_err(|err| CliError::runtime(format!("cannot read CRL {crl_path:?}: {err}")))?;
        let der = decode_der_or_pem_blob(&raw_crl, "CRL")
            .map_err(|e| CliError::runtime(e.to_string()))?;
        verify_opts.extra_crls.push(der);
    }
    for ocsp_path in parsed
        .long_values("ocsp-response")
        .iter()
        .chain(parsed.long_values("ocsp"))
    {
        let raw_ocsp = fs::read(ocsp_path)
            .map_err(|err| CliError::runtime(format!("cannot read OCSP {ocsp_path:?}: {err}")))?;
        verify_opts.extra_ocsps.push(raw_ocsp);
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
    // Match `mutool sign`: default to `"out.pdf"` when `-o` is omitted so `input_path` is never
    // silently overwritten unless `-o <input_path>` is explicitly given.
    let output_path = parsed.value('o').unwrap_or("out.pdf");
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

    // Save incrementally by default so clearing one signature preserves any earlier signatures!
    let mode = if parsed.has_long("rewrite") {
        WriteMode::Rewrite
    } else {
        WriteMode::Incremental
    };
    save(
        &current,
        output_path,
        &WriteOptions {
            mode,
            ..WriteOptions::default()
        },
    )?;

    if json_mode {
        io.write_json(&json!({
            "command": "sign",
            "mode": "clear",
            "input": input_path,
            "output": output_path,
            "write_mode": if mode == WriteMode::Incremental { "incremental" } else { "rewrite" },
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
    let key_pw = parsed
        .value('P')
        .or_else(|| parsed.value('w'))
        .or_else(|| parsed.long_value("cert-password"))
        .unwrap_or("");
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

    let tsa_box: Option<Box<dyn TimestampSource>> =
        if let Some(tsa_file) = parsed.long_value("tsa-file") {
            let der = fs::read(tsa_file).map_err(|err| {
                CliError::runtime(format!("cannot read TSA response {tsa_file:?}: {err}"))
            })?;
            let normalized = normalize_rfc3161_timestamp_response(&der)
                .map_err(|e| CliError::runtime(e.to_string()))?;
            Some(Box::new(StaticTimestampSource {
                response: normalized,
            }))
        } else if let Some(tsa_url) = parsed.long_value("tsa") {
            Some(Box::new(HttpTimestampSource::new(tsa_url)?))
        } else {
            None
        };

    let mut offline_crls: Vec<Vec<u8>> = Vec::new();
    for crl_path in parsed
        .long_values("crl")
        .iter()
        .chain(parsed.long_values("crl-file"))
    {
        let raw_crl = fs::read(crl_path)
            .map_err(|err| CliError::runtime(format!("cannot read CRL {crl_path:?}: {err}")))?;
        let der = decode_der_or_pem_blob(&raw_crl, "CRL")
            .map_err(|e| CliError::runtime(e.to_string()))?;
        offline_crls.push(der);
    }

    let mut offline_ocsps: Vec<Vec<u8>> = Vec::new();
    for ocsp_path in parsed
        .long_values("ocsp-response")
        .iter()
        .chain(parsed.long_values("ocsp"))
    {
        let raw_ocsp = fs::read(ocsp_path)
            .map_err(|err| CliError::runtime(format!("cannot read OCSP {ocsp_path:?}: {err}")))?;
        if raw_ocsp.first() != Some(&0x30) {
            return Err(CliError::runtime(format!(
                "OCSP response {ocsp_path:?} is not valid DER"
            )));
        }
        offline_ocsps.push(raw_ocsp);
    }

    let mut extra_certs: Vec<Certificate> = Vec::new();
    let mut offline_cert_ders: Vec<Vec<u8>> = Vec::new();
    for cert_path in parsed.long_values("extra-cert") {
        let cert_bytes = fs::read(cert_path).map_err(|err| {
            CliError::runtime(format!(
                "cannot read extra certificate {cert_path:?}: {err}"
            ))
        })?;
        let pem_certs = Certificate::all_from_pem(&cert_bytes);
        if pem_certs.is_empty() {
            let c = Certificate::from_bytes(&cert_bytes)?;
            offline_cert_ders.push(c.der().to_vec());
            extra_certs.push(c);
        } else {
            for c in pem_certs {
                offline_cert_ders.push(c.der().to_vec());
                extra_certs.push(c);
            }
        }
    }

    let is_lt_level = matches!(level, SignatureLevel::PadesLt | SignatureLevel::PadesLta);
    let enable_validation = parsed.has_long("revocation")
        || is_lt_level
        || !offline_crls.is_empty()
        || !offline_ocsps.is_empty();
    let allow_network = parsed.has_long("revocation") || is_lt_level;
    let validation_source = enable_validation.then(|| {
        HttpValidationSource::new(
            allow_network,
            offline_ocsps.clone(),
            offline_crls.clone(),
            offline_cert_ders,
        )
    });

    // If offline `--crl` or `--ocsp-response` files were passed for an air-gapped B-LTA signature
    // whose certificate lacks AIA/CDP URLs, sign at B-LT first, ensure offline material is present
    // in `/DSS`, and then apply the B-LTA archive document timestamp so the archive timestamp
    // covers the complete `/DSS`!
    let has_offline_revocation = !offline_crls.is_empty() || !offline_ocsps.is_empty();
    let effective_initial_level = if level == SignatureLevel::PadesLta && has_offline_revocation {
        SignatureLevel::PadesLt
    } else {
        level
    };

    let mut sign_opts = SignOptions::default();
    sign_opts.level = effective_initial_level;
    sign_opts.field_name = parsed
        .long_value("field")
        .or_else(|| parsed.positionals().get(1).map(String::as_str))
        .map(str::to_owned);
    sign_opts.reason = parsed.long_value("reason").map(str::to_owned);
    sign_opts.location = parsed.long_value("location").map(str::to_owned);
    sign_opts.contact = parsed.long_value("contact").map(str::to_owned);
    sign_opts.password = doc_password.clone();
    sign_opts.extra_certificates = extra_certs;
    if let Some(ref tsa) = tsa_box {
        sign_opts.timestamps = Some(tsa.as_ref());
    }
    if let Some(ref val_src) = validation_source {
        sign_opts.validation = Some(val_src);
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

    let mut signed = sign_document(file, &signer, &sign_opts)?;
    if is_lt_level && has_offline_revocation {
        signed = append_offline_dss_material(
            &signed,
            &offline_crls,
            &offline_ocsps,
            doc_password.as_deref(),
        )?;
        if level == SignatureLevel::PadesLta {
            let tsa = tsa_box.as_deref().ok_or_else(|| {
                CliError::usage("PAdES B-LTA requires --tsa <url> or --tsa-file <response.tsr>")
            })?;
            signed = add_document_timestamp(&signed, tsa, 16_384, doc_password.as_deref())?;
        }
    }

    // Match `mutool sign`: default output path to `"out.pdf"` when `-o` is omitted!
    let output_path = parsed.value('o').unwrap_or("out.pdf");
    replace_file(Path::new(output_path), signed.source().as_ref())?;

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

/// Ensures caller-supplied offline `--crl` and `--ocsp-response` streams are recorded in `/DSS`
/// via an incremental update even when the signer certificate lacked AIA/CDP URLs.
fn append_offline_dss_material(
    file: &File,
    crls: &[Vec<u8>],
    ocsps: &[Vec<u8>],
    password: Option<&str>,
) -> CliResult<File> {
    let mut edit = Edit::new(file);
    let root = edit.file().root();
    let existing_dss_ref = root.get("DSS").and_then(Object::as_reference);
    let mut dss_dict = root
        .get("DSS")
        .and_then(|o| edit.file().resolve(o).as_dict().cloned())
        .unwrap_or_else(|| {
            let mut d = Dict::new();
            d.set("Type", Object::name("DSS"));
            d
        });

    let mut changed = false;
    for (key, items) in [("CRLs", crls), ("OCSPs", ocsps)] {
        if items.is_empty() {
            continue;
        }
        let mut arr: Vec<Object> = dss_dict
            .get(key)
            .and_then(|o| edit.file().resolve(o).as_array().map(<[Object]>::to_vec))
            .unwrap_or_default();
        let existing_bytes: Vec<Vec<u8>> = arr
            .iter()
            .filter_map(|entry| {
                let resolved = edit.file().resolve(entry);
                let Object::Stream(st) = resolved else {
                    return None;
                };
                Some(edit.file().stream_bytes(&st).data)
            })
            .collect();
        for blob in items {
            if !existing_bytes.iter().any(|b| b == blob) {
                let stream_ref = edit.add(Stream::new(Dict::new(), blob.clone()));
                arr.push(Object::Reference(stream_ref));
                changed = true;
            }
        }
        if changed {
            dss_dict.set(key, arr);
        }
    }

    if !changed {
        return Ok(file.clone());
    }

    if let Some(dss_id) = existing_dss_ref {
        edit.set(dss_id, dss_dict);
    } else {
        let dss_id = edit.add(dss_dict);
        edit.update_root(|r| r.set("DSS", dss_id));
    }
    let committed = edit.commit();
    let inc_bytes = write_pdf(
        &committed,
        &WriteOptions {
            mode: WriteMode::Incremental,
            ..WriteOptions::default()
        },
    )?;
    let reopened = File::open(
        Arc::from(inc_bytes),
        &OpenOptions {
            password: password.map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;
    Ok(reopened)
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
           -v                      Verify signatures (exits with code 3 if any signature is invalid)\n\
           -l                      List signature fields\n\
           -c                      Clear signatures incrementally (--rewrite for full rewrite)\n\
           -s <cert.pfx>           Sign using a PKCS#12 (.pfx/.p12) certificate and private key\n\
           -p <password>           Password for encrypted input PDF (alias: --doc-password)\n\
           -P / -w <password>      Password for the PKCS#12 certificate (alias: --cert-password)\n\
           -o <out.pdf>            Output PDF path for -s / -c (default: out.pdf)\n\
           --level <lvl>           Signature profile: cms, b-b (default), b-t, b-lt, b-lta\n\
           --field <name>          Signature field name to sign or create\n\
           --reason <text>         Signature /Reason\n\
           --location <text>       Signature /Location\n\
           --contact <text>        Signature /ContactInfo\n\
           --visible <spec>        Visible widget as '<page>:<x0>,<y0>,<x1>,<y1>'\n\
           --certify <1|2|3>       DocMDP certification level (1=none, 2=forms, 3=annots+forms)\n\
           --ca <roots.pem>        Trusted CA root certificate(s) for chain verification\n\
           --tsa <url>             Live HTTP(S) RFC 3161 Time-Stamp Authority URL\n\
           --tsa-file <tsr>        Offline DER RFC 3161 TimeStampResp or TimeStampToken file\n\
           --revocation            Fetch live OCSP/CRL/AIA validation data over HTTP(S) for LTV\n\
           --crl <file>            Embed or verify against offline DER/PEM CRL file\n\
           --ocsp-response <file>  Embed or verify against offline DER OCSP response file\n\
           --extra-cert <file>     Extra intermediate DER/PEM certificate(s) for /DSS\n\
           --json                  Emit JSON verification or signing report",
        io.program
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn http_timestamp_and_validation_sources_round_trip_over_pure_rust_http() {
        // Bare CMS ContentInfo token: SEQUENCE { OID(1.2.840.113549.1.7.2), [0] { OCTET STRING } }
        let bare_token: Vec<u8> = vec![
            0x30, 0x11, 0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02, 0xA0,
            0x04, 0x04, 0x02, 0xAA, 0xBB,
        ];
        let wrapped =
            normalize_rfc3161_timestamp_response(&bare_token).expect("wraps bare ContentInfo");
        // Re-validating the wrapped TimeStampResp must be idempotent.
        assert_eq!(
            normalize_rfc3161_timestamp_response(&wrapped).expect("valid TimeStampResp"),
            wrapped
        );

        // Rejected TimeStampResp (`PKIStatus = 2`) must return an error.
        let rejected_resp: [u8; 7] = [0x30, 0x05, 0x30, 0x03, 0x02, 0x01, 0x02];
        assert!(normalize_rfc3161_timestamp_response(&rejected_resp).is_err());

        // Ephemeral loopback server testing HttpTimestampSource and HttpValidationSource end-to-end.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let reply_body = wrapped.clone();
        let server = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req_bytes = Vec::with_capacity(512);
                let mut chunk = [0_u8; 512];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_bytes.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none()
                        && let Some(hdr_end) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let body_start = hdr_end + 4;
                        let hdr_txt = String::from_utf8_lossy(&req_bytes[..hdr_end]);
                        let content_len = hdr_txt
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(body_start + content_len);
                    }
                    if let Some(total) = expected_total
                        && req_bytes.len() >= total
                    {
                        break;
                    }
                }
                let req_str = String::from_utf8_lossy(&req_bytes);
                let (ctype, payload): (&str, &[u8]) = if idx == 0 {
                    assert!(
                        req_str
                            .to_ascii_lowercase()
                            .contains("content-type: application/timestamp-query")
                    );
                    ("application/timestamp-reply", &reply_body)
                } else {
                    assert!(
                        req_str
                            .to_ascii_lowercase()
                            .contains("content-type: application/ocsp-request")
                    );
                    ("application/ocsp-response", &[0x30, 0x03, 0x0A, 0x01, 0x00])
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                stream.write_all(header.as_bytes()).expect("write header");
                stream.write_all(payload).expect("write body");
                stream.flush().expect("flush response");
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let mut drain = [0_u8; 64];
                while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
            }
        });

        let tsa = HttpTimestampSource::new(format!("http://{addr}/tsa")).expect("tsa url");
        let got_tsr = tsa.timestamp(&[0x30, 0x00]).expect("tsa timestamp");
        assert_eq!(got_tsr, wrapped);

        let val = HttpValidationSource::new(true, Vec::new(), Vec::new(), Vec::new());
        let got_ocsp = val
            .fetch(&ValidationRequest::Ocsp {
                url: format!("http://{addr}/ocsp"),
                request: vec![0x30, 0x00],
            })
            .expect("ocsp fetch");
        assert_eq!(got_ocsp, vec![0x30, 0x03, 0x0A, 0x01, 0x00]);

        server.join().expect("server thread");
    }
}
