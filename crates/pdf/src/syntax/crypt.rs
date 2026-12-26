//! The standard security handler (ISO 32000-2, 7.6; ISO/TS 32003 for AES-GCM).

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use rupdf_codec::crypto::{
    self, CryptoError, Padding, aes_cbc_decrypt, aes_cbc_encrypt, aes_ecb_decrypt_block,
    aes_ecb_encrypt_block, aes256_gcm_decrypt, aes256_gcm_encrypt, md5, rc4, sha256, sha384,
    sha512,
};

use super::error::SyntaxError;
use super::filters::{Resolve, StreamFilter};
use super::object::{Dict, Name, ObjRef, Object};
use super::string::{PdfString, encode_pdf_doc};

/// Fills out short passwords (ISO 32000-2, algorithm 2, step a).
const PASSWORD_PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

/// Longest password that revisions 5 and later use, in bytes.
const MAX_PASSWORD: usize = 127;

const AES_BLOCK: usize = 16;
const GCM_NONCE: usize = 12;

/// What a user who opens the file without the owner password may do (ISO 32000-2, table 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Permissions(u32);

impl Permissions {
    /// Print, at low quality unless [`Self::PRINT_HIGH_QUALITY`] is also set.
    pub const PRINT: Self = Self(1 << 2);
    /// Change the contents.
    pub const MODIFY: Self = Self(1 << 3);
    /// Copy text and graphics.
    pub const COPY: Self = Self(1 << 4);
    /// Add or change annotations.
    pub const ANNOTATE: Self = Self(1 << 5);
    /// Fill in existing form fields.
    pub const FILL_FORMS: Self = Self(1 << 8);
    /// Extract text for accessibility. Always allowed since PDF 2.0.
    pub const ACCESSIBILITY: Self = Self(1 << 9);
    /// Insert, delete, and rotate pages.
    pub const ASSEMBLE: Self = Self(1 << 10);
    /// Print at full quality.
    pub const PRINT_HIGH_QUALITY: Self = Self(1 << 11);
    /// Everything.
    pub const ALL: Self = Self(0xF3C);
    /// Nothing.
    pub const NONE: Self = Self(0);

    /// Reads the `/P` entry.
    #[must_use]
    pub const fn from_entry(entry: i32) -> Self {
        Self(entry as u32 & Self::ALL.0)
    }

    /// Returns the `/P` entry, with the reserved bits as the standard sets them.
    #[must_use]
    pub const fn to_entry(self) -> i32 {
        (self.0 | 0xFFFF_F0C0) as i32
    }

    /// Returns whether everything in `other` is allowed.
    #[must_use]
    pub const fn allows(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns these permissions plus `other`.
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns these permissions minus `other`.
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Returns `true` when printing is allowed.
    #[must_use]
    pub const fn can_print(self) -> bool {
        self.allows(Self::PRINT)
    }

    /// Returns `true` when modifying document contents is allowed.
    #[must_use]
    pub const fn can_modify(self) -> bool {
        self.allows(Self::MODIFY)
    }

    /// Returns `true` when copying text and graphics is allowed.
    #[must_use]
    pub const fn can_copy(self) -> bool {
        self.allows(Self::COPY)
    }

    /// Returns `true` when adding or modifying annotations is allowed.
    #[must_use]
    pub const fn can_annotate(self) -> bool {
        self.allows(Self::ANNOTATE)
    }

    /// Returns `true` when filling form fields is allowed.
    #[must_use]
    pub const fn can_fill_forms(self) -> bool {
        self.allows(Self::FILL_FORMS)
    }

    /// Returns `true` when inserting, deleting, or rotating pages is allowed.
    #[must_use]
    pub const fn can_assemble(self) -> bool {
        self.allows(Self::ASSEMBLE)
    }
}

impl Default for Permissions {
    fn default() -> Self {
        Self::ALL
    }
}

/// Which password opened the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    /// The user password, which may be empty. The permissions apply.
    User,
    /// The owner password. Everything is allowed.
    Owner,
}

/// A way to encrypt a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum EncryptionMethod {
    /// RC4 with a 40-bit key. Weak; only for very old readers.
    Rc4Bits40,
    /// RC4 with a 128-bit key. Weak; only for old readers.
    Rc4Bits128,
    /// AES with a 128-bit key.
    Aes128,
    /// AES with a 256-bit key, as in PDF 2.0.
    #[default]
    Aes256,
    /// AES-GCM with a 256-bit key, which also detects changes. Few readers support it yet.
    Aes256Gcm,
}

/// How to encrypt a file when saving it.
#[derive(Clone, Default)]
pub struct EncryptionSettings {
    /// The cipher.
    pub method: EncryptionMethod,
    /// The password that opens the file. Empty means that no password is needed.
    pub user_password: String,
    /// The password that lifts the permissions. Empty means the same as the user password.
    pub owner_password: String,
    /// What the user password allows.
    pub permissions: Permissions,
    /// Leaves XMP metadata readable for search tools. Needs AES.
    pub plain_metadata: bool,
}

