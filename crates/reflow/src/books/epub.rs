//! EPUB 2 and 3.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rupdf_codec::crypto::{sha1, sha256};
use rupdf_core::archive::{Archive, ArchiveError, normalize_name};
use rupdf_core::xml::{Document, Node, escape_attribute};
use rupdf_core::{DocumentFormat, natural_cmp};
use rupdf_display::{MetadataKey, PagedDocument};

use super::PageProgression;
use super::markup::{self, address, number, squeeze};
use super::package::{Package, PlainArchive, Scramble};
use crate::fixed::uri;
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry, decode_html};
use crate::{OpenOptions, ReflowError};

/// Points in a CSS pixel.
const PIXEL: f32 = 0.75;
/// Size of fixed-layout pages that do not say how large they are, in pixels.
const FIXED_PAGE: (f32, f32) = (600.0, 800.0);
/// Deepest nesting of a table of contents.
const MAX_TOC_DEPTH: usize = 32;
/// Most entries that a table of contents or page list may have.
const MAX_TOC_ENTRIES: usize = 200_000;
/// Longest chain of replacements for a file that no reader can show.
const MAX_FALLBACKS: usize = 16;

/// Opens an EPUB book.
///
/// Fonts scrambled as the IDPF or Adobe describe are used in their plain form.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if the text is encrypted, and fails if the file is not a
/// ZIP archive or has no list of its chapters.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let fingerprint = sha256(&data);
    let package = Package::open(data, options)?;
    let publication = Publication::read(&package)?;
    let scrambled = read_encryption(&package, &publication)?;
    let archive = PlainArchive::wrap(Arc::clone(&package.archive), scrambled);
    let limit = options.limits.max_decoded_stream;
    let mut builder = Book::builder(DocumentFormat::Epub)
        .source_fingerprint(fingerprint)
        .toc(publication.contents(&package))
        .page_list(publication.page_list(&package))
        .chapters(publication.chapters(&package, &archive, limit))
        .resources(archive);
    for (key, value) in &publication.metadata {
        builder = builder.metadata(*key, value.clone());
    }
    Ok(Arc::new(builder.build(options)))
}

