//! Ciphers, digests and random bytes used by document formats.
//!
//! MD5, SHA-1, RC4 and AES in ECB mode are broken or weak. They are here because PDF and other
//! formats require them to read existing files; do not use them to protect new data.

use std::error::Error;
use std::fmt;
use std::hint::black_box;

use aes::cipher::block_padding::NoPadding;
use aes::cipher::{
    BlockDecrypt, BlockDecryptMut, BlockEncrypt, BlockEncryptMut, KeyInit, KeyIvInit,
};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, Payload};
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};

/// Bytes in an AES block.
const BLOCK: usize = 16;

/// Why a cryptographic operation failed.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CryptoError {
    /// The key has a length, in bytes, that the cipher does not accept.
    InvalidKeyLength(usize),
    /// The data does not fill whole blocks.
    IncompleteBlock {
        /// The result for the whole blocks, without any padding removed.
        data: Vec<u8>,
    },
    /// The padding is malformed: the key is wrong or the data is damaged.
    InvalidPadding {
        /// The decrypted data with the malformed padding still in place.
        data: Vec<u8>,
    },
    /// The authentication tag does not match, so nothing about the data can be trusted.
    NotAuthentic,
    /// The data is too long for one AES-GCM message.
    TooLong,
    /// The operating system gave no random bytes.
    RandomUnavailable,
}

impl CryptoError {
    /// The data that was decrypted despite the error, for callers that accept damaged files.
    ///
    /// Do not let someone who can send you chosen data learn whether this returned `None`: that
    /// answer is enough to decrypt messages (a padding oracle).
    #[must_use]
    pub fn into_data(self) -> Option<Vec<u8>> {
        match self {
            Self::IncompleteBlock { data } | Self::InvalidPadding { data } => Some(data),
            _ => None,
        }
    }
}

/// Leaves out decrypted data, so that it does not end up in logs.
impl fmt::Debug for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CryptoError({self})")
    }
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKeyLength(length) => write!(f, "invalid key length: {length} bytes"),
            Self::IncompleteBlock { .. } => f.write_str("data does not fill whole cipher blocks"),
            Self::InvalidPadding { .. } => f.write_str("invalid cipher padding"),
            Self::NotAuthentic => f.write_str("authentication tag does not match"),
            Self::TooLong => f.write_str("data is too long to encrypt"),
            Self::RandomUnavailable => f.write_str("no random bytes available"),
        }
    }
}

impl Error for CryptoError {}

/// How the last block of a message is filled up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Padding {
    /// Not at all: the message must fill whole blocks.
    None,
    /// With 1 to 16 bytes that each hold their own count (PKCS #7), as PDF requires.
    Pkcs7,
}

/// Computes the MD5 digest of `data`.
#[must_use]
pub fn md5(data: &[u8]) -> [u8; 16] {
    Md5::digest(data).into()
}

/// Computes the SHA-1 digest of `data`.
#[must_use]
pub fn sha1(data: &[u8]) -> [u8; 20] {
    Sha1::digest(data).into()
}

/// Computes the SHA-256 digest of `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Computes the SHA-384 digest of `data`.
#[must_use]
pub fn sha384(data: &[u8]) -> [u8; 48] {
    Sha384::digest(data).into()
}

/// Computes the SHA-512 digest of `data`.
#[must_use]
pub fn sha512(data: &[u8]) -> [u8; 64] {
    Sha512::digest(data).into()
}

/// Encrypts or decrypts `data` with RC4; both are the same operation.
///
/// Only the first 256 bytes of `key` count. An empty key is not valid RC4 and returns `data`
/// unchanged.
#[must_use]
pub fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    let mut state: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0_u8;
    for (i, key_byte) in (0..256).zip(key.iter().cycle()) {
        j = j.wrapping_add(state[i]).wrapping_add(*key_byte);
        state.swap(i, usize::from(j));
    }
    let (mut i, mut j) = (0_u8, 0_u8);
    data.iter()
        .map(|byte| {
            i = i.wrapping_add(1);
            j = j.wrapping_add(state[usize::from(i)]);
            state.swap(usize::from(i), usize::from(j));
            let index = state[usize::from(i)].wrapping_add(state[usize::from(j)]);
            byte ^ state[usize::from(index)]
        })
        .collect()
}

