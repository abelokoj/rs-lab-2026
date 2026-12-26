use std::sync::Arc;

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress};

use crate::Limits;

use super::{Archive, ArchiveError, Decoded, NameIndex, conclude, decode_name, u16_at, u32_at};

const SIGNATURE: &[u8] = b"MSCF";
const HEADER_FIXED_SIZE: usize = 36;
const FOLDER_FIXED_SIZE: usize = 8;
const FILE_FIXED_SIZE: usize = 16;
const DATA_FIXED_SIZE: usize = 8;

const FLAG_PREV_CABINET: u16 = 0x0001;
const FLAG_NEXT_CABINET: u16 = 0x0002;
const FLAG_RESERVE_PRESENT: u16 = 0x0004;

const ATTR_NAME_IS_UTF8: u16 = 0x0080;
const CONTINUED_FOLDER_MIN: u16 = 0xFFFD;

const COMPRESS_TYPE_MASK: u16 = 0x000F;
const COMPRESS_NONE: u16 = 0x0000;
const COMPRESS_MSZIP: u16 = 0x0001;
const COMPRESS_QUANTUM: u16 = 0x0002;
const COMPRESS_LZX: u16 = 0x0003;

/// Maximum uncompressed size of a single `CFDATA` block in the cabinet format.
const MAX_BLOCK_UNCOMP: usize = 32_768;

/// Sliding LZ77 window size for `MSZIP` across `CFDATA` blocks in one folder.
const MSZIP_DICT_SIZE: usize = 32_768;

/// Maximum length accepted for a NUL-terminated cabinet string.
const MAX_STRING_LEN: usize = 4096;

/// A Microsoft Cabinet (`.cab`) archive.
///
/// Supports single-cabinet archives using uncompressed (`0x0000`) and `MSZIP` (`0x0001`) folders,
/// including cross-`CFDATA`-block 32 KiB sliding dictionary history.
#[derive(Debug)]
pub struct CabArchive {
    data: Arc<[u8]>,
    folders: Vec<Folder>,
    data_reserve: usize,
    index: NameIndex<Entry>,
}

#[derive(Debug, Clone, Copy)]
struct Folder {
    data_offset: usize,
    data_blocks: u16,
    compression: u16,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    size: u32,
    folder_offset: u32,
    folder_index: u16,
}

