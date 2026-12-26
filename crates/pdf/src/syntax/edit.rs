//! Changing a file: edits on snapshots, and a history that undoes and redoes them.

use std::sync::Arc;

use rupdf_codec::crypto::{aes256_gcm_decrypt, aes256_gcm_encrypt, random_bytes, sha256};

use super::error::SyntaxError;
use super::file::File;
use super::object::{Dict, MAX_OBJECT_NUMBER, Name, ObjRef, Object, Stream};
use super::parser::Parser;
use super::serialize::{MAX_WRITE_DEPTH, Style, write_dict, write_object};

/// Begins every saved history.
const MAGIC: &[u8; 8] = b"RuPDFh01";

const GCM_NONCE: usize = 12;

/// Changes to a file that no reader sees until they are committed.
///
/// Dropping an edit abandons it. The file it came from never changes: [`Edit::commit`] returns a
/// new snapshot, which shares every unchanged object with the old one.
///
/// # Examples
///
/// ```
/// use rupdf_pdf::syntax::{Dict, Edit, File, Object};
///
/// let file = File::empty();
/// let mut edit = Edit::new(&file);
/// let mut info = Dict::new();
/// info.set("Producer", Object::name("RuPDF"));
/// let id = edit.add(info);
/// edit.set_trailer_entry("Info", Some(id.into()));
/// let changed = edit.commit();
/// assert!(file.object(id).is_null());
/// assert!(!changed.object(id).is_null());
/// ```
#[derive(Debug, Clone)]
pub struct Edit {
    base: File,
    work: File,
    /// Where to look for unused numbers once the highest one is taken.
    gap: u32,
    kind: StepKind,
}

/// How an edit enters the history.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StepKind {
    /// A step of its own, which the user can undo.
    Named(String),
    /// A consequence of the step before it, undone together with it.
    Implicit,
}

impl Edit {
    /// Starts changing `file`.
    #[must_use]
    pub fn new(file: &File) -> Self {
        Self::with_kind(file, StepKind::Named(String::new()))
    }

    fn with_kind(file: &File, kind: StepKind) -> Self {
        Self {
            base: file.clone(),
            work: file.clone(),
            gap: 1,
            kind,
        }
    }

    /// Returns the file as changed so far.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.work
    }

    /// Returns a number that no object uses. The object stays null until it is set.
    pub fn allocate(&mut self) -> ObjRef {
        let next = self.work.next_number();
        if next > MAX_OBJECT_NUMBER {
            // The highest number is taken, perhaps on purpose. Fill the gaps below it.
            while self.gap <= MAX_OBJECT_NUMBER {
                let id = self.work.id_of(self.gap);
                self.gap += 1;
                if self.work.object(id).is_null() {
                    return ObjRef::new(id.number, 0);
                }
            }
        }
        // Past the limit, writing the file reports the error.
        self.work.reserve_numbers(next.saturating_add(1));
        ObjRef::new(next, 0)
    }

    /// Adds a new object and returns its reference.
    pub fn add(&mut self, object: impl Into<Object>) -> ObjRef {
        let id = self.allocate();
        self.set(id, object);
        id
    }

    /// Sets the object `id` names. Object 0 cannot be set.
    pub fn set(&mut self, id: ObjRef, object: impl Into<Object>) {
        if id.number > 0 {
            self.work.change(id, Some(object.into()));
        }
    }

    /// Deletes an object. References to it then read as null.
    pub fn delete(&mut self, id: ObjRef) {
        if id.number > 0 {
            self.work.change(id, None);
        }
    }

    /// Changes the dictionary, or stream dictionary, that `id` names.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::WrongObject`] if the object has no dictionary.
    pub fn update_dict(
        &mut self,
        id: ObjRef,
        change: impl FnOnce(&mut Dict),
    ) -> Result<(), SyntaxError> {
        let object = match self.work.object(id) {
            Object::Dict(mut dict) => {
                change(Arc::make_mut(&mut dict));
                Object::Dict(dict)
            }
            Object::Stream(mut stream) => {
                change(&mut Arc::make_mut(&mut stream).dict);
                Object::Stream(stream)
            }
            _ => return Err(SyntaxError::WrongObject("expected a dictionary")),
        };
        self.set(id, object);
        Ok(())
    }

    /// Changes the document catalog, creating it if it is missing.
    pub fn update_root(&mut self, change: impl FnOnce(&mut Dict)) {
        let mut root = self.work.root();
        change(&mut root);
        match self
            .work
            .trailer()
            .get("Root")
            .and_then(Object::as_reference)
        {
            Some(id) => self.set(id, root),
            None => {
                let id = self.add(root);
                self.set_trailer_entry("Root", Some(id.into()));
            }
        }
    }

    /// Sets an entry of the trailer, or removes it when `value` is `None`.
    pub fn set_trailer_entry(&mut self, key: &str, value: Option<Object>) {
        let mut trailer = self.work.trailer().clone();
        match value {
            Some(value) => trailer.set(key, value),
            None => {
                trailer.remove(key);
            }
        }
        self.work.change_trailer(trailer);
    }

    /// Finishes the edit and returns the new snapshot.
    #[must_use]
    pub fn commit(self) -> File {
        if !self.base.is_same_snapshot(&self.work) && !self.base.permissions().can_modify() {
            warn_restricted_modification(&self.work);
        }
        self.work
    }
}

