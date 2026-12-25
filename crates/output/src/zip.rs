//! A small ZIP writer that streams and always gives the same bytes.

use std::io::{self, Write};

use crate::deflate::Deflater;

/// Version needed to extract: 2.0 for Deflate, 4.5 for ZIP64.
const VERSION: u16 = 20;
const VERSION_64: u16 = 45;
/// Names are UTF-8.
const FLAGS: u16 = 0x0800;
/// Midnight on the first day that ZIP dates can hold, 1980-01-01, so that files do not change.
const DATE: u16 = 0x0021;
/// Marks a size or offset that is only in the ZIP64 field.
const IN_ZIP64: u32 = u32::MAX;

/// How a file in a ZIP archive is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ZipMethod {
    /// Compressed.
    #[default]
    Deflate,
    /// As it is, for data that is already compressed.
    Stored,
}

impl ZipMethod {
    const fn code(self) -> u16 {
        match self {
            Self::Deflate => 8,
            Self::Stored => 0,
        }
    }
}

/// Everything the directory at the end needs to know about a file.
#[derive(Debug)]
struct Record {
    name: String,
    method: ZipMethod,
    crc: u32,
    packed: u64,
    size: u64,
    offset: u64,
}

/// A file for a ZIP archive that is compressed in memory while it grows.
///
/// Several entries can grow at the same time. [`ZipWriter::append`] adds a finished one.
pub struct ZipEntry {
    name: String,
    crc: Crc,
    size: u64,
    data: Deflater<Vec<u8>>,
}

impl std::fmt::Debug for ZipEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZipEntry")
            .field("name", &self.name)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl ZipEntry {
    /// Starts an empty file.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            crc: Crc::default(),
            size: 0,
            data: Deflater::raw(Vec::new()),
        }
    }
}

impl Write for ZipEntry {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.data.write_all(data)?;
        self.crc.update(data);
        self.size += data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes a ZIP archive from its start to its end, without going back.
///
/// Dates are always 1980-01-01, so the same files give the same archive. Archives over 4 GiB or
/// with over 65,534 files use ZIP64.
///
/// # Examples
///
/// ```
/// use rupdf_output::{ZipMethod, ZipWriter};
///
/// # fn main() -> std::io::Result<()> {
/// let mut zip = ZipWriter::new(Vec::new());
/// zip.add("mimetype", b"application/epub+zip", ZipMethod::Stored)?;
/// let file = zip.finish()?;
/// assert_eq!(&file[30..38], b"mimetype");
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct ZipWriter<W> {
    out: W,
    offset: u64,
    records: Vec<Record>,
}

impl<W: Write> ZipWriter<W> {
    /// Starts an archive.
    #[must_use]
    pub const fn new(out: W) -> Self {
        Self {
            out,
            offset: 0,
            records: Vec::new(),
        }
    }

    /// Adds a file.
    ///
    /// # Errors
    ///
    /// Fails if writing fails or the name is over 65,535 bytes long.
    pub fn add(&mut self, name: &str, data: &[u8], method: ZipMethod) -> io::Result<()> {
        match method {
            ZipMethod::Deflate => {
                let mut entry = ZipEntry::new(name);
                entry.write_all(data)?;
                self.append(entry)
            }
            ZipMethod::Stored => {
                let mut crc = Crc::default();
                crc.update(data);
                let size = data.len() as u64;
                self.write_file(name.to_owned(), method, crc.value(), size, data)
            }
        }
    }

    /// Adds a file that was compressed in memory.
    ///
    /// # Errors
    ///
    /// Fails if writing fails or the name is over 65,535 bytes long.
    pub fn append(&mut self, entry: ZipEntry) -> io::Result<()> {
        let ZipEntry {
            name,
            crc,
            size,
            data,
        } = entry;
        let packed = data.finish()?;
        self.write_file(name, ZipMethod::Deflate, crc.value(), size, &packed)
    }

    fn write_file(
        &mut self,
        name: String,
        method: ZipMethod,
        crc: u32,
        size: u64,
        packed: &[u8],
    ) -> io::Result<()> {
        let record = Record {
            name,
            method,
            crc,
            packed: packed.len() as u64,
            size,
            offset: self.offset,
        };
        // In a local header, the ZIP64 field must hold both sizes or none.
        let is_large = record.packed.max(record.size) >= u64::from(IN_ZIP64);
        let extra = if is_large {
            zip64_field(&[record.size, record.packed])
        } else {
            Vec::new()
        };
        let mut header = Vec::with_capacity(30 + record.name.len() + extra.len());
        header.extend(b"PK\x03\x04");
        let version = if is_large { VERSION_64 } else { VERSION };
        header.extend(version.to_le_bytes());
        push_common(&mut header, &record, is_large, extra.len())?;
        header.extend(record.name.as_bytes());
        header.extend(extra);
        self.out.write_all(&header)?;
        self.out.write_all(packed)?;
        self.offset += header.len() as u64 + record.packed;
        self.records.push(record);
        Ok(())
    }

