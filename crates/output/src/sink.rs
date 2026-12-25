//! Where output goes.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::OutputError;

/// Widest page number a pattern may ask for.
const MAX_WIDTH: usize = 20;

/// Where the bytes of a document go: to a stream, to a file, or to one file per page.
pub struct Sink(Kind);

enum Kind {
    Stream(Box<dyn Write + Send>),
    Files(PagePattern),
    Discard,
}

impl fmt::Debug for Sink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Kind::Stream(_) => f.write_str("Sink::Stream"),
            Kind::Files(pattern) => f.debug_tuple("Sink::Files").field(pattern).finish(),
            Kind::Discard => f.write_str("Sink::Discard"),
        }
    }
}

impl Sink {
    /// Sends everything to one stream.
    ///
    /// Formats that hold one page per file then accept a single page.
    #[must_use]
    pub fn stream(out: impl Write + Send + 'static) -> Self {
        Self(Kind::Stream(Box::new(out)))
    }

    /// Writes to a file, or to one file per page if the format holds only one.
    ///
    /// The path may be a pattern; see [`PagePattern`].
    #[must_use]
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self(Kind::Files(PagePattern::new(path)))
    }

    /// Collects everything in memory.
    #[must_use]
    pub fn memory() -> (Self, SharedBuffer) {
        let buffer = SharedBuffer::default();
        (Self::stream(buffer.clone()), buffer)
    }

    /// Discards all written bytes while allowing any number of pages.
    #[must_use]
    pub fn discard() -> Self {
        Self(Kind::Discard)
    }

    /// Opens the one output of a format that keeps all pages together.
    pub(crate) fn into_single(self) -> io::Result<Box<dyn Write + Send>> {
        Ok(match self.0 {
            Kind::Stream(out) => out,
            Kind::Files(pattern) => Box::new(create(&pattern.path)?),
            Kind::Discard => Box::new(io::sink()),
        })
    }

    pub(crate) fn into_pages(self) -> PageFiles {
        PageFiles {
            kind: self.0,
            count: 0,
        }
    }

    /// Returns `true` when each page can have its own file.
    pub(crate) fn has_files(&self) -> bool {
        matches!(self.0, Kind::Files(_) | Kind::Discard)
    }
}

fn create(path: &Path) -> io::Result<BufWriter<File>> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    File::create(path).map(BufWriter::new)
}

/// Whether one stream may hold several pages of a format, one after the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repeat {
    Allowed,
    Refused,
}

/// Opens an output for each page.
pub(crate) struct PageFiles {
    kind: Kind,
    count: usize,
}

impl PageFiles {
    /// Opens the output of the next page.
    pub(crate) fn next(&mut self, repeat: Repeat) -> Result<PageOut<'_>, OutputError> {
        self.count += 1;
        match &mut self.kind {
            Kind::Stream(_) if self.count > 1 && repeat == Repeat::Refused => {
                Err(OutputError::OnePagePerFile)
            }
            Kind::Stream(out) => Ok(PageOut::Stream(out)),
            Kind::Files(pattern) => Ok(PageOut::File(create(&pattern.page(self.count))?)),
            Kind::Discard => Ok(PageOut::Discard),
        }
    }

    /// Returns the file name of page `number`, counted from 1, for links between pages.
    pub(crate) fn name(&self, number: usize) -> Option<String> {
        match &self.kind {
            Kind::Stream(_) | Kind::Discard => None,
            Kind::Files(pattern) => {
                let name = pattern.page(number).file_name()?.to_str()?.to_owned();
                Some(name)
            }
        }
    }
}

/// The output of one page. Flush it when the page is complete.
pub(crate) enum PageOut<'a> {
    Stream(&'a mut Box<dyn Write + Send>),
    File(BufWriter<File>),
    Discard,
}

impl Write for PageOut<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Stream(out) => out.write(data),
            Self::File(out) => out.write(data),
            Self::Discard => Ok(data.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stream(out) => out.flush(),
            Self::File(out) => out.flush(),
            Self::Discard => Ok(()),
        }
    }
}

/// A path with a place for the page number in its file name.
///
/// `%d` stands for the number, `%03d` for the number with at least three digits, and `%%` for a
/// percent sign. Pages count from 1. Without a place for the number, the first page gets the path
/// as it is, and later pages get their number before the extension.
///
/// # Examples
///
/// ```
/// use std::path::Path;
///
/// use rupdf_output::PagePattern;
///
/// assert_eq!(PagePattern::new("out/page-%03d.png").page(7), Path::new("out/page-007.png"));
/// assert_eq!(PagePattern::new("page.png").page(2), Path::new("page2.png"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagePattern {
    path: PathBuf,
    /// Text before and after the number, and the least number of digits.
    parts: Option<(String, usize, String)>,
}

impl PagePattern {
    /// Reads a pattern.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let parts = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(split_pattern);
        Self { path, parts }
    }

    /// Returns the path of a page, counted from 1.
    #[must_use]
    pub fn page(&self, number: usize) -> PathBuf {
        if let Some((before, width, after)) = &self.parts {
            return self
                .path
                .with_file_name(format!("{before}{number:0width$}{after}"));
        }
        if number <= 1 {
            return self.path.clone();
        }
        let mut name = self
            .path
            .file_stem()
            .map_or_else(OsString::new, ToOwned::to_owned);
        name.push(number.to_string());
        if let Some(extension) = self.path.extension() {
            name.push(".");
            name.push(extension);
        }
        self.path.with_file_name(name)
    }
}

/// Splits a file name at the first `%d`.
fn split_pattern(name: &str) -> Option<(String, usize, String)> {
    let mut before = String::new();
    let mut rest = name;
    loop {
        let (text, after) = rest.split_once('%')?;
        before.push_str(text);
        if let Some(after) = after.strip_prefix('%') {
            before.push('%');
            rest = after;
            continue;
        }
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let (width, tail) = after.split_at(digits);
        if let Some(tail) = tail.strip_prefix('d') {
            let width = width.parse().unwrap_or(0).min(MAX_WIDTH);
            return Some((before, width, tail.replace("%%", "%")));
        }
        before.push('%');
        rest = after;
    }
}

/// Memory that a [`Sink`] writes to and the caller reads from.
#[derive(Debug, Clone, Default)]
pub struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    /// Returns the bytes written so far and empties the buffer.
    #[must_use]
    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_place_the_page_number() {
        for (pattern, number, want) in [
            ("p-%d.png", 12, "p-12.png"),
            ("p-%04d.png", 12, "p-0012.png"),
            ("100%%-%d%%.png", 1, "100%-1%.png"),
            ("50%.png", 1, "50%.png"),
            ("a.b.png", 3, "a.b3.png"),
            ("page", 2, "page2"),
        ] {
            let page = PagePattern::new(pattern).page(number);
            assert_eq!(page, Path::new(want), "pattern {pattern}");
        }
    }

    #[test]
    fn only_file_names_hold_numbers() {
        let page = PagePattern::new("%d/x.png").page(1);
        assert_eq!(page, Path::new("%d/x.png"));
    }

    #[test]
    fn a_stream_takes_one_page_unless_pages_can_follow_each_other() {
        let (sink, buffer) = Sink::memory();
        let mut pages = sink.into_pages();
        pages
            .next(Repeat::Refused)
            .and_then(|mut out| Ok(out.write_all(b"one")?))
            .expect("first page");
        assert!(matches!(
            pages.next(Repeat::Refused),
            Err(OutputError::OnePagePerFile)
        ));
        assert!(pages.next(Repeat::Allowed).is_ok());
        assert_eq!(buffer.take(), b"one");
    }
}
