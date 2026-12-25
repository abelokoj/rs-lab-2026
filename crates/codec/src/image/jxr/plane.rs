//! Coefficients of one JPEG XR image plane (T.832 clauses 8.7 to 9.8).
//!
//! Each component keeps two grids. `low` has one value per 4 x 4 block: the DC and lowpass
//! coefficients, which are themselves the input of the first transform. `high` has one value per
//! sample and holds the highpass coefficients in place. Values stay quantized until a tile is
//! complete, because prediction works on quantized values.

use std::num::Wrapping;

use super::super::bytes::Bits;
use super::header::{InternalColor, PlaneHeader, QpSet, quantizers};
use super::vlc::{
    Adaptive, BlockCoder, CBPLP_444, CBPLP_SUBSAMPLED, CHROMA_CBPHP, NUM_CHROMA_BLOCKS, Scan,
    VAL_DC_YUV, abs_level, read, refine_cbphp, signed,
};
use crate::CodecError;

/// Sample arithmetic. Damaged data can hold any value, so it wraps instead of overflowing.
pub(super) type Int = Wrapping<i32>;

const DAMAGED: CodecError = CodecError::Corrupt("JPEG XR tile data");

/// Where the blocks of a macroblock are, in the order in which they are coded.
const BLOCK_ORDER: [u8; 16] = [0, 1, 4, 5, 2, 3, 6, 7, 8, 9, 12, 13, 10, 11, 14, 15];

/// A rectangle of samples or coefficients.
#[derive(Debug, Clone, Default)]
pub(super) struct Grid {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) data: Vec<Int>,
}

impl Grid {
    pub(super) fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![Wrapping(0); width * height],
        }
    }
}

/// Coefficients of one color component.
#[derive(Debug, Clone)]
pub(super) struct Component {
    /// Blocks per macroblock, across and down.
    pub(super) blocks: (usize, usize),
    pub(super) low: Grid,
    pub(super) high: Grid,
}

impl Component {
    /// Index in `low` of block 0 of a macroblock.
    fn low_at(&self, x: usize, y: usize) -> usize {
        y * self.blocks.1 * self.low.width + x * self.blocks.0
    }

    /// Index in `low` of block `block` of the macroblock that starts at `start`.
    fn block_at(&self, start: usize, block: usize) -> usize {
        start + block / self.blocks.0 * self.low.width + block % self.blocks.0
    }

    /// Index in `high` of block `block` of macroblock (`x`, `y`).
    fn high_at(&self, x: usize, y: usize, block: usize) -> usize {
        let across = x * self.blocks.0 + block % self.blocks.0;
        let down = y * self.blocks.1 + block / self.blocks.0;
        (down * self.high.width + across) * 4
    }

    fn block_count(&self) -> usize {
        self.blocks.0 * self.blocks.1
    }
}

/// What later steps need to know about a macroblock.
#[derive(Debug, Clone, Copy)]
struct Macroblock {
    /// `MBDCMode`: 0 from the left, 1 from above, 2 from both, 3 from nothing.
    dc_mode: u8,
    /// `MBHPMode`: 0 from the left, 1 from above, 2 from nothing.
    hp_mode: u8,
    lp_qp: u8,
    hp_qp: u8,
    /// `ModelBitsMBHP`, for luma and chroma.
    model_bits: [u8; 2],
}

impl Macroblock {
    /// A macroblock that nothing was read for yet. It predicts from nowhere, so a packet that is
    /// missing cannot make a later one look outside the tile.
    const UNREAD: Self = Self {
        dc_mode: 3,
        hp_mode: 2,
        lp_qp: 0,
        hp_qp: 0,
        model_bits: [0; 2],
    };
}

/// Position of a macroblock in the image and in its tile.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place {
    pub(super) x: usize,
    pub(super) y: usize,
    pub(super) left_edge: bool,
    pub(super) top_edge: bool,
    /// Every 16th macroblock from the left edge restarts the scan statistics.
    pub(super) reset: bool,
    /// Code tables adapt here too, and at the right edge of the tile.
    pub(super) adapt: bool,
}

/// Frequency band.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Band {
    Dc,
    Lp,
    Hp,
}

/// `Model`: how many low bits of each coefficient are stored without a code.
#[derive(Clone)]
struct Model {
    state: [i32; 2],
    bits: [u32; 2],
    band: Band,
}

impl Model {
    fn new(band: Band) -> Self {
        let bits = match band {
            Band::Dc => 8,
            Band::Lp => 4,
            Band::Hp => 0,
        };
        Self {
            state: [0; 2],
            bits: [bits; 2],
            band,
        }
    }

