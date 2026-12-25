//! Keys that sign, and the network services that signatures may need.

use std::fmt;

use super::certificate::Certificate;
use super::key::{PrivateKey, SignatureAlgorithm};
use super::pkcs12;
use crate::protect::ProtectError;
use crate::protect::error::ExternalError;

/// A key that signs digests: from a file, the system's key store, or a hardware token.
pub trait Signer: Send + Sync {
    /// Returns the certificate of the key, then those of its issuers as far as known.
    fn certificates(&self) -> &[Certificate];

    /// Returns how this key signs. Its digest must not be SHA-1.
    fn algorithm(&self) -> SignatureAlgorithm;

    /// Signs `digest`, made with the digest of [`Signer::algorithm`].
    ///
    /// # Errors
    ///
    /// Fails if the key cannot be used, for example because the user refused.
    fn sign(&self, digest: &[u8]) -> Result<Vec<u8>, ExternalError>;
}

/// A signer whose key is in memory.
pub struct KeySigner {
    key: PrivateKey,
    certificates: Vec<Certificate>,
    algorithm: SignatureAlgorithm,
}

impl KeySigner {
    /// Opens a PKCS #12 file, which usually ends in `.p12` or `.pfx`.
    ///
    /// If it holds several keys, the first one with a certificate is used.
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::WrongPassword`] if the password is wrong,
    /// [`ProtectError::Unsupported`] for keys other than RSA and ECDSA with the curves P-256,
    /// P-384, and P-521, and [`ProtectError::InvalidInput`] if the file is damaged or has no key
    /// with a certificate.
    pub fn from_pkcs12(data: &[u8], password: &str) -> Result<Self, ProtectError> {
        let found = pkcs12::open(data, password)?;
        for key in found.keys {
            if let Some(chain) = order_chain(&key, &found.certificates) {
                return Ok(Self::with_chain(key, chain));
            }
        }
        Err(ProtectError::InvalidInput(
            "the key file has no certificate for its key",
        ))
    }

    /// Takes a private key in PKCS #8 form and its certificates, in any order.
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::InvalidInput`] if the key is damaged or no certificate belongs to
    /// it, and [`ProtectError::Unsupported`] for other kinds of keys.
    pub fn from_pkcs8(key: &[u8], certificates: &[Certificate]) -> Result<Self, ProtectError> {
        let key = PrivateKey::from_pkcs8(key)?;
        let chain = order_chain(&key, certificates).ok_or(ProtectError::InvalidInput(
            "no certificate belongs to the key",
        ))?;
        Ok(Self::with_chain(key, chain))
    }

    fn with_chain(key: PrivateKey, certificates: Vec<Certificate>) -> Self {
        Self {
            algorithm: key.algorithm(),
            key,
            certificates,
        }
    }

    /// Chooses another algorithm, such as RSA with probabilistic padding.
    ///
    /// # Errors
    ///
    /// Returns [`ProtectError::InvalidInput`] if the key is of another kind, or the digest is
    /// SHA-1.
    pub fn with_algorithm(mut self, algorithm: SignatureAlgorithm) -> Result<Self, ProtectError> {
        if !self.key.fits(algorithm) || algorithm.digest() == super::DigestAlgorithm::Sha1 {
            return Err(ProtectError::InvalidInput(
                "the algorithm does not suit the key",
            ));
        }
        self.algorithm = algorithm;
        Ok(self)
    }
}

/// Leaves out the key, so that it does not end up in logs.
impl fmt::Debug for KeySigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeySigner")
            .field("certificates", &self.certificates)
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

impl Signer for KeySigner {
    fn certificates(&self) -> &[Certificate] {
        &self.certificates
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        self.algorithm
    }

    fn sign(&self, digest: &[u8]) -> Result<Vec<u8>, ExternalError> {
        self.key
            .sign(self.algorithm, digest)
            .map_err(|error| match error {
                ProtectError::Signer(error) => error,
                other => other.into(),
            })
    }
}

/// Returns the certificate of `key` followed by its issuers.
fn order_chain(key: &PrivateKey, certificates: &[Certificate]) -> Option<Vec<Certificate>> {
    let own = certificates.iter().find(|certificate| {
        certificate
            .key_info()
            .is_some_and(|key_info| key.matches(&key_info))
    })?;
    let mut chain = vec![own.clone()];
    while let Some(last) = chain.last().filter(|last| !last.is_self_issued()) {
        let issuer = certificates
            .iter()
            .find(|issuer| last.names_issuer(issuer) && !chain.contains(issuer));
        match issuer {
            Some(issuer) => chain.push(issuer.clone()),
            None => break,
        }
    }
    Some(chain)
}

/// Gives time stamps, usually from a server (RFC 3161).
pub trait TimestampSource: Send + Sync {
    /// Sends a time stamp request in DER form and returns the server's response in DER form.
    ///
    /// Over HTTP, the request is the body of a `POST` with the content type
    /// `application/timestamp-query`.
    ///
    /// # Errors
    ///
    /// Fails if there is no response.
    fn timestamp(&self, request: &[u8]) -> Result<Vec<u8>, ExternalError>;
}

/// Something to fetch for checking a certificate later.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ValidationRequest {
    /// Ask an OCSP server whether a certificate was revoked: a `POST` with the content type
    /// `application/ocsp-request`.
    Ocsp {
        /// The address of the server.
        url: String,
        /// The request in DER form.
        request: Vec<u8>,
    },
    /// Fetch a revocation list.
    RevocationList {
        /// Its address.
        url: String,
    },
    /// Fetch the certificate of an issuer.
    IssuerCertificate {
        /// Its address.
        url: String,
    },
}

/// Fetches what proves that a certificate was valid.
///
/// The addresses come from certificates inside the document, so an implementation should refuse
/// those it does not want to contact, such as addresses in the local network.
pub trait ValidationSource: Send + Sync {
    /// Returns the body of the response.
    ///
    /// # Errors
    ///
    /// Fails if there is no response. Another address is then tried, if the certificate has one.
    fn fetch(&self, request: &ValidationRequest) -> Result<Vec<u8>, ExternalError>;
}