impl CabArchive {
    /// Reads the cabinet header, folder table, and file directory.
    ///
    /// # Errors
    ///
    /// Fails if the data does not begin with the `MSCF` signature, uses an unsupported cabinet
    /// format version, or has truncated header, folder, or file records.
    pub fn new(data: Arc<[u8]>) -> Result<Self, ArchiveError> {
        if !data.starts_with(SIGNATURE) {
            return Err(ArchiveError::UnknownFormat);
        }
        if data.len() < HEADER_FIXED_SIZE {
            return Err(ArchiveError::Malformed {
                reason: "cabinet header ends early",
            });
        }

        let files_offset = usize::try_from(u32_at(&data, 16).ok_or(ArchiveError::Malformed {
            reason: "cabinet file offset is missing",
        })?)
        .map_err(|_| ArchiveError::Malformed {
            reason: "cabinet file offset overflows address space",
        })?;
        let version_minor = data[24];
        let version_major = data[25];
        if version_major != 1 {
            return Err(ArchiveError::unsupported(format!(
                "cabinet version {version_major}.{version_minor}"
            )));
        }

        let folder_count = usize::from(u16_at(&data, 26).ok_or(ArchiveError::Malformed {
            reason: "cabinet folder count is missing",
        })?);
        let file_count = usize::from(u16_at(&data, 28).ok_or(ArchiveError::Malformed {
            reason: "cabinet file count is missing",
        })?);
        let flags = u16_at(&data, 30).ok_or(ArchiveError::Malformed {
            reason: "cabinet flags are missing",
        })?;

        let mut at = HEADER_FIXED_SIZE;
        let mut folder_reserve = 0_usize;
        let mut data_reserve = 0_usize;
        if flags & FLAG_RESERVE_PRESENT != 0 {
            let header_reserve = usize::from(u16_at(&data, at).ok_or(ArchiveError::Malformed {
                reason: "cabinet reserve header ends early",
            })?);
            folder_reserve = usize::from(*data.get(at + 2).ok_or(ArchiveError::Malformed {
                reason: "cabinet folder reserve size is missing",
            })?);
            data_reserve = usize::from(*data.get(at + 3).ok_or(ArchiveError::Malformed {
                reason: "cabinet data reserve size is missing",
            })?);
            at = at
                .checked_add(4)
                .and_then(|pos| pos.checked_add(header_reserve))
                .filter(|&pos| pos <= data.len())
                .ok_or(ArchiveError::Malformed {
                    reason: "cabinet header reserve extends past end of file",
                })?;
        }

        if flags & FLAG_PREV_CABINET != 0 {
            at = skip_cstring(&data, at)?;
            at = skip_cstring(&data, at)?;
        }
        if flags & FLAG_NEXT_CABINET != 0 {
            at = skip_cstring(&data, at)?;
            at = skip_cstring(&data, at)?;
        }

        let folder_stride =
            FOLDER_FIXED_SIZE
                .checked_add(folder_reserve)
                .ok_or(ArchiveError::Malformed {
                    reason: "cabinet folder record size overflows",
                })?;
        let max_possible_folders = data.len().saturating_sub(at) / folder_stride.max(1);
        if folder_count > max_possible_folders {
            return Err(ArchiveError::Malformed {
                reason: "cabinet folder table extends past end of file",
            });
        }

        let mut folders = Vec::with_capacity(folder_count);
        for _ in 0..folder_count {
            let data_offset =
                usize::try_from(u32_at(&data, at).ok_or(ArchiveError::Malformed {
                    reason: "cabinet folder offset is missing",
                })?)
                .map_err(|_| ArchiveError::Malformed {
                    reason: "cabinet folder offset overflows",
                })?;
            let data_blocks = u16_at(&data, at + 4).ok_or(ArchiveError::Malformed {
                reason: "cabinet folder block count is missing",
            })?;
            let compression = u16_at(&data, at + 6).ok_or(ArchiveError::Malformed {
                reason: "cabinet folder compression is missing",
            })?;
            folders.push(Folder {
                data_offset,
                data_blocks,
                compression,
            });
            at += folder_stride;
        }

        if files_offset > data.len() && file_count > 0 {
            return Err(ArchiveError::Malformed {
                reason: "cabinet file directory starts past end of file",
            });
        }

        let mut index = NameIndex::default();
        let mut file_at = files_offset;
        for _ in 0..file_count {
            if file_at
                .checked_add(FILE_FIXED_SIZE)
                .is_none_or(|end| end > data.len())
            {
                return Err(ArchiveError::Malformed {
                    reason: "cabinet file entry ends early",
                });
            }
            let size = u32_at(&data, file_at).ok_or(ArchiveError::Malformed {
                reason: "cabinet file size is missing",
            })?;
            let folder_offset = u32_at(&data, file_at + 4).ok_or(ArchiveError::Malformed {
                reason: "cabinet file folder offset is missing",
            })?;
            let folder_index = u16_at(&data, file_at + 8).ok_or(ArchiveError::Malformed {
                reason: "cabinet file folder index is missing",
            })?;
            let attribs = u16_at(&data, file_at + 14).ok_or(ArchiveError::Malformed {
                reason: "cabinet file attributes are missing",
            })?;
            let (raw_name, next_at) = read_cstring(&data, file_at + FILE_FIXED_SIZE)?;
            file_at = next_at;

            let name = if attribs & ATTR_NAME_IS_UTF8 != 0 {
                String::from_utf8_lossy(raw_name).into_owned()
            } else {
                decode_name(raw_name)
            };
            if !name.ends_with(['/', '\\']) {
                index.insert(
                    &name,
                    Entry {
                        size,
                        folder_offset,
                        folder_index,
                    },
                );
            }
        }

        Ok(Self {
            data,
            folders,
            data_reserve,
            index,
        })
    }