    /// `UpdateModelMB`: adapts to the number of coded coefficients of a macroblock.
    fn update(&mut self, counts: [i32; 2], color: InternalColor, components: usize) {
        const LUMA: [i32; 3] = [240, 12, 1];
        const CHROMA: [[i32; 16]; 3] = [
            [
                0, 240, 120, 80, 60, 48, 40, 34, 30, 27, 24, 22, 20, 18, 17, 16,
            ],
            [0, 12, 6, 4, 3, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1],
            [0, 16, 8, 5, 4, 3, 3, 2, 2, 2, 2, 1, 1, 1, 1, 1],
        ];
        let band = self.band as usize;
        let chroma = match color {
            InternalColor::Yuv420 => counts[1] * [120, 37, 2][band],
            InternalColor::Yuv422 => counts[1] * [120, 18, 1][band],
            _ => {
                let mean = counts[1] * CHROMA[band][(components - 1).min(15)];
                if self.band == Band::Hp {
                    mean >> 4
                } else {
                    mean
                }
            }
        };
        let models = if color == InternalColor::YOnly { 1 } else { 2 };
        for (i, mean) in [counts[0] * LUMA[band], chroma]
            .into_iter()
            .enumerate()
            .take(models)
        {
            let delta = (mean - 70) >> 2;
            let state = &mut self.state[i];
            let bits = &mut self.bits[i];
            if delta <= -8 {
                *state += (delta + 4).max(-16);
                if *state < -8 {
                    if *bits == 0 {
                        *state = -8;
                    } else {
                        *state = 0;
                        *bits -= 1;
                    }
                }
            } else if delta >= 8 {
                *state += (delta - 4).min(15);
                if *state > 8 {
                    if *bits >= 15 {
                        *state = 8;
                    } else {
                        *state = 0;
                        *bits += 1;
                    }
                }
            }
        }
    }
}

/// `CBPHPModel`: how to predict which blocks have highpass coefficients.
#[derive(Clone)]
struct PatternModel {
    /// 0 predicts from neighbors, 1 that no block is coded, 2 that every block is.
    state: [u8; 2],
    ones: [i32; 2],
    zeros: [i32; 2],
}

impl PatternModel {
    /// `UpdateCBPHPModel`.
    fn update(&mut self, class: usize, coded: i32) {
        let ones = (self.ones[class] + coded - 3).clamp(-16, 15);
        let zeros = (self.zeros[class] + 16 - coded - 3).clamp(-16, 15);
        self.ones[class] = ones;
        self.zeros[class] = zeros;
        self.state[class] = if ones < 0 {
            if ones < zeros { 1 } else { 2 }
        } else if zeros < 0 {
            2
        } else {
            0
        };
    }
}

/// Quantizers of a tile, and the entropy coder state of its macroblocks.
pub(super) struct Tile {
    dc_qp: QpSet,
    lp_qp: Vec<QpSet>,
    hp_qp: Vec<QpSet>,
    /// `USE_LP_QP_FLAG`.
    hp_follows_lp: bool,

    dc_level: [Adaptive; 2],
    dc_model: Model,

    lp_blocks: BlockCoder,
    lp_model: Model,
    lp_scan: Scan,
    /// `CountZeroCBPLP` and `CountMaxCBPLP`.
    lp_counts: [i32; 2],

    num_cbphp: Adaptive,
    num_blocks: Adaptive,
    pattern_model: PatternModel,

    hp_blocks: BlockCoder,
    hp_model: Model,
    /// For prediction from the left or nowhere, and from above.
    hp_scans: [Scan; 2],
}

/// An image plane that is being decoded.
#[derive(Debug, Clone)]
pub(super) struct Plane {
    header: PlaneHeader,
    pub(super) components: Vec<Component>,
    mb_width: usize,
    mbs: Vec<Macroblock>,
    /// `MBCBPHP`: which blocks have highpass coefficients, by macroblock and component.
    patterns: Vec<u16>,
}

impl Plane {
    /// The caller has checked that the samples of the plane fit in memory.
    pub(super) fn new(header: &PlaneHeader, mb_width: usize, mb_height: usize) -> Self {
        let components = (0..header.components)
            .map(|i| {
                let blocks = if i == 0 {
                    (4, 4)
                } else {
                    header.color.chroma_blocks()
                };
                let low = Grid::new(mb_width * blocks.0, mb_height * blocks.1);
                let high = Grid::new(low.width * 4, low.height * 4);
                Component { blocks, low, high }
            })
            .collect();
        Self {
            header: header.clone(),
            components,
            mb_width,
            mbs: vec![Macroblock::UNREAD; mb_width * mb_height],
            patterns: vec![0; mb_width * mb_height * header.components],
        }
    }

