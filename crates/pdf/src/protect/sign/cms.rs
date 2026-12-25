//! Signed messages (CMS, RFC 5652) and time stamps (RFC 3161).

use rupdf_codec::crypto::random_bytes;

use super::asn1::{
    self, Element, INTEGER, OCTET_STRING, OID, SEQUENCE, SET, context, context_primitive, encode,
};
use super::certificate::Certificate;
use super::key::{self, DigestAlgorithm, Scheme, SignatureCheck};
use super::oid;
use super::pkcs12::content_info;
use super::signer::{Signer, TimestampSource};
use crate::protect::ProtectError;

/// What a new signed message says besides the signature.
pub(super) struct MessageOptions<'a> {
    /// The time to state inside the message. `PAdES` signatures state it in the PDF file instead.
    pub(super) signing_time: Option<i64>,
    pub(super) timestamps: Option<&'a dyn TimestampSource>,
}

/// Signs a digest of data that stays outside the message.
pub(super) fn sign_message(
    signer: &dyn Signer,
    digest: &[u8],
    options: &MessageOptions<'_>,
) -> Result<Vec<u8>, ProtectError> {
    let algorithm = signer.algorithm();
    let hash = algorithm.digest();
    if hash == DigestAlgorithm::Sha1 {
        return Err(ProtectError::Unsupported("new signatures with SHA-1"));
    }
    let certificates = signer.certificates();
    let own = certificates
        .first()
        .ok_or(ProtectError::InvalidInput("the signer has no certificate"))?;
    let mut attributes = vec![
        attribute(oid::CONTENT_TYPE, &asn1::oid(oid::DATA)),
        attribute(oid::MESSAGE_DIGEST, &asn1::octets(digest)),
        attribute(oid::SIGNING_CERTIFICATE_V2, &certificate_id(own)),
    ];
    if let Some(time) = options.signing_time.and_then(asn1::time) {
        attributes.push(attribute(oid::SIGNING_TIME, &time));
    }
    let signed = asn1::set_of(SET, attributes);
    let signature = signer
        .sign(&hash.digest(&[&signed]))
        .map_err(ProtectError::Signer)?;

    let issuer = asn1::sequence([
        own.issuer_name().to_vec(),
        encode(INTEGER, own.serial_bytes()),
    ]);
    // Inside the message the set of attributes has another tag than the one that was signed.
    let mut tagged = signed;
    if let Some(tag) = tagged.first_mut() {
        *tag = context(0);
    }
    let mut info = vec![
        asn1::integer(&[1]),
        issuer,
        hash.identifier(),
        tagged,
        algorithm.identifier(),
        asn1::octets(&signature),
    ];
    if let Some(source) = options.timestamps {
        let token = request_timestamp(source, DigestAlgorithm::Sha256, |hash| {
            hash.digest(&[&signature])
        })?;
        info.push(encode(context(1), &attribute(oid::TIMESTAMP_TOKEN, &token)));
    }
    let info = asn1::join(SEQUENCE, info);
    let certificates = certificates
        .iter()
        .map(|certificate| certificate.der().to_vec());
    let message = asn1::sequence([
        asn1::integer(&[1]),
        encode(SET, &hash.identifier()),
        asn1::sequence([asn1::oid(oid::DATA)]),
        asn1::set_of(context(0), certificates.collect()),
        encode(SET, &info),
    ]);
    Ok(asn1::sequence([
        asn1::oid(oid::SIGNED_DATA),
        encode(context(0), &message),
    ]))
}

fn attribute(kind: &[u8], value: &[u8]) -> Vec<u8> {
    asn1::sequence([asn1::oid(kind), encode(SET, value)])
}

/// Names a certificate by its digest, so that it cannot be exchanged for another with the same
/// key (RFC 5035). SHA-256 is the default and is not stated.
fn certificate_id(certificate: &Certificate) -> Vec<u8> {
    let digest = DigestAlgorithm::Sha256.digest(&[certificate.der()]);
    let id = asn1::sequence([asn1::octets(&digest)]);
    asn1::sequence([asn1::sequence([id])])
}

