mod bits;
mod filter;
mod huffman;
mod legacy;
mod modern;
mod window;

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use super::{
    Archive, ArchiveError, Decoded, NameIndex, available, conclude, copy_limited, crc32,
    decode_name, u16_at, u32_at,
};
use filter::Filter;
use window::{Purpose, Window};

const RAR4_SIGNATURE: &[u8] = b"Rar!\x1A\x07\x00";
const RAR5_SIGNATURE: &[u8] = b"Rar!\x1A\x07\x01\x00";

/// Most links that are followed to find the content of a file.
const MAX_LINKS: usize = 8;

/// Most bytes that are unpacked from earlier files to reach a file in a solid archive.
const MAX_SKIPPED: u64 = 4 << 30;

/// How far back RAR 2.0 to 4.x data can refer.
const LEGACY_DICTIONARY: usize = 4 << 20;

/// shortcut: a solid archive with a larger dictionary fails if a file refers further back; raise
/// this if such archives turn up.
const MAX_DICTIONARY: u64 = 256 << 20;

/// A RAR archive in the format of RAR 1.5 to 4.x or of RAR 5 and later.
///
/// Reads stored files, and files compressed by RAR 2.0 and later. Not supported are encryption,
/// files that continue in another volume, and the methods of RAR 1.5 and RAR 7, `PPMd`, and the
/// sound mode of RAR 2.0.
///
/// In a solid archive, a file can be unpacked only after all files before it. Reading the files
/// in order costs no more than reading them once, because the state is kept between reads.
#[derive(Debug)]
pub struct RarArchive {
    data: Arc<[u8]>,
    files: Vec<RarFile>,
    index: NameIndex<usize>,
    is_damaged: bool,
    session: Mutex<Option<Session>>,
}

#[derive(Debug)]
struct RarFile {
    /// Folders and symbolic links are not listed.
    is_listed: bool,
    start: usize,
    packed: u64,
    unpacked: Option<u64>,
    crc: Option<u32>,
    method: Method,
    /// Whether it refers to the data of the files before it.
    is_solid: bool,
    dictionary: usize,
    is_encrypted: bool,
    is_split: bool,
    /// Another file that has the content of this one.
    link: Option<String>,
    /// Position of the first file that must be unpacked before this one, or its own.
    group: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Stored,
    Packed(Algorithm),
    Unsupported(&'static str),
}

/// The compression methods, by the RAR version that first had them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Algorithm {
    V20,
    V29,
    V50,
}

impl Algorithm {
    fn unpacker(self) -> Box<dyn Unpacker> {
        match self {
            Self::V20 => Box::new(legacy::Rar20::new()),
            Self::V29 => Box::new(legacy::Rar29::new()),
            Self::V50 => Box::new(modern::Rar50::new()),
        }
    }
}

/// Why a file could not be unpacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Damaged(&'static str),
    Unsupported(&'static str),
}

/// One of the compression methods, with the state that it keeps from file to file.
trait Unpacker: Send {
    /// Unpacks a file into `window` until it has `size` bytes or the data ends, and returns the
    /// filters to undo. The caller checks whether the file is complete.
    fn unpack(
        &mut self,
        packed: &[u8],
        size: u64,
        window: &mut Window,
    ) -> Result<Vec<Filter>, Failure>;
}

/// The state after some files of a solid group.
struct Session {
    group: usize,
    /// Position of the next file to unpack.
    next: usize,
    algorithm: Algorithm,
    unpacker: Box<dyn Unpacker>,
    window: Window,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("group", &self.group)
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

impl Session {
    fn new(group: usize, algorithm: Algorithm) -> Self {
        Self {
            group,
            next: group,
            algorithm,
            unpacker: algorithm.unpacker(),
            window: Window::default(),
        }
    }

    fn unpack(
        &mut self,
        algorithm: Algorithm,
        packed: &[u8],
        size: u64,
    ) -> Result<Vec<Filter>, Failure> {
        if self.algorithm != algorithm {
            self.algorithm = algorithm;
            self.unpacker = algorithm.unpacker();
        }
        self.unpacker.unpack(packed, size, &mut self.window)
    }
}

impl RarArchive {
    /// Reads the list of files. After damage, the files before it stay available.
    ///
    /// # Errors
    ///
    /// Fails if the data is not a RAR archive, if the list is encrypted, or if the archive is
    /// damaged before its first file.
    pub fn new(data: Arc<[u8]>) -> Result<Self, ArchiveError> {
        let mut listing = if data.starts_with(RAR5_SIGNATURE) {
            list_rar5(&data)?
        } else if data.starts_with(RAR4_SIGNATURE) {
            list_rar4(&data)?
        } else {
            return Err(ArchiveError::UnknownFormat);
        };
        if listing.is_damaged && listing.files.is_empty() {
            return Err(ArchiveError::Malformed {
                reason: "rar archive has no readable files",
            });
        }

        let mut index = NameIndex::default();
        let mut current_group = None;
        for (position, (name, file)) in listing.files.iter_mut().enumerate() {
            file.group = position;
            if matches!(file.method, Method::Packed(_)) {
                file.group = current_group.filter(|_| file.is_solid).unwrap_or(position);
                current_group = Some(file.group);
            }
            if file.is_listed {
                index.insert(name, position);
            }
        }
        Ok(Self {
            data,
            files: listing.files.into_iter().map(|(_, file)| file).collect(),
            index,
            is_damaged: listing.is_damaged,
            session: Mutex::new(None),
        })
    }

