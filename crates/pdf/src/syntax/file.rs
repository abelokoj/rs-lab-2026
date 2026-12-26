//! An opened file: an immutable snapshot whose objects load when first used.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rupdf_codec::Decoded;
use rupdf_core::{CancelToken, Diagnostics, Limits};

use super::crypt::{Access, Permissions, Security, StreamCrypt, permissions_are_intact};
use super::error::SyntaxError;
use super::filters::{
    PartlyDecoded, Resolve, StreamFilter, decode_stream, decrypt, stream_filters,
};
use super::lexer::{Lexer, Token};
use super::object::{Dict, Name, ObjRef, Object, PdfVersion, Stream, StreamData};
use super::pages::{self, PageIndex};
use super::parser::{Indirect, Parser, parse_indirect};
use super::repair::{self, Scan};
use super::stream_end::{Certainty, find_stream_end};
use super::xref::{
    self, Available, Entries, Entry, Linearization, Location, Source, Xref, XrefKind,
    read_linearization,
};

/// References followed one after another before calling it a cycle.
const MAX_HOPS: usize = 32;

/// Objects that may need one another while loading, such as a stream and its length.
const MAX_LOAD_DEPTH: usize = 8;

/// Object numbers per shared block of changes. Committing an edit copies the blocks it touches.
const CHANGES_PER_BLOCK: u32 = 256;

/// The version assumed when the file does not state one.
const DEFAULT_VERSION: PdfVersion = PdfVersion::new(1, 7);

/// How to open a file.
#[derive(Clone, Default)]
pub struct OpenOptions {
    /// The user or owner password. Files that open without one need none here.
    pub password: Option<String>,
    /// Bounds on memory and nesting.
    pub limits: Limits,
    /// Stops the work when cancelled.
    pub cancel: CancelToken,
    /// Which bytes have arrived, when the file is still being downloaded.
    ///
    /// Until the file is complete, reading may fail with [`SyntaxError::MissingData`]. Fetch
    /// those bytes, then open the file again.
    pub available: Option<Available>,
}

impl fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenOptions")
            .field("has_password", &self.password.is_some())
            .field("limits", &self.limits)
            .field("available", &self.available)
            .finish_non_exhaustive()
    }
}

/// One entry of the cross-reference table, with its object once loaded.
struct Slot {
    entry: Entry,
    object: OnceLock<Object>,
}

struct Table {
    /// Object numbers in rising order, matching `slots`.
    numbers: Vec<u32>,
    slots: Vec<Slot>,
    /// Object streams already read.
    opened: Mutex<HashSet<u32>>,
}

impl Table {
    fn new(entries: &Entries) -> Self {
        Self {
            numbers: entries.keys().copied().collect(),
            slots: entries
                .values()
                .map(|entry| Slot {
                    entry: *entry,
                    object: OnceLock::new(),
                })
                .collect(),
            opened: Mutex::new(HashSet::new()),
        }
    }

    fn find(&self, number: u32) -> Option<&Slot> {
        self.slots.get(self.numbers.binary_search(&number).ok()?)
    }

    /// Forgets every loaded object except `keep`.
    fn reset(&mut self, keep: Option<u32>) {
        for (number, slot) in self.numbers.iter().zip(&mut self.slots) {
            if Some(*number) != keep {
                slot.object = OnceLock::new();
            }
        }
        self.opened = Mutex::new(HashSet::new());
    }
}

/// The file as stored, shared by every snapshot made from it.
struct Base {
    bytes: Arc<[u8]>,
    /// Offset of `%PDF-`.
    header: usize,
    version: PdfVersion,
    table: Table,
    /// The table from scanning the file, made when an entry of `table` turns out wrong.
    fallback: OnceLock<Table>,
    /// Whether `table` already comes from scanning.
    scanned: bool,
    repaired: AtomicBool,
    kind: XrefKind,
    xref_start: usize,
    bias: usize,
    pending: Option<Range<usize>>,
    available: Option<Available>,
    /// Object offsets in rising order, for partly loaded files.
    offsets: OnceLock<Vec<usize>>,
    linearization: Option<Linearization>,
    security: Option<Arc<Security>>,
    encrypt_number: Option<u32>,
    limits: Limits,
    cancel: CancelToken,
    diagnostics: Diagnostics,
}

/// An object set or deleted since the file was opened.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Change {
    pub(crate) generation: u16,
    /// `None` when deleted.
    pub(crate) object: Option<Object>,
}

type Block = BTreeMap<u32, Change>;

#[derive(Clone)]
struct Snapshot {
    base: Arc<Base>,
    changes: BTreeMap<u32, Arc<Block>>,
    trailer: Arc<Dict>,
    trailer_changed: bool,
    next_number: u32,
    pages: OnceLock<Arc<PageIndex>>,
}

/// An immutable snapshot of a PDF file. Cloning is cheap, and all threads may read it at once.
///
/// Damaged input is read as far as possible, with a warning in [`File::diagnostics`].
#[derive(Clone)]
pub struct File {
    snapshot: Arc<Snapshot>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<File>();
};

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("File")
            .field("version", &self.snapshot.base.version)
            .field("len", &self.snapshot.base.bytes.len())
            .field("objects", &self.snapshot.base.table.numbers.len())
            .field("trailer", &self.snapshot.trailer)
            .finish_non_exhaustive()
    }
}

/// Returns the value in `cell`, computing it outside the cell.
///
/// `OnceLock::get_or_init` would hold the cell while `make` runs. When `make` uses rayon, this
/// thread may meanwhile pick up another task that waits for the same cell, and never return.
fn get_or_make<T>(cell: &OnceLock<T>, make: impl FnOnce() -> T) -> &T {
    if let Some(value) = cell.get() {
        return value;
    }
    let value = make();
    cell.get_or_init(|| value)
}

impl File {
    /// Opens a file, repairing it when its structure is damaged.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::NotPdf`] or [`SyntaxError::Damaged`] if no document can be found,
    /// [`SyntaxError::PasswordRequired`] or [`SyntaxError::WrongPassword`] if the file is
    /// encrypted, [`SyntaxError::UnsupportedEncryption`] if its cipher is unknown,
    /// [`SyntaxError::MissingData`] if a partly loaded file needs more bytes, and
    /// [`SyntaxError::Cancelled`] if the work was cancelled.
    pub fn open(bytes: Arc<[u8]>, options: &OpenOptions) -> Result<Self, SyntaxError> {
        Self::open_with_security(bytes, options, None)
    }

