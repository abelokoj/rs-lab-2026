use std::fmt::Display;
use std::io::Cursor;
use std::sync::Arc;

use sevenz_rust2::{BlockDecoder, Error, Password};

use super::{Archive, ArchiveError, Decoded, NameIndex, conclude, read_limited};

/// Most memory for the list of files, in KiB.
const LIST_MEMORY: usize = 256 << 10;

/// Most memory for the dictionary of a decoder, in KiB.
const DECODER_MEMORY: usize = 1 << 20;

/// Most bytes that are unpacked from earlier files to reach a file in the same block.
const MAX_SKIPPED: u64 = 4 << 30;

/// A 7z archive.
///
/// Reads files that are stored or compressed with `LZMA`, `LZMA2`, or `Deflate`, with or without
/// the filters for programs. Encryption, `bzip2`, and `PPMd` are not supported.
///
/// Files that were packed together in a block can be unpacked only in order, so reading one of
/// them also unpacks the files before it.
// shortcut: reading every file of a large block one by one takes quadratic time; keep the content
// of the last block if books in this format turn out to be slow.
#[derive(Debug)]
pub struct SevenZArchive {
    data: Arc<[u8]>,
    archive: sevenz_rust2::Archive,
    /// Positions in the archive's own list.
    index: NameIndex<usize>,
}

impl SevenZArchive {
    /// Reads the list of files.
    ///
    /// # Errors
    ///
    /// Fails if the data is not a 7z archive, or if the list, which comes at the end, is damaged
    /// or encrypted.
    pub fn new(data: Arc<[u8]>) -> Result<Self, ArchiveError> {
        let mut source = Cursor::new(&*data);
        let archive = sevenz_rust2::Archive::read_with_memory_limit(
            &mut source,
            &Password::empty(),
            LIST_MEMORY,
        )
        .map_err(|error| match error {
            Error::BadSignature(_) => ArchiveError::UnknownFormat,
            error => refusal(&error, None).unwrap_or(ArchiveError::Malformed {
                reason: "7z archive has no readable list of files",
            }),
        })?;
        let mut index = NameIndex::default();
        for (position, file) in archive.files.iter().enumerate() {
            if !file.is_directory && !file.is_anti_item {
                index.insert(&file.name, position);
            }
        }
        Ok(Self {
            data,
            archive,
            index,
        })
    }

    /// Unpacks the file at `position` from its block.
    fn unpack(
        &self,
        name: &str,
        position: usize,
        block: usize,
        limit: usize,
    ) -> Result<Decoded, ArchiveError> {
        let files = &self.archive.files;
        let map = &self.archive.stream_map;
        let skipped = files[..position]
            .iter()
            .zip(&map.file_block_index)
            .filter(|(_, other)| **other == Some(block))
            .fold(0_u64, |sum, (file, _)| sum.saturating_add(file.size));
        if skipped > MAX_SKIPPED {
            return Err(ArchiveError::unsupported("7z block over 4 GiB"));
        }

        let wanted = &files[position];
        let password = Password::empty();
        let mut source = Cursor::new(&*self.data);
        let mut decoded = None;
        let result = BlockDecoder::new_with_memory_limit(
            1,
            DECODER_MEMORY,
            block,
            &self.archive,
            &password,
            &mut source,
        )
        .for_each_entries(&mut |file, reader| {
            // Names can repeat, so only the address tells the files apart.
            let is_wanted = std::ptr::eq(file, wanted);
            if is_wanted {
                decoded = Some(read_limited(reader, limit));
            }
            Ok(!is_wanted)
        });
        match (decoded, result) {
            (Some(decoded), _) => Ok(decoded),
            (None, Ok(_)) => Ok((Vec::new(), Some("its data is missing".to_owned()))),
            (None, Err(error)) => match refusal(&error, Some(name)) {
                Some(refusal) => Err(refusal),
                None => Ok((Vec::new(), Some(error.to_string()))),
            },
        }
    }
}