    /// Returns `true` if the list of files ends early because of damage.
    #[must_use]
    pub fn is_damaged(&self) -> bool {
        self.is_damaged
    }

    /// Finds the file with the content of `name`, following links.
    fn resolve(&self, name: &str) -> Result<usize, ArchiveError> {
        let mut position = self.index.require(name)?.1;
        for _ in 0..MAX_LINKS {
            match &self.files[position].link {
                Some(target) => position = self.index.require(target)?.1,
                None => return Ok(position),
            }
        }
        Err(ArchiveError::Damaged {
            name: name.to_owned(),
            reason: "it links to too many other files".to_owned(),
            partial: Vec::new(),
        })
    }

    fn packed(&self, file: &RarFile) -> &[u8] {
        available(&self.data, file.start, file.packed)
    }

    /// Unpacks a compressed file, after the files that it needs.
    fn unpack(
        &self,
        position: usize,
        algorithm: Algorithm,
        limit: usize,
    ) -> Result<Decoded, ArchiveError> {
        let file = &self.files[position];
        let mut session = self
            .take_session()
            .filter(|session| session.group == file.group && session.next <= position)
            .unwrap_or_else(|| Session::new(file.group, algorithm));
        match self.skip_files(&mut session, position) {
            Ok(()) => {}
            Err(Failure::Unsupported(feature)) => return Err(ArchiveError::unsupported(feature)),
            Err(Failure::Damaged(reason)) => {
                let problem = format!("a file that it depends on cannot be unpacked: {reason}");
                return Ok((Vec::new(), Some(problem)));
            }
        }

        let most = (limit as u64).saturating_add(1);
        let size = file.unpacked.map_or(most, |size| size.min(most));
        session.window.begin_file(file.dictionary, Purpose::Content);
        let result = session.unpack(algorithm, self.packed(file), size);
        let mut content = session.window.file().to_vec();
        if result.is_ok() && content.len() <= limit && self.is_needed_later(position) {
            session.next = position + 1;
            self.put_session(session);
        }
        match result.and_then(|filters| filter::apply_all(&filters, &mut content)) {
            Ok(()) => Ok((content, None)),
            Err(Failure::Damaged(reason)) => Ok((content, Some(reason.to_owned()))),
            Err(Failure::Unsupported(feature)) => Err(ArchiveError::unsupported(feature)),
        }
    }

    /// Unpacks the files of the session's group that come before `position`.
    fn skip_files(&self, session: &mut Session, position: usize) -> Result<(), Failure> {
        let mut left = MAX_SKIPPED;
        for file in &self.files[session.next..position] {
            let Method::Packed(algorithm) = file.method else {
                continue;
            };
            if file.is_encrypted {
                return Err(Failure::Damaged("it is encrypted"));
            }
            let size = file.unpacked.unwrap_or(left);
            if size > left {
                return Err(Failure::Unsupported("solid RAR archive over 4 GiB"));
            }
            session.window.begin_file(file.dictionary, Purpose::History);
            session.unpack(algorithm, self.packed(file), size)?;
            left -= session.window.written().min(left);
        }
        Ok(())
    }

    /// Returns `true` if the next compressed file continues from the one at `position`.
    fn is_needed_later(&self, position: usize) -> bool {
        self.files[position + 1..]
            .iter()
            .find(|file| matches!(file.method, Method::Packed(_)))
            .is_some_and(|file| file.group == self.files[position].group)
    }

