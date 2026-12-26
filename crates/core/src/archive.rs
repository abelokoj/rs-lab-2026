//! ZIP, TAR, CFB, CAB, RAR, 7z, folder, in-memory, and combined archives behind one interface.
//!
//! Names use `/` between folders and never lead outside the archive; see [`normalize_name`].
//! A name is looked up as written first, then without regard to case. Every read has a size
//! limit, and memory use follows what is really decoded, not what the archive claims.

mod cab;
mod cfb;
mod folder;
mod memory;
mod multi;
mod rar;
#[cfg(feature = "sevenz")]
mod sevenz;
mod tar;
mod zip;

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress};

use crate::text::{Encoding, decode};

pub use self::tar::TarArchive;
pub use cab::CabArchive;
pub use cfb::CfbArchive;
pub use folder::FolderArchive;
pub use memory::MemoryArchive;
pub use multi::MultiArchive;
pub use rar::RarArchive;
#[cfg(feature = "sevenz")]
pub use sevenz::SevenZArchive;
pub use zip::ZipArchive;

/// A collection of named files that several threads can read at once.
pub trait Archive: Send + Sync {
    /// Returns the names of the files, without folders.
    fn names(&self) -> Vec<String>;

    /// Reads a whole file.
    ///
    /// # Errors
    ///
    /// Fails if there is no such file, if it holds more than `limit` bytes, or if it is
    /// encrypted, damaged, or packed with an unsupported method. For damaged files,
    /// [`ArchiveError::into_partial`] gives the part that could be read.
    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError>;

    /// Returns `true` if [`read`](Self::read) would find a file called `name`.
    fn contains(&self, name: &str) -> bool;
}

impl fmt::Debug for dyn Archive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Archive").finish_non_exhaustive()
    }
}

/// Why an archive or a file in it could not be read.
#[derive(Debug)]
#[non_exhaustive]
pub enum ArchiveError {
    /// The data is not an archive of a known kind.
    UnknownFormat,
    /// The archive is too damaged to list its files.
    Malformed {
        /// What is wrong.
        reason: &'static str,
    },
    /// There is no file with this name.
    NotFound {
        /// The name asked for.
        name: String,
    },
    /// The file, or the whole archive, needs a password.
    Encrypted {
        /// The file, or `None` when even the list of files is encrypted.
        name: Option<String>,
    },
    /// The archive uses a feature that is not supported.
    Unsupported {
        /// The feature.
        feature: String,
    },
    /// The file holds more bytes than the caller allows.
    TooLarge {
        /// The file.
        name: String,
        /// The caller's limit in bytes.
        limit: usize,
    },
    /// The file is damaged.
    Damaged {
        /// The file.
        name: String,
        /// What is wrong.
        reason: String,
        /// The bytes that could be read. They may contain mistakes.
        partial: Vec<u8>,
    },
    /// The operating system could not read a file or folder.
    Io {
        /// The file or folder.
        name: String,
        /// The system's error.
        source: io::Error,
    },
}

impl ArchiveError {
    /// Returns the readable part of a damaged file, or `None` for other errors.
    #[must_use]
    pub fn into_partial(self) -> Option<Vec<u8>> {
        match self {
            Self::Damaged { partial, .. } => Some(partial),
            _ => None,
        }
    }

    fn not_found(name: &str) -> Self {
        Self::NotFound {
            name: name.to_owned(),
        }
    }

    fn unsupported(feature: impl Into<String>) -> Self {
        Self::Unsupported {
            feature: feature.into(),
        }
    }
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFormat => f.write_str("not a known kind of archive"),
            Self::Malformed { reason } => write!(f, "damaged archive: {reason}"),
            Self::NotFound { name } => write!(f, "no file named {name:?} in the archive"),
            Self::Encrypted { name: Some(name) } => write!(f, "file {name:?} is encrypted"),
            Self::Encrypted { name: None } => f.write_str("the archive is encrypted"),
            Self::Unsupported { feature } => write!(f, "unsupported archive feature: {feature}"),
            Self::TooLarge { name, limit } => {
                write!(f, "file {name:?} is larger than the limit of {limit} bytes")
            }
            Self::Damaged { name, reason, .. } => write!(f, "file {name:?} is damaged: {reason}"),
            Self::Io { name, .. } => write!(f, "cannot read {name:?}"),
        }
    }
}

