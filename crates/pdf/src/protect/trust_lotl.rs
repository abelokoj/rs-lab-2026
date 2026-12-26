//! Trust list parsing (`ETSI` TS 119 612 `LOTL`/`TSL`), `AIA`/`OCSP`/`CRL` network validation,
//! safe external/hardware signing bridges, pure-Rust `Ed25519` (`RFC 8032` / `RFC 8419`) `CMS`
//! signing, and signature attack verification tests.
//!
//! - **Trust store (`ETSI` TS 119 612):** [`parse_trust_list_xml`], [`TrustList`],
//!   [`TrustServiceProvider`], [`TrustedService`], and [`LotlPointer`].
//! - **Network validation (`AIA`/`OCSP`/`CRL`):** [`HttpFetcher`] and [`AiaValidationSource`],
//!   implementing [`ValidationSource`] with bounded retries and cycle protection.
//! - **External signer bridge:** [`ExternalSignBackend`], [`ExternalSignRequest`],
//!   [`ExternalSigner`], and [`CommandSignerBackend`] for `PKCS#11`, `CNG`, or `HSM` helpers
//!   without `unsafe` code.
//! - **Pure-Rust `Ed25519`:** [`Ed25519Keypair`], [`Ed25519PublicKey`], [`ed25519_sign`],
//!   [`ed25519_verify`], [`Ed25519CmsSigner`], and [`verify_ed25519_cms`].

use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use rupdf_codec::crypto::{constant_time_eq, sha256, sha512};
use rupdf_core::xml::{Document as XmlDocument, Node as XmlNode};

use super::error::{ExternalError, ProtectError};
use super::sign::{
    Certificate, DigestAlgorithm, SignatureAlgorithm, SignatureCheck, Signer, ValidationRequest,
    ValidationSource,
};

// =========================================================================
// ETSI TS 119 612 EU LOTL / TSL Trust Store (E-54)
// =========================================================================

/// Status of a trust service listed in an `ETSI` TS 119 612 trusted list (`TSL`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TrustServiceStatus {
    /// Service is actively granted, supervised, or accredited.
    Granted,
    /// Service is recognized at the national level.
    RecognizedAtNationalLevel,
    /// Service status has been withdrawn, revoked, deprecated, or ceased.
    Withdrawn,
    /// Another status `URI` not mapped to the standard states above.
    Other(String),
}

impl TrustServiceStatus {
    /// Classifies an `ETSI` TS 119 612 `<ServiceStatus>` `URI`.
    #[must_use]
    pub fn from_uri(uri: &str) -> Self {
        let trimmed = uri.trim();
        let tail = trimmed
            .rsplit('/')
            .next()
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        match tail.as_str() {
            "granted" | "undersupervision" | "supervisionincessation" | "accredited" => {
                Self::Granted
            }
            "recognisedatnationallevel" | "recognizedatnationallevel" => {
                Self::RecognizedAtNationalLevel
            }
            "withdrawn"
            | "supervisionrevoked"
            | "supervisionceased"
            | "deprecatedatnationallevel"
            | "accreditationrevoked"
            | "accreditationceased" => Self::Withdrawn,
            _ => Self::Other(trimmed.to_owned()),
        }
    }

    /// Returns `true` when certificates of this service should be accepted as active trust anchors.
    #[must_use]
    pub const fn is_trusted(&self) -> bool {
        matches!(self, Self::Granted | Self::RecognizedAtNationalLevel)
    }
}

/// Pointer from a List of Trusted Lists (`LOTL`) to a national or scheme `TSL`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LotlPointer {
    /// `URL` where the referenced trusted list is published (`<TSLLocation>`).
    pub tsl_location: String,
    /// Two-letter territory code (`<SchemeTerritory>`), when present.
    pub scheme_territory: Option<String>,
    /// Operator names declared in `<SchemeOperatorName>`.
    pub scheme_operator_names: Vec<String>,
    /// Referenced `TSL` type `URI` (`<TSLType>`), when present.
    pub tsl_type: Option<String>,
    /// Declared `MIME` type (`<MimeType>`), when present.
    pub mime_type: Option<String>,
    /// Signing certificates embedded in `<ServiceDigitalIdentities>` for verifying the target `TSL`.
    pub signing_certificates: Vec<Certificate>,
}

/// One trust service entry under a [`TrustServiceProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrustedService {
    /// Human-readable service name (`<ServiceName>`).
    pub service_name: String,
    /// Service type `URI` (`<ServiceTypeIdentifier>`).
    pub service_type_identifier: String,
    /// Classified service status.
    pub status: TrustServiceStatus,
    /// Raw status `URI` from `<ServiceStatus>`.
    pub status_uri: String,
    /// ISO 8601 timestamp when `status` took effect (`<StatusStartingTime>`), when present.
    pub status_starting_time: Option<String>,
    /// `X.509` certificates associated with this service (`<X509Certificate>`).
    pub certificates: Vec<Certificate>,
}

/// A Trust Service Provider (`TSP`) entry in an `ETSI` TS 119 612 trusted list.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrustServiceProvider {
    /// Primary provider name (`<TSPName>`).
    pub name: String,
    /// Alternative or trade names (`<TSPTradeName>`).
    pub trade_names: Vec<String>,
    /// Services operated by this provider (`<TSPService>`).
    pub services: Vec<TrustedService>,
}

/// Parsed `ETSI` TS 119 612 `EU` `LOTL` or national `TSL` document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TrustList {
    /// `TSL` schema version identifier (`<TSLVersionIdentifier>`).
    pub tsl_version_identifier: Option<u32>,
    /// Monotonic sequence number (`<TSLSequenceNumber>`).
    pub sequence_number: Option<u64>,
    /// `TSL` type `URI` (`<TSLType>`).
    pub tsl_type: Option<String>,
    /// Territory code (`<SchemeTerritory>`), e.g. `"EU"`, `"DE"`, `"FR"`.
    pub scheme_territory: Option<String>,
    /// Issue timestamp (`<ListIssueDateTime>`).
    pub issue_date: Option<String>,
    /// Next scheduled update timestamp (`<NextUpdate>/<dateTime>`).
    pub next_update: Option<String>,
    /// Pointers to other trusted lists (`<PointersToOtherTSL>`).
    pub pointers: Vec<LotlPointer>,
    /// Trust service providers listed directly in this `TSL`.
    pub providers: Vec<TrustServiceProvider>,
}

impl TrustList {
    /// Returns deduplicated `X.509` certificates from every service with a trusted status
    /// ([`TrustServiceStatus::is_trusted`]), excluding withdrawn or unrecognized services.
    #[must_use]
    pub fn trusted_certificates(&self) -> Vec<Certificate> {
        let mut out = Vec::new();
        for provider in &self.providers {
            for service in &provider.services {
                if !service.status.is_trusted() {
                    continue;
                }
                for cert in &service.certificates {
                    if !out.contains(cert) {
                        out.push(cert.clone());
                    }
                }
            }
        }
        out
    }

    /// Returns deduplicated `X.509` certificates across all services regardless of status.
    #[must_use]
    pub fn all_certificates(&self) -> Vec<Certificate> {
        let mut out = Vec::new();
        for provider in &self.providers {
            for service in &provider.services {
                for cert in &service.certificates {
                    if !out.contains(cert) {
                        out.push(cert.clone());
                    }
                }
            }
        }
        out
    }

    /// Returns all target `TSL` `URL`s listed under [`Self::pointers`].
    #[must_use]
    pub fn pointer_locations(&self) -> Vec<&str> {
        self.pointers
            .iter()
            .map(|pointer| pointer.tsl_location.as_str())
            .collect()
    }
}

/// Parses an `ETSI` TS 119 612 `XML` Trust Service Status List (`LOTL` or national `TSL`).
///
/// Extracts `<SchemeInformation>`, `<PointersToOtherTSL>`, `<TSPService>` entries, `<ServiceStatus>`
/// classifications, and `Base64`-encoded `DER` `<X509Certificate>` elements.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `xml` is not well-formed `XML` or its root element is
/// not `<TrustServiceStatusList>`.
pub fn parse_trust_list_xml(xml: &[u8]) -> Result<TrustList, ProtectError> {
    let doc = XmlDocument::parse(xml)
        .map_err(|_| ProtectError::InvalidInput("trust list XML is malformed"))?;
    let root = doc.root().ok_or(ProtectError::InvalidInput(
        "trust list XML has no root element",
    ))?;
    if root.local_name() != "TrustServiceStatusList" {
        return Err(ProtectError::InvalidInput(
            "XML root element is not TrustServiceStatusList",
        ));
    }

    let mut list = TrustList::default();

    if let Some(scheme_info) = root.child("SchemeInformation") {
        list.tsl_version_identifier = child_trimmed_text(scheme_info, "TSLVersionIdentifier")
            .and_then(|value| value.parse::<u32>().ok());
        list.sequence_number = child_trimmed_text(scheme_info, "TSLSequenceNumber")
            .and_then(|value| value.parse::<u64>().ok());
        list.tsl_type = child_trimmed_text(scheme_info, "TSLType");
        list.scheme_territory = child_trimmed_text(scheme_info, "SchemeTerritory");
        list.issue_date = child_trimmed_text(scheme_info, "ListIssueDateTime");
        list.next_update = scheme_info
            .child("NextUpdate")
            .and_then(|node| child_trimmed_text(node, "dateTime"));

        if let Some(pointers_node) = scheme_info.child("PointersToOtherTSL") {
            for pointer_node in pointers_node
                .elements()
                .filter(|node| node.local_name() == "OtherTSLPointer")
            {
                if let Some(pointer) = parse_lotl_pointer(pointer_node) {
                    list.pointers.push(pointer);
                }
            }
        }
    }

    if let Some(tsp_list) = root.child("TrustServiceProviderList") {
        for tsp_node in tsp_list
            .elements()
            .filter(|node| node.local_name() == "TrustServiceProvider")
        {
            list.providers.push(parse_tsp(tsp_node));
        }
    }

    Ok(list)
}

fn parse_lotl_pointer(node: XmlNode<'_>) -> Option<LotlPointer> {
    let tsl_location = child_trimmed_text(node, "TSLLocation")?;
    let mut scheme_territory = None;
    let mut scheme_operator_names = Vec::new();
    let mut tsl_type = None;
    let mut mime_type = None;

    if let Some(additional) = node.child("AdditionalInformation") {
        for other in additional.find_all("OtherInformation") {
            if scheme_territory.is_none() {
                scheme_territory = child_trimmed_text(other, "SchemeTerritory");
            }
            if tsl_type.is_none() {
                tsl_type = child_trimmed_text(other, "TSLType");
            }
            if mime_type.is_none() {
                mime_type = child_trimmed_text(other, "MimeType");
            }
            if let Some(op_name) = other.child("SchemeOperatorName") {
                for name_node in op_name.find_all("Name") {
                    let text = name_node.text().trim().to_owned();
                    if !text.is_empty() && !scheme_operator_names.contains(&text) {
                        scheme_operator_names.push(text);
                    }
                }
            }
        }
    }

    let signing_certificates = collect_x509_certificates(node);

    Some(LotlPointer {
        tsl_location,
        scheme_territory,
        scheme_operator_names,
        tsl_type,
        mime_type,
        signing_certificates,
    })
}