impl fmt::Debug for EncryptionSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncryptionSettings")
            .field("method", &self.method)
            .field("permissions", &self.permissions)
            .field("plain_metadata", &self.plain_metadata)
            .finish_non_exhaustive()
    }
}

/// Random bytes, or a repeatable stand-in for them.
#[derive(Clone)]
pub(crate) enum Entropy {
    System,
    Seeded { seed: [u8; 32], counter: u64 },
}

impl Entropy {
    pub(crate) const fn seeded(seed: [u8; 32]) -> Self {
        Self::Seeded { seed, counter: 0 }
    }

    /// Returns an independent source for one object, so that objects can be written in any order.
    pub(crate) fn for_object(&self, number: u32) -> Self {
        match self {
            Self::System => Self::System,
            Self::Seeded { seed, .. } => {
                Self::seeded(sha256(&[&seed[..], &number.to_be_bytes()].concat()))
            }
        }
    }

    pub(crate) fn fill(&mut self, out: &mut [u8]) -> Result<(), SyntaxError> {
        match self {
            Self::System => Ok(crypto::random_bytes(out)?),
            Self::Seeded { seed, counter } => {
                for chunk in out.chunks_mut(32) {
                    // The marker keeps these blocks apart from the seeds of `for_object`.
                    let block =
                        sha256(&[&seed[..], &b"block"[..], &counter.to_be_bytes()].concat());
                    *counter += 1;
                    chunk.copy_from_slice(&block[..chunk.len()]);
                }
                Ok(())
            }
        }
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], SyntaxError> {
        let mut out = [0; N];
        self.fill(&mut out)?;
        Ok(out)
    }
}

