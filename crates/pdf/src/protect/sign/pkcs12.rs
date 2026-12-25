//! Key files in PKCS #12 form (RFC 7292), with the encryption of PKCS #5 (RFC 8018).

use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use rupdf_codec::crypto::{Padding, aes_cbc_decrypt};
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};

use super::asn1::{self, Element, INTEGER, OCTET_STRING, Reader, SEQUENCE, context};
use super::certificate::Certificate;
use super::key::{DigestAlgorithm, PrivateKey};
use super::oid;
use crate::protect::ProtectError;

/// Rounds of key derivation accepted. More would only serve to waste time.
const MAX_ROUNDS: u64 = 10_000_000;

/// Bags inside bags.
const MAX_DEPTH: usize = 8;

const DAMAGED: ProtectError = ProtectError::InvalidInput("the key file is damaged");

/// What a derived key is for (RFC 7292, B.3).
#[derive(Clone, Copy)]
enum Purpose {
    Key = 1,
    InitialVector = 2,
    Mac = 3,
}

/// What a key file holds.
#[derive(Default)]
pub(super) struct KeyFile {
    pub(super) keys: Vec<PrivateKey>,
    pub(super) certificates: Vec<Certificate>,
    /// Why a key could not be read, if one could not.
    problem: Option<ProtectError>,
}

/// The password in the two forms that key files use.
struct Password<'a> {
    text: &'a str,
    /// UTF-16 with a zero at the end.
    wide: Vec<u8>,
}

/// Opens a key file.
pub(super) fn open(data: &[u8], password: &str) -> Result<KeyFile, ProtectError> {
    let mut parts = Element::parse(data).ok_or(DAMAGED)?.reader();
    parts.read(INTEGER).ok_or(DAMAGED)?;
    let safe = parts.read(SEQUENCE).ok_or(DAMAGED)?;
    let (kind, content) = content_info(&safe).ok_or(DAMAGED)?;
    if kind != oid::DATA {
        return Err(ProtectError::Unsupported(
            "key files protected by a public key",
        ));
    }
    let safe = content.ok_or(DAMAGED)?.octets();
    let units = password.encode_utf16().chain([0]);
    let mut password = Password {
        text: password,
        wide: units.flat_map(u16::to_be_bytes).collect(),
    };
    if let Some(mac) = parts.read(SEQUENCE)
        && !check_mac(&mac, &safe, &password.wide)?
    {
        // Some programs leave out the final zero of an empty password.
        if password.text.is_empty() && check_mac(&mac, &safe, &[])? {
            password.wide.clear();
        } else {
            return Err(ProtectError::WrongPassword);
        }
    }

    let mut found = KeyFile::default();
    for part in Element::parse(&safe).ok_or(DAMAGED)?.reader() {
        let (kind, content) = content_info(&part).ok_or(DAMAGED)?;
        let content = content.ok_or(DAMAGED)?;
        let bags = match kind {
            oid::DATA => content.octets(),
            oid::ENCRYPTED_DATA => {
                let mut parts = content.reader();
                parts.read(INTEGER).ok_or(DAMAGED)?;
                let mut inner = parts.enter(SEQUENCE).ok_or(DAMAGED)?;
                inner.read(asn1::OID).ok_or(DAMAGED)?;
                let algorithm = inner.read(SEQUENCE).ok_or(DAMAGED)?;
                let data = inner.next().ok_or(DAMAGED)?.octets();
                decrypt(&algorithm, &data, &password)?
            }
            _ => continue,
        };
        found.read_bags(&bags, &password, 0)?;
    }
    match (found.keys.is_empty(), found.problem.take()) {
        (true, Some(problem)) => Err(problem),
        (true, None) => Err(ProtectError::InvalidInput(
            "the key file has no private key",
        )),
        _ => Ok(found),
    }
}

/// Splits a content info into its kind and content.
pub(super) fn content_info<'a>(info: &Element<'a>) -> Option<(&'a [u8], Option<Element<'a>>)> {
    let mut parts = info.reader();
    let kind = parts.read(asn1::OID)?.content;
    let content = parts.enter(context(0)).and_then(|mut inner| inner.next());
    Some((kind, content))
}

