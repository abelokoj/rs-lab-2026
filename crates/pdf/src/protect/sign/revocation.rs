//! Whether certificates were revoked: revocation lists (RFC 5280) and OCSP (RFC 6960).

use super::asn1::{
    self, BIT_STRING, ENUMERATED, Element, INTEGER, OCTET_STRING, SEQUENCE, SET, context,
    context_primitive,
};
use super::certificate::Certificate;
use super::key::{DigestAlgorithm, SignatureCheck};
use super::oid;

/// What is known about the revocation of a certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum RevocationStatus {
    /// No usable statement of the issuer is at hand.
    #[default]
    Unknown,
    /// The issuer states that it was not revoked, at the time of its statement.
    Good {
        /// When the statement was made, in seconds since 1970.
        as_of: i64,
    },
    /// The issuer revoked it.
    Revoked {
        /// When, in seconds since 1970.
        since: i64,
    },
}

/// Statements of issuers about certificates.
#[derive(Debug, Clone, Default)]
pub(super) struct Evidence {
    /// Revocation lists in DER form.
    pub(super) lists: Vec<Vec<u8>>,
    /// OCSP responses in DER form.
    pub(super) responses: Vec<Vec<u8>>,
}

impl Evidence {
    /// Returns what the statements say about a certificate. A revocation counts most, then the
    /// newest statement.
    pub(super) fn status(
        &self,
        certificate: &Certificate,
        issuer: &Certificate,
    ) -> RevocationStatus {
        let answers = self
            .responses
            .iter()
            .map(|response| ocsp_status(response, certificate, issuer));
        let lists = self
            .lists
            .iter()
            .map(|list| list_status(list, certificate, issuer));
        let mut found = RevocationStatus::Unknown;
        for status in answers.chain(lists).flatten() {
            found = match (found, status) {
                (
                    RevocationStatus::Revoked { since: a },
                    RevocationStatus::Revoked { since: b },
                ) => RevocationStatus::Revoked { since: a.min(b) },
                (RevocationStatus::Revoked { .. }, _) => found,
                (RevocationStatus::Good { as_of: a }, RevocationStatus::Good { as_of: b }) => {
                    RevocationStatus::Good { as_of: a.max(b) }
                }
                _ => status,
            };
        }
        found
    }
}

/// Reads what a revocation list says, if the issuer signed it.
fn list_status(
    list: &[u8],
    certificate: &Certificate,
    issuer: &Certificate,
) -> Option<RevocationStatus> {
    let mut outer = Element::parse(list)?.reader();
    let signed = outer.read(SEQUENCE)?;
    let algorithm = outer.read(SEQUENCE)?;
    let signature = outer.read(BIT_STRING)?.bits()?;
    let mut parts = signed.reader();
    parts.read(INTEGER);
    parts.read(SEQUENCE)?;
    if parts.read(SEQUENCE)?.raw != issuer.subject_name()
        || issuer.check_data(algorithm.raw, signed.raw, signature) != SignatureCheck::Valid
    {
        return None;
    }
    let as_of = parts.next()?.time()?;
    let mut rest = parts;
    let is_time = |tag| matches!(tag, asn1::UTC_TIME | asn1::GENERALIZED_TIME);
    let mut next = rest.next();
    if next.is_some_and(|part| is_time(part.tag)) {
        next = rest.next();
    }
    if let Some(entries) = next.filter(|part| part.tag == SEQUENCE) {
        for entry in entries.reader() {
            let mut entry = entry.reader();
            if entry.read(INTEGER)?.content == certificate.serial_bytes() {
                let since = entry.next()?.time()?;
                return Some(RevocationStatus::Revoked { since });
            }
        }
    }
    Some(RevocationStatus::Good { as_of })
}

/// Returns the basic response inside an OCSP response.
fn basic_response<'a>(response: &Element<'a>) -> Option<Element<'a>> {
    let mut parts = response.reader();
    // Some files store the basic response alone.
    let Some(status) = parts.read(ENUMERATED) else {
        return Some(*response);
    };
    if status.content != [0] {
        return None;
    }
    let mut content = parts.enter(context(0))?.enter(SEQUENCE)?;
    if content.read(asn1::OID)?.content != oid::OCSP_BASIC {
        return None;
    }
    Element::parse(content.read(OCTET_STRING)?.content)
}

/// Returns the certificates inside an OCSP response.
pub(super) fn response_certificates(response: &[u8]) -> Vec<Certificate> {
    let basic = Element::parse(response).and_then(|response| basic_response(&response));
    let certificates = basic.and_then(|basic| {
        let mut parts = basic.reader();
        parts.read(SEQUENCE)?;
        parts.read(SEQUENCE)?;
        parts.read(BIT_STRING)?;
        parts.enter(context(0))?.enter(SEQUENCE)
    });
    certificates
        .into_iter()
        .flatten()
        .filter_map(|certificate| Certificate::from_der(certificate.raw))
        .collect()
}