    fn unpack_entry(
        &self,
        folder: Folder,
        entry: Entry,
        limit: usize,
    ) -> Result<Decoded, ArchiveError> {
        let method = folder.compression & COMPRESS_TYPE_MASK;
        match method {
            COMPRESS_NONE | COMPRESS_MSZIP => {}
            COMPRESS_QUANTUM => {
                return Err(ArchiveError::unsupported("cabinet Quantum compression"));
            }
            COMPRESS_LZX => {
                return Err(ArchiveError::unsupported("cabinet LZX compression"));
            }
            other => {
                return Err(ArchiveError::unsupported(format!(
                    "cabinet compression method {other}"
                )));
            }
        }

        let max_stream = Limits::default().max_decoded_stream;
        let want_start = usize::try_from(entry.folder_offset).map_err(|_| {
            ArchiveError::unsupported("cabinet folder offset overflows address space")
        })?;
        if want_start > max_stream {
            return Err(ArchiveError::unsupported(
                "cabinet folder offset exceeds decoded stream limit",
            ));
        }
        let want_len = usize::try_from(entry.size).unwrap_or(usize::MAX);
        if want_len == 0 {
            return Ok((Vec::new(), None));
        }

        let most = limit.saturating_add(1);
        let target_len = want_len.min(most);
        let want_end = want_start.saturating_add(target_len);

        let mut output = Vec::with_capacity(target_len.min(65_536));
        let mut folder_pos = 0_usize;
        let mut dict = if method == COMPRESS_MSZIP {
            vec![0_u8; MSZIP_DICT_SIZE]
        } else {
            Vec::new()
        };
        let mut dict_pos = 0_usize;
        let mut at = folder.data_offset;
        let mut problem: Option<String> = None;

        for _ in 0..folder.data_blocks {
            if folder_pos >= want_end {
                break;
            }
            let Some(csum) = u32_at(&self.data, at) else {
                problem = Some("cabinet data block header ends early".to_owned());
                break;
            };
            let Some(cb_data) = u16_at(&self.data, at + 4).map(usize::from) else {
                problem = Some("cabinet data block size is missing".to_owned());
                break;
            };
            let Some(cb_uncomp) = u16_at(&self.data, at + 6).map(usize::from) else {
                problem = Some("cabinet uncompressed block size is missing".to_owned());
                break;
            };
            if cb_uncomp > MAX_BLOCK_UNCOMP {
                problem = Some("cabinet data block exceeds 32 KiB uncompressed limit".to_owned());
                break;
            }

            let Some(payload_start) = at
                .checked_add(DATA_FIXED_SIZE)
                .and_then(|pos| pos.checked_add(self.data_reserve))
            else {
                problem = Some("cabinet data block offset overflows".to_owned());
                break;
            };
            let Some(payload_end) = payload_start.checked_add(cb_data) else {
                problem = Some("cabinet data block size overflows".to_owned());
                break;
            };
            let Some(payload) = self.data.get(payload_start..payload_end) else {
                problem = Some("cabinet data block is truncated".to_owned());
                break;
            };

            if csum != 0 {
                let header_after_csum = &self.data[at + 4..payload_start];
                let computed = cab_checksum(header_after_csum, cab_checksum(payload, 0));
                if computed != csum && problem.is_none() {
                    problem = Some("its checksum is wrong".to_owned());
                }
            }

            at = payload_end;

            match method {
                COMPRESS_NONE => {
                    if cb_data != cb_uncomp && problem.is_none() {
                        problem = Some("uncompressed cabinet block length mismatch".to_owned());
                    }
                    let slice_len = payload.len().min(cb_uncomp);
                    append_window(
                        &payload[..slice_len],
                        &mut folder_pos,
                        want_start,
                        want_end,
                        &mut output,
                    );
                }
                COMPRESS_MSZIP => {
                    let Some(mut deflate_input) = payload.strip_prefix(b"CK") else {
                        problem = Some("mszip block lacks CK signature".to_owned());
                        break;
                    };
                    let mut state = Box::<DecompressorOxide>::default();
                    let mut block_produced = 0_usize;
                    let mut block_failed = false;
                    loop {
                        let (status, consumed, produced) =
                            decompress(&mut state, deflate_input, &mut dict, dict_pos, 0);
                        deflate_input = deflate_input.get(consumed..).unwrap_or_default();
                        if produced > 0 {
                            let chunk = &dict[dict_pos..dict_pos + produced];
                            append_window(
                                chunk,
                                &mut folder_pos,
                                want_start,
                                want_end,
                                &mut output,
                            );
                            dict_pos = (dict_pos + produced) & (MSZIP_DICT_SIZE - 1);
                            block_produced += produced;
                        }
                        if block_produced > MAX_BLOCK_UNCOMP {
                            problem = Some("mszip block exceeds 32 KiB output".to_owned());
                            block_failed = true;
                            break;
                        }
                        match status {
                            TINFLStatus::Done => break,
                            TINFLStatus::HasMoreOutput => {
                                if produced == 0 {
                                    problem =
                                        Some("mszip decoder stalled without output".to_owned());
                                    block_failed = true;
                                    break;
                                }
                            }
                            TINFLStatus::FailedCannotMakeProgress => {
                                problem = Some("mszip deflate data ends early".to_owned());
                                block_failed = true;
                                break;
                            }
                            _ => {
                                problem = Some("mszip deflate data is invalid".to_owned());
                                block_failed = true;
                                break;
                            }
                        }
                    }
                    if block_failed {
                        break;
                    }
                    if block_produced != cb_uncomp && problem.is_none() {
                        problem = Some("mszip uncompressed length mismatch".to_owned());
                    }
                }
                _ => unreachable!("compression method was validated above"),
            }
        }

        if output.len() < want_len.min(most) && problem.is_none() {
            problem = Some("cabinet folder ended before file was complete".to_owned());
        }

        Ok((output, problem))
    }
}

