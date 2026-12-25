//! Keys, certificates, and services for tests only. The private keys are public knowledge.

use p256::ecdsa::SigningKey;

use super::asn1::{self, BOOLEAN, INTEGER, SEQUENCE, SET, context, context_primitive, encode};
use super::certificate::Certificate;
use super::key::{DigestAlgorithm, PrivateKey, SignatureAlgorithm};
use super::oid;
use super::signer::{KeySigner, TimestampSource, ValidationRequest, ValidationSource};
use crate::protect::error::ExternalError;

/// 2026-01-02 03:04:05 UTC, when every test certificate is valid.
pub(crate) const NOW: i64 = 1_767_323_045;

const YEAR: i64 = 365 * 86_400;

const ALGORITHM: SignatureAlgorithm = SignatureAlgorithm::Ecdsa(DigestAlgorithm::Sha256);

pub(crate) struct Issued {
    pub(crate) certificate: Vec<u8>,
    secret: u8,
}

fn key(secret: u8) -> SigningKey {
    SigningKey::from_slice(&[secret; 32]).expect("a key within range")
}

fn sign(secret: u8, data: &[u8]) -> Vec<u8> {
    let key = PrivateKey::P256(key(secret));
    let digest = DigestAlgorithm::Sha256.digest(&[data]);
    key.sign(ALGORITHM, &digest).expect("signs")
}

fn name(text: &str) -> Vec<u8> {
    let pair = asn1::sequence([asn1::oid(oid::COMMON_NAME), encode(0x0C, text.as_bytes())]);
    asn1::sequence([encode(SET, &pair)])
}

fn signed(secret: u8, body: Vec<u8>) -> Vec<u8> {
    let signature = [&[0], &sign(secret, &body)[..]].concat();
    asn1::sequence([
        body,
        ALGORITHM.identifier(),
        encode(asn1::BIT_STRING, &signature),
    ])
}

fn extension(kind: &[u8], value: &[u8]) -> Vec<u8> {
    asn1::sequence([asn1::oid(kind), asn1::octets(value)])
}

/// Issues a certificate for `subject` with the key `secret`.
fn issue(
    (subject, secret): (&str, u8),
    (issuer, issuer_secret): (&str, u8),
    validity: (i64, i64),
    extensions: Vec<Vec<u8>>,
) -> Issued {
    let point = key(secret).verifying_key().to_encoded_point(false);
    let key_info = asn1::sequence([
        asn1::algorithm(oid::EC_PUBLIC_KEY, &asn1::oid(oid::P256)),
        encode(asn1::BIT_STRING, &[&[0], point.as_bytes()].concat()),
    ]);
    let time = |seconds| asn1::time(seconds).expect("a year in range");
    let body = asn1::sequence([
        encode(context(0), &asn1::integer(&[2])),
        asn1::integer(&[secret]),
        ALGORITHM.identifier(),
        name(issuer),
        asn1::sequence([time(validity.0), time(validity.1)]),
        name(subject),
        key_info,
        encode(context(3), &asn1::join(SEQUENCE, extensions)),
    ]);
    Issued {
        certificate: signed(issuer_secret, body),
        secret,
    }
}

const VALIDITY: (i64, i64) = (NOW - YEAR, NOW + YEAR);
const ROOT: (&str, u8) = ("Test Root", 1);

/// A root that issues the other certificates.
pub(crate) fn authority() -> Issued {
    let is_authority = asn1::sequence([encode(BOOLEAN, &[0xFF])]);
    let extensions = vec![extension(oid::BASIC_CONSTRAINTS, &is_authority)];
    issue(ROOT, ROOT, VALIDITY, extensions)
}

fn access(method: &[u8], url: &str) -> Vec<u8> {
    let location = encode(context_primitive(6), url.as_bytes());
    asn1::sequence([asn1::oid(method), location])
}

/// The certificate of a person.
pub(crate) fn holder() -> Issued {
    let places = asn1::sequence([access(oid::OCSP, "http://ocsp.test/")]);
    let extensions = vec![extension(oid::AUTHORITY_ACCESS, &places)];
    issue(("Ada Lovelace", 2), ROOT, VALIDITY, extensions)
}

/// A certificate that has expired.
pub(crate) fn expired() -> Issued {
    let validity = (NOW - 2 * YEAR, NOW - YEAR);
    issue(("Old Holder", 3), ROOT, validity, Vec::new())
}

fn signer_for(holder: &Issued) -> KeySigner {
    let key = asn1::sequence([
        asn1::integer(&[]),
        asn1::algorithm(oid::EC_PUBLIC_KEY, &asn1::oid(oid::P256)),
        asn1::octets(&asn1::sequence([
            asn1::integer(&[1]),
            asn1::octets(&[holder.secret; 32]),
        ])),
    ]);
    let certificates = [&holder.certificate, &authority().certificate]
        .map(|der| Certificate::from_bytes(der).expect("a certificate"));
    KeySigner::from_pkcs8(&key, &certificates).expect("a signer")
}

/// A signer with a certificate from [`authority`].
pub(crate) fn signer() -> KeySigner {
    signer_for(&holder())
}