impl From<CryptoError> for SyntaxError {
    fn from(error: CryptoError) -> Self {
        Self::Encryption(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cipher {
    Identity,
    Rc4,
    /// AES-128 in CBC mode, with a key for each object.
    AesV2,
    /// AES-256 in CBC mode, with the file key.
    AesV3,
    /// AES-256 in GCM mode, with the file key.
    AesV4,
}

/// An opened security handler: the file key and which cipher protects what.
pub(crate) struct Security {
    revision: i64,
    key: Vec<u8>,
    streams: Cipher,
    strings: Cipher,
    embedded_files: Cipher,
    named: Vec<(Name, Cipher)>,
    encrypt_metadata: bool,
    permissions: Permissions,
    access: Access,
    dict: Dict,
}

impl fmt::Debug for Security {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Security")
            .field("revision", &self.revision)
            .field("streams", &self.streams)
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

/// The numbers and strings of an encryption dictionary that key derivation needs.
struct Entries<'a> {
    revision: i64,
    owner: &'a [u8],
    user: &'a [u8],
    owner_key: &'a [u8],
    user_key: &'a [u8],
    permissions: i32,
    encrypt_metadata: bool,
    /// The first part of the file identifier.
    id: &'a [u8],
}

impl Security {
    /// Opens an encryption dictionary whose values are all direct.
    pub(crate) fn open(
        dict: &Dict,
        id: &[u8],
        password: Option<&str>,
    ) -> Result<Self, SyntaxError> {
        let handler = dict.get("Filter").and_then(Object::as_name);
        if let Some(name) = handler.filter(|name| **name != "Standard") {
            return Err(SyntaxError::UnsupportedEncryption(format!(
                "security handler {name}"
            )));
        }
        let int = |key| dict.get(key).and_then(Object::as_int);
        let version = int("V").unwrap_or(0);
        let revision = int("R").unwrap_or(0);
        let encrypt_metadata = dict
            .get("EncryptMetadata")
            .and_then(Object::as_bool)
            .unwrap_or(true);
        let ciphers = Ciphers::read(dict, version)?;
        let string = |key| {
            dict.get(key)
                .and_then(Object::as_string)
                .map_or(&[] as &[u8], PdfString::as_bytes)
        };
        let entries = Entries {
            revision,
            owner: string("O"),
            user: string("U"),
            owner_key: string("OE"),
            user_key: string("UE"),
            // Some writers store the bits as an unsigned number; the cast keeps the low 32 bits.
            permissions: int("P").unwrap_or(0) as i32,
            encrypt_metadata,
            id,
        };
        let found = match (version, revision) {
            (1 | 2 | 4, 2..=4) => {
                let stated = int("Length").filter(|bits| (40..=128).contains(bits));
                let stated = stated.and_then(|bits| usize::try_from(bits / 8).ok());
                entries.open_legacy(password.unwrap_or(""), version, stated)
            }
            (5 | 6, 5..=7) => entries.open_modern(password.unwrap_or(""))?,
            _ => {
                return Err(SyntaxError::UnsupportedEncryption(format!(
                    "version {version}, revision {revision}"
                )));
            }
        };
        let (key, access) = found.ok_or(if password.is_some() {
            SyntaxError::WrongPassword
        } else {
            SyntaxError::PasswordRequired
        })?;
        Ok(Self {
            revision,
            key,
            streams: ciphers.streams,
            strings: ciphers.strings,
            embedded_files: ciphers.embedded_files,
            named: ciphers.named,
            encrypt_metadata,
            permissions: Permissions::from_entry(entries.permissions),
            access,
            dict: dict.clone(),
        })
    }

    /// Returns whether `dict` matches the encryption dictionary this security state opened.
    pub(crate) fn matches_dict(&self, dict: &Dict) -> bool {
        &self.dict == dict
    }

    pub(crate) fn permissions(&self) -> Permissions {
        match self.access {
            Access::Owner => Permissions::ALL,
            Access::User => self.permissions,
        }
    }

    pub(crate) const fn access(&self) -> Access {
        self.access
    }

    /// Returns the encryption dictionary to write.
    pub(crate) const fn dict(&self) -> &Dict {
        &self.dict
    }

    /// Returns whether the file key depends on the first part of the file identifier.
    pub(crate) const fn uses_file_id(&self) -> bool {
        self.revision <= 4
    }

    /// Returns whether both hold the same file key.
    pub(crate) fn same_key(&self, other: &Self) -> bool {
        self.key == other.key && self.streams == other.streams
    }

    /// Returns a key for protecting data that belongs to this file but lies outside it.
    pub(crate) fn derived_key(&self, purpose: &[u8]) -> [u8; 32] {
        sha256(&[purpose, &self.key].concat())
    }

    /// Returns the oldest PDF version whose readers know this encryption.
    pub(crate) const fn needed_version(&self) -> (u8, u8) {
        match self.revision {
            2 => (1, 1),
            3 => (1, 4),
            4 => (1, 6),
            5 => (1, 7),
            _ => (2, 0),
        }
    }

    fn stream_cipher(
        &self,
        dict: &Dict,
        filters: &[StreamFilter],
        resolver: &dyn Resolve,
    ) -> Cipher {
        if dict.is_type("XRef") {
            return Cipher::Identity;
        }
        if let Some(filter) = filters.iter().find(|filter| filter.name == "Crypt") {
            return match resolver.value(&filter.params, "Name") {
                Object::Name(name) => self
                    .named
                    .iter()
                    .find(|(known, _)| *known == name)
                    .map_or(Cipher::Identity, |(_, cipher)| *cipher),
                _ => Cipher::Identity,
            };
        }
        if !self.encrypt_metadata && dict.is_type("Metadata") {
            return Cipher::Identity;
        }
        if dict.is_type("EmbeddedFile") {
            return self.embedded_files;
        }
        self.streams
    }

    pub(crate) fn encrypt_stream(
        &self,
        id: ObjRef,
        dict: &Dict,
        filters: &[StreamFilter],
        resolver: &dyn Resolve,
        data: Vec<u8>,
        entropy: &mut Entropy,
    ) -> Result<Vec<u8>, SyntaxError> {
        let cipher = self.stream_cipher(dict, filters, resolver);
        self.encrypt(cipher, id, data, entropy)
    }

    pub(crate) fn encrypt_string(
        &self,
        id: ObjRef,
        data: &[u8],
        entropy: &mut Entropy,
    ) -> Result<Vec<u8>, SyntaxError> {
        self.encrypt(self.strings, id, data.to_vec(), entropy)
    }

    fn encrypt(
        &self,
        cipher: Cipher,
        id: ObjRef,
        data: Vec<u8>,
        entropy: &mut Entropy,
    ) -> Result<Vec<u8>, SyntaxError> {
        match cipher {
            Cipher::Identity => Ok(data),
            Cipher::Rc4 => Ok(rc4(&self.object_key(cipher, id), &data)),
            Cipher::AesV2 | Cipher::AesV3 => {
                let iv: [u8; AES_BLOCK] = entropy.array()?;
                let key = self.object_key(cipher, id);
                let mut out = iv.to_vec();
                out.extend(aes_cbc_encrypt(&key, &iv, &data, Padding::Pkcs7)?);
                Ok(out)
            }
            Cipher::AesV4 => {
                let nonce: [u8; GCM_NONCE] = entropy.array()?;
                let mut out = nonce.to_vec();
                out.extend(aes256_gcm_encrypt(&self.key_256()?, &nonce, &[], &data)?);
                Ok(out)
            }
        }
    }

    fn decrypt<'d>(
        &self,
        cipher: Cipher,
        id: ObjRef,
        data: &'d [u8],
    ) -> Result<Cow<'d, [u8]>, SyntaxError> {
        match cipher {
            Cipher::Identity => Ok(Cow::Borrowed(data)),
            Cipher::Rc4 => Ok(Cow::Owned(rc4(&self.object_key(cipher, id), data))),
            Cipher::AesV2 | Cipher::AesV3 => {
                // Empty strings are sometimes stored without an initialization vector.
                let Some((iv, body)) = data.split_first_chunk::<AES_BLOCK>() else {
                    return Ok(Cow::Borrowed(&[]));
                };
                // A stream cut short still gives its whole blocks.
                let whole = body.len() - body.len() % AES_BLOCK;
                let key = self.object_key(cipher, id);
                let mut plain = aes_cbc_decrypt(&key, iv, &body[..whole], Padding::None)?;
                remove_padding(&mut plain);
                Ok(Cow::Owned(plain))
            }
            Cipher::AesV4 => {
                if data.is_empty() {
                    return Ok(Cow::Borrowed(data));
                }
                let Some((nonce, body)) = data.split_first_chunk::<GCM_NONCE>() else {
                    return Err(SyntaxError::Damaged("encrypted data is too short"));
                };
                let plain = aes256_gcm_decrypt(&self.key_256()?, nonce, &[], body)?;
                Ok(Cow::Owned(plain))
            }
        }
    }

    /// Derives the key of one object (ISO 32000-2, algorithm 1).
    fn object_key(&self, cipher: Cipher, id: ObjRef) -> Vec<u8> {
        if matches!(cipher, Cipher::AesV3 | Cipher::AesV4) {
            return self.key.clone();
        }
        let number = id.number.to_le_bytes();
        let generation = id.generation.to_le_bytes();
        let mut input = self.key.clone();
        input.extend_from_slice(&number[..3]);
        input.extend_from_slice(&generation);
        if cipher == Cipher::AesV2 {
            input.extend_from_slice(b"sAlT");
        }
        let length = (self.key.len() + 5).min(16);
        md5(&input)[..length].to_vec()
    }

    fn key_256(&self) -> Result<[u8; 32], SyntaxError> {
        <[u8; 32]>::try_from(&self.key[..])
            .map_err(|_| SyntaxError::Damaged("encryption key has the wrong length"))
    }

    /// Decrypts every string inside `object`, which belongs to the indirect object `id`.
    pub(crate) fn decrypt_strings(&self, id: ObjRef, object: &mut Object) {
        if self.strings == Cipher::Identity {
            return;
        }
        match object {
            Object::String(string) => {
                // A string that does not decrypt stays as it is.
                if let Ok(plain) = self.decrypt(self.strings, id, string.as_bytes()) {
                    *string = string.with_bytes(plain.into_owned());
                }
            }
            Object::Array(items) => {
                for item in Arc::make_mut(items) {
                    self.decrypt_strings(id, item);
                }
            }
            Object::Dict(dict) => self.decrypt_dict(id, Arc::make_mut(dict)),
            _ => {}
        }
    }

    /// Decrypts every string in the values of `dict`.
    pub(crate) fn decrypt_dict(&self, id: ObjRef, dict: &mut Dict) {
        // The signature itself is never encrypted.
        let signature = signature_contents(dict).cloned();
        for value in dict.values_mut() {
            self.decrypt_strings(id, value);
        }
        if let Some(contents) = signature {
            dict.set("Contents", contents);
        }
    }

    /// Creates a new handler, with a new key, from `settings`.
    pub(crate) fn create(
        settings: &EncryptionSettings,
        id: &[u8],
        entropy: &mut Entropy,
    ) -> Result<Self, SyntaxError> {
        let (version, revision, length, method, cipher) = match settings.method {
            EncryptionMethod::Rc4Bits40 => (1, 2, 5, None, Cipher::Rc4),
            EncryptionMethod::Rc4Bits128 => (2, 3, 16, None, Cipher::Rc4),
            EncryptionMethod::Aes128 => (4, 4, 16, Some("AESV2"), Cipher::AesV2),
            EncryptionMethod::Aes256 => (5, 6, 32, Some("AESV3"), Cipher::AesV3),
            EncryptionMethod::Aes256Gcm => (6, 7, 32, Some("AESV4"), Cipher::AesV4),
        };
        if settings.plain_metadata && method.is_none() {
            return Err(SyntaxError::InvalidOption(
                "plain metadata needs AES encryption",
            ));
        }
        let owner_password = if settings.owner_password.is_empty() {
            &settings.user_password
        } else {
            &settings.owner_password
        };

        let mut dict = Dict::new();
        dict.set("Filter", Object::name("Standard"));
        dict.set("V", version);
        dict.set("R", revision);
        dict.set("Length", length * 8);
        let permissions = settings.permissions.to_entry();
        dict.set("P", permissions);
        let encrypt_metadata = !settings.plain_metadata;

        let key = if revision <= 4 {
            let encode = |password: &str| {
                encode_pdf_doc(password).ok_or(SyntaxError::InvalidOption(
                    "this encryption needs a password within PDFDocEncoding",
                ))
            };
            let user = pad(&encode(&settings.user_password)?);
            let owner = pad(&encode(owner_password)?);
            let length = if revision == 2 { 5 } else { 16 };
            let owner_entry = apply_rc4(&owner_key(&owner, revision, length), revision, &user);
            let entries = Entries {
                revision,
                owner: &owner_entry,
                user: &[],
                owner_key: &[],
                user_key: &[],
                permissions,
                encrypt_metadata,
                id,
            };
            let key = entries.legacy_key(&user, length);
            dict.set("O", PdfString::new_hex(&owner_entry));
            dict.set("U", PdfString::new_hex(entries.user_entry(&key)));
            key
        } else {
            let prepare = |password: &str| {
                prepare_password(password).ok_or(SyntaxError::InvalidOption(
                    "the password has characters that SASLprep forbids",
                ))
            };
            let user = prepare(&settings.user_password)?;
            let owner = prepare(owner_password)?;
            let key: [u8; 32] = entropy.array()?;
            let (user_entry, user_key) = modern_entries(&user, &[], &key, entropy)?;
            let (owner_entry, owner_key) = modern_entries(&owner, &user_entry, &key, entropy)?;
            let mut perms: [u8; 16] = entropy.array()?;
            perms[..4].copy_from_slice(&permissions.to_le_bytes());
            perms[4..8].fill(0xFF);
            perms[8] = if encrypt_metadata { b'T' } else { b'F' };
            perms[9..12].copy_from_slice(b"adb");
            dict.set("O", PdfString::new_hex(owner_entry));
            dict.set("U", PdfString::new_hex(user_entry));
            dict.set("OE", PdfString::new_hex(owner_key));
            dict.set("UE", PdfString::new_hex(user_key));
            dict.set(
                "Perms",
                PdfString::new_hex(aes_ecb_encrypt_block(&key, &perms)?),
            );
            key.to_vec()
        };

        let mut named = Vec::new();
        if let Some(method) = method {
            let mut filter = Dict::new();
            filter.set("Type", Object::name("CryptFilter"));
            filter.set("CFM", Object::name(method));
            filter.set("AuthEvent", Object::name("DocOpen"));
            filter.set("Length", length);
            let mut filters = Dict::new();
            filters.set("StdCF", filter);
            dict.set("CF", filters);
            dict.set("StmF", Object::name("StdCF"));
            dict.set("StrF", Object::name("StdCF"));
            named.push((Name::new("StdCF"), cipher));
            if settings.plain_metadata {
                dict.set("EncryptMetadata", false);
            }
        }
        Ok(Self {
            revision,
            key,
            streams: cipher,
            strings: cipher,
            embedded_files: cipher,
            named,
            encrypt_metadata,
            permissions: settings.permissions,
            access: Access::Owner,
            dict,
        })
    }
}

/// Returns the `/Contents` string of a signature dictionary.
pub(crate) fn signature_contents(dict: &Dict) -> Option<&Object> {
    dict.get("ByteRange")?;
    dict.get("Contents")
        .filter(|contents| matches!(contents, Object::String(_)))
}

fn remove_padding(plain: &mut Vec<u8>) {
    if let Some(&last) = plain.last() {
        let count = usize::from(last);
        // Wrong padding is left in place rather than losing data.
        if (1..=AES_BLOCK).contains(&count) && count <= plain.len() {
            plain.truncate(plain.len() - count);
        }
    }
}

struct Ciphers {
    streams: Cipher,
    strings: Cipher,
    embedded_files: Cipher,
    named: Vec<(Name, Cipher)>,
}

impl Ciphers {
    fn read(dict: &Dict, version: i64) -> Result<Self, SyntaxError> {
        if version < 4 {
            return Ok(Self {
                streams: Cipher::Rc4,
                strings: Cipher::Rc4,
                embedded_files: Cipher::Rc4,
                named: Vec::new(),
            });
        }
        let mut named = vec![(Name::new("Identity"), Cipher::Identity)];
        if let Some(filters) = dict.get("CF").and_then(Object::as_dict) {
            for (name, filter) in filters.iter() {
                let method = filter
                    .as_dict()
                    .and_then(|filter| filter.get("CFM"))
                    .and_then(Object::as_name);
                let cipher = match method.map(Name::as_bytes) {
                    None | Some(b"None") => Cipher::Identity,
                    Some(b"V2") => Cipher::Rc4,
                    Some(b"AESV2") => Cipher::AesV2,
                    Some(b"AESV3") => Cipher::AesV3,
                    Some(b"AESV4") => Cipher::AesV4,
                    Some(other) => {
                        let method = String::from_utf8_lossy(other);
                        return Err(SyntaxError::UnsupportedEncryption(format!(
                            "crypt filter method {method}"
                        )));
                    }
                };
                named.push((name.clone(), cipher));
            }
        }
        let lookup = |key: &str| {
            let name = dict.get(key).and_then(Object::as_name)?;
            named
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, cipher)| *cipher)
        };
        let streams = lookup("StmF").unwrap_or(Cipher::Identity);
        let strings = lookup("StrF").unwrap_or(Cipher::Identity);
        let embedded_files = lookup("EFF").unwrap_or(streams);
        Ok(Self {
            streams,
            strings,
            embedded_files,
            named,
        })
    }
}

