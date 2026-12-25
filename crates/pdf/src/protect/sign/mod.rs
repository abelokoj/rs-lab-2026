//! Digital signatures, `PAdES` (B-B, B-T, B-LT, B-LTA), signature verification, and revision
//! history (ISO 32000-2, 12.8; ETSI EN 319 142-1; RFC 5652; RFC 3161; RFC 5280; RFC 7292).

mod appearance;
mod asn1;
mod certificate;
mod chain;
mod cms;
mod dss;
mod key;
mod oid;
mod pdf;
mod pkcs12;
mod revisions;
mod revocation;
mod signer;
#[cfg(test)]
pub(crate) mod testing;

pub use appearance::VisibleAppearance;
pub use certificate::Certificate;
pub use chain::{CertificateChain, ChainEnd, ChainProblem};
pub use key::{DigestAlgorithm, SignatureAlgorithm, SignatureCheck};
pub use pdf::{
    ByteRangeCoverage, Certification, FieldLock, LaterChanges, SignOptions, SignatureLevel,
    SignatureReport, TimestampReport, VerifyOptions, add_document_timestamp, add_ltv,
    clear_signature, sign_document, verify, verify_signature,
};
pub use revisions::{
    RevisionChange, RevisionDiff, RevisionInfo, diff_revisions, extract_revision, open_revision,
    revisions,
};
pub use revocation::RevocationStatus;
pub use signer::{KeySigner, Signer, TimestampSource, ValidationRequest, ValidationSource};