pub(crate) fn warn_restricted_modification(file: &File) {
    file.diagnostics().warn(
        "document has restrictive /P permission bits disallowing modification; proceeding permissively",
    );
}

/// One state of the document, and the name of the operation that led to it.
#[derive(Debug, Clone)]
struct Step {
    name: String,
    file: File,
}

/// The snapshots of a document, for undo and redo.
#[derive(Debug, Clone)]
pub struct History {
    /// Never empty; the first step is the document before any operation.
    steps: Vec<Step>,
    position: usize,
}

impl History {
    /// Starts a history at `file`.
    #[must_use]
    pub fn new(file: File) -> Self {
        Self {
            steps: vec![Step {
                name: String::new(),
                file,
            }],
            position: 0,
        }
    }

    /// Returns the current snapshot.
    #[must_use]
    pub fn current(&self) -> &File {
        &self.steps[self.position].file
    }

    /// Starts an operation that becomes one undo step named `name`.
    #[must_use]
    pub fn begin(&self, name: impl Into<String>) -> Edit {
        Edit::with_kind(self.current(), StepKind::Named(name.into()))
    }

    /// Starts an operation that joins the current step, such as redrawing a field after its
    /// value changed. It does not discard the steps that can be redone.
    #[must_use]
    pub fn begin_implicit(&self) -> Edit {
        Edit::with_kind(self.current(), StepKind::Implicit)
    }

    /// Finishes an operation and makes its result the current snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::StaleEdit`] if the current snapshot is no longer the one the
    /// operation started from.
    pub fn commit(&mut self, edit: Edit) -> Result<&File, SyntaxError> {
        if !edit.base.is_same_snapshot(self.current()) {
            return Err(SyntaxError::StaleEdit);
        }
        if !edit.base.is_same_snapshot(&edit.work) && !edit.base.permissions().can_modify() {
            warn_restricted_modification(&edit.work);
        }
        match edit.kind {
            StepKind::Named(name) => {
                self.steps.truncate(self.position + 1);
                self.steps.push(Step {
                    name,
                    file: edit.work,
                });
                self.position += 1;
            }
            StepKind::Implicit => self.steps[self.position].file = edit.work,
        }
        Ok(self.current())
    }

    /// Returns the name of the operation that [`History::undo`] would undo.
    #[must_use]
    pub fn undo_name(&self) -> Option<&str> {
        (self.position > 0).then(|| self.steps[self.position].name.as_str())
    }