/// Returns the direction in which the pages are turned.
///
/// # Errors
///
/// Fails if the file is not an EPUB book.
pub fn page_progression(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<PageProgression, ReflowError> {
    let package = Package::open(data, options)?;
    Ok(Publication::read(&package)?.progression)
}

/// A file listed in the package document.
#[derive(Debug, Clone, Default)]
struct Item {
    /// Path in the archive.
    path: String,
    media_type: String,
    properties: String,
    fallback: Option<String>,
}

impl Item {
    fn has_property(&self, name: &str) -> bool {
        self.properties
            .split_whitespace()
            .any(|property| property == name)
    }

    fn is_page(&self) -> bool {
        matches!(
            self.media_type.as_str(),
            "application/xhtml+xml"
                | "text/html"
                | "application/x-dtbook+xml"
                | "text/x-oeb1-document"
        )
    }

    fn is_image(&self) -> bool {
        self.media_type.starts_with("image/")
    }
}

/// A chapter in reading order.
#[derive(Debug)]
struct SpineItem {
    item: Item,
    is_fixed: bool,
}

/// What the package document says.
#[derive(Debug)]
struct Publication {
    items: HashMap<String, Item>,
    spine: Vec<SpineItem>,
    metadata: Vec<(MetadataKey, String)>,
    /// All identifiers, the main one first.
    identifiers: Vec<String>,
    cover: Option<Item>,
    /// Identifier of the EPUB 2 table of contents.
    ncx: Option<String>,
    /// Places such as the cover and the start of the text, from an EPUB 2 book.
    guide: Vec<TocEntry>,
    progression: PageProgression,
}

impl Publication {
    fn read(package: &Package) -> Result<Self, ReflowError> {
        let path = package_path(package).ok_or(ReflowError::Corrupt(
            "the EPUB book has no package document",
        ))?;
        let document = package
            .xml(&path)
            .ok_or(ReflowError::Corrupt("unreadable package document"))?;
        let root = document
            .root()
            .ok_or(ReflowError::Corrupt("empty package document"))?;
        let resolve = |reference: &str| uri::resolve(&path, reference);

        let mut items = HashMap::new();
        for node in root.child("manifest").into_iter().flat_map(Node::elements) {
            let (Some(id), Some(href)) = (node.attr("id"), node.attr("href")) else {
                continue;
            };
            let Some(path) = resolve(href) else {
                continue;
            };
            let item = Item {
                media_type: media_type(node.attr("media-type").unwrap_or_default(), &path),
                path,
                properties: node.attr("properties").unwrap_or_default().to_owned(),
                fallback: node.attr("fallback").map(str::to_owned),
            };
            items.entry(id.to_owned()).or_insert(item);
        }

        let metadata_node = root.child("metadata");
        let metadata_nodes: Vec<Node<'_>> = metadata_node
            .into_iter()
            .flat_map(Node::descendants)
            .filter(|node| node.is_element())
            .collect();
        let is_fixed = has_fixed_layout(&metadata_nodes, package);

        let spine_node = root.child("spine");
        let mut spine = Vec::new();
        for node in spine_node.into_iter().flat_map(Node::elements) {
            let Some(item) = node.attr("idref").and_then(|id| items.get(id)) else {
                continue;
            };
            let properties = node.attr("properties").unwrap_or_default();
            let is_fixed = if properties.contains("rendition:layout-pre-paginated") {
                true
            } else {
                is_fixed && !properties.contains("rendition:layout-reflowable")
            };
            spine.push(SpineItem {
                item: with_fallback(item, &items),
                is_fixed,
            });
        }
        if spine.is_empty() {
            package
                .diagnostics
                .warn("the EPUB book does not say in which order it is read");
            let mut pages: Vec<&Item> = items
                .values()
                .filter(|item| item.is_page() && !item.has_property("nav"))
                .collect();
            pages.sort_by(|a, b| natural_cmp(&a.path, &b.path).then_with(|| a.path.cmp(&b.path)));
            spine.extend(pages.into_iter().map(|item| SpineItem {
                item: item.clone(),
                is_fixed,
            }));
        }
        if spine.is_empty() {
            return Err(ReflowError::Corrupt("the EPUB book has no chapters"));
        }

        let cover_id = metadata_nodes
            .iter()
            .find(|node| node.matches("meta") && node.attr("name") == Some("cover"))
            .and_then(|node| node.attr("content"));
        let cover = items
            .values()
            .filter(|item| item.has_property("cover-image"))
            .min_by_key(|item| &item.path)
            .or_else(|| items.get(cover_id?))
            .filter(|item| item.is_image())
            .cloned();
        let guide = root
            .child("guide")
            .into_iter()
            .flat_map(Node::elements)
            .filter_map(|node| {
                let title = node.attr("title").or_else(|| node.attr("type"))?;
                Some(TocEntry::new(
                    squeeze(title),
                    link(&path, node.attr("href")?),
                ))
            })
            .collect();
        let progression = spine_node.and_then(|node| node.attr("page-progression-direction"));
        Ok(Self {
            metadata: read_metadata(root, &metadata_nodes),
            identifiers: read_identifiers(root, &metadata_nodes),
            ncx: spine_node
                .and_then(|node| node.attr("toc"))
                .map(str::to_owned),
            progression: if progression == Some("rtl") {
                PageProgression::RightToLeft
            } else {
                PageProgression::LeftToRight
            },
            items,
            spine,
            cover,
            guide,
        })
    }

    fn chapters(
        &self,
        package: &Package,
        archive: &Arc<dyn Archive>,
        limit: usize,
    ) -> Vec<Chapter> {
        let mut chapters = Vec::with_capacity(self.spine.len() + 1);
        if let Some(cover) = self
            .cover
            .as_ref()
            .filter(|cover| !self.shows(package, cover))
        {
            chapters.push(image_chapter(&cover.path, "cover", None));
        }
        let mut seen = HashSet::new();
        for SpineItem { item, is_fixed } in &self.spine {
            if !seen.insert(item.path.as_str()) {
                continue;
            }
            if item.is_image() {
                let size = is_fixed.then(|| {
                    let data = package.read(&item.path).unwrap_or_default();
                    svg_size(&data).unwrap_or(FIXED_PAGE)
                });
                chapters.push(image_chapter(&item.path, "", size));
                continue;
            }
            let (archive, path, is_fixed) = (Arc::clone(archive), item.path.clone(), *is_fixed);
            chapters.push(Chapter::deferred(item.path.clone(), move || {
                let data = match archive.read(&path, limit) {
                    Err(ArchiveError::Damaged { partial, .. }) if !partial.is_empty() => partial,
                    result => result?,
                };
                let mut source = HtmlSource::xhtml(decode_html(&data), path.clone());
                if is_fixed {
                    let (width, height) = viewport(&source.html).unwrap_or(FIXED_PAGE);
                    source.page = PageSizing::Fixed {
                        width: width * PIXEL,
                        height: height * PIXEL,
                    };
                }
                Ok(source)
            }));
        }
        chapters
    }

    /// Whether the cover image is in one of the first chapters.
    fn shows(&self, package: &Package, cover: &Item) -> bool {
        let name = cover.path.rsplit('/').next().unwrap_or(&cover.path);
        self.spine.iter().take(2).any(|spine| {
            spine.item.path == cover.path || {
                let text = package.read(&spine.item.path).unwrap_or_default();
                let text = decode_html(&text);
                text.contains(name) || uri::percent_decode(&text).contains(name)
            }
        })
    }

    /// Returns the table of contents: that of EPUB 3, that of EPUB 2, or a list of landmarks.
    fn contents(&self, package: &Package) -> Vec<TocEntry> {
        let navigation = self.navigation(package);
        let from_navigation = |kind| {
            let (path, document) = navigation.as_ref()?;
            let list = find_navigation(document, kind)?.find("ol")?;
            let mut left = MAX_TOC_ENTRIES;
            Some(navigation_entries(list, path, 0, &mut left)).filter(|list| !list.is_empty())
        };
        from_navigation("toc")
            .or_else(|| {
                let (path, document) = self.control_file(package)?;
                let map = document.root()?.find("navMap")?;
                let mut left = MAX_TOC_ENTRIES;
                Some(control_entries(map, &path, 0, &mut left)).filter(|list| !list.is_empty())
            })
            .or_else(|| from_navigation("landmarks"))
            .unwrap_or_else(|| self.guide.clone())
    }

    /// Returns the page numbers of the printed edition.
    fn page_list(&self, package: &Package) -> Vec<(String, String)> {
        if let Some((path, document)) = self.navigation(package)
            && let Some(list) = find_navigation(&document, "page-list")
        {
            return list
                .find_all("a")
                .take(MAX_TOC_ENTRIES)
                .filter_map(|node| Some((squeeze(&node.text()), link(&path, node.attr("href")?))))
                .collect();
        }
        let Some((path, document)) = self.control_file(package) else {
            return Vec::new();
        };
        let Some(list) = document.root().and_then(|root| root.find("pageList")) else {
            return Vec::new();
        };
        list.find_all("pageTarget")
            .take(MAX_TOC_ENTRIES)
            .filter_map(|node| {
                let label = squeeze(&node.child("navLabel")?.text());
                let label = if label.is_empty() {
                    node.attr("value")?.to_owned()
                } else {
                    label
                };
                Some((label, link(&path, node.child("content")?.attr("src")?)))
            })
            .collect()
    }

    /// Reads the EPUB 3 navigation document.
    fn navigation(&self, package: &Package) -> Option<(String, Document)> {
        let item = self
            .items
            .values()
            .filter(|item| item.has_property("nav"))
            .min_by_key(|item| &item.path)?;
        Some((item.path.clone(), package.xml(&item.path)?))
    }

    /// Reads the EPUB 2 navigation control file.
    fn control_file(&self, package: &Package) -> Option<(String, Document)> {
        let item = self
            .ncx
            .as_ref()
            .and_then(|id| self.items.get(id))
            .or_else(|| {
                self.items
                    .values()
                    .filter(|item| item.media_type == "application/x-dtbncx+xml")
                    .min_by_key(|item| &item.path)
            })?;
        Some((item.path.clone(), package.xml(&item.path)?))
    }
}

/// Finds the package document through the container file, or else by its name.
fn package_path(package: &Package) -> Option<String> {
    let container = package.xml("META-INF/container.xml");
    let root_files: Vec<Node<'_>> = container
        .iter()
        .flat_map(|document| document.document_node().descendants())
        .filter(|node| node.matches("rootfile"))
        .collect();
    let is_package =
        |node: &&Node<'_>| node.attr("media-type") == Some("application/oebps-package+xml");
    root_files
        .iter()
        .find(is_package)
        .or_else(|| root_files.first())
        .and_then(|node| node.attr("full-path"))
        .map(|path| normalize_name(&uri::percent_decode(path)))
        .filter(|path| package.archive.contains(path))
        .or_else(|| {
            let names = package.archive.names();
            names
                .into_iter()
                .filter(|name| name.to_ascii_lowercase().ends_with(".opf"))
                .min_by_key(String::len)
        })
}

/// Corrects missing and common wrong media types by the name of the file.
fn media_type(declared: &str, path: &str) -> String {
    let declared = declared.trim().to_ascii_lowercase();
    if !matches!(
        declared.as_str(),
        "" | "text/xml" | "application/xml" | "application/octet-stream"
    ) {
        return declared;
    }
    let extension = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "xhtml" | "html" | "htm" | "xht" | "xml" => "application/xhtml+xml".to_owned(),
        "svg" => "image/svg+xml".to_owned(),
        "jpg" | "jpeg" | "png" | "gif" | "webp" => format!("image/{extension}"),
        "ncx" => "application/x-dtbncx+xml".to_owned(),
        _ => declared,
    }
}