/// Encrypts or decrypts `data` with `ChaCha20` (RFC 8439); both are the same operation.
///
/// `counter` is the number of the first 64-byte block, usually 0 or 1. Never use a key and nonce
/// for two messages. One message must stay under 256 GiB, after which the key stream repeats.
#[must_use]
pub fn chacha20(key: &[u8; 32], nonce: &[u8; 12], counter: u32, data: &[u8]) -> Vec<u8> {
    let word = |bytes: &[u8], i: usize| {
        u32::from_le_bytes([
            bytes[i * 4],
            bytes[i * 4 + 1],
            bytes[i * 4 + 2],
            bytes[i * 4 + 3],
        ])
    };
    let mut input: [u32; 16] = std::array::from_fn(|i| match i {
        0..=3 => word(b"expand 32-byte k", i),
        4..=11 => word(key, i - 4),
        12 => counter,
        _ => word(nonce, i - 13),
    });
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(64) {
        let mut state = input;
        for _ in 0..10 {
            quarter_round(&mut state, [0, 4, 8, 12]);
            quarter_round(&mut state, [1, 5, 9, 13]);
            quarter_round(&mut state, [2, 6, 10, 14]);
            quarter_round(&mut state, [3, 7, 11, 15]);
            quarter_round(&mut state, [0, 5, 10, 15]);
            quarter_round(&mut state, [1, 6, 11, 12]);
            quarter_round(&mut state, [2, 7, 8, 13]);
            quarter_round(&mut state, [3, 4, 9, 14]);
        }
        let key_stream = state
            .iter()
            .zip(&input)
            .flat_map(|(a, b)| a.wrapping_add(*b).to_le_bytes());
        out.extend(chunk.iter().zip(key_stream).map(|(a, b)| a ^ b));
        input[12] = input[12].wrapping_add(1);
    }
    out
}

/// Mixes the four words of `state` at the given places.
fn quarter_round(state: &mut [u32; 16], [a, b, c, d]: [usize; 4]) {
    for (left, right) in [(16, 12), (8, 7)] {
        state[a] = state[a].wrapping_add(state[b]);
        state[d] = (state[d] ^ state[a]).rotate_left(left);
        state[c] = state[c].wrapping_add(state[d]);
        state[b] = (state[b] ^ state[c]).rotate_left(right);
    }
}

/// Runs `$run` with `$cipher` naming the AES variant that fits the length of `$key`.
macro_rules! with_aes {
    ($key:expr, $cipher:ident => $run:expr) => {
        match $key.len() {
            16 => {
                type $cipher = Aes128;
                $run
            }
            24 => {
                type $cipher = Aes192;
                $run
            }
            32 => {
                type $cipher = Aes256;
                $run
            }
            length => Err(CryptoError::InvalidKeyLength(length)),
        }
    };
}

/// Decrypts AES in CBC mode with a 16, 24 or 32 byte key.
///
/// # Errors
///
/// Fails on a wrong key length, on data that does not fill whole blocks, and on bad padding. In
/// the last two cases [`CryptoError::into_data`] still gives the decrypted data.
pub fn aes_cbc_decrypt(
    key: &[u8],
    iv: &[u8; 16],
    data: &[u8],
    padding: Padding,
) -> Result<Vec<u8>, CryptoError> {
    let whole = data.len() - data.len() % BLOCK;
    let mut out = data[..whole].to_vec();
    with_aes!(key, Cipher => {
        cbc::Decryptor::<Cipher>::new_from_slices(key, iv)
            .map_err(|_| CryptoError::InvalidKeyLength(key.len()))?
            .decrypt_padded_mut::<NoPadding>(&mut out)
            .map(<[u8]>::len)
            .map_err(|_| CryptoError::IncompleteBlock { data: Vec::new() })
    })?;
    if whole < data.len() {
        return Err(CryptoError::IncompleteBlock { data: out });
    }
    if padding == Padding::Pkcs7 {
        match padding_length(&out) {
            Some(length) => out.truncate(out.len() - length),
            None => return Err(CryptoError::InvalidPadding { data: out }),
        }
    }
    Ok(out)
}