impl Archive for SevenZArchive {
    fn names(&self) -> Vec<String> {
        self.index.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let (name, position) = self.index.require(name)?;
        let file = &self.archive.files[*position];
        if !file.has_stream {
            return Ok(Vec::new());
        }
        if self.archive.is_file_encrypted(*position) {
            return Err(ArchiveError::Encrypted {
                name: Some(name.clone()),
            });
        }
        if file.size > limit as u64 {
            return Err(ArchiveError::TooLarge {
                name: name.clone(),
                limit,
            });
        }
        let block = self.archive.stream_map.file_block_index.get(*position);
        let decoded = match block {
            Some(&Some(block)) => self.unpack(name, *position, block, limit)?,
            _ => (Vec::new(), Some("its data is missing".to_owned())),
        };
        conclude(name, decoded, limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.index.get(name).is_some()
    }
}

/// Returns the error for archives that are fine but cannot be read here, or `None` for damage.
fn refusal(error: &Error, name: Option<&str>) -> Option<ArchiveError> {
    let unsupported = |feature: &dyn Display| {
        let feature = format!("7z feature or method {feature}");
        Some(ArchiveError::unsupported(feature))
    };
    match error {
        Error::UnsupportedCompressionMethod(method) if method.starts_with("AES") => {
            Some(ArchiveError::Encrypted {
                name: name.map(str::to_owned),
            })
        }
        Error::UnsupportedCompressionMethod(method) => unsupported(method),
        Error::Unsupported(feature) => unsupported(feature),
        Error::ExternalUnsupported
        | Error::UnsupportedVersion { .. }
        | Error::MaxMemLimited { .. } => unsupported(error),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made by `7-Zip` from the empty file `empty.txt`, then `a.txt` and `dir/b.txt` in one `LZMA2`
    /// block. The list of files is compressed too.
    const SAMPLE: [u8; 214] = [
        0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04, 0x0F, 0x55, 0xFE, 0xE1, 0x95, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8E, 0xA1,
        0x99, 0x37, 0xE0, 0x00, 0x1C, 0x00, 0x12, 0x5D, 0x00, 0x34, 0x19, 0x49, 0xEE, 0x8D, 0xE9,
        0x56, 0x0B, 0x37, 0x9D, 0xA3, 0x6B, 0xE7, 0x95, 0xF5, 0xBD, 0x5B, 0x00, 0x00, 0x00, 0x00,
        0x81, 0x33, 0x07, 0xAE, 0x0F, 0xCF, 0xA4, 0x2E, 0xB8, 0x0F, 0xEB, 0xEA, 0x9C, 0xBF, 0x36,
        0x3D, 0xFE, 0x7D, 0x36, 0x78, 0xF6, 0x4D, 0x53, 0x59, 0xD2, 0xDE, 0xCE, 0x13, 0x25, 0x75,
        0xBF, 0x9A, 0x4C, 0x3C, 0x85, 0xFD, 0xB8, 0xD2, 0x4A, 0x02, 0xD6, 0x61, 0x22, 0x00, 0xD2,
        0x6F, 0xA8, 0xCA, 0x40, 0xD2, 0xFB, 0x18, 0xE6, 0xBE, 0x58, 0x61, 0x60, 0xB3, 0x77, 0x73,
        0x02, 0x41, 0xB3, 0xC6, 0x49, 0x5A, 0xE5, 0x88, 0xF4, 0xD1, 0xBE, 0x85, 0x03, 0xAE, 0x2D,
        0x5F, 0x75, 0x43, 0x7E, 0xF1, 0xFF, 0x08, 0xF2, 0x18, 0x16, 0xC8, 0x52, 0x99, 0x71, 0x70,
        0xB3, 0x9D, 0x1E, 0x40, 0x61, 0x37, 0x91, 0xC9, 0xC2, 0xB0, 0xE8, 0xE5, 0x9B, 0xC4, 0xED,
        0xCD, 0x1D, 0xEC, 0xD7, 0xE2, 0x04, 0xC1, 0x22, 0xED, 0xD0, 0xC6, 0x57, 0x85, 0x63, 0x00,
        0x00, 0x17, 0x06, 0x1A, 0x01, 0x09, 0x7B, 0x00, 0x07, 0x0B, 0x01, 0x00, 0x01, 0x23, 0x03,
        0x01, 0x01, 0x05, 0x5D, 0x00, 0x10, 0x00, 0x00, 0x0C, 0x80, 0xA6, 0x0A, 0x01, 0x64, 0x2F,
        0x8F, 0x2C, 0x00, 0x00,
    ];

    fn sample() -> SevenZArchive {
        SevenZArchive::new(Arc::from(&SAMPLE[..])).expect("archive can be opened")
    }

    #[test]
    fn reads_files_of_a_block_in_any_order() {
        let archive = sample();
        let mut names = archive.names();
        names.sort_unstable();
        assert_eq!(names, ["a.txt", "dir/b.txt", "empty.txt"]);
        let read = |name| archive.read(name, 23).expect("file is readable");
        assert_eq!(read("dir/b.txt"), b"second");
        assert_eq!(read("A.txt"), b"hello hello hello hello");
        assert_eq!(read("empty.txt"), b"");
        assert!(matches!(
            archive.read("a.txt", 22),
            Err(ArchiveError::TooLarge { .. })
        ));
    }

    #[test]
    fn damage_is_an_error() {
        for at in 0..SAMPLE.len() {
            let mut data = SAMPLE;
            data[at] ^= 0x55;
            let Ok(archive) = SevenZArchive::new(Arc::from(&data[..])) else {
                continue;
            };
            for name in archive.names() {
                let _ = archive.read(&name, 1000);
            }
        }
        for length in 0..SAMPLE.len() {
            assert!(SevenZArchive::new(Arc::from(&SAMPLE[..length])).is_err());
        }
    }
}
