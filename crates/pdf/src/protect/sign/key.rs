//! Digests and public-key algorithms.

use rsa::traits::PublicKeyParts;
use rsa::{BoxedUint, Pkcs1v15Sign, PrivateKey as RsaPrivateKey, Pss, PublicKey as RsaPublicKey};
use sha1::Sha1;
use sha2::digest::Digest;
use sha2::{Sha256, Sha384, Sha512};

use super::asn1::{self, Element, INTEGER, SEQUENCE, context};
use super::oid;
use crate::protect::ProtectError;

/// The largest RSA key accepted, in bits. Larger ones only serve to waste time.
const MAX_RSA_BITS: usize = 16_384;

/// A hash function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum DigestAlgorithm {
    /// SHA-1, which is broken. It is only read, in old signatures.
    Sha1,
    /// SHA-256.
    #[default]
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl DigestAlgorithm {
    /// Computes the digest of `parts` as if they were one piece.
    #[must_use]
    pub fn digest(self, parts: &[&[u8]]) -> Vec<u8> {
        fn run<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
            let mut digest = D::new();
            for part in parts {
                digest.update(part);
            }
            digest.finalize().to_vec()
        }
        match self {
            Self::Sha1 => run::<Sha1>(parts),
            Self::Sha256 => run::<Sha256>(parts),
            Self::Sha384 => run::<Sha384>(parts),
            Self::Sha512 => run::<Sha512>(parts),
        }
    }

    /// Returns the name PDF uses in `/DigestMethod`.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA1",
            Self::Sha256 => "SHA256",
            Self::Sha384 => "SHA384",
            Self::Sha512 => "SHA512",
        }
    }

    pub(super) const fn arcs(self) -> &'static [u8] {
        match self {
            Self::Sha1 => oid::SHA1,
            Self::Sha256 => oid::SHA256,
            Self::Sha384 => oid::SHA384,
            Self::Sha512 => oid::SHA512,
        }
    }

    pub(super) fn from_arcs(arcs: &[u8]) -> Option<Self> {
        [Self::Sha1, Self::Sha256, Self::Sha384, Self::Sha512]
            .into_iter()
            .find(|digest| digest.arcs() == arcs)
    }

    /// Reads the digest named by an algorithm identifier.
    pub(super) fn read(algorithm: &Element<'_>) -> Option<Self> {
        Self::from_arcs(algorithm.reader().read(asn1::OID)?.content)
    }

    /// Writes the algorithm identifier.
    pub(super) fn identifier(self) -> Vec<u8> {
        asn1::algorithm(self.arcs(), &[])
    }

    /// The scheme of PKCS #1, version 1.5, for this digest.
    fn pkcs1(self) -> Pkcs1v15Sign {
        match self {
            Self::Sha1 => Pkcs1v15Sign::new::<Sha1>(),
            Self::Sha256 => Pkcs1v15Sign::new::<Sha256>(),
            Self::Sha384 => Pkcs1v15Sign::new::<Sha384>(),
            Self::Sha512 => Pkcs1v15Sign::new::<Sha512>(),
        }
    }

    fn pss_verify(self, key: &RsaPublicKey, salt: usize, digest: &[u8], signature: &[u8]) -> bool {
        let res = match self {
            Self::Sha1 => key.verify(Pss::<Sha1>::new_with_salt(salt), digest, signature),
            Self::Sha256 => key.verify(Pss::<Sha256>::new_with_salt(salt), digest, signature),
            Self::Sha384 => key.verify(Pss::<Sha384>::new_with_salt(salt), digest, signature),
            Self::Sha512 => key.verify(Pss::<Sha512>::new_with_salt(salt), digest, signature),
        };
        res.is_ok()
    }

    fn pss_sign(self, key: &RsaPrivateKey, digest: &[u8]) -> rsa::Result<Vec<u8>> {
        let salt = self.size();
        match self {
            Self::Sha1 => key.sign(Pss::<Sha1>::new_with_salt(salt), digest),
            Self::Sha256 => key.sign(Pss::<Sha256>::new_with_salt(salt), digest),
            Self::Sha384 => key.sign(Pss::<Sha384>::new_with_salt(salt), digest),
            Self::Sha512 => key.sign(Pss::<Sha512>::new_with_salt(salt), digest),
        }
    }

    /// The bytes of a digest.
    const fn size(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
}