/// The length of well-formed PKCS #7 padding at the end of `data`.
fn padding_length(data: &[u8]) -> Option<usize> {
    let count = *data.last()?;
    let length = usize::from(count);
    let start = data.len().checked_sub(length)?;
    let valid = (1..=BLOCK).contains(&length) && data[start..].iter().all(|&byte| byte == count);
    valid.then_some(length)
}

/// Encrypts with AES in CBC mode and a 16, 24 or 32 byte key.
///
/// Give each message its own random `iv`.
///
/// # Errors
///
/// Fails on a wrong key length, and, with [`Padding::None`], on data that does not fill whole
/// blocks. In the last case [`CryptoError::into_data`] gives the encrypted whole blocks.
pub fn aes_cbc_encrypt(
    key: &[u8],
    iv: &[u8; 16],
    data: &[u8],
    padding: Padding,
) -> Result<Vec<u8>, CryptoError> {
    let partial = data.len() % BLOCK;
    let mut out = Vec::with_capacity(data.len() + BLOCK);
    out.extend_from_slice(data);
    match padding {
        Padding::None => out.truncate(data.len() - partial),
        Padding::Pkcs7 => out.resize(data.len() + BLOCK - partial, (BLOCK - partial) as u8),
    }
    let length = out.len();
    with_aes!(key, Cipher => {
        cbc::Encryptor::<Cipher>::new_from_slices(key, iv)
            .map_err(|_| CryptoError::InvalidKeyLength(key.len()))?
            .encrypt_padded_mut::<NoPadding>(&mut out, length)
            .map(<[u8]>::len)
            .map_err(|_| CryptoError::IncompleteBlock { data: Vec::new() })
    })?;
    if padding == Padding::None && partial > 0 {
        return Err(CryptoError::IncompleteBlock { data: out });
    }
    Ok(out)
}

/// Encrypts one block with AES and a 16, 24 or 32 byte key.
///
/// # Errors
///
/// Fails on a wrong key length.
pub fn aes_ecb_encrypt_block(key: &[u8], block: &[u8; 16]) -> Result<[u8; 16], CryptoError> {
    let mut out: aes::Block = (*block).into();
    with_aes!(key, Cipher => {
        Cipher::new_from_slice(key)
            .map(|cipher| cipher.encrypt_block(&mut out))
            .map_err(|_| CryptoError::InvalidKeyLength(key.len()))
    })?;
    Ok(out.into())
}

/// Decrypts one block with AES and a 16, 24 or 32 byte key.
///
/// # Errors
///
/// Fails on a wrong key length.
pub fn aes_ecb_decrypt_block(key: &[u8], block: &[u8; 16]) -> Result<[u8; 16], CryptoError> {
    let mut out: aes::Block = (*block).into();
    with_aes!(key, Cipher => {
        Cipher::new_from_slice(key)
            .map(|cipher| cipher.decrypt_block(&mut out))
            .map_err(|_| CryptoError::InvalidKeyLength(key.len()))
    })?;
    Ok(out.into())
}

/// Encrypts with AES-256 in Galois/Counter mode and appends the 16-byte tag.
///
/// `aad` is authenticated but not encrypted. Never use a key and nonce for two messages: it
/// reveals both and lets anyone forge more.
///
/// # Errors
///
/// Fails if the data is longer than AES-GCM allows, about 64 GiB.
pub fn aes256_gcm_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    Aes256Gcm::new(key.into())
        .encrypt(nonce.into(), Payload { msg: data, aad })
        .map_err(|_| CryptoError::TooLong)
}

