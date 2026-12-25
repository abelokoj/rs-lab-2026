//! The container of an XPS file: parts, content types, and relationships.

use std::collections::HashMap;

use rupdf_core::archive::{Archive, ArchiveError};
use rupdf_core::xml::Document;
use rupdf_core::{Diagnostics, Limits};

use crate::ReflowError;
use crate::fixed::uri;

/// A link from one part, or from the whole package, to another part.
#[derive(Debug, Clone)]
pub(super) struct Relationship {
    /// The meaning, as a URI.
    pub(super) kind: String,
    /// Name of the target part.
    pub(super) target: String,
}

/// Where the bytes of a part are.
#[derive(Debug, Default)]
struct Pieces {
    /// Positions and file names, in order.
    files: Vec<(u32, String)>,
    has_last: bool,
}

/// An open package. Part names ignore case and have no slash in front.
pub(super) struct Package {
    archive: Box<dyn Archive>,
    parts: HashMap<String, Pieces>,
    /// Content types by part name, then by extension.
    overrides: HashMap<String, String>,
    defaults: HashMap<String, String>,
    limit: usize,
    diagnostics: Diagnostics,
}

impl Package {
    /// Lists the parts of an archive.
    pub(super) fn new(
        archive: Box<dyn Archive>,
        limits: &Limits,
        diagnostics: &Diagnostics,
    ) -> Self {
        let mut parts: HashMap<String, Pieces> = HashMap::new();
        for file in archive.names() {
            let name = key(&uri::percent_decode(&file));
            match piece(&name) {
                Some((part, number, is_last)) => {
                    let pieces = parts.entry(part.to_owned()).or_default();
                    pieces.files.push((number, file));
                    pieces.has_last |= is_last;
                }
                None => {
                    let pieces = Pieces {
                        files: vec![(0, file)],
                        has_last: true,
                    };
                    parts.insert(name, pieces);
                }
            }
        }
        for pieces in parts.values_mut() {
            pieces.files.sort();
        }
        let mut package = Self {
            archive,
            parts,
            overrides: HashMap::new(),
            defaults: HashMap::new(),
            limit: limits.max_decoded_stream,
            diagnostics: diagnostics.clone(),
        };
        package.read_content_types();
        package
    }

    fn read_content_types(&mut self) {
        let Ok(types) = self.xml("[Content_Types].xml") else {
            self.diagnostics
                .warn("the list of content types is missing");
            return;
        };
        for entry in types.root().into_iter().flat_map(|root| root.elements()) {
            let Some(content_type) = entry.attr("ContentType") else {
                continue;
            };
            let content_type = content_type.to_ascii_lowercase();
            if let Some(extension) = entry.attr("Extension") {
                self.defaults
                    .insert(extension.to_ascii_lowercase(), content_type);
            } else if let Some(name) = entry.attr("PartName") {
                self.overrides
                    .insert(key(&uri::percent_decode(name)), content_type);
            }
        }
    }

    /// Returns the content type of a part in lower case, or an empty string.
    pub(super) fn content_type(&self, part: &str) -> &str {
        let part = key(part);
        let by_extension = || {
            let (_, extension) = part.rsplit_once('.')?;
            self.defaults.get(extension)
        };
        self.overrides
            .get(&part)
            .or_else(by_extension)
            .map_or("", String::as_str)
    }

    /// Returns the names of all parts in lower case, in no particular order.
    pub(super) fn names(&self) -> impl Iterator<Item = &str> {
        self.parts.keys().map(String::as_str)
    }

    /// Reads a part. A damaged one gives what can be read.
    pub(super) fn read(&self, part: &str) -> Result<Vec<u8>, ReflowError> {
        let pieces = self
            .parts
            .get(&key(part))
            .ok_or_else(|| ArchiveError::NotFound {
                name: part.to_owned(),
            })?;
        let is_complete = pieces.has_last
            && pieces
                .files
                .iter()
                .zip(0..)
                .all(|((number, _), expected)| *number == expected);
        if !is_complete {
            self.diagnostics.warn(format!("{part}: pieces are missing"));
        }
        let mut data = Vec::new();
        for (_, file) in &pieces.files {
            let limit = self.limit.saturating_sub(data.len());
            let bytes = match self.archive.read(file, limit) {
                Err(ArchiveError::Damaged {
                    reason, partial, ..
                }) if !partial.is_empty() => {
                    self.diagnostics.warn(format!("{part}: {reason}"));
                    partial
                }
                result => result?,
            };
            if data.is_empty() {
                data = bytes;
            } else {
                data.extend(bytes);
            }
        }
        Ok(data)
    }

