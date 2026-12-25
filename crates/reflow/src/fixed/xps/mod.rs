//! XPS and `OpenXPS` documents.
//!
//! A package holds a sequence of documents, which hold pages written in XML. Both versions of the
//! format are read alike.

mod assets;
mod brush;
mod color;
mod drawing;
mod markup;
mod package;
mod shapes;
mod text;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use rupdf_core::archive::{self, Archive};
use rupdf_core::xml::Document;
use rupdf_core::{CancelToken, DocumentFormat, Point, Quad, natural_cmp};
use rupdf_display::{
    Destination, DestinationView, DisplayList, Link, LinkTarget, MetadataKey, OutlineItem,
    PageError, PageOptions, PagedDocument,
};

use self::assets::Assets;
use self::drawing::{Drawn, draw, page_size};
use self::markup::elements;
use self::package::Package;
use super::uri;
use crate::{OpenOptions, ReflowError};

/// Most pages of a document. Files can refer to one page many times.
const MAX_PAGES: usize = 1_000_000;
/// Most levels of the outline; deeper entries join the last one.
const MAX_OUTLINE_DEPTH: usize = 64;
/// Size of pages that do not state one: Letter, in points.
const DEFAULT_SIZE: (f32, f32) = (612.0, 792.0);

/// Opens an XPS or `OpenXPS` document.
///
/// # Errors
///
/// Fails if the data is not a ZIP archive or if it holds no pages. Damaged pages are reported when
/// they are drawn.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    open_archive(archive::open(data)?, options)
}

fn open_archive(
    archive: Box<dyn Archive>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let package = Package::new(archive, &options.limits, &options.diagnostics);
    let start = package.relationships("").into_iter().find(|relationship| {
        relationship
            .kind
            .to_ascii_lowercase()
            .ends_with("/fixedrepresentation")
    });
    let name = match &start {
        Some(start) if start.kind.to_ascii_lowercase().contains("openxps") => "OpenXPS",
        _ => "XPS",
    };
    let mut metadata = core_properties(&package);
    metadata.push((MetadataKey::Format, name.to_owned()));

    let mut contents = Contents {
        assets: Assets::new(package, options),
        pages: Vec::new(),
        targets: HashMap::new(),
        structures: Vec::new(),
    };
    contents.find_pages(start.map(|start| start.target));
    if contents.pages.is_empty() {
        return Err(ReflowError::Corrupt("the package holds no pages"));
    }
    Ok(Arc::new(XpsDocument {
        contents,
        metadata,
        max_depth: options.limits.max_depth,
    }))
}

struct Page {
    part: String,
    size: OnceLock<(f32, f32)>,
    /// Set when the page is first drawn.
    notes: OnceLock<Notes>,
}

/// What links need to know about a page.
#[derive(Default)]
struct Notes {
    links: Vec<(Quad, String)>,
    names: HashMap<String, Point>,
}

struct Contents {
    assets: Assets,
    pages: Vec<Page>,
    /// Pages by the names that links can lead to.
    targets: HashMap<String, usize>,
    /// Parts that hold outlines.
    structures: Vec<String>,
}

impl Contents {
    /// Lists the pages, from the start part or, in damaged files, from the names of the parts.
    fn find_pages(&mut self, start: Option<String>) {
        if let Some(start) = &start {
            self.add_part(start);
        }
        if !self.pages.is_empty() {
            return;
        }
        self.assets
            .diagnostics
            .warn("the first part of the package is missing or damaged");
        for extension in [".fdseq", ".fdoc", ".fpage"] {
            let mut parts: Vec<String> = self
                .assets
                .package
                .names()
                .filter(|name| name.ends_with(extension))
                .map(str::to_owned)
                .collect();
            parts.sort_by(|a, b| natural_cmp(a, b));
            for part in &parts {
                if extension == ".fpage" {
                    self.add_page(part.clone());
                } else {
                    self.add_part(part);
                }
            }
            if !self.pages.is_empty() {
                return;
            }
        }
    }

    /// Adds the pages of a document, or of a sequence of documents.
    fn add_part(&mut self, part: &str) {
        let Some(document) = self.assets.shared_markup(part) else {
            return;
        };
        let Some(root) = document.root() else {
            return;
        };
        match root.local_name() {
            "FixedDocumentSequence" => {
                let sources = elements(root)
                    .into_iter()
                    .filter(|entry| entry.matches("DocumentReference"))
                    .filter_map(|entry| uri::resolve(part, entry.attr("Source")?));
                for source in sources {
                    let Some(document) = self.assets.shared_markup(&source) else {
                        continue;
                    };
                    self.add_document(&source, &document);
                }
            }
            "FixedDocument" => self.add_document(part, &document),
            "FixedPage" => self.add_page(part.to_owned()),
            _ => {}
        }
    }

