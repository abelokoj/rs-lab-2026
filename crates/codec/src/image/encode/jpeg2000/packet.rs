//! Packets: the coded blocks of one resolution of one component, with a header that says how
//! long they are (T.800, Annex B.10).

use super::block::Block;

/// A packet being put together.
#[derive(Debug, Default)]
pub(super) struct Packet {
    /// What the header says about the blocks. The bit that says there are any comes first.
    header: HeaderBits,
    body: Vec<u8>,
}

impl Packet {
    /// Adds the blocks of a subband, `across` of them in each row.
    ///
    /// `bit_planes` is how many a decoder expects.
    pub(super) fn add(&mut self, blocks: &[Block], across: usize, bit_planes: u32) {
        if self.header.is_empty() {
            // The packet has a header even if all blocks turn out to be empty.
            self.header.put(1, 1);
        }
        if blocks.is_empty() {
            return;
        }
        // There is one layer, number 0. Blocks without data come in a layer that never does.
        let layers = blocks.iter().map(|block| u32::from(block.planes == 0));
        let mut inclusion = TagTree::new(layers.collect(), across);
        let missing = blocks
            .iter()
            .map(|block| bit_planes.saturating_sub(block.planes));
        let mut missing = TagTree::new(missing.collect(), across);
        for (i, block) in blocks.iter().enumerate() {
            inclusion.code(i, 1, &mut self.header);
            if block.planes == 0 {
                continue;
            }
            missing.code(i, u32::MAX, &mut self.header);

            let passes = block.passes();
            match passes {
                1 => self.header.put(0, 1),
                2 => self.header.put(0b10, 2),
                3..=5 => self.header.put(0b1100 | (passes - 3), 4),
                6..=36 => self.header.put(0b1111 << 5 | (passes - 6), 9),
                _ => self.header.put(0x1ff << 7 | (passes - 37), 16),
            }
            // The length has 3 bits, plus one for each doubling of the passes, plus one for
            // each 1 bit written here.
            let length = block.data.len() as u32;
            let doublings = passes.ilog2();
            let bits = (length.checked_ilog2().map_or(0, |log| log + 1)).max(3 + doublings);
            for _ in 3 + doublings..bits {
                self.header.put(1, 1);
            }
            self.header.put(0, 1);
            self.header.put(length, bits);
            self.body.extend(&block.data);
        }
    }

    pub(super) fn write(self, out: &mut Vec<u8>) {
        out.extend(self.header.finish());
        out.extend(self.body);
    }
}

/// Bits of a packet header. The bit after a byte of 0xff is always 0.
#[derive(Debug, Default)]
struct HeaderBits {
    out: Vec<u8>,
    /// Bits still free in the last byte.
    free: u32,
}

impl HeaderBits {
    fn is_empty(&self) -> bool {
        self.out.is_empty()
    }

    /// Writes the lowest `count` bits of `value`, highest first.
    fn put(&mut self, value: u32, count: u32) {
        for shift in (0..count).rev() {
            if self.free == 0 {
                self.free = if self.out.last() == Some(&0xff) { 7 } else { 8 };
                self.out.push(0);
            }
            self.free -= 1;
            if let Some(last) = self.out.last_mut() {
                *last |= ((value >> shift & 1) as u8) << self.free;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.out.last() == Some(&0xff) {
            self.out.push(0);
        }
        self.out
    }
}

/// Codes a grid of numbers by the smallest numbers of ever larger areas (B.10.2).
#[derive(Debug)]
struct TagTree {
    /// Grids from the numbers themselves up to a single node, each with its width.
    levels: Vec<(Vec<Node>, usize)>,
}

#[derive(Debug, Clone, Copy)]
struct Node {
    value: u32,
    /// The value is known to be at least this.
    low: u32,
    /// The value has been given away.
    known: bool,
}

impl TagTree {
    /// `values` holds at least one row of `width` numbers.
    fn new(values: Vec<u32>, width: usize) -> Self {
        let node = |value| Node {
            value,
            low: 0,
            known: false,
        };
        let mut levels = vec![(values.into_iter().map(node).collect::<Vec<_>>(), width)];
        while let Some((nodes, width)) = levels.last().filter(|(nodes, _)| nodes.len() > 1) {
            let width_above = width.div_ceil(2);
            let rows = nodes.len().div_ceil(*width).div_ceil(2);
            let mut above = vec![node(u32::MAX); width_above * rows];
            for (i, below) in nodes.iter().enumerate() {
                let parent = &mut above[i / width / 2 * width_above + i % width / 2];
                parent.value = parent.value.min(below.value);
            }
            levels.push((above, width_above));
        }
        Self { levels }
    }

    /// Tells a decoder whether number `i` is below `threshold`, and which it is in that case.
    fn code(&mut self, i: usize, threshold: u32, out: &mut HeaderBits) {
        let mut low = 0;
        let (x, y) = (i % self.levels[0].1, i / self.levels[0].1);
        for (level, (nodes, width)) in self.levels.iter_mut().enumerate().rev() {
            let node = &mut nodes[(y >> level) * *width + (x >> level)];
            low = low.max(node.low);
            while low < threshold && !node.known {
                if low == node.value {
                    out.put(1, 1);
                    node.known = true;
                } else {
                    out.put(0, 1);
                    low += 1;
                }
            }
            node.low = low;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_tree_gives_the_bits_of_the_standard() {
        // The example of B.10.2: 1 3 2 3 2 3, 2 2 1 4 3 2, 2 2 2 2 1 2.
        let values = vec![1, 3, 2, 3, 2, 3, 2, 2, 1, 4, 3, 2, 2, 2, 2, 2, 1, 2];
        let mut tree = TagTree::new(values, 6);
        let mut bits = HeaderBits::default();
        tree.code(0, u32::MAX, &mut bits);
        // 01111 for the first number, 001 for the second.
        tree.code(1, u32::MAX, &mut bits);
        assert_eq!(bits.finish(), [0b0111_1001]);
    }

    #[test]
    fn a_zero_bit_follows_a_full_byte() {
        let mut bits = HeaderBits::default();
        bits.put(0x1ff, 9);
        assert_eq!(bits.finish(), [0xff, 0x40]);
        let mut bits = HeaderBits::default();
        bits.put(0xff, 8);
        assert_eq!(bits.finish(), [0xff, 0]);
    }
}
