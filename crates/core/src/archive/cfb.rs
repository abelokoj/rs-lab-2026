use std::sync::Arc;

use super::{Archive, ArchiveError, NameIndex, available, bytes_at, conclude, u16_at, u32_at};

/// The first eight bytes of every compound file.
pub(super) const SIGNATURE: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

const HEADER_SIZE: usize = 512;
/// Sector numbers above this mark the end of a chain, a free sector, or a table.
const MAX_SECTOR: u32 = 0xFFFF_FFFA;
/// Entry numbers above this mean "none".
const MAX_ENTRY: u32 = 0xFFFF_FFFA;
const ENTRY_SIZE: usize = 128;
const MINI_SECTOR_SIZE: usize = 64;
/// Streams smaller than this are in the mini stream.
const MINI_STREAM_CUTOFF: u64 = 4096;

const KIND_STORAGE: u8 = 1;
const KIND_STREAM: u8 = 2;

/// Deepest storage read. Paths repeat the names above them, so depth multiplies memory use.
const MAX_STORAGE_DEPTH: usize = 128;
/// Total length of all paths.
const MAX_PATH_BYTES: usize = 64 << 20;

/// A compound file, the container of old Microsoft Office documents and other OLE data.
///
/// Storages appear as folders and streams as files.
#[derive(Debug)]
pub struct CfbArchive {
    data: Arc<[u8]>,
    sector_size: usize,
    /// For each sector, the one that follows it.
    fat: Vec<u32>,
    /// For each mini sector, the one that follows it.
    mini_fat: Vec<u32>,
    mini_stream: Vec<u8>,
    index: NameIndex<Stream>,
}

#[derive(Debug, Clone)]
struct Stream {
    first_sector: u32,
    size: u64,
}

impl CfbArchive {
    /// Reads the sector tables and the directory.
    ///
    /// # Errors
    ///
    /// Fails if the header or the directory cannot be read.
    pub fn new(data: Arc<[u8]>) -> Result<Self, ArchiveError> {
        let malformed = |reason| ArchiveError::Malformed { reason };
        if !data.starts_with(SIGNATURE) || data.len() < HEADER_SIZE {
            return Err(malformed("compound file has no header"));
        }
        let version = u16_at(&data, 26).unwrap_or_default();
        let sector_size = match u16_at(&data, 30) {
            Some(9) => 512,
            Some(12) => 4096,
            _ => return Err(malformed("compound file has a wrong sector size")),
        };
        let field = |at| u32_at(&data, at).unwrap_or(u32::MAX);

        let fat = read_fat(&data, sector_size);
        let sectors = Sectors {
            data: &data,
            size: sector_size,
            offset: sector_size,
            next: &fat,
        };
        let (directory, _) = sectors.read_chain(field(48), usize::MAX);
        let root = directory
            .get(..ENTRY_SIZE)
            .ok_or_else(|| malformed("compound file has no directory"))?;
        let (mini_stream, _) = sectors.read_chain(entry_field(root, 116), usize::MAX);
        let (mini_table, _) = sectors.read_chain(field(60), usize::MAX);
        let mini_fat = to_numbers(&mini_table).collect();
        let index = read_directory(&directory, version);
        Ok(Self {
            data,
            sector_size,
            fat,
            mini_fat,
            mini_stream,
            index,
        })
    }
}

impl Archive for CfbArchive {
    fn names(&self) -> Vec<String> {
        self.index.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let (name, stream) = self.index.require(name)?;
        let sectors = if stream.size < MINI_STREAM_CUTOFF {
            Sectors {
                data: &self.mini_stream,
                size: MINI_SECTOR_SIZE,
                offset: 0,
                next: &self.mini_fat,
            }
        } else {
            Sectors {
                data: &self.data,
                size: self.sector_size,
                offset: self.sector_size,
                next: &self.fat,
            }
        };
        let size = usize::try_from(stream.size).unwrap_or(usize::MAX);
        let wanted = size.min(limit.saturating_add(1));
        let (mut content, mut problem) = sectors.read_chain(stream.first_sector, wanted);
        content.truncate(wanted);
        if content.len() < wanted && problem.is_none() {
            problem = Some("its sectors end early");
        }
        conclude(name, (content, problem.map(str::to_owned)), limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.index.get(name).is_some()
    }
}

/// Equal parts of some data, linked into chains by a table.
struct Sectors<'data> {
    data: &'data [u8],
    size: usize,
    /// Where sector 0 starts.
    offset: usize,
    next: &'data [u32],
}