/// Checks and decrypts AES-256-GCM data that ends with its 16-byte tag.
///
/// # Errors
///
/// Fails with [`CryptoError::NotAuthentic`] if the data, `aad`, nonce or key is not exactly what
/// was used to encrypt. No data is returned then.
pub fn aes256_gcm_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    Aes256Gcm::new(key.into())
        .decrypt(nonce.into(), Payload { msg: data, aad })
        .map_err(|_| CryptoError::NotAuthentic)
}

/// Fills `out` with random bytes from the operating system, fit for keys.
///
/// # Errors
///
/// Fails if the system has no source of random bytes; `out` must not be used then.
pub fn random_bytes(out: &mut [u8]) -> Result<(), CryptoError> {
    getrandom::fill(out).map_err(|_| CryptoError::RandomUnavailable)
}

/// Compares two secrets in a time that depends only on their lengths.
///
/// Use it for password hashes and authentication codes, where `==` would reveal how many leading
/// bytes are right.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let difference = a
        .iter()
        .zip(b)
        .fold(0, |all, (x, y)| black_box(all | (x ^ y)));
    a.len() == b.len() && difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text
            .chars()
            .filter_map(|c| c.to_digit(16).map(|d| d as u8))
            .collect();
        digits.chunks(2).map(|d| (d[0] << 4) | d[1]).collect()
    }

    fn array<const N: usize>(text: &str) -> [u8; N] {
        hex(text).try_into().unwrap()
    }

    #[test]
    fn digests_of_abc() {
        // RFC 1321 and FIPS 180-4.
        assert_eq!(md5(b"abc"), array::<16>("900150983cd24fb0d6963f7d28e17f72"));
        assert_eq!(
            sha1(b"abc"),
            array::<20>("a9993e364706816aba3e25717850c26c9cd0d89d")
        );
        assert_eq!(
            sha256(b"abc"),
            array::<32>("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            sha384(b"abc"),
            array::<48>(
                "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed
                 8086072ba1e7cc2358baeca134c825a7"
            )
        );
        assert_eq!(
            sha512(b"abc"),
            array::<64>(
                "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a
                 2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
            )
        );
    }

    #[test]
    fn rc4_known_answers() {
        assert_eq!(rc4(b"Key", b"Plaintext"), hex("bbf316e8d940af0ad3"));
        assert_eq!(rc4(b"Wiki", b"pedia"), hex("1021bf0420"));
        assert_eq!(rc4(b"Key", &rc4(b"Key", b"Plaintext")), b"Plaintext");
        assert_eq!(rc4(b"", b"x"), b"x");
        assert!(rc4(&[1; 300], b"").is_empty());
    }

    #[test]
    fn chacha20_known_answer() {
        // RFC 8439, section 2.4.2.
        let key = std::array::from_fn(|i| i as u8);
        let nonce = array::<12>("000000000000004a00000000");
        let text = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip \
                     for the future, sunscreen would be it.";
        let expected = hex(
            "6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0b
             f91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d8
             07ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab7793736
             5af90bbf74a35be6b40b8eedf2785e42874d",
        );
        assert_eq!(chacha20(&key, &nonce, 1, text), expected);
        assert_eq!(chacha20(&key, &nonce, 1, &expected), text);
    }

    #[test]
    fn aes_block_known_answers() {
        // FIPS 197, appendix C.
        let plain = array::<16>("00112233445566778899aabbccddeeff");
        let cases = [
            (16, "69c4e0d86a7b0430d8cdb78070b4c55a"),
            (24, "dda97ca4864cdfe06eaf70a0ec0d7191"),
            (32, "8ea2b7ca516745bfeafc49904b496089"),
        ];
        for (length, cipher) in cases {
            let key: Vec<u8> = (0..length).collect();
            let encrypted = aes_ecb_encrypt_block(&key, &plain).unwrap();
            assert_eq!(encrypted, array::<16>(cipher), "key length {length}");
            assert_eq!(aes_ecb_decrypt_block(&key, &encrypted).unwrap(), plain);
        }
        assert_eq!(
            aes_ecb_encrypt_block(&[0; 5], &plain),
            Err(CryptoError::InvalidKeyLength(5))
        );
    }

    /// NIST SP 800-38A, F.2.1: key, IV, two blocks of text, two blocks of cipher text.
    fn cbc_vector() -> (Vec<u8>, [u8; 16], Vec<u8>, Vec<u8>) {
        (
            hex("2b7e151628aed2a6abf7158809cf4f3c"),
            std::array::from_fn(|i| i as u8),
            hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51"),
            hex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2"),
        )
    }

    #[test]
    fn aes_cbc_known_answer() {
        let (key, iv, plain, cipher) = cbc_vector();
        let encrypted = aes_cbc_encrypt(&key, &iv, &plain, Padding::None).unwrap();
        assert_eq!(encrypted, cipher);
        let decrypted = aes_cbc_decrypt(&key, &iv, &cipher, Padding::None).unwrap();
        assert_eq!(decrypted, plain);
    }

    #[test]
    fn aes_cbc_padding_round_trips_at_every_length() {
        let iv = [9; 16];
        for key in [&[1; 16][..], &[2; 24], &[3; 32]] {
            for length in 0..40 {
                let plain = vec![0xAB; length];
                let cipher = aes_cbc_encrypt(key, &iv, &plain, Padding::Pkcs7).unwrap();
                assert_eq!(cipher.len(), (length / 16 + 1) * 16);
                let decrypted = aes_cbc_decrypt(key, &iv, &cipher, Padding::Pkcs7).unwrap();
                assert_eq!(decrypted, plain);
            }
        }
    }

    #[test]
    fn damaged_cbc_data_is_an_error_that_carries_the_data() {
        let (key, iv, plain, cipher) = cbc_vector();
        let error = aes_cbc_decrypt(&key, &iv, &cipher, Padding::Pkcs7).unwrap_err();
        assert!(matches!(error, CryptoError::InvalidPadding { .. }));
        assert!(!format!("{error:?}").contains("data"), "must not show data");
        assert_eq!(error.into_data().unwrap(), plain);
        let error = aes_cbc_decrypt(&key, &iv, &cipher[..20], Padding::Pkcs7).unwrap_err();
        assert_eq!(error.into_data().unwrap(), plain[..16]);
        assert!(aes_cbc_decrypt(&key, &iv, &[], Padding::Pkcs7).is_err());
        assert!(aes_cbc_encrypt(&key, &iv, &[0; 17], Padding::None).is_err());
        assert_eq!(
            aes_cbc_decrypt(&key[..7], &iv, &cipher, Padding::None),
            Err(CryptoError::InvalidKeyLength(7))
        );
    }

    #[test]
    fn aes_gcm_known_answer_and_forgery() {
        // The GCM specification (McGrew and Viega), test cases 13 and 14.
        let (key, nonce) = ([0; 32], [0; 12]);
        let empty = aes256_gcm_encrypt(&key, &nonce, b"", b"").unwrap();
        assert_eq!(empty, hex("530f8afbc74536b9a963b4f1c4cb738b"));
        let mut sealed = aes256_gcm_encrypt(&key, &nonce, b"", &[0; 16]).unwrap();
        assert_eq!(
            sealed,
            hex("cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919")
        );
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, b"", &sealed).unwrap(),
            [0; 16]
        );
        assert!(aes256_gcm_decrypt(&key, &nonce, b"other", &sealed).is_err());
        sealed[3] ^= 1;
        assert_eq!(
            aes256_gcm_decrypt(&key, &nonce, b"", &sealed),
            Err(CryptoError::NotAuthentic)
        );
        assert!(aes256_gcm_decrypt(&key, &nonce, b"", &[1, 2]).is_err());
    }

    #[test]
    fn comparison_and_random_bytes() {
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"some"));
        assert!(!constant_time_eq(b"same", b"sam"));
        assert!(constant_time_eq(b"", b""));
        let (mut a, mut b) = ([0; 32], [0; 32]);
        random_bytes(&mut a).unwrap();
        random_bytes(&mut b).unwrap();
        assert_ne!(a, b);
    }
}