    /// Opens `bytes`, reusing `existing_security` when `options.password` is `None` and the file's
    /// `/Encrypt` dictionary is unchanged.
    pub(crate) fn open_with_security(
        bytes: Arc<[u8]>,
        options: &OpenOptions,
        existing_security: Option<&Arc<Security>>,
    ) -> Result<Self, SyntaxError> {
        check_cancel(&options.cancel)?;
        let available = options
            .available
            .clone()
            .map(|available| available.normalized(bytes.len()))
            .filter(|available| !available.is_complete());
        if let Some(available) = &available {
            available.require(0..2048)?;
        }
        let total_len = available
            .as_ref()
            .map_or(bytes.len(), |available| available.total_len);
        let diagnostics = Diagnostics::new();
        let found = find_header(&bytes);
        if found.is_none() {
            diagnostics.warn("the file has no %PDF- header");
        }
        let (header, version) = found.unwrap_or((0, None));
        let seed = Seed {
            linearization: read_linearization(&bytes, header, total_len),
            bytes,
            header,
            version: version.unwrap_or(DEFAULT_VERSION),
            available,
            options,
            diagnostics,
        };

        let opened = seed.load_xref().and_then(|xref| {
            let trailer = xref.trailer.clone();
            let mut base = seed.base(xref);
            base.open_security(&trailer, options.password.as_deref(), existing_security)?;
            let file = Self::from_base(base, trailer);
            Ok((file.is_usable()?, file))
        });
        match opened {
            Ok((true, file)) => return Ok(file),
            Err(
                error @ (SyntaxError::MissingData { .. }
                | SyntaxError::PasswordRequired
                | SyntaxError::WrongPassword
                | SyntaxError::UnsupportedEncryption(_)
                | SyntaxError::Encryption(_)
                | SyntaxError::Cancelled),
            ) => return Err(error),
            Ok((false, _)) => seed.diagnostics.warn("the file has no usable page tree"),
            Err(error) => seed.diagnostics.warn(error.to_string()),
        }
        if let Some(available) = &seed.available {
            // Repair needs the whole file.
            available.require(0..available.total_len)?;
        }
        check_cancel(&options.cancel)?;
        seed.repair(found.is_some(), existing_security)
    }

    /// Creates a new document with no pages.
    #[must_use]
    pub fn empty() -> Self {
        let options = OpenOptions::default();
        let seed = Seed {
            bytes: Arc::from([]),
            header: 0,
            version: DEFAULT_VERSION,
            linearization: None,
            available: None,
            options: &options,
            diagnostics: Diagnostics::new(),
        };
        let mut base = seed.base(Xref {
            entries: Entries::new(),
            trailer: Dict::new(),
            kind: XrefKind::Table,
            start: 0,
            bias: 0,
            pending: None,
        });
        base.scanned = true;

        let (catalog, tree) = (ObjRef::new(1, 0), ObjRef::new(2, 0));
        let mut trailer = Dict::new();
        trailer.set("Root", catalog);
        let mut file = Self::from_base(base, trailer);
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Catalog"));
        dict.set("Pages", tree);
        file.change(catalog, Some(dict.into()));
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Pages"));
        dict.set("Kids", Vec::<Object>::new());
        dict.set("Count", 0);
        file.change(tree, Some(dict.into()));
        file
    }

    fn from_base(base: Base, trailer: Dict) -> Self {
        let next_number = base.table.numbers.last().map_or(1, |last| last + 1);
        Self {
            snapshot: Arc::new(Snapshot {
                base: Arc::new(base),
                changes: BTreeMap::new(),
                trailer: Arc::new(trailer),
                trailer_changed: false,
                next_number,
                pages: OnceLock::new(),
            }),
        }
    }

    /// Returns whether the catalog and the first page can be reached.
    fn is_usable(&self) -> Result<bool, SyntaxError> {
        if self.snapshot.base.available.is_some() {
            // Only the catalog is sure to come first in the file.
            return Ok(self.try_root()?.contains_key("Pages"));
        }
        let mut node = self.get(&self.root(), "Pages");
        for _ in 0..MAX_HOPS {
            let Some(dict) = node.as_dict() else {
                return Ok(false);
            };
            let kids = self.get(dict, "Kids");
            match kids.as_array() {
                None => return Ok(!dict.is_type("Pages")),
                Some([]) => return Ok(true),
                Some([first, ..]) => {
                    node = self.resolve(first);
                }
            }
        }
        // Too deep to judge here; reading the tree will decide.
        Ok(true)
    }

    /// Returns the PDF version, from the header or the catalog, whichever is newer.
    #[must_use]
    pub fn version(&self) -> PdfVersion {
        let header = self.snapshot.base.version;
        let stated = match self.get(&self.root(), "Version") {
            Object::Name(name) => parse_version(name.as_bytes()),
            _ => None,
        };
        stated.map_or(header, |stated| stated.max(header))
    }

    /// Returns the trailer, merged from every section, without the entries about the sections
    /// themselves.
    #[must_use]
    pub fn trailer(&self) -> &Dict {
        &self.snapshot.trailer
    }