impl Sectors<'_> {
    fn sector(&self, number: u32) -> &[u8] {
        (number as usize)
            .checked_mul(self.size)
            .and_then(|start| start.checked_add(self.offset))
            .map_or(&[][..], |start| {
                available(self.data, start, self.size as u64)
            })
    }

    /// Reads a chain until it ends or has given `wanted` bytes. The last sector may go past that.
    fn read_chain(&self, first: u32, wanted: usize) -> (Vec<u8>, Option<&'static str>) {
        let mut content = Vec::new();
        let mut number = first;
        let mut steps = 0;
        while number < MAX_SECTOR && content.len() < wanted {
            // A chain longer than the table visits some sector twice.
            if steps >= self.next.len() {
                return (content, Some("its sectors form a loop"));
            }
            steps += 1;
            let sector = self.sector(number);
            content.extend_from_slice(sector);
            if sector.len() < self.size {
                return (content, Some("it reaches past the end of the archive"));
            }
            let Some(&next) = self.next.get(number as usize) else {
                return (content, Some("a sector is missing from the table"));
            };
            number = next;
        }
        (content, None)
    }
}

fn to_numbers(bytes: &[u8]) -> impl Iterator<Item = u32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
}

/// Collects the sector table, which is itself spread over sectors that the header lists.
fn read_fat(data: &[u8], sector_size: usize) -> Vec<u32> {
    let sectors = Sectors {
        data,
        size: sector_size,
        offset: sector_size,
        next: &[],
    };
    let sector_count = data.len().div_ceil(sector_size);
    let numbers_per_sector = sector_size / 4;

    let mut fat = Vec::new();
    let mut add = |number: u32| {
        // The table needs no more entries than there are sectors, however often a hostile
        // header lists the same part of it.
        if number < MAX_SECTOR && fat.len() < sector_count {
            fat.extend(to_numbers(sectors.sector(number)));
        }
    };
    to_numbers(&data[76..HEADER_SIZE]).for_each(&mut add);

    // Large files list the rest in a chain of sectors, each ending with the number of the next.
    let mut list = u32_at(data, 68).unwrap_or(u32::MAX);
    for _ in 0..sector_count {
        if list >= MAX_SECTOR {
            break;
        }
        let part = sectors.sector(list);
        to_numbers(part)
            .take(numbers_per_sector - 1)
            .for_each(&mut add);
        list = u32_at(part, sector_size - 4).unwrap_or(u32::MAX);
    }
    fat
}

/// Reads a number from a directory entry of [`ENTRY_SIZE`] bytes.
fn entry_field(entry: &[u8], at: usize) -> u32 {
    u32_at(entry, at).unwrap_or(u32::MAX)
}

/// Lists the streams. The entries form a tree of storages, and those of one storage form a
/// binary tree of their own.
fn read_directory(directory: &[u8], version: u16) -> NameIndex<Stream> {
    let mut index = NameIndex::default();
    let entries = directory.as_chunks::<ENTRY_SIZE>().0;
    let mut visited = vec![false; entries.len()];
    let mut path_bytes = 0;
    let first = entries
        .first()
        .map_or(u32::MAX, |root| entry_field(root, 76));
    let mut pending = vec![(first, String::new(), 0)];
    while let Some((number, folder, depth)) = pending.pop() {
        let position = number as usize;
        if number > MAX_ENTRY || position == 0 || visited.get(position) != Some(&false) {
            continue;
        }
        visited[position] = true;
        let entry: &[u8] = &entries[position];
        let path = format!("{folder}{}", entry_name(entry));
        path_bytes += path.len();
        if path_bytes > MAX_PATH_BYTES {
            break;
        }
        match entry[66] {
            KIND_STORAGE if depth < MAX_STORAGE_DEPTH => {
                pending.push((entry_field(entry, 76), format!("{path}/"), depth + 1));
            }
            KIND_STREAM => {
                let size = bytes_at(entry, 120).map_or(0, u64::from_le_bytes);
                // In version 3 files the upper half may hold garbage.
                let size = if version == 3 {
                    size & 0xFFFF_FFFF
                } else {
                    size
                };
                let first_sector = entry_field(entry, 116);
                index.insert(&path, Stream { first_sector, size });
            }
            _ => {}
        }
        pending.push((entry_field(entry, 72), folder.clone(), depth));
        pending.push((entry_field(entry, 68), folder, depth));
    }
    index
}