/// Replaces a file that is neither a page nor an image by its fallback.
fn with_fallback(item: &Item, items: &HashMap<String, Item>) -> Item {
    let mut found = item;
    for _ in 0..MAX_FALLBACKS {
        if found.is_page() || found.media_type == "image/svg+xml" {
            return found.clone();
        }
        match found.fallback.as_ref().and_then(|id| items.get(id)) {
            Some(next) => found = next,
            None => break,
        }
    }
    item.clone()
}

/// Whether the whole book has a fixed layout, as EPUB 3, Apple, or Amazon say it.
fn has_fixed_layout(metadata: &[Node<'_>], package: &Package) -> bool {
    let says_so = metadata
        .iter()
        .filter(|node| node.matches("meta"))
        .any(|node| {
            node.attr("property") == Some("rendition:layout")
                && node.text().trim() == "pre-paginated"
                || node.attr("name") == Some("fixed-layout") && node.attr("content") == Some("true")
        });
    says_so
        || package
            .xml("META-INF/com.apple.ibooks.display-options.xml")
            .is_some_and(|document| {
                document.document_node().find_all("option").any(|node| {
                    node.attr("name") == Some("fixed-layout") && node.text().trim() == "true"
                })
            })
}

fn read_metadata(root: Node<'_>, nodes: &[Node<'_>]) -> Vec<(MetadataKey, String)> {
    let all = |name: &str| -> Vec<String> {
        nodes
            .iter()
            .filter(|node| node.matches(name))
            .map(|node| squeeze(&node.text()))
            .filter(|text| !text.is_empty())
            .collect()
    };
    let first = |name: &str| all(name).into_iter().next();
    let property = |name: &str| {
        let node = nodes
            .iter()
            .find(|node| node.matches("meta") && node.attr("property") == Some(name))?;
        Some(squeeze(&node.text()))
    };
    // EPUB 2 marks the kind of a date with an attribute.
    let event = |name: &str| {
        let node = nodes.iter().find(|node| {
            let event = node.attributes().find(|own| own.local_name() == "event");
            node.matches("date") && event.is_some_and(|event| event.value() == name)
        })?;
        Some(squeeze(&node.text()))
    };
    let version = root.attr("version").unwrap_or("2.0");
    let creators = all("creator");
    let values = [
        (MetadataKey::Format, Some(format!("EPUB {version}"))),
        (MetadataKey::Title, first("title")),
        (
            MetadataKey::Author,
            (!creators.is_empty()).then(|| creators.join(", ")),
        ),
        (MetadataKey::Subject, first("description")),
        (
            MetadataKey::Keywords,
            Some(all("subject").join(", ")).filter(|text| !text.is_empty()),
        ),
        (MetadataKey::Language, first("language")),
        (
            MetadataKey::Creator,
            nodes
                .iter()
                .find(|node| node.matches("meta") && node.attr("name") == Some("generator"))
                .and_then(|node| node.attr("content"))
                .map(str::to_owned),
        ),
        (
            MetadataKey::CreationDate,
            event("creation")
                .or_else(|| event("publication"))
                .or_else(|| first("date")),
        ),
        (
            MetadataKey::ModificationDate,
            property("dcterms:modified").or_else(|| event("modification")),
        ),
    ];
    values
        .into_iter()
        .filter_map(|(key, value)| Some((key, value?)))
        .collect()
}