impl Entries<'_> {
    /// Tries `password` as user, then as owner, for revisions 2 to 4 (algorithms 6 and 7).
    fn open_legacy(
        &self,
        password: &str,
        version: i64,
        stated: Option<usize>,
    ) -> Option<(Vec<u8>, Access)> {
        if self.owner.len() < 32 || self.user.len() < 16 {
            return None;
        }
        let mut encodings = Vec::new();
        encodings.extend(encode_pdf_doc(password));
        // Some writers used the bytes of the user's system instead.
        encodings.push(password.as_bytes().to_vec());

        // The stated key length is often missing or wrong. The check below tells which one works.
        let lengths: Vec<usize> = match version {
            1 => vec![5],
            2 => stated.into_iter().chain([5, 16]).collect(),
            _ => [16].into_iter().chain(stated).chain([5]).collect(),
        };
        for password in &encodings {
            let padded = pad(password);
            for &length in &lengths {
                if let Some(key) = self.check_user(&padded, length) {
                    return Some((key, Access::User));
                }
                let owner_key = owner_key(&padded, self.revision, length);
                let user = undo_rc4(&owner_key, self.revision, &self.owner[..32]);
                if let Some(key) = self.check_user(&pad(&user), length) {
                    return Some((key, Access::Owner));
                }
            }
        }
        None
    }

    fn check_user(&self, padded: &[u8; 32], length: usize) -> Option<Vec<u8>> {
        let key = self.legacy_key(padded, length);
        let entry = self.user_entry(&key);
        let compared = if self.revision == 2 { 32 } else { 16 };
        (self.user.get(..compared)? == &entry[..compared]).then_some(key)
    }

    /// Derives the file key (algorithm 2).
    fn legacy_key(&self, padded: &[u8; 32], length: usize) -> Vec<u8> {
        let mut input = padded.to_vec();
        input.extend_from_slice(&self.owner[..self.owner.len().min(32)]);
        input.extend_from_slice(&self.permissions.to_le_bytes());
        input.extend_from_slice(self.id);
        if self.revision >= 4 && !self.encrypt_metadata {
            input.extend_from_slice(&[0xFF; 4]);
        }
        let mut hash = md5(&input);
        if self.revision >= 3 {
            for _ in 0..50 {
                hash = md5(&hash[..length]);
            }
        }
        hash[..length].to_vec()
    }

    /// Computes the 32 bytes of the `/U` entry (algorithms 4 and 5).
    fn user_entry(&self, key: &[u8]) -> Vec<u8> {
        if self.revision == 2 {
            return rc4(key, &PASSWORD_PADDING);
        }
        let hash = md5(&[&PASSWORD_PADDING[..], self.id].concat());
        let mut entry = apply_rc4(key, self.revision, &hash);
        entry.resize(32, 0);
        entry
    }

    /// Tries `password` as owner, then as user, for revisions 5 to 7 (algorithm 2.A).
    fn open_modern(&self, password: &str) -> Result<Option<(Vec<u8>, Access)>, SyntaxError> {
        let (Some(owner), Some(user)) = (self.owner.get(..48), self.user.get(..48)) else {
            return Err(SyntaxError::Damaged("encryption dictionary is incomplete"));
        };
        let mut encodings: Vec<Vec<u8>> = prepare_password(password).into_iter().collect();
        // Some writers skip SASLprep.
        let mut raw = password.as_bytes().to_vec();
        raw.truncate(MAX_PASSWORD);
        if !encodings.contains(&raw) {
            encodings.push(raw);
        }
        for password in &encodings {
            let attempts = [
                (user, &[] as &[u8], self.user_key, Access::User),
                (owner, user, self.owner_key, Access::Owner),
            ];
            for (entry, extra, wrapped, access) in attempts {
                let (hash, salts) = entry.split_at(32);
                if self.modern_hash(password, &salts[..8], extra)? != hash {
                    continue;
                }
                let wrapped = wrapped
                    .get(..32)
                    .ok_or(SyntaxError::Damaged("encryption dictionary is incomplete"))?;
                let unlock = self.modern_hash(password, &salts[8..], extra)?;
                let key = aes_cbc_decrypt(&unlock, &[0; AES_BLOCK], wrapped, Padding::None)?;
                return Ok(Some((key, access)));
            }
        }
        Ok(None)
    }

    fn modern_hash(
        &self,
        password: &[u8],
        salt: &[u8],
        extra: &[u8],
    ) -> Result<[u8; 32], SyntaxError> {
        if self.revision == 5 {
            Ok(sha256(&[password, salt, extra].concat()))
        } else {
            hardened_hash(password, salt, extra)
        }
    }
}