    pub(super) fn bands(&self) -> usize {
        self.header.bands
    }

    pub(super) fn is_scaled(&self) -> bool {
        self.header.scaled
    }

    /// Whether luma and chroma share codes.
    fn is_joint(&self) -> bool {
        matches!(
            self.header.color,
            InternalColor::Yuv420 | InternalColor::Yuv422 | InternalColor::Yuv444
        )
    }

    fn is_subsampled(&self) -> bool {
        matches!(
            self.header.color,
            InternalColor::Yuv420 | InternalColor::Yuv422
        )
    }

    /// Prepares for a tile, with the quantizers that the plane header gives.
    pub(super) fn start_tile(&self) -> Tile {
        let shared = |qp: &Option<QpSet>| qp.iter().cloned().collect();
        Tile {
            dc_qp: self.header.dc_qp.clone().unwrap_or_default(),
            lp_qp: shared(&self.header.lp_qp),
            hp_qp: shared(&self.header.hp_qp),
            hp_follows_lp: false,
            dc_level: [Adaptive::abs_level(), Adaptive::abs_level()],
            dc_model: Model::new(Band::Dc),
            lp_blocks: BlockCoder::new(),
            lp_model: Model::new(Band::Lp),
            lp_scan: Scan::horizontal(),
            lp_counts: [1; 2],
            num_cbphp: Adaptive::num_cbphp(),
            num_blocks: Adaptive::num_blocks(self.is_joint()),
            pattern_model: PatternModel {
                state: [0; 2],
                ones: [-4; 2],
                zeros: [4; 2],
            },
            hp_blocks: BlockCoder::new(),
            hp_model: Model::new(Band::Hp),
            hp_scans: [Scan::horizontal(), Scan::vertical()],
        }
    }

    /// `TILE_HEADER_DC`.
    pub(super) fn dc_header(&self, bits: &mut Bits<'_>, tile: &mut Tile) -> Result<(), CodecError> {
        if self.header.dc_qp.is_none() {
            tile.dc_qp = quantizers(bits, self.header.components)?;
        }
        Ok(())
    }

    /// `TILE_HEADER_LOWPASS`.
    pub(super) fn lp_header(&self, bits: &mut Bits<'_>, tile: &mut Tile) -> Result<(), CodecError> {
        if self.header.lp_qp.is_none() {
            tile.lp_qp = if bits.flag().ok_or(DAMAGED)? {
                vec![tile.dc_qp.clone()]
            } else {
                self.quantizer_sets(bits)?
            };
        }
        Ok(())
    }

    /// `TILE_HEADER_HIGHPASS`.
    pub(super) fn hp_header(&self, bits: &mut Bits<'_>, tile: &mut Tile) -> Result<(), CodecError> {
        if self.header.hp_qp.is_none() {
            tile.hp_follows_lp = bits.flag().ok_or(DAMAGED)?;
            tile.hp_qp = if tile.hp_follows_lp {
                tile.lp_qp.clone()
            } else {
                self.quantizer_sets(bits)?
            };
        }
        Ok(())
    }

    fn quantizer_sets(&self, bits: &mut Bits<'_>) -> Result<Vec<QpSet>, CodecError> {
        let count = bits.read(4).ok_or(DAMAGED)? + 1;
        (0..count)
            .map(|_| quantizers(bits, self.header.components))
            .collect()
    }

    fn mb_index(&self, place: Place) -> usize {
        place.y * self.mb_width + place.x
    }

    /// Reads `LP_QP_INDEX`, which picks the lowpass quantizers of a macroblock.
    pub(super) fn lp_index(
        &mut self,
        bits: &mut Bits<'_>,
        tile: &Tile,
        place: Place,
    ) -> Option<()> {
        let mb = self.mb_index(place);
        self.mbs[mb].lp_qp = qp_index(bits, tile.lp_qp.len())?;
        Some(())
    }

    /// Reads `HP_QP_INDEX`, which picks the highpass quantizers of a macroblock.
    pub(super) fn hp_index(
        &mut self,
        bits: &mut Bits<'_>,
        tile: &Tile,
        place: Place,
    ) -> Option<()> {
        let mb = self.mb_index(place);
        self.mbs[mb].hp_qp = if tile.hp_follows_lp {
            self.mbs[mb].lp_qp
        } else {
            qp_index(bits, tile.hp_qp.len())?
        };
        Some(())
    }