fn read_identifiers(root: Node<'_>, nodes: &[Node<'_>]) -> Vec<String> {
    let main = root.attr("unique-identifier");
    let mut identifiers: Vec<(bool, String)> = nodes
        .iter()
        .filter(|node| node.matches("identifier"))
        .map(|node| (main.is_none() || node.attr("id") != main, node.text()))
        .collect();
    identifiers.sort_by_key(|(is_other, _)| *is_other);
    identifiers.into_iter().map(|(_, text)| text).collect()
}

/// Finds the scrambled fonts, and refuses books whose text is encrypted.
fn read_encryption(
    package: &Package,
    publication: &Publication,
) -> Result<HashMap<String, Scramble>, ReflowError> {
    let mut scrambled = HashMap::new();
    let Some(document) = package.xml("META-INF/encryption.xml") else {
        return Ok(scrambled);
    };
    let pages: HashSet<String> = publication
        .spine
        .iter()
        .map(|spine| spine.item.path.to_lowercase())
        .collect();
    for data in document.document_node().find_all("EncryptedData") {
        let algorithm = data
            .child("EncryptionMethod")
            .and_then(|node| node.attr("Algorithm"))
            .unwrap_or_default();
        let Some(path) = data
            .find("CipherReference")
            .and_then(|node| uri::resolve("", node.attr("URI")?))
        else {
            continue;
        };
        let scramble = match algorithm {
            "http://www.idpf.org/2008/embedding" => publication
                .identifiers
                .first()
                .map(|identifier| idpf_scramble(identifier)),
            "http://ns.adobe.com/pdf/enc#RC" => publication
                .identifiers
                .iter()
                .find_map(|identifier| adobe_scramble(identifier)),
            _ if pages.contains(&path.to_lowercase()) => return Err(ReflowError::Encrypted),
            _ => None,
        };
        match scramble {
            Some(scramble) => {
                scrambled.insert(path, scramble);
            }
            None => package
                .diagnostics
                .warn(format!("{path} is encrypted and left out")),
        }
    }
    Ok(scrambled)
}