    /// Returns the document catalog, or an empty dictionary if it is missing.
    #[must_use]
    pub fn root(&self) -> Dict {
        self.get(self.trailer(), "Root")
            .as_dict()
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn try_root(&self) -> Result<Dict, SyntaxError> {
        let root = match self.trailer().get("Root") {
            Some(root) => self.try_resolve(root)?,
            None => Object::Null,
        };
        Ok(root.as_dict().cloned().unwrap_or_default())
    }

    /// Returns the object `id` names, or null if there is none.
    #[must_use]
    pub fn object(&self, id: ObjRef) -> Object {
        self.try_object(id).unwrap_or_else(|error| {
            self.diagnostics().warn(format!("object {id}: {error}"));
            Object::Null
        })
    }

    /// Returns the object `id` names, telling apart a missing object from missing bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::MissingData`] if the file is partly loaded and the object has not
    /// arrived.
    pub fn try_object(&self, id: ObjRef) -> Result<Object, SyntaxError> {
        match self.changed(id.number) {
            Some(change) => Ok(change.object.clone().unwrap_or_default()),
            None => self.snapshot.base.object(id.number),
        }
    }

    /// Follows references until it reaches an object. Cycles and missing objects give null.
    #[must_use]
    pub fn resolve(&self, object: &Object) -> Object {
        self.try_resolve(object).unwrap_or_else(|error| {
            self.diagnostics().warn(error.to_string());
            Object::Null
        })
    }

    /// Follows references like [`File::resolve`], reporting bytes that have not arrived.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::MissingData`] if the file is partly loaded and an object on the way
    /// has not arrived.
    pub fn try_resolve(&self, object: &Object) -> Result<Object, SyntaxError> {
        let mut current = object.clone();
        for _ in 0..MAX_HOPS {
            match current {
                Object::Reference(id) => current = self.try_object(id)?,
                found => return Ok(found),
            }
        }
        self.diagnostics().warn("references form a cycle");
        Ok(Object::Null)
    }

    /// Returns the resolved value of `key` in `dict`, or null.
    #[must_use]
    pub fn get(&self, dict: &Dict, key: &str) -> Object {
        dict.get(key)
            .map_or(Object::Null, |value| self.resolve(value))
    }

    /// Lists every object in use, by rising number.
    #[must_use]
    pub fn object_ids(&self) -> Vec<ObjRef> {
        let table = &self.snapshot.base.table;
        let mut ids: BTreeMap<u32, u16> = table
            .numbers
            .iter()
            .zip(&table.slots)
            .filter(|(_, slot)| slot.entry.location != Location::Free)
            .map(|(number, slot)| (*number, slot.entry.generation))
            .collect();
        for (number, change) in self.changes() {
            if change.object.is_some() {
                ids.insert(number, change.generation);
            } else {
                ids.remove(&number);
            }
        }
        ids.into_iter()
            .map(|(number, generation)| ObjRef::new(number, generation))
            .collect()
    }

    /// Decrypts a stream and undoes every filter except image filters.
    ///
    /// Damaged data gives the bytes before the damage, with the error beside them.
    #[must_use]
    pub fn stream_bytes(&self, stream: &Stream) -> Decoded {
        self.stream_partly_decoded(stream).decoded
    }

    /// Decodes a stream up to the first image filter, and says which one that is.
    #[must_use]
    pub fn stream_partly_decoded(&self, stream: &Stream) -> PartlyDecoded {
        decode_stream(stream, self, self.limits().max_decoded_stream)
    }

    /// Returns the decrypted data of a stream, with every filter still applied.
    #[must_use]
    pub fn stream_raw(&self, stream: &Stream) -> Vec<u8> {
        let (data, error) = decrypt(stream, &self.stream_filters(stream), self);
        if let Some(error) = error {
            self.diagnostics().warn(format!("stream: {error}"));
        }
        data.into_owned()
    }

    /// Decrypts a stream without undoing filters, returning [`SyntaxError::Encryption`] if
    /// decryption fails instead of substituting an empty byte vector.
    pub(crate) fn try_stream_raw(&self, stream: &Stream) -> Result<Vec<u8>, SyntaxError> {
        let stored = stream.data.stored();
        let Some(crypt) = stream.data.crypt() else {
            return Ok(stored.to_vec());
        };
        let filters = self.stream_filters(stream);
        crypt
            .decrypt(&stream.dict, &filters, self, stored)
            .map(|cow| cow.into_owned())
            .map_err(|err| match err {
                SyntaxError::Encryption(msg) => SyntaxError::Encryption(msg),
                other => SyntaxError::Encryption(other.to_string()),
            })
    }

    /// Lists the filters of a stream in the order to undo them, by their full names.
    #[must_use]
    pub fn stream_filters(&self, stream: &Stream) -> Vec<StreamFilter> {
        stream_filters(&stream.dict, self)
    }

    /// Returns whether part of the file had to be rebuilt by scanning it.
    ///
    /// This can change from false to true while objects load.
    #[must_use]
    pub fn was_repaired(&self) -> bool {
        self.snapshot.base.repaired.load(Ordering::Relaxed)
    }

    /// Returns the warnings about this file, shared by all its snapshots.
    #[must_use]
    pub fn diagnostics(&self) -> &Diagnostics {
        &self.snapshot.base.diagnostics
    }

    /// Returns the limits the file was opened with.
    #[must_use]
    pub fn limits(&self) -> &Limits {
        &self.snapshot.base.limits
    }

    /// Returns the token that cancels work on this file.
    #[must_use]
    pub fn cancel_token(&self) -> &CancelToken {
        &self.snapshot.base.cancel
    }

    /// Returns whether the file is encrypted.
    #[must_use]
    pub fn is_encrypted(&self) -> bool {
        self.security().is_some()
    }

    /// Returns which password opened the file, or `None` if it is not encrypted.
    #[must_use]
    pub fn access(&self) -> Option<Access> {
        self.security().map(|security| security.access())
    }

    /// Returns what the password used allows.
    #[must_use]
    pub fn permissions(&self) -> Permissions {
        self.security()
            .map_or(Permissions::ALL, |security| security.permissions())
    }

    /// Returns the linearization parameters, if the file is linearized and unchanged since.
    #[must_use]
    pub fn linearization(&self) -> Option<&Linearization> {
        self.snapshot.base.linearization.as_ref()
    }

    /// Returns whether this snapshot differs from the file as opened.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.snapshot.trailer_changed || !self.snapshot.changes.is_empty()
    }

    /// Returns the bytes the file was opened from.
    #[must_use]
    pub fn source(&self) -> &Arc<[u8]> {
        &self.snapshot.base.bytes
    }

    pub(crate) fn security(&self) -> Option<&Arc<Security>> {
        self.snapshot.base.security.as_ref()
    }

    pub(crate) fn encrypt_number(&self) -> Option<u32> {
        self.snapshot.base.encrypt_number
    }

    pub(crate) fn is_partial(&self) -> bool {
        self.snapshot.base.available.is_some()
    }