/// Asks for a time stamp and returns the token, after checking that it is about our digest.
pub(super) fn request_timestamp(
    source: &dyn TimestampSource,
    hash: DigestAlgorithm,
    digest: impl FnOnce(DigestAlgorithm) -> Vec<u8>,
) -> Result<Vec<u8>, ProtectError> {
    const UNUSABLE: ProtectError =
        ProtectError::InvalidInput("the time stamp server gave an unusable response");
    let digest = digest(hash);
    let mut nonce = [0; 8];
    random_bytes(&mut nonce).map_err(|error| ProtectError::Signer(error.into()))?;
    let request = asn1::sequence([
        asn1::integer(&[1]),
        asn1::sequence([hash.identifier(), asn1::octets(&digest)]),
        asn1::integer(&nonce),
        encode(asn1::BOOLEAN, &[0xFF]),
    ]);
    let response = source.timestamp(&request).map_err(ProtectError::Service)?;

    let mut parts = Element::parse(&response).ok_or(UNUSABLE)?.reader();
    let status = parts
        .enter(SEQUENCE)
        .and_then(|mut status| status.read(INTEGER)?.number());
    if !matches!(status, Some(0 | 1)) {
        return Err(ProtectError::InvalidInput(
            "the time stamp server refused the request",
        ));
    }
    let token = parts.read(SEQUENCE).ok_or(UNUSABLE)?.raw;
    let timestamp = Timestamp::read(token).ok_or(UNUSABLE)?;
    let answers = timestamp.hash == Some(hash)
        && timestamp.digest == digest
        && timestamp
            .nonce
            .as_deref()
            .is_none_or(|found| found == Element::strip(&nonce));
    if !answers || timestamp.check().1 != SignatureCheck::Valid {
        return Err(UNUSABLE);
    }
    Ok(token.to_vec())
}

/// Which certificate signed.
enum SignerId<'a> {
    IssuerAndSerial(&'a [u8], &'a [u8]),
    KeyId(&'a [u8]),
}

/// One signature of a message.
pub(super) struct SignerInfo<'a> {
    id: SignerId<'a>,
    /// The digest applied to the content.
    pub(super) hash: Option<DigestAlgorithm>,
    /// The attributes that are signed in place of the content.
    attributes: Option<Element<'a>>,
    scheme: Option<Scheme>,
    pub(super) signature: Vec<u8>,
    unsigned: Option<Element<'a>>,
}

/// A signed message.
pub(super) struct SignedMessage<'a> {
    pub(super) certificates: Vec<Certificate>,
    /// Revocation lists, in DER form.
    pub(super) revocation_lists: Vec<Vec<u8>>,
    content_type: &'a [u8],
    /// The content, when it is inside the message.
    pub(super) content: Option<Vec<u8>>,
    pub(super) signers: Vec<SignerInfo<'a>>,
}

impl<'a> SignedMessage<'a> {
    /// Reads a message. Bytes after its end, such as padding, do not matter.
    pub(super) fn parse(data: &'a [u8]) -> Option<Self> {
        let whole = Element::parse(data).filter(|element| element.tag == SEQUENCE)?;
        let (kind, message) = content_info(&whole)?;
        if kind != oid::SIGNED_DATA {
            return None;
        }
        let mut parts = message?.reader();
        parts.read(INTEGER)?;
        parts.read(SET)?;
        let (content_type, content) = content_info(&parts.read(SEQUENCE)?)?;
        let certificates = parts.read(context(0));
        let lists = parts.read(context(1));
        let signers = parts.read(SET)?.reader().filter_map(read_signer);
        Some(Self {
            certificates: certificates
                .iter()
                .flat_map(Element::reader)
                .filter_map(|certificate| Certificate::from_der(certificate.raw))
                .collect(),
            revocation_lists: lists
                .iter()
                .flat_map(Element::reader)
                .filter(|list| list.tag == SEQUENCE)
                .map(|list| list.raw.to_vec())
                .collect(),
            content_type,
            content: content.map(|content| content.octets()),
            signers: signers.collect(),
        })
    }
}

fn read_signer(info: Element<'_>) -> Option<SignerInfo<'_>> {
    let mut parts = info.reader();
    parts.read(INTEGER)?;
    let id = match parts.read(context_primitive(0)) {
        Some(key) => SignerId::KeyId(key.content),
        None => {
            let mut id = parts.enter(SEQUENCE)?;
            SignerId::IssuerAndSerial(id.read(SEQUENCE)?.raw, id.read(INTEGER)?.content)
        }
    };
    let hash = DigestAlgorithm::read(&parts.read(SEQUENCE)?);
    let attributes = parts.read(context(0));
    let algorithm = parts.read(SEQUENCE)?;
    let signature = parts.next()?.octets();
    Some(SignerInfo {
        id,
        hash,
        attributes,
        scheme: Scheme::read(&algorithm, hash),
        signature,
        unsigned: parts.read(context(1)),
    })
}

/// Finds the value of an attribute.
fn find_attribute<'a>(attributes: Option<&Element<'a>>, kind: &[u8]) -> Option<Element<'a>> {
    attributes?.reader().find_map(|attribute| {
        let mut parts = attribute.reader();
        if parts.read(OID)?.content != kind {
            return None;
        }
        parts.enter(SET)?.next()
    })
}