    /// `MB_DC`, followed by DC prediction.
    pub(super) fn dc(&mut self, bits: &mut Bits<'_>, tile: &mut Tile, place: Place) -> Option<()> {
        let joint = if self.is_joint() {
            Some(read(bits, &VAL_DC_YUV)?)
        } else {
            None
        };
        let mode = self.dc_mode(place);
        let mb = self.mb_index(place);
        self.mbs[mb].dc_mode = mode;
        let subsampled = self.is_subsampled();
        let mut counts = [0; 2];
        for (i, component) in self.components.iter_mut().enumerate() {
            let class = usize::from(i > 0);
            let coded = match joint {
                Some(flags) => flags & (4 >> i) != 0,
                None => bits.flag()?,
            };
            let mut value = 0;
            if coded {
                counts[class] += 1;
                // Formats without chroma use the luma code for every component.
                let code = &mut tile.dc_level[if joint.is_some() { class } else { 0 }];
                value = abs_level(bits, code)? - 1;
            }
            let model_bits = tile.dc_model.bits[class];
            value = value << model_bits | bits.read(model_bits)? as i32;
            if value != 0 {
                value = signed(bits, value)?;
            }

            let at = component.low_at(place.x, place.y);
            let row = component.blocks.1 * component.low.width;
            let step = component.blocks.0;
            let low = &mut component.low.data;
            let predicted = match mode {
                0 => low[at - step],
                1 => low[at - row],
                2 => {
                    let round = Wrapping(i32::from(subsampled && i > 0));
                    (low[at - step] + low[at - row] + round) >> 1
                }
                _ => Wrapping(0),
            };
            low[at] = Wrapping(value) + predicted;
        }
        tile.dc_model
            .update(counts, self.header.color, self.components.len());
        if place.adapt {
            tile.dc_level.iter_mut().for_each(Adaptive::adapt);
        }
        Some(())
    }

    /// `CalcDCPredMode`.
    fn dc_mode(&self, place: Place) -> u8 {
        match (place.left_edge, place.top_edge) {
            (true, true) => return 3,
            (true, false) => return 1,
            (false, true) => return 0,
            (false, false) => {}
        }
        // How much the DC values change from left to right, and from top to bottom.
        let change = |component: &Component| {
            let at = component.low_at(place.x, place.y);
            let left = at - component.blocks.0;
            let row = component.blocks.1 * component.low.width;
            let value = |at: usize| i64::from(component.low.data[at].0);
            let corner = value(left - row);
            (
                (corner - value(left)).abs(),
                (corner - value(at - row)).abs(),
            )
        };
        let (mut horizontal, mut vertical) = change(&self.components[0]);
        if self.has_chroma() {
            let scale = match self.header.color {
                InternalColor::Yuv420 => 8,
                InternalColor::Yuv422 => 4,
                _ => 2,
            };
            horizontal *= scale;
            vertical *= scale;
            for component in &self.components[1..3] {
                let (h, v) = change(component);
                horizontal += h;
                vertical += v;
            }
        }
        if horizontal * 4 < vertical {
            1
        } else if vertical * 4 < horizontal {
            0
        } else {
            2
        }
    }

    /// Whether components 1 and 2 are chroma. If so there are at least three components.
    fn has_chroma(&self) -> bool {
        !matches!(
            self.header.color,
            InternalColor::YOnly | InternalColor::NComponent
        )
    }

    /// `MB_LP`, followed by lowpass prediction.
    pub(super) fn lp(&mut self, bits: &mut Bits<'_>, tile: &mut Tile, place: Place) -> Option<()> {
        if place.reset {
            tile.lp_scan.reset_totals();
        }
        let subsampled = self.is_subsampled();
        // With subsampling, both chroma components are coded as one.
        let planes = if subsampled { 2 } else { self.components.len() };
        let coded = if self.is_joint() {
            joint_cbplp(bits, &mut tile.lp_counts, planes)?
        } else {
            let mut coded = 0_u64;
            for i in 0..planes {
                coded |= u64::from(bits.read(1)?) << i;
            }
            coded
        };
        let mut counts = [0; 2];
        let mut levels = [(0, 0); 16];
        for i in 0..planes {
            let class = usize::from(i > 0);
            let model_bits = tile.lp_model.bits[class];
            let pair = subsampled && i > 0;
            let mut values = [[0_i32; 16]; 2];
            let blocks = self.components[i].block_count();
            if coded >> i & 1 != 0 {
                let start = match blocks {
                    _ if !pair => 1,
                    4 => 10,
                    _ => 2,
                };
                let count = tile.lp_blocks.read(bits, class, start, &mut levels)?;
                counts[class] += count as i32;
                for &(at, value) in &levels[..count] {
                    if pair {
                        // U and V take turns, in this fixed order.
                        const ORDER: [u8; 7] = [4, 1, 2, 3, 5, 6, 7];
                        let k = usize::from(at) - start;
                        let block = ORDER[k / 2 + usize::from(blocks == 4)];
                        values[k % 2][transposed(usize::from(block), 2)] = value;
                    } else {
                        values[0][tile.lp_scan.place(at)] = value;
                    }
                }
            }
            if model_bits > 0 {
                for k in 1..blocks {
                    let block = transposed(k, self.components[i].blocks.0);
                    for values in values.iter_mut().take(1 + usize::from(pair)) {
                        values[block] = refine(bits, values[block], model_bits)?;
                    }
                }
            }
            for (component, values) in self.components[i..].iter_mut().zip(&values) {
                let at = component.low_at(place.x, place.y);
                for (block, &value) in values.iter().enumerate().take(blocks).skip(1) {
                    let at = component.block_at(at, block);
                    component.low.data[at] = Wrapping(value);
                }
                if !pair {
                    break;
                }
            }
        }
        tile.lp_model
            .update(counts, self.header.color, self.components.len());
        if place.adapt {
            tile.lp_blocks.adapt();
        }
        self.predict_lp(place);
        let mode = self.hp_mode(place);
        let mb = self.mb_index(place);
        self.mbs[mb].hp_mode = mode;
        Some(())
    }