/// How a digest becomes a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SignatureAlgorithm {
    /// RSA with the padding of PKCS #1, version 1.5.
    RsaPkcs1(DigestAlgorithm),
    /// RSA with probabilistic padding and a salt as long as the digest.
    RsaPss(DigestAlgorithm),
    /// ECDSA. The signature is the DER sequence of its two numbers.
    Ecdsa(DigestAlgorithm),
}

impl SignatureAlgorithm {
    /// Returns the digest that is signed.
    #[must_use]
    pub const fn digest(self) -> DigestAlgorithm {
        match self {
            Self::RsaPkcs1(digest) | Self::RsaPss(digest) | Self::Ecdsa(digest) => digest,
        }
    }

    /// Writes the algorithm identifier.
    pub(super) fn identifier(self) -> Vec<u8> {
        use DigestAlgorithm::{Sha1, Sha256, Sha384, Sha512};
        let null = asn1::encode(asn1::NULL, &[]);
        match self {
            Self::RsaPkcs1(digest) => {
                let arcs = match digest {
                    Sha1 => oid::RSA_SHA1,
                    Sha256 => oid::RSA_SHA256,
                    Sha384 => oid::RSA_SHA384,
                    Sha512 => oid::RSA_SHA512,
                };
                asn1::algorithm(arcs, &null)
            }
            Self::RsaPss(digest) => {
                let digest_id = digest.identifier();
                let mask = asn1::algorithm(oid::MGF1, &digest_id);
                // At most 64.
                let salt = asn1::integer(&[digest.size() as u8]);
                let parameters = asn1::sequence([
                    asn1::encode(context(0), &digest_id),
                    asn1::encode(context(1), &mask),
                    asn1::encode(context(2), &salt),
                ]);
                asn1::algorithm(oid::RSA_PSS, &parameters)
            }
            Self::Ecdsa(digest) => {
                let arcs = match digest {
                    Sha1 => oid::ECDSA_SHA1,
                    Sha256 => oid::ECDSA_SHA256,
                    Sha384 => oid::ECDSA_SHA384,
                    Sha512 => oid::ECDSA_SHA512,
                };
                asn1::algorithm(arcs, &[])
            }
        }
    }
}

/// A signature algorithm as read, with what the public form leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Scheme {
    pub(super) algorithm: SignatureAlgorithm,
    salt: usize,
}

impl Scheme {
    /// Reads an algorithm identifier. `digest` is the digest named elsewhere, which counts when
    /// the identifier names only the kind of key.
    pub(super) fn read(algorithm: &Element<'_>, digest: Option<DigestAlgorithm>) -> Option<Self> {
        use DigestAlgorithm::{Sha1, Sha256, Sha384, Sha512};
        let mut parts = algorithm.reader();
        let arcs = parts.read(asn1::OID)?.content;
        let algorithm = match arcs {
            oid::RSA => SignatureAlgorithm::RsaPkcs1(digest?),
            oid::RSA_SHA1 => SignatureAlgorithm::RsaPkcs1(Sha1),
            oid::RSA_SHA256 => SignatureAlgorithm::RsaPkcs1(Sha256),
            oid::RSA_SHA384 => SignatureAlgorithm::RsaPkcs1(Sha384),
            oid::RSA_SHA512 => SignatureAlgorithm::RsaPkcs1(Sha512),
            oid::RSA_PSS => return Self::read_pss(parts.read(SEQUENCE)),
            oid::EC_PUBLIC_KEY => SignatureAlgorithm::Ecdsa(digest?),
            oid::ECDSA_SHA1 => SignatureAlgorithm::Ecdsa(Sha1),
            oid::ECDSA_SHA256 => SignatureAlgorithm::Ecdsa(Sha256),
            oid::ECDSA_SHA384 => SignatureAlgorithm::Ecdsa(Sha384),
            oid::ECDSA_SHA512 => SignatureAlgorithm::Ecdsa(Sha512),
            _ => return None,
        };
        Some(Self { algorithm, salt: 0 })
    }