/// Checks that `/Perms` agrees with the other entries (algorithm 13).
pub(crate) fn permissions_are_intact(security: &Security) -> bool {
    if security.revision < 5 {
        return true;
    }
    let block = security
        .dict
        .get("Perms")
        .and_then(Object::as_string)
        .and_then(|string| <[u8; 16]>::try_from(string.as_bytes().get(..16)?).ok());
    let Some(plain) = block.and_then(|block| aes_ecb_decrypt_block(&security.key, &block).ok())
    else {
        return false;
    };
    let stored = i32::from_le_bytes([plain[0], plain[1], plain[2], plain[3]]);
    plain[9..12] == *b"adb" && Permissions::from_entry(stored) == security.permissions
}

/// Hashes a password for revisions 6 and 7 (ISO 32000-2, algorithm 2.B).
fn hardened_hash(password: &[u8], salt: &[u8], extra: &[u8]) -> Result<[u8; 32], SyntaxError> {
    let mut key = sha256(&[password, salt, extra].concat()).to_vec();
    let mut round = 0u32;
    loop {
        let repeated = [password, &key, extra].concat().repeat(64);
        let mut iv = [0; AES_BLOCK];
        iv.copy_from_slice(&key[16..32]);
        let encrypted = aes_cbc_encrypt(&key[..16], &iv, &repeated, Padding::None)?;
        // 256 leaves remainder 1 when divided by 3, so the digit sum has the same remainder as
        // the 16-byte number the standard asks for.
        let sum: u32 = encrypted[..16].iter().map(|byte| u32::from(*byte)).sum();
        key = match sum % 3 {
            0 => sha256(&encrypted).to_vec(),
            1 => sha384(&encrypted).to_vec(),
            _ => sha512(&encrypted).to_vec(),
        };
        round += 1;
        let last = encrypted.last().copied().map_or(0, u32::from);
        if round >= 64 && last + 32 <= round {
            let mut out = [0; 32];
            out.copy_from_slice(&key[..32]);
            return Ok(out);
        }
    }
}

