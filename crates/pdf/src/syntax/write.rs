//! Writing files: complete, as an update appended to the original, or as an exact snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rayon::prelude::{IntoParallelIterator, IntoParallelRefIterator, ParallelIterator};
use rupdf_codec::crypto::sha256;
use rupdf_codec::{encode_ascii85, encode_brotli, encode_flate};

use super::crypt::{EncryptionSettings, Entropy, Security, signature_contents};
use super::edit::{Edit, warn_restricted_modification};
use super::error::SyntaxError;
use super::file::{File, check_cancel};
use super::filters::{StreamFilter, stream_filters, with_filters};
use super::linearize;
use super::object::{Dict, MAX_OBJECT_NUMBER, ObjRef, Object, PdfVersion, Stream, int};
use super::serialize::{MAX_WRITE_DEPTH, Style, write_dict, write_object};
use super::string::PdfString;
use super::xref::{Entry, Location, XrefKind};

/// Objects in one object stream. A reader must unpack all of them to get one.
const OBJECTS_PER_STREAM: usize = 256;

/// Passes that look for duplicates. Each one can only merge objects one level further up.
const MAX_MERGE_PASSES: usize = 32;

/// Filters that hold general data. The others hold images, which stay compressed.
const GENERAL_FILTERS: [&str; 6] = [
    "ASCIIHexDecode",
    "ASCII85Decode",
    "RunLengthDecode",
    "LZWDecode",
    "FlateDecode",
    "BrotliDecode",
];

/// The form of the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WriteMode {
    /// A new, complete file.
    #[default]
    Rewrite,
    /// The original bytes with the changes after them. Signatures stay valid.
    Incremental,
    /// A complete file that keeps object numbers, streams, encryption, and identifier as they
    /// are. The other options are ignored. Meant for saving work in progress.
    Snapshot,
}

/// What to do with the data of streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StreamMode {
    /// Leave it as it is.
    #[default]
    Keep,
    /// Compress what is not compressed yet, or only weakly.
    Compress,
    /// Undo every filter except those of images.
    Decompress,
}

/// How to compress streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Compression {
    /// Flate, which every reader knows, at a level from 0 to 10.
    Flate(u8),
    /// Brotli, which is smaller but which few readers know yet, at a quality from 0 to 11.
    Brotli(u8),
}

impl Default for Compression {
    fn default() -> Self {
        Self::Flate(6)
    }
}

/// How thoroughly to clean up. Each level includes those before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Garbage {
    /// Keep every object.
    #[default]
    None,
    /// Drop objects that nothing refers to.
    Unused,
    /// Also number the remaining objects without gaps.
    Compact,
    /// Also store equal objects once, except streams.
    MergeDuplicates,
    /// Also store equal streams once.
    MergeStreams,
}

/// What to do about encryption.
#[derive(Debug, Clone, Default)]
pub enum EncryptionChange {
    /// Stay as the file is.
    #[default]
    Keep,
    /// Write without encryption.
    Remove,
    /// Encrypt with a new key.
    Set(EncryptionSettings),
}

/// What to do with the file identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IdPolicy {
    /// Leave both parts alone.
    Keep,
    /// Keep the first part, which names the document, and renew the second, which names this
    /// version of it.
    #[default]
    Update,
    /// Renew both parts, for a new document.
    Regenerate,
}

/// How to write a file.
///
/// # Examples
///
/// ```
/// use rupdf_pdf::syntax::write::{Garbage, StreamMode, WriteOptions, write};
/// use rupdf_pdf::syntax::File;
///
/// let options = WriteOptions {
///     garbage: Garbage::MergeStreams,
///     streams: StreamMode::Compress,
///     object_streams: true,
///     ..WriteOptions::default()
/// };
/// let bytes = write(&File::empty(), &options)?;
/// assert!(bytes.starts_with(b"%PDF-1.7"));
/// # Ok::<(), rupdf_pdf::syntax::SyntaxError>(())
/// ```
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// The form of the output.
    pub mode: WriteMode,
    /// What to do with the data of streams.
    pub streams: StreamMode,
    /// How to compress, where `streams` or `object_streams` asks for it.
    pub compression: Compression,
    /// How thoroughly to clean up.
    pub garbage: Garbage,
    /// What to do about encryption.
    pub encryption: EncryptionChange,
    /// What to do with the file identifier.
    pub id: IdPolicy,
    /// Packs small objects into compressed streams. Needs a reader for PDF 1.5.
    pub object_streams: bool,
    /// Orders the file so that its first page can be shown before the rest has arrived.
    pub linearize: bool,
    /// Lays objects out for people to read.
    pub pretty: bool,
    /// Uses only ASCII characters, also inside streams.
    pub ascii: bool,
    /// Gives the same bytes for the same document and options every time.
    ///
    /// Keys and initialization vectors then follow from the document and the passwords instead of
    /// being random, so do not combine this with encryption that has to hold.
    pub deterministic: bool,
    /// Overrides stream compression specifically for embedded font programs (`/FontFile*`).
    pub compress_fonts: Option<bool>,
    /// Overrides stream compression specifically for lossless/raw image streams (`/Subtype /Image`).
    pub compress_images: Option<bool>,
}

/// Writes `file` as `options` ask.
///
/// Damaged streams are written as they are stored, and references to missing objects become null.
///
/// # Errors
///
/// Returns [`SyntaxError::InvalidOption`] for options that exclude one another,
/// [`SyntaxError::LimitExceeded`] if the result would not be a valid file,
/// [`SyntaxError::Encryption`] if encryption fails, and [`SyntaxError::Cancelled`] if the work was
/// cancelled.
pub fn write(file: &File, options: &WriteOptions) -> Result<Vec<u8>, SyntaxError> {
    check_cancel(file.cancel_token())?;
    if file.is_partial() {
        return Err(SyntaxError::InvalidOption(
            "the file has not arrived completely",
        ));
    }
    if !file.permissions().can_modify()
        && (file.is_changed()
            || !matches!(options.encryption, EncryptionChange::Keep)
            || options.garbage > Garbage::None
            || options.streams != StreamMode::Keep
            || options.linearize)
    {
        warn_restricted_modification(file);
    }
    let snapshot;
    let options = if options.mode == WriteMode::Snapshot {
        snapshot = WriteOptions {
            id: IdPolicy::Keep,
            deterministic: options.deterministic,
            ..WriteOptions::default()
        };
        &snapshot
    } else {
        options
    };
    let encrypts = match options.encryption {
        EncryptionChange::Keep => file.security().is_some(),
        EncryptionChange::Remove => false,
        EncryptionChange::Set(_) => true,
    };
    if options.ascii && encrypts {
        return Err(SyntaxError::InvalidOption(
            "encrypted files cannot be plain ASCII",
        ));
    }
    if options.linearize && options.object_streams {
        return Err(SyntaxError::InvalidOption(
            "linearized files are written without object streams",
        ));
    }
    // A new document has no original to append to.
    if options.mode == WriteMode::Incremental && !file.source().is_empty() {
        if options.ascii && !file.source().is_ascii() {
            return Err(SyntaxError::InvalidOption(
                "an update of a binary file cannot be plain ASCII",
            ));
        }
        append(file, options)
    } else {
        rewrite(file, options)
    }
}

/// Writes `file` to `path`, replacing what is there only once the new file is complete.
///
/// # Errors
///
/// Returns the errors of [`write()`], and [`SyntaxError::Io`] if the file system refuses. The old
/// file is then still in place.
pub fn save(
    file: &File,
    path: impl AsRef<Path>,
    options: &WriteOptions,
) -> Result<(), SyntaxError> {
    let bytes = write(file, options)?;
    Ok(replace_file(path.as_ref(), &bytes)?)
}

