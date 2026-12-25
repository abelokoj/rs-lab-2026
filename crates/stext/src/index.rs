//! A saved index that tells which pages cannot hold a search text.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};

use rupdf_core::text::fold_for_search;

use crate::{FlattenOptions, Searcher, TextPage};

const MAGIC: &[u8; 8] = b"RuPDFsi\x01";

/// Remembers which groups of three letters occur on each page of a document.
///
/// A page that lacks one of the groups of a needle cannot hold it, so the search does not have to
/// extract the page again. The index can be saved and used the next time the document is opened.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchIndex {
    /// Sorted hashes of the groups on each page.
    pages: BTreeMap<u32, Vec<u32>>,
}

/// Why a saved index cannot be used.
#[derive(Debug)]
#[non_exhaustive]
pub enum IndexError {
    /// Reading failed, or the data ends too early.
    Io(io::Error),
    /// The data is not an index, or was written by another version.
    NotAnIndex,
    /// The index belongs to another document.
    OtherDocument,
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot read search index: {error}"),
            Self::NotAnIndex => f.write_str("not a search index of this version"),
            Self::OtherDocument => f.write_str("search index belongs to another document"),
        }
    }
}

impl Error for IndexError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::NotAnIndex | Self::OtherDocument => None,
        }
    }
}

impl From<io::Error> for IndexError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl SearchIndex {
    /// Creates an index without pages.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a page, or replaces it. Page numbers over 32 bits are ignored.
    pub fn insert(&mut self, number: usize, page: &TextPage) {
        if let Ok(number) = u32::try_from(number) {
            let flat = page.flatten(&FlattenOptions::default());
            self.pages.insert(number, groups(flat.as_str()));
        }
    }

    /// Returns the number of pages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pages.len()
    }

    /// Returns `true` if the index has no pages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Returns `false` if the page certainly holds none of the needles.
    ///
    /// The answer is `true` for pages that are not in the index, regular expressions, and needles
    /// with fewer than three letters.
    #[must_use]
    pub fn may_match(&self, number: usize, searcher: &Searcher) -> bool {
        let page = u32::try_from(number)
            .ok()
            .and_then(|number| self.pages.get(&number));
        let (Some(page), Some(mut needles)) = (page, searcher.plain_needles()) else {
            return true;
        };
        needles.any(|needle| {
            groups(needle)
                .iter()
                .all(|group| page.binary_search(group).is_ok())
        })
    }

    /// Saves the index. `document` identifies the exact content of the document, such as a hash of
    /// the file.
    ///
    /// # Errors
    ///
    /// Returns the errors of `out`.
    pub fn write_to(&self, document: [u8; 16], mut out: impl Write) -> io::Result<()> {
        let length = |count: usize| u32::try_from(count).map_err(io::Error::other);
        out.write_all(MAGIC)?;
        out.write_all(&document)?;
        out.write_all(&length(self.pages.len())?.to_le_bytes())?;
        for (number, groups) in &self.pages {
            out.write_all(&number.to_le_bytes())?;
            out.write_all(&length(groups.len())?.to_le_bytes())?;
            let bytes: Vec<u8> = groups
                .iter()
                .flat_map(|group| group.to_le_bytes())
                .collect();
            out.write_all(&bytes)?;
        }
        Ok(())
    }

    /// Reads a saved index of the same document.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] if the data is damaged or belongs to another document. Build the
    /// index again in that case.
    pub fn read_from(document: [u8; 16], mut source: impl Read) -> Result<Self, IndexError> {
        if read_array::<8>(&mut source)? != *MAGIC {
            return Err(IndexError::NotAnIndex);
        }
        if read_array::<16>(&mut source)? != document {
            return Err(IndexError::OtherDocument);
        }
        let count = u32::from_le_bytes(read_array(&mut source)?);
        let mut pages = BTreeMap::new();
        for _ in 0..count {
            let number = u32::from_le_bytes(read_array(&mut source)?);
            let length = 4 * u64::from(u32::from_le_bytes(read_array(&mut source)?));
            // The buffer grows with the data that is really there, not with the stated length.
            let mut bytes = Vec::new();
            source.by_ref().take(length).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != length {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            let groups: Vec<u32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect();
            if !groups.is_sorted() {
                return Err(IndexError::NotAnIndex);
            }
            pages.insert(number, groups);
        }
        Ok(Self { pages })
    }
}

fn read_array<const N: usize>(source: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Returns the sorted hashes of all groups of three letters.
///
/// Spaces and hyphens do not count, because a needle may have them in other places. Everything
/// that any search option can ignore is folded away.
fn groups(text: &str) -> Vec<u32> {
    let folded = fold_for_search(text);
    let letters: Vec<char> = folded
        .as_str()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .collect();
    let mut groups: Vec<u32> = letters.windows(3).map(hash).collect();
    groups.sort_unstable();
    groups.dedup();
    groups
}

/// Mixes the bits of a few characters. Saved indexes depend on this function.
fn hash(letters: &[char]) -> u32 {
    let mixed = letters.iter().fold(0_u64, |hash, c| {
        (hash ^ u64::from(u32::from(*c))).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    });
    (mixed >> 32) as u32
}