/// Computes `/U` and `/UE`, or `/O` and `/OE` when `extra` is `/U` (algorithms 8 and 9).
fn modern_entries(
    password: &[u8],
    extra: &[u8],
    key: &[u8; 32],
    entropy: &mut Entropy,
) -> Result<(Vec<u8>, Vec<u8>), SyntaxError> {
    let salts: [u8; 16] = entropy.array()?;
    let mut entry = hardened_hash(password, &salts[..8], extra)?.to_vec();
    entry.extend_from_slice(&salts);
    let lock = hardened_hash(password, &salts[8..], extra)?;
    let wrapped = aes_cbc_encrypt(&lock, &[0; AES_BLOCK], key, Padding::None)?;
    Ok((entry, wrapped))
}

/// Applies `SASLprep` (RFC 4013) and the length limit, or returns `None` for forbidden characters.
fn prepare_password(password: &str) -> Option<Vec<u8>> {
    let mut bytes = stringprep::saslprep(password)
        .ok()?
        .into_owned()
        .into_bytes();
    bytes.truncate(MAX_PASSWORD);
    Some(bytes)
}

fn pad(password: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    let source = password.iter().chain(&PASSWORD_PADDING);
    for (slot, byte) in out.iter_mut().zip(source) {
        *slot = *byte;
    }
    out
}