/// Puts `bytes` at `path` in one step: a crash leaves either the old file or the new one.
///
/// Symbolic links stay, and the file they lead to is replaced. Permissions stay as well.
///
/// # Errors
///
/// Returns an error if the folder cannot be written to, or if the existing file is read-only.
pub fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let is_link = fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink());
    let target = if is_link {
        fs::canonicalize(path)?
    } else {
        path.to_path_buf()
    };
    let permissions = match fs::metadata(&target) {
        Ok(found) if found.permissions().readonly() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the file is read-only",
            ));
        }
        Ok(found) => Some(found.permissions()),
        Err(_) => None,
    };
    let (temporary, mut output) = create_beside(&target)?;
    let written = (|| {
        output.write_all(bytes)?;
        if let Some(permissions) = permissions {
            output.set_permissions(permissions)?;
        }
        output.sync_all()?;
        // Windows does not rename open files.
        drop(output);
        fs::rename(&temporary, &target)
    })();
    if written.is_err() {
        // The first error says more than a failure to clean up after it.
        let _ = fs::remove_file(&temporary);
    } else if cfg!(unix) {
        // Makes the new name itself survive a power failure. The file is in place either way.
        let folder = temporary.parent().map(fs::File::open);
        let _ = folder.map(|folder| folder.and_then(|folder| folder.sync_all()));
    }
    written
}

/// Creates a new file in the folder of `target`, so that renaming it stays on one disk.
fn create_beside(target: &Path) -> io::Result<(PathBuf, fs::File)> {
    const MAX_ATTEMPTS: usize = 100;
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    if target.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path names no file",
        ));
    }
    let mut attempts = 0;
    loop {
        attempts += 1;
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        // Not made from the target's name, which may already be as long as names can be.
        let temporary = target.with_file_name(format!(".rupdf-{}-{count}.tmp", std::process::id()));
        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary);
        match created {
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists && attempts < MAX_ATTEMPTS => {}
            created => return Ok((temporary, created?)),
        }
    }
}

/// Turns objects into bytes, with their new numbers and encryption.
pub(crate) struct BodyWriter<'a> {
    pub(crate) file: &'a File,
    options: &'a WriteOptions,
    security: Option<&'a Security>,
    /// New references by old number. Objects that are not written are missing here.
    pub(crate) map: &'a HashMap<u32, ObjRef>,
    /// Output object numbers referenced by `/FontFile`, `/FontFile2`, or `/FontFile3`.
    font_stream_ids: HashSet<u32>,
    entropy: Entropy,
}

impl BodyWriter<'_> {
    /// Returns `id 0 obj` to `endobj`.
    pub(crate) fn body(&self, id: ObjRef, object: &Object) -> Result<Vec<u8>, SyntaxError> {
        check_cancel(self.file.cancel_token())?;
        let mut entropy = self.entropy.for_object(id.number);
        let Object::Stream(stream) = object else {
            let object = self.convert(object, &mut self.lock(id, &mut entropy), 0)?;
            return Ok(plain_body(id, &object, &self.style()));
        };
        let (dict, mut data) = self.stream(id, stream)?;
        if let Some(security) = self.security {
            let filters = stream_filters(&dict, self.file);
            data = security.encrypt_stream(id, &dict, &filters, self.file, data, &mut entropy)?;
        }
        let dict = self.convert_dict(&dict, &mut self.lock(id, &mut entropy), 0)?;
        Ok(stream_body(id, dict, &data, &self.style()))
    }

    pub(crate) fn style(&self) -> Style {
        Style {
            pretty: self.options.pretty,
            ascii: self.options.ascii,
        }
    }

    fn lock<'e>(&'e self, id: ObjRef, entropy: &'e mut Entropy) -> Option<StringLock<'e>> {
        self.security.map(|security| StringLock {
            security,
            id,
            entropy,
        })
    }

    /// Renumbers references and encrypts strings.
    fn convert(
        &self,
        object: &Object,
        lock: &mut Option<StringLock<'_>>,
        depth: usize,
    ) -> Result<Object, SyntaxError> {
        if depth > MAX_WRITE_DEPTH {
            return Ok(Object::Null);
        }
        Ok(match object {
            Object::Reference(id) => self
                .map
                .get(&id.number)
                .map_or(Object::Null, |id| Object::Reference(*id)),
            Object::String(string) => match lock {
                Some(lock) => {
                    let bytes =
                        lock.security
                            .encrypt_string(lock.id, string.as_bytes(), lock.entropy)?;
                    Object::String(string.with_bytes(bytes))
                }
                None => object.clone(),
            },
            Object::Array(items) => {
                let items: Vec<Object> = items
                    .iter()
                    .map(|item| self.convert(item, lock, depth + 1))
                    .collect::<Result<_, _>>()?;
                items.into()
            }
            Object::Dict(dict) => self.convert_dict(dict, lock, depth + 1)?.into(),
            // Only whole objects are streams.
            Object::Stream(_) => Object::Null,
            other => other.clone(),
        })
    }

    fn convert_dict(
        &self,
        dict: &Dict,
        lock: &mut Option<StringLock<'_>>,
        depth: usize,
    ) -> Result<Dict, SyntaxError> {
        let mut converted = dict
            .iter()
            .map(|(key, value)| Ok((key.clone(), self.convert(value, lock, depth)?)))
            .collect::<Result<Dict, SyntaxError>>()?;
        // A signature is written as it is, because it covers the rest of the file.
        if let Some(contents) = signature_contents(dict) {
            converted.set("Contents", contents.clone());
        }
        Ok(converted)
    }

    /// Returns a stream's dictionary and decrypted data, with the filters the options ask for.
    fn stream(&self, id: ObjRef, stream: &Stream) -> Result<(Dict, Vec<u8>), SyntaxError> {
        let mut data = self.file.try_stream_raw(stream)?;
        let mut filters = self.file.stream_filters(stream);
        let mut dict = stream.dict.clone();
        let stored = filters.clone();
        if !matches!(self.options.encryption, EncryptionChange::Keep) || self.security.is_none() {
            // The names of crypt filters mean nothing under another key.
            filters.retain(|filter| filter.name != "Crypt");
        }
        let start = usize::from(filters.first().is_some_and(|filter| filter.name == "Crypt"));
        let general = filters
            .iter()
            .skip(start)
            .take_while(|filter| GENERAL_FILTERS.iter().any(|name| filter.name == *name))
            .count();
        let holds_image = start + general < filters.len();
        let is_packed = filters
            .get(start)
            .is_some_and(|filter| filter.name == "FlateDecode" || filter.name == "BrotliDecode");
        let is_font = self.font_stream_ids.contains(&id.number)
            || dict
                .get("Subtype")
                .and_then(Object::as_name)
                .is_some_and(|n| {
                    matches!(n.as_bytes(), b"Type1C" | b"CIDFontType0C" | b"OpenType")
                })
            || dict.contains_key("Length1")
            || dict.contains_key("Length2")
            || dict.contains_key("Length3");
        let is_image = dict
            .get("Subtype")
            .and_then(Object::as_name)
            .is_some_and(|n| *n == "Image");
        let (effective_mode, force_compress) = if dict.is_type("ObjStm") {
            (StreamMode::Keep, false)
        } else if is_font {
            match self.options.compress_fonts {
                Some(true) => (StreamMode::Compress, true),
                Some(false) => (StreamMode::Decompress, false),
                None => (self.options.streams, false),
            }
        } else if is_image {
            match (self.options.compress_images, holds_image) {
                (Some(true), false) => (StreamMode::Compress, true),
                (Some(true), true) => (StreamMode::Keep, false),
                (Some(false), _) => (StreamMode::Decompress, false),
                (None, _) => (self.options.streams, false),
            }
        } else {
            (self.options.streams, false)
        };
        let wants_change = match effective_mode {
            StreamMode::Keep => false,
            // Search tools read XMP metadata without knowing PDF, so it stays plain.
            StreamMode::Compress => {
                !is_packed && !dict.is_type("Metadata") && (general > 0 || !holds_image)
            }
            StreamMode::Decompress => general > 0,
        };
        let prefix = start..start + general;
        let decoded = wants_change
            .then(|| self.decode(&dict, &filters[prefix.clone()], &data))
            .flatten();
        if let Some(decoded) = decoded {
            let (new_filters, new_data) = if effective_mode == StreamMode::Compress && !holds_image
            {
                let (filter, packed) = self.compress(&decoded);
                (vec![filter], packed)
            } else {
                (Vec::new(), decoded)
            };
            if effective_mode == StreamMode::Decompress
                || force_compress
                || new_data.len() < data.len()
            {
                filters.splice(prefix, new_filters);
                data = new_data;
            }
        }
        if self.options.ascii && !is_ascii_text(&data) {
            data = encode_ascii85(&data);
            filters.insert(start, StreamFilter::new("ASCII85Decode"));
        }
        if filters != stored {
            dict = with_filters(dict, &filters);
        }
        Ok((dict, data))
    }

    /// Undoes `filters`, or returns `None` if the data is damaged and should stay as it is.
    fn decode(&self, dict: &Dict, filters: &[StreamFilter], data: &[u8]) -> Option<Vec<u8>> {
        let mut dict = with_filters(dict.clone(), filters);
        dict.remove("Length");
        let decoded = self.file.stream_bytes(&Stream::new(dict, data));
        decoded.error.is_none().then_some(decoded.data)
    }

    fn compress(&self, data: &[u8]) -> (StreamFilter, Vec<u8>) {
        match self.options.compression {
            Compression::Flate(level) => {
                (StreamFilter::new("FlateDecode"), encode_flate(data, level))
            }
            Compression::Brotli(quality) => (
                StreamFilter::new("BrotliDecode"),
                encode_brotli(data, quality),
            ),
        }
    }

    /// Adds filters to data that this module made itself.
    pub(crate) fn pack(&self, dict: Dict, mut data: Vec<u8>) -> (Dict, Vec<u8>) {
        let mut filters = Vec::new();
        if self.options.streams != StreamMode::Decompress {
            let (filter, packed) = self.compress(&data);
            filters.push(filter);
            data = packed;
        }
        if self.options.ascii && !is_ascii_text(&data) {
            data = encode_ascii85(&data);
            filters.insert(0, StreamFilter::new("ASCII85Decode"));
        }
        (with_filters(dict, &filters), data)
    }

    /// Packs up to [`OBJECTS_PER_STREAM`] objects into an object stream (ISO 32000-2, 7.5.7).
    fn object_stream(
        &self,
        id: ObjRef,
        objects: &[(ObjRef, &Object)],
    ) -> Result<Vec<u8>, SyntaxError> {
        let mut index = String::new();
        let mut data = Vec::new();
        for (id, object) in objects {
            index += &format!("{} {} ", id.number, data.len());
            // The stream is encrypted as a whole.
            let object = self.convert(object, &mut None, 0)?;
            write_object(&mut data, &object, &self.style());
            data.push(b'\n');
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("ObjStm"));
        dict.set("N", int(objects.len()));
        dict.set("First", int(index.len()));
        let mut content = index.into_bytes();
        content.append(&mut data);
        let (dict, data) = self.pack(dict, content);
        self.body(id, &Stream::new(dict, data).into())
    }
}