    fn take_session(&self) -> Option<Session> {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn put_session(&self, session: Session) {
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = Some(session);
    }
}

impl Archive for RarArchive {
    fn names(&self) -> Vec<String> {
        self.index.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let position = self.resolve(name)?;
        let file = &self.files[position];
        if file.is_encrypted {
            return Err(ArchiveError::Encrypted {
                name: Some(name.to_owned()),
            });
        }
        if file.is_split {
            return Err(ArchiveError::unsupported("RAR file in several volumes"));
        }
        if file.unpacked.is_some_and(|size| size > limit as u64) {
            return Err(ArchiveError::TooLarge {
                name: name.to_owned(),
                limit,
            });
        }
        let (content, problem) = match file.method {
            Method::Stored => (copy_limited(self.packed(file), limit), None),
            Method::Packed(algorithm) => self.unpack(position, algorithm, limit)?,
            Method::Unsupported(feature) => return Err(ArchiveError::unsupported(feature)),
        };
        let problem = problem.or_else(|| {
            if file
                .unpacked
                .is_some_and(|size| size != content.len() as u64)
            {
                Some("its data ends early".to_owned())
            } else if file.crc.is_some_and(|crc| crc != crc32(&content)) {
                Some("its checksum is wrong".to_owned())
            } else {
                None
            }
        });
        conclude(name, (content, problem), limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.index.get(name).is_some()
    }
}

/// The files of an archive, with their names.
#[derive(Default)]
struct Listing {
    files: Vec<(String, RarFile)>,
    is_damaged: bool,
}

/// Lists an archive of RAR 1.5 to 4.x.
fn list_rar4(data: &[u8]) -> Result<Listing, ArchiveError> {
    const MAIN: u8 = 0x73;
    const FILE: u8 = 0x74;
    const SERVICE: u8 = 0x7A;
    const END: u8 = 0x7B;
    const FLAG_ENCRYPTED_HEADERS: u16 = 0x80;
    const FLAG_LARGE: u16 = 0x100;
    const FLAG_HAS_BODY: u16 = 0x8000;

    let mut listing = Listing::default();
    let mut at = RAR4_SIGNATURE.len();
    while at < data.len() {
        let Some((kind, flags, header)) = rar4_header(data, at) else {
            listing.is_damaged = true;
            break;
        };
        if kind == MAIN && flags & FLAG_ENCRYPTED_HEADERS != 0 {
            return Err(ArchiveError::Encrypted { name: None });
        }
        if kind == END {
            break;
        }
        let start = at + header.len();
        let mut packed = 0;
        if flags & FLAG_HAS_BODY != 0 || kind == FILE {
            packed = u64::from(u32_at(header, 7).unwrap_or(0));
        }
        if matches!(kind, FILE | SERVICE) && flags & FLAG_LARGE != 0 {
            packed |= u64::from(u32_at(header, 32).unwrap_or(0)) << 32;
        }
        if kind == FILE {
            match read_rar4_file(header, flags, start, packed) {
                Some(file) => listing.files.push(file),
                None => listing.is_damaged = true,
            }
        }
        match next_header(data, start, packed) {
            Some(next) => at = next,
            None => {
                listing.is_damaged = true;
                break;
            }
        }
    }
    Ok(listing)
}

/// Returns where the header after a body is, or `None` if the body is cut short.
fn next_header(data: &[u8], start: usize, body: u64) -> Option<usize> {
    let end = start.checked_add(usize::try_from(body).ok()?)?;
    (end <= data.len()).then_some(end)
}

/// Reads a header's type and flags, and checks its checksum.
fn rar4_header(data: &[u8], at: usize) -> Option<(u8, u16, &[u8])> {
    let size = usize::from(u16_at(data, at + 5)?);
    let header = data.get(at..at + size)?;
    let kind = *header.get(2)?;
    let flags = u16_at(header, 3)?;
    let expected = u16_at(header, 0)?;
    // The size field itself lies inside a header of at least seven bytes.
    (size >= 7 && crc32(&header[2..]) as u16 == expected).then_some((kind, flags, header))
}

fn read_rar4_file(
    header: &[u8],
    flags: u16,
    start: usize,
    packed: u64,
) -> Option<(String, RarFile)> {
    const FLAG_SPLIT: u16 = 1 | 2;
    const FLAG_ENCRYPTED: u16 = 4;
    const FLAG_SOLID: u16 = 0x10;
    const FOLDER: u16 = 0xE0;
    const FLAG_LARGE: u16 = 0x100;
    const FLAG_UNICODE_NAME: u16 = 0x200;

    let low_size = u32_at(header, 11)?;
    let mut unpacked = (low_size != u32::MAX).then_some(u64::from(low_size));
    let mut name_start = 32;
    if flags & FLAG_LARGE != 0 {
        unpacked = Some(u64::from(low_size) | (u64::from(u32_at(header, 36)?) << 32));
        name_start = 40;
    }
    let name_length = usize::from(u16_at(header, 26)?);
    let raw_name = header.get(name_start..name_start + name_length)?;
    let name = if flags & FLAG_UNICODE_NAME != 0 {
        decode_unicode_name(raw_name)
    } else {
        decode_name(raw_name)
    };
    let method = match (*header.get(25)?, *header.get(24)?) {
        (0x30, _) => Method::Stored,
        (_, 20 | 26) => Method::Packed(Algorithm::V20),
        (_, 29 | 36) => Method::Packed(Algorithm::V29),
        _ => Method::Unsupported("RAR 1.5 compression"),
    };
    let file = RarFile {
        is_listed: flags & FOLDER != FOLDER,
        start,
        packed,
        unpacked,
        crc: Some(u32_at(header, 16)?),
        method,
        is_solid: flags & FLAG_SOLID != 0,
        dictionary: LEGACY_DICTIONARY,
        is_encrypted: flags & FLAG_ENCRYPTED != 0,
        is_split: flags & FLAG_SPLIT != 0,
        link: None,
        group: 0,
    };
    Some((name, file))
}

/// Decodes a RAR 3 name: a plain one, a zero, and instructions that turn it into UTF-16.
fn decode_unicode_name(raw: &[u8]) -> String {
    let Some(end) = raw.iter().position(|&byte| byte == 0) else {
        return decode_name(raw);
    };
    let plain = &raw[..end];
    let mut input = raw[end + 1..].iter().copied();
    let Some(high) = input.next().map(|byte| u16::from(byte) << 8) else {
        return decode_name(plain);
    };
    let mut units = Vec::new();
    'name: while let Some(flags) = input.next() {
        for shift in [6, 4, 2, 0] {
            let Some(byte) = input.next() else {
                break 'name;
            };
            match (flags >> shift) & 3 {
                0 => units.push(u16::from(byte)),
                1 => units.push(u16::from(byte) | high),
                2 => {
                    let Some(upper) = input.next() else {
                        break 'name;
                    };
                    units.push(u16::from_le_bytes([byte, upper]));
                }
                // Repeats part of the plain name, perhaps moved to the common high byte.
                _ => {
                    let count = usize::from(byte & 0x7F) + 2;
                    let correction = if byte & 0x80 == 0 { None } else { input.next() };
                    let part = plain.iter().skip(units.len()).take(count);
                    units.extend(part.map(|&old| match correction {
                        Some(correction) => u16::from(old.wrapping_add(correction)) | high,
                        None => u16::from(old),
                    }));
                }
            }
        }
    }
    String::from_utf16_lossy(&units)
}

/// Lists an archive of RAR 5 or later.
fn list_rar5(data: &[u8]) -> Result<Listing, ArchiveError> {
    const FILE: u64 = 2;
    const ENCRYPTION: u64 = 4;
    const END: u64 = 5;

    let mut listing = Listing::default();
    let mut at = RAR5_SIGNATURE.len();
    while at < data.len() {
        let Some(header) = Rar5Header::read(data, at) else {
            listing.is_damaged = true;
            break;
        };
        match header.kind {
            FILE => match read_rar5_file(&header) {
                Some(file) => listing.files.push(file),
                None => listing.is_damaged = true,
            },
            ENCRYPTION => return Err(ArchiveError::Encrypted { name: None }),
            END => break,
            _ => {}
        }
        match next_header(data, header.end, header.body) {
            Some(next) => at = next,
            None => {
                listing.is_damaged = true;
                break;
            }
        }
    }
    Ok(listing)
}

struct Rar5Header<'data> {
    kind: u64,
    flags: u64,
    /// The fields that depend on the kind.
    fields: Fields<'data>,
    /// Optional records.
    extra: Fields<'data>,
    /// Where the header ends and its body starts.
    end: usize,
    /// Size of the body.
    body: u64,
}

impl<'data> Rar5Header<'data> {
    fn read(data: &'data [u8], at: usize) -> Option<Self> {
        const FLAG_EXTRA: u64 = 1;
        const FLAG_BODY: u64 = 2;

        let checked = data.get(at + 4..)?;
        let mut fields = Fields(checked);
        let size = usize::try_from(fields.number()?).ok()?;
        let checked_size = (checked.len() - fields.0.len()).checked_add(size)?;
        if crc32(checked.get(..checked_size)?) != u32_at(data, at)? {
            return None;
        }
        fields = Fields(fields.take(size)?);

        let kind = fields.number()?;
        let flags = fields.number()?;
        let mut optional = |flag: u64| {
            if flags & flag != 0 {
                fields.number()
            } else {
                Some(0)
            }
        };
        let extra_size = usize::try_from(optional(FLAG_EXTRA)?).ok()?;
        let body = optional(FLAG_BODY)?;
        let own_size = fields.0.len().checked_sub(extra_size)?;
        let own = fields.take(own_size)?;
        Some(Self {
            kind,
            flags,
            fields: Fields(own),
            extra: fields,
            end: at + 4 + checked_size,
            body,
        })
    }
}

/// Header data that is read from front to back.
#[derive(Clone)]
struct Fields<'data>(&'data [u8]);