impl Error for ArchiveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Opens an archive held in memory, choosing the reader from its content.
///
/// # Errors
///
/// Fails if the data is not a known archive, is too damaged to list, has an encrypted file list,
/// or is a 7z archive and the `sevenz` feature is off.
pub fn open(bytes: Arc<[u8]>) -> Result<Box<dyn Archive>, ArchiveError> {
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Ok(Box::new(ZipArchive::new(bytes)?));
    }
    if bytes.starts_with(cfb::SIGNATURE) {
        return Ok(Box::new(CfbArchive::new(bytes)?));
    }
    if bytes.starts_with(b"MSCF") {
        return Ok(Box::new(CabArchive::new(bytes)?));
    }
    if bytes.starts_with(b"Rar!\x1A\x07") {
        return Ok(Box::new(RarArchive::new(bytes)?));
    }
    if bytes.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return open_7z(bytes);
    }
    if tar::looks_like_tar(&bytes) {
        return Ok(Box::new(TarArchive::new(bytes)?));
    }
    // Self-extracting archives and files with a damaged start still end with a directory.
    if zip::has_directory(&bytes) {
        return Ok(Box::new(ZipArchive::new(bytes)?));
    }
    Err(ArchiveError::UnknownFormat)
}

#[cfg(feature = "sevenz")]
fn open_7z(bytes: Arc<[u8]>) -> Result<Box<dyn Archive>, ArchiveError> {
    Ok(Box::new(SevenZArchive::new(bytes)?))
}

#[cfg(not(feature = "sevenz"))]
fn open_7z(_: Arc<[u8]>) -> Result<Box<dyn Archive>, ArchiveError> {
    Err(ArchiveError::unsupported(
        "7z, because the `sevenz` feature is off",
    ))
}

/// Puts an archive path into its plain form.
///
/// Backslashes become slashes. Empty parts and `.` are dropped, and `..` removes the part before
/// it. A `..` at the top is dropped too, so the result never leaves the archive.
///
/// ```
/// use rupdf_core::archive::normalize_name;
///
/// assert_eq!(normalize_name("./text\\../../img/a.png"), "img/a.png");
/// ```
#[must_use]
pub fn normalize_name(name: &str) -> String {
    let mut parts = Vec::new();
    for part in name.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// Files by name, in the order of the archive.
#[derive(Debug)]
struct NameIndex<T> {
    entries: Vec<(String, T)>,
    exact: HashMap<String, usize>,
    lower_case: HashMap<String, usize>,
}

impl<T> Default for NameIndex<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            exact: HashMap::new(),
            lower_case: HashMap::new(),
        }
    }
}

impl<T> NameIndex<T> {
    /// Adds a file. If the name is taken, the new file replaces the old one, as it does when an
    /// archive is unpacked.
    fn insert(&mut self, name: &str, value: T) {
        let name = normalize_name(name);
        if name.is_empty() {
            return;
        }
        if let Some(&index) = self.exact.get(&name) {
            self.entries[index].1 = value;
            return;
        }
        let index = self.entries.len();
        self.lower_case.entry(name.to_lowercase()).or_insert(index);
        self.exact.insert(name.clone(), index);
        self.entries.push((name, value));
    }

    fn get(&self, name: &str) -> Option<&(String, T)> {
        let name = normalize_name(name);
        let index = self
            .exact
            .get(&name)
            .or_else(|| self.lower_case.get(&name.to_lowercase()))?;
        self.entries.get(*index)
    }

    /// Like [`get`](Self::get), with the error that [`Archive::read`] reports.
    fn require(&self, name: &str) -> Result<&(String, T), ArchiveError> {
        self.get(name).ok_or_else(|| ArchiveError::not_found(name))
    }

    fn names(&self) -> Vec<String> {
        self.entries.iter().map(|(name, _)| name.clone()).collect()
    }
}

/// What a decoder produced: the bytes, and what went wrong, if anything.
///
/// Decoders stop once they have more bytes than the limit, so one byte too many means that the
/// file is too large.
type Decoded = (Vec<u8>, Option<String>);

/// Turns decoder output into the result of [`Archive::read`].
fn conclude(name: &str, decoded: Decoded, limit: usize) -> Result<Vec<u8>, ArchiveError> {
    let (data, problem) = decoded;
    if data.len() > limit {
        return Err(ArchiveError::TooLarge {
            name: name.to_owned(),
            limit,
        });
    }
    match problem {
        Some(reason) => Err(ArchiveError::Damaged {
            name: name.to_owned(),
            reason,
            partial: data,
        }),
        None => Ok(data),
    }
}

/// Copies stored bytes, but no more than one past the limit.
fn copy_limited(data: &[u8], limit: usize) -> Vec<u8> {
    data[..data.len().min(limit.saturating_add(1))].to_vec()
}

/// Reads to the end, but no more than one byte past the limit.
fn read_limited(reader: impl Read, limit: usize) -> Decoded {
    let mut data = Vec::new();
    let result = reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut data);
    (data, result.err().map(|error| error.to_string()))
}

