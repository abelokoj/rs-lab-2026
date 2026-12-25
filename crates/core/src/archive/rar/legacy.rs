//! The compression of RAR 2.0 and RAR 2.9 to 4.x.

use super::super::crc32;
use super::bits::Bits;
use super::filter::{CallFormat, Filter, FilterKind};
use super::huffman::{Huffman, RecentDistances, read_code_lengths, read_length};
use super::window::Window;
use super::{Failure, Unpacker};

/// Most filter programs that one file may define.
const MAX_PROGRAMS: usize = 1024;

/// Most channels that a filter may have.
const MAX_CHANNELS: u32 = 1024;

/// Distances and extra bits of the matches that are two bytes long.
const SHORT_DISTANCES: [(u64, u32); 8] = [
    (1, 2),
    (5, 2),
    (9, 3),
    (17, 4),
    (33, 5),
    (65, 6),
    (129, 6),
    (193, 6),
];

/// Returns the smallest distance of a slot, and how many extra bits follow it.
fn distance_slot(slot: usize) -> (u64, u32) {
    let number = slot as u64;
    match slot {
        0..=3 => (1 + number, 0),
        4..=35 => {
            let extra = slot as u32 / 2 - 1;
            (1 + ((2 | (number & 1)) << extra), extra)
        }
        36..=47 => (1 + ((number - 32) << 16), 16),
        _ => (1 + ((number - 44) << 18), 18),
    }
}

fn read_short_distance(slot: usize, bits: &mut Bits<'_>) -> u64 {
    let (base, extra) = SHORT_DISTANCES[slot & 7];
    base + u64::from(bits.take(extra))
}

/// Far matches are never as short as near ones, so their length is stored smaller.
fn length_bonus(distance: u64) -> u64 {
    u64::from(distance >= 0x2000) + u64::from(distance >= 0x40000)
}

/// Repeats earlier data without going past the end of the file.
fn copy(window: &mut Window, size: u64, length: u64, distance: u64) -> Result<(), Failure> {
    window.copy(length.min(size.saturating_sub(window.written())), distance)
}

const MISSING_CODES: Failure = Failure::Damaged("compressed data has no code table");

/// Unpacks RAR 2.0 data, except for its multimedia mode.
pub(super) struct Rar20 {
    codes: Option<Codes20>,
    lengths: [u8; Self::MAIN + Self::DISTANCE + Self::REPEAT],
    recent: RecentDistances,
    last_length: u64,
}

struct Codes20 {
    main: Huffman,
    distance: Huffman,
    repeat: Huffman,
}

impl Rar20 {
    const MAIN: usize = 298;
    const DISTANCE: usize = 48;
    const REPEAT: usize = 28;
    /// The main symbol that announces new codes.
    const NEW_CODES: usize = 269;

    pub(super) fn new() -> Self {
        Self {
            codes: None,
            lengths: [0; Self::MAIN + Self::DISTANCE + Self::REPEAT],
            recent: RecentDistances::default(),
            last_length: 0,
        }
    }

    fn read_codes(&mut self, bits: &mut Bits<'_>) -> Result<(), Failure> {
        let flags = bits.take(2);
        if flags & 2 != 0 {
            return Err(Failure::Unsupported("RAR 2.0 multimedia compression"));
        }
        if flags & 1 == 0 {
            self.lengths.fill(0);
        }
        let mut levels = [0_u8; 19];
        for level in &mut levels {
            *level = bits.take(4) as u8;
        }
        let code = Huffman::new(&levels);
        let mut at = 0;
        while at < self.lengths.len() {
            bits.check()?;
            let symbol = code.decode(bits)?;
            let (count, value) = match symbol {
                0..=15 => (1, (self.lengths[at] + symbol as u8) & 15),
                16 => {
                    let before = at
                        .checked_sub(1)
                        .ok_or(Failure::Damaged("compressed data repeats nothing"))?;
                    (3 + bits.take(2), self.lengths[before])
                }
                17 => (3 + bits.take(3), 0),
                _ => (11 + bits.take(7), 0),
            };
            let end = self.lengths.len().min(at + count as usize);
            self.lengths[at..end].fill(value);
            at = end;
        }
        bits.check()?;
        let (main, rest) = self.lengths.split_at(Self::MAIN);
        let (distance, repeat) = rest.split_at(Self::DISTANCE);
        self.codes = Some(Codes20 {
            main: Huffman::new(main),
            distance: Huffman::new(distance),
            repeat: Huffman::new(repeat),
        });
        Ok(())
    }
}