/// What it takes to encrypt the strings of one object.
struct StringLock<'a> {
    security: &'a Security,
    id: ObjRef,
    entropy: &'a mut Entropy,
}

fn is_ascii_text(data: &[u8]) -> bool {
    data.iter()
        .all(|byte| matches!(byte, b' '..=b'~' | b'\n' | b'\r' | b'\t'))
}

/// Writes an object as it is.
pub(crate) fn plain_body(id: ObjRef, object: &Object, style: &Style) -> Vec<u8> {
    let mut out = format!("{} {} obj\n", id.number, id.generation).into_bytes();
    write_object(&mut out, object, style);
    out.extend_from_slice(b"\nendobj\n");
    out
}

/// Writes a stream as it is, with its length.
fn stream_body(id: ObjRef, mut dict: Dict, data: &[u8], style: &Style) -> Vec<u8> {
    dict.set("Length", int(data.len()));
    let mut out = format!("{} {} obj\n", id.number, id.generation).into_bytes();
    write_dict(&mut out, &dict, style);
    out.extend_from_slice(b"\nstream\n");
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream\nendobj\n");
    out
}

/// Writes a complete file.
fn rewrite(file: &File, options: &WriteOptions) -> Result<Vec<u8>, SyntaxError> {
    let flattened;
    let file = if options.linearize {
        flattened = linearize::flatten_pages(file)?;
        &flattened
    } else {
        file
    };
    let mut entropy = entropy_for(file, options);
    let id = file_id(file, options, &mut entropy)?;
    let security = match &options.encryption {
        EncryptionChange::Keep => file.security().cloned(),
        EncryptionChange::Remove => None,
        EncryptionChange::Set(settings) => {
            let first = id.as_ref().map_or(&[] as &[u8], |[first, _]| first);
            Some(Arc::new(Security::create(settings, first, &mut entropy)?))
        }
    };

    let mut objects = load_objects(file)?;
    let mut trailer = file.trailer().clone();
    trailer.remove("Encrypt");
    trailer.remove("ID");
    if options.garbage >= Garbage::Unused {
        let used = reachable(&trailer, &objects);
        objects.retain(|number, _| used.contains(number));
    }
    let aliases = if options.garbage >= Garbage::MergeDuplicates {
        merge_duplicates(file, &mut objects, options.garbage)?
    } else {
        HashMap::new()
    };

    let mut map: HashMap<u32, ObjRef> = HashMap::with_capacity(objects.len() + aliases.len());
    let mut next = 1;
    let arrangement = if options.linearize {
        let arrangement = linearize::arrange(file, &objects, &aliases)?;
        next = arrangement.number(security.is_some(), &mut map);
        Some(arrangement)
    } else {
        for &number in objects.keys() {
            let id = if options.garbage >= Garbage::Compact {
                ObjRef::new(next, 0)
            } else {
                file.id_of(number)
            };
            next = id.number.saturating_add(1);
            map.insert(number, id);
        }
        None
    };
    for (alias, original) in &aliases {
        if let Some(id) = map.get(original).copied() {
            map.insert(*alias, id);
        }
    }

    let font_stream_ids = collect_font_stream_ids(objects.values(), &map);
    let writer = BodyWriter {
        file,
        options,
        security: security.as_deref(),
        map: &map,
        font_stream_ids,
        entropy,
    };
    let mut trailer = writer.convert_dict(&trailer, &mut None, 0)?;
    if let Some([first, second]) = &id {
        let parts = [first, second].map(|part| Object::from(PdfString::new_hex(part)));
        trailer.set("ID", parts.to_vec());
    }
    let mut out = header(file, options, security.as_deref());
    if let Some(arrangement) = arrangement {
        let encryption = security.as_deref().map(Security::dict);
        return arrangement.lay_out(&writer, &objects, trailer, encryption, out);
    }

    let mut entries: BTreeMap<u32, Entry> = BTreeMap::new();
    let numbered: Vec<(ObjRef, &Object)> = objects
        .iter()
        .filter_map(|(number, object)| Some((*map.get(number)?, object)))
        .collect();
    let (packed, plain): (Vec<_>, Vec<_>) = numbered
        .into_iter()
        .partition(|(id, object)| options.object_streams && fits_in_object_stream(*id, object));
    let bodies: Vec<Vec<u8>> = plain
        .par_iter()
        .map(|(id, object)| writer.body(*id, object))
        .collect::<Result<_, _>>()?;
    for ((id, _), body) in plain.iter().zip(&bodies) {
        entries.insert(id.number, entry_at(id.generation, out.len()));
        out.extend_from_slice(body);
    }
    drop(bodies);
    let chunks: Vec<(u32, &[(ObjRef, &Object)])> =
        (next..).zip(packed.chunks(OBJECTS_PER_STREAM)).collect();
    let containers: Vec<Vec<u8>> = chunks
        .par_iter()
        .map(|(number, chunk)| writer.object_stream(ObjRef::new(*number, 0), chunk))
        .collect::<Result<_, _>>()?;
    for ((container, chunk), body) in chunks.iter().zip(&containers) {
        for (index, (id, _)) in (0..).zip(*chunk) {
            let location = Location::Compressed {
                container: *container,
                index,
            };
            let entry = Entry {
                generation: 0,
                location,
            };
            entries.insert(id.number, entry);
        }
        entries.insert(*container, entry_at(0, out.len()));
        out.extend_from_slice(body);
        next = container + 1;
    }
    if let Some(security) = &security {
        let id = ObjRef::new(next, 0);
        entries.insert(next, entry_at(0, out.len()));
        out.extend(plain_body(
            id,
            &security.dict().clone().into(),
            &writer.style(),
        ));
        trailer.set("Encrypt", id);
    }
    let section = Section {
        entries,
        trailer,
        kind: if options.object_streams {
            XrefKind::Stream
        } else {
            XrefKind::Table
        },
        bias: 0,
        is_complete: true,
        least_size: 0,
    };
    section.write(&writer, &mut out)?;
    Ok(out)
}