fn parse_tsp(node: XmlNode<'_>) -> TrustServiceProvider {
    let mut name = String::new();
    let mut trade_names = Vec::new();

    if let Some(info) = node.child("TSPInformation") {
        if let Some(tsp_name) = info.child("TSPName") {
            name = first_non_empty_name(tsp_name).unwrap_or_default();
        }
        if let Some(trade) = info.child("TSPTradeName") {
            for item in trade.find_all("Name") {
                let text = item.text().trim().to_owned();
                if !text.is_empty() && !trade_names.contains(&text) {
                    trade_names.push(text);
                }
            }
        }
    }

    let mut services = Vec::new();
    if let Some(services_node) = node.child("TSPServices") {
        for svc_node in services_node
            .elements()
            .filter(|child| child.local_name() == "TSPService")
        {
            if let Some(svc_info) = svc_node.child("ServiceInformation") {
                let service_name = svc_info
                    .child("ServiceName")
                    .and_then(first_non_empty_name)
                    .unwrap_or_default();
                let service_type_identifier =
                    child_trimmed_text(svc_info, "ServiceTypeIdentifier").unwrap_or_default();
                let status_uri = child_trimmed_text(svc_info, "ServiceStatus").unwrap_or_default();
                let status = TrustServiceStatus::from_uri(&status_uri);
                let status_starting_time = child_trimmed_text(svc_info, "StatusStartingTime");
                let certificates = collect_x509_certificates(svc_info);

                services.push(TrustedService {
                    service_name,
                    service_type_identifier,
                    status,
                    status_uri,
                    status_starting_time,
                    certificates,
                });
            }
        }
    }

    TrustServiceProvider {
        name,
        trade_names,
        services,
    }
}

fn child_trimmed_text(node: XmlNode<'_>, local_name: &str) -> Option<String> {
    let text = node.child(local_name)?.text();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn first_non_empty_name(node: XmlNode<'_>) -> Option<String> {
    // Prefer English label when multiple xml:lang entries are present.
    let mut fallback = None;
    for child in node.find_all("Name") {
        let text = child.text();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_en = child
            .attr("xml:lang")
            .or_else(|| child.attr("lang"))
            .is_some_and(|lang| lang.eq_ignore_ascii_case("en"));
        if is_en {
            return Some(trimmed.to_owned());
        }
        if fallback.is_none() {
            fallback = Some(trimmed.to_owned());
        }
    }
    fallback
}

fn collect_x509_certificates(node: XmlNode<'_>) -> Vec<Certificate> {
    let mut certs = Vec::new();
    for cert_node in node.find_all("X509Certificate") {
        let raw = cert_node.text();
        if let Some(der) = decode_base64(&raw)
            && let Ok(cert) = Certificate::from_bytes(&der)
            && !certs.contains(&cert)
        {
            certs.push(cert);
        }
    }
    certs
}

/// Decodes standard `Base64` ignoring `ASCII` whitespace.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut saw_pad = false;
    for &byte in input.as_bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            saw_pad = true;
            continue;
        }
        if saw_pad {
            return None;
        }
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

// =========================================================================
// AIA / OCSP / CRL Fetching ValidationSource (E-55)
// =========================================================================

/// Transport abstraction for `HTTP`/`HTTPS` requests made by [`AiaValidationSource`].
pub trait HttpFetcher: Send + Sync {
    /// Performs an `HTTP` `GET` request to `url` and returns the raw response body.
    ///
    /// # Errors
    ///
    /// Fails if the network request fails or returns a non-success status.
    fn get(&self, url: &str) -> Result<Vec<u8>, ExternalError>;

    /// Performs an `HTTP` `POST` request to `url` with `content_type` and `body`, returning the
    /// raw response body.
    ///
    /// # Errors
    ///
    /// Fails if the network request fails or returns a non-success status.
    fn post(&self, url: &str, content_type: &str, body: &[u8]) -> Result<Vec<u8>, ExternalError>;
}

/// Allowed `URL` schemes for [`AiaValidationSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum HttpSchemePolicy {
    /// Permit both `http://` and `https://` endpoints (standard for `RFC 5280` `AIA`/`OCSP`/`CRL`).
    #[default]
    HttpAndHttps,
    /// Permit only `https://` endpoints.
    HttpsOnly,
}

/// Policy controlling whether loopback or private-network hosts may be contacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PrivateHostPolicy {
    /// Reject loopback, link-local, and `RFC 1918` private network hosts (`SSRF` protection).
    #[default]
    DenyPrivateHosts,
    /// Allow all syntactically valid hosts (useful for tests and local validation proxies).
    AllowPrivateHosts,
}

/// Configuration for [`AiaValidationSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AiaFetchConfig {
    /// Maximum number of retry attempts after an initial failed request.
    pub max_retries: usize,
    /// Maximum total network requests allowed before returning a limit error.
    pub max_requests: usize,
    /// Maximum issuer chain depth traversed by [`AiaValidationSource::collect_for_certificate`].
    pub max_chain_depth: usize,
    /// Allowed `URL` schemes.
    pub scheme_policy: HttpSchemePolicy,
    /// Policy for private or loopback hosts.
    pub private_hosts: PrivateHostPolicy,
}

impl Default for AiaFetchConfig {
    fn default() -> Self {
        Self {
            max_retries: 2,
            max_requests: 32,
            max_chain_depth: 8,
            scheme_policy: HttpSchemePolicy::HttpAndHttps,
            private_hosts: PrivateHostPolicy::DenyPrivateHosts,
        }
    }
}

/// `AIA` and `CRL` distribution point `URI`s extracted from an `X.509` certificate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CertificateLocations {
    /// `CA` issuer `URI`s from Authority Information Access (`1.3.6.1.5.5.7.1.1` / `caIssuers`).
    pub ca_issuers: Vec<String>,
    /// `OCSP` responder `URI`s from Authority Information Access (`1.3.6.1.5.5.7.1.1` / `ocsp`).
    pub ocsp_urls: Vec<String>,
    /// `CRL` `URI`s from `CRL` Distribution Points (`2.5.29.31`).
    pub crl_urls: Vec<String>,
}

/// Extracts `AIA` (`1.3.6.1.5.5.7.1.1`) and `CRL` Distribution Points (`2.5.29.31`) `URI`s from
/// `certificate`.
#[must_use]
pub fn extract_certificate_locations(certificate: &Certificate) -> CertificateLocations {
    CertificateLocations {
        ca_issuers: certificate.issuer_locations().to_vec(),
        ocsp_urls: certificate.ocsp_locations().to_vec(),
        crl_urls: certificate.revocation_list_locations().to_vec(),
    }
}

/// Validation evidence collected by [`AiaValidationSource::collect_for_certificate`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct FetchedValidationData {
    /// Issuer certificates fetched via `AIA` `caIssuers` (excluding the starting leaf).
    pub issuer_certificates: Vec<Certificate>,
    /// Raw `DER`-encoded `CRL` responses fetched from `CRL` distribution points.
    pub crls: Vec<Vec<u8>>,
    /// Raw `DER`-encoded `OCSP` responses fetched from `AIA` `OCSP` responders.
    pub ocsp_responses: Vec<Vec<u8>>,
    /// Distinct `URL`s successfully contacted during collection.
    pub visited_urls: Vec<String>,
}

#[derive(Debug, Default)]
struct AiaState {
    visited_urls: HashSet<String>,
    request_count: usize,
}

/// [`ValidationSource`] that fetches issuer certificates, `CRL`s, and `OCSP` responses through an
/// [`HttpFetcher`] with bounded retries, request limits, host filtering, and cycle protection.
pub struct AiaValidationSource<F: HttpFetcher> {
    fetcher: F,
    config: AiaFetchConfig,
    state: Mutex<AiaState>,
}

impl<F: HttpFetcher + fmt::Debug> fmt::Debug for AiaValidationSource<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiaValidationSource")
            .field("fetcher", &self.fetcher)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<F: HttpFetcher> AiaValidationSource<F> {
    /// Creates a new `AIA`/`OCSP`/`CRL` validation source with default [`AiaFetchConfig`].
    #[must_use]
    pub fn new(fetcher: F) -> Self {
        Self::with_config(fetcher, AiaFetchConfig::default())
    }

    /// Creates a new `AIA`/`OCSP`/`CRL` validation source with explicit [`AiaFetchConfig`].
    #[must_use]
    pub fn with_config(fetcher: F, config: AiaFetchConfig) -> Self {
        Self {
            fetcher,
            config,
            state: Mutex::new(AiaState::default()),
        }
    }

    /// Returns a reference to the underlying [`HttpFetcher`].
    #[must_use]
    pub const fn fetcher(&self) -> &F {
        &self.fetcher
    }

    /// Clears the visited-`URL` cycle guard and resets the request counter.
    pub fn reset_state(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.visited_urls.clear();
            guard.request_count = 0;
        }
    }

    /// Walks `AIA` `caIssuers`, `CRL` distribution points, and `OCSP` responders starting from
    /// `leaf`, guarding against circular `AIA` references and excessive chain depth.
    #[must_use]
    pub fn collect_for_certificate(&self, leaf: &Certificate) -> FetchedValidationData {
        let mut out = FetchedValidationData::default();
        let mut seen_certs: HashSet<Vec<u8>> = HashSet::new();
        let mut queue: Vec<Certificate> = vec![leaf.clone()];
        seen_certs.insert(leaf.der().to_vec());

        let mut depth = 0usize;
        while let Some(current) = queue.pop() {
            let locations = extract_certificate_locations(&current);
            let mut direct_issuer: Option<Certificate> = None;

            for url in &locations.ca_issuers {
                if depth >= self.config.max_chain_depth {
                    break;
                }
                let req = ValidationRequest::IssuerCertificate { url: url.clone() };
                if let Ok(body) = self.fetch(&req) {
                    if !out.visited_urls.contains(url) {
                        out.visited_urls.push(url.clone());
                    }
                    let parsed = parse_certificates_from_response(&body);
                    for issuer in parsed {
                        if direct_issuer.is_none() {
                            direct_issuer = Some(issuer.clone());
                        }
                        if seen_certs.insert(issuer.der().to_vec()) {
                            out.issuer_certificates.push(issuer.clone());
                            if !issuer.is_self_issued() && depth + 1 < self.config.max_chain_depth {
                                queue.push(issuer);
                            }
                        }
                    }
                }
            }

            for url in &locations.crl_urls {
                let req = ValidationRequest::RevocationList { url: url.clone() };
                if let Ok(body) = self.fetch(&req) {
                    if !out.visited_urls.contains(url) {
                        out.visited_urls.push(url.clone());
                    }
                    if !body.is_empty() {
                        out.crls.push(body);
                    }
                }
            }

            if let Some(issuer) = direct_issuer.as_ref()
                && let Some(ocsp_req_der) = build_ocsp_request_der(&current, issuer)
            {
                for url in &locations.ocsp_urls {
                    let req = ValidationRequest::Ocsp {
                        url: url.clone(),
                        request: ocsp_req_der.clone(),
                    };
                    if let Ok(body) = self.fetch(&req) {
                        if !out.visited_urls.contains(url) {
                            out.visited_urls.push(url.clone());
                        }
                        if !body.is_empty() {
                            out.ocsp_responses.push(body);
                        }
                    }
                }
            }

            depth += 1;
        }

        out
    }

    fn validate_url(&self, url: &str) -> Result<(), ExternalError> {
        let rest = if let Some(after) = url.strip_prefix("https://") {
            after
        } else if let Some(after) = url.strip_prefix("http://") {
            if self.config.scheme_policy == HttpSchemePolicy::HttpsOnly {
                return Err("HTTP URL rejected by HttpsOnly scheme policy".into());
            }
            after
        } else {
            return Err("unsupported URL scheme for validation fetch".into());
        };

        let authority = rest.split('/').next().unwrap_or_default();
        let host = extract_host(authority);
        if host.is_empty() {
            return Err("missing host in validation URL".into());
        }
        if self.config.private_hosts == PrivateHostPolicy::DenyPrivateHosts && is_private_host(host)
        {
            return Err(format!("refused to contact private or loopback host '{host}'").into());
        }
        Ok(())
    }

    fn record_attempt(
        &self,
        cache_key: &str,
        enforce_cycle_guard: bool,
    ) -> Result<(), ExternalError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| -> ExternalError { "validation state lock poisoned".into() })?;
        if enforce_cycle_guard && guard.visited_urls.contains(cache_key) {
            return Err(format!("cycle detected: already fetched '{cache_key}'").into());
        }
        if guard.request_count >= self.config.max_requests {
            return Err("validation request limit exceeded".into());
        }
        guard.request_count += 1;
        if enforce_cycle_guard {
            guard.visited_urls.insert(cache_key.to_owned());
        }
        Ok(())
    }

    fn fetch_with_retries<T, Op>(&self, mut op: Op) -> Result<T, ExternalError>
    where
        Op: FnMut() -> Result<T, ExternalError>,
    {
        let mut last_error: Option<ExternalError> = None;
        for _ in 0..=self.config.max_retries {
            match op() {
                Ok(value) => return Ok(value),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.unwrap_or_else(|| "validation fetch failed".into()))
    }
}