/// Reads what an OCSP response says, if the issuer or a server it appointed signed it.
fn ocsp_status(
    response: &[u8],
    certificate: &Certificate,
    issuer: &Certificate,
) -> Option<RevocationStatus> {
    let basic = basic_response(&Element::parse(response)?)?;
    let mut outer = basic.reader();
    let signed = outer.read(SEQUENCE)?;
    let algorithm = outer.read(SEQUENCE)?;
    let signature = outer.read(BIT_STRING)?.bits()?;

    let mut parts = signed.reader();
    parts.read(context(0));
    // The name or key of the responder; its signature says more.
    parts.next()?;
    let made = parts.next()?.time()?;
    let answer = parts.read(SEQUENCE)?.reader().find_map(|answer| {
        let mut parts = answer.reader();
        let id = parts.read(SEQUENCE)?;
        names(&id, certificate, issuer).then_some(parts)
    });
    let mut answer = answer?;
    let status = answer.next()?;

    let is_signed_by = |key: &Certificate| {
        key.check_data(algorithm.raw, signed.raw, signature) == SignatureCheck::Valid
    };
    let is_authentic = is_signed_by(issuer)
        || response_certificates(response).iter().any(|responder| {
            responder.has_extended_usage(oid::USE_OCSP)
                && responder.names_issuer(issuer)
                && responder.check_signature(issuer) == SignatureCheck::Valid
                && is_signed_by(responder)
        });
    if !is_authentic {
        return None;
    }
    match status.tag {
        tag if tag == context_primitive(0) => Some(RevocationStatus::Good {
            as_of: answer.next().and_then(|time| time.time()).unwrap_or(made),
        }),
        tag if tag == context(1) => Some(RevocationStatus::Revoked {
            since: status.reader().next()?.time()?,
        }),
        _ => None,
    }
}

/// Returns whether a certificate ID of OCSP is about `certificate`.
fn names(id: &Element<'_>, certificate: &Certificate, issuer: &Certificate) -> bool {
    let read = || {
        let mut parts = id.reader();
        let hash = DigestAlgorithm::read(&parts.read(SEQUENCE)?)?;
        let name = parts.read(OCTET_STRING)?.content;
        let key = parts.read(OCTET_STRING)?.content;
        let serial = parts.read(INTEGER)?.content;
        Some(
            hash.digest(&[issuer.subject_name()]) == name
                && hash.digest(&[issuer.key_bits()?]) == key
                && serial == certificate.serial_bytes(),
        )
    };
    read().unwrap_or(false)
}

/// Asks about one certificate. SHA-1 only identifies the issuer here, and every server knows it.
pub(super) fn ocsp_request(certificate: &Certificate, issuer: &Certificate) -> Option<Vec<u8>> {
    let hash = DigestAlgorithm::Sha1;
    let null = asn1::encode(asn1::NULL, &[]);
    let id = asn1::sequence([
        asn1::algorithm(oid::SHA1, &null),
        asn1::octets(&hash.digest(&[issuer.subject_name()])),
        asn1::octets(&hash.digest(&[issuer.key_bits()?])),
        asn1::encode(INTEGER, certificate.serial_bytes()),
    ]);
    let request = asn1::sequence([id]);
    let list = asn1::sequence([request]);
    Some(asn1::sequence([asn1::sequence([list])]))
}

/// Returns whether data looks like a revocation list.
pub(super) fn is_revocation_list(data: &[u8]) -> bool {
    Element::parse(data).is_some_and(|list| {
        let mut parts = list.reader();
        parts
            .enter(SEQUENCE)
            .is_some_and(|mut body| body.next().is_some_and(|part| part.tag != SET))
            && parts.read(SEQUENCE).is_some()
            && parts.read(BIT_STRING).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::super::testing;
    use super::*;

    #[test]
    fn statements_of_the_issuer_count() {
        let [holder, root] = [testing::holder(), testing::authority()]
            .map(|issued| Certificate::from_bytes(&issued.certificate).expect("a certificate"));
        let request = ocsp_request(&holder, &root).expect("a question");
        let answer = |revoked| testing::ocsp_response(&request, revoked).expect("an answer");
        let good = Evidence {
            responses: vec![answer(None)],
            lists: vec![testing::revocation_list(99)],
        };
        let as_of = testing::NOW - 60;
        assert_eq!(
            good.status(&holder, &root),
            RevocationStatus::Good { as_of }
        );
        // The answer is about another certificate.
        assert_eq!(good.status(&root, &holder), RevocationStatus::Unknown);

        let since = testing::NOW - 100;
        let revoked = Evidence {
            responses: vec![answer(None), answer(Some(since))],
            lists: Vec::new(),
        };
        assert_eq!(
            revoked.status(&holder, &root),
            RevocationStatus::Revoked { since }
        );
        let listed = Evidence {
            responses: Vec::new(),
            lists: vec![testing::revocation_list(2)],
        };
        let since = testing::NOW - 3600;
        assert_eq!(
            listed.status(&holder, &root),
            RevocationStatus::Revoked { since }
        );

        let mut forged = answer(None);
        let last = forged.len() - 1;
        forged[last] ^= 1;
        let forged = Evidence {
            responses: vec![forged],
            lists: Vec::new(),
        };
        assert_eq!(forged.status(&holder, &root), RevocationStatus::Unknown);
    }
}
