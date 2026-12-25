//! X.509 certificates (RFC 5280).

use std::fmt;
use std::sync::Arc;

use super::asn1::{self, Element, INTEGER, Reader, SEQUENCE, SET, context, context_primitive};
use super::key::{self, Scheme, SignatureCheck};
use super::oid;
use crate::protect::ProtectError;

/// Bits of the key usage extension, counted from the first.
const USE_DIGITAL_SIGNATURE: u16 = 1 << 15;
const USE_NON_REPUDIATION: u16 = 1 << 14;
const USE_CERTIFICATE_SIGN: u16 = 1 << 10;

/// A certificate. Cloning is cheap.
///
/// Reading one says nothing about whether to trust it.
#[derive(Clone)]
pub struct Certificate(Arc<Inner>);

struct Inner {
    der: Vec<u8>,
    fields: Fields,
}

/// What a certificate says, copied out of its DER form.
#[derive(Default)]
struct Fields {
    /// The part that the issuer signed.
    signed: Vec<u8>,
    serial: Vec<u8>,
    issuer: Vec<u8>,
    subject: Vec<u8>,
    not_before: i64,
    not_after: i64,
    key_info: Vec<u8>,
    algorithm: Vec<u8>,
    signature: Vec<u8>,
    subject_key: Option<Vec<u8>>,
    issuer_key: Option<Vec<u8>>,
    is_authority: Option<bool>,
    path_length: Option<u64>,
    usage: Option<u16>,
    extended_usage: Vec<Vec<u8>>,
    ocsp: Vec<String>,
    issuer_locations: Vec<String>,
    revocation_lists: Vec<String>,
    has_unknown_critical: bool,
}

