use std::io::Cursor;
use std::sync::Arc;

use super::{
    Archive, ArchiveError, Decoded, NameIndex, available, conclude, copy_limited, decode_name,
    read_limited,
};

const BLOCK_SIZE: usize = 512;

/// A TAR archive: the original format, ustar, pax, and the GNU long names and sparse files.
#[derive(Debug)]
pub struct TarArchive {
    data: Arc<[u8]>,
    index: NameIndex<Body>,
    is_damaged: bool,
}

/// Where the content of a file is.
#[derive(Debug, Clone)]
enum Body {
    Whole {
        start: usize,
        size: u64,
    },
    /// A sparse file, by its position among all entries.
    Sparse {
        position: usize,
    },
}

impl TarArchive {
    /// Reads the list of files. After damage, the files before it stay available.
    ///
    /// # Errors
    ///
    /// Fails if the archive is damaged before its first file.
    pub fn new(data: Arc<[u8]>) -> Result<Self, ArchiveError> {
        let (index, is_damaged) = list(&data);
        if is_damaged && index.entries.is_empty() {
            return Err(ArchiveError::Malformed {
                reason: "tar archive has no readable files",
            });
        }
        Ok(Self {
            data,
            index,
            is_damaged,
        })
    }

    /// Returns `true` if the list of files ends early because of damage.
    #[must_use]
    pub fn is_damaged(&self) -> bool {
        self.is_damaged
    }

    fn read_sparse(&self, position: usize, limit: usize) -> Decoded {
        let mut archive = ::tar::Archive::new(Cursor::new(&*self.data));
        let entry = archive.entries().map(|mut entries| entries.nth(position));
        match entry {
            Ok(Some(Ok(entry))) => read_limited(entry, limit),
            _ => (Vec::new(), Some("its header is missing".to_owned())),
        }
    }
}

impl Archive for TarArchive {
    fn names(&self) -> Vec<String> {
        self.index.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let (name, body) = self.index.require(name)?;
        let decoded = match *body {
            Body::Whole { start, size } => {
                let content = available(&self.data, start, size);
                let is_short = (content.len() as u64) < size;
                let problem = is_short.then(|| "the archive ends early".to_owned());
                (copy_limited(content, limit), problem)
            }
            Body::Sparse { position } => self.read_sparse(position, limit),
        };
        conclude(name, decoded, limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.index.get(name).is_some()
    }
}

/// Lists the files, and tells whether damage cut the list short.
fn list(data: &[u8]) -> (NameIndex<Body>, bool) {
    let mut index = NameIndex::default();
    let mut archive = ::tar::Archive::new(Cursor::new(data));
    let Ok(entries) = archive.entries() else {
        return (index, true);
    };
    for (position, entry) in entries.enumerate() {
        let Ok(entry) = entry else {
            return (index, true);
        };
        let name = decode_name(&entry.path_bytes());
        let kind = entry.header().entry_type();
        if name.ends_with('/') {
            continue;
        }
        if kind.is_file() || kind.is_contiguous() {
            let start = usize::try_from(entry.raw_file_position()).unwrap_or(usize::MAX);
            let size = entry.size();
            index.insert(&name, Body::Whole { start, size });
        } else if kind.is_gnu_sparse() {
            index.insert(&name, Body::Sparse { position });
        } else if kind.is_hard_link() {
            // A hard link repeats a file that came earlier in the archive.
            let target = entry
                .link_name_bytes()
                .and_then(|target| index.get(&decode_name(&target)))
                .map(|(_, body)| body.clone());
            if let Some(body) = target {
                index.insert(&name, body);
            }
        }
    }
    (index, false)
}

/// Returns `true` if the data starts with a TAR header whose checksum is right.
///
/// The original format has no signature, so the checksum is the only sign.
pub(super) fn looks_like_tar(data: &[u8]) -> bool {
    let Some(header) = data.get(..BLOCK_SIZE) else {
        return false;
    };
    let field = std::str::from_utf8(&header[148..156]).unwrap_or_default();
    let digits = field.trim_matches(['\0', ' ']);
    let Ok(expected) = u32::from_str_radix(digits, 8) else {
        return false;
    };
    // The checksum field itself counts as eight spaces.
    let sum = |bytes: &[u8]| bytes.iter().map(|&byte| u32::from(byte)).sum::<u32>();
    header[0] != 0 && sum(header) - sum(&header[148..156]) + 8 * u32::from(b' ') == expected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(out: &mut Vec<u8>, name: &str, kind: u8, link: &str, content: &[u8]) {
        let mut header = [0_u8; BLOCK_SIZE];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..107].copy_from_slice(b"0000644");
        header[124..135].copy_from_slice(format!("{:011o}", content.len()).as_bytes());
        header[136..147].copy_from_slice(b"00000000000");
        header[148..156].copy_from_slice(b"        ");
        header[156] = kind;
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[257..265].copy_from_slice(b"ustar\x0000");
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(content);
        out.resize(out.len().next_multiple_of(BLOCK_SIZE), 0);
    }

    fn sample() -> Vec<u8> {
        let mut out = Vec::new();
        append(&mut out, "dir/", b'5', "", b"");
        append(&mut out, "dir/a.txt", b'0', "", b"alpha");
        append(&mut out, "pax", b'x', "", b"17 path=long/b.c\n");
        append(&mut out, "short", b'0', "", b"beta");
        append(&mut out, "copy", b'1', "dir/a.txt", b"");
        out
    }

    #[test]
    fn reads_files_long_names_and_links() {
        let mut data = sample();
        data.resize(data.len() + 1024, 0);
        assert!(looks_like_tar(&data));
        let archive = TarArchive::new(data.into()).expect("archive can be opened");
        assert!(!archive.is_damaged());
        assert_eq!(archive.names(), ["dir/a.txt", "long/b.c", "copy"]);
        assert_eq!(archive.read("dir/A.txt", 5).expect("readable"), b"alpha");
        assert_eq!(archive.read("long/b.c", 9).expect("readable"), b"beta");
        assert_eq!(archive.read("copy", 9).expect("readable"), b"alpha");
        assert!(matches!(
            archive.read("dir/a.txt", 4),
            Err(ArchiveError::TooLarge { .. })
        ));
    }

    #[test]
    fn damage_keeps_the_earlier_files() {
        let mut data = sample();
        let third = 3 * BLOCK_SIZE;
        data[third] ^= 1;
        let archive = TarArchive::new(data.into()).expect("first file is intact");
        assert!(archive.is_damaged());
        assert_eq!(archive.names(), ["dir/a.txt"]);

        let data = sample();
        let archive = TarArchive::new(Arc::from(&data[..2 * BLOCK_SIZE + 3])).expect("opens");
        let error = archive.read("dir/a.txt", 99).expect_err("file is cut off");
        assert_eq!(error.into_partial().as_deref(), Some(&b"alp"[..]));
    }

    #[test]
    fn other_data_is_not_tar() {
        assert!(!looks_like_tar(&[0; 1024]));
        assert!(!looks_like_tar(&[b'0'; 1024]));
        assert!(!looks_like_tar(b"short"));
        assert!(TarArchive::new(Arc::from(&[1_u8; 1024][..])).is_err());
    }
}