/// Appends the changes to the original bytes (ISO 32000-2, 7.5.6).
fn append(file: &File, options: &WriteOptions) -> Result<Vec<u8>, SyntaxError> {
    if !matches!(options.encryption, EncryptionChange::Keep) {
        return Err(SyntaxError::InvalidOption(
            "an update cannot change the encryption",
        ));
    }
    if options.linearize || options.garbage > Garbage::None || options.object_streams {
        return Err(SyntaxError::InvalidOption(
            "an update cannot rearrange the original file",
        ));
    }
    if !file.is_changed() {
        return Ok(file.source().to_vec());
    }
    let encrypt_number = file.encrypt_number();
    if encrypt_number.is_some_and(|number| file.changed(number).is_some()) {
        return Err(SyntaxError::InvalidOption(
            "an update cannot replace the encryption dictionary; rewrite the file",
        ));
    }
    let updated;
    let mut file = file;
    let brotli = PdfVersion::new(2, 0);
    if uses_brotli(options) && file.version() < brotli {
        // The header stays, so the catalog states the version.
        let mut edit = Edit::new(file);
        edit.update_root(|root| root.set("Version", Object::name(brotli.to_string())));
        updated = edit.commit();
        file = &updated;
    }

    let map: HashMap<u32, ObjRef> = file
        .object_ids()
        .into_iter()
        .map(|id| (id.number, id))
        .collect();
    let all_objs: Vec<Object> = if options.compress_fonts.is_some() {
        file.object_ids()
            .into_iter()
            .map(|oid| file.object(oid))
            .collect()
    } else {
        Vec::new()
    };
    let font_stream_ids = collect_font_stream_ids(&all_objs, &map);
    let mut entropy = entropy_for(file, options);
    let id = file_id(file, options, &mut entropy)?;
    let writer = BodyWriter {
        file,
        options,
        security: file.security().map(Arc::as_ref),
        map: &map,
        font_stream_ids,
        entropy,
    };
    let mut trailer = writer.convert_dict(file.trailer(), &mut None, 0)?;
    if let Some([first, second]) = &id {
        let parts = [first, second].map(|part| Object::from(PdfString::new_hex(part)));
        trailer.set("ID", parts.to_vec());
    }

    let changes: Vec<_> = file.changes().collect();
    let bodies: Vec<Option<Vec<u8>>> = changes
        .par_iter()
        .map(|(number, change)| {
            let id = ObjRef::new(*number, change.generation);
            let body = change.object.as_ref();
            body.map(|object| writer.body(id, object)).transpose()
        })
        .collect::<Result<_, _>>()?;
    let mut out = file.source().to_vec();
    if out.last() != Some(&b'\n') {
        out.push(b'\n');
    }
    let mut entries: BTreeMap<u32, Entry> = BTreeMap::new();
    for ((number, change), body) in changes.iter().zip(&bodies) {
        let entry = match body {
            Some(_) => entry_at(change.generation, out.len()),
            None => Entry {
                generation: change.generation.saturating_add(1),
                location: Location::Free,
            },
        };
        entries.insert(*number, entry);
        out.extend_from_slice(body.as_deref().unwrap_or_default());
    }

    let (mut kind, start, bias) = file.xref_position();
    let stored = file.stored_entries();
    let least_size = stored.last().map_or(0, |(number, _)| number + 1);
    let is_complete = file.was_repaired();
    if is_complete {
        // The old table is wrong, so the new one stands alone.
        for (number, entry) in stored {
            entries.entry(number).or_insert(entry);
        }
        let is_packed = |entry: &Entry| matches!(entry.location, Location::Compressed { .. });
        if entries.values().any(is_packed) {
            kind = XrefKind::Stream;
        }
    } else {
        trailer.set("Prev", int(start));
    }
    let section = Section {
        entries,
        trailer,
        kind,
        bias,
        is_complete,
        least_size,
    };
    section.write(&writer, &mut out)?;
    Ok(out)
}

fn entry_at(generation: u16, offset: usize) -> Entry {
    Entry {
        generation,
        location: Location::Offset(offset),
    }
}

fn uses_brotli(options: &WriteOptions) -> bool {
    matches!(options.compression, Compression::Brotli(_))
        && (options.streams == StreamMode::Compress || options.object_streams)
}

/// Returns `%PDF-` with the version the output needs, and a line that marks it as binary.
fn header(file: &File, options: &WriteOptions, security: Option<&Security>) -> Vec<u8> {
    let mut version = file.version();
    if options.object_streams {
        version = version.max(PdfVersion::new(1, 5));
    }
    if uses_brotli(options) {
        version = version.max(PdfVersion::new(2, 0));
    }
    if let Some(security) = security {
        let (major, minor) = security.needed_version();
        version = version.max(PdfVersion::new(major, minor));
    }
    let mut out = format!("%PDF-{version}\n").into_bytes();
    if !options.ascii {
        out.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");
    }
    out
}

/// Returns the source of random bytes, which in deterministic mode follows from the input.
fn entropy_for(file: &File, options: &WriteOptions) -> Entropy {
    if !options.deterministic {
        return Entropy::System;
    }
    let style = Style::compact();
    let mut input = sha256(file.source()).to_vec();
    write_dict(&mut input, file.trailer(), &style);
    for (number, change) in file.changes() {
        let object = change.object.as_ref().unwrap_or(&Object::Null);
        input.extend(plain_body(
            ObjRef::new(number, change.generation),
            object,
            &style,
        ));
        if let Object::Stream(stream) = object {
            input.extend_from_slice(&sha256(stream.data.stored()));
        }
    }
    // Other options give other bytes, which must not meet the same initialization vectors.
    input.extend(format!("{options:?}").bytes());
    if let EncryptionChange::Set(settings) = &options.encryption {
        input.extend(settings.user_password.bytes().chain([0]));
        input.extend(settings.owner_password.bytes());
    }
    Entropy::seeded(sha256(&input))
}