impl SignerInfo<'_> {
    /// Finds the certificate this signature names.
    pub(super) fn certificate<'c>(&self, pool: &'c [Certificate]) -> Option<&'c Certificate> {
        pool.iter().find(|certificate| match self.id {
            SignerId::IssuerAndSerial(issuer, serial) => {
                certificate.issuer_name() == issuer && certificate.serial_bytes() == serial
            }
            SignerId::KeyId(key) => certificate.subject_key_id().is_some_and(|id| id == key),
        })
    }

    /// Returns the time the signer states, which nobody vouches for.
    pub(super) fn signing_time(&self) -> Option<i64> {
        find_attribute(self.attributes.as_ref(), oid::SIGNING_TIME)?.time()
    }

    /// Returns the time stamp token over the signature, in DER form.
    pub(super) fn timestamp(&self) -> Option<Vec<u8>> {
        let token = find_attribute(self.unsigned.as_ref(), oid::TIMESTAMP_TOKEN)?;
        Some(token.raw.to_vec())
    }

    /// Returns the revocation data that Adobe's programs store in the signature: revocation lists
    /// and OCSP responses, in DER form.
    pub(super) fn revocation_archive(&self) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let (mut lists, mut responses) = (Vec::new(), Vec::new());
        let archive = find_attribute(self.attributes.as_ref(), oid::REVOCATION_ARCHIVE);
        for part in archive.iter().flat_map(Element::reader) {
            let Some(items) = Element::parse(part.content) else {
                continue;
            };
            let items = items.reader().map(|item| item.raw.to_vec());
            match part.tag {
                tag if tag == context(0) => lists.extend(items),
                tag if tag == context(1) => responses.extend(items),
                _ => {}
            }
        }
        (lists, responses)
    }

    /// Returns whether the digest of the content is the signed one, or `None` if there is
    /// nothing to compare: the signature is then over the content itself.
    pub(super) fn digest_matches(&self, digest: &[u8]) -> Option<bool> {
        self.attributes.as_ref()?;
        let stated = find_attribute(self.attributes.as_ref(), oid::MESSAGE_DIGEST);
        Some(stated.is_some_and(|stated| stated.octets() == digest))
    }

    /// Checks the signature with the key of `certificate`. `digest` is that of the content.
    pub(super) fn check(&self, certificate: &Certificate, digest: &[u8]) -> SignatureCheck {
        let (Some(scheme), Some(key_info)) = (self.scheme, certificate.key_info()) else {
            return SignatureCheck::Unsupported;
        };
        let Some(attributes) = &self.attributes else {
            return key::check(&key_info, scheme, digest, &self.signature);
        };
        if !self.names_certificate(certificate) {
            return SignatureCheck::Invalid;
        }
        // The attributes are signed as a plain set.
        let signed = encode(SET, attributes.content);
        let digest = scheme.algorithm.digest().digest(&[&signed]);
        key::check(&key_info, scheme, &digest, &self.signature)
    }

    /// Returns whether the signed attributes name this certificate, or none at all.
    fn names_certificate(&self, certificate: &Certificate) -> bool {
        // The first entry of the first sequence is about the signer.
        let first = |kind| {
            let value = find_attribute(self.attributes.as_ref(), kind)?;
            Some(value.reader().enter(SEQUENCE)?.next()?.reader())
        };
        if let Some(mut id) = first(oid::SIGNING_CERTIFICATE_V2) {
            let hash = match id.read(SEQUENCE) {
                Some(algorithm) => DigestAlgorithm::read(&algorithm),
                None => Some(DigestAlgorithm::Sha256),
            };
            let stated = id.read(OCTET_STRING);
            return match (hash, stated) {
                (Some(hash), Some(stated)) => hash.digest(&[certificate.der()]) == stated.content,
                _ => false,
            };
        }
        if let Some(mut id) = first(oid::SIGNING_CERTIFICATE) {
            let digest = DigestAlgorithm::Sha1.digest(&[certificate.der()]);
            return id
                .read(OCTET_STRING)
                .is_some_and(|stated| stated.content == digest);
        }
        true
    }
}