/// Decodes raw deflate data, but no more than one byte past the limit.
fn inflate(mut input: &[u8], limit: usize) -> Decoded {
    let most = limit.saturating_add(1);
    let mut output = vec![0; input.len().saturating_mul(2).max(4096).min(most)];
    let mut state = Box::<DecompressorOxide>::default();
    let mut filled = 0;
    loop {
        let (status, consumed, produced) = decompress(
            &mut state,
            input,
            &mut output,
            filled,
            TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        input = input.get(consumed..).unwrap_or_default();
        filled += produced;
        let problem = match status {
            TINFLStatus::Done => None,
            TINFLStatus::HasMoreOutput if output.len() < most => {
                let larger = output.len().saturating_mul(2).min(most);
                output.resize(larger, 0);
                continue;
            }
            TINFLStatus::HasMoreOutput => None,
            TINFLStatus::FailedCannotMakeProgress => Some("deflate data ends early".to_owned()),
            _ => Some("deflate data is invalid".to_owned()),
        };
        output.truncate(filled);
        return (output, problem);
    }
}

static CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
};

/// Computes the CRC-32 that ZIP and RAR use.
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |crc, &byte| {
        CRC_TABLE[usize::from(crc as u8 ^ byte)] ^ (crc >> 8)
    })
}

/// Reads `N` bytes at `at`, or `None` past the end.
fn bytes_at<const N: usize>(data: &[u8], at: usize) -> Option<[u8; N]> {
    data.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    bytes_at(data, at).map(u16::from_le_bytes)
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    bytes_at(data, at).map(u32::from_le_bytes)
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    bytes_at(data, at).map(u64::from_le_bytes)
}

/// Returns up to `length` bytes from `start`; fewer when the archive is cut short.
fn available(data: &[u8], start: usize, length: u64) -> &[u8] {
    let rest = data.get(start..).unwrap_or_default();
    let length = usize::try_from(length).unwrap_or(usize::MAX);
    &rest[..rest.len().min(length)]
}

/// Decodes a file name: UTF-8 if it is valid, otherwise the code page of old DOS programs.
fn decode_name(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(name) => name.to_owned(),
        Err(_) => decode(raw, Encoding::Cp437),
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ZipArchive>();
    assert_send_sync::<TarArchive>();
    assert_send_sync::<CabArchive>();
    assert_send_sync::<CfbArchive>();
    assert_send_sync::<RarArchive>();
    assert_send_sync::<FolderArchive>();
    assert_send_sync::<MemoryArchive>();
    assert_send_sync::<MultiArchive>();
    assert_send_sync::<ArchiveError>();
    #[cfg(feature = "sevenz")]
    assert_send_sync::<SevenZArchive>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_never_leave_the_archive() {
        for (input, want) in [
            ("a/b", "a/b"),
            ("/a//b/", "a/b"),
            ("./a/./b", "a/b"),
            ("a\\b\\..\\c", "a/c"),
            ("../../etc/passwd", "etc/passwd"),
            ("a/../../b", "b"),
            ("..", ""),
            ("", ""),
        ] {
            assert_eq!(normalize_name(input), want, "normalizing {input:?}");
        }
    }

    #[test]
    fn lookup_prefers_the_exact_name() {
        let mut index = NameIndex::default();
        index.insert("Readme", 1);
        index.insert("README", 2);
        index.insert("b", 3);
        index.insert("./b", 4);
        let find = |name| index.get(name).map(|entry| entry.1);
        assert_eq!(find("README"), Some(2));
        assert_eq!(find("readme"), Some(1));
        assert_eq!(find("x/../b"), Some(4));
        assert_eq!(find("c"), None);
        assert_eq!(index.names(), ["Readme", "README", "b"]);
    }

    #[test]
    fn crc_matches_the_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn inflate_stops_at_the_limit() {
        let packed = miniz_oxide::deflate::compress_to_vec(&[7; 100_000], 6);
        assert_eq!(inflate(&packed, 100_000), (vec![7; 100_000], None));
        assert_eq!(inflate(&packed, 99_999).0.len(), 100_000);
        assert_eq!(inflate(&packed, 0).0.len(), 1);
        let (data, problem) = inflate(&packed[..packed.len() / 2], 100_000);
        assert!(problem.is_some());
        assert!(data.iter().all(|&byte| byte == 7));
    }

    #[test]
    fn unknown_data_is_rejected() {
        for bytes in [&b""[..], b"hello", &[0; 2048]] {
            let result = open(Arc::from(bytes));
            assert!(matches!(result, Err(ArchiveError::UnknownFormat)));
        }
    }
}