impl Unpacker for Rar20 {
    fn unpack(
        &mut self,
        packed: &[u8],
        size: u64,
        window: &mut Window,
    ) -> Result<Vec<Filter>, Failure> {
        let mut bits = Bits::new(packed);
        if self.codes.is_none() {
            self.read_codes(&mut bits)?;
        }
        while window.written() < size {
            bits.check()?;
            let codes = self.codes.as_ref().ok_or(MISSING_CODES)?;
            let symbol = codes.main.decode(&mut bits)?;
            let (length, distance) = match symbol {
                0..=255 => {
                    window.push(symbol as u8);
                    continue;
                }
                256 => (self.last_length, self.recent.get(0)),
                257..=260 => {
                    let distance = self.recent.get(symbol - 257);
                    let slot = codes.repeat.decode(&mut bits)?;
                    let bonus = u64::from(distance >= 0x101) + length_bonus(distance);
                    (2 + read_length(slot, &mut bits) + bonus, distance)
                }
                261..=268 => (2, read_short_distance(symbol - 261, &mut bits)),
                Self::NEW_CODES => {
                    self.read_codes(&mut bits)?;
                    continue;
                }
                _ => {
                    let length = 3 + read_length(symbol - 270, &mut bits);
                    let (base, extra) = distance_slot(codes.distance.decode(&mut bits)?);
                    let distance = base + u64::from(bits.take(extra));
                    (length + length_bonus(distance), distance)
                }
            };
            // The first match may repeat "the last one" although there is none.
            if length > 0 {
                self.recent.add(distance);
                self.last_length = length;
                copy(window, size, length, distance)?;
            }
        }
        // In a solid archive, the codes for the next file may follow.
        if bits.remaining() >= 40 {
            let codes = self.codes.as_ref().ok_or(MISSING_CODES)?;
            let has_codes = matches!(codes.main.decode(&mut bits), Ok(Self::NEW_CODES));
            if has_codes && self.read_codes(&mut bits).is_err() {
                self.codes = None;
            }
        }
        Ok(Vec::new())
    }
}

/// Unpacks RAR 2.9 to 4.x data, except for its `PPMd` mode.
pub(super) struct Rar29 {
    codes: Option<Codes29>,
    lengths: [u8; Self::MAIN + Self::DISTANCE + Self::LOW + Self::REPEAT],
    recent: RecentDistances,
    last_length: u64,
    low: LowBits,
    programs: Vec<Program>,
    current_program: usize,
}

struct Codes29 {
    main: Huffman,
    distance: Huffman,
    /// The lowest four bits of long distances.
    low: Huffman,
    repeat: Huffman,
}

/// The state of the lowest four bits of long distances, which often repeat.
#[derive(Default)]
struct LowBits {
    last: u64,
    repeats: u32,
}

impl LowBits {
    fn read(&mut self, code: &Huffman, bits: &mut Bits<'_>) -> Result<u64, Failure> {
        if self.repeats > 0 {
            self.repeats -= 1;
            return Ok(self.last);
        }
        match code.decode(bits)? {
            16 => self.repeats = 15,
            value => self.last = value as u64,
        }
        Ok(self.last)
    }
}

/// A filter program that the archive defined.
struct Program {
    kind: StandardProgram,
    /// Size of the data it last worked on.
    length: u32,
}

/// RAR 3 filters are programs for a virtual machine, but the packer only ever writes a few. They
/// are recognized by their size and checksum and done directly.
#[derive(Clone, Copy)]
enum StandardProgram {
    Calls,
    CallsAndJumps,
    Delta,
    Rgb,
    Audio,
    Unknown,
}

impl StandardProgram {
    fn recognize(code: &[u8]) -> Self {
        match (code.len(), crc32(code)) {
            (53, 0xAD57_6887) => Self::Calls,
            (57, 0x3CD7_E57E) => Self::CallsAndJumps,
            (29, 0x0E06_077D) => Self::Delta,
            (149, 0x1C2C_5DC8) => Self::Rgb,
            (216, 0xBC85_E701) => Self::Audio,
            _ => Self::Unknown,
        }
    }

