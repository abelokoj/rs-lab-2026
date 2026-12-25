//! ZIP files that hold a document: EPUB, Office, `OpenDocument`, and HWPX.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use rupdf_core::Diagnostics;
use rupdf_core::archive::{self, Archive, ArchiveError, normalize_name};
use rupdf_core::xml::Document;

use crate::fixed::uri;
use crate::{OpenOptions, ReflowError};

/// The files of a document.
#[derive(Clone)]
pub(super) struct Package {
    pub(super) archive: Arc<dyn Archive>,
    pub(super) diagnostics: Diagnostics,
    limit: usize,
}

impl fmt::Debug for Package {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Package").finish_non_exhaustive()
    }
}

/// A reference from one part of an Office file to another (Open Packaging Conventions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Relationship {
    /// Last part of the type, such as `image`.
    pub(super) kind: String,
    /// Path of a part, or an address outside the file.
    pub(super) target: String,
    pub(super) is_external: bool,
}

/// The references of a part by their identifiers.
pub(super) type Relationships = HashMap<String, Relationship>;

impl Package {
    pub(super) fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Self, ReflowError> {
        let archive = match archive::open(data) {
            Ok(archive) => archive,
            Err(ArchiveError::Encrypted { .. }) => return Err(ReflowError::Encrypted),
            Err(error) => return Err(error.into()),
        };
        // Office wraps encrypted files, and stores its older formats, in compound files.
        if archive.contains("EncryptedPackage") {
            return Err(ReflowError::Encrypted);
        }
        let old = ["WordDocument", "Workbook", "Book", "PowerPoint Document"];
        if old.iter().any(|name| archive.contains(name)) {
            return Err(ReflowError::Unsupported(
                "binary office files from before 2007",
            ));
        }
        Ok(Self {
            archive: Arc::from(archive),
            diagnostics: options.diagnostics.clone(),
            limit: options.limits.max_decoded_stream,
        })
    }

    /// Reads a file. Those that are not there give `None` without a warning.
    pub(super) fn read(&self, path: &str) -> Option<Vec<u8>> {
        if !self.archive.contains(path) {
            return None;
        }
        self.archive.read(path, self.limit).map_or_else(
            |error| {
                self.diagnostics.warn(error.to_string());
                error.into_partial().filter(|data| !data.is_empty())
            },
            Some,
        )
    }

    /// Reads and parses an XML file.
    pub(super) fn xml(&self, path: &str) -> Option<Document> {
        let document = Document::parse_lenient(&self.read(path)?);
        if let Some(warning) = document.warnings().first() {
            self.diagnostics.warn(format!("{path}: {warning}"));
        }
        Some(document)
    }

    /// Reads the relationships of a part; an empty path stands for the whole package.
    pub(super) fn relationships(&self, part: &str) -> Relationships {
        let (folder, name) = part.rsplit_once('/').unwrap_or(("", part));
        let path = normalize_name(&format!("{folder}/_rels/{name}.rels"));
        let Some(document) = self.xml(&path) else {
            return HashMap::new();
        };
        let Some(root) = document.root() else {
            return HashMap::new();
        };
        root.elements()
            .filter(|node| node.matches("Relationship"))
            .filter_map(|node| {
                let target = node.attr("Target")?;
                let is_external = node.attr("TargetMode") == Some("External");
                let kind = node.attr("Type")?.rsplit('/').next()?;
                let target = if is_external {
                    target.to_owned()
                } else {
                    let path = uri::resolve(part, target)?;
                    match uri::split_fragment(target).1 {
                        Some(fragment) => format!("{path}#{fragment}"),
                        None => path,
                    }
                };
                let relationship = Relationship {
                    kind: kind.to_owned(),
                    target,
                    is_external,
                };
                Some((node.attr("Id")?.to_owned(), relationship))
            })
            .collect()
    }
}

/// Finds the part that a relationship of a certain kind leads to.
pub(super) fn related<'r>(relationships: &'r Relationships, kind: &str) -> Option<&'r str> {
    relationships
        .values()
        .filter(|relationship| relationship.kind == kind && !relationship.is_external)
        .map(|relationship| relationship.target.as_str())
        // The order of a map changes from run to run.
        .min()
}

/// How the first bytes of a font are scrambled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Scramble {
    /// Combined with the data by exclusive or, again and again.
    pub(super) key: Vec<u8>,
    /// Number of bytes that are scrambled.
    pub(super) length: usize,
}