impl Certificate {
    /// Reads a certificate in DER form, or in PEM form.
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::InvalidInput`] if it is damaged.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ProtectError> {
        const DAMAGED: ProtectError = ProtectError::InvalidInput("a certificate is damaged");
        let unpacked;
        let data = if data.trim_ascii_start().starts_with(b"-----") {
            unpacked = decode_pem(data).into_iter().next().ok_or(DAMAGED)?;
            &unpacked
        } else {
            data
        };
        Self::from_der(data).ok_or(DAMAGED)
    }

    /// Reads every certificate of a PEM file, such as a list of roots. Damaged ones are left out.
    #[must_use]
    pub fn all_from_pem(data: &[u8]) -> Vec<Self> {
        let blocks = decode_pem(data);
        blocks
            .iter()
            .filter_map(|der| Self::from_der(der))
            .collect()
    }

    pub(super) fn from_der(data: &[u8]) -> Option<Self> {
        let whole = Element::parse(data).filter(|element| element.tag == SEQUENCE)?;
        let fields = read_fields(&whole)?;
        Some(Self(Arc::new(Inner {
            der: whole.raw.to_vec(),
            fields,
        })))
    }

    /// Returns the DER form.
    #[must_use]
    pub fn der(&self) -> &[u8] {
        &self.0.der
    }

    /// Returns the name of the holder, such as `CN=Ada Lovelace, O=Analytical Engines, C=GB`.
    #[must_use]
    pub fn subject(&self) -> String {
        name_text(&self.0.fields.subject)
    }

    /// Returns the name of the issuer.
    #[must_use]
    pub fn issuer(&self) -> String {
        name_text(&self.0.fields.issuer)
    }

    /// Returns the common name of the holder, or another part of the name if there is none.
    #[must_use]
    pub fn common_name(&self) -> String {
        let parts = name_parts(&self.0.fields.subject);
        let wanted = [oid::COMMON_NAME, oid::ORGANIZATION, oid::EMAIL];
        wanted
            .iter()
            .find_map(|kind| parts.iter().find(|(arcs, _)| arcs == kind))
            .or(parts.first())
            .map(|(_, text)| text.clone())
            .unwrap_or_default()
    }

    /// Returns the serial number in hexadecimal.
    #[must_use]
    pub fn serial_number(&self) -> String {
        let digits = self.0.fields.serial.iter();
        digits
            .skip_while(|byte| **byte == 0)
            .map(|byte| format!("{byte:02X}"))
            .collect()
    }

    /// Returns when the certificate begins and ends to be valid, in seconds since 1970.
    #[must_use]
    pub fn validity(&self) -> (i64, i64) {
        (self.0.fields.not_before, self.0.fields.not_after)
    }

    /// Returns whether issuer and holder are the same.
    #[must_use]
    pub fn is_self_issued(&self) -> bool {
        self.0.fields.issuer == self.0.fields.subject
    }

    /// Returns whether this certificate may issue others.
    #[must_use]
    pub fn is_authority(&self) -> bool {
        self.0.fields.is_authority == Some(true)
            && self
                .0
                .fields
                .usage
                .is_none_or(|usage| usage & USE_CERTIFICATE_SIGN != 0)
    }

    /// Returns whether the key may sign documents.
    #[must_use]
    pub fn may_sign(&self) -> bool {
        self.0
            .fields
            .usage
            .is_none_or(|usage| usage & (USE_DIGITAL_SIGNATURE | USE_NON_REPUDIATION) != 0)
    }

    /// Returns the web addresses that answer whether the certificate was revoked.
    #[must_use]
    pub fn ocsp_locations(&self) -> &[String] {
        &self.0.fields.ocsp
    }

    /// Returns the web addresses of revocation lists.
    #[must_use]
    pub fn revocation_list_locations(&self) -> &[String] {
        &self.0.fields.revocation_lists
    }

    /// Returns the web addresses of the issuer's certificate.
    #[must_use]
    pub fn issuer_locations(&self) -> &[String] {
        &self.0.fields.issuer_locations
    }

    /// Returns how many authorities may stand between this one and the holder.
    pub(super) fn path_length(&self) -> Option<u64> {
        self.0.fields.path_length
    }

    pub(super) fn has_unknown_critical(&self) -> bool {
        self.0.fields.has_unknown_critical
    }

    pub(super) fn has_extended_usage(&self, usage: &[u8]) -> bool {
        self.0
            .fields
            .extended_usage
            .iter()
            .any(|arcs| arcs == usage)
    }

    /// Returns the serial number as its DER form holds it.
    pub(super) fn serial_bytes(&self) -> &[u8] {
        &self.0.fields.serial
    }

    pub(super) fn issuer_name(&self) -> &[u8] {
        &self.0.fields.issuer
    }

    pub(super) fn subject_name(&self) -> &[u8] {
        &self.0.fields.subject
    }

    pub(super) fn subject_key_id(&self) -> Option<&[u8]> {
        self.0.fields.subject_key.as_deref()
    }

    pub(super) fn key_info(&self) -> Option<Element<'_>> {
        Element::parse(&self.0.fields.key_info)
    }

    /// Returns the public key without its algorithm, which OCSP identifies issuers by.
    pub(super) fn key_bits(&self) -> Option<&[u8]> {
        let mut parts = self.key_info()?.reader();
        parts.read(SEQUENCE)?;
        parts.read(asn1::BIT_STRING)?.bits()
    }

    /// Returns whether `issuer` may have issued this certificate, judging by names and key
    /// identifiers alone.
    pub(super) fn names_issuer(&self, issuer: &Self) -> bool {
        let same_key = match (&self.0.fields.issuer_key, &issuer.0.fields.subject_key) {
            (Some(wanted), Some(found)) => wanted == found,
            _ => true,
        };
        same_key && self.0.fields.issuer == issuer.0.fields.subject
    }

    /// Checks the signature on this certificate with the key of `issuer`.
    pub(super) fn check_signature(&self, issuer: &Self) -> SignatureCheck {
        let fields = &self.0.fields;
        issuer.check_data(&fields.algorithm, &fields.signed, &fields.signature)
    }

    /// Checks a signature over `data` that names its own algorithm.
    pub(super) fn check_data(
        &self,
        algorithm: &[u8],
        data: &[u8],
        signature: &[u8],
    ) -> SignatureCheck {
        let scheme = Element::parse(algorithm).and_then(|found| Scheme::read(&found, None));
        let (Some(scheme), Some(key_info)) = (scheme, self.key_info()) else {
            return SignatureCheck::Unsupported;
        };
        let digest = scheme.algorithm.digest().digest(&[data]);
        key::check(&key_info, scheme, &digest, signature)
    }
}

impl PartialEq for Certificate {
    fn eq(&self, other: &Self) -> bool {
        self.0.der == other.0.der
    }
}

impl Eq for Certificate {}

impl fmt::Debug for Certificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Certificate")
            .field("subject", &self.subject())
            .field("issuer", &self.issuer())
            .field("serial_number", &self.serial_number())
            .finish_non_exhaustive()
    }
}

fn read_fields(whole: &Element<'_>) -> Option<Fields> {
    let mut outer = whole.reader();
    let signed = outer.read(SEQUENCE)?;
    let algorithm = outer.read(SEQUENCE)?;
    let signature = outer.read(asn1::BIT_STRING)?.bits()?;

    let mut parts = signed.reader();
    parts.read(context(0));
    let serial = parts.read(INTEGER)?.content.to_vec();
    parts.read(SEQUENCE)?;
    let issuer = parts.read(SEQUENCE)?.raw.to_vec();
    let mut validity = parts.enter(SEQUENCE)?;
    let not_before = validity.next()?.time()?;
    let not_after = validity.next()?.time()?;
    let subject = parts.read(SEQUENCE)?.raw.to_vec();
    let key_info = parts.read(SEQUENCE)?.raw.to_vec();
    let mut fields = Fields {
        signed: signed.raw.to_vec(),
        serial,
        issuer,
        subject,
        not_before,
        not_after,
        key_info,
        algorithm: algorithm.raw.to_vec(),
        signature: signature.to_vec(),
        ..Fields::default()
    };
    let extensions = parts
        .find(|part| part.tag == context(3))
        .and_then(|part| part.reader().enter(SEQUENCE));
    for extension in extensions.into_iter().flatten() {
        // A damaged extension counts as an unknown one.
        if fields.read_extension(&extension).is_none() {
            fields.has_unknown_critical = true;
        }
    }
    Some(fields)
}

impl Fields {
    fn read_extension(&mut self, extension: &Element<'_>) -> Option<()> {
        let mut parts = extension.reader();
        let kind = parts.read(asn1::OID)?.content;
        let is_critical = parts
            .read(asn1::BOOLEAN)
            .is_some_and(|value| value.content != [0]);
        let value = parts.read(asn1::OCTET_STRING)?.content;
        let value = Element::parse(value)?;
        match kind {
            oid::SUBJECT_KEY_ID => self.subject_key = Some(value.content.to_vec()),
            oid::AUTHORITY_KEY_ID => {
                let key = value.reader().read(context_primitive(0));
                self.issuer_key = key.map(|key| key.content.to_vec());
            }
            oid::BASIC_CONSTRAINTS => {
                let mut parts = value.reader();
                let authority = parts.read(asn1::BOOLEAN);
                self.is_authority = Some(authority.is_some_and(|value| value.content != [0]));
                self.path_length = parts.read(INTEGER).and_then(|length| length.number());
            }
            oid::KEY_USAGE => {
                let bits = value.bits()?;
                let byte = |at: usize| bits.get(at).copied().unwrap_or(0);
                self.usage = Some(u16::from_be_bytes([byte(0), byte(1)]));
            }
            oid::EXTENDED_KEY_USAGE => {
                let uses = value.reader().map(|usage| usage.content.to_vec());
                self.extended_usage = uses.collect();
            }
            oid::AUTHORITY_ACCESS => {
                for access in value.reader() {
                    let mut access = access.reader();
                    let method = access.read(asn1::OID)?.content;
                    let Some(location) = access.read(context_primitive(6)) else {
                        continue;
                    };
                    let location = location.text()?;
                    match method {
                        oid::OCSP => self.ocsp.push(location),
                        oid::ISSUER_CERTIFICATE => self.issuer_locations.push(location),
                        _ => {}
                    }
                }
            }
            oid::REVOCATION_LISTS => {
                for point in value.reader() {
                    let names = point
                        .reader()
                        .enter(context(0))
                        .and_then(|mut point| point.enter(context(0)));
                    let locations = names
                        .into_iter()
                        .flatten()
                        .filter(|name| name.tag == context_primitive(6))
                        .filter_map(|name| name.text());
                    self.revocation_lists.extend(locations);
                }
            }
            oid::ALTERNATIVE_NAME | oid::CERTIFICATE_POLICIES => {}
            _ if is_critical => self.has_unknown_critical = true,
            _ => {}
        }
        Some(())
    }
}

/// Returns the kinds and values of a name, as stored.
fn name_parts(name: &[u8]) -> Vec<(Vec<u8>, String)> {
    let sets = Element::parse(name).map(|name| name.reader());
    let mut parts = Vec::new();
    for set in sets.into_iter().flatten().filter(|set| set.tag == SET) {
        for pair in set.reader() {
            let mut pair: Reader<'_> = pair.reader();
            if let (Some(kind), Some(value)) = (pair.read(asn1::OID), pair.next())
                && let Some(text) = value.text()
            {
                parts.push((kind.content.to_vec(), text));
            }
        }
    }
    parts
}

/// Writes a name for people, the most specific part first.
pub(super) fn name_text(name: &[u8]) -> String {
    let parts = name_parts(name);
    let texts: Vec<String> = parts
        .iter()
        .rev()
        .map(|(kind, text)| {
            let label = match kind.as_slice() {
                oid::COMMON_NAME => "CN".to_owned(),
                oid::COUNTRY => "C".to_owned(),
                oid::LOCALITY => "L".to_owned(),
                oid::STATE => "ST".to_owned(),
                oid::ORGANIZATION => "O".to_owned(),
                oid::ORGANIZATIONAL_UNIT => "OU".to_owned(),
                oid::EMAIL => "E".to_owned(),
                other => asn1::oid_text(other),
            };
            format!("{label}={text}")
        })
        .collect();
    texts.join(", ")
}

/// Decodes the blocks of a PEM file that hold certificates.
fn decode_pem(data: &[u8]) -> Vec<Vec<u8>> {
    let text = String::from_utf8_lossy(data);
    let mut blocks = Vec::new();
    let mut body: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with("-----BEGIN") && line.contains("CERTIFICATE-----") {
            body = Some(String::new());
        } else if line.starts_with("-----END") {
            blocks.extend(body.take().and_then(|body| decode_base64(&body)));
        } else if let Some(body) = &mut body {
            body.push_str(line);
        }
    }
    blocks
}

/// Decodes base64, skipping white space.
pub(crate) fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0_u32, 0_u32);
    for byte in text.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            // The low 8 bits of what is left over.
            out.push((bits >> count) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::super::testing;
    use super::*;

    #[test]
    fn a_certificate_tells_its_fields() {
        let root = testing::authority();
        let certificate = Certificate::from_bytes(&root.certificate).expect("a certificate");
        assert_eq!(certificate.common_name(), "Test Root");
        assert_eq!(certificate.subject(), "CN=Test Root");
        assert!(certificate.is_self_issued() && certificate.is_authority());
        assert_eq!(
            certificate.check_signature(&certificate),
            SignatureCheck::Valid
        );
        let mut changed = root.certificate.clone();
        // The last byte of the common name, which appears twice; the second is the subject.
        let at = changed
            .windows(9)
            .rposition(|bytes| bytes == b"Test Root")
            .expect("the name");
        changed[at + 8] = b'x';
        let changed = Certificate::from_bytes(&changed).expect("still readable");
        assert_eq!(
            changed.check_signature(&certificate),
            SignatureCheck::Invalid
        );
    }

    #[test]
    fn base64_is_decoded() {
        assert_eq!(decode_base64("SGVs\nbG8=").as_deref(), Some(&b"Hello"[..]));
        assert_eq!(decode_base64("S*"), None);
    }

    #[test]
    fn damage_is_an_error() {
        let root = testing::authority();
        for end in [0, 1, 10, 100, root.certificate.len() - 1] {
            assert!(Certificate::from_bytes(&root.certificate[..end]).is_err());
        }
    }
}
