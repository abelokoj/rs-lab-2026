//! Object identifiers, as their encoded arcs.

/// Object identifiers below 1.2.840.113549, the arc of RSA Security.
macro_rules! rsadsi {
    ($($arc:literal),+) => {
        &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, $($arc),+]
    };
}

pub(super) const RSA: &[u8] = rsadsi!(1, 1, 1);
pub(super) const RSA_SHA1: &[u8] = rsadsi!(1, 1, 5);
pub(super) const MGF1: &[u8] = rsadsi!(1, 1, 8);
pub(super) const RSA_PSS: &[u8] = rsadsi!(1, 1, 10);
pub(super) const RSA_SHA256: &[u8] = rsadsi!(1, 1, 11);
pub(super) const RSA_SHA384: &[u8] = rsadsi!(1, 1, 12);
pub(super) const RSA_SHA512: &[u8] = rsadsi!(1, 1, 13);

pub(super) const PBKDF2: &[u8] = rsadsi!(1, 5, 12);
pub(super) const PBES2: &[u8] = rsadsi!(1, 5, 13);

pub(super) const DATA: &[u8] = rsadsi!(1, 7, 1);
pub(super) const SIGNED_DATA: &[u8] = rsadsi!(1, 7, 2);
pub(super) const ENCRYPTED_DATA: &[u8] = rsadsi!(1, 7, 6);

pub(super) const EMAIL: &[u8] = rsadsi!(1, 9, 1);
pub(super) const CONTENT_TYPE: &[u8] = rsadsi!(1, 9, 3);
pub(super) const MESSAGE_DIGEST: &[u8] = rsadsi!(1, 9, 4);
pub(super) const SIGNING_TIME: &[u8] = rsadsi!(1, 9, 5);
pub(super) const X509_CERTIFICATE: &[u8] = rsadsi!(1, 9, 22, 1);
pub(super) const TIMESTAMP_INFO: &[u8] = rsadsi!(1, 9, 16, 1, 4);
pub(super) const SIGNING_CERTIFICATE: &[u8] = rsadsi!(1, 9, 16, 2, 12);
pub(super) const TIMESTAMP_TOKEN: &[u8] = rsadsi!(1, 9, 16, 2, 14);
pub(super) const SIGNING_CERTIFICATE_V2: &[u8] = rsadsi!(1, 9, 16, 2, 47);

pub(super) const PBE_SHA1_3DES: &[u8] = rsadsi!(1, 12, 1, 3);
pub(super) const PBE_SHA1_3DES_2KEY: &[u8] = rsadsi!(1, 12, 1, 4);
pub(super) const PBE_SHA1_RC2_128: &[u8] = rsadsi!(1, 12, 1, 5);
pub(super) const PBE_SHA1_RC2_40: &[u8] = rsadsi!(1, 12, 1, 6);
pub(super) const KEY_BAG: &[u8] = rsadsi!(1, 12, 10, 1, 1);
pub(super) const SHROUDED_KEY_BAG: &[u8] = rsadsi!(1, 12, 10, 1, 2);
pub(super) const CERTIFICATE_BAG: &[u8] = rsadsi!(1, 12, 10, 1, 3);
pub(super) const SAFE_CONTENTS_BAG: &[u8] = rsadsi!(1, 12, 10, 1, 6);

pub(super) const HMAC_SHA1: &[u8] = rsadsi!(2, 7);
pub(super) const HMAC_SHA256: &[u8] = rsadsi!(2, 9);
pub(super) const HMAC_SHA384: &[u8] = rsadsi!(2, 10);
pub(super) const HMAC_SHA512: &[u8] = rsadsi!(2, 11);
pub(super) const DES_EDE3_CBC: &[u8] = rsadsi!(3, 7);

/// Adobe's attribute with certificate revocation data, 1.2.840.113583.1.1.8.
pub(super) const REVOCATION_ARCHIVE: &[u8] =
    &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x2F, 0x01, 0x01, 0x08];

pub(super) const SHA1: &[u8] = &[0x2B, 0x0E, 0x03, 0x02, 0x1A];
pub(super) const SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
pub(super) const SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
pub(super) const SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];
pub(super) const AES128_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x02];
pub(super) const AES192_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x16];
pub(super) const AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2A];

pub(super) const EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
pub(super) const P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
pub(super) const P384: &[u8] = &[0x2B, 0x81, 0x04, 0x00, 0x22];
pub(super) const P521: &[u8] = &[0x2B, 0x81, 0x04, 0x00, 0x23];
pub(super) const ECDSA_SHA1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x01];
pub(super) const ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
pub(super) const ECDSA_SHA384: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x03];
pub(super) const ECDSA_SHA512: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x04];

pub(super) const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
pub(super) const COUNTRY: &[u8] = &[0x55, 0x04, 0x06];
pub(super) const LOCALITY: &[u8] = &[0x55, 0x04, 0x07];
pub(super) const STATE: &[u8] = &[0x55, 0x04, 0x08];
pub(super) const ORGANIZATION: &[u8] = &[0x55, 0x04, 0x0A];
pub(super) const ORGANIZATIONAL_UNIT: &[u8] = &[0x55, 0x04, 0x0B];

pub(super) const SUBJECT_KEY_ID: &[u8] = &[0x55, 0x1D, 0x0E];
pub(super) const KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x0F];
pub(super) const ALTERNATIVE_NAME: &[u8] = &[0x55, 0x1D, 0x11];
pub(super) const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13];
pub(super) const REVOCATION_LISTS: &[u8] = &[0x55, 0x1D, 0x1F];
pub(super) const CERTIFICATE_POLICIES: &[u8] = &[0x55, 0x1D, 0x20];
pub(super) const AUTHORITY_KEY_ID: &[u8] = &[0x55, 0x1D, 0x23];
pub(super) const EXTENDED_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x25];

/// Object identifiers below 1.3.6.1.5.5.7, the arc of PKIX.
macro_rules! pkix {
    ($($arc:literal),+) => {
        &[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, $($arc),+]
    };
}

pub(super) const AUTHORITY_ACCESS: &[u8] = pkix!(0x01, 0x01);
pub(super) const USE_TIMESTAMPING: &[u8] = pkix!(0x03, 0x08);
pub(super) const USE_OCSP: &[u8] = pkix!(0x03, 0x09);
pub(super) const OCSP: &[u8] = pkix!(0x30, 0x01);
pub(super) const OCSP_BASIC: &[u8] = pkix!(0x30, 0x01, 0x01);
pub(super) const ISSUER_CERTIFICATE: &[u8] = pkix!(0x30, 0x02);