    /// `LPPredictionGeneral`.
    fn predict_lp(&mut self, place: Place) {
        let mb = self.mb_index(place);
        let this = self.mbs[mb];
        // Prediction needs equal quantizers on both sides.
        let mode = match this.dc_mode {
            0 if self.mbs[mb - 1].lp_qp == this.lp_qp => 0,
            1 if self.mbs[mb - self.mb_width].lp_qp == this.lp_qp => 1,
            _ => 2,
        };
        for component in &mut self.components {
            let at = component.low_at(place.x, place.y);
            let from = match mode {
                0 => at - component.blocks.0,
                1 => at - component.blocks.1 * component.low.width,
                _ => at,
            };
            // Pairs of blocks: this macroblock's, and the neighbor's that predicts it.
            let pairs: &[(usize, usize)] = match (component.blocks, mode) {
                ((4, 4), 0) => &[(4, 4), (8, 8), (12, 12)],
                ((4, 4), 1) => &[(1, 1), (2, 2), (3, 3)],
                ((2, 2), 0) => &[(2, 2)],
                ((2, 2), 1) => &[(1, 1)],
                ((2, 4), 0) => &[(4, 4), (2, 2), (6, 6)],
                ((2, 4), 1) => &[(4, 4), (1, 5)],
                _ => &[],
            };
            for &(to, source) in pairs {
                let source = component.block_at(from, source);
                let to = component.block_at(at, to);
                let value = component.low.data[source];
                component.low.data[to] += value;
            }
            if component.blocks == (2, 4) && this.dc_mode == 1 {
                let value = component.low.data[component.block_at(at, 1)];
                let to = component.block_at(at, 5);
                component.low.data[to] += value;
            }
        }
    }

    /// `CalcHPPredMode`.
    ///
    /// This compares quantized values, like all other prediction. The tables of clause 9.4 can
    /// also be read as dequantizing first. The two readings differ only when chroma has other
    /// lowpass quantizers than luma, and no conformance file was at hand to settle it.
    fn hp_mode(&self, place: Place) -> u8 {
        let sum = |component: &Component, blocks: &[usize]| -> i64 {
            let at = component.low_at(place.x, place.y);
            blocks
                .iter()
                .map(|&block| i64::from(component.low.data[component.block_at(at, block)].0).abs())
                .sum()
        };
        let luma = &self.components[0];
        let mut horizontal = sum(luma, &[1, 2, 3]);
        let mut vertical = sum(luma, &[4, 8, 12]);
        if self.has_chroma() {
            for component in &self.components[1..3] {
                let (h, v): (&[usize], &[usize]) = match component.blocks {
                    (2, 2) => (&[1], &[2]),
                    (2, 4) => (&[1, 5], &[2, 6]),
                    _ => (&[1], &[4]),
                };
                horizontal += sum(component, h);
                vertical += sum(component, v);
            }
        }
        if horizontal * 4 < vertical {
            0
        } else if vertical * 4 < horizontal {
            1
        } else {
            2
        }
    }