    /// Returns the kind, stated offset, and bias of the newest cross-reference section.
    pub(crate) fn xref_position(&self) -> (XrefKind, usize, usize) {
        let base = &self.snapshot.base;
        (base.kind, base.xref_start, base.bias)
    }

    /// Lists where the objects of the original file are, for writing a complete table over them.
    pub(crate) fn stored_entries(&self) -> Vec<(u32, Entry)> {
        let base = &self.snapshot.base;
        let table = base.fallback.get().unwrap_or(&base.table);
        table
            .numbers
            .iter()
            .zip(&table.slots)
            .map(|(number, slot)| (*number, slot.entry))
            .collect()
    }

    /// Returns a key that sorts objects by their place in the original file.
    pub(crate) fn file_position(&self, number: u32) -> (usize, u32) {
        let table = &self.snapshot.base.table;
        match table.find(number).map(|slot| slot.entry.location) {
            Some(Location::Offset(offset)) => (offset, 0),
            Some(Location::Compressed { container, index }) => (
                match table.find(container).map(|slot| slot.entry.location) {
                    Some(Location::Offset(offset)) => offset,
                    _ => usize::MAX,
                },
                index,
            ),
            _ => (usize::MAX, number),
        }
    }

    pub(crate) fn changed(&self, number: u32) -> Option<&Change> {
        self.snapshot
            .changes
            .get(&(number / CHANGES_PER_BLOCK))?
            .get(&number)
    }

    pub(crate) fn changes(&self) -> impl Iterator<Item = (u32, &Change)> {
        self.snapshot
            .changes
            .values()
            .flat_map(|block| block.iter().map(|(number, change)| (*number, change)))
    }

    /// Lists the objects whose stored value may differ between two snapshots of one file.
    pub(crate) fn changed_between(&self, other: &Self) -> Vec<u32> {
        let (mine, theirs) = (&self.snapshot.changes, &other.snapshot.changes);
        let keys: HashSet<u32> = mine.keys().chain(theirs.keys()).copied().collect();
        let mut numbers = Vec::new();
        for key in keys {
            match (mine.get(&key), theirs.get(&key)) {
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) => {}
                (a, b) => {
                    let blocks = [a, b];
                    let all = blocks.iter().flatten().flat_map(|block| block.keys());
                    let all: HashSet<u32> = all.copied().collect();
                    numbers.extend(all.into_iter().filter(|number| {
                        a.and_then(|block| block.get(number))
                            != b.and_then(|block| block.get(number))
                    }));
                }
            }
        }
        numbers.sort_unstable();
        numbers
    }

    /// Returns the number and generation in use or last used for `number`.
    pub(crate) fn id_of(&self, number: u32) -> ObjRef {
        let generation = match self.changed(number) {
            Some(change) => change.generation,
            None => self
                .snapshot
                .base
                .table
                .find(number)
                .map_or(0, |slot| slot.entry.generation),
        };
        ObjRef::new(number, generation)
    }

    /// Returns the next unused object number (one past the highest allocated object number).
    #[must_use]
    pub fn next_number(&self) -> u32 {
        self.snapshot.next_number
    }

    pub(crate) fn is_same_snapshot(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.snapshot, &other.snapshot)
    }

    /// Sets or deletes an object in this copy of the snapshot; other copies do not change.
    pub(crate) fn change(&mut self, id: ObjRef, object: Option<Object>) {
        let snapshot = Arc::make_mut(&mut self.snapshot);
        snapshot.pages = OnceLock::new();
        snapshot.next_number = snapshot.next_number.max(id.number.saturating_add(1));
        let block = snapshot
            .changes
            .entry(id.number / CHANGES_PER_BLOCK)
            .or_default();
        Arc::make_mut(block).insert(
            id.number,
            Change {
                generation: id.generation,
                object,
            },
        );
    }

    /// Replaces the trailer in this copy of the snapshot.
    pub(crate) fn change_trailer(&mut self, trailer: Dict) {
        let snapshot = Arc::make_mut(&mut self.snapshot);
        snapshot.pages = OnceLock::new();
        snapshot.trailer = Arc::new(trailer);
        snapshot.trailer_changed = true;
    }

    /// Reserves numbers up to `next` in this copy of the snapshot.
    pub(crate) fn reserve_numbers(&mut self, next: u32) {
        if next > self.snapshot.next_number {
            Arc::make_mut(&mut self.snapshot).next_number = next;
        }
    }

    /// Returns the flattened page tree, reading it on first use.
    pub(crate) fn page_index(&self) -> Result<&Arc<PageIndex>, SyntaxError> {
        if let Some(index) = self.snapshot.pages.get() {
            return Ok(index);
        }
        let index = Arc::new(PageIndex::read(self)?);
        Ok(self.snapshot.pages.get_or_init(|| index))
    }

    /// Fails unless the bytes in `range` have arrived, then returns them.
    pub(crate) fn source_range(&self, range: Range<usize>) -> Result<&[u8], SyntaxError> {
        let base = &self.snapshot.base;
        if let Some(available) = &base.available {
            available.require(range.clone())?;
        }
        base.bytes
            .get(range)
            .ok_or(SyntaxError::Damaged("range past the end of the file"))
    }

    /// Reads the object stored at `offset` of the original file.
    pub(crate) fn object_at(&self, offset: usize) -> Result<Object, SyntaxError> {
        let base = &self.snapshot.base;
        let found = parse_indirect(&base.bytes, offset, base.limits.max_depth)
            .ok_or(SyntaxError::Damaged("no object at the stated offset"))?;
        base.finish(&base.table, found, 0)
    }
}

impl Resolve for File {
    fn resolve(&self, object: &Object) -> Object {
        Self::resolve(self, object)
    }
}

pub(crate) fn check_cancel(cancel: &CancelToken) -> Result<(), SyntaxError> {
    cancel.check().map_err(|_| SyntaxError::Cancelled)
}

/// What is known before the cross-reference table is read.
struct Seed<'a> {
    bytes: Arc<[u8]>,
    header: usize,
    version: PdfVersion,
    linearization: Option<Linearization>,
    available: Option<Available>,
    options: &'a OpenOptions,
    diagnostics: Diagnostics,
}