    /// Reads a part as XML.
    pub(super) fn xml(&self, part: &str) -> Result<Document, ReflowError> {
        let document = Document::parse_lenient(&self.read(part)?);
        for warning in document.warnings() {
            self.diagnostics.warn(format!("{part}: {warning}"));
        }
        Ok(document)
    }

    /// Returns the relationships of a part, or those of the package if `part` is empty.
    pub(super) fn relationships(&self, part: &str) -> Vec<Relationship> {
        let (folder, file) = part.rsplit_once('/').unwrap_or(("", part));
        let name = key(&format!("{folder}/_rels/{file}.rels"));
        if !self.parts.contains_key(&name) {
            return Vec::new();
        }
        let Ok(list) = self.xml(&name) else {
            return Vec::new();
        };
        list.root()
            .into_iter()
            .flat_map(|root| root.elements())
            .filter(|entry| entry.attr("TargetMode") != Some("External"))
            .filter_map(|entry| {
                Some(Relationship {
                    kind: entry.attr("Type")?.to_owned(),
                    target: uri::resolve(part, entry.attr("Target")?)?,
                })
            })
            .collect()
    }

    /// Finds the first relationship whose kind ends with `suffix`, in any version of the standard.
    pub(super) fn related(&self, part: &str, suffix: &str) -> Option<String> {
        self.relationships(part)
            .into_iter()
            .find(|relationship| ends_with(&relationship.kind, suffix))
            .map(|relationship| relationship.target)
    }
}

fn ends_with(text: &str, suffix: &str) -> bool {
    text.len()
        .checked_sub(suffix.len())
        .and_then(|start| text.get(start..))
        .is_some_and(|end| end.eq_ignore_ascii_case(suffix))
}

fn key(part: &str) -> String {
    part.trim_start_matches('/').to_ascii_lowercase()
}

/// Splits the name of an interleaved piece, such as `page.fpage/[2].last.piece`.
fn piece(name: &str) -> Option<(&str, u32, bool)> {
    let (part, file) = name.rsplit_once('/')?;
    let (number, end) = file.strip_prefix('[')?.split_once(']')?;
    let is_last = match end {
        ".piece" => false,
        ".last.piece" => true,
        _ => return None,
    };
    Some((part, number.parse().ok()?, is_last))
}

#[cfg(test)]
mod tests {
    use rupdf_core::archive::MemoryArchive;

    use super::*;

    fn package(files: &[(&str, &str)]) -> (Package, Diagnostics) {
        let mut archive = MemoryArchive::new();
        for (name, data) in files {
            archive.insert(name, data.as_bytes());
        }
        let diagnostics = Diagnostics::new();
        let package = Package::new(Box::new(archive), &Limits::default(), &diagnostics);
        (package, diagnostics)
    }

    #[test]
    fn interleaved_parts_are_joined() {
        let (package, diagnostics) = package(&[
            ("a/B.xml/[1].last.piece", "world"),
            ("a/B.xml/[0].piece", "hello "),
            ("c/[0].piece", "x"),
            ("c/[2].last.piece", "z"),
        ]);
        let _ = diagnostics.take();
        assert_eq!(package.read("/A/b.xml").expect("a part"), b"hello world");
        assert!(diagnostics.take().is_empty());
        assert_eq!(package.read("c").expect("a part"), b"xz");
        assert_eq!(diagnostics.take(), ["c: pieces are missing"]);
        assert!(package.read("d").is_err());
    }

    #[test]
    fn relationships_and_content_types_are_found() {
        let (package, _) = package(&[
            (
                "[Content_Types].xml",
                r#"<Types><Default Extension="PNG" ContentType="image/png"/>
                <Override PartName="/a/x%20y.bin" ContentType="Font"/></Types>"#,
            ),
            (
                "a/_rels/doc.xml.rels",
                r#"<Relationships>
                <Relationship Type="http://x/Font" Target="x%20y.bin"/>
                <Relationship Type="http://x/web" Target="http://y" TargetMode="External"/>
                </Relationships>"#,
            ),
        ]);
        assert_eq!(package.content_type("a/X y.bin"), "font");
        assert_eq!(package.content_type("b/c.png"), "image/png");
        assert_eq!(package.content_type("none"), "");
        assert_eq!(
            package.related("a/doc.xml", "/font").as_deref(),
            Some("a/x y.bin")
        );
        assert_eq!(package.relationships("a/doc.xml").len(), 1);
        assert!(package.relationships("").is_empty());
    }
}