    /// Turns a program and the start values of its registers into a filter.
    fn with_registers(self, registers: [u32; 7]) -> Result<FilterKind, Failure> {
        let has_channels = (1..=MAX_CHANNELS).contains(&registers[0]);
        let channels = registers[0] as usize;
        Ok(match self {
            Self::Calls => FilterKind::X86 {
                jumps: false,
                format: CallFormat::Rar4,
            },
            Self::CallsAndJumps => FilterKind::X86 {
                jumps: true,
                format: CallFormat::Rar4,
            },
            Self::Delta if has_channels => FilterKind::Delta { channels },
            Self::Audio if has_channels => FilterKind::Audio { channels },
            Self::Rgb if registers[0] >= 3 && registers[1] <= 2 => FilterKind::Rgb {
                stride: registers[0] as usize,
                first_red: registers[1] as usize,
            },
            Self::Delta | Self::Audio | Self::Rgb => {
                return Err(Failure::Damaged("a filter has wrong settings"));
            }
            Self::Unknown => FilterKind::Unknown,
        })
    }
}

impl Rar29 {
    const MAIN: usize = 299;
    const DISTANCE: usize = 60;
    const LOW: usize = 17;
    const REPEAT: usize = 28;

    pub(super) fn new() -> Self {
        Self {
            codes: None,
            lengths: [0; Self::MAIN + Self::DISTANCE + Self::LOW + Self::REPEAT],
            recent: RecentDistances::default(),
            last_length: 0,
            low: LowBits::default(),
            programs: Vec::new(),
            current_program: 0,
        }
    }

    fn read_codes(&mut self, bits: &mut Bits<'_>) -> Result<(), Failure> {
        bits.align_to_byte();
        let flags = bits.take(2);
        if flags & 2 != 0 {
            return Err(Failure::Unsupported("RAR PPMd compression"));
        }
        if flags & 1 == 0 {
            self.lengths.fill(0);
        }
        self.low = LowBits::default();
        read_code_lengths(bits, &mut self.lengths)?;
        let (main, rest) = self.lengths.split_at(Self::MAIN);
        let (distance, rest) = rest.split_at(Self::DISTANCE);
        let (low, repeat) = rest.split_at(Self::LOW);
        self.codes = Some(Codes29 {
            main: Huffman::new(main),
            distance: Huffman::new(distance),
            low: Huffman::new(low),
            repeat: Huffman::new(repeat),
        });
        Ok(())
    }

    /// Reads a filter. `written` is how much of the file is done.
    fn read_filter(&mut self, bits: &mut Bits<'_>, written: u64) -> Result<Filter, Failure> {
        let flags = bits.take(8);
        let size = match flags & 7 {
            6 => bits.take(8) + 7,
            7 => bits.take(16),
            size => size + 1,
        };
        let description = read_bytes(bits, size)?;
        let mut description = Bits::new(&description);

        let index = if flags & 0x80 == 0 {
            self.current_program
        } else {
            match read_number(&mut description) {
                0 => {
                    self.programs.clear();
                    0
                }
                number => number as usize - 1,
            }
        };
        if index > self.programs.len() || index >= MAX_PROGRAMS {
            return Err(Failure::Damaged("a filter program is missing"));
        }
        self.current_program = index;

        let mut start = u64::from(read_number(&mut description));
        if flags & 0x40 != 0 {
            start += 258;
        }
        let length = if flags & 0x20 != 0 {
            read_number(&mut description)
        } else {
            self.programs.get(index).map_or(0, |program| program.length)
        };
        let mut registers = [0; 7];
        if flags & 0x10 != 0 {
            let mask = description.take(7);
            for (number, register) in registers.iter_mut().enumerate() {
                if (mask >> number) & 1 == 1 {
                    *register = read_number(&mut description);
                }
            }
        }
        if index == self.programs.len() {
            let size = read_number(&mut description);
            let code = read_bytes(&mut description, size)?;
            self.programs.push(Program {
                kind: StandardProgram::recognize(&code),
                length,
            });
        }
        description.check()?;
        let program = &mut self.programs[index];
        program.length = length;
        Ok(Filter {
            start: written + start,
            length: length as usize,
            kind: program.kind.with_registers(registers)?,
        })
    }
}

