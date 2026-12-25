//! Comic books: archives and folders of images.

use std::sync::{Arc, OnceLock};

use rupdf_core::archive::{self, Archive, ArchiveError};
use rupdf_core::xml::{Document, Node};
use rupdf_core::{CancelToken, Diagnostics, DocumentFormat, natural_cmp};
use rupdf_display::{
    Destination, DisplayList, Link, LinkTarget, MetadataKey, OutlineItem, PageError, PageOptions,
    PagedDocument,
};

use super::picture::Picture;
use crate::{OpenOptions, ReflowError};

/// File extensions of the images that become pages.
const EXTENSIONS: [&str; 32] = [
    "bmp", "dib", "gif", "hdp", "j2c", "j2k", "jb2", "jbig2", "jfif", "jp2", "jpc", "jpe", "jpeg",
    "jpf", "jpg", "jpx", "jxl", "jxr", "pam", "pbm", "pfm", "pgm", "png", "pnm", "ppm", "psb",
    "psd", "tif", "tiff", "wdp", "webp", "apng",
];
/// Size of pages whose image cannot be read, in points.
const BLANK_PAGE: (f32, f32) = (612.0, 792.0);
/// Largest `ComicInfo.xml` that is read.
const MAX_INFO: usize = 8 << 20;

/// Opens a comic book: a ZIP, TAR, RAR, or 7z archive of images.
///
/// # Errors
///
/// Fails if the data is not an archive that can be read, or if it holds no images.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    open_archive(Arc::from(archive::open(data)?), options)
}

/// Opens the images of an archive or a folder as the pages of a document.
///
/// Pages are in natural order, so page 2 comes before page 10. An image is read when its page is
/// first asked for. Titles, authors, and bookmarks come from `ComicInfo.xml` if there is one.
///
/// # Errors
///
/// Fails if there are no images.
pub fn open_archive(
    archive: Arc<dyn Archive>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let all = archive.names();
    let mut names: Vec<String> = all.iter().filter(|name| is_page(name)).cloned().collect();
    if names.is_empty() {
        return Err(ReflowError::Corrupt("the archive holds no images"));
    }
    names.sort_by(|a, b| natural_cmp(a, b).then_with(|| a.cmp(b)));
    let info = all
        .iter()
        .find(|name| file_name(name).eq_ignore_ascii_case("ComicInfo.xml"))
        .and_then(|name| read(&*archive, name, MAX_INFO, &options.diagnostics).ok())
        .map(|data| Document::parse_lenient(&data));
    Ok(Arc::new(Comic {
        pages: names
            .into_iter()
            .map(|name| Page {
                name,
                picture: OnceLock::new(),
            })
            .collect(),
        info,
        archive,
        limit: options.limits.max_decoded_stream,
        diagnostics: options.diagnostics.clone(),
    }))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Tells pages from thumbnails and from the files that systems leave in archives.
fn is_page(path: &str) -> bool {
    let is_hidden = path
        .split('/')
        .any(|part| part.starts_with('.') || part.eq_ignore_ascii_case("__MACOSX"));
    let extension = file_name(path).rsplit_once('.').map(|(_, end)| end);
    !is_hidden
        && extension.is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// Reads a file, keeping the readable part of a damaged one.
fn read(
    archive: &dyn Archive,
    name: &str,
    limit: usize,
    diagnostics: &Diagnostics,
) -> Result<Vec<u8>, ArchiveError> {
    match archive.read(name, limit) {
        Err(ArchiveError::Damaged {
            reason, partial, ..
        }) if !partial.is_empty() => {
            diagnostics.warn(format!("{name}: {reason}"));
            Ok(partial)
        }
        result => result,
    }
}

struct Page {
    name: String,
    /// `None` inside for images that cannot be read.
    picture: OnceLock<Option<Picture>>,
}

struct Comic {
    archive: Arc<dyn Archive>,
    pages: Vec<Page>,
    info: Option<Document>,
    limit: usize,
    diagnostics: Diagnostics,
}

impl Comic {
    /// Returns a page, or `None` if it exists but cannot be read.
    ///
    /// The compressed images stay in memory. Together they are about as large as the archive.
    fn picture(&self, index: usize) -> Result<Option<&Picture>, PageError> {
        let page = self.pages.get(index).ok_or(PageError::NoSuchPage(index))?;
        let picture = page.picture.get_or_init(|| {
            let loaded = read(&*self.archive, &page.name, self.limit, &self.diagnostics)
                .map_err(ReflowError::from)
                .and_then(|data| Ok(Picture::load(data.into(), 0, None, &self.diagnostics)?));
            loaded
                .map_err(|error| self.diagnostics.warn(format!("{}: {error}", page.name)))
                .ok()
        });
        Ok(picture.as_ref())
    }

    fn info_root(&self) -> Option<Node<'_>> {
        self.info.as_ref()?.root()
    }

    fn info(&self, name: &str) -> Option<String> {
        let text = self.info_root()?.child(name)?.text();
        Some(text.trim().to_owned()).filter(|text| !text.is_empty())
    }

    fn title(&self) -> Option<String> {
        let series = self.info("Series").map(|series| match self.info("Number") {
            Some(number) => format!("{series} #{number}"),
            None => series,
        });
        match (series, self.info("Title")) {
            (Some(series), Some(title)) => Some(format!("{series}: {title}")),
            (series, title) => series.or(title),
        }
    }

    /// Joins the people who made the comic, each named once.
    fn authors(&self) -> Option<String> {
        let mut people: Vec<String> = Vec::new();
        for role in [
            "Writer",
            "Penciller",
            "Inker",
            "Colorist",
            "Letterer",
            "CoverArtist",
        ] {
            for person in self.info(role).unwrap_or_default().split(',') {
                let person = person.trim();
                if !person.is_empty() && !people.iter().any(|known| known == person) {
                    people.push(person.to_owned());
                }
            }
        }
        (!people.is_empty()).then(|| people.join(", "))
    }

    fn date(&self) -> Option<String> {
        let number = |name| self.info(name)?.parse::<u32>().ok();
        let year = number("Year")?;
        let month = number("Month").filter(|month| (1..=12).contains(month));
        let day = number("Day").filter(|day| (1..=31).contains(day));
        Some(match (month, day) {
            (Some(month), Some(day)) => format!("{year:04}-{month:02}-{day:02}"),
            (Some(month), None) => format!("{year:04}-{month:02}"),
            _ => format!("{year:04}"),
        })
    }
}

impl PagedDocument for Comic {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Cbz
    }

    fn page_count(&self, _cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(self.pages.len())
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        Ok(self.picture(page)?.map_or(BLANK_PAGE, Picture::page_size))
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        options.cancel.check()?;
        let picture = self
            .picture(page)?
            .ok_or(ReflowError::Corrupt("the image cannot be read"))?;
        Ok(Arc::new(picture.page()))
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        if page >= self.pages.len() {
            return Err(PageError::NoSuchPage(page));
        }
        Ok(Vec::new())
    }

    /// Lists the pages that `ComicInfo.xml` gives a bookmark.
    fn outline(&self) -> Vec<OutlineItem> {
        let Some(pages) = self.info_root().and_then(|root| root.child("Pages")) else {
            return Vec::new();
        };
        let bookmark = |node: Node<'_>| {
            let title = node.attr("Bookmark")?.trim();
            let page: usize = node.attr("Image")?.trim().parse().ok()?;
            (!title.is_empty() && page < self.pages.len()).then(|| OutlineItem {
                title: title.to_owned(),
                target: Some(LinkTarget::Internal(Destination::page_top(page))),
                open: false,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            })
        };
        pages.elements().filter_map(bookmark).collect()
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        match key {
            MetadataKey::Format => Some("Comic book archive".to_owned()),
            MetadataKey::Title => self.title(),
            MetadataKey::Author => self.authors(),
            MetadataKey::Subject => self.info("Summary"),
            MetadataKey::Keywords => {
                let words: Vec<String> = [self.info("Genre"), self.info("Tags")]
                    .into_iter()
                    .flatten()
                    .collect();
                (!words.is_empty()).then(|| words.join(", "))
            }
            MetadataKey::Creator => self.info("Publisher"),
            MetadataKey::Producer => self.info("ScanInformation"),
            MetadataKey::CreationDate => self.date(),
            MetadataKey::Language => self.info("LanguageISO"),
            _ => None,
        }
    }

    fn take_warnings(&self) -> Vec<String> {
        self.diagnostics.take()
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Comic>();
};