impl Seed<'_> {
    fn load_xref(&self) -> Result<Xref, SyntaxError> {
        let source = Source {
            data: &self.bytes,
            header: self.header,
            available: self.available.as_ref(),
            limits: &self.options.limits,
            diagnostics: &self.diagnostics,
        };
        xref::load(&source, self.linearization.as_ref())
    }

    fn base(&self, xref: Xref) -> Base {
        Base {
            bytes: Arc::clone(&self.bytes),
            header: self.header,
            version: self.version,
            table: Table::new(&xref.entries),
            fallback: OnceLock::new(),
            scanned: false,
            repaired: AtomicBool::new(false),
            kind: xref.kind,
            xref_start: xref.start,
            bias: xref.bias,
            pending: xref.pending,
            available: self.available.clone(),
            offsets: OnceLock::new(),
            linearization: self.linearization.clone(),
            security: None,
            encrypt_number: None,
            limits: self.options.limits,
            cancel: self.options.cancel.clone(),
            diagnostics: self.diagnostics.clone(),
        }
    }

    /// Opens the file from the objects found by scanning it.
    fn repair(
        &self,
        has_header: bool,
        existing_security: Option<&Arc<Security>>,
    ) -> Result<File, SyntaxError> {
        let scan = repair::scan(&self.bytes, self.options.limits.max_depth);
        check_cancel(&self.options.cancel)?;
        if scan.objects.is_empty() {
            return Err(if has_header {
                SyntaxError::Damaged("the file has no objects")
            } else {
                SyntaxError::NotPdf
            });
        }
        self.diagnostics
            .warn("the cross-reference table was rebuilt by scanning the file");
        let trailer = scan.trailer();
        let mut base = self.base(Xref {
            entries: scan.entries(),
            trailer: Dict::new(),
            kind: XrefKind::Table,
            start: 0,
            bias: 0,
            pending: None,
        });
        base.scanned = true;
        base.repaired = AtomicBool::new(true);
        base.open_security(
            &trailer,
            self.options.password.as_deref(),
            existing_security,
        )?;
        base.table = base.expand(&scan);
        pages::restore_structure(File::from_base(base, trailer))
    }
}

/// Finds `%PDF-` near the start, and the version after it.
fn find_header(data: &[u8]) -> Option<(usize, Option<PdfVersion>)> {
    const MARK: &[u8] = b"%PDF-";
    // The standard asks for it at the start; readers accept it within the first 1024 bytes.
    let head = &data[..data.len().min(1024 + MARK.len())];
    let at = head.windows(MARK.len()).position(|word| word == MARK)?;
    Some((at, parse_version(&data[at + MARK.len()..])))
}

/// Reads `major.minor`, one digit each.
fn parse_version(text: &[u8]) -> Option<PdfVersion> {
    match text {
        [major @ b'1'..=b'2', b'.', minor @ b'0'..=b'9', ..] => {
            Some(PdfVersion::new(major - b'0', minor - b'0'))
        }
        _ => None,
    }
}

/// Maximum total nodes expanded when resolving `/Encrypt` or trailer `/ID`.
const MAX_ENCRYPT_NODES: usize = 1024;

/// Maximum nesting depth when resolving `/Encrypt` or trailer `/ID`.
const MAX_ENCRYPT_DEPTH: usize = 8;

/// Resolves references while the snapshot does not exist yet, or without starting a repair.
struct TableResolver<'a> {
    base: &'a Base,
    table: &'a Table,
    depth: usize,
}

impl Resolve for TableResolver<'_> {
    fn resolve(&self, object: &Object) -> Object {
        let mut current = object.clone();
        let mut seen = HashSet::new();
        for _ in 0..MAX_HOPS {
            let Object::Reference(id) = current else {
                return current;
            };
            if !seen.insert(id.number) {
                return Object::Null;
            }
            let found = self.base.load(self.table, id.number, self.depth + 1);
            current = found.ok().flatten().unwrap_or_default();
        }
        Object::Null
    }
}

impl TableResolver<'_> {
    /// Replaces references inside `object`, down to `levels` levels, guarding against reference
    /// cycles and exponential DAG expansion.
    fn resolve_inside(&self, object: &Object, levels: usize) -> Result<Object, SyntaxError> {
        let mut active = HashSet::new();
        let mut budget = MAX_ENCRYPT_NODES;
        self.resolve_inside_bounded(
            object,
            levels.min(MAX_ENCRYPT_DEPTH),
            &mut active,
            &mut budget,
        )
    }

    fn resolve_inside_bounded(
        &self,
        object: &Object,
        levels: usize,
        active: &mut HashSet<u32>,
        budget: &mut usize,
    ) -> Result<Object, SyntaxError> {
        if *budget == 0 {
            return Err(SyntaxError::Damaged(
                "the encryption dictionary is too large",
            ));
        }
        *budget -= 1;

        let mut current = object.clone();
        let mut chain_ids = Vec::new();
        let mut resolved = None;
        for _ in 0..MAX_HOPS {
            match current {
                Object::Reference(id) => {
                    if active.contains(&id.number) || chain_ids.contains(&id.number) {
                        return Err(SyntaxError::Damaged(
                            "the encryption dictionary contains a reference cycle",
                        ));
                    }
                    chain_ids.push(id.number);
                    let found = self.base.load(self.table, id.number, self.depth + 1);
                    current = found.ok().flatten().unwrap_or_default();
                }
                other => {
                    resolved = Some(other);
                    break;
                }
            }
        }
        let Some(object) = resolved else {
            return Err(SyntaxError::Damaged(
                "the encryption dictionary reference chain is too deep",
            ));
        };

        if levels == 0 {
            return Ok(object);
        }
        for &id in &chain_ids {
            active.insert(id);
        }
        let result = match object {
            Object::Array(items) => {
                let mut out = Vec::with_capacity(items.len().min(*budget + 1));
                for item in items.iter() {
                    out.push(self.resolve_inside_bounded(item, levels - 1, active, budget)?);
                }
                Ok(out.into())
            }
            Object::Dict(dict) => {
                let mut out = Dict::new();
                for (key, value) in dict.iter() {
                    let resolved_val =
                        self.resolve_inside_bounded(value, levels - 1, active, budget)?;
                    out.insert(key.clone(), resolved_val);
                }
                Ok(out.into())
            }
            other => Ok(other),
        };
        for &id in &chain_ids {
            active.remove(&id);
        }
        result
    }
}