/// Returns both parts of the identifier to write, if the file gets one.
fn file_id(
    file: &File,
    options: &WriteOptions,
    entropy: &mut Entropy,
) -> Result<Option<[Vec<u8>; 2]>, SyntaxError> {
    let stored = file.get(file.trailer(), "ID");
    let part = |at: usize| {
        let part = file.resolve(stored.as_array()?.get(at)?);
        part.as_string().map(|part| part.as_bytes().to_vec())
    };
    let (first, second) = (part(0), part(1));
    let keeps_encryption = matches!(options.encryption, EncryptionChange::Keep);
    let is_key_part = keeps_encryption && file.security().is_some_and(|found| found.uses_file_id());
    let mut new = vec![0; 16];
    entropy.fill(&mut new)?;
    Ok(match (options.id, first) {
        (IdPolicy::Regenerate, _) if is_key_part => {
            return Err(SyntaxError::InvalidOption(
                "the encryption depends on the file identifier",
            ));
        }
        (IdPolicy::Keep, Some(first)) => {
            let second = second.unwrap_or_else(|| first.clone());
            Some([first, second])
        }
        (IdPolicy::Update, Some(first)) => Some([first, new]),
        // The key was made without an identifier, which reads the same as an empty one.
        (IdPolicy::Keep | IdPolicy::Update, None) if is_key_part => Some([Vec::new(), new]),
        (IdPolicy::Keep, None) if !matches!(options.encryption, EncryptionChange::Set(_)) => None,
        _ => Some([new.clone(), new]),
    })
}

/// Reads every object that goes into a new file.
fn load_objects(file: &File) -> Result<BTreeMap<u32, Object>, SyntaxError> {
    // The parts that describe the old file's layout are written anew.
    let hints = file.linearization().map(|found| found.hints.start);
    let old_hints = hints.and_then(|start| {
        let stored = file.stored_entries();
        let found = stored
            .iter()
            .find(|(_, entry)| entry.location == Location::Offset(start));
        found.map(|(number, _)| *number)
    });
    let objects: BTreeMap<u32, Object> = file
        .object_ids()
        .into_par_iter()
        .filter(|id| {
            let is_layout =
                Some(id.number) == old_hints || Some(id.number) == file.encrypt_number();
            id.number > 0 && (!is_layout || file.changed(id.number).is_some())
        })
        .map(|id| {
            check_cancel(file.cancel_token())?;
            let object = match file.try_object(id)? {
                Object::Null => return Ok(None),
                Object::Dict(dict) if dict.contains_key("Linearized") => return Ok(None),
                Object::Stream(stream)
                    if stream.dict.is_type("XRef") || stream.dict.is_type("ObjStm") =>
                {
                    return Ok(None);
                }
                Object::Stream(mut stream) if stream.dict.contains_key("Length") => {
                    // It is written directly, so an object that holds it becomes unused.
                    Arc::make_mut(&mut stream).dict.remove("Length");
                    Object::Stream(stream)
                }
                object => object,
            };
            Ok(Some((id.number, object)))
        })
        .filter_map(Result::transpose)
        .collect::<Result<_, SyntaxError>>()?;
    match objects.last_key_value() {
        Some((number, _)) if *number > MAX_OBJECT_NUMBER => {
            Err(SyntaxError::LimitExceeded("too many objects"))
        }
        _ => Ok(objects),
    }
}

/// Collects mapped output object numbers referenced by `/FontFile`, `/FontFile2`, or `/FontFile3`.
fn collect_font_stream_ids<'a>(
    objects: impl IntoIterator<Item = &'a Object>,
    map: &HashMap<u32, ObjRef>,
) -> HashSet<u32> {
    let mut ids = HashSet::new();
    let mut stack: Vec<&Object> = objects.into_iter().collect();
    while let Some(object) = stack.pop() {
        match object {
            Object::Array(items) => stack.extend(items.iter()),
            Object::Dict(dict) => {
                for key in ["FontFile", "FontFile2", "FontFile3"] {
                    if let Some(r) = dict.get(key).and_then(Object::as_reference)
                        && let Some(mapped) = map.get(&r.number)
                    {
                        ids.insert(mapped.number);
                    }
                }
                stack.extend(dict.iter().map(|(_, v)| v));
            }
            Object::Stream(stream) => {
                for key in ["FontFile", "FontFile2", "FontFile3"] {
                    if let Some(r) = stream.dict.get(key).and_then(Object::as_reference)
                        && let Some(mapped) = map.get(&r.number)
                    {
                        ids.insert(mapped.number);
                    }
                }
                stack.extend(stream.dict.iter().map(|(_, v)| v));
            }
            _ => {}
        }
    }
    ids
}

/// Calls `visit` with every reference inside `object`, not looking under the keys in `skip`.
pub(crate) fn for_each_reference(object: &Object, skip: &[&str], visit: &mut dyn FnMut(u32)) {
    let mut stack = vec![object];
    while let Some(object) = stack.pop() {
        match object {
            Object::Reference(id) => visit(id.number),
            // Reversed, so that references are visited in the order written.
            Object::Array(items) => stack.extend(items.iter().rev()),
            Object::Dict(_) | Object::Stream(_) => {
                let entries = object.as_dict().into_iter().flat_map(Dict::iter);
                let wanted = entries.filter(|(key, _)| !skip.iter().any(|skipped| *key == skipped));
                let mut values: Vec<&Object> = wanted.map(|(_, value)| value).collect();
                values.reverse();
                stack.extend(values);
            }
            _ => {}
        }
    }
}

/// Finds the objects that the trailer leads to.
fn reachable(trailer: &Dict, objects: &BTreeMap<u32, Object>) -> HashSet<u32> {
    let mut found = HashSet::new();
    let mut waiting = Vec::new();
    for (_, value) in trailer.iter() {
        for_each_reference(value, &[], &mut |number| waiting.push(number));
    }
    while let Some(number) = waiting.pop() {
        if let Some(object) = objects.get(&number)
            && found.insert(number)
        {
            for_each_reference(object, &[], &mut |number| waiting.push(number));
        }
    }
    found
}

/// Removes objects that equal another one, and returns which one stands in for each.
fn merge_duplicates(
    file: &File,
    objects: &mut BTreeMap<u32, Object>,
    level: Garbage,
) -> Result<HashMap<u32, u32>, SyntaxError> {
    let mut candidates: Vec<(u32, [u8; 32])> = objects
        .par_iter()
        .filter(|(_, object)| can_be_shared(object, level))
        .map(|(number, object)| {
            check_cancel(file.cancel_token())?;
            let data = match object {
                Object::Stream(stream) => sha256(&file.try_stream_raw(stream)?),
                _ => [0; 32],
            };
            Ok((*number, data))
        })
        .collect::<Result<_, SyntaxError>>()?;
    candidates.sort_unstable();

    let mut aliases: HashMap<u32, u32> = HashMap::new();
    for _ in 0..MAX_MERGE_PASSES {
        check_cancel(file.cancel_token())?;
        // Once two objects are merged, the objects that refer to them may be equal too.
        let digests: Vec<(u32, [u8; 32])> = candidates
            .par_iter()
            .filter_map(|(number, data)| {
                let is_stream = matches!(objects.get(number)?, Object::Stream(_));
                let mut text = vec![u8::from(is_stream)];
                text.extend_from_slice(data);
                let object = redirect(objects.get(number)?, &aliases, 0);
                write_object(&mut text, &object, &Style::compact());
                Some((*number, sha256(&text)))
            })
            .collect();
        let mut originals: HashMap<[u8; 32], u32> = HashMap::with_capacity(digests.len());
        let mut found: HashMap<u32, u32> = HashMap::new();
        for (number, digest) in digests {
            let original = *originals.entry(digest).or_insert(number);
            if original != number {
                found.insert(number, original);
            }
        }
        if found.is_empty() {
            break;
        }
        candidates.retain(|(number, _)| !found.contains_key(number));
        objects.retain(|number, _| !found.contains_key(number));
        for original in aliases.values_mut() {
            if let Some(newer) = found.get(original) {
                *original = *newer;
            }
        }
        aliases.extend(found);
    }
    Ok(aliases)
}