    /// Returns the name of the operation that [`History::redo`] would redo.
    #[must_use]
    pub fn redo_name(&self) -> Option<&str> {
        self.steps
            .get(self.position + 1)
            .map(|step| step.name.as_str())
    }

    /// Goes back one step, or returns `None` at the beginning.
    pub fn undo(&mut self) -> Option<&File> {
        self.position = self.position.checked_sub(1)?;
        Some(self.current())
    }

    /// Goes forward one step, or returns `None` at the end.
    pub fn redo(&mut self) -> Option<&File> {
        if self.position + 1 >= self.steps.len() {
            return None;
        }
        self.position += 1;
        Some(self.current())
    }

    /// Returns the names of all operations, oldest first, and how many of them are in effect.
    #[must_use]
    pub fn operations(&self) -> (Vec<&str>, usize) {
        let names = self.steps[1..].iter().map(|step| step.name.as_str());
        (names.collect(), self.position)
    }

    /// Saves the history, to go beside `written`, the current snapshot as written to disk.
    ///
    /// The file must keep its object numbers: write it incrementally, as a snapshot, or without
    /// compacting. The history of an encrypted file is encrypted with the file's key.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::Encryption`] if the system has no random numbers.
    pub fn save(&self, written: &[u8]) -> Result<Vec<u8>, SyntaxError> {
        // Distances from the current step: back to each earlier one, forward to each later one.
        let mut body = Vec::new();
        put_int(&mut body, self.position);
        put_int(&mut body, self.steps.len() - 1 - self.position);
        for at in (1..=self.position).rev() {
            put_bytes(&mut body, self.steps[at].name.as_bytes());
            put_difference(&mut body, &self.steps[at].file, &self.steps[at - 1].file);
        }
        for at in self.position + 1..self.steps.len() {
            put_bytes(&mut body, self.steps[at].name.as_bytes());
            put_difference(&mut body, &self.steps[at - 1].file, &self.steps[at].file);
        }

        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&sha256(written));
        match self.current().security() {
            None => {
                out.push(0);
                out.extend(body);
            }
            Some(security) => {
                let mut nonce = [0; GCM_NONCE];
                random_bytes(&mut nonce)?;
                let key = security.derived_key(MAGIC);
                out.push(1);
                out.extend_from_slice(&nonce);
                out.extend(aes256_gcm_encrypt(&key, &nonce, MAGIC, &body)?);
            }
        }
        Ok(out)
    }

    /// Restores a history saved beside `file`.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::InvalidHistory`] if `saved` is damaged or belongs to another file.
    pub fn load(file: File, saved: &[u8]) -> Result<Self, SyntaxError> {
        const DAMAGED: SyntaxError = SyntaxError::InvalidHistory("damaged data");
        let rest = saved.strip_prefix(MAGIC).ok_or(DAMAGED)?;
        let (hash, rest) = rest.split_first_chunk::<32>().ok_or(DAMAGED)?;
        if *hash != sha256(file.source()) {
            return Err(SyntaxError::InvalidHistory("it belongs to another file"));
        }
        let (encrypted, rest) = rest.split_first().ok_or(DAMAGED)?;
        let decrypted;
        let mut body = if *encrypted == 0 {
            rest
        } else {
            let security = file.security().ok_or(DAMAGED)?;
            let (nonce, rest) = rest.split_first_chunk::<GCM_NONCE>().ok_or(DAMAGED)?;
            let key = security.derived_key(MAGIC);
            decrypted = aes256_gcm_decrypt(&key, nonce, MAGIC, rest).map_err(|_| DAMAGED)?;
            &decrypted[..]
        };

        let undone = take_int(&mut body).ok_or(DAMAGED)?;
        let redone = take_int(&mut body).ok_or(DAMAGED)?;
        // Walking backwards gives each step's name together with the state before it.
        let mut steps = Vec::new();
        let mut state = file.clone();
        for _ in 0..undone {
            let name = take_text(&mut body).ok_or(DAMAGED)?;
            let before = take_difference(&mut body, &state).ok_or(DAMAGED)?;
            steps.push(Step { name, file: state });
            state = before;
        }
        steps.push(Step {
            name: String::new(),
            file: state,
        });
        steps.reverse();
        let position = steps.len() - 1;
        let mut state = file;
        for _ in 0..redone {
            let name = take_text(&mut body).ok_or(DAMAGED)?;
            state = take_difference(&mut body, &state).ok_or(DAMAGED)?;
            steps.push(Step {
                name,
                file: state.clone(),
            });
        }
        Ok(Self { steps, position })
    }
}