    fn read_pss(parameters: Option<Element<'_>>) -> Option<Self> {
        let mut digest = DigestAlgorithm::Sha1;
        let mut mask_digest = DigestAlgorithm::Sha1;
        let mut salt = 20;
        for part in parameters.iter().flat_map(Element::reader) {
            let inner = Element::parse(part.content)?;
            match part.tag {
                tag if tag == context(0) => digest = DigestAlgorithm::read(&inner)?,
                tag if tag == context(1) => {
                    let mut mask = inner.reader();
                    if mask.read(asn1::OID)?.content != oid::MGF1 {
                        return None;
                    }
                    mask_digest = DigestAlgorithm::read(&mask.read(SEQUENCE)?)?;
                }
                tag if tag == context(2) => salt = usize::try_from(inner.number()?).ok()?,
                _ => {}
            }
        }
        // The RSA library uses one digest for both purposes, as every known signer does.
        (digest == mask_digest && salt <= 512).then_some(Self {
            algorithm: SignatureAlgorithm::RsaPss(digest),
            salt,
        })
    }
}

impl From<SignatureAlgorithm> for Scheme {
    fn from(algorithm: SignatureAlgorithm) -> Self {
        Self {
            algorithm,
            salt: algorithm.digest().size(),
        }
    }
}

/// The result of checking a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SignatureCheck {
    /// The key made the signature over exactly this data.
    Valid,
    /// It did not.
    Invalid,
    /// The key or algorithm is not supported, so nothing is known.
    Unsupported,
}

impl SignatureCheck {
    const fn from_result(is_valid: bool) -> Self {
        if is_valid { Self::Valid } else { Self::Invalid }
    }
}

/// Splits the DER form of an ECDSA signature into two numbers of `size` bytes each.
fn fixed_width(signature: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut parts = Element::parse(signature)?.reader();
    let mut out = vec![0; size * 2];
    for half in out.chunks_exact_mut(size) {
        let digits = parts.read(INTEGER)?.magnitude();
        let start = size.checked_sub(digits.len())?;
        half[start..].copy_from_slice(digits);
    }
    Some(out)
}

/// Writes two numbers of equal width as a DER sequence.
fn der_signature(fixed: &[u8]) -> Vec<u8> {
    let (r, s) = fixed.split_at(fixed.len() / 2);
    asn1::sequence([asn1::integer(r), asn1::integer(s)])
}

/// Checks an ECDSA signature with one of the curve crates.
macro_rules! check_curve {
    ($curve:ident, $size:literal, $point:expr, $digest:expr, $signature:expr) => {{
        use $curve::ecdsa::signature::hazmat::PrehashVerifier;
        use $curve::ecdsa::{Signature, VerifyingKey};
        let Ok(key) = VerifyingKey::from_sec1_bytes($point) else {
            return SignatureCheck::Unsupported;
        };
        let signature =
            fixed_width($signature, $size).and_then(|fixed| Signature::from_slice(&fixed).ok());
        SignatureCheck::from_result(
            signature.is_some_and(|signature| key.verify_prehash($digest, &signature).is_ok()),
        )
    }};
}

/// Signs a digest with one of the curve crates.
macro_rules! sign_curve {
    ($curve:ident, $key:expr, $digest:expr) => {{
        use $curve::ecdsa::Signature;
        use $curve::ecdsa::signature::hazmat::PrehashSigner;
        let signature: Signature = $key
            .sign_prehash($digest)
            .map_err(|error| ProtectError::Signer(error.into()))?;
        Ok(der_signature(signature.to_bytes().as_slice()))
    }};
}