impl<F: HttpFetcher> ValidationSource for AiaValidationSource<F> {
    fn fetch(&self, request: &ValidationRequest) -> Result<Vec<u8>, ExternalError> {
        match request {
            ValidationRequest::IssuerCertificate { url } => {
                self.validate_url(url)?;
                self.record_attempt(&format!("issuer:{url}"), true)?;
                self.fetch_with_retries(|| self.fetcher.get(url))
            }
            ValidationRequest::RevocationList { url } => {
                self.validate_url(url)?;
                self.record_attempt(&format!("crl:{url}"), true)?;
                self.fetch_with_retries(|| self.fetcher.get(url))
            }
            ValidationRequest::Ocsp { url, request: body } => {
                self.validate_url(url)?;
                // Different certificates can query the same OCSP responder URL, so budget-limit
                // without marking the URL globally cyclic.
                self.record_attempt(url, false)?;
                self.fetch_with_retries(|| {
                    self.fetcher
                        .post(url, "application/ocsp-request", body.as_slice())
                })
            }
        }
    }
}

fn parse_certificates_from_response(body: &[u8]) -> Vec<Certificate> {
    if body.trim_ascii_start().starts_with(b"-----") {
        return Certificate::all_from_pem(body);
    }
    if let Ok(cert) = Certificate::from_bytes(body) {
        return vec![cert];
    }
    Vec::new()
}

fn extract_host(authority: &str) -> &str {
    let without_user = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    if let Some(bracketed) = without_user.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        without_user.split(':').next().unwrap_or_default()
    }
}

fn is_private_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "::1"
        || lower == "::"
        || lower.starts_with("fe80:")
        || lower.starts_with("fc")
        || lower.starts_with("fd")
    {
        return true;
    }
    let mut octets = [0u8; 4];
    let mut parts = lower.split('.');
    for slot in &mut octets {
        let Some(part) = parts.next() else {
            return false;
        };
        let Ok(val) = part.parse::<u8>() else {
            return false;
        };
        *slot = val;
    }
    if parts.next().is_some() {
        return false;
    }
    matches!(
        octets,
        [0, ..] | [10, ..] | [127, ..] | [169, 254, ..] | [172, 16..=31, ..] | [192, 168, ..]
    )
}

/// Builds a minimal `RFC 6960` `DER`-encoded `OCSPRequest` using `SHA-256` `CertID`.
fn build_ocsp_request_der(subject: &Certificate, issuer: &Certificate) -> Option<Vec<u8>> {
    let subject_tbs = extract_tbs_fields(subject.der())?;
    let issuer_tbs = extract_tbs_fields(issuer.der())?;

    let issuer_name_hash = sha256(issuer_tbs.subject_raw);
    let issuer_key_hash = sha256(issuer_tbs.spki_bit_string);

    // SHA-256 AlgorithmIdentifier with NULL parameters (RFC 6960 / RFC 5280).
    let sha256_alg = der_sequence(&[&der_oid(OID_SHA256), &der_tlv(0x05, &[])]);
    let cert_id = der_sequence(&[
        &sha256_alg,
        &der_tlv(0x04, &issuer_name_hash),
        &der_tlv(0x04, &issuer_key_hash),
        &der_tlv(0x02, subject_tbs.serial_content),
    ]);
    let single_request = der_sequence(&[&cert_id]);
    let request_list = der_sequence(&[&single_request]);
    let tbs_request = der_sequence(&[&request_list]);
    Some(der_sequence(&[&tbs_request]))
}

struct TbsFields<'a> {
    serial_content: &'a [u8],
    issuer_raw: &'a [u8],
    subject_raw: &'a [u8],
    spki_bit_string: &'a [u8],
}

fn extract_tbs_fields(cert_der: &[u8]) -> Option<TbsFields<'_>> {
    let (cert_elem, _) = der_parse(cert_der)?;
    if cert_elem.tag != 0x30 {
        return None;
    }
    let (tbs_elem, _) = der_parse(cert_elem.content)?;
    if tbs_elem.tag != 0x30 {
        return None;
    }
    let mut cur = tbs_elem.content;
    let (first, rest) = der_parse(cur)?;
    cur = if first.tag == 0xA0 { rest } else { cur };

    let (serial, cur) = der_parse(cur)?;
    if serial.tag != 0x02 {
        return None;
    }
    let (_sig_alg, cur) = der_parse(cur)?;
    let (issuer, cur) = der_parse(cur)?;
    let (_validity, cur) = der_parse(cur)?;
    let (subject, cur) = der_parse(cur)?;
    let (spki, _) = der_parse(cur)?;
    if spki.tag != 0x30 {
        return None;
    }
    let (_spki_alg, spki_rest) = der_parse(spki.content)?;
    let (bit_string, _) = der_parse(spki_rest)?;
    if bit_string.tag != 0x03 || bit_string.content.is_empty() || bit_string.content[0] != 0 {
        return None;
    }

    Some(TbsFields {
        serial_content: serial.content,
        issuer_raw: issuer.raw,
        subject_raw: subject.raw,
        spki_bit_string: &bit_string.content[1..],
    })
}

// =========================================================================
// Safe External / Hardware Signer Bridge (E-56)
// =========================================================================

/// Request passed to an [`ExternalSignBackend`] to sign a precomputed message digest.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExternalSignRequest {
    /// Precomputed digest bytes to sign.
    pub digest: Vec<u8>,
    /// Signature algorithm requested by the caller.
    pub algorithm: SignatureAlgorithm,
    /// Opaque key identifier, `PKCS#11` label, or `CNG` container name.
    pub key_id: String,
}

/// Backend trait for hardware tokens, smart cards, `PKCS#11`, `CNG`, or remote `HSM` services.
pub trait ExternalSignBackend: Send + Sync {
    /// Signs `request.digest` with the key identified by `request.key_id`.
    ///
    /// # Errors
    ///
    /// Fails if the external device, helper process, or remote service rejects the operation.
    fn sign_digest(&self, request: &ExternalSignRequest) -> Result<Vec<u8>, ExternalError>;
}

/// [`Signer`] implementation delegating private-key operations to an [`ExternalSignBackend`].
pub struct ExternalSigner<B: ExternalSignBackend> {
    backend: B,
    certificates: Vec<Certificate>,
    algorithm: SignatureAlgorithm,
    key_id: String,
}

impl<B: ExternalSignBackend> fmt::Debug for ExternalSigner<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalSigner")
            .field("certificates", &self.certificates)
            .field("algorithm", &self.algorithm)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl<B: ExternalSignBackend> ExternalSigner<B> {
    /// Constructs a new external signer backed by `backend`.
    ///
    /// `certificates` must begin with the signer's leaf certificate, optionally followed by
    /// intermediate issuer certificates.
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::InvalidInput`] if `certificates` is empty or `algorithm` uses
    /// `SHA-1`.
    pub fn new(
        backend: B,
        certificates: Vec<Certificate>,
        algorithm: SignatureAlgorithm,
        key_id: impl Into<String>,
    ) -> Result<Self, ProtectError> {
        if certificates.is_empty() {
            return Err(ProtectError::InvalidInput(
                "external signer requires at least one certificate",
            ));
        }
        if algorithm.digest() == DigestAlgorithm::Sha1 {
            return Err(ProtectError::InvalidInput(
                "external signer rejects weak SHA-1 digest algorithm",
            ));
        }
        Ok(Self {
            backend,
            certificates,
            algorithm,
            key_id: key_id.into(),
        })
    }

    /// Returns the opaque key identifier sent to the backend.
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }
}

impl<B: ExternalSignBackend> Signer for ExternalSigner<B> {
    fn certificates(&self) -> &[Certificate] {
        &self.certificates
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        self.algorithm
    }

    fn sign(&self, digest: &[u8]) -> Result<Vec<u8>, ExternalError> {
        let request = ExternalSignRequest {
            digest: digest.to_vec(),
            algorithm: self.algorithm,
            key_id: self.key_id.clone(),
        };
        self.backend.sign_digest(&request)
    }
}

/// Wire framing used by [`CommandSignerBackend`] over `stdin`/`stdout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum CommandIoFormat {
    /// Writes `<key_id> <algorithm> <hex_digest>\n` to `stdin` and reads hex signature bytes from
    /// `stdout`.
    #[default]
    HexLine,
    /// Writes raw digest bytes to `stdin` and reads raw signature bytes from `stdout`.
    RawBinary,
}

/// [`ExternalSignBackend`] that invokes a user-configured `PKCS#11`, `CNG`, or `HSM` helper
/// binary over `stdin`/`stdout` with zero `unsafe` code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSignerBackend {
    program: PathBuf,
    args: Vec<String>,
    io_format: CommandIoFormat,
}

impl CommandSignerBackend {
    /// Creates a command signer backend pointing to `program`.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            io_format: CommandIoFormat::HexLine,
        }
    }

    /// Appends fixed command-line arguments passed to the helper executable.
    #[must_use]
    pub fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    /// Configures the `stdin`/`stdout` framing format.
    #[must_use]
    pub const fn with_format(mut self, io_format: CommandIoFormat) -> Self {
        self.io_format = io_format;
        self
    }
}

impl ExternalSignBackend for CommandSignerBackend {
    fn sign_digest(&self, request: &ExternalSignRequest) -> Result<Vec<u8>, ExternalError> {
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .env("RUPDF_SIGN_KEY_ID", &request.key_id)
            .env("RUPDF_SIGN_ALGORITHM", algorithm_label(request.algorithm))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            match self.io_format {
                CommandIoFormat::HexLine => {
                    let line = format!(
                        "{} {} {}\n",
                        request.key_id,
                        algorithm_label(request.algorithm),
                        encode_hex(&request.digest),
                    );
                    stdin.write_all(line.as_bytes())?;
                }
                CommandIoFormat::RawBinary => {
                    stdin.write_all(&request.digest)?;
                }
            }
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "external signer helper failed ({}): {}",
                output.status,
                stderr.trim()
            )
            .into());
        }

        match self.io_format {
            CommandIoFormat::HexLine => {
                let text = String::from_utf8(output.stdout)?;
                decode_hex(text.trim())
                    .ok_or_else(|| "external signer helper returned invalid hex signature".into())
            }
            CommandIoFormat::RawBinary => {
                if output.stdout.is_empty() {
                    return Err("external signer helper returned empty signature".into());
                }
                Ok(output.stdout)
            }
        }
    }
}

fn algorithm_label(algorithm: SignatureAlgorithm) -> String {
    let kind = match algorithm {
        SignatureAlgorithm::RsaPkcs1(_) => "rsa-pkcs1",
        SignatureAlgorithm::RsaPss(_) => "rsa-pss",
        SignatureAlgorithm::Ecdsa(_) => "ecdsa",
    };
    format!(
        "{kind}-{}",
        algorithm.digest().pdf_name().to_ascii_lowercase()
    )
}

// =========================================================================
// Pure-Rust Ed25519 (RFC 8032 / RFC 8419) (E-58)
// =========================================================================

/// Dotted-decimal `OID` string for `Ed25519` (`RFC 8410` / `RFC 8419`).
pub const ED25519_OID: &str = "1.3.101.112";

/// `DER`-encoded `OID` value octets for `Ed25519` (`1.3.101.112`).
pub const ED25519_OID_DER: &[u8] = &[0x2B, 0x65, 0x70];

/// `Ed25519` public key (32-byte compressed Edwards `y`-coordinate with `x` sign bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ed25519PublicKey([u8; 32]);