impl Base {
    /// Returns an object of the original file, scanning the file if its entry is wrong.
    fn object(&self, number: u32) -> Result<Object, SyntaxError> {
        let Some(slot) = self.table.find(number) else {
            return match &self.pending {
                Some(range) => Err(SyntaxError::missing(range.clone())),
                None => Ok(Object::Null),
            };
        };
        if let Some(object) = self.load(&self.table, number, 0)? {
            return Ok(object);
        }
        let object = if self.scanned || self.available.is_some() {
            None
        } else {
            self.load(self.fallback(), number, 0)?
        };
        if object.is_none() {
            self.diagnostics
                .warn(format!("object {number} cannot be read"));
        }
        let object = object.unwrap_or_default();
        Ok(slot.object.get_or_init(|| object).clone())
    }

    fn fallback(&self) -> &Table {
        get_or_make(&self.fallback, || {
            self.diagnostics
                .warn("an object is not where the cross-reference table says; scanning the file");
            self.repaired.store(true, Ordering::Relaxed);
            self.expand(&repair::scan(&self.bytes, self.limits.max_depth))
        })
    }

    /// Builds a table from a scan, looking into its object streams.
    fn expand(&self, scan: &Scan) -> Table {
        let mut entries = scan.entries();
        let table = Table::new(&entries);
        let streams = scan.object_streams();
        let contents: Vec<Vec<u32>> = streams
            .par_iter()
            .map(|(container, _)| {
                self.read_container(&table, *container, 0)
                    .ok()
                    .flatten()
                    .map(|found| found.index.iter().map(|(number, _)| *number).collect())
                    .unwrap_or_default()
            })
            .collect();
        for (stream, numbers) in streams.iter().zip(&contents) {
            scan.add_compressed(&mut entries, *stream, numbers);
        }
        Table::new(&entries)
    }

    /// Loads an object through `table`. `None` means that the table has no usable entry for it.
    fn load(
        &self,
        table: &Table,
        number: u32,
        depth: usize,
    ) -> Result<Option<Object>, SyntaxError> {
        let Some(slot) = table.find(number) else {
            return Ok(None);
        };
        if let Some(object) = slot.object.get() {
            return Ok(Some(object.clone()));
        }
        if depth > MAX_LOAD_DEPTH {
            return Ok(None);
        }
        match slot.entry.location {
            Location::Free => Ok(Some(Object::Null)),
            Location::Offset(offset) => {
                let object = self.read_at(table, number, offset, depth)?;
                Ok(object.map(|object| slot.object.get_or_init(|| object).clone()))
            }
            Location::Compressed { container, .. } => {
                self.open_container(table, container, depth)?;
                Ok(slot.object.get().cloned())
            }
        }
    }

    fn read_at(
        &self,
        table: &Table,
        number: u32,
        offset: usize,
        depth: usize,
    ) -> Result<Option<Object>, SyntaxError> {
        // With junk before the header, single offsets may or may not count it.
        let shifted = [
            Some(offset),
            offset.checked_add(self.header),
            offset.checked_sub(self.header),
        ];
        let attempts = if self.header == 0 { 1 } else { shifted.len() };
        for at in shifted.into_iter().take(attempts).flatten() {
            if let Some(available) = &self.available {
                available.require(at..self.next_offset(at))?;
            }
            let found = parse_indirect(&self.bytes, at, self.limits.max_depth)
                .filter(|found| found.id.number == number);
            if let Some(found) = found {
                return self.finish(table, found, depth).map(Some);
            }
        }
        Ok(None)
    }

    /// Returns where the object after `offset` starts, as far as known.
    fn next_offset(&self, offset: usize) -> usize {
        let offsets = get_or_make(&self.offsets, || {
            let mut offsets: Vec<usize> = self
                .table
                .slots
                .iter()
                .filter_map(|slot| match slot.entry.location {
                    Location::Offset(offset) => Some(offset),
                    _ => None,
                })
                .collect();
            offsets.sort_unstable();
            offsets
        });
        let next = offsets
            .get(offsets.partition_point(|known| *known <= offset))
            .copied();
        let first_page_end = self
            .linearization
            .as_ref()
            .map(|linearization| linearization.first_page_end)
            .filter(|end| *end > offset);
        next.into_iter()
            .chain(first_page_end)
            .min()
            .unwrap_or(usize::MAX)
    }

    /// Decrypts a parsed object and finds the end of its stream.
    fn finish(&self, table: &Table, found: Indirect, depth: usize) -> Result<Object, SyntaxError> {
        let Indirect {
            id,
            object,
            stream_start,
            ..
        } = found;
        let security = self
            .security
            .as_ref()
            .filter(|_| Some(id.number) != self.encrypt_number);
        let (dict, start) = match (object, stream_start) {
            (Object::Dict(dict), Some(start)) => (dict, start),
            (mut object, _) => {
                if let Some(security) = security {
                    security.decrypt_strings(id, &mut object);
                }
                return Ok(object);
            }
        };
        let mut dict = Arc::unwrap_or_clone(dict);
        let length = match dict.get("Length") {
            Some(Object::Reference(length)) => self.load(table, length.number, depth + 1)?,
            other => other.cloned(),
        };
        let length = length
            .as_ref()
            .and_then(Object::as_int)
            .and_then(|length| usize::try_from(length).ok());
        let filter = match dict.get("Filter") {
            Some(Object::Array(filters)) => filters.first(),
            other => other,
        };
        let filter = filter
            .and_then(Object::as_name)
            .filter(|_| security.is_none());
        let (end, certainty) =
            find_stream_end(&self.bytes, start, length, filter.map(Name::as_bytes));
        if certainty == Certainty::Searched {
            self.diagnostics
                .warn(format!("object {}: wrong stream length", id.number));
        }
        if let Some(security) = security
            && !dict.is_type("XRef")
        {
            security.decrypt_dict(id, &mut dict);
        }
        let crypt = security.map(|security| Arc::new(StreamCrypt::new(Arc::clone(security), id)));
        Ok(Stream {
            dict,
            data: StreamData::in_file(Arc::clone(&self.bytes), start..end, crypt),
        }
        .into())
    }