    fn add_document(&mut self, part: &str, document: &Document) {
        let Some(root) = document.root().filter(|root| root.matches("FixedDocument")) else {
            return;
        };
        if let Some(structure) = self.assets.package.related(part, "/documentstructure") {
            self.structures.push(structure);
        }
        for content in elements(root) {
            let source = content
                .attr("Source")
                .and_then(|source| uri::resolve(part, source));
            let Some(source) = source.filter(|_| content.matches("PageContent")) else {
                continue;
            };
            let targets = content
                .find_all("LinkTarget")
                .filter_map(|target| target.attr("Name"));
            for name in targets {
                self.targets
                    .entry(name.to_owned())
                    .or_insert(self.pages.len());
            }
            self.add_page(source);
        }
    }

    fn add_page(&mut self, part: String) {
        if self.pages.len() < MAX_PAGES {
            self.pages.push(Page {
                part,
                size: OnceLock::new(),
                notes: OnceLock::new(),
            });
        }
    }
}

struct XpsDocument {
    contents: Contents,
    metadata: Vec<(MetadataKey, String)>,
    max_depth: usize,
}

impl XpsDocument {
    fn page(&self, index: usize) -> Result<&Page, PageError> {
        self.contents
            .pages
            .get(index)
            .ok_or(PageError::NoSuchPage(index))
    }

    fn size_of(&self, page: &Page, document: Option<&Document>) -> (f32, f32) {
        *page.size.get_or_init(|| {
            document.and_then(page_size).unwrap_or_else(|| {
                self.contents
                    .assets
                    .diagnostics
                    .warn(format!("{}: the page has no size", page.part));
                DEFAULT_SIZE
            })
        })
    }

    /// Draws a page and remembers its links and names.
    fn draw(&self, index: usize, cancel: &CancelToken) -> Result<Arc<DisplayList>, PageError> {
        let page = self.page(index)?;
        let assets = &self.contents.assets;
        let document = Arc::new(assets.package.xml(&page.part)?);
        let size = self.size_of(page, Some(&document));
        let drawn = draw(assets, &page.part, document, size, self.max_depth, cancel)?;
        let Drawn { list, links, names } = drawn;
        page.notes.get_or_init(|| Notes { links, names });
        Ok(Arc::new(list))
    }

    /// Returns the links and names of a page; a page that cannot be read has none.
    fn notes(&self, index: usize) -> Result<&Notes, PageError> {
        let page = self.page(index)?;
        if page.notes.get().is_none() {
            let drawn = self.draw(index, &CancelToken::new());
            if let Err(error) = drawn {
                self.contents
                    .assets
                    .diagnostics
                    .warn(format!("{}: {error}", page.part));
            }
        }
        Ok(page.notes.get_or_init(Notes::default))
    }

    /// Finds the page that a name or a page number stands for.
    fn page_of(&self, name: &str) -> Option<usize> {
        let by_number = || {
            let number: usize = name.parse().ok()?;
            number
                .checked_sub(1)
                .filter(|&index| index < self.contents.pages.len())
        };
        self.contents.targets.get(name).copied().or_else(by_number)
    }

    /// Finds what a reference in the part `base` leads to.
    ///
    /// The exact place is found with `locate`, which may have to draw the page.
    fn target(
        &self,
        base: &str,
        reference: &str,
        locate: impl FnOnce(&str) -> Option<Destination>,
    ) -> LinkTarget {
        let (_, name) = uri::split_fragment(reference);
        let part = uri::resolve(base, reference);
        let destination = part.and_then(|part| {
            name.and_then(|name| locate(&uri::percent_decode(name)))
                .or_else(|| {
                    let is_page = |page: &Page| page.part.eq_ignore_ascii_case(&part);
                    let page = self.contents.pages.iter().position(is_page)?;
                    Some(Destination::page_top(page))
                })
        });
        destination.map_or_else(
            || LinkTarget::Uri(reference.to_owned()),
            LinkTarget::Internal,
        )
    }
}