    /// Writes the directory and returns the output.
    ///
    /// # Errors
    ///
    /// Fails if writing fails.
    pub fn finish(mut self) -> io::Result<W> {
        let start = self.offset;
        let limit = u64::from(IN_ZIP64);
        let mut directory = Vec::new();
        for record in &self.records {
            let sizes_are_large = record.packed.max(record.size) >= limit;
            let mut wide = Vec::new();
            if sizes_are_large {
                wide.extend([record.size, record.packed]);
            }
            if record.offset >= limit {
                wide.push(record.offset);
            }
            let extra = if wide.is_empty() {
                Vec::new()
            } else {
                zip64_field(&wide)
            };
            let version = if wide.is_empty() { VERSION } else { VERSION_64 };
            directory.extend(b"PK\x01\x02");
            directory.extend(version.to_le_bytes());
            directory.extend(version.to_le_bytes());
            push_common(&mut directory, record, sizes_are_large, extra.len())?;
            // No comment, first disk, no attributes.
            directory.extend([0; 10]);
            directory.extend(clamped(record.offset).to_le_bytes());
            directory.extend(record.name.as_bytes());
            directory.extend(extra);
        }
        let size = directory.len() as u64;
        let count = self.records.len() as u64;
        if count >= u64::from(u16::MAX) || size.max(start) >= limit {
            let position = start + size;
            directory.extend(b"PK\x06\x06");
            // Size of the rest of this record.
            directory.extend(44_u64.to_le_bytes());
            directory.extend(VERSION_64.to_le_bytes());
            directory.extend(VERSION_64.to_le_bytes());
            directory.extend([0; 8]);
            for value in [count, count, size, start] {
                directory.extend(value.to_le_bytes());
            }
            directory.extend(b"PK\x06\x07\0\0\0\0");
            directory.extend(position.to_le_bytes());
            directory.extend(1_u32.to_le_bytes());
        }
        directory.extend(b"PK\x05\x06\0\0\0\0");
        let short_count = u16::try_from(count).unwrap_or(u16::MAX);
        directory.extend(short_count.to_le_bytes());
        directory.extend(short_count.to_le_bytes());
        directory.extend(clamped(size).to_le_bytes());
        directory.extend(clamped(start).to_le_bytes());
        directory.extend([0; 2]);
        self.out.write_all(&directory)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

/// The fields that a local header and a directory entry share.
fn push_common(
    out: &mut Vec<u8>,
    record: &Record,
    sizes_are_in_zip64: bool,
    extra: usize,
) -> io::Result<()> {
    let name = u16::try_from(record.name.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file name is too long"))?;
    let (packed, size) = if sizes_are_in_zip64 {
        (IN_ZIP64, IN_ZIP64)
    } else {
        (clamped(record.packed), clamped(record.size))
    };
    for value in [FLAGS, record.method.code(), 0, DATE] {
        out.extend(value.to_le_bytes());
    }
    for value in [record.crc, packed, size] {
        out.extend(value.to_le_bytes());
    }
    out.extend(name.to_le_bytes());
    // At most 28 bytes.
    out.extend((extra as u16).to_le_bytes());
    Ok(())
}

fn zip64_field(values: &[u64]) -> Vec<u8> {
    let mut field = vec![1, 0];
    field.extend((values.len() as u16 * 8).to_le_bytes());
    field.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    field
}

fn clamped(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(IN_ZIP64)
}

/// The checksum of ZIP files.
#[derive(Debug, Clone, Copy)]
struct Crc(u32);

impl Default for Crc {
    fn default() -> Self {
        Self(u32::MAX)
    }
}

impl Crc {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut index = 0;
        while index < 256 {
            let mut value = index as u32;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 == 1 {
                    value >> 1 ^ 0xEDB8_8320
                } else {
                    value >> 1
                };
                bit += 1;
            }
            table[index] = value;
            index += 1;
        }
        table
    };

    fn update(&mut self, data: &[u8]) {
        static TABLE: [u32; 256] = Crc::TABLE;
        for byte in data {
            let index = usize::from(self.0 as u8 ^ byte);
            self.0 = TABLE[index] ^ self.0 >> 8;
        }
    }

    const fn value(self) -> u32 {
        !self.0
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::archive;

    use super::*;

    #[test]
    fn checksum_matches_the_published_value() {
        let mut crc = Crc::default();
        crc.update(b"1234");
        crc.update(b"56789");
        assert_eq!(crc.value(), 0xCBF4_3926);
    }

    #[test]
    fn archives_read_back() {
        let make = || -> io::Result<Vec<u8>> {
            let mut zip = ZipWriter::new(Vec::new());
            zip.add("mimetype", b"text", ZipMethod::Stored)?;
            let mut entry = ZipEntry::new("dir/\u{e4}.xml");
            for _ in 0..1000 {
                entry.write_all(b"<repeat/>")?;
            }
            zip.append(entry)?;
            zip.add("empty", b"", ZipMethod::Deflate)?;
            zip.finish()
        };
        let file = make().expect("memory");
        assert_eq!(file, make().expect("memory"));
        assert!(file.len() < 1000);
        let zip = archive::open(file.into()).expect("a ZIP file");
        assert_eq!(zip.names(), ["mimetype", "dir/\u{e4}.xml", "empty"]);
        let large = zip.read("dir/\u{e4}.xml", 1 << 20).expect("entry");
        assert_eq!(large, b"<repeat/>".repeat(1000));
        assert_eq!(zip.read("empty", 10).expect("entry"), b"");
    }

    #[test]
    fn many_files_use_zip64() {
        let mut zip = ZipWriter::new(Vec::new());
        for index in 0..65_535 {
            zip.add(&index.to_string(), b"", ZipMethod::Stored)
                .expect("memory");
        }
        let file = zip.finish().expect("memory");
        let end = &file[file.len() - 22..];
        assert_eq!(&end[8..12], [0xff; 4]);
        assert_eq!(&file[file.len() - 42..file.len() - 38], b"PK\x06\x07");
    }
}