    /// Reads an object stream and the numbers and offsets at its start (ISO 32000-2, 7.5.7).
    fn read_container(
        &self,
        table: &Table,
        container: u32,
        depth: usize,
    ) -> Result<Option<Container>, SyntaxError> {
        let is_plain = table
            .find(container)
            .is_some_and(|slot| matches!(slot.entry.location, Location::Offset(_)));
        if !is_plain {
            return Ok(None);
        }
        let Some(Object::Stream(stream)) = self.load(table, container, depth + 1)? else {
            return Ok(None);
        };
        let resolver = TableResolver {
            base: self,
            table,
            depth: depth + 1,
        };
        let decoded = decode_stream(&stream, &resolver, self.limits.max_decoded_stream).decoded;
        if let Some(error) = decoded.error {
            self.diagnostics
                .warn(format!("object stream {container}: {error}"));
        }
        let data = decoded.data;
        let number = |key| {
            let value = resolver.value(&stream.dict, key).as_int()?;
            usize::try_from(value).ok()
        };
        let Some(first) = number("First").filter(|first| *first <= data.len()) else {
            return Ok(None);
        };
        let count = number("N").unwrap_or(usize::MAX);
        let mut lexer = Lexer::new(&data[..first], 0);
        let mut index = Vec::new();
        while index.len() < count {
            let (Token::Int(number), Token::Int(offset)) = (lexer.next_token(), lexer.next_token())
            else {
                break;
            };
            if let (Ok(number), Ok(offset)) = (u32::try_from(number), usize::try_from(offset)) {
                index.push((number, first.saturating_add(offset)));
            }
        }
        Ok(Some(Container { data, index }))
    }

    /// Loads every object that `table` places in `container`.
    fn open_container(
        &self,
        table: &Table,
        container: u32,
        depth: usize,
    ) -> Result<(), SyntaxError> {
        let opened = || table.opened.lock().expect("object stream lock poisoned");
        if opened().contains(&container) {
            return Ok(());
        }
        if let Some(Container { data, index }) = self.read_container(table, container, depth)? {
            let mut starts: Vec<usize> = index.iter().map(|(_, offset)| *offset).collect();
            starts.sort_unstable();
            starts.dedup();
            // Hostile files list one offset many times; it is parsed once.
            let mut parsed: HashMap<usize, Object> = HashMap::new();
            for (position, (number, offset)) in index.iter().enumerate() {
                let Some(slot) = table.find(*number) else {
                    continue;
                };
                let Location::Compressed {
                    container: owner,
                    index: stated,
                } = slot.entry.location
                else {
                    continue;
                };
                let stated = stated as usize;
                let stated_is_right = index.get(stated).is_some_and(|(found, _)| found == number);
                if owner != container || (stated_is_right && stated != position) {
                    continue;
                }
                let object = parsed.entry(*offset).or_insert_with(|| {
                    let next = starts.partition_point(|start| start <= offset);
                    let end = starts.get(next).map_or(data.len(), |end| *end);
                    Parser::new(&data[..end.min(data.len())], *offset, self.limits.max_depth)
                        .parse_object()
                        .unwrap_or_default()
                });
                // Another thread may have been faster, with the same result.
                let _ = slot.object.set(object.clone());
            }
        }
        opened().insert(container);
        Ok(())
    }

    /// Opens the security handler, if the trailer names one.
    fn open_security(
        &mut self,
        trailer: &Dict,
        password: Option<&str>,
        existing_security: Option<&Arc<Security>>,
    ) -> Result<(), SyntaxError> {
        let Some(entry) = trailer.get("Encrypt").filter(|entry| !entry.is_null()) else {
            return Ok(());
        };
        let encrypt_number = entry.as_reference().map(|id| id.number);
        if let Some(number) = encrypt_number {
            // Reports bytes that have not arrived, which the resolver below cannot.
            self.load(&self.table, number, 0)?;
        }
        let resolver = TableResolver {
            base: self,
            table: &self.table,
            depth: 0,
        };
        let dict = resolver.resolve_inside(entry, 4)?;
        let dict = dict
            .as_dict()
            .ok_or(SyntaxError::Damaged("the encryption dictionary is missing"))?;
        if password.is_none()
            && let Some(existing) = existing_security
            && existing.matches_dict(dict)
        {
            self.encrypt_number = encrypt_number;
            self.security = Some(Arc::clone(existing));
            self.table.reset(encrypt_number);
            return Ok(());
        }
        let id = resolver.resolve_inside(trailer.get("ID").unwrap_or(&Object::Null), 1)?;
        let id = id
            .as_array()
            .and_then(<[Object]>::first)
            .and_then(Object::as_string)
            .map_or(&[] as &[u8], |id| id.as_bytes());
        let security = Security::open(dict, id, password)?;
        if !permissions_are_intact(&security) {
            self.diagnostics
                .warn("the permissions were changed without the password");
        }
        self.encrypt_number = encrypt_number;
        self.security = Some(Arc::new(security));
        // Objects read so far were not decrypted.
        self.table.reset(encrypt_number);
        Ok(())
    }
}

struct Container {
    data: Vec<u8>,
    /// Object numbers and their offsets in `data`.
    index: Vec<(u32, usize)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(data: &[u8]) -> Result<File, SyntaxError> {
        File::open(Arc::from(data), &OpenOptions::default())
    }

