use super::Failure;

/// Calls are stored relative to this size.
const CALL_RANGE: u32 = 0x0100_0000;

/// A reversible change that the packer made to part of a file.
#[derive(Debug, Clone)]
pub(super) struct Filter {
    /// Offset of the changed part in the file.
    pub(super) start: u64,
    pub(super) length: usize,
    pub(super) kind: FilterKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FilterKind {
    /// The differences between bytes some distance apart, grouped by channel.
    Delta { channels: usize },
    /// Absolute targets of x86 calls, and also of jumps if `jumps` is set.
    X86 { jumps: bool, format: CallFormat },
    /// Absolute targets of ARM calls.
    Arm,
    /// A 24-bit picture, as differences from a prediction.
    Rgb { stride: usize, first_red: usize },
    /// Sound samples, as differences from a prediction.
    Audio { channels: usize },
    /// A program that is not one of the standard ones.
    Unknown,
}

/// How a call's own position is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CallFormat {
    /// From the start of the file.
    Rar4,
    /// The same, modulo [`CALL_RANGE`].
    Rar5,
}

/// Undoes the filters of a file, in order.
pub(super) fn apply_all(filters: &[Filter], file: &mut [u8]) -> Result<(), Failure> {
    // Filters rarely overlap. A hostile file could stack thousands on the same data.
    let mut work_left = (file.len() as u64).saturating_mul(8);
    for filter in filters {
        work_left = work_left
            .checked_sub(filter.length as u64)
            .ok_or(Failure::Damaged("too many filters"))?;
        let part = usize::try_from(filter.start)
            .ok()
            .and_then(|start| file.get_mut(start..start.checked_add(filter.length)?))
            .ok_or(Failure::Damaged("a filter reaches outside the file"))?;
        // Calls only ever count positions with 32 bits.
        let offset = filter.start as u32;
        match filter.kind {
            FilterKind::Delta { channels } => undo_delta(part, channels),
            FilterKind::X86 { jumps, format } => undo_x86(part, offset, jumps, format),
            FilterKind::Arm => undo_arm(part, offset),
            FilterKind::Rgb { stride, first_red } => undo_rgb(part, stride, first_red),
            FilterKind::Audio { channels } => undo_audio(part, channels),
            FilterKind::Unknown => return Err(Failure::Unsupported("RAR filter program")),
        }
    }
    Ok(())
}

fn undo_delta(data: &mut [u8], channels: usize) {
    let source = data.to_vec();
    let mut source = source.into_iter();
    for channel in 0..channels {
        let mut value = 0_u8;
        for (slot, difference) in data
            .iter_mut()
            .skip(channel)
            .step_by(channels)
            .zip(&mut source)
        {
            value = value.wrapping_sub(difference);
            *slot = value;
        }
    }
}

fn undo_x86(data: &mut [u8], offset: u32, jumps: bool, format: CallFormat) {
    let mut at = 0;
    while at + 4 < data.len() {
        let code = data[at];
        at += 1;
        if code != 0xE8 && !(jumps && code == 0xE9) {
            continue;
        }
        let field = &mut data[at..at + 4];
        let mut position = offset.wrapping_add(at as u32);
        if format == CallFormat::Rar5 {
            position %= CALL_RANGE;
        }
        let target = u32::from_le_bytes([field[0], field[1], field[2], field[3]]);
        let is_negative = |value: u32| value >> 31 == 1;
        let restored = if is_negative(target) {
            (!is_negative(target.wrapping_add(position))).then(|| target.wrapping_add(CALL_RANGE))
        } else {
            (target < CALL_RANGE).then(|| target.wrapping_sub(position))
        };
        if let Some(restored) = restored {
            field.copy_from_slice(&restored.to_le_bytes());
        }
        at += 4;
    }
}

fn undo_arm(data: &mut [u8], offset: u32) {
    for (index, code) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        // A call that is always taken.
        if code[3] == 0xEB {
            let target = u32::from_le_bytes([code[0], code[1], code[2], 0]);
            let position = offset.wrapping_add(index as u32 * 4) / 4;
            let bytes = target.wrapping_sub(position).to_le_bytes();
            code[..3].copy_from_slice(&bytes[..3]);
        }
    }
}

fn undo_rgb(data: &mut [u8], stride: usize, first_red: usize) {
    // A row narrower than one pixel would make the byte above a byte not restored yet.
    if stride < 3 {
        return;
    }
    let source = data.to_vec();
    let mut source = source.into_iter();
    for channel in 0..3 {
        let mut left = 0_u8;
        for at in (channel..data.len()).step_by(3) {
            let Some(difference) = source.next() else {
                return;
            };
            let predicted = match at.checked_sub(stride) {
                Some(above_left) => {
                    predict_from_neighbors(left, data[above_left + 3], data[above_left])
                }
                None => left,
            };
            left = predicted.wrapping_sub(difference);
            data[at] = left;
        }
    }
    // Red and blue are stored as differences from green.
    let end = data.len().saturating_sub(2);
    for at in (first_red..end).step_by(3) {
        let green = data[at + 1];
        data[at] = data[at].wrapping_add(green);
        data[at + 2] = data[at + 2].wrapping_add(green);
    }
}