    /// `MB_CBPHP`: finds which blocks have highpass coefficients.
    pub(super) fn cbphp(
        &mut self,
        bits: &mut Bits<'_>,
        tile: &mut Tile,
        place: Place,
    ) -> Option<()> {
        const SHIFT: [u32; 4] = [0, 1, 4, 5];

        let joint = self.is_joint();
        let codes = if joint { 1 } else { self.components.len() };
        let mut changes = [0_u32; 3];
        for i in 0..codes {
            let count = tile.num_cbphp.read(bits)?;
            let groups = refine_cbphp(bits, count)?;
            let mut change = 0;
            for (group, shift) in SHIFT.into_iter().enumerate() {
                if groups >> group & 1 == 0 {
                    continue;
                }
                let blocks = coded_blocks(bits, &mut tile.num_blocks)?;
                change |= (blocks & 0xf) << (group * 4);
                for (k, chroma) in changes[1..].iter_mut().enumerate() {
                    if blocks >> (4 + k) & 1 == 0 {
                        continue;
                    }
                    *chroma |= match self.header.color {
                        InternalColor::Yuv420 => 1 << group,
                        InternalColor::Yuv422 => {
                            let blocks = SHIFT[read(bits, &CHROMA_CBPHP)? + 1];
                            blocks << shift
                        }
                        _ => {
                            let count = read(bits, &NUM_CHROMA_BLOCKS)? + 1;
                            refine_cbphp(bits, count)? << (group * 4)
                        }
                    };
                }
            }
            if joint {
                changes[0] = change;
            } else {
                // Without shared codes, the chroma changes are always 0.
                self.predict_pattern(tile, place, i, change);
            }
        }
        if joint {
            for (i, change) in changes.into_iter().enumerate() {
                self.predict_pattern(tile, place, i, change);
            }
        }
        Some(())
    }

    /// `PredCBPHP444`, `PredCBPHP422` and `PredCBPHP420`.
    fn predict_pattern(&mut self, tile: &mut Tile, place: Place, component: usize, change: u32) {
        let class = usize::from(component > 0);
        let blocks = self.components[component].block_count();
        let count = self.components.len();
        let at = self.mb_index(place) * count + component;
        // The last block of the top row, and of the left column, of a neighbor.
        let (above, beside) = match blocks {
            4 => (2, 1),
            8 => (6, 1),
            _ => (10, 5),
        };
        let mut pattern = change;
        match tile.pattern_model.state[class] {
            0 => {
                pattern ^= if !place.left_edge {
                    u32::from(self.patterns[at - count]) >> beside & 1
                } else if !place.top_edge {
                    u32::from(self.patterns[at - self.mb_width * count]) >> above & 1
                } else {
                    1
                };
                // Each block now tells whether it differs from the one before it.
                match blocks {
                    4 => {
                        pattern ^= pattern << 1 & 0x2;
                        pattern ^= (pattern & 0x3) << 2;
                    }
                    8 => {
                        pattern ^= (pattern & 0x1) << 1;
                        pattern ^= (pattern & 0x3) << 2;
                        pattern ^= (pattern & 0xc) << 2;
                        pattern ^= (pattern & 0x30) << 2;
                    }
                    _ => {
                        pattern ^= pattern << 1 & 0x2;
                        pattern ^= pattern << 3 & 0x10;
                        pattern ^= pattern << 1 & 0x20;
                        pattern ^= (pattern & 0x33) << 2;
                        pattern ^= (pattern & 0xcc) << 6;
                        pattern ^= (pattern & 0x3300) << 2;
                    }
                }
            }
            2 => pattern ^= (1 << blocks) - 1,
            _ => {}
        }
        self.patterns[at] = pattern as u16;
        let coded = pattern.count_ones() as usize * 16 / blocks;
        tile.pattern_model.update(class, coded as i32);
    }

    /// `MB_HP`, or `MB_HP_FLEX` when `trim` is given: the number of flexbits left out.
    pub(super) fn hp(
        &mut self,
        bits: &mut Bits<'_>,
        tile: &mut Tile,
        place: Place,
        trim: Option<u32>,
    ) -> Option<()> {
        if place.reset {
            tile.hp_scans.iter_mut().for_each(Scan::reset_totals);
        }
        let mb = self.mb_index(place);
        let scan = &mut tile.hp_scans[usize::from(self.mbs[mb].hp_mode == 1)];
        self.mbs[mb].model_bits = tile.hp_model.bits.map(|bits| bits as u8);
        let count = self.components.len();
        let mut counts = [0; 2];
        let mut levels = [(0, 0); 16];
        for (i, component) in self.components.iter_mut().enumerate() {
            let class = usize::from(i > 0);
            let model_bits = tile.hp_model.bits[class];
            let pattern = self.patterns[mb * count + i];
            let blocks = component.block_count();
            for coded in 0..blocks {
                let block = coded_block(coded, blocks);
                let at = component.high_at(place.x, place.y, block);
                let width = component.high.width;
                if pattern >> coded & 1 != 0 {
                    let found = tile.hp_blocks.read(bits, class, 1, &mut levels)?;
                    counts[class] += found as i32;
                    for &(position, value) in &levels[..found] {
                        let k = scan.place(position);
                        component.high.data[at + k / 4 * width + k % 4] =
                            Wrapping(value) << model_bits as usize;
                    }
                }
                if let Some(trim) = trim {
                    flex_block(bits, &mut component.high, at, model_bits, trim)?;
                }
            }
        }
        tile.hp_model.update(counts, self.header.color, count);
        if place.adapt {
            tile.hp_blocks.adapt();
            tile.num_cbphp.adapt();
            tile.num_blocks.adapt();
        }
        Some(())
    }