impl Archive for CabArchive {
    fn names(&self) -> Vec<String> {
        self.index.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let (name, entry) = self.index.require(name)?;
        if entry.folder_index >= CONTINUED_FOLDER_MIN {
            return Err(ArchiveError::unsupported("multi-volume cabinet file"));
        }
        if u64::from(entry.size) > limit as u64 {
            return Err(ArchiveError::TooLarge {
                name: name.clone(),
                limit,
            });
        }
        let Some(&folder) = self.folders.get(usize::from(entry.folder_index)) else {
            return conclude(
                name,
                (Vec::new(), Some("its folder is missing".to_owned())),
                limit,
            );
        };
        let decoded = self.unpack_entry(folder, *entry, limit)?;
        conclude(name, decoded, limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.index.get(name).is_some()
    }
}

fn append_window(
    chunk: &[u8],
    folder_pos: &mut usize,
    want_start: usize,
    want_end: usize,
    output: &mut Vec<u8>,
) {
    let chunk_start = *folder_pos;
    let chunk_end = chunk_start.saturating_add(chunk.len());
    *folder_pos = chunk_end;

    let copy_start = chunk_start.max(want_start);
    let copy_end = chunk_end.min(want_end);
    if copy_start < copy_end {
        output.extend_from_slice(&chunk[copy_start - chunk_start..copy_end - chunk_start]);
    }
}

fn read_cstring(data: &[u8], start: usize) -> Result<(&[u8], usize), ArchiveError> {
    let rest = data.get(start..).ok_or(ArchiveError::Malformed {
        reason: "cabinet string starts past end of file",
    })?;
    let search = &rest[..rest.len().min(MAX_STRING_LEN)];
    let nul = search
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(ArchiveError::Malformed {
            reason: "cabinet string lacks NUL terminator",
        })?;
    Ok((&search[..nul], start + nul + 1))
}

fn skip_cstring(data: &[u8], start: usize) -> Result<usize, ArchiveError> {
    read_cstring(data, start).map(|(_, next)| next)
}

/// Computes Microsoft's `CSUMCompute` 32-bit XOR checksum over `bytes` starting from `seed`.
fn cab_checksum(bytes: &[u8], seed: u32) -> u32 {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    let mut sum = chunks
        .iter()
        .fold(seed, |acc, &word| acc ^ u32::from_le_bytes(word));
    let tail = match *remainder {
        [b0, b1, b2] => (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2),
        [b0, b1] => (u32::from(b0) << 8) | u32::from(b1),
        [b0] => u32::from(b0),
        [] => 0,
        _ => unreachable!("remainder of as_chunks::<4> has length 0..=3"),
    };
    sum ^= tail;
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RawBlock {
        payload: Vec<u8>,
        uncomp_len: u16,
    }

    fn build_cab(
        compression: u16,
        blocks: &[RawBlock],
        files: &[(&str, u32, u32, u16)],
    ) -> Vec<u8> {
        let folder_count = 1_u16;
        let file_count = u16::try_from(files.len()).expect("test file count fits u16");
        let files_offset = HEADER_FIXED_SIZE + FOLDER_FIXED_SIZE;

        let mut file_dir = Vec::new();
        for &(name, size, folder_offset, attribs) in files {
            file_dir.extend_from_slice(&size.to_le_bytes());
            file_dir.extend_from_slice(&folder_offset.to_le_bytes());
            file_dir.extend_from_slice(&0_u16.to_le_bytes());
            file_dir.extend_from_slice(&0_u16.to_le_bytes());
            file_dir.extend_from_slice(&0_u16.to_le_bytes());
            file_dir.extend_from_slice(&attribs.to_le_bytes());
            file_dir.extend_from_slice(name.as_bytes());
            file_dir.push(0);
        }

        let data_offset = files_offset + file_dir.len();
        let mut cfdata = Vec::new();
        for block in blocks {
            let cb_data = u16::try_from(block.payload.len()).expect("block fits u16");
            let mut size_hdr = [0_u8; 4];
            size_hdr[..2].copy_from_slice(&cb_data.to_le_bytes());
            size_hdr[2..].copy_from_slice(&block.uncomp_len.to_le_bytes());
            let csum = cab_checksum(&size_hdr, cab_checksum(&block.payload, 0));
            cfdata.extend_from_slice(&csum.to_le_bytes());
            cfdata.extend_from_slice(&size_hdr);
            cfdata.extend_from_slice(&block.payload);
        }

        let cab_size = u32::try_from(data_offset + cfdata.len()).expect("cabinet size fits u32");
        let mut out = Vec::with_capacity(data_offset + cfdata.len());
        out.extend_from_slice(SIGNATURE);
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&cab_size.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(
            &u32::try_from(files_offset)
                .expect("files offset fits u32")
                .to_le_bytes(),
        );
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.push(3);
        out.push(1);
        out.extend_from_slice(&folder_count.to_le_bytes());
        out.extend_from_slice(&file_count.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0x1234_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());

        // CFFOLDER
        out.extend_from_slice(
            &u32::try_from(data_offset)
                .expect("data offset fits u32")
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u16::try_from(blocks.len())
                .expect("block count fits u16")
                .to_le_bytes(),
        );
        out.extend_from_slice(&compression.to_le_bytes());

        out.extend_from_slice(&file_dir);
        out.extend_from_slice(&cfdata);
        out
    }

    #[test]
    fn uncompressed_cabinet_reads_normalized_entries_and_auto_detects() {
        let mut folder_stream = Vec::new();
        folder_stream.extend_from_slice(b"first file bytes!");
        folder_stream.extend_from_slice(b"second-entry-payload");

        let cab_bytes = build_cab(
            COMPRESS_NONE,
            &[RawBlock {
                payload: folder_stream,
                uncomp_len: 37,
            }],
            &[
                ("..\\docs\\readme.txt", 17, 0, 0),
                ("sub\\page_02.bin", 20, 17, ATTR_NAME_IS_UTF8),
            ],
        );

        let opened = super::super::open(Arc::from(cab_bytes.as_slice()))
            .expect("archive::open recognizes MSCF cabinet");
        assert_eq!(opened.names(), ["docs/readme.txt", "sub/page_02.bin"]);
        assert!(opened.contains("DOCS/README.TXT"));
        assert_eq!(
            opened
                .read("docs/readme.txt", 64)
                .expect("first file readable"),
            b"first file bytes!"
        );
        assert_eq!(
            opened
                .read("sub/page_02.bin", 20)
                .expect("second file readable"),
            b"second-entry-payload"
        );
        assert!(matches!(
            opened.read("sub/page_02.bin", 19),
            Err(ArchiveError::TooLarge { .. })
        ));
    }

    #[test]
    fn mszip_preserves_32k_sliding_dictionary_across_cfdata_blocks() {
        let mut block0_plain = vec![b'.'; MAX_BLOCK_UNCOMP - 4];
        block0_plain.extend_from_slice(b"MNOP");
        assert_eq!(block0_plain.len(), MAX_BLOCK_UNCOMP);

        let mut block0_payload = b"CK".to_vec();
        block0_payload.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(&block0_plain, 6));

        // Raw fixed-Huffman Deflate stream (bfinal=1, btype=01):
        // sym 258 (length = 4), distance code 3 (distance = 4 -> copies trailing "MNOP" from
        // block 0), followed by sym 256 (end-of-block).
        let block1_payload = b"CK\x03\x61\x00".to_vec();

        let cab_bytes = build_cab(
            COMPRESS_MSZIP,
            &[
                RawBlock {
                    payload: block0_payload,
                    uncomp_len: MAX_BLOCK_UNCOMP as u16,
                },
                RawBlock {
                    payload: block1_payload,
                    uncomp_len: 4,
                },
            ],
            &[
                ("head.bin", MAX_BLOCK_UNCOMP as u32, 0, 0),
                ("cross_block.txt", 8, (MAX_BLOCK_UNCOMP - 4) as u32, 0),
            ],
        );

        let archive =
            CabArchive::new(Arc::from(cab_bytes.as_slice())).expect("MSZIP cabinet opens");
        let spanned = archive
            .read("cross_block.txt", 16)
            .expect("cross-block MSZIP file unpacks");
        assert_eq!(spanned, b"MNOPMNOP");
    }

    #[test]
    fn damaged_checksum_reports_partial_bytes() {
        let mut cab_bytes = build_cab(
            COMPRESS_NONE,
            &[RawBlock {
                payload: b"hello cabinet".to_vec(),
                uncomp_len: 13,
            }],
            &[("note.txt", 13, 0, 0)],
        );
        let last = cab_bytes.len() - 1;
        cab_bytes[last] = b'!';

        let archive = CabArchive::new(Arc::from(cab_bytes)).expect("header remains valid");
        let err = archive
            .read("note.txt", 64)
            .expect_err("corrupted payload fails checksum");
        assert_eq!(
            err.into_partial().expect("damaged error carries partial"),
            b"hello cabine!"
        );
    }
}