/// Picks the neighbor closest to `left + above - above_left`, as the Paeth filter of PNG does.
fn predict_from_neighbors(left: u8, above: u8, above_left: u8) -> u8 {
    let [a, b, c] = [left, above, above_left].map(i32::from);
    let to_left = (b - c).abs();
    let to_above = (a - c).abs();
    let to_above_left = (a + b - 2 * c).abs();
    if to_left <= to_above && to_left <= to_above_left {
        left
    } else if to_above <= to_above_left {
        above
    } else {
        above_left
    }
}

fn undo_audio(data: &mut [u8], channels: usize) {
    let source = data.to_vec();
    let mut source = source.into_iter();
    for channel in 0..channels {
        let mut previous = 0_u8;
        let mut last_delta = 0_i32;
        // The last three deltas: the value itself, then differences of differences.
        let mut history = [0_i32; 3];
        let mut weights = [0_i32; 3];
        // The error of keeping the weights, then of lowering and raising each of them.
        let mut errors = [0_i64; 7];
        for (count, slot) in data.iter_mut().skip(channel).step_by(channels).enumerate() {
            let Some(difference) = source.next() else {
                return;
            };
            history = [last_delta, last_delta - history[0], history[1]];
            let sum: i32 = weights.iter().zip(history).map(|(w, h)| w * h).sum();
            let predicted = ((8 * i32::from(previous) + sum) >> 3) as u8;
            let value = predicted.wrapping_sub(difference);
            *slot = value;
            last_delta = i32::from(value.wrapping_sub(previous) as i8);
            previous = value;

            let error = i32::from(difference as i8) << 3;
            errors[0] += i64::from(error.abs());
            for (index, delta) in history.into_iter().enumerate() {
                errors[2 * index + 1] += i64::from((error - delta).abs());
                errors[2 * index + 2] += i64::from((error + delta).abs());
            }
            if count % 32 == 0 {
                let best = (0..errors.len()).min_by_key(|&i| errors[i]).unwrap_or(0);
                errors = [0; 7];
                if let Some(changed) = best.checked_sub(1) {
                    let weight = &mut weights[changed / 2];
                    if changed % 2 == 0 {
                        if *weight >= -16 {
                            *weight -= 1;
                        }
                    } else if *weight < 16 {
                        *weight += 1;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(kind: FilterKind, data: &[u8]) -> Vec<u8> {
        let mut file = data.to_vec();
        let filter = Filter {
            start: 0,
            length: file.len(),
            kind,
        };
        apply_all(&[filter], &mut file).expect("filter fits the file");
        file
    }

    #[test]
    fn delta_joins_the_channels() {
        // Channel 0 holds 10, 11, 12 and channel 1 holds 20, 20: both as falling differences.
        let packed = [246, 255, 255, 236, 0];
        let kind = FilterKind::Delta { channels: 2 };
        assert_eq!(apply(kind, &packed), [10, 20, 11, 20, 12]);
    }

    #[test]
    fn x86_calls_become_relative() {
        let kind = |jumps| FilterKind::X86 {
            jumps,
            format: CallFormat::Rar5,
        };
        let packed = [0x90, 0xE9, 0x12, 0, 0, 0, 0];
        assert_eq!(apply(kind(false), &packed), packed);
        // The target 0x12 less the position 2 of the field.
        assert_eq!(apply(kind(true), &packed), [0x90, 0xE9, 0x10, 0, 0, 0, 0]);
    }

    #[test]
    fn arm_calls_become_relative() {
        let packed = [0, 0, 0, 0, 5, 0, 0, 0xEB];
        assert_eq!(apply(FilterKind::Arm, &packed), [0, 0, 0, 0, 4, 0, 0, 0xEB]);
    }

    #[test]
    fn odd_sizes_do_not_panic() {
        for length in 0..70 {
            let data = vec![0xE8; length];
            for kind in [
                FilterKind::Delta { channels: 32 },
                FilterKind::X86 {
                    jumps: true,
                    format: CallFormat::Rar4,
                },
                FilterKind::Arm,
                FilterKind::Rgb {
                    stride: 6,
                    first_red: 2,
                },
                FilterKind::Audio { channels: 3 },
            ] {
                assert_eq!(apply(kind, &data).len(), length);
            }
        }
    }

    #[test]
    fn filters_stay_inside_the_file() {
        let filter = Filter {
            start: 5,
            length: 10,
            kind: FilterKind::Arm,
        };
        assert!(apply_all(std::slice::from_ref(&filter), &mut [0; 14]).is_err());
        assert!(apply_all(std::slice::from_ref(&filter), &mut [0; 15]).is_ok());
        assert!(apply_all(&vec![filter; 100], &mut [0; 15]).is_err());
    }
}