/// What a saved change holds.
const DELETED: u8 = 0;
const PLAIN: u8 = 1;
const STREAM: u8 = 2;

/// Writes what turns `from` into `to`.
fn put_difference(out: &mut Vec<u8>, from: &File, to: &File) {
    let mut trailer = Vec::new();
    if from.trailer() != to.trailer() {
        write_dict(&mut trailer, to.trailer(), &Style::compact());
    }
    put_bytes(out, &trailer);
    let numbers = from.changed_between(to);
    put_int(out, numbers.len());
    for number in numbers {
        let id = to.id_of(number);
        out.extend_from_slice(&number.to_le_bytes());
        out.extend_from_slice(&id.generation.to_le_bytes());
        let mut text = Vec::new();
        match to.object(id) {
            Object::Null => out.push(DELETED),
            Object::Stream(stream) => {
                out.push(STREAM);
                write_dict(&mut text, &stream.dict, &Style::compact());
                put_bytes(out, &text);
                put_bytes(out, &to.stream_raw(&stream));
            }
            object => {
                out.push(PLAIN);
                write_object(&mut text, &object, &Style::compact());
                put_bytes(out, &text);
            }
        }
    }
}

/// Reads a difference and applies it to `from`.
fn take_difference(data: &mut &[u8], from: &File) -> Option<File> {
    let mut file = from.clone();
    let trailer = take_bytes(data)?;
    if !trailer.is_empty() {
        file.change_trailer(parse_dict(trailer)?);
    }
    for _ in 0..take_int(data)? {
        let number = u32::from_le_bytes(take_array(data)?);
        let generation = u16::from_le_bytes(take_array(data)?);
        let [kind] = take_array(data)?;
        let object = match kind {
            DELETED => None,
            PLAIN => Some(Parser::new(take_bytes(data)?, 0, MAX_WRITE_DEPTH).parse_object()?),
            STREAM => {
                let mut dict = parse_dict(take_bytes(data)?)?;
                // The data was saved decrypted.
                drop_crypt_filter(&mut dict);
                Some(Stream::new(dict, take_bytes(data)?).into())
            }
            _ => return None,
        };
        file.change(ObjRef::new(number, generation), object);
    }
    Some(file)
}

fn parse_dict(text: &[u8]) -> Option<Dict> {
    let object = Parser::new(text, 0, MAX_WRITE_DEPTH).parse_object()?;
    object.as_dict().cloned()
}

/// Removes a leading `/Crypt` filter with direct entries, the only form in use.
fn drop_crypt_filter(dict: &mut Dict) {
    let is_crypt = |object: &Object| object.as_name().is_some_and(|name| *name == "Crypt");
    match dict.get("Filter").cloned() {
        Some(filter) if is_crypt(&filter) => {
            dict.remove("Filter");
            dict.remove("DecodeParms");
        }
        Some(Object::Array(filters)) if filters.first().is_some_and(is_crypt) => {
            dict.insert(Name::new("Filter"), filters[1..].to_vec().into());
            if let Some(Object::Array(params)) = dict.get("DecodeParms").cloned() {
                let rest = params.get(1..).unwrap_or_default().to_vec();
                dict.insert(Name::new("DecodeParms"), rest.into());
            }
        }
        _ => {}
    }
}