/// The key is the digest of the identifier of the book without white space.
fn idpf_scramble(identifier: &str) -> Scramble {
    let identifier: String = identifier
        .chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n'))
        .collect();
    Scramble {
        key: sha1(identifier.as_bytes()).to_vec(),
        length: 1040,
    }
}

/// The key is the 16 bytes of a UUID.
fn adobe_scramble(identifier: &str) -> Option<Scramble> {
    let identifier = identifier.trim();
    let uuid = identifier.rsplit(':').next()?;
    let digits: Vec<u8> = uuid
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_digit(16).and_then(|digit| u8::try_from(digit).ok()))
        .collect::<Option<_>>()?;
    if digits.len() != 32 {
        return None;
    }
    Some(Scramble {
        key: digits
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0] << 4 | pair[1])
            .collect(),
        length: 1024,
    })
}

/// Makes a chapter that shows one image, of a fixed size in pixels or as large as fits.
fn image_chapter(path: &str, title: &str, size: Option<(f32, f32)>) -> Chapter {
    let style = if size.is_some() {
        "display:block;width:100%;height:100%"
    } else {
        "max-width:100%;max-height:100%"
    };
    let content = format!(
        "<div style=\"text-align:center\"><img src=\"{}\" alt=\"{}\" style=\"{style}\"/></div>",
        escape_attribute(&address(path)),
        escape_attribute(title),
    );
    let mut source = HtmlSource::xhtml(markup::document(title, None, "", &content), path);
    if let Some((width, height)) = size {
        source.page = PageSizing::Fixed {
            width: width * PIXEL,
            height: height * PIXEL,
        };
    }
    source.into()
}

/// Returns the size of an SVG drawing in pixels.
fn svg_size(data: &[u8]) -> Option<(f32, f32)> {
    let document = Document::parse_lenient(data);
    let root = document.root().filter(|root| root.matches("svg"))?;
    let side = |name: &str| markup::length(root.attr(name)?).map(|points| points / PIXEL);
    let size = side("width").zip(side("height")).or_else(|| {
        let numbers: Vec<f32> = root
            .attr("viewBox")?
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter_map(number)
            .collect();
        Some((*numbers.get(2)?, *numbers.get(3)?))
    })?;
    (size.0 > 0.0 && size.1 > 0.0).then_some(size)
}