impl<'data> Fields<'data> {
    fn take(&mut self, size: usize) -> Option<&'data [u8]> {
        let (taken, rest) = self.0.split_at_checked(size)?;
        self.0 = rest;
        Some(taken)
    }

    /// Reads a number with seven bits in each byte, the lowest first.
    fn number(&mut self) -> Option<u64> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let byte = *self.take(1)?.first()?;
            number |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Some(number);
            }
        }
        None
    }

    /// Reads a number, then that many bytes.
    fn sized(&mut self) -> Option<&'data [u8]> {
        let size = usize::try_from(self.number()?).ok()?;
        self.take(size)
    }
}

fn read_rar5_file(header: &Rar5Header<'_>) -> Option<(String, RarFile)> {
    const FLAG_SPLIT: u64 = 8 | 0x10;
    const FILE_FOLDER: u64 = 1;
    const FILE_HAS_TIME: u64 = 2;
    const FILE_HAS_CRC: u64 = 4;
    const FILE_UNKNOWN_SIZE: u64 = 8;
    const EXTRA_ENCRYPTION: u64 = 1;
    const EXTRA_REDIRECTION: u64 = 5;
    const HARD_LINK: u64 = 4;
    const FILE_COPY: u64 = 5;

    let mut fields = header.fields.clone();
    let flags = fields.number()?;
    let size = fields.number()?;
    let _attributes = fields.number()?;
    if flags & FILE_HAS_TIME != 0 {
        fields.take(4)?;
    }
    // shortcut: a BLAKE2 hash, which some archives have instead of the CRC, is not checked.
    let crc = if flags & FILE_HAS_CRC == 0 {
        None
    } else {
        Some(u32_at(fields.take(4)?, 0)?)
    };
    let compression = fields.number()?;
    let _host_system = fields.number()?;
    let name = decode_name(fields.sized()?);
    let (method, dictionary) = rar5_method(compression);

    let mut file = RarFile {
        is_listed: flags & FILE_FOLDER == 0,
        start: header.end,
        packed: header.body,
        unpacked: (flags & FILE_UNKNOWN_SIZE == 0).then_some(size),
        crc,
        method,
        is_solid: compression & 0x40 != 0,
        dictionary,
        is_encrypted: false,
        is_split: header.flags & FLAG_SPLIT != 0,
        link: None,
        group: 0,
    };
    let mut extra = header.extra.clone();
    while let Some(record) = extra.sized() {
        let mut record = Fields(record);
        match record.number() {
            Some(EXTRA_ENCRYPTION) => file.is_encrypted = true,
            Some(EXTRA_REDIRECTION) => {
                let kind = record.number()?;
                let _flags = record.number()?;
                let target = decode_name(record.sized()?);
                if matches!(kind, HARD_LINK | FILE_COPY) {
                    file.link = Some(target);
                } else {
                    file.is_listed = false;
                }
            }
            _ => {}
        }
    }
    Some((name, file))
}