    /// `MB_FLEXBITS`.
    pub(super) fn flex(&mut self, bits: &mut Bits<'_>, place: Place, trim: u32) -> Option<()> {
        let model_bits = self.mbs[self.mb_index(place)].model_bits;
        for (i, component) in self.components.iter_mut().enumerate() {
            let blocks = component.block_count();
            for coded in 0..blocks {
                let at = component.high_at(place.x, place.y, coded_block(coded, blocks));
                let model_bits = u32::from(model_bits[usize::from(i > 0)]);
                flex_block(bits, &mut component.high, at, model_bits, trim)?;
            }
        }
        Some(())
    }

    /// Dequantizes a macroblock and predicts its highpass coefficients.
    ///
    /// Prediction may come after dequantization because the whole macroblock shares one
    /// quantizer.
    pub(super) fn finish(&mut self, tile: &Tile, x: usize, y: usize) {
        let mb = self.mbs[y * self.mb_width + x];
        let scaled = self.header.scaled;
        for (i, component) in self.components.iter_mut().enumerate() {
            let factor = |set: Option<&QpSet>, shift: u32| {
                let qp = set.and_then(|set| set.get(i)).copied().unwrap_or(0);
                Wrapping(quantizer_scale(qp, scaled, shift))
            };
            let shift = u32::from(i == 0);
            let dc = factor(Some(&tile.dc_qp), shift);
            let lp = factor(tile.lp_qp.get(usize::from(mb.lp_qp)), shift);
            let hp = factor(tile.hp_qp.get(usize::from(mb.hp_qp)), 1);

            let start = component.low_at(x, y);
            for block in 0..component.block_count() {
                let at = component.block_at(start, block);
                component.low.data[at] *= if block == 0 { dc } else { lp };
            }
            let width = component.high.width;
            for block in 0..component.block_count() {
                let at = component.high_at(x, y, block);
                // The block that predicts this one, and the coefficients it predicts.
                let (from, predicted) = match mb.hp_mode {
                    0 if block % component.blocks.0 > 0 => (at - 4, [width, 2 * width, 3 * width]),
                    1 if block >= component.blocks.0 => (at - 4 * width, [1, 2, 3]),
                    _ => (at, [0; 3]),
                };
                let high = &mut component.high.data;
                for row in 0..4 {
                    for value in &mut high[at + row * width..][..4] {
                        *value *= hp;
                    }
                }
                if from != at {
                    for offset in predicted {
                        let value = high[from + offset];
                        high[at + offset] += value;
                    }
                }
            }
        }
    }
}

/// The block that is coded in turn `coded`.
fn coded_block(coded: usize, blocks: usize) -> usize {
    if blocks == 16 {
        usize::from(BLOCK_ORDER[coded])
    } else {
        coded
    }
}

/// Swaps rows and columns within each square group of `width` x `width` blocks.
fn transposed(index: usize, width: usize) -> usize {
    let square = width * width;
    index / square * square + index % width * width + index % square / width
}

/// `DECODE_QP_INDEX`.
fn qp_index(bits: &mut Bits<'_>, count: usize) -> Option<u8> {
    if count <= 1 || !bits.flag()? {
        return Some(0);
    }
    // There are at most 16 sets.
    let width = match count {
        2 | 3 => 1,
        4 | 5 => 2,
        6..=9 => 3,
        _ => 4,
    };
    let index = bits.read(width)? + 1;
    ((index as usize) < count).then_some(index as u8)
}

/// Reads which of luma and chroma have lowpass coefficients, when they are coded together.
fn joint_cbplp(bits: &mut Bits<'_>, counts: &mut [i32; 2], planes: usize) -> Option<u64> {
    let [zero, full] = *counts;
    let most = planes * 4 - 5;
    let coded = if zero <= 0 || full < 0 {
        let table = if planes == 2 {
            &CBPLP_SUBSAMPLED
        } else {
            &CBPLP_444
        };
        let value = read(bits, table)?;
        if full < zero { most - value } else { value }
    } else {
        bits.read(planes as u32)? as usize
    };
    let update = |count: i32, hit: bool| (count + if hit { -3 } else { 1 }).clamp(-8, 7);
    *counts = [update(zero, coded == 0), update(full, coded == most)];
    Some(coded as u64)
}

