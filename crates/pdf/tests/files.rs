//! Whole files: writing and reading them back, encrypted, damaged, and on disk.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use rupdf_pdf::syntax::write::{Garbage, StreamMode, WriteMode, replace_file, save, write};
use rupdf_pdf::syntax::{
    Access, Dict, Edit, EncryptionChange, EncryptionMethod, EncryptionSettings, File, Graft, Name,
    ObjRef, Object, OpenOptions, PdfString, Permissions, Stream, SyntaxError, WriteOptions, check,
};

/// Pages whose contents say `page N`, and a title.
fn document(pages: usize) -> File {
    let mut edit = Edit::new(&File::empty());
    for number in 0..pages {
        let contents = edit.add(Stream::new(
            Dict::new(),
            format!("page {number}").into_bytes(),
        ));
        let mut page = Dict::new();
        page.set("Contents", contents);
        edit.insert_page(number, page).expect("inserts");
    }
    let mut info = Dict::new();
    info.set("Title", PdfString::from_text("Secret title"));
    let info = edit.add(info);
    edit.set_trailer_entry("Info", Some(info.into()));
    edit.commit()
}

fn open(bytes: &[u8], password: Option<&str>) -> Result<File, SyntaxError> {
    let options = OpenOptions {
        password: password.map(Into::into),
        ..OpenOptions::default()
    };
    File::open(Arc::from(bytes), &options)
}

fn contents(file: &File, page: usize) -> Vec<u8> {
    let page = file.page(page).expect("the page exists");
    match file.get(page.dict(), "Contents") {
        Object::Stream(stream) => file.stream_bytes(&stream).data,
        _ => Vec::new(),
    }
}

fn title(file: &File) -> Option<String> {
    let info = file.get(file.trailer(), "Info");
    Some(info.as_dict()?.get("Title")?.as_string()?.to_text())
}