/// Decodes the UTF-16 name of an entry. Slashes are forbidden, so they cannot form folders.
fn entry_name(entry: &[u8]) -> String {
    let size = usize::from(u16_at(entry, 64).unwrap_or_default()).min(64);
    let units = entry[..size]
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .take_while(|&unit| unit != 0);
    char::decode_utf16(units)
        .map(|c| match c {
            Ok('/' | '\\') | Err(_) => '_',
            Ok(c) => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREE: u32 = u32::MAX;
    const END: u32 = 0xFFFF_FFFE;
    const TABLE: u32 = 0xFFFF_FFFD;

    fn entry(name: &str, kind: u8, links: [u32; 3], first_sector: u32, size: u64) -> Vec<u8> {
        let mut out: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let name_size = out.len() as u16 + 2;
        out.resize(64, 0);
        out.extend_from_slice(&name_size.to_le_bytes());
        out.extend_from_slice(&[kind, 1]);
        for link in links {
            out.extend_from_slice(&link.to_le_bytes());
        }
        out.resize(116, 0);
        out.extend_from_slice(&first_sector.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out
    }

    /// Sector 0 holds the table, 1 and 2 the directory, 3 the mini table, 4 the mini stream, and
    /// 5 to 12 a large stream.
    fn sample() -> Vec<u8> {
        let mut header = SIGNATURE.to_vec();
        header.resize(24, 0);
        for value in [0x3E_u16, 3, 0xFFFE, 9, 6] {
            header.extend_from_slice(&value.to_le_bytes());
        }
        header.resize(44, 0);
        for value in [1, 1, 0, 4096, 3, 1, END, 0, 0_u32] {
            header.extend_from_slice(&value.to_le_bytes());
        }
        header.resize(HEADER_SIZE, 0xFF);

        let mut fat = vec![TABLE, 2, END, END, END, 6, 7, 8, 9, 10, 11, 12, END];
        fat.resize(128, FREE);
        let mut mini_fat = vec![1, END];
        mini_fat.resize(128, FREE);
        let numbers = |list: Vec<u32>| list.into_iter().flat_map(u32::to_le_bytes);

        let mut out = header;
        out.extend(numbers(fat));
        out.extend(entry("Root Entry", 5, [FREE, FREE, 2], 4, 128));
        out.extend(entry("Large", KIND_STREAM, [FREE; 3], 5, 4096));
        out.extend(entry("Dir", KIND_STORAGE, [1, FREE, 3], 0, 0));
        out.extend(entry("Sm\u{e9}all", KIND_STREAM, [FREE; 3], 0, 100));
        out.resize(3 * 512 + 512, 0);
        out.extend(numbers(mini_fat));
        out.extend([b's'; 512]);
        out.extend([b'L'; 4096]);
        out
    }

    #[test]
    fn reads_large_and_small_streams() {
        let archive = CfbArchive::new(sample().into()).expect("archive can be opened");
        let mut names = archive.names();
        names.sort();
        assert_eq!(names, ["Dir/Sméall", "Large"]);
        assert_eq!(
            archive.read("dir/sméall", 100).expect("readable"),
            [b's'; 100]
        );
        assert_eq!(archive.read("Large", 4096).expect("readable"), [b'L'; 4096]);
        assert!(matches!(
            archive.read("Large", 4095),
            Err(ArchiveError::TooLarge { .. })
        ));
    }

    #[test]
    fn loops_end() {
        let mut data = sample();
        // Sector 6 of the large stream points back at sector 5.
        data[512 + 6 * 4..512 + 7 * 4].copy_from_slice(&5_u32.to_le_bytes());
        // The stream claims to be huge, so the loop would never satisfy it.
        let size = 512 + 512 + ENTRY_SIZE + 120;
        data[size..size + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        // The two streams' tree links point at each other.
        let left = 512 + 512 + ENTRY_SIZE + 68;
        data[left..left + 4].copy_from_slice(&2_u32.to_le_bytes());
        let archive = CfbArchive::new(data.into()).expect("archive can be opened");
        assert_eq!(archive.names().len(), 2);
        assert!(matches!(
            archive.read("Large", 1 << 30),
            Err(ArchiveError::Damaged { .. })
        ));
    }

    #[test]
    fn hostile_data_does_not_panic() {
        let data = sample();
        for length in (0..data.len()).step_by(37) {
            let _ = CfbArchive::new(Arc::from(&data[..length]));
        }
        for index in 24..2048 {
            let mut data = data.clone();
            data[index] ^= 0xFF;
            if let Ok(archive) = CfbArchive::new(data.into()) {
                for name in archive.names() {
                    let _ = archive.read(&name, 1 << 20);
                }
            }
        }
    }
}