fn put_int(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u64).to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_int(out, bytes.len());
    out.extend_from_slice(bytes);
}

fn take_array<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
    let (head, tail) = data.split_first_chunk::<N>()?;
    *data = tail;
    Some(*head)
}

fn take_int(data: &mut &[u8]) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(take_array(data)?)).ok()
}

fn take_bytes<'d>(data: &mut &'d [u8]) -> Option<&'d [u8]> {
    let length = take_int(data)?;
    let (head, tail) = data.split_at_checked(length)?;
    *data = tail;
    Some(head)
}

fn take_text(data: &mut &[u8]) -> Option<String> {
    String::from_utf8(take_bytes(data)?.to_vec()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::write::{WriteMode, WriteOptions, write};
    use crate::syntax::{EncryptionChange, EncryptionSettings, OpenOptions};

    fn number(file: &File, id: ObjRef) -> Option<i64> {
        file.object(id).as_int()
    }

    #[test]
    fn snapshots_do_not_see_later_edits() {
        let first = File::empty();
        let mut edit = Edit::new(&first);
        let id = edit.add(1);
        let peek = edit.file().clone();
        edit.set(id, 2);
        let second = edit.commit();
        assert_eq!(number(&peek, id), Some(1));
        assert_eq!(number(&second, id), Some(2));
        assert!(first.object(id).is_null());
        let mut edit = Edit::new(&second);
        edit.delete(id);
        assert!(edit.commit().object(id).is_null());
        assert_eq!(number(&second, id), Some(2));
    }

    #[test]
    fn numbers_past_the_limit_fill_gaps() {
        let mut edit = Edit::new(&File::empty());
        edit.set(ObjRef::new(MAX_OBJECT_NUMBER, 0), 1);
        let (a, b) = (edit.add(5), edit.add(6));
        assert_eq!((a.number, b.number), (3, 4));
    }

    #[test]
    fn undo_redo_implicit_and_abandoned_operations() {
        let mut history = History::new(File::empty());
        let mut edit = history.begin("add");
        let id = edit.add(1);
        history.commit(edit).expect("current");

        let mut abandoned = history.begin("never");
        abandoned.set(id, 100);
        drop(abandoned);

        let mut edit = history.begin_implicit();
        edit.set(id, 10);
        history.commit(edit).expect("current");
        assert_eq!(history.operations(), (vec!["add"], 1));

        let stale = history.begin("stale");
        let mut edit = history.begin("change");
        edit.set(id, 2);
        history.commit(edit).expect("current");
        assert_eq!(history.commit(stale).err(), Some(SyntaxError::StaleEdit));

        assert_eq!(history.undo_name(), Some("change"));
        assert_eq!(history.undo().and_then(|file| number(file, id)), Some(10));
        assert_eq!(history.undo().and_then(|file| number(file, id)), None);
        assert!(history.undo().is_none());
        assert_eq!(history.redo_name(), Some("add"));
        assert_eq!(history.redo().and_then(|file| number(file, id)), Some(10));
        assert_eq!(history.redo().and_then(|file| number(file, id)), Some(2));
        assert!(history.redo().is_none());
    }

    fn round_trip(options: &WriteOptions, open: &OpenOptions) {
        let mut history = History::new(File::empty());
        let mut edit = history.begin("one");
        let id = edit.add(1);
        let mut dict = Dict::new();
        dict.set("Kind", Object::name("Note"));
        let stream = edit.add(Stream::new(dict, &b"data"[..]));
        history.commit(edit).expect("current");
        for (name, value) in [("two", 2), ("three", 3)] {
            let mut edit = history.begin(name);
            edit.set(id, value);
            history.commit(edit).expect("current");
        }
        history.undo();

        let written = write(history.current(), options).expect("writes");
        let saved = history.save(&written).expect("saves");
        let file = File::open(written.into(), open).expect("opens");
        let mut loaded = History::load(file, &saved).expect("loads");
        assert_eq!(loaded.operations(), (vec!["one", "two", "three"], 2));
        assert_eq!(number(loaded.current(), id), Some(2));
        assert_eq!(loaded.redo().and_then(|file| number(file, id)), Some(3));
        loaded.undo();
        assert_eq!(loaded.undo().and_then(|file| number(file, id)), Some(1));
        let object = loaded.current().object(stream);
        let found = object.as_stream().expect("the stream");
        assert_eq!(loaded.current().stream_raw(found), b"data");
        assert!(
            loaded
                .undo()
                .is_some_and(|file| file.object(stream).is_null())
        );

        assert!(History::load(File::empty(), &saved).is_err());
        for length in 0..saved.len() {
            assert!(History::load(loaded.current().clone(), &saved[..length]).is_err());
        }
    }

    #[test]
    fn saved_history_continues_after_reopening() {
        let options = WriteOptions {
            mode: WriteMode::Snapshot,
            ..WriteOptions::default()
        };
        round_trip(&options, &OpenOptions::default());
    }

    #[test]
    fn saved_history_of_an_encrypted_file() {
        // The snapshots of an unencrypted file are saved in the clear, so encrypt it first.
        let settings = EncryptionSettings {
            user_password: "secret".into(),
            ..EncryptionSettings::default()
        };
        let encrypt = WriteOptions {
            encryption: EncryptionChange::Set(settings),
            ..WriteOptions::default()
        };
        let open = OpenOptions {
            password: Some("secret".into()),
            ..OpenOptions::default()
        };
        let written = write(&File::empty(), &encrypt).expect("writes");
        let file = File::open(written.into(), &open).expect("opens");
        let mut history = History::new(file);
        let mut edit = history.begin("hidden name");
        edit.add(7);
        history.commit(edit).expect("current");
        let written = write(history.current(), &WriteOptions::default()).expect("writes");
        let saved = history.save(&written).expect("saves");
        assert!(!saved.windows(6).any(|word| word == b"hidden"));
        let file = File::open(written.into(), &open).expect("opens");
        let loaded = History::load(file, &saved).expect("loads");
        assert_eq!(loaded.undo_name(), Some("hidden name"));
    }

    #[test]
    fn editing_and_saving_restricted_permissions_pdf_records_non_blocking_warning() {
        use crate::syntax::Permissions;

        let settings = EncryptionSettings {
            user_password: "user".into(),
            owner_password: "owner".into(),
            permissions: Permissions::PRINT,
            ..EncryptionSettings::default()
        };
        let encrypted = write(
            &File::empty(),
            &WriteOptions {
                encryption: EncryptionChange::Set(settings),
                ..WriteOptions::default()
            },
        )
        .expect("encrypt restricted file");

        let user_file = File::open(
            encrypted.into(),
            &OpenOptions {
                password: Some("user".into()),
                ..OpenOptions::default()
            },
        )
        .expect("open with user password");
        assert!(!user_file.permissions().can_modify());
        let _ = user_file.diagnostics().take();

        // Committing a modification succeeds permissively and records a diagnostic warning.
        let mut edit = Edit::new(&user_file);
        let added = edit.add(42);
        let modified = edit.commit();
        assert_eq!(modified.object(added).as_int(), Some(42));
        let edit_warnings = modified.diagnostics().take();
        assert!(
            edit_warnings.iter().any(|w| w.contains("/P")),
            "expected restrictive /P diagnostic warning on edit, got {edit_warnings:?}"
        );

        // Writing the modified restricted file also succeeds permissively and records a warning.
        let saved_bytes = write(&modified, &WriteOptions::default()).expect("permissive save");
        assert!(!saved_bytes.is_empty());
        let write_warnings = modified.diagnostics().take();
        assert!(
            write_warnings.iter().any(|w| w.contains("/P")),
            "expected restrictive /P diagnostic warning on write, got {write_warnings:?}"
        );
    }
}