/// Returns whether an object means the same wherever it is used.
fn can_be_shared(object: &Object, level: Garbage) -> bool {
    /// Objects that count as themselves, not as what they contain.
    const TYPES: [&str; 8] = [
        "Page",
        "Pages",
        "Catalog",
        "OCG",
        "StructElem",
        "StructTreeRoot",
        "Annot",
        "Sig",
    ];
    /// Entries that place an object at one spot of a tree or a chain.
    const KEYS: [&str; 8] = [
        "Parent",
        "P",
        "Prev",
        "Next",
        "First",
        "Kids",
        "FT",
        "ByteRange",
    ];
    if matches!(object, Object::Stream(_)) && level < Garbage::MergeStreams {
        return false;
    }
    object.as_dict().is_none_or(|dict| {
        !TYPES.iter().any(|kind| dict.is_type(kind))
            && !KEYS.iter().any(|key| dict.contains_key(key))
            && !(dict.contains_key("Subtype") && dict.contains_key("Rect"))
    })
}

/// Replaces references to merged objects.
fn redirect(object: &Object, aliases: &HashMap<u32, u32>, depth: usize) -> Object {
    if depth > MAX_WRITE_DEPTH {
        return Object::Null;
    }
    let redirect_dict = |dict: &Dict| -> Dict {
        dict.iter()
            .map(|(key, value)| (key.clone(), redirect(value, aliases, depth + 1)))
            .collect()
    };
    match object {
        Object::Reference(id) => match aliases.get(&id.number) {
            Some(original) => ObjRef::new(*original, 0).into(),
            // The generation does not matter to readers, so it must not hide a match.
            None => ObjRef::new(id.number, 0).into(),
        },
        Object::Array(items) => {
            let items: Vec<Object> = items
                .iter()
                .map(|item| redirect(item, aliases, depth + 1))
                .collect();
            items.into()
        }
        Object::Dict(dict) => redirect_dict(dict).into(),
        Object::Stream(stream) => redirect_dict(&stream.dict).into(),
        other => other.clone(),
    }
}

fn fits_in_object_stream(id: ObjRef, object: &Object) -> bool {
    // A signature is found by its offset in the file.
    id.generation == 0
        && !matches!(object, Object::Stream(_))
        && object
            .as_dict()
            .is_none_or(|dict| signature_contents(dict).is_none())
}

/// A cross-reference section with its trailer.
struct Section {
    entries: BTreeMap<u32, Entry>,
    trailer: Dict,
    kind: XrefKind,
    /// What readers add to the offsets written.
    bias: usize,
    /// Whether no older section exists.
    is_complete: bool,
    /// The smallest `/Size` to state.
    least_size: u32,
}

impl Section {
    fn write(mut self, writer: &BodyWriter<'_>, out: &mut Vec<u8>) -> Result<(), SyntaxError> {
        let start = out.len();
        let mut next = self
            .entries
            .last_key_value()
            .map_or(1, |(last, _)| last + 1);
        next = next.max(self.least_size);
        let stream_id = ObjRef::new(next, 0);
        if self.kind == XrefKind::Stream {
            self.entries.insert(next, entry_at(0, start));
            next += 1;
        }
        if next > MAX_OBJECT_NUMBER + 1 {
            return Err(SyntaxError::LimitExceeded("too many objects"));
        }
        if self.is_complete {
            self.fill_gaps(next);
        }
        self.trailer.set("Size", next);
        let fields = self.fields();
        match self.kind {
            XrefKind::Table => {
                out.extend_from_slice(b"xref\n");
                for run in runs(&fields) {
                    let first = run.first().map_or(0, |field| field.number);
                    out.extend(format!("{first} {}\n", run.len()).bytes());
                    for field in run {
                        out.extend(table_line(field.value, field.extra, field.kind != 0)?);
                    }
                }
                out.extend_from_slice(b"trailer\n");
                write_dict(out, &self.trailer, &writer.style());
                out.push(b'\n');
            }
            XrefKind::Stream => {
                let greatest = fields.iter().map(|field| field.value).max().unwrap_or(0);
                let width = (64 - greatest.leading_zeros()).div_ceil(8).max(1) as usize;
                let mut data = Vec::with_capacity(fields.len() * (width + 3));
                let mut index: Vec<Object> = Vec::new();
                for run in runs(&fields) {
                    index.push(run.first().map_or(0, |field| field.number).into());
                    index.push(int(run.len()));
                    for field in run {
                        data.push(field.kind);
                        data.extend_from_slice(&field.value.to_be_bytes()[8 - width..]);
                        data.extend_from_slice(&field.extra.to_be_bytes());
                    }
                }
                let mut dict = self.trailer;
                dict.set("Type", Object::name("XRef"));
                dict.set("W", vec![int(1), int(width), int(2)]);
                dict.set("Index", index);
                let (dict, data) = writer.pack(dict, data);
                out.extend(stream_body(stream_id, dict, &data, &writer.style()));
            }
        }
        let stated = start.saturating_sub(self.bias);
        out.extend(format!("startxref\n{stated}\n%%EOF\n").bytes());
        Ok(())
    }

    /// Lists unused numbers as free, because the first section of a file has no gaps.
    fn fill_gaps(&mut self, size: u32) {
        // Except when a few objects have huge numbers. Readers accept the gaps.
        if size as usize <= self.entries.len() * 4 + 10_000 {
            for number in 0..size {
                self.entries.entry(number).or_insert(Entry {
                    generation: 0,
                    location: Location::Free,
                });
            }
        }
    }

    /// Lists what to write for each object, by rising number.
    fn fields(&mut self) -> Vec<Field> {
        let is_free = |entry: &Entry| entry.location == Location::Free;
        if self.is_complete || self.entries.values().any(is_free) {
            // Object 0 heads the list of free objects.
            let head = Entry {
                generation: u16::MAX,
                location: Location::Free,
            };
            self.entries.insert(0, head);
        }
        let free: Vec<u32> = self
            .entries
            .iter()
            .filter(|(_, entry)| is_free(entry))
            .map(|(number, _)| *number)
            .collect();
        let mut next_free = free.into_iter().skip(1);
        let bias = self.bias;
        self.entries
            .iter()
            .map(|(number, entry)| {
                let (kind, value, extra) = match entry.location {
                    // Each free entry names the next one, and the last one names 0.
                    Location::Free => (
                        0,
                        u64::from(next_free.next().unwrap_or(0)),
                        entry.generation,
                    ),
                    Location::Offset(offset) => {
                        (1, offset.saturating_sub(bias) as u64, entry.generation)
                    }
                    Location::Compressed { container, index } => (
                        2,
                        u64::from(container),
                        // Readers use the number inside the stream when the index is wrong.
                        u16::try_from(index).unwrap_or(u16::MAX),
                    ),
                };
                Field {
                    number: *number,
                    kind,
                    value,
                    extra,
                }
            })
            .collect()
    }
}