impl Element<'_> {
    /// Removes leading zeros of a number.
    fn strip(digits: &[u8]) -> &[u8] {
        let zeros = digits.iter().take_while(|byte| **byte == 0).count();
        &digits[zeros..]
    }
}

/// A time stamp token with what it says.
pub(super) struct Timestamp<'a> {
    pub(super) message: SignedMessage<'a>,
    /// The digest the token is about.
    pub(super) digest: Vec<u8>,
    /// How that digest was made.
    pub(super) hash: Option<DigestAlgorithm>,
    /// Seconds since 1970.
    pub(super) time: i64,
    nonce: Option<Vec<u8>>,
}

impl<'a> Timestamp<'a> {
    pub(super) fn read(token: &'a [u8]) -> Option<Self> {
        let message = SignedMessage::parse(token)?;
        if message.content_type != oid::TIMESTAMP_INFO {
            return None;
        }
        let mut parts = Element::parse(message.content.as_deref()?)?.reader();
        parts.read(INTEGER)?;
        parts.read(OID)?;
        let mut imprint = parts.enter(SEQUENCE)?;
        let hash = DigestAlgorithm::read(&imprint.read(SEQUENCE)?);
        let digest = imprint.read(OCTET_STRING)?.octets();
        parts.read(INTEGER)?;
        let time = parts.next()?.time()?;
        let nonce = parts.read_nonce();
        Some(Self {
            digest,
            hash,
            time,
            nonce,
            message,
        })
    }

    /// Returns the certificate of the server and whether its signature is right.
    pub(super) fn check(&self) -> (Option<&Certificate>, SignatureCheck) {
        let Some(signer) = self.message.signers.first() else {
            return (None, SignatureCheck::Invalid);
        };
        let certificate = signer.certificate(&self.message.certificates);
        let (Some(certificate), Some(hash)) = (certificate, signer.hash) else {
            return (certificate, SignatureCheck::Unsupported);
        };
        let content = self.message.content.as_deref().unwrap_or_default();
        let digest = hash.digest(&[content]);
        let check = if signer.digest_matches(&digest) == Some(true) {
            signer.check(certificate, &digest)
        } else {
            SignatureCheck::Invalid
        };
        (Some(certificate), check)
    }
}

impl asn1::Reader<'_> {
    /// Finds the only plain number after the time of a time stamp.
    fn read_nonce(self) -> Option<Vec<u8>> {
        let mut rest = self;
        rest.find(|part| part.tag == INTEGER)
            .map(|nonce| nonce.magnitude().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing;
    use super::*;

    #[test]
    fn a_message_verifies_and_changes_show() {
        let signer = testing::signer();
        let digest = DigestAlgorithm::Sha256.digest(&[b"document"]);
        let options = MessageOptions {
            signing_time: Some(testing::NOW),
            timestamps: Some(&testing::TestAuthority),
        };
        let bytes = sign_message(&signer, &digest, &options).expect("signs");
        // Files pad signatures with zeros.
        let padded = [&bytes[..], &[0; 40]].concat();
        let message = SignedMessage::parse(&padded).expect("a message");
        let info = &message.signers[0];
        let certificate = info
            .certificate(&message.certificates)
            .expect("the certificate");
        assert_eq!(certificate, &signer.certificates()[0]);
        assert_eq!(info.digest_matches(&digest), Some(true));
        assert_eq!(info.digest_matches(b"other"), Some(false));
        assert_eq!(info.check(certificate, &digest), SignatureCheck::Valid);
        assert_eq!(info.signing_time(), Some(testing::NOW));
        let other = &signer.certificates()[1];
        assert_eq!(info.check(other, &digest), SignatureCheck::Invalid);

        let token = info.timestamp().expect("a time stamp");
        let timestamp = Timestamp::read(&token).expect("readable");
        assert_eq!(timestamp.time, testing::NOW);
        assert_eq!(timestamp.check().1, SignatureCheck::Valid);
        let expected = DigestAlgorithm::Sha256.digest(&[&info.signature]);
        assert_eq!(timestamp.digest, expected);
    }
}