/// Reads the size of a fixed-layout page in pixels from its `viewport`, or from an SVG drawing
/// that fills it.
fn viewport(html: &str) -> Option<(f32, f32)> {
    let document = Document::parse_lenient(html.as_bytes());
    let top = document.document_node();
    let content = top
        .find_all("meta")
        .find(|node| node.attr("name") == Some("viewport"))
        .and_then(|node| node.attr("content"));
    let Some(content) = content else {
        let svg = top.find("svg")?;
        return svg_size(svg.to_xml().as_bytes());
    };
    let side = |name: &str| {
        content
            .split([',', ';'])
            .filter_map(|part| part.split_once('='))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .and_then(|(_, value)| number(value))
            .filter(|side| *side > 0.0)
    };
    side("width").zip(side("height"))
}

/// Turns a reference in the file `base` into one that works from everywhere.
fn link(base: &str, reference: &str) -> String {
    let Some(path) = uri::resolve(base, reference) else {
        return reference.trim().to_owned();
    };
    let mut out = address(&path);
    if let Some(fragment) = uri::split_fragment(reference).1 {
        out.push('#');
        out.push_str(fragment.trim());
    }
    out
}

/// Finds the `nav` element of a kind such as `toc`.
fn find_navigation<'doc>(document: &'doc Document, kind: &str) -> Option<Node<'doc>> {
    document.document_node().find_all("nav").find(|node| {
        node.attributes().any(|attribute| {
            attribute.local_name() == "type"
                && attribute.value().split_whitespace().any(|own| own == kind)
        })
    })
}

/// Reads an `ol` element of a navigation document.
fn navigation_entries(list: Node<'_>, base: &str, depth: usize, left: &mut usize) -> Vec<TocEntry> {
    let mut entries = Vec::new();
    if depth >= MAX_TOC_DEPTH {
        return entries;
    }
    for item in list.elements().filter(|node| node.matches("li")) {
        if *left == 0 {
            break;
        }
        *left -= 1;
        let label = item
            .elements()
            .find(|node| !node.matches("ol"))
            .map(|node| {
                let anchor = if node.matches("a") {
                    Some(node)
                } else {
                    node.find("a")
                };
                (
                    squeeze(&node.text()),
                    anchor.and_then(|node| node.attr("href")),
                )
            });
        let (title, href) = label.unwrap_or_default();
        let children = item
            .child("ol")
            .map(|list| navigation_entries(list, base, depth + 1, left))
            .unwrap_or_default();
        entries.push(TocEntry {
            title,
            href: href.map(|href| link(base, href)),
            collapsed: depth > 0,
            children,
        });
    }
    entries
}