impl KeyFile {
    fn read_bags(
        &mut self,
        data: &[u8],
        password: &Password<'_>,
        depth: usize,
    ) -> Result<(), ProtectError> {
        if depth > MAX_DEPTH {
            return Err(DAMAGED);
        }
        let bags = Element::parse(data).ok_or(DAMAGED)?;
        for bag in bags.reader() {
            let Some((kind, Some(value))) = content_info(&bag) else {
                continue;
            };
            match kind {
                oid::KEY_BAG => self.add_key(value.raw),
                oid::SHROUDED_KEY_BAG => {
                    let mut parts = value.reader();
                    let algorithm = parts.read(SEQUENCE).ok_or(DAMAGED)?;
                    let data = parts.read(OCTET_STRING).ok_or(DAMAGED)?;
                    let key = decrypt(&algorithm, &data.octets(), password)?;
                    self.add_key(&key);
                }
                oid::CERTIFICATE_BAG => {
                    if let Some((oid::X509_CERTIFICATE, Some(data))) = content_info(&value) {
                        let certificate = Certificate::from_der(&data.octets());
                        self.certificates.extend(certificate);
                    }
                }
                oid::SAFE_CONTENTS_BAG => self.read_bags(value.raw, password, depth + 1)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn add_key(&mut self, data: &[u8]) {
        match PrivateKey::from_pkcs8(data) {
            Ok(key) => self.keys.push(key),
            Err(error) => self.problem = Some(error),
        }
    }
}

/// Reads a count of rounds.
fn rounds(count: Option<Element<'_>>) -> Result<u32, ProtectError> {
    let Some(count) = count else {
        return Ok(1);
    };
    count
        .number()
        .filter(|count| (1..=MAX_ROUNDS).contains(count))
        .and_then(|count| u32::try_from(count).ok())
        .ok_or(ProtectError::LimitExceeded("rounds of key derivation"))
}

/// Returns whether the authentication code fits, taking an unknown kind of code as fitting.
fn check_mac(mac: &Element<'_>, data: &[u8], password: &[u8]) -> Result<bool, ProtectError> {
    fn verify<M: Mac + hmac::digest::KeyInit>(key: &[u8], data: &[u8], wanted: &[u8]) -> bool {
        <M as Mac>::new_from_slice(key)
            .is_ok_and(|mac| mac.chain_update(data).verify_slice(wanted).is_ok())
    }
    let mut parts = mac.reader();
    let mut info = parts.enter(SEQUENCE).ok_or(DAMAGED)?;
    let algorithm = info.read(SEQUENCE).ok_or(DAMAGED)?;
    let wanted = info.read(OCTET_STRING).ok_or(DAMAGED)?.octets();
    let salt = parts.read(OCTET_STRING).ok_or(DAMAGED)?.octets();
    let rounds = rounds(parts.read(INTEGER))?;
    // Codes of the newer kind (RFC 9579) are not checked: wrong passwords then show when the key
    // is decrypted.
    let Some(digest) = DigestAlgorithm::read(&algorithm) else {
        return Ok(true);
    };
    let key = derive(digest, password, &salt, Purpose::Mac, rounds, wanted.len());
    Ok(match digest {
        DigestAlgorithm::Sha1 => verify::<Hmac<Sha1>>(&key, data, &wanted),
        DigestAlgorithm::Sha256 => verify::<Hmac<Sha256>>(&key, data, &wanted),
        DigestAlgorithm::Sha384 => verify::<Hmac<Sha384>>(&key, data, &wanted),
        DigestAlgorithm::Sha512 => verify::<Hmac<Sha512>>(&key, data, &wanted),
    })
}

/// Derives `length` bytes from a password (RFC 7292, B.2).
fn derive(
    digest: DigestAlgorithm,
    password: &[u8],
    salt: &[u8],
    purpose: Purpose,
    rounds: u32,
    length: usize,
) -> Vec<u8> {
    let block = match digest {
        DigestAlgorithm::Sha1 | DigestAlgorithm::Sha256 => 64,
        DigestAlgorithm::Sha384 | DigestAlgorithm::Sha512 => 128,
    };
    // Repeats the bytes up to a whole number of blocks.
    let fill = |bytes: &[u8]| -> Vec<u8> {
        let length = bytes.len().div_ceil(block) * block;
        bytes.iter().copied().cycle().take(length).collect()
    };
    let start = vec![purpose as u8; block];
    let mut input = fill(salt);
    input.extend(fill(password));
    let mut out = Vec::new();
    while out.len() < length {
        let mut hash = digest.digest(&[&start, &input]);
        for _ in 1..rounds {
            hash = digest.digest(&[&hash]);
        }
        out.extend_from_slice(&hash);
        let addend = fill(&hash);
        for part in input.chunks_exact_mut(block) {
            // Adds the hash and 1 as big-endian numbers, letting the top overflow.
            let mut carry = 1_u16;
            for (byte, add) in part.iter_mut().zip(&addend).rev() {
                let sum = u16::from(*byte) + u16::from(*add) + carry;
                *byte = sum.to_be_bytes()[1];
                carry = sum >> 8;
            }
        }
    }
    out.truncate(length);
    out
}

/// Decrypts data under a password.
fn decrypt(
    algorithm: &Element<'_>,
    data: &[u8],
    password: &Password<'_>,
) -> Result<Vec<u8>, ProtectError> {
    let mut parts = algorithm.reader();
    let kind = parts.read(asn1::OID).ok_or(DAMAGED)?.content;
    let mut parameters = parts.enter(SEQUENCE).ok_or(DAMAGED)?;
    if kind == oid::PBES2 {
        return decrypt_pbes2(&mut parameters, data, password.text);
    }
    let salt = parameters.read(OCTET_STRING).ok_or(DAMAGED)?.octets();
    let rounds = rounds(parameters.read(INTEGER))?;
    let make = |purpose, length| {
        derive(
            DigestAlgorithm::Sha1,
            &password.wide,
            &salt,
            purpose,
            rounds,
            length,
        )
    };
    let vector = make(Purpose::InitialVector, 8);
    match kind {
        oid::PBE_SHA1_3DES => cbc_decrypt::<des::TdesEde3>(&make(Purpose::Key, 24), &vector, data),
        oid::PBE_SHA1_3DES_2KEY => {
            let mut key = make(Purpose::Key, 16);
            key.extend_from_within(..8);
            cbc_decrypt::<des::TdesEde3>(&key, &vector, data)
        }
        oid::PBE_SHA1_RC2_128 => rc2_cbc_decrypt(&make(Purpose::Key, 16), 128, &vector, data),
        oid::PBE_SHA1_RC2_40 => rc2_cbc_decrypt(&make(Purpose::Key, 5), 40, &vector, data),
        _ => Err(ProtectError::Unsupported("encryption of the key file")),
    }
}

/// Decrypts with a cipher of 8-byte blocks. Wrong padding means a wrong password.
fn cbc_decrypt<C>(key: &[u8], vector: &[u8], data: &[u8]) -> Result<Vec<u8>, ProtectError>
where
    cbc::Decryptor<C>: KeyIvInit + BlockDecryptMut,
    C: BlockDecryptMut + cbc::cipher::BlockCipher,
{
    let cipher =
        <cbc::Decryptor<C> as KeyIvInit>::new_from_slices(key, vector).map_err(|_| DAMAGED)?;
    let mut buffer = data.to_vec();
    let length = cipher
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|_| ProtectError::WrongPassword)?
        .len();
    buffer.truncate(length);
    Ok(buffer)
}

/// Permutation table of RC2 (RFC 2268, section 2).
const RC2_PITABLE: [u8; 256] = [
    0xD9, 0x78, 0xF9, 0xC4, 0x19, 0xDD, 0xB5, 0xED, 0x28, 0xE9, 0xFD, 0x79, 0x4A, 0xA0, 0xD8, 0x9D,
    0xC6, 0x7E, 0x37, 0x83, 0x2B, 0x76, 0x53, 0x8E, 0x62, 0x4C, 0x64, 0x88, 0x44, 0x8B, 0xFB, 0xA2,
    0x17, 0x9A, 0x59, 0xF5, 0x87, 0xB3, 0x4F, 0x13, 0x61, 0x45, 0x6D, 0x8D, 0x09, 0x81, 0x7D, 0x32,
    0xBD, 0x8F, 0x40, 0xEB, 0x86, 0xB7, 0x7B, 0x0B, 0xF0, 0x95, 0x21, 0x22, 0x5C, 0x6B, 0x4E, 0x82,
    0x54, 0xD6, 0x65, 0x93, 0xCE, 0x60, 0xB2, 0x1C, 0x73, 0x56, 0xC0, 0x14, 0xA7, 0x8C, 0xF1, 0xDC,
    0x12, 0x75, 0xCA, 0x1F, 0x3B, 0xBE, 0xE4, 0xD1, 0x42, 0x3D, 0xD4, 0x30, 0xA3, 0x3C, 0xB6, 0x26,
    0x6F, 0xBF, 0x0E, 0xDA, 0x46, 0x69, 0x07, 0x57, 0x27, 0xF2, 0x1D, 0x9B, 0xBC, 0x94, 0x43, 0x03,
    0xF8, 0x11, 0xC7, 0xF6, 0x90, 0xEF, 0x3E, 0xE7, 0x06, 0xC3, 0xD5, 0x2F, 0xC8, 0x66, 0x1E, 0xD7,
    0x08, 0xE8, 0xEA, 0xDE, 0x80, 0x52, 0xEE, 0xF7, 0x84, 0xAA, 0x72, 0xAC, 0x35, 0x4D, 0x6A, 0x2A,
    0x96, 0x1A, 0xD2, 0x71, 0x5A, 0x15, 0x49, 0x74, 0x4B, 0x9F, 0xD0, 0x5E, 0x04, 0x18, 0xA4, 0xEC,
    0xC2, 0xE0, 0x41, 0x6E, 0x0F, 0x51, 0xCB, 0xCC, 0x24, 0x91, 0xAF, 0x50, 0xA1, 0xF4, 0x70, 0x39,
    0x99, 0x7C, 0x3A, 0x85, 0x23, 0xB8, 0xB4, 0x7A, 0xFC, 0x02, 0x36, 0x5B, 0x25, 0x55, 0x97, 0x31,
    0x2D, 0x5D, 0xFA, 0x98, 0xE3, 0x8A, 0x92, 0xAE, 0x05, 0xDF, 0x29, 0x10, 0x67, 0x6C, 0xBA, 0xC9,
    0xD3, 0x00, 0xE6, 0xCF, 0xE1, 0x9E, 0xA8, 0x2C, 0x63, 0x16, 0x01, 0x3F, 0x58, 0xE2, 0x89, 0xA9,
    0x0D, 0x38, 0x34, 0x1B, 0xAB, 0x33, 0xFF, 0xB0, 0xBB, 0x48, 0x0C, 0x5F, 0xB9, 0xB1, 0xCD, 0x2E,
    0xC5, 0xF3, 0xDB, 0x47, 0xE5, 0xA5, 0x9C, 0x77, 0x0A, 0xA6, 0x20, 0x68, 0xFE, 0x7F, 0xC1, 0xAD,
];

/// Expands an RC2 key to 64 16-bit subkeys with `effective_bits` strength (RFC 2268, section 2).
fn rc2_expand_key(key: &[u8], effective_bits: usize) -> Option<[u16; 64]> {
    if key.is_empty() || key.len() > 128 || effective_bits == 0 || effective_bits > 1024 {
        return None;
    }
    let mut expanded = [0_u8; 128];
    let t = key.len();
    expanded[..t].copy_from_slice(key);
    for i in t..128 {
        let sum = expanded[i - 1].wrapping_add(expanded[i - t]);
        expanded[i] = RC2_PITABLE[usize::from(sum)];
    }
    let t8 = effective_bits.div_ceil(8);
    let tm = 0xFF_u8 >> (8 * t8 - effective_bits);
    let pivot = 128 - t8;
    expanded[pivot] = RC2_PITABLE[usize::from(expanded[pivot] & tm)];
    for i in (0..pivot).rev() {
        expanded[i] = RC2_PITABLE[usize::from(expanded[i + 1] ^ expanded[i + t8])];
    }
    let mut words = [0_u16; 64];
    for (word, &pair) in words.iter_mut().zip(expanded.as_chunks::<2>().0) {
        *word = u16::from_le_bytes(pair);
    }
    Some(words)
}

/// Decrypts one 8-byte RC2 block (RFC 2268, section 4).
fn rc2_decrypt_block(k: &[u16; 64], block: [u8; 8]) -> [u8; 8] {
    let mut r = [
        u16::from_le_bytes([block[0], block[1]]),
        u16::from_le_bytes([block[2], block[3]]),
        u16::from_le_bytes([block[4], block[5]]),
        u16::from_le_bytes([block[6], block[7]]),
    ];
    let mut j = 63_usize;
    let r_mix = |r: &mut [u16; 4], j: &mut usize| {
        r[3] = r[3]
            .rotate_right(5)
            .wrapping_sub(k[*j])
            .wrapping_sub(r[2] & r[1])
            .wrapping_sub(!r[2] & r[0]);
        *j = j.saturating_sub(1);
        r[2] = r[2]
            .rotate_right(3)
            .wrapping_sub(k[*j])
            .wrapping_sub(r[1] & r[0])
            .wrapping_sub(!r[1] & r[3]);
        *j = j.saturating_sub(1);
        r[1] = r[1]
            .rotate_right(2)
            .wrapping_sub(k[*j])
            .wrapping_sub(r[0] & r[3])
            .wrapping_sub(!r[0] & r[2]);
        *j = j.saturating_sub(1);
        r[0] = r[0]
            .rotate_right(1)
            .wrapping_sub(k[*j])
            .wrapping_sub(r[3] & r[2])
            .wrapping_sub(!r[3] & r[1]);
        *j = j.saturating_sub(1);
    };
    let r_mash = |r: &mut [u16; 4]| {
        r[3] = r[3].wrapping_sub(k[usize::from(r[2] & 63)]);
        r[2] = r[2].wrapping_sub(k[usize::from(r[1] & 63)]);
        r[1] = r[1].wrapping_sub(k[usize::from(r[0] & 63)]);
        r[0] = r[0].wrapping_sub(k[usize::from(r[3] & 63)]);
    };
    for _ in 0..5 {
        r_mix(&mut r, &mut j);
    }
    r_mash(&mut r);
    for _ in 0..6 {
        r_mix(&mut r, &mut j);
    }
    r_mash(&mut r);
    for _ in 0..5 {
        r_mix(&mut r, &mut j);
    }
    let mut out = [0_u8; 8];
    for (chunk, word) in out.as_chunks_mut::<2>().0.iter_mut().zip(r) {
        *chunk = word.to_le_bytes();
    }
    out
}

/// Decrypts RC2-CBC with PKCS #7 padding.
fn rc2_cbc_decrypt(
    key: &[u8],
    effective_bits: usize,
    vector: &[u8],
    data: &[u8],
) -> Result<Vec<u8>, ProtectError> {
    let subkeys = rc2_expand_key(key, effective_bits).ok_or(DAMAGED)?;
    let mut previous = <[u8; 8]>::try_from(vector).map_err(|_| DAMAGED)?;
    if data.is_empty() || !data.len().is_multiple_of(8) {
        return Err(ProtectError::WrongPassword);
    }
    let mut out = Vec::with_capacity(data.len());
    for &block in data.as_chunks::<8>().0 {
        let mut plain = rc2_decrypt_block(&subkeys, block);
        for (byte, mask) in plain.iter_mut().zip(previous) {
            *byte ^= mask;
        }
        out.extend_from_slice(&plain);
        previous = block;
    }
    let pad = usize::from(*out.last().ok_or(ProtectError::WrongPassword)?);
    if !(1..=8).contains(&pad) || pad > out.len() {
        return Err(ProtectError::WrongPassword);
    }
    if out[out.len() - pad..]
        .iter()
        .any(|&byte| usize::from(byte) != pad)
    {
        return Err(ProtectError::WrongPassword);
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

fn decrypt_pbes2(
    parameters: &mut Reader<'_>,
    data: &[u8],
    password: &str,
) -> Result<Vec<u8>, ProtectError> {
    let mut derivation = parameters.enter(SEQUENCE).ok_or(DAMAGED)?;
    if derivation.read(asn1::OID).ok_or(DAMAGED)?.content != oid::PBKDF2 {
        return Err(ProtectError::Unsupported("key derivation of the key file"));
    }
    let mut derivation = derivation.enter(SEQUENCE).ok_or(DAMAGED)?;
    let salt = derivation.read(OCTET_STRING).ok_or(DAMAGED)?.octets();
    let rounds = rounds(derivation.read(INTEGER))?;
    // The length of the key follows from the cipher.
    derivation.read(INTEGER);
    let function = derivation
        .enter(SEQUENCE)
        .and_then(|mut function| function.read(asn1::OID))
        .map_or(oid::HMAC_SHA1, |arcs| arcs.content);

    let mut cipher = parameters.enter(SEQUENCE).ok_or(DAMAGED)?;
    let kind = cipher.read(asn1::OID).ok_or(DAMAGED)?.content;
    let vector = cipher.read(OCTET_STRING).ok_or(DAMAGED)?.octets();
    let mut key = vec![
        0;
        match kind {
            oid::AES128_CBC => 16,
            oid::AES192_CBC | oid::DES_EDE3_CBC => 24,
            oid::AES256_CBC => 32,
            _ => return Err(ProtectError::Unsupported("cipher of the key file")),
        }
    ];
    let password = password.as_bytes();
    match function {
        oid::HMAC_SHA1 => pbkdf2::pbkdf2_hmac::<Sha1>(password, &salt, rounds, &mut key),
        oid::HMAC_SHA256 => pbkdf2::pbkdf2_hmac::<Sha256>(password, &salt, rounds, &mut key),
        oid::HMAC_SHA384 => pbkdf2::pbkdf2_hmac::<Sha384>(password, &salt, rounds, &mut key),
        oid::HMAC_SHA512 => pbkdf2::pbkdf2_hmac::<Sha512>(password, &salt, rounds, &mut key),
        _ => return Err(ProtectError::Unsupported("key derivation of the key file")),
    }
    if kind == oid::DES_EDE3_CBC {
        return cbc_decrypt::<des::TdesEde3>(&key, &vector, data);
    }
    let vector = <[u8; 16]>::try_from(vector.as_slice()).map_err(|_| DAMAGED)?;
    aes_cbc_decrypt(&key, &vector, data, Padding::Pkcs7).map_err(|_| ProtectError::WrongPassword)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_derive_as_in_known_vectors() {
        // Widely published vectors for the derivation of RFC 7292: password "smeg".
        let password: Vec<u8> = "smeg\0".encode_utf16().flat_map(u16::to_be_bytes).collect();
        let key = derive(
            DigestAlgorithm::Sha1,
            &password,
            &[0x0A, 0x58, 0xCF, 0x64, 0x53, 0x0D, 0x82, 0x3F],
            Purpose::Key,
            1,
            24,
        );
        assert_eq!(
            key,
            [
                0x8A, 0xAA, 0xE6, 0x29, 0x7B, 0x6C, 0xB0, 0x46, 0x42, 0xAB, 0x5B, 0x07, 0x78, 0x51,
                0x28, 0x4E, 0xB7, 0x12, 0x8F, 0x1A, 0x2A, 0x7F, 0xBC, 0xA3,
            ]
        );
    }

    #[test]
    fn damage_is_an_error() {
        assert!(matches!(open(b"", ""), Err(ProtectError::InvalidInput(_))));
        assert!(open(&[0x30, 0x80, 0, 0], "x").is_err());
    }

    #[test]
    fn rc2_matches_rfc_2268_vectors() {
        // RFC 2268 section 5: effective key 63 bits, 8-byte zero key.
        let k63 = rc2_expand_key(&[0; 8], 63).expect("expands");
        assert_eq!(
            rc2_decrypt_block(&k63, [0xEB, 0xB7, 0x73, 0xF9, 0x93, 0x27, 0x8E, 0xFF]),
            [0; 8]
        );
        // RFC 2268 section 5: effective key 64 bits, 1-byte 0x88 key.
        let k64 = rc2_expand_key(&[0x88], 64).expect("expands");
        assert_eq!(
            rc2_decrypt_block(&k64, [0x61, 0xA8, 0xA2, 0x44, 0xAD, 0xAC, 0xCC, 0xF0]),
            [0; 8]
        );
        // RFC 2268 section 5: effective key 128 bits, 16-byte key.
        let k128 = rc2_expand_key(
            &[
                0x88, 0xBC, 0xA9, 0x0E, 0x90, 0x87, 0x5A, 0x7F, 0x0F, 0x79, 0xC3, 0x84, 0x62, 0x7B,
                0xAF, 0xB2,
            ],
            128,
        )
        .expect("expands");
        assert_eq!(
            rc2_decrypt_block(&k128, [0x22, 0x69, 0x55, 0x2A, 0xB0, 0xF8, 0x5C, 0xA6]),
            [0; 8]
        );
    }
}