/// Derives the key that protects `/O` (algorithm 3, steps a to d).
fn owner_key(padded: &[u8; 32], revision: i64, length: usize) -> Vec<u8> {
    let mut hash = md5(padded);
    if revision >= 3 {
        for _ in 0..50 {
            hash = md5(&hash);
        }
    }
    hash[..length].to_vec()
}

/// Applies RC4 once, or 20 times with changing keys from revision 3.
fn apply_rc4(key: &[u8], revision: i64, data: &[u8]) -> Vec<u8> {
    let rounds = if revision >= 3 { 20 } else { 1 };
    (0..rounds).fold(data.to_vec(), |data, round| rc4(&vary(key, round), &data))
}

/// Undoes [`apply_rc4`].
fn undo_rc4(key: &[u8], revision: i64, data: &[u8]) -> Vec<u8> {
    let rounds = if revision >= 3 { 20 } else { 1 };
    (0..rounds)
        .rev()
        .fold(data.to_vec(), |data, round| rc4(&vary(key, round), &data))
}

fn vary(key: &[u8], round: u8) -> Vec<u8> {
    key.iter().map(|byte| byte ^ round).collect()
}

/// What it takes to decrypt one stream, kept with its data wherever the stream goes.
#[derive(Debug)]
pub(crate) struct StreamCrypt {
    security: Arc<Security>,
    id: ObjRef,
}

impl StreamCrypt {
    pub(crate) const fn new(security: Arc<Security>, id: ObjRef) -> Self {
        Self { security, id }
    }

    pub(crate) fn same_key(&self, other: &Self) -> bool {
        self.id == other.id && self.security.same_key(&other.security)
    }