/// Checks `signature` over `digest` with the key in `key_info`, a `SubjectPublicKeyInfo`.
pub(super) fn check(
    key_info: &Element<'_>,
    scheme: Scheme,
    digest: &[u8],
    signature: &[u8],
) -> SignatureCheck {
    let mut parts = key_info.reader();
    let (Some(algorithm), Some(key)) = (parts.read(SEQUENCE), parts.read(asn1::BIT_STRING)) else {
        return SignatureCheck::Unsupported;
    };
    let Some(key) = key.bits() else {
        return SignatureCheck::Unsupported;
    };
    let mut algorithm = algorithm.reader();
    let kind = algorithm.read(asn1::OID).map(|arcs| arcs.content);
    let hash = scheme.algorithm.digest();
    match (kind, scheme.algorithm) {
        (Some(oid::RSA | oid::RSA_PSS), SignatureAlgorithm::RsaPkcs1(_)) => match rsa_key(key) {
            Some(key) => {
                let result = key.verify(hash.pkcs1(), digest, signature);
                SignatureCheck::from_result(result.is_ok())
            }
            None => SignatureCheck::Unsupported,
        },
        (Some(oid::RSA | oid::RSA_PSS), SignatureAlgorithm::RsaPss(_)) => match rsa_key(key) {
            Some(key) => {
                SignatureCheck::from_result(hash.pss_verify(&key, scheme.salt, digest, signature))
            }
            None => SignatureCheck::Unsupported,
        },
        (Some(oid::EC_PUBLIC_KEY), SignatureAlgorithm::Ecdsa(_)) => {
            match algorithm.read(asn1::OID).map(|curve| curve.content) {
                Some(oid::P256) => check_curve!(p256, 32, key, digest, signature),
                Some(oid::P384) => check_curve!(p384, 48, key, digest, signature),
                Some(oid::P521) => check_curve!(p521, 66, key, digest, signature),
                _ => SignatureCheck::Unsupported,
            }
        }
        _ => SignatureCheck::Unsupported,
    }
}

fn uint_be(bytes: &[u8], min_len: usize) -> Option<BoxedUint> {
    let bits = u32::try_from(bytes.len().max(min_len).max(1))
        .ok()?
        .checked_mul(8)?;
    BoxedUint::from_be_slice(bytes, bits).ok()
}

fn rsa_key(key: &[u8]) -> Option<RsaPublicKey> {
    let mut parts = Element::parse(key)?.reader();
    let mod_bytes = parts.read(INTEGER)?.magnitude();
    let exp_bytes = parts.read(INTEGER)?.magnitude();
    let modulus = uint_be(mod_bytes, mod_bytes.len())?;
    let exponent = uint_be(exp_bytes, exp_bytes.len())?;
    RsaPublicKey::new_with_size_limits(modulus, exponent, RsaPublicKey::MIN_SIZE..=MAX_RSA_BITS)
        .ok()
}

/// A private key. The libraries behind it erase their copies when dropped.
pub(super) enum PrivateKey {
    Rsa(Box<RsaPrivateKey>),
    P256(p256::ecdsa::SigningKey),
    P384(p384::ecdsa::SigningKey),
    P521(p521::ecdsa::SigningKey),
}

impl PrivateKey {
    /// Reads a PKCS #8 private key.
    pub(super) fn from_pkcs8(data: &[u8]) -> Result<Self, ProtectError> {
        const DAMAGED: ProtectError = ProtectError::InvalidInput("the private key is damaged");
        let mut parts = Element::parse(data).ok_or(DAMAGED)?.reader();
        parts.read(INTEGER).ok_or(DAMAGED)?;
        let mut algorithm = parts.enter(SEQUENCE).ok_or(DAMAGED)?;
        let key = parts.read(asn1::OCTET_STRING).ok_or(DAMAGED)?;
        let kind = algorithm.read(asn1::OID).ok_or(DAMAGED)?.content;
        let mut key = Element::parse(key.content).ok_or(DAMAGED)?.reader();
        key.read(INTEGER).ok_or(DAMAGED)?;
        match kind {
            oid::RSA | oid::RSA_PSS => {
                // Modulus, public exponent, private exponent, and the two primes.
                let raw: Vec<&[u8]> = key
                    .take_while(|part| part.tag == INTEGER)
                    .take(5)
                    .map(|part| part.magnitude())
                    .collect();
                let [n_raw, e_raw, d_raw, p_raw, q_raw] =
                    <[&[u8]; 5]>::try_from(raw).map_err(|_| DAMAGED)?;
                let n_len = n_raw.len();
                let n = uint_be(n_raw, n_len).ok_or(DAMAGED)?;
                let e = uint_be(e_raw, e_raw.len()).ok_or(DAMAGED)?;
                let d = uint_be(d_raw, n_len).ok_or(DAMAGED)?;
                let p = uint_be(p_raw, n_len).ok_or(DAMAGED)?;
                let q = uint_be(q_raw, n_len).ok_or(DAMAGED)?;
                let key =
                    RsaPrivateKey::from_components(n, e, d, vec![p, q]).map_err(|_| DAMAGED)?;
                if key.size() < 128 || key.size() * 8 > MAX_RSA_BITS {
                    return Err(ProtectError::Unsupported("RSA key size"));
                }
                Ok(Self::Rsa(Box::new(key)))
            }
            oid::EC_PUBLIC_KEY => {
                let secret = key.read(asn1::OCTET_STRING).ok_or(DAMAGED)?.content;
                let curve = algorithm.read(asn1::OID).ok_or(DAMAGED)?.content;
                match curve {
                    oid::P256 => p256::ecdsa::SigningKey::from_slice(&padded(secret, 32))
                        .map(Self::P256)
                        .map_err(|_| DAMAGED),
                    oid::P384 => p384::ecdsa::SigningKey::from_slice(&padded(secret, 48))
                        .map(Self::P384)
                        .map_err(|_| DAMAGED),
                    oid::P521 => p521::ecdsa::SigningKey::from_slice(&padded(secret, 66))
                        .map(Self::P521)
                        .map_err(|_| DAMAGED),
                    _ => Err(ProtectError::Unsupported("elliptic curve of the key")),
                }
            }
            _ => Err(ProtectError::Unsupported("kind of private key")),
        }
    }