/// `REFINE_LP`: adds the low bits of a coefficient.
fn refine(bits: &mut Bits<'_>, value: i32, count: u32) -> Option<i32> {
    let low = bits.read(count)? as i32;
    let high = value << count;
    match value.signum() {
        1 => Some(high.wrapping_add(low)),
        -1 => Some(high.wrapping_sub(low)),
        _ if low != 0 => signed(bits, low),
        _ => Some(0),
    }
}

/// Reads which blocks of a 2 x 2 group are coded: luma in bits 0 to 3, U and V in bits 4 and 5.
fn coded_blocks(bits: &mut Bits<'_>, code: &mut Adaptive) -> Option<u32> {
    const FIXED: [u32; 6] = [0, 2, 1, 2, 2, 0];
    const FIRST: [usize; 6] = [0, 4, 2, 8, 12, 1];
    const LUMA: [u32; 16] = [0, 15, 3, 12, 1, 2, 4, 8, 5, 6, 9, 10, 7, 11, 13, 14];
    let mut value = code.read(bits)? + 1;
    let mut chroma = 0;
    if value >= 6 {
        chroma = read(bits, &CHROMA_CBPHP)? as u32 + 1;
        if value >= 9 {
            value += read(bits, &CHROMA_CBPHP)?;
        }
        value -= 6;
    }
    let index = FIRST[value] + bits.read(FIXED[value])? as usize;
    Some(chroma << 4 | LUMA[index])
}

/// `BLOCK_FLEXBITS`: adds the low bits of the coefficients of the block at `at`.
fn flex_block(
    bits: &mut Bits<'_>,
    high: &mut Grid,
    at: usize,
    model_bits: u32,
    trim: u32,
) -> Option<()> {
    let count = model_bits.saturating_sub(trim);
    if count == 0 {
        return Some(());
    }
    for k in 1..16 {
        let k = transposed(k, 4);
        let value = &mut high.data[at + k / 4 * high.width + k % 4];
        let low = Wrapping((bits.read(count)? as i32) << trim);
        match value.0.signum() {
            1 => *value += low,
            -1 => *value -= low,
            _ if low.0 != 0 => *value = Wrapping(signed(bits, low.0)?),
            _ => {}
        }
    }
    Some(())
}

/// `QuantMap`: the factor that a quantization parameter stands for.
fn quantizer_scale(qp: u8, scaled: bool, shift: u32) -> i32 {
    let qp = i32::from(qp);
    let fine = 16 + qp % 16;
    match qp {
        0 => 1,
        1..16 if scaled => qp << shift,
        _ if scaled => fine << ((qp >> 4) as u32 - 1 + shift),
        1..32 => (qp + 3) >> 2,
        32..48 => (fine + 1) >> 1,
        _ => fine << ((qp >> 4) - 3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantizer_factors_grow_without_jumps() {
        for scaled in [false, true] {
            let factors: Vec<i32> = (1..=255).map(|qp| quantizer_scale(qp, scaled, 0)).collect();
            assert!(
                factors.windows(2).all(|pair| {
                    pair[0] <= pair[1] && pair[1] <= pair[0] + (pair[0] / 8).max(1)
                })
            );
        }
        assert_eq!(quantizer_scale(0, true, 1), 1);
        assert_eq!(quantizer_scale(16, true, 1), 32);
        assert_eq!(quantizer_scale(48, false, 0), 16);
    }

    #[test]
    fn transposing_swaps_rows_and_columns() {
        assert_eq!(transposed(1, 4), 4);
        assert_eq!(transposed(7, 4), 13);
        // The two halves of a 4:2:2 chroma macroblock are swapped separately.
        assert_eq!(
            (0..8).map(|i| transposed(i, 2)).collect::<Vec<_>>(),
            [0, 2, 1, 3, 4, 6, 5, 7]
        );
    }

    #[test]
    fn quantizer_choice_must_exist() {
        assert_eq!(qp_index(&mut Bits::new(&[]), 1), Some(0));
        assert_eq!(qp_index(&mut Bits::new(&[0x80]), 2), Some(1));
        assert_eq!(qp_index(&mut Bits::new(&[0b1100_0000]), 3), Some(2));
        // Index 4, where the last is 3.
        assert_eq!(qp_index(&mut Bits::new(&[0b1111_0000]), 4), None);
    }

    #[test]
    fn the_model_uses_fewer_bits_for_quiet_macroblocks() {
        let mut model = Model::new(Band::Dc);
        for _ in 0..20 {
            model.update([0, 0], InternalColor::YOnly, 1);
        }
        assert!(model.bits[0] < 8);
        assert_eq!(model.bits[1], 8);
    }
}