    pub(crate) fn decrypt<'d>(
        &self,
        dict: &Dict,
        filters: &[StreamFilter],
        resolver: &dyn Resolve,
        data: &'d [u8],
    ) -> Result<Cow<'d, [u8]>, SyntaxError> {
        let cipher = self.security.stream_cipher(dict, filters, resolver);
        self.security.decrypt(cipher, self.id, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::filters::NoReferences;

    const ID: &[u8] = b"0123456789abcdef";
    const METHODS: [EncryptionMethod; 5] = [
        EncryptionMethod::Rc4Bits40,
        EncryptionMethod::Rc4Bits128,
        EncryptionMethod::Aes128,
        EncryptionMethod::Aes256,
        EncryptionMethod::Aes256Gcm,
    ];

    fn settings(method: EncryptionMethod, user: &str, owner: &str) -> EncryptionSettings {
        EncryptionSettings {
            method,
            user_password: user.into(),
            owner_password: owner.into(),
            permissions: Permissions::PRINT.with(Permissions::COPY),
            plain_metadata: false,
        }
    }

    fn create(settings: &EncryptionSettings) -> Security {
        Security::create(settings, ID, &mut Entropy::seeded([7; 32])).expect("valid settings")
    }

    #[test]
    fn every_method_opens_with_both_passwords_and_no_other() {
        for method in METHODS {
            let made = create(&settings(method, "us\u{e9}r", "\u{f6}wner"));
            let user = Security::open(&made.dict, ID, Some("us\u{e9}r")).expect("user password");
            assert_eq!(user.access(), Access::User, "{method:?}");
            assert_eq!(user.key, made.key, "{method:?}");
            assert!(user.permissions().allows(Permissions::COPY));
            assert!(!user.permissions().allows(Permissions::MODIFY));
            assert!(permissions_are_intact(&user), "{method:?}");
            let owner = Security::open(&made.dict, ID, Some("\u{f6}wner")).expect("owner password");
            assert_eq!((owner.access(), &owner.key), (Access::Owner, &made.key));
            let wrong = Security::open(&made.dict, ID, Some("wrong")).err();
            assert_eq!(wrong, Some(SyntaxError::WrongPassword), "{method:?}");
            let none = Security::open(&made.dict, ID, None).err();
            assert_eq!(none, Some(SyntaxError::PasswordRequired), "{method:?}");
        }
    }

    #[test]
    fn saslprep_makes_equivalent_passwords_equal() {
        // U+2168 is the Roman numeral nine, which SASLprep turns into "IX".
        let made = create(&settings(EncryptionMethod::Aes256, "\u{2168}", ""));
        assert!(Security::open(&made.dict, ID, Some("IX")).is_ok());
        let old = settings(EncryptionMethod::Aes128, "\u{4e2d}", "");
        let refused = Security::create(&old, ID, &mut Entropy::seeded([0; 32])).err();
        assert!(matches!(refused, Some(SyntaxError::InvalidOption(_))));
    }

    #[test]
    fn data_round_trips_and_gcm_detects_changes() {
        let id = ObjRef::new(70_000, 2);
        for method in METHODS {
            let made = create(&settings(method, "", ""));
            let mut entropy = Entropy::seeded([1; 32]);
            for plain in [&b""[..], b"x", b"exactly 16 bytes", &[9; 1000]] {
                let stored = made
                    .encrypt_string(id, plain, &mut entropy)
                    .expect("encrypts");
                let back = made.decrypt(made.strings, id, &stored).expect("decrypts");
                assert_eq!(&back[..], plain, "{method:?}");
            }
        }
        let made = create(&settings(EncryptionMethod::Aes256Gcm, "", ""));
        let mut stored = made
            .encrypt_string(id, b"secret", &mut Entropy::seeded([1; 32]))
            .expect("encrypts");
        stored[14] ^= 1;
        assert!(made.decrypt(made.strings, id, &stored).is_err());
    }

    #[test]
    fn damaged_dictionaries_give_errors() {
        let made = create(&settings(EncryptionMethod::Aes256, "", ""));
        for key in ["U", "O", "UE", "V", "R"] {
            let mut dict = made.dict.clone();
            dict.set(key, PdfString::new("x"));
            assert!(Security::open(&dict, ID, None).is_err(), "{key}");
        }
        let mut dict = made.dict.clone();
        dict.set("Filter", Object::name("Adobe.PubSec"));
        let refused = Security::open(&dict, ID, None).err();
        assert!(matches!(
            refused,
            Some(SyntaxError::UnsupportedEncryption(_))
        ));
    }

    #[test]
    fn signature_contents_and_metadata_stay_plain() {
        let mut plain = settings(EncryptionMethod::Aes128, "", "");
        plain.plain_metadata = true;
        let made = create(&plain);
        let mut metadata = Dict::new();
        metadata.set("Type", Object::name("Metadata"));
        assert_eq!(
            made.stream_cipher(&metadata, &[], &NoReferences),
            Cipher::Identity
        );
        assert_eq!(
            made.stream_cipher(&Dict::new(), &[], &NoReferences),
            Cipher::AesV2
        );

        let mut signature = Dict::new();
        signature.set("ByteRange", Object::from(vec![Object::Int(0)]));
        signature.set("Contents", PdfString::new_hex(b"signed"));
        let before = signature.clone();
        made.decrypt_dict(ObjRef::new(1, 0), &mut signature);
        assert_eq!(signature, before);
    }
}