    /// Returns the usual algorithm for this key, with a digest no weaker than SHA-256.
    pub(super) const fn algorithm(&self) -> SignatureAlgorithm {
        match self {
            Self::Rsa(_) => SignatureAlgorithm::RsaPkcs1(DigestAlgorithm::Sha256),
            Self::P256(_) => SignatureAlgorithm::Ecdsa(DigestAlgorithm::Sha256),
            Self::P384(_) => SignatureAlgorithm::Ecdsa(DigestAlgorithm::Sha384),
            Self::P521(_) => SignatureAlgorithm::Ecdsa(DigestAlgorithm::Sha512),
        }
    }

    /// Returns whether the key can sign with `algorithm`.
    pub(super) const fn fits(&self, algorithm: SignatureAlgorithm) -> bool {
        matches!(
            (self, algorithm),
            (
                Self::Rsa(_),
                SignatureAlgorithm::RsaPkcs1(_) | SignatureAlgorithm::RsaPss(_)
            ) | (
                Self::P256(_) | Self::P384(_) | Self::P521(_),
                SignatureAlgorithm::Ecdsa(_)
            )
        )
    }

    pub(super) fn sign(
        &self,
        algorithm: SignatureAlgorithm,
        digest: &[u8],
    ) -> Result<Vec<u8>, ProtectError> {
        match self {
            Self::Rsa(key) => {
                let hash = algorithm.digest();
                // Random blinding hides the key from anyone who measures how long this takes.
                let signature = match algorithm {
                    SignatureAlgorithm::RsaPss(_) => hash.pss_sign(key, digest),
                    _ => key.sign(hash.pkcs1(), digest),
                };
                signature.map_err(|error| ProtectError::Signer(error.into()))
            }
            Self::P256(key) => sign_curve!(p256, key, digest),
            Self::P384(key) => sign_curve!(p384, key, digest),
            Self::P521(key) => sign_curve!(p521, key, digest),
        }
    }

    /// Returns whether `key_info` holds the public half of this key.
    pub(super) fn matches(&self, key_info: &Element<'_>) -> bool {
        let algorithm = self.algorithm();
        let digest = algorithm.digest().digest(&[b"RuPDF key check"]);
        self.sign(algorithm, &digest).is_ok_and(|signature| {
            check(key_info, algorithm.into(), &digest, &signature) == SignatureCheck::Valid
        })
    }
}

/// Fits a secret number to the width its curve needs.
fn padded(secret: &[u8], size: usize) -> Vec<u8> {
    let zeros = secret.iter().take_while(|byte| **byte == 0).count();
    let digits = &secret[zeros..];
    let mut out = vec![0; size.saturating_sub(digits.len())];
    out.extend_from_slice(digits);
    out
}