impl Ed25519PublicKey {
    /// Parses and validates a 32-byte compressed `Ed25519` public key point.
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::InvalidInput`] if `bytes` is not a canonical point on `edwards25519`.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, ProtectError> {
        EdPoint::from_bytes(&bytes).ok_or(ProtectError::InvalidInput(
            "invalid Ed25519 public key encoding",
        ))?;
        Ok(Self(bytes))
    }

    /// Returns the raw 32-byte compressed public key encoding.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Verifies an `RFC 8032` `Ed25519` signature over `message`.
    #[must_use]
    pub fn verify(&self, message: &[u8], signature: &[u8; 64]) -> bool {
        ed25519_verify(&self.0, message, signature)
    }
}

/// Pure-Rust `RFC 8032` `Ed25519` signing keypair.
#[derive(Clone, PartialEq, Eq)]
pub struct Ed25519Keypair {
    seed: [u8; 32],
    public_key: Ed25519PublicKey,
}

impl fmt::Debug for Ed25519Keypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ed25519Keypair")
            .field("public_key", &encode_hex(&self.public_key.0))
            .finish_non_exhaustive()
    }
}

impl Ed25519Keypair {
    /// Derives an `Ed25519` keypair from a 32-byte private seed per `RFC 8032` Section 5.1.5.
    #[must_use]
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let (scalar, _) = expand_secret(&seed);
        let public = curve_constants().base.scalar_mul(&scalar).to_bytes();
        Self {
            seed,
            public_key: Ed25519PublicKey(public),
        }
    }

    /// Returns the 32-byte private seed.
    #[must_use]
    pub const fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    /// Returns the derived [`Ed25519PublicKey`].
    #[must_use]
    pub const fn public_key(&self) -> Ed25519PublicKey {
        self.public_key
    }

    /// Signs `message` using deterministic `RFC 8032` `Ed25519`.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        ed25519_sign(self, message)
    }
}

/// Computes a deterministic 64-byte `RFC 8032` `Ed25519` signature over `message`.
#[must_use]
pub fn ed25519_sign(keypair: &Ed25519Keypair, message: &[u8]) -> [u8; 64] {
    let (scalar, prefix) = expand_secret(&keypair.seed);
    let base = &curve_constants().base;

    let mut r_input = Vec::with_capacity(32 + message.len());
    r_input.extend_from_slice(&prefix);
    r_input.extend_from_slice(message);
    let r_digest = sha512(&r_input);
    let r = scalar_reduce_64(&r_digest);

    let r_point = base.scalar_mul(&r);
    let r_bytes = r_point.to_bytes();

    let mut k_input = Vec::with_capacity(64 + message.len());
    k_input.extend_from_slice(&r_bytes);
    k_input.extend_from_slice(keypair.public_key.as_bytes());
    k_input.extend_from_slice(message);
    let k_digest = sha512(&k_input);
    let k = scalar_reduce_64(&k_digest);

    let s = scalar_mul_add(&k, &scalar, &r);

    let mut signature = [0u8; 64];
    signature[..32].copy_from_slice(&r_bytes);
    signature[32..].copy_from_slice(&s);
    signature
}

/// Verifies a 64-byte `RFC 8032` `Ed25519` signature over `message` against `public_key`.
#[must_use]
pub fn ed25519_verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let Some(a_point) = EdPoint::from_bytes(public_key) else {
        return false;
    };
    let mut r_bytes = [0u8; 32];
    r_bytes.copy_from_slice(&signature[..32]);
    let Some(r_point) = EdPoint::from_bytes(&r_bytes) else {
        return false;
    };
    let mut s_bytes = [0u8; 32];
    s_bytes.copy_from_slice(&signature[32..]);
    if !scalar_is_canonical(&s_bytes) {
        return false;
    }

    let mut k_input = Vec::with_capacity(64 + message.len());
    k_input.extend_from_slice(&r_bytes);
    k_input.extend_from_slice(public_key);
    k_input.extend_from_slice(message);
    let k_digest = sha512(&k_input);
    let k = scalar_reduce_64(&k_digest);

    let lhs = curve_constants().base.scalar_mul(&s_bytes);
    let rhs = r_point.add(&a_point.scalar_mul(&k));
    lhs.mul_by_8().equals(&rhs.mul_by_8())
}

fn expand_secret(seed: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let digest = sha512(seed);
    let mut scalar = [0u8; 32];
    scalar.copy_from_slice(&digest[..32]);
    scalar[0] &= 0xF8;
    scalar[31] &= 0x7F;
    scalar[31] |= 0x40;

    let mut prefix = [0u8; 32];
    prefix.copy_from_slice(&digest[32..]);
    (scalar, prefix)
}

/// `Ed25519` `CMS` signer supporting `RFC 8419` `SignedData` (`OID` `1.3.101.112`) and implementing
/// [`Signer`].
pub struct Ed25519CmsSigner {
    keypair: Ed25519Keypair,
    certificates: Vec<Certificate>,
}

impl fmt::Debug for Ed25519CmsSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ed25519CmsSigner")
            .field("keypair", &self.keypair)
            .field("certificates", &self.certificates)
            .finish()
    }
}

impl Ed25519CmsSigner {
    /// Creates an `Ed25519` `CMS` signer with a caller-supplied certificate chain.
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::InvalidInput`] if `certificates` is empty.
    pub fn new(
        keypair: Ed25519Keypair,
        certificates: Vec<Certificate>,
    ) -> Result<Self, ProtectError> {
        if certificates.is_empty() {
            return Err(ProtectError::InvalidInput(
                "Ed25519 CMS signer requires at least one certificate",
            ));
        }
        Ok(Self {
            keypair,
            certificates,
        })
    }

    /// Creates an `Ed25519` `CMS` signer with a freshly generated self-signed `X.509` v3
    /// certificate (`RFC 8410` `OID` `1.3.101.112`).
    ///
    /// # Errors
    ///
    /// Fails if the self-signed certificate cannot be constructed.
    pub fn self_signed(
        keypair: Ed25519Keypair,
        common_name: &str,
        not_before: i64,
        not_after: i64,
    ) -> Result<Self, ProtectError> {
        let cert = build_ed25519_certificate(&keypair, common_name, not_before, not_after)?;
        Ok(Self {
            keypair,
            certificates: vec![cert],
        })
    }

    /// Returns the underlying [`Ed25519Keypair`].
    #[must_use]
    pub const fn keypair(&self) -> &Ed25519Keypair {
        &self.keypair
    }

    /// Produces a detached `RFC 8419` `CMS` `SignedData` `DER` message for `content` using
    /// `SHA-512` and `Ed25519` (`OID` `1.3.101.112`).
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::InvalidInput`] if the signer's leaf certificate cannot be inspected.
    pub fn sign_cms(&self, content: &[u8]) -> Result<Vec<u8>, ProtectError> {
        let leaf = self
            .certificates
            .first()
            .ok_or(ProtectError::InvalidInput("missing signer certificate"))?;
        let tbs = extract_tbs_fields(leaf.der())
            .ok_or(ProtectError::InvalidInput("invalid signer certificate DER"))?;

        let content_digest = sha512(content);
        let sha512_alg = der_sequence(&[&der_oid(OID_SHA512)]);
        let ed25519_alg = der_sequence(&[&der_oid(ED25519_OID_DER)]);

        let attr_content_type = der_sequence(&[
            &der_oid(OID_CONTENT_TYPE),
            &der_tlv(0x31, &der_oid(OID_DATA)),
        ]);
        let attr_message_digest = der_sequence(&[
            &der_oid(OID_MESSAGE_DIGEST),
            &der_tlv(0x31, &der_tlv(0x04, &content_digest)),
        ]);

        // DER SET OF orders elements lexicographically by raw encoded bytes.
        let mut attrs = vec![attr_content_type, attr_message_digest];
        attrs.sort();
        let mut attrs_body = Vec::new();
        for attr in &attrs {
            attrs_body.extend_from_slice(attr);
        }

        // RFC 8419 Section 3.2: sign the DER SET OF signedAttrs directly with Ed25519.
        let signed_attrs_for_sig = der_tlv(0x31, &attrs_body);
        let signature = ed25519_sign(&self.keypair, &signed_attrs_for_sig);
        let signed_attrs_implicit = der_tlv(0xA0, &attrs_body);

        let sid = der_sequence(&[tbs.issuer_raw, &der_tlv(0x02, tbs.serial_content)]);
        let signer_info = der_sequence(&[
            &der_integer(&[1]),
            &sid,
            &sha512_alg,
            &signed_attrs_implicit,
            &ed25519_alg,
            &der_tlv(0x04, &signature),
        ]);

        let mut certs_body = Vec::new();
        for cert in &self.certificates {
            certs_body.extend_from_slice(cert.der());
        }

        let encap_content = der_sequence(&[&der_oid(OID_DATA)]);
        let signed_data = der_sequence(&[
            &der_integer(&[1]),
            &der_tlv(0x31, &sha512_alg),
            &encap_content,
            &der_tlv(0xA0, &certs_body),
            &der_tlv(0x31, &signer_info),
        ]);

        Ok(der_sequence(&[
            &der_oid(OID_SIGNED_DATA),
            &der_tlv(0xA0, &signed_data),
        ]))
    }
}

impl Signer for Ed25519CmsSigner {
    fn certificates(&self) -> &[Certificate] {
        &self.certificates
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        // PureEdDSA uses SHA-512 per RFC 8419; map to the SHA-512 variant in SignatureAlgorithm.
        SignatureAlgorithm::Ecdsa(DigestAlgorithm::Sha512)
    }

    fn sign(&self, digest: &[u8]) -> Result<Vec<u8>, ExternalError> {
        Ok(ed25519_sign(&self.keypair, digest).to_vec())
    }
}

/// Verifies a detached `RFC 8419` `Ed25519` (`OID` `1.3.101.112`) `CMS` `SignedData` payload
/// against `content` and `public_key`.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `cms_der` is not a well-formed `CMS` `SignedData`
/// message.
pub fn verify_ed25519_cms(
    cms_der: &[u8],
    content: &[u8],
    public_key: &Ed25519PublicKey,
) -> Result<SignatureCheck, ProtectError> {
    const MALFORMED: ProtectError = ProtectError::InvalidInput("malformed Ed25519 CMS SignedData");

    let (content_info, _) = der_parse(cms_der).ok_or(MALFORMED)?;
    if content_info.tag != 0x30 {
        return Err(MALFORMED);
    }
    let (oid_elem, rest) = der_parse(content_info.content).ok_or(MALFORMED)?;
    if oid_elem.tag != 0x06 || oid_elem.content != OID_SIGNED_DATA {
        return Err(MALFORMED);
    }
    let (ctx0, _) = der_parse(rest).ok_or(MALFORMED)?;
    if ctx0.tag != 0xA0 {
        return Err(MALFORMED);
    }
    let (signed_data, _) = der_parse(ctx0.content).ok_or(MALFORMED)?;
    if signed_data.tag != 0x30 {
        return Err(MALFORMED);
    }

    // Walk SignedData fields: version, digestAlgorithms, encapContentInfo, [0] certs, [1] crls, signerInfos.
    let mut cur = signed_data.content;
    let (_version, next) = der_parse(cur).ok_or(MALFORMED)?;
    cur = next;
    let (_digest_algs, next) = der_parse(cur).ok_or(MALFORMED)?;
    cur = next;
    let (_encap, next) = der_parse(cur).ok_or(MALFORMED)?;
    cur = next;

    let mut signer_infos_set = None;
    while !cur.is_empty() {
        let (elem, next) = der_parse(cur).ok_or(MALFORMED)?;
        cur = next;
        if elem.tag == 0x31 {
            signer_infos_set = Some(elem);
            break;
        }
    }
    let signer_infos = signer_infos_set.ok_or(MALFORMED)?;
    let (signer_info, _) = der_parse(signer_infos.content).ok_or(MALFORMED)?;
    if signer_info.tag != 0x30 {
        return Err(MALFORMED);
    }

    // SignerInfo: version, sid, digestAlgorithm, [0] signedAttrs, signatureAlgorithm, signature.
    let mut si = signer_info.content;
    let (_si_ver, next) = der_parse(si).ok_or(MALFORMED)?;
    si = next;
    let (_sid, next) = der_parse(si).ok_or(MALFORMED)?;
    si = next;
    let (digest_alg, next) = der_parse(si).ok_or(MALFORMED)?;
    si = next;
    let (digest_oid, _) = der_parse(digest_alg.content).ok_or(MALFORMED)?;
    if digest_oid.tag != 0x06 || digest_oid.content != OID_SHA512 {
        return Ok(SignatureCheck::Unsupported);
    }

    let (next_elem, after_next) = der_parse(si).ok_or(MALFORMED)?;
    let (signed_attrs_content, sig_alg_elem, after_sig_alg) = if next_elem.tag == 0xA0 {
        let (sig_alg, after_alg) = der_parse(after_next).ok_or(MALFORMED)?;
        (Some(next_elem.content), sig_alg, after_alg)
    } else {
        (None, next_elem, after_next)
    };

    let (sig_oid, _) = der_parse(sig_alg_elem.content).ok_or(MALFORMED)?;
    if sig_oid.tag != 0x06 || sig_oid.content != ED25519_OID_DER {
        return Ok(SignatureCheck::Unsupported);
    }

    let (sig_octets, _) = der_parse(after_sig_alg).ok_or(MALFORMED)?;
    if sig_octets.tag != 0x04 || sig_octets.content.len() != 64 {
        return Ok(SignatureCheck::Invalid);
    }
    let mut sig_array = [0u8; 64];
    sig_array.copy_from_slice(sig_octets.content);

    if let Some(attrs_body) = signed_attrs_content {
        // Verify messageDigest attribute equals SHA-512(content).
        let expected_digest = sha512(content);
        let mut found_digest = false;
        let mut attr_cur = attrs_body;
        while !attr_cur.is_empty() {
            let (attr, next) = der_parse(attr_cur).ok_or(MALFORMED)?;
            attr_cur = next;
            if attr.tag != 0x30 {
                continue;
            }
            let (attr_oid, attr_rest) = der_parse(attr.content).ok_or(MALFORMED)?;
            if attr_oid.tag == 0x06 && attr_oid.content == OID_MESSAGE_DIGEST {
                let (val_set, _) = der_parse(attr_rest).ok_or(MALFORMED)?;
                let (octets, _) = der_parse(val_set.content).ok_or(MALFORMED)?;
                if octets.tag == 0x04 && constant_time_eq(octets.content, &expected_digest) {
                    found_digest = true;
                } else {
                    return Ok(SignatureCheck::Invalid);
                }
            }
        }
        if !found_digest {
            return Ok(SignatureCheck::Invalid);
        }
        let signed_set = der_tlv(0x31, attrs_body);
        if ed25519_verify(public_key.as_bytes(), &signed_set, &sig_array) {
            Ok(SignatureCheck::Valid)
        } else {
            Ok(SignatureCheck::Invalid)
        }
    } else if ed25519_verify(public_key.as_bytes(), content, &sig_array) {
        Ok(SignatureCheck::Valid)
    } else {
        Ok(SignatureCheck::Invalid)
    }
}

/// Builds a self-signed `X.509` v3 certificate (`RFC 8410`) for an `Ed25519` keypair.
fn build_ed25519_certificate(
    keypair: &Ed25519Keypair,
    common_name: &str,
    not_before: i64,
    not_after: i64,
) -> Result<Certificate, ProtectError> {
    let ed_alg = der_sequence(&[&der_oid(ED25519_OID_DER)]);
    let cn_pair = der_sequence(&[
        &der_oid(OID_COMMON_NAME),
        &der_tlv(0x0C, common_name.as_bytes()),
    ]);
    let name = der_sequence(&[&der_tlv(0x31, &cn_pair)]);

    let validity = der_sequence(&[&der_time(not_before)?, &der_time(not_after)?]);
    let mut spki_bits = Vec::with_capacity(33);
    spki_bits.push(0);
    spki_bits.extend_from_slice(keypair.public_key.as_bytes());
    let spki = der_sequence(&[&ed_alg, &der_tlv(0x03, &spki_bits)]);

    let tbs = der_sequence(&[
        &der_tlv(0xA0, &der_integer(&[2])),
        &der_integer(&[1]),
        &ed_alg,
        &name,
        &validity,
        &name,
        &spki,
    ]);
    let signature = ed25519_sign(keypair, &tbs);
    let mut sig_bits = Vec::with_capacity(65);
    sig_bits.push(0);
    sig_bits.extend_from_slice(&signature);

    let cert_der = der_sequence(&[&tbs, &ed_alg, &der_tlv(0x03, &sig_bits)]);
    Certificate::from_bytes(&cert_der)
}

// =========================================================================
// GF(2^255 - 19), Edwards25519 Point, and Scalar Mod L Arithmetic
// =========================================================================

const LIMB_MASK: u64 = (1u64 << 51) - 1;
const TWO_P0: u64 = 2 * ((1u64 << 51) - 19);
const TWO_PI: u64 = 2 * ((1u64 << 51) - 1);

/// Group order `L = 2^252 + 27742317777372353535851937790883648493` in little-endian `u64` words.
const SCALAR_L: [u64; 4] = [
    0x5812_631A_5CF5_D3ED,
    0x14DE_F9DE_A2F7_9CD6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
];

/// Field element in `GF(2^255 - 19)` represented as five 51-bit little-endian limbs.
#[derive(Debug, Clone, Copy)]
struct Fe([u64; 5]);

impl Fe {
    const ZERO: Self = Self([0, 0, 0, 0, 0]);
    const ONE: Self = Self([1, 0, 0, 0, 0]);

    const fn from_u64(value: u64) -> Self {
        Self([value & LIMB_MASK, value >> 51, 0, 0, 0])
    }

    fn reduce_u64(mut h: [u64; 5]) -> Self {
        for _ in 0..2 {
            let c0 = h[0] >> 51;
            h[0] &= LIMB_MASK;
            h[1] += c0;
            let c1 = h[1] >> 51;
            h[1] &= LIMB_MASK;
            h[2] += c1;
            let c2 = h[2] >> 51;
            h[2] &= LIMB_MASK;
            h[3] += c2;
            let c3 = h[3] >> 51;
            h[3] &= LIMB_MASK;
            h[4] += c3;
            let c4 = h[4] >> 51;
            h[4] &= LIMB_MASK;
            h[0] += c4 * 19;
        }
        let c0 = h[0] >> 51;
        h[0] &= LIMB_MASK;
        h[1] += c0;
        Self(h)
    }

    fn add(self, rhs: Self) -> Self {
        Self::reduce_u64([
            self.0[0] + rhs.0[0],
            self.0[1] + rhs.0[1],
            self.0[2] + rhs.0[2],
            self.0[3] + rhs.0[3],
            self.0[4] + rhs.0[4],
        ])
    }

    fn sub(self, rhs: Self) -> Self {
        Self::reduce_u64([
            self.0[0] + TWO_P0 - rhs.0[0],
            self.0[1] + TWO_PI - rhs.0[1],
            self.0[2] + TWO_PI - rhs.0[2],
            self.0[3] + TWO_PI - rhs.0[3],
            self.0[4] + TWO_PI - rhs.0[4],
        ])
    }

    fn neg(self) -> Self {
        Self::ZERO.sub(self)
    }

    fn mul(self, rhs: Self) -> Self {
        const MASK128: u128 = (1u128 << 51) - 1;
        let a = self.0.map(u128::from);
        let b = rhs.0.map(u128::from);

        let mut t = [
            a[0] * b[0] + 19 * (a[1] * b[4] + a[2] * b[3] + a[3] * b[2] + a[4] * b[1]),
            a[0] * b[1] + a[1] * b[0] + 19 * (a[2] * b[4] + a[3] * b[3] + a[4] * b[2]),
            a[0] * b[2] + a[1] * b[1] + a[2] * b[0] + 19 * (a[3] * b[4] + a[4] * b[3]),
            a[0] * b[3] + a[1] * b[2] + a[2] * b[1] + a[3] * b[0] + 19 * (a[4] * b[4]),
            a[0] * b[4] + a[1] * b[3] + a[2] * b[2] + a[3] * b[1] + a[4] * b[0],
        ];

        for _ in 0..2 {
            t[1] += t[0] >> 51;
            t[0] &= MASK128;
            t[2] += t[1] >> 51;
            t[1] &= MASK128;
            t[3] += t[2] >> 51;
            t[2] &= MASK128;
            t[4] += t[3] >> 51;
            t[3] &= MASK128;
            let c = t[4] >> 51;
            t[4] &= MASK128;
            t[0] += c * 19;
        }
        t[1] += t[0] >> 51;
        t[0] &= MASK128;

        Self([
            t[0] as u64,
            t[1] as u64,
            t[2] as u64,
            t[3] as u64,
            t[4] as u64,
        ])
    }

    fn square(self) -> Self {
        self.mul(self)
    }

    fn pow_u255(self, exp: [u64; 4]) -> Self {
        let mut acc = Self::ONE;
        for bit_idx in (0..255).rev() {
            acc = acc.square();
            let bit = (exp[bit_idx / 64] >> (bit_idx % 64)) & 1;
            if bit == 1 {
                acc = acc.mul(self);
            }
        }
        acc
    }

    fn invert(self) -> Self {
        // p - 2 = 2^255 - 21
        self.pow_u255([
            0xFFFF_FFFF_FFFF_FFEB,
            u64::MAX,
            u64::MAX,
            0x7FFF_FFFF_FFFF_FFFF,
        ])
    }

    fn conditional_select(a: Self, b: Self, choice: u64) -> Self {
        let mask = 0u64.wrapping_sub(choice & 1);
        Self([
            a.0[0] ^ (mask & (a.0[0] ^ b.0[0])),
            a.0[1] ^ (mask & (a.0[1] ^ b.0[1])),
            a.0[2] ^ (mask & (a.0[2] ^ b.0[2])),
            a.0[3] ^ (mask & (a.0[3] ^ b.0[3])),
            a.0[4] ^ (mask & (a.0[4] ^ b.0[4])),
        ])
    }

    fn to_bytes(self) -> [u8; 32] {
        let mut h = Self::reduce_u64(self.0).0;
        let q = (h[0] + 19) >> 51;
        let q = (h[1] + q) >> 51;
        let q = (h[2] + q) >> 51;
        let q = (h[3] + q) >> 51;
        let q = (h[4] + q) >> 51;

        h[0] += 19 * q;
        let c0 = h[0] >> 51;
        h[0] &= LIMB_MASK;
        h[1] += c0;
        let c1 = h[1] >> 51;
        h[1] &= LIMB_MASK;
        h[2] += c1;
        let c2 = h[2] >> 51;
        h[2] &= LIMB_MASK;
        h[3] += c2;
        let c3 = h[3] >> 51;
        h[3] &= LIMB_MASK;
        h[4] = (h[4] + c3) & LIMB_MASK;

        let w0 = h[0] | (h[1] << 51);
        let w1 = (h[1] >> 13) | (h[2] << 38);
        let w2 = (h[2] >> 26) | (h[3] << 25);
        let w3 = (h[3] >> 39) | (h[4] << 12);

        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&w0.to_le_bytes());
        out[8..16].copy_from_slice(&w1.to_le_bytes());
        out[16..24].copy_from_slice(&w2.to_le_bytes());
        out[24..32].copy_from_slice(&w3.to_le_bytes());
        out
    }

    fn from_bytes_canonical(bytes: &[u8; 32]) -> Option<Self> {
        let mut masked = *bytes;
        masked[31] &= 0x7F;
        let w0 = u64::from_le_bytes(masked[0..8].try_into().ok()?);
        let w1 = u64::from_le_bytes(masked[8..16].try_into().ok()?);
        let w2 = u64::from_le_bytes(masked[16..24].try_into().ok()?);
        let w3 = u64::from_le_bytes(masked[24..32].try_into().ok()?);
        let fe = Self([
            w0 & LIMB_MASK,
            ((w0 >> 51) | (w1 << 13)) & LIMB_MASK,
            ((w1 >> 38) | (w2 << 26)) & LIMB_MASK,
            ((w2 >> 25) | (w3 << 39)) & LIMB_MASK,
            (w3 >> 12) & LIMB_MASK,
        ]);
        (fe.to_bytes() == masked).then_some(fe)
    }

    fn eq_canonical(self, other: Self) -> bool {
        constant_time_eq(&self.to_bytes(), &other.to_bytes())
    }
}

/// Extended twisted Edwards coordinates `(X:Y:Z:T)` on `-x^2 + y^2 = 1 + d*x^2*y^2`.
#[derive(Debug, Clone, Copy)]
struct EdPoint {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

struct CurveConstants {
    d: Fe,
    two_d: Fe,
    sqrt_m1: Fe,
    base: EdPoint,
}

fn curve_constants() -> &'static CurveConstants {
    static CONSTANTS: OnceLock<CurveConstants> = OnceLock::new();
    CONSTANTS.get_or_init(|| {
        let d = Fe::ZERO
            .sub(Fe::from_u64(121_665))
            .mul(Fe::from_u64(121_666).invert());
        let two_d = d.add(d);
        // sqrt(-1) = 2^((p - 1) / 4) = 2^(2^253 - 5) mod p.
        let sqrt_m1 = Fe::from_u64(2).pow_u255([
            0xFFFF_FFFF_FFFF_FFFB,
            u64::MAX,
            u64::MAX,
            0x1FFF_FFFF_FFFF_FFFF,
        ]);
        // Base point y = 4 / 5 mod p, positive (even) x per RFC 8032 Section 5.1.
        let by = Fe::from_u64(4).mul(Fe::from_u64(5).invert());
        let bx = recover_x_from_y(by, 0, d, sqrt_m1).unwrap_or(Fe::ZERO);
        let base = EdPoint {
            x: bx,
            y: by,
            z: Fe::ONE,
            t: bx.mul(by),
        };
        CurveConstants {
            d,
            two_d,
            sqrt_m1,
            base,
        }
    })
}

fn recover_x_from_y(y: Fe, sign: u8, d: Fe, sqrt_m1: Fe) -> Option<Fe> {
    let y2 = y.square();
    let u = y2.sub(Fe::ONE);
    let v = d.mul(y2).add(Fe::ONE);
    let v2 = v.square();
    let v3 = v2.mul(v);
    let v7 = v2.square().mul(v3);

    // (p - 5) / 8 = 2^252 - 3
    let exp = [
        0xFFFF_FFFF_FFFF_FFFD,
        u64::MAX,
        u64::MAX,
        0x0FFF_FFFF_FFFF_FFFF,
    ];
    let x_cand = u.mul(v3).mul(u.mul(v7).pow_u255(exp));
    let check = v.mul(x_cand.square());

    let mut x = if check.eq_canonical(u) {
        x_cand
    } else if check.eq_canonical(u.neg()) {
        x_cand.mul(sqrt_m1)
    } else {
        return None;
    };

    let x_bytes = x.to_bytes();
    let is_zero = constant_time_eq(&x_bytes, &[0u8; 32]);
    if is_zero && sign == 1 {
        return None;
    }
    if (x_bytes[0] & 1) != sign {
        x = x.neg();
    }
    Some(x)
}

impl EdPoint {
    const IDENTITY: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    fn from_bytes(bytes: &[u8; 32]) -> Option<Self> {
        let sign = (bytes[31] >> 7) & 1;
        let y = Fe::from_bytes_canonical(bytes)?;
        let c = curve_constants();
        let x = recover_x_from_y(y, sign, c.d, c.sqrt_m1)?;
        Some(Self {
            x,
            y,
            z: Fe::ONE,
            t: x.mul(y),
        })
    }

    fn to_bytes(self) -> [u8; 32] {
        let z_inv = self.z.invert();
        let x = self.x.mul(z_inv);
        let y = self.y.mul(z_inv);
        let mut out = y.to_bytes();
        let x_bytes = x.to_bytes();
        out[31] |= (x_bytes[0] & 1) << 7;
        out
    }

    /// Unified complete twisted Edwards addition (`RFC 8032` Section 5.1.4).
    fn add(&self, other: &Self) -> Self {
        let a = self.y.sub(self.x).mul(other.y.sub(other.x));
        let b = self.y.add(self.x).mul(other.y.add(other.x));
        let c = self.t.mul(curve_constants().two_d).mul(other.t);
        let d = self.z.add(self.z).mul(other.z);
        let e = b.sub(a);
        let f = d.sub(c);
        let g = d.add(c);
        let h = b.add(a);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    fn conditional_select(a: &Self, b: &Self, choice: u64) -> Self {
        Self {
            x: Fe::conditional_select(a.x, b.x, choice),
            y: Fe::conditional_select(a.y, b.y, choice),
            z: Fe::conditional_select(a.z, b.z, choice),
            t: Fe::conditional_select(a.t, b.t, choice),
        }
    }

    fn scalar_mul(&self, scalar: &[u8; 32]) -> Self {
        let mut acc = Self::IDENTITY;
        for bit_idx in (0..256).rev() {
            acc = acc.add(&acc);
            let bit = u64::from((scalar[bit_idx / 8] >> (bit_idx % 8)) & 1);
            let added = acc.add(self);
            acc = Self::conditional_select(&acc, &added, bit);
        }
        acc
    }

    fn mul_by_8(&self) -> Self {
        let p2 = self.add(self);
        let p4 = p2.add(&p2);
        p4.add(&p4)
    }

    fn equals(&self, other: &Self) -> bool {
        let x_eq = self.x.mul(other.z).eq_canonical(other.x.mul(self.z));
        let y_eq = self.y.mul(other.z).eq_canonical(other.y.mul(self.z));
        x_eq && y_eq
    }
}

fn scalar_from_le_bytes(bytes: &[u8; 32]) -> [u64; 4] {
    let mut words = [0u64; 4];
    for (index, chunk) in bytes.chunks_exact(8).enumerate() {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(chunk);
        words[index] = u64::from_le_bytes(buf);
    }
    words
}

fn scalar_to_le_bytes(words: &[u64; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (index, word) in words.iter().enumerate() {
        out[index * 8..(index + 1) * 8].copy_from_slice(&word.to_le_bytes());
    }
    out
}

fn words_ge(a: &[u64; 4], b: &[u64; 4]) -> bool {
    for idx in (0..4).rev() {
        if a[idx] > b[idx] {
            return true;
        }
        if a[idx] < b[idx] {
            return false;
        }
    }
    true
}

fn words_sub_assign(a: &mut [u64; 4], b: &[u64; 4]) {
    let mut borrow = 0u64;
    for idx in 0..4 {
        let (diff1, b1) = a[idx].overflowing_sub(b[idx]);
        let (diff2, b2) = diff1.overflowing_sub(borrow);
        a[idx] = diff2;
        borrow = u64::from(b1 || b2);
    }
}

fn scalar_is_canonical(bytes: &[u8; 32]) -> bool {
    let words = scalar_from_le_bytes(bytes);
    !words_ge(&words, &SCALAR_L)
}

/// Reduces a 512-bit little-endian integer modulo `SCALAR_L`.
fn scalar_reduce_64(bytes: &[u8; 64]) -> [u8; 32] {
    let mut rem = [0u64; 4];
    for bit_idx in (0..512).rev() {
        let bit = u64::from((bytes[bit_idx / 8] >> (bit_idx % 8)) & 1);
        let carry0 = rem[0] >> 63;
        let carry1 = rem[1] >> 63;
        let carry2 = rem[2] >> 63;
        rem[0] = (rem[0] << 1) | bit;
        rem[1] = (rem[1] << 1) | carry0;
        rem[2] = (rem[2] << 1) | carry1;
        rem[3] = (rem[3] << 1) | carry2;
        if words_ge(&rem, &SCALAR_L) {
            words_sub_assign(&mut rem, &SCALAR_L);
        }
    }
    scalar_to_le_bytes(&rem)
}

/// Computes `(a * b + c) mod SCALAR_L` for 256-bit little-endian scalars.
fn scalar_mul_add(a: &[u8; 32], b: &[u8; 32], c: &[u8; 32]) -> [u8; 32] {
    let aw = scalar_from_le_bytes(a);
    let bw = scalar_from_le_bytes(b);
    let cw = scalar_from_le_bytes(c);

    let mut prod = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let acc = u128::from(aw[i]) * u128::from(bw[j]) + u128::from(prod[i + j]) + carry;
            prod[i + j] = acc as u64;
            carry = acc >> 64;
        }
        prod[i + 4] = carry as u64;
    }

    let mut carry = 0u128;
    for i in 0..4 {
        let acc = u128::from(prod[i]) + u128::from(cw[i]) + carry;
        prod[i] = acc as u64;
        carry = acc >> 64;
    }
    for slot in &mut prod[4..] {
        if carry == 0 {
            break;
        }
        let acc = u128::from(*slot) + carry;
        *slot = acc as u64;
        carry = acc >> 64;
    }

    let mut buf = [0u8; 64];
    for (idx, word) in prod.iter().enumerate() {
        buf[idx * 8..(idx + 1) * 8].copy_from_slice(&word.to_le_bytes());
    }
    scalar_reduce_64(&buf)
}

// =========================================================================
// Minimal Self-Contained DER & Hex Helpers
// =========================================================================

const OID_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01];
const OID_SIGNED_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];
const OID_CONTENT_TYPE: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x03];
const OID_MESSAGE_DIGEST: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x04];
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const OID_SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

struct DerElem<'a> {
    tag: u8,
    content: &'a [u8],
    raw: &'a [u8],
}

fn der_parse(data: &[u8]) -> Option<(DerElem<'_>, &[u8])> {
    let &tag = data.first()?;
    let &len_byte = data.get(1)?;
    let (len, header_len) = if len_byte & 0x80 == 0 {
        (usize::from(len_byte), 2usize)
    } else {
        let count = usize::from(len_byte & 0x7F);
        if count == 0 || count > 4 || data.len() < 2 + count {
            return None;
        }
        let mut len = 0usize;
        for &b in &data[2..2 + count] {
            len = (len << 8) | usize::from(b);
        }
        (len, 2 + count)
    };
    let end = header_len.checked_add(len)?;
    if end > data.len() {
        return None;
    }
    Some((
        DerElem {
            tag,
            content: &data[header_len..end],
            raw: &data[..end],
        },
        &data[end..],
    ))
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        let bytes = (len as u32).to_be_bytes();
        let first = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.push(0x80 | ((4 - first) as u8));
        out.extend_from_slice(&bytes[first..]);
    }
    out.extend_from_slice(content);
    out
}

fn der_sequence(items: &[&[u8]]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x30, &body)
}

fn der_oid(arcs: &[u8]) -> Vec<u8> {
    der_tlv(0x06, arcs)
}

fn der_integer(unsigned_be: &[u8]) -> Vec<u8> {
    let trimmed = unsigned_be
        .iter()
        .position(|&b| b != 0)
        .map_or(&unsigned_be[unsigned_be.len().saturating_sub(1)..], |i| {
            &unsigned_be[i..]
        });
    if trimmed.is_empty() {
        return der_tlv(0x02, &[0]);
    }
    if trimmed[0] & 0x80 != 0 {
        let mut padded = Vec::with_capacity(trimmed.len() + 1);
        padded.push(0);
        padded.extend_from_slice(trimmed);
        der_tlv(0x02, &padded)
    } else {
        der_tlv(0x02, trimmed)
    }
}

fn der_time(unix_seconds: i64) -> Result<Vec<u8>, ProtectError> {
    let date = crate::syntax::PdfDate::from_unix(unix_seconds).ok_or(
        ProtectError::InvalidInput("certificate validity timestamp out of range"),
    )?;
    if (1950..2050).contains(&date.year) {
        let text = format!(
            "{:02}{:02}{:02}{:02}{:02}{:02}Z",
            date.year % 100,
            date.month,
            date.day,
            date.hour,
            date.minute,
            date.second
        );
        Ok(der_tlv(0x17, text.as_bytes()))
    } else {
        let text = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}Z",
            date.year, date.month, date.day, date.hour, date.minute, date.second
        );
        Ok(der_tlv(0x18, text.as_bytes()))
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0F)] as char);
    }
    out
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let filtered: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(filtered.len() / 2);
    for pair in filtered.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}

    assert_shared::<TrustServiceStatus>();
    assert_shared::<LotlPointer>();
    assert_shared::<TrustedService>();
    assert_shared::<TrustServiceProvider>();
    assert_shared::<TrustList>();
    assert_shared::<HttpSchemePolicy>();
    assert_shared::<PrivateHostPolicy>();
    assert_shared::<AiaFetchConfig>();
    assert_shared::<CertificateLocations>();
    assert_shared::<FetchedValidationData>();
    assert_shared::<ExternalSignRequest>();
    assert_shared::<CommandIoFormat>();
    assert_shared::<CommandSignerBackend>();
    assert_shared::<Ed25519PublicKey>();
    assert_shared::<Ed25519Keypair>();
    assert_shared::<Ed25519CmsSigner>();
};

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::protect::sign::testing::{
        NOW, authority, holder, ocsp_response, revocation_list, signer,
    };
    use crate::protect::sign::{
        ByteRangeCoverage, RevisionChange, SignOptions, VerifyOptions, sign_document, verify,
    };
    use crate::protect::testing::{page_file, stream};
    use crate::syntax::write::{WriteMode, WriteOptions, write};
    use crate::syntax::{Dict, Edit, File, ObjRef, Object, OpenOptions, Stream};

    fn encode_base64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(triple & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn hex_32(hex: &str) -> [u8; 32] {
        let bytes = decode_hex(hex).expect("valid hex");
        bytes.try_into().expect("32 bytes")
    }

    fn hex_64(hex: &str) -> [u8; 64] {
        let bytes = decode_hex(hex).expect("valid hex");
        bytes.try_into().expect("64 bytes")
    }

    // -----------------------------------------------------------------
    // E-54: ETSI TS 119 612 Trust List XML Tests
    // -----------------------------------------------------------------

    #[test]
    fn parse_lotl_xml_extracts_pointers_and_filters_withdrawn_services() {
        let root_der = authority().certificate;
        let holder_der = holder().certificate;
        let root_b64 = encode_base64(&root_der);
        let holder_b64 = encode_base64(&holder_der);

        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <TrustServiceStatusList xmlns="http://uri.etsi.org/02231/v2#">
              <SchemeInformation>
                <TSLVersionIdentifier>5</TSLVersionIdentifier>
                <TSLSequenceNumber>314</TSLSequenceNumber>
                <TSLType>http://uri.etsi.org/TrstSvc/TrustedList/TSLType/EUlistofthelists</TSLType>
                <SchemeTerritory>EU</SchemeTerritory>
                <ListIssueDateTime>2026-01-01T00:00:00Z</ListIssueDateTime>
                <NextUpdate><dateTime>2026-07-01T00:00:00Z</dateTime></NextUpdate>
                <PointersToOtherTSL>
                  <OtherTSLPointer>
                    <ServiceDigitalIdentities>
                      <ServiceDigitalIdentity>
                        <DigitalId><X509Certificate>{root_b64}</X509Certificate></DigitalId>
                      </ServiceDigitalIdentity>
                    </ServiceDigitalIdentities>
                    <TSLLocation>https://example.eu/de-tsl.xml</TSLLocation>
                    <AdditionalInformation>
                      <OtherInformation>
                        <SchemeTerritory>DE</SchemeTerritory>
                        <TSLType>http://uri.etsi.org/TrstSvc/TrustedList/TSLType/EUgeneric</TSLType>
                        <MimeType>application/vnd.etsi.tsl+xml</MimeType>
                        <SchemeOperatorName>
                          <Name xml:lang="en">Federal Network Agency</Name>
                        </SchemeOperatorName>
                      </OtherInformation>
                    </AdditionalInformation>
                  </OtherTSLPointer>
                </PointersToOtherTSL>
              </SchemeInformation>
              <TrustServiceProviderList>
                <TrustServiceProvider>
                  <TSPInformation>
                    <TSPName><Name xml:lang="en">Example Qualified TSP</Name></TSPName>
                    <TSPTradeName><Name xml:lang="en">ExampleTrust</Name></TSPTradeName>
                  </TSPInformation>
                  <TSPServices>
                    <TSPService>
                      <ServiceInformation>
                        <ServiceTypeIdentifier>http://uri.etsi.org/TrstSvc/Svctype/CA/QC</ServiceTypeIdentifier>
                        <ServiceName><Name xml:lang="en">Active QCA</Name></ServiceName>
                        <ServiceDigitalIdentity>
                          <DigitalId><X509Certificate>{root_b64}</X509Certificate></DigitalId>
                        </ServiceDigitalIdentity>
                        <ServiceStatus>http://uri.etsi.org/TrstSvc/TrustedList/Svcstatus/granted</ServiceStatus>
                        <StatusStartingTime>2025-01-01T00:00:00Z</StatusStartingTime>
                      </ServiceInformation>
                    </TSPService>
                    <TSPService>
                      <ServiceInformation>
                        <ServiceTypeIdentifier>http://uri.etsi.org/TrstSvc/Svctype/CA/QC</ServiceTypeIdentifier>
                        <ServiceName><Name xml:lang="en">Retired QCA</Name></ServiceName>
                        <ServiceDigitalIdentity>
                          <DigitalId><X509Certificate>{holder_b64}</X509Certificate></DigitalId>
                        </ServiceDigitalIdentity>
                        <ServiceStatus>http://uri.etsi.org/TrstSvc/TrustedList/Svcstatus/withdrawn</ServiceStatus>
                        <StatusStartingTime>2025-06-01T00:00:00Z</StatusStartingTime>
                      </ServiceInformation>
                    </TSPService>
                  </TSPServices>
                </TrustServiceProvider>
              </TrustServiceProviderList>
            </TrustServiceStatusList>"#
        );

        let parsed = parse_trust_list_xml(xml.as_bytes()).expect("valid TSL XML");
        assert_eq!(parsed.tsl_version_identifier, Some(5));
        assert_eq!(parsed.sequence_number, Some(314));
        assert_eq!(parsed.scheme_territory.as_deref(), Some("EU"));
        assert_eq!(parsed.pointers.len(), 1);
        assert_eq!(
            parsed.pointers[0].tsl_location,
            "https://example.eu/de-tsl.xml"
        );
        assert_eq!(parsed.pointers[0].scheme_territory.as_deref(), Some("DE"));
        assert_eq!(parsed.pointers[0].signing_certificates.len(), 1);
        assert_eq!(parsed.providers.len(), 1);
        assert_eq!(parsed.providers[0].services.len(), 2);
        assert_eq!(
            parsed.providers[0].services[0].status,
            TrustServiceStatus::Granted
        );
        assert_eq!(
            parsed.providers[0].services[1].status,
            TrustServiceStatus::Withdrawn
        );

        let trusted = parsed.trusted_certificates();
        assert_eq!(trusted.len(), 1);
        assert_eq!(trusted[0].der(), root_der.as_slice());
        assert_eq!(parsed.all_certificates().len(), 2);
    }

    // -----------------------------------------------------------------
    // E-55: AIA / OCSP / CRL ValidationSource Tests
    // -----------------------------------------------------------------

    struct MockFetcher {
        get_responses: HashMap<String, Vec<u8>>,
        fail_first: AtomicUsize,
        calls: AtomicUsize,
    }

    impl HttpFetcher for MockFetcher {
        fn get(&self, url: &str) -> Result<Vec<u8>, ExternalError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let remaining = self.fail_first.load(Ordering::SeqCst);
            if remaining > 0 {
                self.fail_first.fetch_sub(1, Ordering::SeqCst);
                return Err("transient network error".into());
            }
            self.get_responses
                .get(url)
                .cloned()
                .ok_or_else(|| format!("404 for {url}").into())
        }

        fn post(
            &self,
            _url: &str,
            content_type: &str,
            body: &[u8],
        ) -> Result<Vec<u8>, ExternalError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if content_type != "application/ocsp-request" {
                return Err("wrong content type".into());
            }
            ocsp_response(body, None)
        }
    }

    #[test]
    fn aia_validation_source_retries_guards_cycles_and_blocks_private_hosts() {
        let root_der = authority().certificate;
        let crl_der = revocation_list(99);
        let mut responses = HashMap::new();
        responses.insert(
            "http://ca.example.com/root.cer".to_owned(),
            root_der.clone(),
        );
        responses.insert("http://ca.example.com/list.crl".to_owned(), crl_der.clone());

        let fetcher = MockFetcher {
            get_responses: responses,
            fail_first: AtomicUsize::new(1),
            calls: AtomicUsize::new(0),
        };
        let source = AiaValidationSource::new(fetcher);

        // Private hosts are denied by default.
        let denied = source.fetch(&ValidationRequest::RevocationList {
            url: "http://127.0.0.1/internal.crl".to_owned(),
        });
        assert!(denied.is_err());

        // Succeeds on retry after transient error.
        let issuer = source
            .fetch(&ValidationRequest::IssuerCertificate {
                url: "http://ca.example.com/root.cer".to_owned(),
            })
            .expect("succeeds after retry");
        assert_eq!(issuer, root_der);

        // Second fetch of same issuer URL triggers cycle protection.
        let cycle = source.fetch(&ValidationRequest::IssuerCertificate {
            url: "http://ca.example.com/root.cer".to_owned(),
        });
        assert!(cycle.is_err());

        // CRL fetch succeeds.
        let crl = source
            .fetch(&ValidationRequest::RevocationList {
                url: "http://ca.example.com/list.crl".to_owned(),
            })
            .expect("fetches CRL");
        assert_eq!(crl, crl_der);

        // OCSP request succeeds via POST.
        let leaf_cert = Certificate::from_bytes(&holder().certificate).expect("leaf cert");
        let root_cert = Certificate::from_bytes(&root_der).expect("root cert");
        let ocsp_req = build_ocsp_request_der(&leaf_cert, &root_cert).expect("builds OCSP req");
        let ocsp_resp = source
            .fetch(&ValidationRequest::Ocsp {
                url: "http://ocsp.example.com/".to_owned(),
                request: ocsp_req,
            })
            .expect("fetches OCSP");
        assert!(!ocsp_resp.is_empty());
    }

    // -----------------------------------------------------------------
    // E-56: External Signer Bridge Tests
    // -----------------------------------------------------------------

    struct MockHsmBackend;

    impl ExternalSignBackend for MockHsmBackend {
        fn sign_digest(&self, request: &ExternalSignRequest) -> Result<Vec<u8>, ExternalError> {
            let key_signer = signer();
            assert_eq!(request.key_id, "slot-0-signing");
            key_signer.sign(&request.digest)
        }
    }

    #[test]
    fn external_signer_bridge_signs_and_verifies_pdf() {
        let base_signer = signer();
        let ext = ExternalSigner::new(
            MockHsmBackend,
            base_signer.certificates().to_vec(),
            base_signer.algorithm(),
            "slot-0-signing",
        )
        .expect("constructs external signer");

        let base = page_file(
            "/Resources << /Font << /F1 5 0 R >> >>",
            "BT /F1 12 Tf 10 50 Td (External HSM Test) Tj ET",
            "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
        );
        let signed = sign_document(
            &base,
            &ext,
            &SignOptions {
                signing_time: Some(NOW),
                ..SignOptions::default()
            },
        )
        .expect("signs with external signer");

        let root = Certificate::from_bytes(&authority().certificate).expect("root");
        let reports = verify(
            &signed,
            &VerifyOptions {
                roots: vec![root],
                validation_time: Some(NOW),
                ..VerifyOptions::default()
            },
        )
        .expect("verifies");
        assert_eq!(reports.len(), 1);
        assert!(reports[0].digest_matches);
        assert_eq!(reports[0].signature_check, SignatureCheck::Valid);
    }

    // -----------------------------------------------------------------
    // E-58: Pure-Rust Ed25519 RFC 8032 Vectors & RFC 8419 CMS Tests
    // -----------------------------------------------------------------

    #[test]
    fn ed25519_matches_rfc8032_section_7_1_vectors() {
        // RFC 8032 Section 7.1 TEST 1 (empty message)
        let seed1 = hex_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let expected_pk1 =
            hex_32("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        let expected_sig1 = hex_64(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        );
        let kp1 = Ed25519Keypair::from_seed(seed1);
        assert_eq!(kp1.public_key().as_bytes(), &expected_pk1);
        let sig1 = ed25519_sign(&kp1, b"");
        assert_eq!(sig1, expected_sig1);
        assert!(ed25519_verify(&expected_pk1, b"", &sig1));
        assert!(!ed25519_verify(&expected_pk1, b"x", &sig1));

        // RFC 8032 Section 7.1 TEST 2 (1-byte message 0x72)
        let seed2 = hex_32("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb");
        let expected_pk2 =
            hex_32("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
        let expected_sig2 = hex_64(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        );
        let kp2 = Ed25519Keypair::from_seed(seed2);
        assert_eq!(kp2.public_key().as_bytes(), &expected_pk2);
        let sig2 = ed25519_sign(&kp2, &[0x72]);
        assert_eq!(sig2, expected_sig2);
        assert!(ed25519_verify(&expected_pk2, &[0x72], &sig2));

        // RFC 8032 Section 7.1 TEST 3 (2-byte message 0xaf82)
        let seed3 = hex_32("c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7");
        let expected_pk3 =
            hex_32("fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025");
        let expected_sig3 = hex_64(
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac\
             18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        );
        let kp3 = Ed25519Keypair::from_seed(seed3);
        assert_eq!(kp3.public_key().as_bytes(), &expected_pk3);
        let sig3 = ed25519_sign(&kp3, &[0xAF, 0x82]);
        assert_eq!(sig3, expected_sig3);
        assert!(ed25519_verify(&expected_pk3, &[0xAF, 0x82], &sig3));

        // Reject tampered signature bit.
        let mut tampered = sig3;
        tampered[0] ^= 0x01;
        assert!(!ed25519_verify(&expected_pk3, &[0xAF, 0x82], &tampered));
    }

    #[test]
    fn ed25519_cms_signer_produces_and_verifies_rfc8419_signed_data() {
        let seed = hex_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let kp = Ed25519Keypair::from_seed(seed);
        let cms_signer =
            Ed25519CmsSigner::self_signed(kp.clone(), "Ed25519 Signer", NOW - 3600, NOW + 3600)
                .expect("creates self-signed Ed25519 CMS signer");

        let payload = b"ISO 32000-2 Ed25519 PDF digest payload";
        let cms_der = cms_signer.sign_cms(payload).expect("signs CMS");
        let check = verify_ed25519_cms(&cms_der, payload, &kp.public_key()).expect("verifies CMS");
        assert_eq!(check, SignatureCheck::Valid);

        let bad = verify_ed25519_cms(&cms_der, b"tampered payload", &kp.public_key())
            .expect("verifies tampered CMS");
        assert_eq!(bad, SignatureCheck::Invalid);
    }

    // -----------------------------------------------------------------
    // Gate 20: PDF Signature Attack Vector Verification Suite
    // -----------------------------------------------------------------

    fn verify_with_test_root(file: &File) -> crate::protect::sign::SignatureReport {
        let root = Certificate::from_bytes(&authority().certificate).expect("root");
        let reports = verify(
            file,
            &VerifyOptions {
                roots: vec![root],
                validation_time: Some(NOW),
                ..VerifyOptions::default()
            },
        )
        .expect("verify runs");
        assert_eq!(reports.len(), 1);
        reports.into_iter().next().expect("one report")
    }

    fn sign_for_attack_test(base: &File) -> File {
        sign_document(
            base,
            &signer(),
            &SignOptions {
                signing_time: Some(NOW),
                ..SignOptions::default()
            },
        )
        .expect("signs document")
    }

    fn write_incremental(edited: &File) -> File {
        let bytes = write(
            edited,
            &WriteOptions {
                mode: WriteMode::Incremental,
                ..WriteOptions::default()
            },
        )
        .expect("writes incremental update");
        File::open(Arc::from(bytes), &OpenOptions::default()).expect("reopens attacked PDF")
    }

    #[test]
    fn gate20_attack_1_shadow_xobject_swap_is_detected_as_disallowed() {
        let benign_form = stream(
            "/Type/XObject/Subtype/Form/BBox[0 0 200 100]/Resources<</Font<</F1 7 0 R>>>>",
            "BT /F1 12 Tf 10 50 Td (Pay $10) Tj ET",
        );
        let hidden_form = stream(
            "/Type/XObject/Subtype/Form/BBox[0 0 200 100]/Resources<</Font<</F1 7 0 R>>>>",
            "BT /F1 12 Tf 10 50 Td (Pay $10000) Tj ET",
        );
        let base = page_file(
            "/Resources << /XObject << /Show 5 0 R /Hidden 6 0 R >> >>",
            "q /Show Do Q",
            &format!(
                "5 0 obj {benign_form} endobj\n\
                 6 0 obj {hidden_form} endobj\n\
                 7 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n"
            ),
        );
        let signed = sign_for_attack_test(&base);

        // Incremental shadow attack: swap /Show to point at the pre-signed /Hidden XObject.
        let mut edit = Edit::new(&signed);
        let mut xobjects = Dict::new();
        xobjects.set("Show", ObjRef::new(6, 0));
        xobjects.set("Hidden", ObjRef::new(6, 0));
        let mut resources = Dict::new();
        resources.set("XObject", xobjects);
        edit.update_dict(ObjRef::new(3, 0), |page| {
            page.set("Resources", resources);
        })
        .expect("updates page resources");
        let attacked = write_incremental(&edit.commit());

        let report = verify_with_test_root(&attacked);
        assert!(report.digest_matches);
        assert!(report.later_changes.has_changes);
        assert!(!report.later_changes.allowed_by_locks);
    }

    #[test]
    fn gate20_attack_2_incremental_content_stream_replacement_is_detected() {
        let base = page_file(
            "/Resources << /Font << /F1 5 0 R >> >>",
            "BT /F1 12 Tf 10 50 Td (Original Contract) Tj ET",
            "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
        );
        let signed = sign_for_attack_test(&base);

        let mut edit = Edit::new(&signed);
        let forged = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 12 Tf 10 50 Td (Forged Contract) Tj ET".to_vec(),
        ));
        edit.update_dict(ObjRef::new(3, 0), |page| {
            page.set("Contents", forged);
        })
        .expect("updates page contents");
        let attacked = write_incremental(&edit.commit());

        let report = verify_with_test_root(&attacked);
        assert!(report.later_changes.has_changes);
        assert!(!report.later_changes.allowed_by_locks);
        assert!(
            report
                .later_changes
                .changes
                .iter()
                .any(|change| matches!(change, RevisionChange::PageContentChanged { page: 0 }))
        );
    }

    #[test]
    fn gate20_attack_3_incremental_rotate_mediabox_cropbox_swap_is_detected() {
        let base = page_file(
            "/Resources << /Font << /F1 5 0 R >> >>",
            "BT /F1 12 Tf 10 50 Td (Geometry Test) Tj ET",
            "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
        );
        let signed = sign_for_attack_test(&base);

        let mut edit = Edit::new(&signed);
        edit.update_dict(ObjRef::new(3, 0), |page| {
            page.set("Rotate", 90i64);
            page.set(
                "MediaBox",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(100),
                    Object::Int(50),
                ],
            );
            page.set(
                "CropBox",
                vec![
                    Object::Int(10),
                    Object::Int(10),
                    Object::Int(90),
                    Object::Int(40),
                ],
            );
        })
        .expect("updates page geometry");
        let attacked = write_incremental(&edit.commit());

        let report = verify_with_test_root(&attacked);
        assert!(report.later_changes.has_changes);
        assert!(!report.later_changes.allowed_by_locks);
    }

    #[test]
    fn gate20_attack_4_byterange_wrap_and_trailing_unsigned_bytes_are_detected() {
        let base = page_file(
            "/Resources << /Font << /F1 5 0 R >> >>",
            "BT /F1 12 Tf 10 50 Td (ByteRange Integrity) Tj ET",
            "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
        );
        let signed = sign_for_attack_test(&base);

        // 4a: Trailing unsigned bytes appended after %%EOF -> coverage is no longer WholeFile.
        let mut with_trailing = signed.source().to_vec();
        with_trailing.extend_from_slice(b"\n% injected unsigned trailing payload\n");
        let trailing_file =
            File::open(Arc::from(with_trailing), &OpenOptions::default()).expect("opens PDF");
        let trailing_report = verify_with_test_root(&trailing_file);
        assert!(matches!(
            trailing_report.coverage,
            ByteRangeCoverage::SignedRevision {
                revision_end,
                file_len
            } if revision_end < file_len
        ));

        // 4b: ByteRange wrap leaving unsigned bytes before %%EOF -> Incomplete & disallowed.
        let mut wrapped = signed.source().to_vec();
        let needle = b"/ByteRange";
        let pos = wrapped
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("finds /ByteRange");
        let open_bracket = wrapped[pos..]
            .iter()
            .position(|&b| b == b'[')
            .map(|rel| pos + rel)
            .expect("finds [");
        let close_bracket = wrapped[open_bracket..]
            .iter()
            .position(|&b| b == b']')
            .map(|rel| open_bracket + rel)
            .expect("finds ]");
        let orig_br = std::str::from_utf8(&wrapped[open_bracket + 1..close_bracket])
            .expect("ascii ByteRange");
        let nums: Vec<usize> = orig_br
            .split_whitespace()
            .map(|s| s.parse::<usize>().expect("usize"))
            .collect();
        assert_eq!(nums.len(), 4);
        let shortened = format!(
            "[{} {} {} {}]",
            nums[0],
            nums[1],
            nums[2],
            nums[3].saturating_sub(8)
        );
        let orig_len = close_bracket - open_bracket + 1;
        let mut replacement = shortened.into_bytes();
        while replacement.len() < orig_len {
            replacement.push(b' ');
        }
        wrapped[open_bracket..=close_bracket].copy_from_slice(&replacement[..orig_len]);
        let wrapped_file =
            File::open(Arc::from(wrapped), &OpenOptions::default()).expect("opens wrapped PDF");
        let wrapped_report = verify_with_test_root(&wrapped_file);
        assert!(matches!(
            wrapped_report.coverage,
            ByteRangeCoverage::Incomplete { .. }
        ));
        assert!(!wrapped_report.later_changes.allowed_by_locks);
    }

    #[test]
    fn gate20_attack_5_tampered_signed_byte_fails_digest_check() {
        let base = page_file(
            "/Resources << /Font << /F1 5 0 R >> >>",
            "BT /F1 12 Tf 10 50 Td (Original Amount: 100) Tj ET",
            "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
        );
        let signed = sign_for_attack_test(&base);

        let mut tampered = signed.source().to_vec();
        let needle = b"Original Amount";
        let pos = tampered
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("finds signed text");
        tampered[pos] = b'X';
        let tampered_file =
            File::open(Arc::from(tampered), &OpenOptions::default()).expect("opens tampered PDF");

        let report = verify_with_test_root(&tampered_file);
        assert!(!report.digest_matches);
    }
}