/// An archive whose scrambled fonts are read in their plain form.
pub(super) struct PlainArchive {
    inner: Arc<dyn Archive>,
    /// By path in lower case.
    scrambled: HashMap<String, Scramble>,
}

impl PlainArchive {
    /// Returns the archive itself if nothing in it is scrambled.
    pub(super) fn wrap(
        inner: Arc<dyn Archive>,
        scrambled: HashMap<String, Scramble>,
    ) -> Arc<dyn Archive> {
        if scrambled.is_empty() {
            return inner;
        }
        let scrambled = scrambled
            .into_iter()
            .map(|(path, scramble)| (normalize_name(&path).to_lowercase(), scramble))
            .collect();
        Arc::new(Self { inner, scrambled })
    }
}

impl Archive for PlainArchive {
    fn names(&self) -> Vec<String> {
        self.inner.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let mut data = self.inner.read(name, limit)?;
        if let Some(scramble) = self.scrambled.get(&normalize_name(name).to_lowercase()) {
            unscramble(&mut data, scramble);
        }
        Ok(data)
    }

    fn contains(&self, name: &str) -> bool {
        self.inner.contains(name)
    }
}

pub(super) fn unscramble(data: &mut [u8], scramble: &Scramble) {
    let key = scramble.key.iter().cycle();
    for (byte, key) in data.iter_mut().take(scramble.length).zip(key) {
        *byte ^= key;
    }
}

/// Writes ZIP files for the tests of the readers.
#[cfg(test)]
pub(super) mod testing {
    use std::sync::Arc;

    use super::Package;
    use crate::OpenOptions;

    /// Builds a ZIP file whose files are stored without compression or checksums.
    pub(in crate::books) fn zip(files: &[(&str, &[u8])]) -> Arc<[u8]> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            let mut header = Vec::new();
            // Version, flags, method, time, and date.
            header.extend([20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            header.extend(crc32(data).to_le_bytes());
            header.extend((data.len() as u32).to_le_bytes());
            header.extend((data.len() as u32).to_le_bytes());
            header.extend((name.len() as u16).to_le_bytes());
            header.extend([0, 0]);
            out.extend(b"PK\x03\x04");
            out.extend(&header);
            out.extend(name.as_bytes());
            out.extend(*data);
            directory.extend(b"PK\x01\x02\x14\0");
            directory.extend(&header);
            directory.extend([0; 10]);
            directory.extend(offset.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let start = out.len() as u32;
        let count = files.len() as u16;
        out.extend(&directory);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend((directory.len() as u32).to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0, 0]);
        out.into()
    }

    fn crc32(data: &[u8]) -> u32 {
        !data.iter().fold(!0_u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ if crc & 1 == 1 { 0xEDB8_8320 } else { 0 }
            })
        })
    }

    pub(in crate::books) fn package(files: &[(&str, &[u8])]) -> Package {
        Package::open(zip(files), &OpenOptions::default()).expect("a valid package")
    }
}

#[cfg(test)]
mod tests {
    use super::testing::package;
    use super::*;

    #[test]
    fn relationships_are_resolved() {
        let package = package(&[(
            "word/_rels/document.xml.rels",
            br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="a" Type="http://x/relationships/image" Target="media/a.png"/>
            <Relationship Id="b" Type="http://x/relationships/hyperlink" Target="https://example.org/"
              TargetMode="External"/>
            <Relationship Id="c" Type="http://x/relationships/styles" Target="/styles.xml"/>
            </Relationships>"#,
        )]);
        let relationships = package.relationships("word/document.xml");
        assert_eq!(relationships["a"].target, "word/media/a.png");
        assert_eq!(relationships["a"].kind, "image");
        assert!(relationships["b"].is_external);
        assert_eq!(related(&relationships, "styles"), Some("styles.xml"));
        assert_eq!(related(&relationships, "hyperlink"), None);
        assert!(package.relationships("").is_empty());
    }

    #[test]
    fn scrambled_files_are_read_in_plain_form() {
        let package = package(&[("fonts/A.ttf", &[1 ^ 7, 2 ^ 9, 3 ^ 7, 4])]);
        let scramble = Scramble {
            key: vec![7, 9],
            length: 3,
        };
        let scrambled = HashMap::from([("fonts/a.TTF".to_owned(), scramble)]);
        let archive = PlainArchive::wrap(package.archive, scrambled);
        let data = archive.read("fonts/A.ttf", 10).expect("it exists");
        assert_eq!(data, [1, 2, 3, 4]);
    }
}