/// One line of a cross-reference section, as in the streams of ISO 32000-2, table 18.
struct Field {
    number: u32,
    kind: u8,
    value: u64,
    extra: u16,
}

/// Splits `fields` where the numbers skip.
fn runs(fields: &[Field]) -> impl Iterator<Item = &[Field]> {
    fields.chunk_by(|a, b| a.number + 1 == b.number)
}

/// Returns one line of a cross-reference table, always 20 bytes long.
pub(crate) fn table_line(
    value: u64,
    generation: u16,
    is_in_use: bool,
) -> Result<Vec<u8>, SyntaxError> {
    if value > 9_999_999_999 {
        return Err(SyntaxError::LimitExceeded(
            "cross-reference tables end at 10 GB; use object streams",
        ));
    }
    let kind = if is_in_use { 'n' } else { 'f' };
    Ok(format!("{value:010} {generation:05} {kind} \n").into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::OpenOptions;

    const TEXT: &[u8] = b"0 0 m 100 100 l S 0 0 m 100 100 l S 0 0 m 100 100 l S";

    /// One page whose contents are `TEXT`, and an information dictionary.
    fn document() -> (File, ObjRef) {
        let mut edit = Edit::new(&File::empty());
        let contents = edit.add(Stream::new(Dict::new(), TEXT));
        let mut page = Dict::new();
        page.set("Contents", contents);
        edit.insert_page(0, page).expect("inserts");
        let mut info = Dict::new();
        info.set("Title", PdfString::from_text("T\u{ef}tle (1)"));
        let info = edit.add(info);
        edit.set_trailer_entry("Info", Some(info.into()));
        (edit.commit(), contents)
    }

    fn open(bytes: &[u8]) -> File {
        let file = File::open(Arc::from(bytes), &OpenOptions::default()).expect("opens");
        assert!(!file.was_repaired());
        file
    }

    fn contents(file: &File) -> Vec<u8> {
        let page = file.page(0).expect("page 1");
        let contents = file.get(page.dict(), "Contents");
        file.stream_bytes(contents.as_stream().expect("a stream"))
            .data
    }

    fn title(file: &File) -> Option<String> {
        let info = file.get(file.trailer(), "Info");
        Some(info.as_dict()?.get("Title")?.as_string()?.to_text())
    }

    #[test]
    fn every_option_gives_a_file_that_reads_the_same() {
        let (file, _) = document();
        let base = WriteOptions::default();
        let all = [
            base.clone(),
            WriteOptions {
                object_streams: true,
                streams: StreamMode::Compress,
                ..base.clone()
            },
            WriteOptions {
                object_streams: true,
                ascii: true,
                ..base.clone()
            },
            WriteOptions {
                pretty: true,
                ascii: true,
                streams: StreamMode::Compress,
                ..base.clone()
            },
            WriteOptions {
                compression: Compression::Brotli(5),
                streams: StreamMode::Compress,
                garbage: Garbage::MergeStreams,
                ..base.clone()
            },
            WriteOptions {
                linearize: true,
                ..base
            },
        ];
        for options in &all {
            let bytes = write(&file, options).expect("writes");
            assert!(!options.ascii || bytes.is_ascii(), "{options:?}");
            let read = open(&bytes);
            assert_eq!(read.page_count(), 1, "{options:?}");
            assert_eq!(contents(&read), TEXT, "{options:?}");
            assert_eq!(title(&read).as_deref(), Some("T\u{ef}tle (1)"));
        }
    }

    #[test]
    fn decompressing_undoes_compressing() {
        let (file, id) = document();
        let packed = WriteOptions {
            streams: StreamMode::Compress,
            ..WriteOptions::default()
        };
        let packed = open(&write(&file, &packed).expect("writes"));
        let stream = packed.object(id);
        let stream = stream.as_stream().expect("a stream");
        assert!(stream.dict.contains_key("Filter") && stream.data.len() < TEXT.len());
        let plain = WriteOptions {
            streams: StreamMode::Decompress,
            ..WriteOptions::default()
        };
        let plain = open(&write(&packed, &plain).expect("writes"));
        let stream = plain.object(id);
        let stream = stream.as_stream().expect("a stream");
        assert!(!stream.dict.contains_key("Filter"));
        assert_eq!(stream.data.stored(), TEXT);
    }

    #[test]
    fn garbage_levels() {
        let (file, _) = document();
        let mut edit = Edit::new(&file);
        edit.add(7);
        let copy = |edit: &mut Edit| {
            let inner = edit.add(Object::name("Same"));
            let stream = edit.add(Stream::new(Dict::new(), &b"same"[..]));
            edit.add(vec![Object::from(inner), stream.into()])
        };
        let pair = [copy(&mut edit), copy(&mut edit)].map(Object::from);
        edit.update_root(|root| root.set("Pair", pair.to_vec()));
        let file = edit.commit();
        let count = |garbage| {
            let options = WriteOptions {
                garbage,
                ..WriteOptions::default()
            };
            let read = open(&write(&file, &options).expect("writes"));
            let pair = read.get(&read.root(), "Pair");
            let pair = pair.as_array().expect("an array").to_vec();
            let ids = read.object_ids();
            let last = ids.last().map_or(0, |id| id.number);
            (ids.len(), last, pair[0] == pair[1])
        };
        let all = file.object_ids().len();
        assert_eq!(count(Garbage::None), (all, all as u32, false));
        // The dropped object leaves a gap.
        assert_eq!(count(Garbage::Unused), (all - 1, all as u32, false));
        assert_eq!(count(Garbage::Compact), (all - 1, all as u32 - 1, false));
        assert_eq!(
            count(Garbage::MergeDuplicates),
            (all - 2, all as u32 - 2, false)
        );
        assert_eq!(
            count(Garbage::MergeStreams),
            (all - 4, all as u32 - 4, true)
        );
    }

    #[test]
    fn updates_keep_the_original_bytes() {
        for object_streams in [false, true] {
            let options = WriteOptions {
                object_streams,
                ..WriteOptions::default()
            };
            let original = write(&document().0, &options).expect("writes");
            let file = open(&original);
            let update = WriteOptions {
                mode: WriteMode::Incremental,
                ..WriteOptions::default()
            };
            assert_eq!(write(&file, &update).expect("writes"), original);

            let mut edit = Edit::new(&file);
            let info = file.trailer().get("Info").and_then(Object::as_reference);
            edit.delete(info.expect("a reference"));
            let added = edit.add(42);
            let written = write(&edit.commit(), &update).expect("writes");
            assert!(written.starts_with(&original));
            let read = open(&written);
            assert_eq!(read.object(added), Object::Int(42));
            assert_eq!(title(&read), None);
            assert_eq!(contents(&read), TEXT);
            let id = |file: &File, at: usize| {
                let id = file.get(file.trailer(), "ID");
                id.as_array().and_then(|parts| parts.get(at).cloned())
            };
            assert_eq!(id(&read, 0), id(&file, 0));
            assert_ne!(id(&read, 1), id(&file, 1));
        }
    }

    #[test]
    fn an_update_of_a_damaged_file_replaces_its_table() {
        let mut original = write(&document().0, &WriteOptions::default()).expect("writes");
        let at = original.windows(9).rposition(|word| word == b"startxref");
        original.truncate(at.expect("a trailer"));
        let file = File::open(Arc::from(&original[..]), &OpenOptions::default()).expect("opens");
        assert!(file.was_repaired());
        let mut edit = Edit::new(&file);
        let added = edit.add(1);
        let update = WriteOptions {
            mode: WriteMode::Incremental,
            ..WriteOptions::default()
        };
        let read = open(&write(&edit.commit(), &update).expect("writes"));
        assert_eq!(read.object(added), Object::Int(1));
        assert_eq!(contents(&read), TEXT);
    }

    #[test]
    fn deterministic_output_depends_on_input_and_options_only() {
        let (file, _) = document();
        let encrypted = |password: &str, streams| WriteOptions {
            deterministic: true,
            streams,
            encryption: EncryptionChange::Set(EncryptionSettings {
                user_password: password.into(),
                ..EncryptionSettings::default()
            }),
            ..WriteOptions::default()
        };
        let bytes = |options: &WriteOptions| write(&file, options).expect("writes");
        let first = bytes(&encrypted("a", StreamMode::Keep));
        assert_eq!(first, bytes(&encrypted("a", StreamMode::Keep)));
        assert_ne!(first, bytes(&encrypted("b", StreamMode::Keep)));
        assert_ne!(first, bytes(&encrypted("a", StreamMode::Compress)));
        assert_ne!(
            bytes(&WriteOptions::default()),
            bytes(&WriteOptions::default())
        );
    }

    #[test]
    fn options_that_exclude_one_another() {
        let (file, _) = document();
        let base = WriteOptions::default();
        let encryption = EncryptionChange::Set(EncryptionSettings::default());
        for options in [
            WriteOptions {
                ascii: true,
                encryption: encryption.clone(),
                ..base.clone()
            },
            WriteOptions {
                linearize: true,
                object_streams: true,
                ..base.clone()
            },
        ] {
            let error = write(&file, &options).err();
            assert!(matches!(error, Some(SyntaxError::InvalidOption(_))));
        }
        let saved = open(&write(&file, &base).expect("writes"));
        let update = WriteOptions {
            mode: WriteMode::Incremental,
            encryption,
            ..base
        };
        let error = write(&saved, &update).err();
        assert!(matches!(error, Some(SyntaxError::InvalidOption(_))));
    }

    #[test]
    fn compress_fonts_and_images_overrides_and_pure_ascii() {
        let mut edit = Edit::new(&File::empty());
        let font_payload = b"0123456789ABCDEF".repeat(16);
        let font_stream = edit.add(Stream::new(Dict::new(), font_payload.clone()));
        let mut font_desc = Dict::new();
        font_desc.set("Type", Object::name("FontDescriptor"));
        font_desc.set("FontFile2", font_stream);
        let font_desc_id = edit.add(font_desc);

        let mut raw_img_dict = Dict::new();
        raw_img_dict.set("Type", Object::name("XObject"));
        raw_img_dict.set("Subtype", Object::name("Image"));
        raw_img_dict.set("Width", 4);
        raw_img_dict.set("Height", 4);
        raw_img_dict.set("ColorSpace", Object::name("DeviceGray"));
        raw_img_dict.set("BitsPerComponent", 8);
        let raw_img_bytes = vec![0xAB_u8; 64];
        let raw_img_id = edit.add(Stream::new(raw_img_dict, raw_img_bytes.clone()));

        let mut jpeg_dict = Dict::new();
        jpeg_dict.set("Type", Object::name("XObject"));
        jpeg_dict.set("Subtype", Object::name("Image"));
        jpeg_dict.set("Width", 1);
        jpeg_dict.set("Height", 1);
        jpeg_dict.set("ColorSpace", Object::name("DeviceGray"));
        jpeg_dict.set("BitsPerComponent", 8);
        jpeg_dict.set("Filter", Object::name("DCTDecode"));
        let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xD9];
        let jpeg_id = edit.add(Stream::new(jpeg_dict, jpeg_bytes.clone()));

        let mut page = Dict::new();
        page.set("FontDesc", font_desc_id);
        page.set("RawImg", raw_img_id);
        page.set("JpegImg", jpeg_id);
        edit.insert_page(0, page).expect("page");
        let file = edit.commit();

        // Compress only fonts, keeping raw image uncompressed.
        let font_only = open(
            &write(
                &file,
                &WriteOptions {
                    streams: StreamMode::Keep,
                    compress_fonts: Some(true),
                    compress_images: Some(false),
                    ..WriteOptions::default()
                },
            )
            .expect("writes font_only"),
        );
        let fs_after = font_only
            .object(font_stream)
            .as_stream()
            .cloned()
            .expect("font stream");
        assert_eq!(
            fs_after.dict.get("Filter").and_then(Object::as_name),
            Some(&super::super::object::Name::new("FlateDecode"))
        );
        assert_eq!(font_only.stream_bytes(&fs_after).data, font_payload);
        let ri_after = font_only
            .object(raw_img_id)
            .as_stream()
            .cloned()
            .expect("raw image");
        assert!(!ri_after.dict.contains_key("Filter"));

        // Compress raw images while leaving specialized DCTDecode untouched, and output pure ASCII.
        let ascii_bytes = write(
            &file,
            &WriteOptions {
                streams: StreamMode::Keep,
                compress_fonts: Some(false),
                compress_images: Some(true),
                ascii: true,
                ..WriteOptions::default()
            },
        )
        .expect("writes ascii");
        assert!(
            ascii_bytes.iter().all(|&b| b < 0x80),
            "expected pure 7-bit ASCII output"
        );
        let ascii_open = open(&ascii_bytes);
        let ri_ascii = ascii_open
            .object(raw_img_id)
            .as_stream()
            .cloned()
            .expect("raw image");
        let ri_filters = ascii_open.stream_filters(&ri_ascii);
        assert!(ri_filters.iter().any(|f| f.name == "FlateDecode"));
        assert!(ri_filters.iter().any(|f| f.name == "ASCII85Decode"));
        assert_eq!(ascii_open.stream_bytes(&ri_ascii).data, raw_img_bytes);

        let jpg_ascii = ascii_open
            .object(jpeg_id)
            .as_stream()
            .cloned()
            .expect("jpeg");
        let jpg_filters = ascii_open.stream_filters(&jpg_ascii);
        assert!(jpg_filters.iter().any(|f| f.name == "DCTDecode"));
        assert!(!jpg_filters.iter().any(|f| f.name == "FlateDecode"));
    }

    #[test]
    fn failed_stream_decryption_returns_encryption_error_instead_of_empty_stream() {
        use super::super::crypt::EncryptionMethod;

        let (plain, content_id) = document();
        let enc_bytes = write(
            &plain,
            &WriteOptions {
                deterministic: true,
                encryption: EncryptionChange::Set(EncryptionSettings {
                    method: EncryptionMethod::Aes256Gcm,
                    user_password: "secret".into(),
                    owner_password: "owner".into(),
                    ..EncryptionSettings::default()
                }),
                ..WriteOptions::default()
            },
        )
        .expect("encrypts");

        // Corrupt a ciphertext byte inside the encrypted stream so AES-GCM tag authentication fails.
        let mut corrupted = enc_bytes.clone();
        let marker = b"stream\n";
        let pos = corrupted
            .windows(marker.len())
            .position(|w| w == marker)
            .expect("stream start")
            + marker.len();
        corrupted[pos + 4] ^= 0xFF;

        let opened = File::open(
            Arc::from(corrupted),
            &OpenOptions {
                password: Some("secret".into()),
                ..OpenOptions::default()
            },
        )
        .expect("opens container");
        assert!(opened.object(content_id).as_stream().is_some());
        let err = write(
            &opened,
            &WriteOptions {
                encryption: EncryptionChange::Remove,
                ..WriteOptions::default()
            },
        )
        .expect_err("must refuse corrupted encrypted stream");
        assert!(
            matches!(err, SyntaxError::Encryption(_)),
            "expected Encryption error, got {err:?}"
        );
    }
}