#[cfg(test)]
mod tests {
    use rupdf_core::archive::MemoryArchive;

    use super::*;

    fn comic(files: &[(&str, &[u8])]) -> Result<Arc<dyn PagedDocument>, ReflowError> {
        let mut archive = MemoryArchive::new();
        for (name, data) in files {
            archive.insert(name, *data);
        }
        open_archive(Arc::new(archive), &OpenOptions::default())
    }

    #[test]
    fn pages_are_in_natural_order_without_junk() {
        let document = comic(&[
            ("p10.pgm", b"P5 10 10 255\n"),
            ("p2.PGM", b"P5 2 2 255\n1234"),
            ("__MACOSX/p1.pgm", b"P5 9 9 255\n"),
            (".thumb/p1.pgm", b"P5 9 9 255\n"),
            ("Thumbs.db", b"x"),
            ("broken.png", b"x"),
        ])
        .expect("a comic");
        assert_eq!(document.page_count(&CancelToken::new()).ok(), Some(3));
        assert_eq!(document.page_size(0).ok(), Some(BLANK_PAGE));
        assert_eq!(document.page_size(1).ok(), Some((1.5, 1.5)));
        assert_eq!(document.page_size(2).ok(), Some((7.5, 7.5)));
        assert!(document.display_list(0, &PageOptions::default()).is_err());
        assert!(!document.take_warnings().is_empty());
        assert!(matches!(document.links(3), Err(PageError::NoSuchPage(3))));
    }

    #[test]
    fn comic_info_gives_titles_and_bookmarks() {
        let info = br#"<ComicInfo><Series>Rust</Series><Number>7</Number><Title>Crabs</Title>
            <Writer>A, B</Writer><Inker>B</Inker><Year>2026</Year><Month>3</Month>
            <Pages><Page Image="0" Bookmark="Start"/><Page Image="9" Bookmark="Gone"/></Pages>
            </ComicInfo>"#;
        let document =
            comic(&[("1.pbm", b"P4 1 1\n\0"), ("ComicInfo.xml", info)]).expect("a comic");
        let get = |key| document.metadata(key).unwrap_or_default();
        assert_eq!(get(MetadataKey::Title), "Rust #7: Crabs");
        assert_eq!(get(MetadataKey::Author), "A, B");
        assert_eq!(get(MetadataKey::CreationDate), "2026-03");
        let titles: Vec<String> = document
            .outline()
            .into_iter()
            .map(|item| item.title)
            .collect();
        assert_eq!(titles, ["Start"]);
    }

    #[test]
    fn an_archive_without_images_is_refused() {
        assert!(comic(&[("readme.txt", b"hello")]).is_err());
    }
}