impl Unpacker for Rar29 {
    fn unpack(
        &mut self,
        packed: &[u8],
        size: u64,
        window: &mut Window,
    ) -> Result<Vec<Filter>, Failure> {
        let mut bits = Bits::new(packed);
        let mut filters = Vec::new();
        if self.codes.is_none() {
            self.read_codes(&mut bits)?;
        }
        while bits.remaining() > 0 {
            let is_done = window.written() >= size;
            let codes = self.codes.as_ref().ok_or(MISSING_CODES)?;
            let symbol = match codes.main.decode(&mut bits) {
                Ok(symbol) => symbol,
                // Only the end mark matters after the last byte, and it may be missing.
                Err(_) if is_done => break,
                Err(failure) => return Err(failure),
            };
            let (length, distance) = match symbol {
                256 => {
                    let ends_file = bits.take(1) == 0;
                    if !ends_file {
                        self.read_codes(&mut bits)?;
                        continue;
                    }
                    // The next file of a solid archive may bring its own codes.
                    if bits.take(1) == 1 {
                        self.codes = None;
                    }
                    break;
                }
                _ if is_done => break,
                0..=255 => {
                    window.push(symbol as u8);
                    bits.check()?;
                    continue;
                }
                257 => {
                    let filter = self.read_filter(&mut bits, window.written())?;
                    filters.push(filter);
                    continue;
                }
                258 => (self.last_length, self.recent.get(0)),
                259..=262 => {
                    let distance = self.recent.reuse(symbol - 259);
                    let slot = codes.repeat.decode(&mut bits)?;
                    (2 + read_length(slot, &mut bits), distance)
                }
                263..=270 => {
                    let distance = read_short_distance(symbol - 263, &mut bits);
                    self.recent.add(distance);
                    (2, distance)
                }
                _ => {
                    let length = 3 + read_length(symbol - 271, &mut bits);
                    let slot = codes.distance.decode(&mut bits)?;
                    let (base, extra) = distance_slot(slot);
                    let distance = if slot > 9 {
                        let high = u64::from(bits.take(extra - 4)) << 4;
                        base + high + self.low.read(&codes.low, &mut bits)?
                    } else {
                        base + u64::from(bits.take(extra))
                    };
                    self.recent.add(distance);
                    (length + length_bonus(distance), distance)
                }
            };
            bits.check()?;
            // The first match may repeat "the last one" although there is none.
            if length > 0 {
                self.last_length = length;
                copy(window, size, length, distance)?;
            }
        }
        Ok(filters)
    }
}

fn read_bytes(bits: &mut Bits<'_>, count: u32) -> Result<Vec<u8>, Failure> {
    if count == 0 || bits.remaining() < u64::from(count) * 8 {
        return Err(Failure::Damaged("a filter ends early"));
    }
    Ok((0..count).map(|_| bits.take(8) as u8).collect())
}

/// Reads a number in the format of the RAR 3 virtual machine.
fn read_number(bits: &mut Bits<'_>) -> u32 {
    match bits.take(2) {
        0 => bits.take(4),
        1 if bits.peek(4) == 0 => {
            // A small negative number.
            bits.skip(4);
            0xFFFF_FF00 | bits.take(8)
        }
        1 => bits.take(8),
        2 => bits.take(16),
        _ => bits.take(32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_slots_follow_the_table() {
        for (slot, base, extra) in [
            (0, 0, 0),
            (3, 3, 0),
            (4, 4, 1),
            (9, 24, 3),
            (35, 196_608, 16),
            (36, 262_144, 16),
            (47, 983_040, 16),
            (48, 1_048_576, 18),
            (59, 3_932_160, 18),
        ] {
            assert_eq!(distance_slot(slot), (base + 1, extra), "slot {slot}");
        }
    }

    #[test]
    fn numbers_have_four_sizes() {
        for (bytes, want) in [
            ([0b0001_0100, 0, 0, 0, 0], 5),
            ([0b0111_1111, 0b1100_0000, 0, 0, 0], 0xFF),
            ([0b0100_0011, 0b1111_1100, 0, 0, 0], 0xFFFF_FFFF),
            ([0b1000_0000, 0b0000_0100, 0b0100_0000, 0, 0], 0x0011),
            ([0b1100_0000, 0, 0, 0, 0b0100_0000], 1),
        ] {
            assert_eq!(read_number(&mut Bits::new(&bytes)), want, "{bytes:?}");
        }
    }

    #[test]
    fn unsupported_modes_are_named() {
        let mut window = Window::default();
        let multimedia = Rar20::new().unpack(&[0x80; 9], 5, &mut window);
        assert!(matches!(multimedia, Err(Failure::Unsupported(_))));
        let ppmd = Rar29::new().unpack(&[0x80; 9], 5, &mut window);
        assert!(matches!(ppmd, Err(Failure::Unsupported(_))));
    }
}