fn contains(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

fn encrypted(method: EncryptionMethod) -> WriteOptions {
    WriteOptions {
        encryption: EncryptionChange::Set(EncryptionSettings {
            method,
            user_password: "user".into(),
            owner_password: "owner".into(),
            permissions: Permissions::PRINT,
            plain_metadata: false,
        }),
        ..WriteOptions::default()
    }
}

const METHODS: [EncryptionMethod; 5] = [
    EncryptionMethod::Rc4Bits40,
    EncryptionMethod::Rc4Bits128,
    EncryptionMethod::Aes128,
    EncryptionMethod::Aes256,
    EncryptionMethod::Aes256Gcm,
];

#[test]
fn encryption_survives_every_way_of_writing() {
    for method in METHODS {
        for object_streams in [false, true] {
            let options = WriteOptions {
                object_streams,
                ..encrypted(method)
            };
            let bytes = write(&document(2), &options).expect("writes");
            assert!(!contains(&bytes, "Secret") && !contains(&bytes, "page 1"));
            assert_eq!(
                open(&bytes, None).err(),
                Some(SyntaxError::PasswordRequired)
            );
            let wrong = open(&bytes, Some("wrong")).err();
            assert_eq!(wrong, Some(SyntaxError::WrongPassword));

            let file = open(&bytes, Some("user")).expect("opens");
            assert!(!file.was_repaired());
            assert_eq!(file.access(), Some(Access::User));
            assert_eq!(file.permissions(), Permissions::PRINT);
            let owner = open(&bytes, Some("owner")).expect("opens");
            assert_eq!(owner.permissions(), Permissions::ALL);

            let mut edit = Edit::new(&file);
            let mut page = Dict::new();
            page.set(
                "Contents",
                edit.add(Stream::new(Dict::new(), &b"added"[..])),
            );
            edit.insert_page(2, page).expect("inserts");
            let file = edit.commit();
            for mode in [
                WriteMode::Rewrite,
                WriteMode::Incremental,
                WriteMode::Snapshot,
            ] {
                let options = WriteOptions {
                    mode,
                    ..WriteOptions::default()
                };
                let bytes = write(&file, &options).expect("writes");
                assert!(!contains(&bytes, "added"), "{method:?} {mode:?}");
                let read = open(&bytes, Some("user")).expect("opens");
                assert_eq!(title(&read).as_deref(), Some("Secret title"));
                assert_eq!(contents(&read, 1), b"page 1");
                assert_eq!(contents(&read, 2), b"added", "{method:?} {mode:?}");
            }

            let plain = WriteOptions {
                encryption: EncryptionChange::Remove,
                garbage: Garbage::Compact,
                ..WriteOptions::default()
            };
            let bytes = write(&file, &plain).expect("writes");
            let read = open(&bytes, None).expect("opens");
            assert_eq!(read.access(), None);
            assert!(contains(&bytes, "added"));
            assert_eq!(contents(&read, 0), b"page 0");
        }
    }
}

#[test]
fn metadata_can_stay_readable() {
    let mut edit = Edit::new(&document(1));
    let mut dict = Dict::new();
    dict.set("Type", Object::name("Metadata"));
    dict.set("Subtype", Object::name("XML"));
    let metadata = edit.add(Stream::new(dict, &b"<x:xmpmeta/>"[..]));
    edit.update_root(|root| root.set("Metadata", metadata));
    let mut options = encrypted(EncryptionMethod::Aes256);
    options.streams = StreamMode::Compress;
    if let EncryptionChange::Set(settings) = &mut options.encryption {
        settings.plain_metadata = true;
    }
    let bytes = write(&edit.commit(), &options).expect("writes");
    assert!(contains(&bytes, "<x:xmpmeta/>"));
    let file = open(&bytes, Some("user")).expect("opens");
    let object = file.object(metadata);
    let stream = object.as_stream().expect("the metadata");
    assert_eq!(file.stream_raw(stream), b"<x:xmpmeta/>");
    assert_eq!(contents(&file, 0), b"page 0");
}

#[test]
fn pages_move_between_encrypted_and_plain_files() {
    let bytes = write(&document(3), &encrypted(EncryptionMethod::Aes128)).expect("writes");
    let source = open(&bytes, Some("user")).expect("opens");
    let mut edit = Edit::new(&document(1));
    Graft::new(&source)
        .pages(&mut edit, &[2, 0], 0)
        .expect("copies");
    let bytes = write(&edit.commit(), &WriteOptions::default()).expect("writes");
    let file = open(&bytes, None).expect("opens");
    let all: Vec<Vec<u8>> = (0..file.page_count())
        .map(|page| contents(&file, page))
        .collect();
    assert_eq!(all, [&b"page 2"[..], b"page 0", b"page 0"]);
}

/// Reads everything there is, which must end without a panic.
fn read_all(bytes: &[u8]) {
    let Ok(file) = open(bytes, None) else {
        return;
    };
    for page in 0..file.page_count().min(20) {
        contents(&file, page);
        let _ = file.page_label(page);
    }
    let _ = file.page_byte_range(0);
    let _ = file.attachments();
    if let Ok(report) = check(&file) {
        let rewritten = write(&report.file, &WriteOptions::default()).expect("writes");
        open(&rewritten, None).expect("a mended file opens");
    }
}

#[test]
fn damaged_files_never_panic() {
    let small = document(3);
    let variants = [
        WriteOptions::default(),
        WriteOptions {
            object_streams: true,
            ..WriteOptions::default()
        },
        WriteOptions {
            linearize: true,
            ..WriteOptions::default()
        },
        WriteOptions {
            encryption: EncryptionChange::Set(EncryptionSettings::default()),
            ..WriteOptions::default()
        },
    ];
    for options in &variants {
        let bytes = write(&small, options).expect("writes");
        for length in (0..bytes.len()).step_by(37) {
            read_all(&bytes[..length]);
        }
        for at in (0..bytes.len()).step_by(11) {
            let mut damaged = bytes.clone();
            damaged[at] = damaged[at].wrapping_mul(31).wrapping_add(101);
            read_all(&damaged);
        }
    }
}

#[test]
fn a_cut_file_keeps_its_pages() {
    let bytes = write(&document(5), &WriteOptions::default()).expect("writes");
    let table = bytes.windows(5).rposition(|word| word == b"xref\n");
    // Before the last `xref`, which belongs to `startxref`, is the table itself.
    let end = table.expect("a table") - 200;
    let file = open(&bytes[..end], None).expect("opens");
    assert!(file.was_repaired());
    assert_eq!(file.page_count(), 5);
    assert_eq!(contents(&file, 4), b"page 4");
}

#[test]
fn hostile_files_end_quickly() {
    let deep = format!(
        "%PDF-1.7 1 0 obj {}{} endobj",
        "[".repeat(200_000),
        "]".repeat(200_000)
    );
    let dicts = format!("%PDF-1.7 1 0 obj {}", "<</A".repeat(200_000));
    let cases = [
        deep.as_str(),
        dicts.as_str(),
        "%PDF-1.7\nxref\n0 4294967295\ntrailer<</Size 4294967295/Prev 9/Root 1 0 R>>\nstartxref\n9\n%%EOF",
        "%PDF-1.7 1 0 obj<</Type/Catalog/Pages 1 0 R/Kids[1 0 R]>>endobj trailer<</Root 1 0 R>>",
        "%PDF-1.7 1 0 obj<</Length 1 0 R/Type/ObjStm/N 9999999999/First 0>>stream\n1 0\nendstream endobj",
        "%PDF-1.7 1 0 obj 2 0 R endobj 2 0 obj 1 0 R endobj trailer<</Root 1 0 R/Encrypt 2 0 R>>",
        "%PDF-1.7 1 0 obj<</Type/XRef/W[8 8 8]/Size 99999999999/Index[0 99999999999]/Length 0>>stream\n\nendstream endobj startxref 9",
        "%PDF-",
        "",
    ];
    for case in cases {
        read_all(case.as_bytes());
    }
}

/// A folder that disappears after the test.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rupdf-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).expect("creates a folder");
        Self(path)
    }

    fn names(&self) -> Vec<String> {
        fs::read_dir(&self.0)
            .expect("lists the folder")
            .map(|entry| {
                let name = entry.expect("reads an entry").file_name();
                name.to_string_lossy().into_owned()
            })
            .collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        // Left behind, it only takes up space in the temporary folder.
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn saving_replaces_files_with_any_name() {
    let folder = Folder::new("save");
    let name = "r\u{e9}sum\u{e9} \u{4e2d}\u{6587} \u{1f4c4}.pdf";
    let path = folder.0.join(name);
    save(&document(1), &path, &WriteOptions::default()).expect("saves");
    save(&document(2), &path, &WriteOptions::default()).expect("saves over it");
    let bytes = fs::read(&path).expect("reads");
    assert_eq!(open(&bytes, None).expect("opens").page_count(), 2);
    assert_eq!(folder.names(), [name]);
}

#[test]
fn failed_saves_leave_the_old_file() {
    let folder = Folder::new("fail");
    let path = folder.0.join("a.pdf");
    fs::write(&path, b"old").expect("writes");
    let impossible = WriteOptions {
        linearize: true,
        ..WriteOptions::default()
    };
    assert!(save(&File::empty(), &path, &impossible).is_err());
    assert_eq!(fs::read(&path).expect("reads"), b"old");
    // A folder is in the way of the new name.
    let blocked = folder.0.join("folder");
    fs::create_dir(&blocked).expect("creates a folder");
    fs::write(blocked.join("inside"), b"x").expect("writes");
    assert!(replace_file(&blocked, b"new").is_err());
    assert!(replace_file(&folder.0.join("missing").join("a.pdf"), b"new").is_err());
    let mut names = folder.names();
    names.sort();
    assert_eq!(names, ["a.pdf", "folder"]);
}

#[test]
fn references_to_missing_objects_become_null() {
    let mut edit = Edit::new(&document(1));
    edit.update_root(|root| {
        root.insert(Name::new("Gone"), ObjRef::new(900, 0).into());
    });
    let options = WriteOptions {
        garbage: Garbage::Compact,
        ..WriteOptions::default()
    };
    let bytes = write(&edit.commit(), &options).expect("writes");
    let file = open(&bytes, None).expect("opens");
    assert!(file.root().get("Gone").is_none_or(Object::is_null));
}