/// Reads the `navPoint` elements of an EPUB 2 table of contents.
fn control_entries(parent: Node<'_>, base: &str, depth: usize, left: &mut usize) -> Vec<TocEntry> {
    let mut entries = Vec::new();
    if depth >= MAX_TOC_DEPTH {
        return entries;
    }
    for point in parent.elements().filter(|node| node.matches("navPoint")) {
        if *left == 0 {
            break;
        }
        *left -= 1;
        entries.push(TocEntry {
            title: point
                .child("navLabel")
                .map(|label| squeeze(&label.text()))
                .unwrap_or_default(),
            href: point
                .child("content")
                .and_then(|content| content.attr("src"))
                .map(|href| link(base, href)),
            collapsed: depth > 0,
            children: control_entries(point, base, depth + 1, left),
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::super::package::testing::{package, zip};
    use super::super::package::unscramble;
    use super::*;

    const CONTAINER: &[u8] =
        br#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
        <rootfiles><rootfile full-path="OPS/book.opf" media-type="application/oebps-package+xml"/>
        </rootfiles></container>"#;

    fn opf(metadata: &str, manifest: &str, spine: &str) -> String {
        format!(
            r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
            <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
            <dc:identifier id="id">urn:uuid:00112233-4455-6677-8899-aabbccddeeff</dc:identifier>
            <dc:title>A  book</dc:title><dc:creator>Ann</dc:creator><dc:creator>Bob</dc:creator>
            <dc:language>ar</dc:language>{metadata}</metadata>
            <manifest>{manifest}</manifest>{spine}</package>"#
        )
    }

    const MANIFEST: &str = r#"<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
        <item id="a" href="text/a.xhtml" media-type="application/xhtml+xml"/>
        <item id="b" href="b.svg" media-type="image/svg+xml"/>
        <item id="c" href="c.xyz" media-type="x/y" fallback="a"/>
        <item id="i" href="cover.png" media-type="image/png" properties="cover-image"/>"#;
    const SPINE: &str = r#"<spine page-progression-direction="rtl"><itemref idref="a"/><itemref idref="b"/></spine>"#;

    fn publication(package: &Package) -> Publication {
        Publication::read(package).expect("a readable book")
    }

    #[test]
    fn the_package_document_is_read() {
        let opf = opf("", MANIFEST, SPINE);
        let nav = br##"<html xmlns:epub="e"><nav epub:type="toc"><ol><li><a href="text/a.xhtml#x">One</a>
            <ol><li><span>Two</span></li></ol></li></ol></nav>
            <nav epub:type="page-list"><ol><li><a href="text/a.xhtml#p">iv</a></li></ol></nav></html>"##;
        let package = package(&[
            ("META-INF/container.xml", CONTAINER),
            ("OPS/book.opf", opf.as_bytes()),
            ("OPS/nav.xhtml", nav),
            ("OPS/text/a.xhtml", b"<html><body>x</body></html>"),
        ]);
        let book = publication(&package);
        assert_eq!(book.progression, PageProgression::RightToLeft);
        assert!(
            book.metadata
                .contains(&(MetadataKey::Title, "A book".to_owned()))
        );
        assert!(
            book.metadata
                .contains(&(MetadataKey::Author, "Ann, Bob".to_owned()))
        );
        let toc = book.contents(&package);
        assert_eq!(toc[0].title, "One");
        assert_eq!(toc[0].href.as_deref(), Some("/OPS/text/a.xhtml#x"));
        assert_eq!(toc[0].children[0].title, "Two");
        assert_eq!(toc[0].children[0].href, None);
        let labels = book.page_list(&package);
        assert_eq!(
            labels,
            [("iv".to_owned(), "/OPS/text/a.xhtml#p".to_owned())]
        );
        // The cover is not in the first chapters, so it gets a page of its own.
        let chapters = book.chapters(&package, &package.archive, 1000);
        let bases: Vec<&str> = chapters.iter().map(Chapter::base).collect();
        assert_eq!(bases, ["OPS/cover.png", "OPS/text/a.xhtml", "OPS/b.svg"]);
    }

    #[test]
    fn epub_2_contents_are_read() {
        let manifest = r#"<item id="n" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
            <item id="a" href="a.html" media-type="application/xhtml+xml"/>"#;
        let opf = opf(
            "",
            manifest,
            r#"<spine toc="n"><itemref idref="a"/></spine>"#,
        );
        let ncx = br##"<ncx><navMap><navPoint><navLabel><text>One</text></navLabel><content src="a.html"/>
            <navPoint><navLabel><text>Two</text></navLabel><content src="a.html#2"/></navPoint>
            </navPoint></navMap></ncx>"##;
        let package = package(&[
            ("META-INF/container.xml", CONTAINER),
            ("OPS/book.opf", opf.as_bytes()),
            ("OPS/toc.ncx", ncx),
        ]);
        let toc = publication(&package).contents(&package);
        assert_eq!(toc[0].children[0].href.as_deref(), Some("/OPS/a.html#2"));
    }

    fn encrypted(algorithm: &str, path: &str) -> Vec<u8> {
        format!(
            r#"<encryption><EncryptedData><EncryptionMethod Algorithm="{algorithm}"/>
            <CipherData><CipherReference URI="{path}"/></CipherData></EncryptedData></encryption>"#
        )
        .into_bytes()
    }

    #[test]
    fn scrambled_fonts_are_told_from_encrypted_text() {
        let opf = opf("", MANIFEST, SPINE);
        let open_with = |encryption: &[u8]| {
            let package = package(&[
                ("META-INF/container.xml", CONTAINER),
                ("META-INF/encryption.xml", encryption),
                ("OPS/book.opf", opf.as_bytes()),
            ]);
            read_encryption(&package, &publication(&package))
        };
        let fonts = open_with(&encrypted("http://ns.adobe.com/pdf/enc#RC", "OPS/f.otf"))
            .expect("fonts may be scrambled");
        let scramble = &fonts["OPS/f.otf"];
        assert_eq!(scramble.key[..3], [0x00, 0x11, 0x22]);
        let mut data = vec![0; 1030];
        unscramble(&mut data, scramble);
        assert_eq!((data[17], data[1023], data[1024]), (0x11, 0xff, 0));
        let fonts = open_with(&encrypted(
            "http://www.idpf.org/2008/embedding",
            "OPS/f.otf",
        ))
        .expect("fonts may be scrambled");
        assert_eq!(fonts["OPS/f.otf"].key.len(), 20);
        let result = open_with(&encrypted(
            "http://www.w3.org/2001/04/xmlenc#aes256-cbc",
            "OPS/text/a.xhtml",
        ));
        assert!(matches!(result, Err(ReflowError::Encrypted)));
    }

    #[test]
    fn fixed_pages_have_their_own_size() {
        assert_eq!(
            viewport(
                r#"<html><head><meta name="viewport" content="width=1200, height=900px"/></head></html>"#
            ),
            Some((1200.0, 900.0))
        );
        assert_eq!(
            viewport(r#"<html><svg viewBox="0 0 30 40"/></html>"#),
            Some((30.0, 40.0))
        );
        assert_eq!(viewport("<html/>"), None);
    }

    #[test]
    fn a_book_opens() {
        let opf = opf("", MANIFEST, SPINE);
        let file = zip(&[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", CONTAINER),
            ("OPS/book.opf", opf.as_bytes()),
            ("OPS/text/a.xhtml", b"<html><body>cover.png</body></html>"),
            (
                "OPS/b.svg",
                b"<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'/>",
            ),
        ]);
        let options = OpenOptions::default();
        let book = open(Arc::clone(&file), &options).expect("it opens");
        assert_eq!(book.metadata(MetadataKey::Language).as_deref(), Some("ar"));
        assert_eq!(
            book.metadata(MetadataKey::Format).as_deref(),
            Some("EPUB 3.0")
        );
        assert_eq!(
            page_progression(file, &options).expect("it is a book"),
            PageProgression::RightToLeft
        );
        assert!(open(zip(&[("a.txt", b"x")]), &options).is_err());
    }

    #[test]
    fn epub_footnotes_and_global_layout_cache_work_on_reopen() {
        use rupdf_core::CancelToken;
        use rupdf_display::{Event, Layout, PageOptions};
        use rupdf_font::FontLibrary;

        let manifest = r#"<item id="c1" href="text/c1.xhtml" media-type="application/xhtml+xml"/>
            <item id="c2" href="text/c2.xhtml" media-type="application/xhtml+xml"/>"#;
        let spine = r#"<spine><itemref idref="c1"/><itemref idref="c2"/></spine>"#;
        let package_xml = opf("", manifest, spine);
        let c1 = br##"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
            <body>
              <p>Chapter one cites note<a epub:type="noteref" href="#n1">1</a>.</p>
              <div style="break-before:page">Chapter one page two.</div>
              <aside id="n1" epub:type="footnote"><p>EpubBottomNote</p></aside>
            </body></html>"##;
        let c2 = br#"<html xmlns="http://www.w3.org/1999/xhtml">
            <body><p>Chapter two body.</p></body></html>"#;
        let file = zip(&[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", CONTAINER),
            ("OPS/book.opf", package_xml.as_bytes()),
            ("OPS/text/c1.xhtml", c1),
            ("OPS/text/c2.xhtml", c2),
        ]);
        let opts = OpenOptions {
            fonts: Arc::new(FontLibrary::bundled()),
            layout: Layout {
                width: 240.0,
                height: 160.0,
                font_size: 10.0,
                ..Layout::default()
            },
            ..OpenOptions::default()
        };
        let first = open(Arc::clone(&file), &opts).expect("opens epub");
        assert_eq!(first.page_count(&CancelToken::new()).ok(), Some(3));
        let p0_list = first
            .display_list(0, &PageOptions::default())
            .expect("renders page 0");
        let mut p0_text = String::new();
        for event in p0_list.events() {
            if let Event::FillText { text, .. } = event {
                for span in &text.spans {
                    p0_text.push_str(span.text());
                }
                p0_text.push(' ');
            }
        }
        assert!(p0_text.contains("EpubBottomNote"), "got: {p0_text}");

        // Reopening the exact EPUB bytes at the same dimensions resolves `page_count` from the
        // fingerprinted global `LayoutCache`.
        let second = open(file, &opts).expect("reopens epub");
        assert_eq!(second.page_count(&CancelToken::new()).ok(), Some(3));
    }
}