/// A signer whose certificate has expired.
pub(crate) fn expired_signer() -> KeySigner {
    signer_for(&expired())
}

/// Stamps the time and answers questions about certificates.
pub(crate) struct TestAuthority;

impl TimestampSource for TestAuthority {
    fn timestamp(&self, request: &[u8]) -> Result<Vec<u8>, ExternalError> {
        let mut parts = asn1::Element::parse(request).ok_or("no request")?.reader();
        parts.read(INTEGER);
        let imprint = parts.read(SEQUENCE).ok_or("no digest")?;
        let nonce = parts.read(INTEGER).ok_or("no nonce")?;
        let time = encode(asn1::GENERALIZED_TIME, b"20260102030405Z");
        let info = asn1::sequence([
            asn1::integer(&[1]),
            asn1::oid(oid::DATA),
            imprint.raw.to_vec(),
            asn1::integer(&[7]),
            time,
            nonce.raw.to_vec(),
        ]);
        let usage = asn1::sequence([asn1::oid(oid::USE_TIMESTAMPING)]);
        let extensions = vec![extension(oid::EXTENDED_KEY_USAGE, &usage)];
        let server = issue(("Test Clock", 4), ROOT, VALIDITY, extensions);
        let attribute =
            |kind: &[u8], value: Vec<u8>| asn1::sequence([asn1::oid(kind), encode(SET, &value)]);
        let digest = DigestAlgorithm::Sha256.digest(&[&info]);
        let attributes = asn1::set_of(
            SET,
            vec![
                attribute(oid::CONTENT_TYPE, asn1::oid(oid::TIMESTAMP_INFO)),
                attribute(oid::MESSAGE_DIGEST, asn1::octets(&digest)),
            ],
        );
        let signature = sign(server.secret, &attributes);
        let mut tagged = attributes;
        tagged[0] = context(0);
        let signer = asn1::sequence([
            asn1::integer(&[1]),
            asn1::sequence([name(ROOT.0), asn1::integer(&[server.secret])]),
            DigestAlgorithm::Sha256.identifier(),
            tagged,
            ALGORITHM.identifier(),
            asn1::octets(&signature),
        ]);
        let message = asn1::sequence([
            asn1::integer(&[3]),
            encode(SET, &DigestAlgorithm::Sha256.identifier()),
            asn1::sequence([
                asn1::oid(oid::TIMESTAMP_INFO),
                encode(context(0), &asn1::octets(&info)),
            ]),
            encode(context(0), &server.certificate),
            encode(SET, &signer),
        ]);
        let token = asn1::sequence([asn1::oid(oid::SIGNED_DATA), encode(context(0), &message)]);
        Ok(asn1::sequence([
            asn1::sequence([asn1::integer(&[])]),
            token,
        ]))
    }
}

impl ValidationSource for TestAuthority {
    fn fetch(&self, request: &ValidationRequest) -> Result<Vec<u8>, ExternalError> {
        match request {
            ValidationRequest::Ocsp { request, .. } => ocsp_response(request, None),
            _ => Err("nothing here".into()),
        }
    }
}

/// Answers an OCSP request: the certificate is good, or was revoked at the time given.
pub(crate) fn ocsp_response(
    request: &[u8],
    revoked: Option<i64>,
) -> Result<Vec<u8>, ExternalError> {
    let id = asn1::Element::parse(request)
        .and_then(|request| {
            request
                .reader()
                .enter(SEQUENCE)?
                .enter(SEQUENCE)?
                .enter(SEQUENCE)
        })
        .and_then(|mut request| request.read(SEQUENCE))
        .ok_or("no question")?;
    let general = |seconds: i64| {
        let date = crate::syntax::PdfDate::from_unix(seconds).expect("a year in range");
        let text = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}Z",
            date.year, date.month, date.day, date.hour, date.minute, date.second
        );
        encode(asn1::GENERALIZED_TIME, text.as_bytes())
    };
    let status = match revoked {
        None => encode(context_primitive(0), &[]),
        Some(time) => encode(context(1), &general(time)),
    };
    let answer = asn1::sequence([
        id.raw.to_vec(),
        status,
        general(NOW - 60),
        encode(context(0), &general(NOW + YEAR)),
    ]);
    let body = asn1::sequence([
        encode(context(1), &name(ROOT.0)),
        general(NOW - 60),
        asn1::sequence([answer]),
    ]);
    let basic = asn1::octets(&signed(ROOT.1, body));
    let content = asn1::sequence([asn1::oid(oid::OCSP_BASIC), basic]);
    Ok(asn1::sequence([
        encode(asn1::ENUMERATED, &[0]),
        encode(context(0), &content),
    ]))
}

/// A revocation list of the test root that names the certificate with this serial number.
pub(crate) fn revocation_list(serial: u8) -> Vec<u8> {
    let time = |seconds| asn1::time(seconds).expect("a year in range");
    let entry = asn1::sequence([asn1::integer(&[serial]), time(NOW - 3600)]);
    let body = asn1::sequence([
        asn1::integer(&[1]),
        ALGORITHM.identifier(),
        name(ROOT.0),
        time(NOW - 60),
        time(NOW + YEAR),
        asn1::sequence([entry]),
    ]);
    signed(ROOT.1, body)
}