    /// Joins objects numbered from 1 into a file with a correct table.
    fn build(objects: &[&str], trailer: &str) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (at, object) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n \n", out.len());
            out.extend(format!("{} 0 obj\n{object}\nendobj\n", at + 1).bytes());
        }
        let start = out.len();
        table += &format!("trailer\n<<{trailer}>>\nstartxref\n{start}\n%%EOF\n");
        out.extend(table.bytes());
        out
    }

    const CATALOG: &str = "<</Type/Catalog/Pages 2 0 R>>";
    const TREE: &str = "<</Type/Pages/Kids[3 0 R]/Count 1>>";
    const PAGE: &str = "<</Type/Page/Parent 2 0 R/MediaBox[0 0 9 9]/Contents 4 0 R>>";

    #[test]
    fn opens_a_sound_file_without_repair() {
        let data = build(
            &[
                CATALOG,
                TREE,
                PAGE,
                "<</Length 5 0 R>>stream\nabc\nendstream",
                "3",
            ],
            "/Root 1 0 R/Size 6",
        );
        let file = open(&data).expect("a sound file");
        assert!(!file.was_repaired());
        assert_eq!(file.version(), PdfVersion::new(1, 4));
        assert_eq!(file.object_ids().len(), 5);
        let object = file.object(ObjRef::new(4, 0));
        let stream = object.as_stream().expect("a stream");
        assert_eq!(file.stream_raw(stream), b"abc");
        assert!(file.object(ObjRef::new(99, 0)).is_null());
        assert_eq!(file.diagnostics().take(), Vec::<String>::new());
    }

    #[test]
    fn junk_before_the_header_shifts_offsets() {
        let data = build(&[CATALOG, TREE, PAGE], "/Root 1 0 R");
        let shifted = [&b"HTTP/1.1 200 OK\r\n\r\n"[..], &data].concat();
        let file = open(&shifted).expect("junk is skipped");
        assert!(!file.was_repaired());
        assert!(file.root().is_type("Catalog"));
    }

    #[test]
    fn a_wrong_offset_is_found_by_scanning() {
        let data = build(&[CATALOG, TREE, PAGE], "/Root 1 0 R");
        let text = String::from_utf8(data).expect("text");
        let at = text.find("3 0 obj").expect("page");
        let wrong = text.replace(&format!("{at:010}"), "0000000011");
        let file = open(wrong.as_bytes()).expect("opens");
        assert!(
            file.object(ObjRef::new(3, 0))
                .as_dict()
                .is_some_and(|d| d.is_type("Page"))
        );
        assert!(file.was_repaired());
    }

    #[test]
    fn every_cut_of_a_file_opens_or_fails_cleanly() {
        let data = build(&[CATALOG, TREE, PAGE], "/Root 1 0 R");
        for length in 0..data.len() {
            if let Ok(file) = open(&data[..length]) {
                assert!(file.page_index().is_ok(), "cut at {length}");
            }
        }
        // Once the page itself is there, it must be found.
        let page_end = data.windows(4).position(|w| w == b"xref").expect("table");
        let file = open(&data[..page_end]).expect("all objects are there");
        assert_eq!(file.page_count(), 1);
    }

    #[test]
    fn object_streams_load_together() {
        let inner = "1 0 2 30 3 66 ";
        let body = format!("{inner}{CATALOG:<30}{TREE:<36}<</Type/Page/Parent 2 0 R>>");
        let mut data = b"%PDF-1.5\n".to_vec();
        let container = data.len();
        let head = format!(
            "4 0 obj<</Type/ObjStm/N 3/First {}/Length {}>>stream\n",
            inner.len(),
            body.len()
        );
        data.extend(format!("{head}{body}\nendstream endobj\n").bytes());
        let table = data.len();
        let mut rows = vec![0, 0, 0, 0, 2, 0, 4, 0, 2, 0, 4, 1, 2, 0, 4, 2, 1];
        rows.extend(u16::try_from(container).expect("small").to_be_bytes());
        rows.push(0);
        data.extend_from_slice(
            b"5 0 obj<</Type/XRef/W[1 2 1]/Size 5/Root 1 0 R/Length 20>>stream\n",
        );
        data.extend(&rows);
        data.extend(format!("\nendstream endobj startxref {table}").bytes());
        let file = open(&data).expect("opens");
        assert!(!file.was_repaired(), "{:?}", file.diagnostics().take());
        assert_eq!(file.page_count(), 1);

        // The same file without its table: the scan looks into the object stream.
        let file = open(&data[..table]).expect("repairs");
        assert!(file.was_repaired());
        assert_eq!(file.page_count(), 1);
    }

    #[test]
    fn hostile_structures_end() {
        let looped = build(&["2 0 R", "1 0 R"], "/Root 1 0 R/Prev 9");
        assert!(open(&looped).is_err());
        let data = build(
            &[
                CATALOG,
                TREE,
                PAGE,
                "<</Length 4 0 R>>stream\nabc\nendstream",
            ],
            "/Root 1 0 R",
        );
        let file = open(&data).expect("opens");
        let object = file.object(ObjRef::new(4, 0));
        assert_eq!(object.as_stream().map(|s| s.data.len()), Some(3));
        assert_eq!(open(b"").err(), Some(SyntaxError::NotPdf));
        assert_eq!(open(b"just text").err(), Some(SyntaxError::NotPdf));

        // Cyclic /Encrypt dictionary and exponential /Encrypt DAG expansion must fail fast.
        let cyclic_encrypt = build(
            &[CATALOG, TREE, PAGE, "<</Filter/Standard/CF 4 0 R>>"],
            "/Root 1 0 R/Encrypt 4 0 R",
        );
        assert!(open(&cyclic_encrypt).is_err());

        let row5 = format!("[{}]", "6 0 R ".repeat(32));
        let row6 = format!("[{}]", "7 0 R ".repeat(32));
        let row7 = format!("[{}]", "8 0 R ".repeat(32));
        let dag_encrypt = build(
            &[
                CATALOG,
                TREE,
                PAGE,
                "<</Filter/Standard/CF 5 0 R>>",
                &row5,
                &row6,
                &row7,
                "[1 2 3 4]",
            ],
            "/Root 1 0 R/Encrypt 4 0 R",
        );
        assert!(open(&dag_encrypt).is_err());
    }

    #[test]
    fn partly_loaded_files_name_the_bytes_they_need() {
        let data = build(&[CATALOG, TREE, PAGE], "/Root 1 0 R");
        let mut options = OpenOptions {
            available: Some(Available::prefix(40, data.len())),
            ..OpenOptions::default()
        };
        let mut have = 40;
        for _ in 0..10 {
            match File::open(Arc::from(&data[..have]), &options) {
                Ok(file) => {
                    assert_eq!(have, data.len());
                    assert_eq!(file.page_count(), 1);
                    return;
                }
                Err(SyntaxError::MissingData { start, end }) => {
                    assert!(start == have && end <= data.len(), "{start}..{end}");
                    have = end;
                    options.available = Some(Available::prefix(have, data.len()));
                }
                Err(other) => panic!("{other}"),
            }
        }
        panic!("asked for more data ten times");
    }
}