impl PagedDocument for XpsDocument {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Xps
    }

    fn page_count(&self, _cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(self.contents.pages.len())
    }

    fn page_size(&self, index: usize) -> Result<(f32, f32), PageError> {
        let page = self.page(index)?;
        if let Some(size) = page.size.get() {
            return Ok(*size);
        }
        let document = self.contents.assets.package.xml(&page.part).ok();
        Ok(self.size_of(page, document.as_ref()))
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        self.draw(page, &options.cancel)
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        let base = &self.page(page)?.part;
        let links = &self.notes(page)?.links;
        Ok(links
            .iter()
            .map(|(area, reference)| Link {
                areas: vec![*area],
                target: self.target(base, reference, |name| self.named_destination(name)),
                description: None,
            })
            .collect())
    }

    /// Reads the outline. Entries lead to the top of their pages, since finding the exact places
    /// would take drawing all of them.
    fn outline(&self) -> Vec<OutlineItem> {
        let assets = &self.contents.assets;
        let mut outline = OutlineBuilder::default();
        for part in &self.contents.structures {
            let Some(document) = assets.shared_markup(part) else {
                continue;
            };
            let Some(entries) = document
                .root()
                .and_then(|root| root.find("DocumentOutline"))
            else {
                continue;
            };
            for entry in elements(entries) {
                let target = entry.attr("OutlineTarget").map(|reference| {
                    self.target(part, reference, |name| {
                        self.page_of(name).map(Destination::page_top)
                    })
                });
                let level = entry
                    .attr("OutlineLevel")
                    .and_then(|level| level.trim().parse().ok());
                outline.add(
                    level.unwrap_or(1),
                    OutlineItem {
                        title: entry.attr("Description").unwrap_or_default().to_owned(),
                        target,
                        open: false,
                        bold: false,
                        italic: false,
                        color: None,
                        children: Vec::new(),
                    },
                );
            }
            outline.close(0);
        }
        outline.items
    }

    fn named_destination(&self, name: &str) -> Option<Destination> {
        let page = self.page_of(name)?;
        let position = self
            .notes(page)
            .ok()
            .and_then(|notes| notes.names.get(name));
        Some(position.map_or_else(
            || Destination::page_top(page),
            |position| Destination {
                page,
                view: DestinationView::Position {
                    x: Some(position.x),
                    y: Some(position.y),
                    zoom: None,
                },
            },
        ))
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        self.metadata
            .iter()
            .find(|(own, _)| *own == key)
            .map(|(_, value)| value.clone())
    }

    fn take_warnings(&self) -> Vec<String> {
        self.contents.assets.diagnostics.take()
    }
}

/// Builds a tree from entries that state their level.
#[derive(Default)]
struct OutlineBuilder {
    items: Vec<OutlineItem>,
    /// Entries that may still get children, with rising levels.
    open: Vec<(u32, OutlineItem)>,
}

impl OutlineBuilder {
    fn add(&mut self, level: u32, item: OutlineItem) {
        self.close(level);
        if self.open.len() >= MAX_OUTLINE_DEPTH {
            if let Some((_, parent)) = self.open.last_mut() {
                parent.children.push(item);
            }
            return;
        }
        self.open.push((level, item));
    }

    /// Finishes all entries that are not above `level`.
    fn close(&mut self, level: u32) {
        while let Some((_, item)) = self.open.pop_if(|(own, _)| *own >= level) {
            let siblings = match self.open.last_mut() {
                Some((_, parent)) => &mut parent.children,
                None => &mut self.items,
            };
            siblings.push(item);
        }
    }
}

/// Reads the title and the like.
fn core_properties(package: &Package) -> Vec<(MetadataKey, String)> {
    let Some(document) = package
        .related("", "/core-properties")
        .and_then(|part| package.xml(&part).ok())
    else {
        return Vec::new();
    };
    let entries = document.root().into_iter().flat_map(|root| root.elements());
    entries
        .filter_map(|entry| {
            let key = match entry.local_name() {
                "title" => MetadataKey::Title,
                "creator" => MetadataKey::Author,
                "subject" => MetadataKey::Subject,
                "keywords" => MetadataKey::Keywords,
                "created" => MetadataKey::CreationDate,
                "modified" => MetadataKey::ModificationDate,
                "language" => MetadataKey::Language,
                _ => return None,
            };
            let text = entry.text().trim().to_owned();
            (!text.is_empty()).then_some((key, text))
        })
        .collect()
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<XpsDocument>();
};

#[cfg(test)]
mod tests;