/// Returns the method and the dictionary size.
fn rar5_method(compression: u64) -> (Method, usize) {
    /// RAR 7 marks files this way that it packed with the method of RAR 5.
    const FLAG_RAR5_METHOD: u64 = 0x10_0000;

    let version = compression & 0x3F;
    let method = match ((compression >> 7) & 7, version) {
        (0, _) => Method::Stored,
        (_, 0) => Method::Packed(Algorithm::V50),
        (_, 1) if compression & FLAG_RAR5_METHOD != 0 => Method::Packed(Algorithm::V50),
        _ => Method::Unsupported("RAR 7 compression"),
    };
    let exponent = compression >> 10;
    let dictionary = if version == 0 {
        0x2_0000_u64 << (exponent & 0xF)
    } else {
        let base = 0x2_0000_u64 << (exponent & 0x1F);
        base + base / 32 * ((compression >> 15) & 0x1F)
    };
    // The cap is far below what `usize` holds.
    (method, dictionary.min(MAX_DICTIONARY) as usize)
}

const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<Session>();
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Packs ones and zeros into bytes; other characters are only for the reader.
    fn bits(text: &str) -> (Vec<u8>, usize) {
        let mut bytes = Vec::new();
        let mut count = 0;
        for bit in text.bytes().filter(|byte| matches!(byte, b'0' | b'1')) {
            if count % 8 == 0 {
                bytes.push(0);
            }
            if let Some(last) = bytes.last_mut() {
                *last |= (bit - b'0') << (7 - count % 8);
            }
            count += 1;
        }
        (bytes, count)
    }

    /// Code lengths for the small code: 0 is 00, 2 is 01, zeros are 10 (long) and 111 (short),
    /// and 1 is 110.
    const LEVELS: &str = "0010 0011 0010 1111 1101 0011 0010";
    /// 97 zeros, then `a` and `b` with two bits, then 157 zeros.
    const LETTERS: &str = "10 1010110 01 01 10 1111111 10 0001000";

    struct Sample<'a> {
        name: &'a str,
        packed: &'a [u8],
        content: &'a [u8],
        is_solid: bool,
    }

    const SAMPLE_CONTENT: &[u8] = b"hello";

    fn stored(name: &str) -> Sample<'_> {
        Sample {
            name,
            packed: SAMPLE_CONTENT,
            content: SAMPLE_CONTENT,
            is_solid: false,
        }
    }

    fn packed<'a>(
        name: &'a str,
        packed: &'a [u8],
        content: &'a [u8],
        is_solid: bool,
    ) -> Sample<'a> {
        Sample {
            name,
            packed,
            content,
            is_solid,
        }
    }

    fn rar4_block(kind: u8, flags: u16, fields: &[u8], body: &[u8]) -> Vec<u8> {
        let mut header = vec![kind];
        header.extend(flags.to_le_bytes());
        header.extend((fields.len() as u16 + 7).to_le_bytes());
        header.extend(fields);
        let mut block = (crc32(&header) as u16).to_le_bytes().to_vec();
        block.extend(header);
        block.extend(body);
        block
    }

    fn rar4_file(sample: &Sample<'_>, version: u8, method: u8, extra_flags: u16) -> Vec<u8> {
        let mut fields = Vec::new();
        fields.extend((sample.packed.len() as u32).to_le_bytes());
        fields.extend((sample.content.len() as u32).to_le_bytes());
        fields.push(2);
        fields.extend(crc32(sample.content).to_le_bytes());
        fields.extend([0; 4]);
        fields.extend([version, method]);
        fields.extend((sample.name.len() as u16).to_le_bytes());
        fields.extend([0; 4]);
        fields.extend(sample.name.as_bytes());
        let solid = if sample.is_solid { 0x10 } else { 0 };
        rar4_block(0x74, 0x8000 | solid | extra_flags, &fields, sample.packed)
    }

    fn rar4(blocks: &[Vec<u8>]) -> RarArchive {
        let mut data = RAR4_SIGNATURE.to_vec();
        data.extend(rar4_block(0x73, 0, &[0; 6], &[]));
        data.extend(blocks.concat());
        data.extend(rar4_block(0x7B, 0, &[], &[]));
        RarArchive::new(data.into()).expect("archive can be opened")
    }

    fn rar5_block(fields: &[u8], body: &[u8]) -> Vec<u8> {
        let mut header = vec![fields.len() as u8];
        header.extend(fields);
        let mut block = crc32(&header).to_le_bytes().to_vec();
        block.extend(header);
        block.extend(body);
        block
    }

    fn rar5_file(sample: &Sample<'_>, compression: u16, extra: &[u8]) -> Vec<u8> {
        // Every number here is below 128, so it takes one byte.
        let mut fields = vec![2, 3, extra.len() as u8, sample.packed.len() as u8];
        fields.extend([4, sample.content.len() as u8, 0]);
        fields.extend(crc32(sample.content).to_le_bytes());
        let solid = if sample.is_solid { 0x40 } else { 0 };
        let compression = compression | solid;
        fields.extend([(compression as u8 & 0x7F) | 0x80, (compression >> 7) as u8]);
        fields.extend([0, sample.name.len() as u8]);
        fields.extend(sample.name.as_bytes());
        fields.extend(extra);
        rar5_block(&fields, sample.packed)
    }

    fn rar5_data(blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut data = RAR5_SIGNATURE.to_vec();
        data.extend(rar5_block(&[1, 0, 0], &[]));
        data.extend(blocks.concat());
        data.extend(rar5_block(&[5, 0, 0], &[]));
        data
    }

    fn rar5(blocks: &[Vec<u8>]) -> RarArchive {
        RarArchive::new(rar5_data(blocks).into()).expect("archive can be opened")
    }

    /// Wraps compressed bits in the header of a RAR 5 block, the only one of its file.
    fn rar5_packed(flags: u8, text: &str) -> Vec<u8> {
        let (bytes, count) = bits(text);
        let flags = flags | 0x40 | ((count + 7) % 8) as u8;
        let size = bytes.len() as u8;
        let mut packed = vec![flags, 0x5A ^ flags ^ size, size];
        packed.extend(bytes);
        packed
    }

    /// Main symbols: `a` 00, `b` 01, filter 10, match of three bytes 11. Distances: 2 is 0 and 3
    /// is 1.
    fn rar5_codes() -> String {
        format!("{LEVELS} {LETTERS} 01 111 011 01 10 0100000 110 110 10 1101110")
    }

    fn read(archive: &RarArchive, name: &str) -> Vec<u8> {
        archive.read(name, 100).expect("file is readable")
    }

    #[test]
    fn reads_stored_files() {
        let old = rar4(&[rar4_file(&stored("dir\\a.txt"), 20, 0x30, 0)]);
        let new = rar5(&[rar5_file(&stored("dir/a.txt"), 0, &[])]);
        for archive in [old, new] {
            assert!(!archive.is_damaged());
            assert_eq!(archive.names(), ["dir/a.txt"]);
            assert_eq!(read(&archive, "DIR/a.txt"), SAMPLE_CONTENT);
            assert!(matches!(
                archive.read("dir/a.txt", 4),
                Err(ArchiveError::TooLarge { .. })
            ));
            assert!(matches!(
                archive.read("b", 4),
                Err(ArchiveError::NotFound { .. })
            ));
        }
    }

    #[test]
    fn unpacks_rar5_files_in_any_order() {
        let first = rar5_packed(0x80, &format!("{} 00 01 11 0", rar5_codes()));
        // The second file uses the codes and the data of the first.
        let second = rar5_packed(0, "01 11 0");
        let archive = rar5(&[
            rar5_file(&packed("1", &first, b"ababa", false), 0x180, &[]),
            rar5_file(&stored("stored"), 0, &[]),
            rar5_file(&packed("2", &second, b"baba", true), 0x180, &[]),
        ]);
        for name in ["2", "1", "2", "stored", "1", "1"] {
            let want: &[u8] = match name {
                "1" => b"ababa",
                "2" => b"baba",
                _ => SAMPLE_CONTENT,
            };
            assert_eq!(read(&archive, name), want, "file {name}");
        }
    }

    #[test]
    fn undoes_rar5_filters() {
        // A delta filter for the next five bytes, with one channel.
        let filter = "10 00 00000000 00 00000101 000 00000";
        let packed = rar5_packed(0x80, &format!("{} {filter} 00 01 11 0", rar5_codes()));
        let sample = Sample {
            name: "a",
            packed: &packed,
            content: &[159, 61, 220, 122, 25],
            is_solid: false,
        };
        let archive = rar5(&[rar5_file(&sample, 0x180, &[])]);
        assert_eq!(read(&archive, "a"), sample.content);
    }

    #[test]
    fn unpacks_rar4_files() {
        // Main symbols: `a` 00, `b` 01, end 10, match of three bytes 11. Distances: 2 is 0.
        let codes = format!("00 {LEVELS} {LETTERS} 01 10 0000011 01 10 0010001 110 10 1011100");
        let (first, _) = bits(&format!("{codes} 00 01 11 0 10 00"));
        let (second, _) = bits("01 11 0 10 00");
        let archive = rar4(&[
            rar4_file(&packed("1", &first, b"ababa", false), 29, 0x33, 0),
            rar4_file(&packed("2", &second, b"baba", true), 29, 0x33, 0),
        ]);
        assert_eq!(read(&archive, "2"), b"baba");
        assert_eq!(read(&archive, "1"), b"ababa");
        assert_eq!(read(&archive, "2"), b"baba");
    }

    #[test]
    fn unpacks_rar2_files() {
        // The small code has 19 lengths of four bits, and its zeros have other numbers.
        let levels = format!("0010 0011 0010 {} 0011 0010", "0000".repeat(14));
        // Main symbols: `a` 00, `b` 01, repeat 10, match of three bytes 11. Distances: 2 is 0.
        let codes = format!("00 {levels} {LETTERS} 01 10 0000010 01 10 0010001 110 10 0111111");
        let (packed, _) = bits(&format!("{codes} 00 01 11 0 10"));
        let sample = Sample {
            name: "a",
            packed: &packed,
            content: b"abababab",
            is_solid: false,
        };
        let archive = rar4(&[rar4_file(&sample, 20, 0x33, 0)]);
        assert_eq!(read(&archive, "a"), sample.content);
    }

    #[test]
    fn names_what_it_cannot_read() {
        let sample = stored("a");
        let encrypted = [
            rar4(&[rar4_file(&sample, 29, 0x30, 4)]),
            rar5(&[rar5_file(&sample, 0, &[2, 1, 0])]),
        ];
        for archive in encrypted {
            assert!(matches!(
                archive.read("a", 9),
                Err(ArchiveError::Encrypted { name: Some(_) })
            ));
        }
        let unsupported = [
            rar4(&[rar4_file(&sample, 29, 0x30, 2)]),
            rar4(&[rar4_file(&sample, 15, 0x33, 0)]),
            rar5(&[rar5_file(&sample, 0x181, &[])]),
        ];
        for archive in unsupported {
            assert!(matches!(
                archive.read("a", 9),
                Err(ArchiveError::Unsupported { .. })
            ));
        }

        let mut data = RAR4_SIGNATURE.to_vec();
        data.extend(rar4_block(0x73, 0x80, &[0; 6], &[]));
        assert!(matches!(
            RarArchive::new(data.into()),
            Err(ArchiveError::Encrypted { name: None })
        ));
    }

    #[test]
    fn follows_links_but_not_forever() {
        let empty = |name| Sample {
            name,
            packed: &[],
            content: &[],
            is_solid: false,
        };
        // Record size, type 5, link type, flags, name length, name.
        let archive = rar5(&[
            rar5_file(&stored("a"), 0, &[]),
            rar5_file(&empty("copy"), 0, &[5, 5, 5, 0, 1, b'a']),
            rar5_file(&empty("loop"), 0, &[8, 5, 4, 0, 4, b'l', b'o', b'o', b'p']),
            rar5_file(&empty("symlink"), 0, &[5, 5, 1, 0, 1, b'a']),
        ]);
        assert_eq!(archive.names(), ["a", "copy", "loop"]);
        assert_eq!(read(&archive, "copy"), SAMPLE_CONTENT);
        assert!(archive.read("loop", 9).is_err());
    }

    #[test]
    fn unicode_names_are_rebuilt() {
        // Copy `a`, add the high byte 4 to 0x30, then repeat four characters.
        let raw = b"a?.txt\0\x04\x1Ca\x30\x02";
        assert_eq!(decode_unicode_name(raw), "a\u{430}.txt");
        assert_eq!(decode_unicode_name("é.txt".as_bytes()), "é.txt");
        assert_eq!(decode_unicode_name(b"a\0"), "a");
        // Moves the plain characters by one, to the common high byte.
        assert_eq!(decode_unicode_name(b"ab\0\x00\xC0\x80\x01"), "bc");
    }

    #[test]
    fn damage_is_reported_with_the_readable_part() {
        let mut data = rar5_data(&[rar5_file(&stored("a"), 0, &[])]);
        let at = data
            .windows(SAMPLE_CONTENT.len())
            .position(|window| window == SAMPLE_CONTENT)
            .expect("content is stored");
        data[at] = b'j';
        let archive = RarArchive::new(data.clone().into()).expect("headers are intact");
        let error = archive.read("a", 9).expect_err("checksum is wrong");
        assert_eq!(error.into_partial().as_deref(), Some(&b"jello"[..]));

        data.truncate(at + 2);
        let archive = RarArchive::new(data.into()).expect("header is intact");
        assert!(archive.is_damaged());
        let error = archive.read("a", 9).expect_err("file is cut short");
        assert_eq!(error.into_partial().as_deref(), Some(&b"je"[..]));
    }

    #[test]
    fn broken_compressed_data_does_not_panic() {
        let codes = rar5_codes();
        let old_codes = format!("00 {LEVELS} {LETTERS} 01 10 0000011 01 10 0010001 110 10 1011100");
        let new = rar5_packed(0x80, &format!("{codes} 00 01 11 0 10 00 01 11 0 11 0"));
        let (old, _) = bits(&format!("{old_codes} 00 01 11 0 11 0 00 01 10 00"));
        for (packed, algorithm) in [
            (&new, Algorithm::V50),
            (&old, Algorithm::V29),
            (&old, Algorithm::V20),
        ] {
            for bit in 0..packed.len() * 8 {
                let mut broken = packed.clone();
                broken[bit / 8] ^= 0x80 >> (bit % 8);
                if algorithm == Algorithm::V50 && broken.len() > 2 {
                    broken[1] = 0x5A ^ broken[0] ^ broken[2];
                }
                let mut session = Session::new(0, algorithm);
                session.window.begin_file(1 << 17, Purpose::Content);
                let _ = session.unpack(algorithm, &broken, 1000);
                assert!(session.window.written() <= 1000);
            }
        }
    }
}
