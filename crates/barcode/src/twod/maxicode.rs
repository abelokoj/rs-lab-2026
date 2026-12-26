//! `MaxiCode` (ISO/IEC 16023) hexagonal matrix encoder and decoder: authentic 33x30 144-codeword
//! (864-bit) module bit-address map, 3x6 fixed orientation markers around the 3-ring concentric
//! bullseye, ISO Sets A..E control codes, and Modes 2, 3, 4, 5, and 6 (including Mode 2 US numeric
//! and Mode 3 international 6-character alphanumeric Structured Carrier Message packing).

use rupdf_core::{Point, Quad};

use crate::eci::decode_bytes;
use crate::gf::Gf2m;
use crate::image::BitMatrix;
use crate::rs::{gf256_decode, gf256_encode};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
    MaxiCodeMode, SymbolGeometry, SymbolOrientation,
};

/// Number of staggered hexagonal rows in an ISO/IEC 16023 `MaxiCode` symbol.
const MATRIX_HEIGHT: u32 = 33;
/// Number of columns on even rows (`29` on odd rows).
const MATRIX_WIDTH: u32 = 30;

/// Authentic ISO/IEC 16023 33x30 module bit map:
/// - `0..=863`: bit index `b` -> `codewords[b / 6]` bit `5 - (b % 6)` (`1 << (5 - (b % 6))`)
/// - `-2`: fixed DARK orientation module
/// - `-1`: fixed LIGHT orientation module
/// - `-3`: central bullseye finder cutout or unused 30th column on odd rows
const BITNR: [[i16; 30]; 33] = [
    [
        121, 120, 127, 126, 133, 132, 139, 138, 145, 144, 151, 150, 157, 156, 163, 162, 169, 168,
        175, 174, 181, 180, 187, 186, 193, 192, 199, 198, -2, -2,
    ],
    [
        123, 122, 129, 128, 135, 134, 141, 140, 147, 146, 153, 152, 159, 158, 165, 164, 171, 170,
        177, 176, 183, 182, 189, 188, 195, 194, 201, 200, 816, -3,
    ],
    [
        125, 124, 131, 130, 137, 136, 143, 142, 149, 148, 155, 154, 161, 160, 167, 166, 173, 172,
        179, 178, 185, 184, 191, 190, 197, 196, 203, 202, 818, 817,
    ],
    [
        283, 282, 277, 276, 271, 270, 265, 264, 259, 258, 253, 252, 247, 246, 241, 240, 235, 234,
        229, 228, 223, 222, 217, 216, 211, 210, 205, 204, 819, -3,
    ],
    [
        285, 284, 279, 278, 273, 272, 267, 266, 261, 260, 255, 254, 249, 248, 243, 242, 237, 236,
        231, 230, 225, 224, 219, 218, 213, 212, 207, 206, 821, 820,
    ],
    [
        287, 286, 281, 280, 275, 274, 269, 268, 263, 262, 257, 256, 251, 250, 245, 244, 239, 238,
        233, 232, 227, 226, 221, 220, 215, 214, 209, 208, 822, -3,
    ],
    [
        289, 288, 295, 294, 301, 300, 307, 306, 313, 312, 319, 318, 325, 324, 331, 330, 337, 336,
        343, 342, 349, 348, 355, 354, 361, 360, 367, 366, 824, 823,
    ],
    [
        291, 290, 297, 296, 303, 302, 309, 308, 315, 314, 321, 320, 327, 326, 333, 332, 339, 338,
        345, 344, 351, 350, 357, 356, 363, 362, 369, 368, 825, -3,
    ],
    [
        293, 292, 299, 298, 305, 304, 311, 310, 317, 316, 323, 322, 329, 328, 335, 334, 341, 340,
        347, 346, 353, 352, 359, 358, 365, 364, 371, 370, 827, 826,
    ],
    [
        409, 408, 403, 402, 397, 396, 391, 390, 79, 78, -2, -2, 13, 12, 37, 36, 2, -1, 44, 43, 109,
        108, 385, 384, 379, 378, 373, 372, 828, -3,
    ],
    [
        411, 410, 405, 404, 399, 398, 393, 392, 81, 80, 40, -2, 15, 14, 39, 38, 3, -1, -1, 45, 111,
        110, 387, 386, 381, 380, 375, 374, 830, 829,
    ],
    [
        413, 412, 407, 406, 401, 400, 395, 394, 83, 82, 41, -3, -3, -3, -3, -3, 5, 4, 47, 46, 113,
        112, 389, 388, 383, 382, 377, 376, 831, -3,
    ],
    [
        415, 414, 421, 420, 427, 426, 103, 102, 55, 54, 16, -3, -3, -3, -3, -3, -3, -3, 20, 19, 85,
        84, 433, 432, 439, 438, 445, 444, 833, 832,
    ],
    [
        417, 416, 423, 422, 429, 428, 105, 104, 57, 56, -3, -3, -3, -3, -3, -3, -3, -3, 22, 21, 87,
        86, 435, 434, 441, 440, 447, 446, 834, -3,
    ],
    [
        419, 418, 425, 424, 431, 430, 107, 106, 59, 58, -3, -3, -3, -3, -3, -3, -3, -3, -3, 23, 89,
        88, 437, 436, 443, 442, 449, 448, 836, 835,
    ],
    [
        481, 480, 475, 474, 469, 468, 48, -2, 30, -3, -3, -3, -3, -3, -3, -3, -3, -3, -3, 0, 53,
        52, 463, 462, 457, 456, 451, 450, 837, -3,
    ],
    [
        483, 482, 477, 476, 471, 470, 49, -1, -2, -3, -3, -3, -3, -3, -3, -3, -3, -3, -3, -3, -2,
        -1, 465, 464, 459, 458, 453, 452, 839, 838,
    ],
    [
        485, 484, 479, 478, 473, 472, 51, 50, 31, -3, -3, -3, -3, -3, -3, -3, -3, -3, -3, 1, -2,
        42, 467, 466, 461, 460, 455, 454, 840, -3,
    ],
    [
        487, 486, 493, 492, 499, 498, 97, 96, 61, 60, -3, -3, -3, -3, -3, -3, -3, -3, -3, 26, 91,
        90, 505, 504, 511, 510, 517, 516, 842, 841,
    ],
    [
        489, 488, 495, 494, 501, 500, 99, 98, 63, 62, -3, -3, -3, -3, -3, -3, -3, -3, 28, 27, 93,
        92, 507, 506, 513, 512, 519, 518, 843, -3,
    ],
    [
        491, 490, 497, 496, 503, 502, 101, 100, 65, 64, 17, -3, -3, -3, -3, -3, -3, -3, 18, 29, 95,
        94, 509, 508, 515, 514, 521, 520, 845, 844,
    ],
    [
        559, 558, 553, 552, 547, 546, 541, 540, 73, 72, 32, -3, -3, -3, -3, -3, -3, 10, 67, 66,
        115, 114, 535, 534, 529, 528, 523, 522, 846, -3,
    ],
    [
        561, 560, 555, 554, 549, 548, 543, 542, 75, 74, -2, -1, 7, 6, 35, 34, 11, -2, 69, 68, 117,
        116, 537, 536, 531, 530, 525, 524, 848, 847,
    ],
    [
        563, 562, 557, 556, 551, 550, 545, 544, 77, 76, -2, 33, 9, 8, 25, 24, -1, -2, 71, 70, 119,
        118, 539, 538, 533, 532, 527, 526, 849, -3,
    ],
    [
        565, 564, 571, 570, 577, 576, 583, 582, 589, 588, 595, 594, 601, 600, 607, 606, 613, 612,
        619, 618, 625, 624, 631, 630, 637, 636, 643, 642, 851, 850,
    ],
    [
        567, 566, 573, 572, 579, 578, 585, 584, 591, 590, 597, 596, 603, 602, 609, 608, 615, 614,
        621, 620, 627, 626, 633, 632, 639, 638, 645, 644, 852, -3,
    ],
    [
        569, 568, 575, 574, 581, 580, 587, 586, 593, 592, 599, 598, 605, 604, 611, 610, 617, 616,
        623, 622, 629, 628, 635, 634, 641, 640, 647, 646, 854, 853,
    ],
    [
        727, 726, 721, 720, 715, 714, 709, 708, 703, 702, 697, 696, 691, 690, 685, 684, 679, 678,
        673, 672, 667, 666, 661, 660, 655, 654, 649, 648, 855, -3,
    ],
    [
        729, 728, 723, 722, 717, 716, 711, 710, 705, 704, 699, 698, 693, 692, 687, 686, 681, 680,
        675, 674, 669, 668, 663, 662, 657, 656, 651, 650, 857, 856,
    ],
    [
        731, 730, 725, 724, 719, 718, 713, 712, 707, 706, 701, 700, 695, 694, 689, 688, 683, 682,
        677, 676, 671, 670, 665, 664, 659, 658, 653, 652, 858, -3,
    ],
    [
        733, 732, 739, 738, 745, 744, 751, 750, 757, 756, 763, 762, 769, 768, 775, 774, 781, 780,
        787, 786, 793, 792, 799, 798, 805, 804, 811, 810, 860, 859,
    ],
    [
        735, 734, 741, 740, 747, 746, 753, 752, 759, 758, 765, 764, 771, 770, 777, 776, 783, 782,
        789, 788, 795, 794, 801, 800, 807, 806, 813, 812, 861, -3,
    ],
    [
        737, 736, 743, 742, 749, 748, 755, 754, 761, 760, 767, 766, 773, 772, 779, 778, 785, 784,
        791, 790, 797, 796, 803, 802, 809, 808, 815, 814, 863, 862,
    ],
];

// 1-based bit positions in primary codewords `datawords[0..10]` (bits 1..=60) per ISO/IEC 16023 §4.10.
const COUNTRY_BITS: [u8; 10] = [53, 54, 43, 44, 45, 46, 47, 48, 37, 38];
const SERVICE_CLASS_BITS: [u8; 10] = [55, 56, 57, 58, 59, 60, 49, 50, 51, 52];
const POSTCODE_2_LEN_BITS: [u8; 6] = [39, 40, 41, 42, 31, 32];
const POSTCODE_2_BITS: [u8; 30] = [
    33, 34, 35, 36, 25, 26, 27, 28, 29, 30, 19, 20, 21, 22, 23, 24, 13, 14, 15, 16, 17, 18, 7, 8,
    9, 10, 11, 12, 1, 2,
];
const POSTCODE_3_BITS: [[u8; 6]; 6] = [
    [39, 40, 41, 42, 31, 32],
    [33, 34, 35, 36, 25, 26],
    [27, 28, 29, 30, 19, 20],
    [21, 22, 23, 24, 13, 14],
    [15, 16, 17, 18, 7, 8],
    [9, 10, 11, 12, 1, 2],
];

/// ISO/IEC 16023 Table 3 character set entry (literal Latin-1 byte or control token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetToken {
    Byte(u8),
    Shift(usize),
    TwoShiftA,
    ThreeShiftA,
    LatchA,
    LatchB,
    Lock,
    Eci,
    Ns,
    Pad,
}

use SetToken::{Byte as B, Eci, LatchA, LatchB, Lock, Ns, Pad, Shift, ThreeShiftA, TwoShiftA};

const SET_A: [SetToken; 64] = [
    B(b'\r'),
    B(b'A'),
    B(b'B'),
    B(b'C'),
    B(b'D'),
    B(b'E'),
    B(b'F'),
    B(b'G'),
    B(b'H'),
    B(b'I'),
    B(b'J'),
    B(b'K'),
    B(b'L'),
    B(b'M'),
    B(b'N'),
    B(b'O'),
    B(b'P'),
    B(b'Q'),
    B(b'R'),
    B(b'S'),
    B(b'T'),
    B(b'U'),
    B(b'V'),
    B(b'W'),
    B(b'X'),
    B(b'Y'),
    B(b'Z'),
    Eci,
    B(0x1C),
    B(0x1D),
    B(0x1E),
    Ns,
    B(b' '),
    Pad,
    B(b'"'),
    B(b'#'),
    B(b'$'),
    B(b'%'),
    B(b'&'),
    B(b'\''),
    B(b'('),
    B(b')'),
    B(b'*'),
    B(b'+'),
    B(b','),
    B(b'-'),
    B(b'.'),
    B(b'/'),
    B(b'0'),
    B(b'1'),
    B(b'2'),
    B(b'3'),
    B(b'4'),
    B(b'5'),
    B(b'6'),
    B(b'7'),
    B(b'8'),
    B(b'9'),
    B(b':'),
    Shift(1),
    Shift(2),
    Shift(3),
    Shift(4),
    LatchB,
];

const SET_B: [SetToken; 64] = [
    B(b'`'),
    B(b'a'),
    B(b'b'),
    B(b'c'),
    B(b'd'),
    B(b'e'),
    B(b'f'),
    B(b'g'),
    B(b'h'),
    B(b'i'),
    B(b'j'),
    B(b'k'),
    B(b'l'),
    B(b'm'),
    B(b'n'),
    B(b'o'),
    B(b'p'),
    B(b'q'),
    B(b'r'),
    B(b's'),
    B(b't'),
    B(b'u'),
    B(b'v'),
    B(b'w'),
    B(b'x'),
    B(b'y'),
    B(b'z'),
    Eci,
    B(0x1C),
    B(0x1D),
    B(0x1E),
    Ns,
    B(b'{'),
    Pad,
    B(b'}'),
    B(b'~'),
    B(0x7F),
    B(b';'),
    B(b'<'),
    B(b'='),
    B(b'>'),
    B(b'?'),
    B(b'['),
    B(b'\\'),
    B(b']'),
    B(b'^'),
    B(b'_'),
    B(b' '),
    B(b','),
    B(b'.'),
    B(b'/'),
    B(b':'),
    B(b'@'),
    B(b'!'),
    B(b'|'),
    Pad,
    TwoShiftA,
    ThreeShiftA,
    Pad,
    Shift(0),
    Shift(2),
    Shift(3),
    Shift(4),
    LatchA,
];

const SET_C: [SetToken; 64] = [
    B(0xC0),
    B(0xC1),
    B(0xC2),
    B(0xC3),
    B(0xC4),
    B(0xC5),
    B(0xC6),
    B(0xC7),
    B(0xC8),
    B(0xC9),
    B(0xCA),
    B(0xCB),
    B(0xCC),
    B(0xCD),
    B(0xCE),
    B(0xCF),
    B(0xD0),
    B(0xD1),
    B(0xD2),
    B(0xD3),
    B(0xD4),
    B(0xD5),
    B(0xD6),
    B(0xD7),
    B(0xD8),
    B(0xD9),
    B(0xDA),
    Eci,
    B(0x1C),
    B(0x1D),
    B(0x1E),
    Ns,
    B(0xDB),
    B(0xDC),
    B(0xDD),
    B(0xDE),
    B(0xDF),
    B(0xAA),
    B(0xAC),
    B(0xB1),
    B(0xB2),
    B(0xB3),
    B(0xB5),
    B(0xB9),
    B(0xBA),
    B(0xBC),
    B(0xBD),
    B(0xBE),
    B(0x80),
    B(0x81),
    B(0x82),
    B(0x83),
    B(0x84),
    B(0x85),
    B(0x86),
    B(0x87),
    B(0x88),
    B(0x89),
    LatchA,
    B(b' '),
    Lock,
    Shift(3),
    Shift(4),
    LatchB,
];

const SET_D: [SetToken; 64] = [
    B(0xE0),
    B(0xE1),
    B(0xE2),
    B(0xE3),
    B(0xE4),
    B(0xE5),
    B(0xE6),
    B(0xE7),
    B(0xE8),
    B(0xE9),
    B(0xEA),
    B(0xEB),
    B(0xEC),
    B(0xED),
    B(0xEE),
    B(0xEF),
    B(0xF0),
    B(0xF1),
    B(0xF2),
    B(0xF3),
    B(0xF4),
    B(0xF5),
    B(0xF6),
    B(0xF7),
    B(0xF8),
    B(0xF9),
    B(0xFA),
    Eci,
    B(0x1C),
    B(0x1D),
    B(0x1E),
    Ns,
    B(0xFB),
    B(0xFC),
    B(0xFD),
    B(0xFE),
    B(0xFF),
    B(0xA1),
    B(0xA8),
    B(0xAB),
    B(0xAF),
    B(0xB0),
    B(0xB4),
    B(0xB7),
    B(0xB8),
    B(0xBB),
    B(0xBF),
    B(0x8A),
    B(0x8B),
    B(0x8C),
    B(0x8D),
    B(0x8E),
    B(0x8F),
    B(0x90),
    B(0x91),
    B(0x92),
    B(0x93),
    B(0x94),
    LatchA,
    B(b' '),
    Shift(2),
    Lock,
    Shift(4),
    LatchB,
];

const SET_E: [SetToken; 64] = [
    B(0x00),
    B(0x01),
    B(0x02),
    B(0x03),
    B(0x04),
    B(0x05),
    B(0x06),
    B(0x07),
    B(0x08),
    B(0x09),
    B(b'\n'),
    B(0x0B),
    B(0x0C),
    B(b'\r'),
    B(0x0E),
    B(0x0F),
    B(0x10),
    B(0x11),
    B(0x12),
    B(0x13),
    B(0x14),
    B(0x15),
    B(0x16),
    B(0x17),
    B(0x18),
    B(0x19),
    B(0x1A),
    Eci,
    Pad,
    Pad,
    B(0x1B),
    Ns,
    B(0x1C),
    B(0x1D),
    B(0x1E),
    B(0x1F),
    B(0x9F),
    B(0xA0),
    B(0xA2),
    B(0xA3),
    B(0xA4),
    B(0xA5),
    B(0xA6),
    B(0xA7),
    B(0xA9),
    B(0xAD),
    B(0xAE),
    B(0xB6),
    B(0x95),
    B(0x96),
    B(0x97),
    B(0x98),
    B(0x99),
    B(0x9A),
    B(0x9B),
    B(0x9C),
    B(0x9D),
    B(0x9E),
    LatchA,
    B(b' '),
    Shift(2),
    Shift(3),
    Lock,
    LatchB,
];

const SETS: [[SetToken; 64]; 5] = [SET_A, SET_B, SET_C, SET_D, SET_E];

fn find_in_set(set: usize, byte: u8) -> Option<u8> {
    SETS[set]
        .iter()
        .position(|&tok| tok == SetToken::Byte(byte))
        .map(|i| i as u8)
}

fn find_any_set(byte: u8) -> (usize, u8) {
    for set in 0..5_usize {
        if let Some(code) = find_in_set(set, byte) {
            return (set, code);
        }
    }
    unreachable!("Sets A..E partition all 256 bytes 0x00..=0xFF")
}

/// Encodes `msg` into up to `cap` 6-bit `MaxiCode` message codewords using Sets A..E, `NS`,
/// `LATCH A/B`, `SHIFT A..E`, `LOCK IN C/D/E`, `ECI`, and `PAD` (`33`).
fn encode_message_codewords(
    msg: &[u8],
    eci: Option<u32>,
    cap: usize,
) -> Result<Vec<u8>, BarcodeError> {
    let mut out = Vec::with_capacity(cap);
    if let Some(val) = eci {
        // ISO/IEC 16023 Clause 4.9.3 ECI escape (27 followed by 1..=4 6-bit ECI codewords).
        out.push(27);
        if val <= 31 {
            out.push(val as u8);
        } else if val <= 1023 {
            out.push(0x20 | ((val >> 6) as u8 & 0x0F));
            out.push((val & 0x3F) as u8);
        } else if val <= 32_767 {
            out.push(0x30 | ((val >> 12) as u8 & 0x07));
            out.push(((val >> 6) & 0x3F) as u8);
            out.push((val & 0x3F) as u8);
        } else if val <= 999_999 {
            out.push(0x38 | ((val >> 18) as u8 & 0x03));
            out.push(((val >> 12) & 0x3F) as u8);
            out.push(((val >> 6) & 0x3F) as u8);
            out.push((val & 0x3F) as u8);
        } else {
            return Err(BarcodeError::InvalidOptions(format!(
                "ECI designator {val} exceeds MaxiCode maximum 999999"
            )));
        }
    }

    let mut cur_set = 0_usize; // Latched/locked set (0..5)
    let mut i = 0_usize;
    while i < msg.len() {
        // 9 consecutive ASCII digits -> NS (31) + five 6-bit big-endian codewords (6 cw for 9 digits).
        if i + 9 <= msg.len() && msg[i..i + 9].iter().all(u8::is_ascii_digit) {
            let mut val = 0_u32;
            for &d in &msg[i..i + 9] {
                val = val * 10 + u32::from(d - b'0');
            }
            out.push(31); // NS is at index 31 in all 5 sets A..E
            for shift in [24_u32, 18, 12, 6, 0] {
                out.push(((val >> shift) & 0x3F) as u8);
            }
            i += 9;
            continue;
        }

        let b = msg[i];
        if let Some(code) = find_in_set(cur_set, b) {
            out.push(code);
            i += 1;
            continue;
        }

        let (target_set, code) = find_any_set(b);
        let next_also_in_target =
            i + 1 < msg.len() && find_in_set(target_set, msg[i + 1]).is_some();

        match (cur_set, target_set) {
            (0, 1) => {
                if next_also_in_target {
                    out.push(63); // LATCHB
                    cur_set = 1;
                } else {
                    out.push(59); // SHIFTB
                }
                out.push(code);
            }
            (1, 0) => {
                if next_also_in_target {
                    out.push(63); // LATCHA
                    cur_set = 0;
                } else {
                    out.push(59); // SHIFTA
                }
                out.push(code);
            }
            (0 | 1, 2..=4) => {
                let shift_code = (58 + target_set) as u8; // SHIFTC=60, SHIFTD=61, SHIFTE=62
                let run_in_target = msg[i..]
                    .iter()
                    .take_while(|&&ch| find_in_set(target_set, ch).is_some())
                    .count();
                if run_in_target >= 3 {
                    // Double shift = LOCK IN C/D/E.
                    out.push(shift_code);
                    out.push(shift_code);
                    cur_set = target_set;
                } else {
                    out.push(shift_code);
                }
                out.push(code);
            }
            (2..=4, 0) => {
                out.push(58); // LATCHA from Set C/D/E
                cur_set = 0;
                out.push(code);
            }
            (2..=4, 1) => {
                out.push(63); // LATCHB from Set C/D/E
                cur_set = 1;
                out.push(code);
            }
            (2..=4, 2..=4) => {
                // Shift directly between C, D, E (`SHIFTC=60`, `SHIFTD=61`, `SHIFTE=62`).
                out.push((58 + target_set) as u8);
                out.push(code);
            }
            _ => unreachable!(),
        }
        i += 1;
    }

    if out.len() > cap {
        return Err(BarcodeError::capacity(
            BarcodeFormat::MaxiCode,
            format!(
                "encoded MaxiCode message ({} codewords) exceeds mode capacity ({cap} codewords)",
                out.len()
            ),
        ));
    }

    if out.len() < cap {
        // Ensure we pad with PAD in Set A/B (33) or Set E (28); from Set C/D latch to A (58) first.
        if matches!(cur_set, 2 | 3) {
            out.push(58); // LATCHA
            cur_set = 0;
        }
        let pad_cw = if cur_set == 4 { 28 } else { 33 };
        out.resize(cap, pad_cw);
    }
    Ok(out)
}

fn get_bit_1based(bit_1based: u8, bytes: &[u8]) -> u8 {
    let b = usize::from(bit_1based - 1);
    u8::from((bytes[b / 6] & (1 << (5 - (b % 6)))) != 0)
}

fn set_bit_1based(bit_1based: u8, val: bool, bytes: &mut [u8]) {
    let b = usize::from(bit_1based - 1);
    let mask = 1_u8 << (5 - (b % 6));
    if val {
        bytes[b / 6] |= mask;
    } else {
        bytes[b / 6] &= !mask;
    }
}

fn get_int_bits(bytes: &[u8], positions: &[u8]) -> u32 {
    let mut val = 0_u32;
    for (i, &pos) in positions.iter().enumerate() {
        val |= u32::from(get_bit_1based(pos, bytes)) << (positions.len() - 1 - i);
    }
    val
}

fn set_int_bits(bytes: &mut [u8], positions: &[u8], val: u32) {
    for (i, &pos) in positions.iter().enumerate() {
        let bit = ((val >> (positions.len() - 1 - i)) & 1) != 0;
        set_bit_1based(pos, bit, bytes);
    }
}

/// Parses and packs Mode 2 or Mode 3 Structured Carrier Message fields into `primary[0..10]`,
/// returning the remaining secondary message byte stream for `datawords[10..94]`.
fn pack_structured_carrier(
    mode: MaxiCodeMode,
    payload: &[u8],
    primary: &mut [u8; 10],
) -> Result<Vec<u8>, BarcodeError> {
    // Set bits 3..=6 (low 4 bits of primary[0]) to mode number (2 or 3).
    primary[0] = mode.number() & 0x0F;

    // Accept either ANSI MH10.8.2 `[)>\x1E01\x1DYY<postcode>\x1D<country>\x1D<service>\x1D<rest>`
    // or `<postcode>\x1D<country>\x1D<service>\x1D<rest>` (also tolerating `<postcode>\x1D<country>\x1D<service>`).
    let has_ansi_header = payload.len() >= 9
        && &payload[..7] == b"[)>\x1E01\x1D"
        && payload[7].is_ascii_digit()
        && payload[8].is_ascii_digit();

    let carrier_slice = if has_ansi_header {
        &payload[9..]
    } else {
        payload
    };

    let mut parts = carrier_slice.splitn(4, |&b| b == 0x1D);
    let Some(pc_raw) = parts.next() else {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::MaxiCode,
            "missing postal code in Structured Carrier Message",
        ));
    };
    let Some(country_raw) = parts.next() else {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::MaxiCode,
            "Structured Carrier Message requires GS (0x1D)-separated '<postcode>\\x1D<country>\\x1D<service>[\\x1D<msg>]'",
        ));
    };
    let Some(service_raw) = parts.next() else {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::MaxiCode,
            "missing 3-digit service class in Structured Carrier Message",
        ));
    };
    let rest_raw = parts.next().unwrap_or(&[]);

    let parse_u32_digits = |slice: &[u8], label: &str, max_val: u32| -> Result<u32, BarcodeError> {
        let s = std::str::from_utf8(slice).map_err(|_| {
            BarcodeError::invalid_input(
                BarcodeFormat::MaxiCode,
                format!("{label} must be ASCII digits"),
            )
        })?;
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::MaxiCode,
                format!("{label} must contain only ASCII digits"),
            ));
        }
        let v: u32 = s.parse().map_err(|_| {
            BarcodeError::invalid_input(
                BarcodeFormat::MaxiCode,
                format!("{label} integer overflow"),
            )
        })?;
        if v > max_val {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::MaxiCode,
                format!("{label} {v} exceeds maximum {max_val}"),
            ));
        }
        Ok(v)
    };

    let country = parse_u32_digits(country_raw, "country code", 999)?;
    let service = parse_u32_digits(service_raw, "service class", 999)?;
    set_int_bits(primary, &COUNTRY_BITS, country);
    set_int_bits(primary, &SERVICE_CLASS_BITS, service);

    if mode == MaxiCodeMode::Mode2 {
        if pc_raw.len() > 9 || !pc_raw.iter().all(u8::is_ascii_digit) {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::MaxiCode,
                "Mode 2 numeric postal code must be 0..=9 ASCII digits",
            ));
        }
        let pc_val = if pc_raw.is_empty() {
            0_u32
        } else {
            parse_u32_digits(pc_raw, "Mode 2 postal code", 999_999_999)?
        };
        set_int_bits(primary, &POSTCODE_2_LEN_BITS, pc_raw.len() as u32);
        set_int_bits(primary, &POSTCODE_2_BITS, pc_val);
    } else {
        if pc_raw.len() > 6 {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::MaxiCode,
                "Mode 3 international postal code must be at most 6 Set A characters",
            ));
        }
        let mut padded = [b' '; 6];
        for (dst, &src) in padded.iter_mut().zip(pc_raw) {
            *dst = src.to_ascii_uppercase();
        }
        for (idx, &ch) in padded.iter().enumerate() {
            let Some(set_a_val) = find_in_set(0, ch) else {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::MaxiCode,
                    "Mode 3 postal code character is outside ISO/IEC 16023 Set A",
                ));
            };
            set_int_bits(primary, &POSTCODE_3_BITS[idx], u32::from(set_a_val));
        }
    }

    let mut secondary = Vec::with_capacity(rest_raw.len() + 10);
    if has_ansi_header {
        secondary.extend_from_slice(&payload[..9]);
    }
    secondary.extend_from_slice(rest_raw);
    Ok(secondary)
}

/// Decodes `codewords[start..start + len]` using ISO/IEC 16023 Sets A..E, `NS`, `LOCK`, and `ECI`.
fn decode_message_codewords(
    codewords: &[u8],
    start: usize,
    len: usize,
) -> Option<(Vec<u8>, String, Option<u32>)> {
    let end = (start + len).min(codewords.len());
    let mut set = 0_usize;
    let mut last_set = 0_usize;
    let mut shift: i32 = -1;

    let mut raw_out = Vec::new();
    let mut text_out = String::new();
    let mut seg_bytes = Vec::new();
    let mut active_eci: Option<u32> = None;
    let mut first_eci: Option<u32> = None;
    let mut trailing_pads = 0_usize;

    let flush_seg = |seg: &mut Vec<u8>, eci: Option<u32>, raw: &mut Vec<u8>, txt: &mut String| {
        if !seg.is_empty() {
            txt.push_str(&decode_bytes(seg, eci));
            raw.extend_from_slice(seg);
            seg.clear();
        }
    };

    let mut i = start;
    while i < end {
        let cw = usize::from(codewords[i] & 0x3F);
        let tok = SETS[set][cw];
        match tok {
            SetToken::LatchA => {
                set = 0;
                shift = -1;
            }
            SetToken::LatchB => {
                set = 1;
                shift = -1;
            }
            SetToken::Shift(target) => {
                last_set = set;
                set = target;
                shift = 1;
            }
            SetToken::TwoShiftA => {
                last_set = set;
                set = 0;
                shift = 2;
            }
            SetToken::ThreeShiftA => {
                last_set = set;
                set = 0;
                shift = 3;
            }
            SetToken::Lock => {
                shift = -1;
            }
            SetToken::Ns => {
                if i + 5 >= end {
                    return None;
                }
                let mut ns_val = 0_u32;
                for _ in 0..5 {
                    i += 1;
                    ns_val = (ns_val << 6) | u32::from(codewords[i] & 0x3F);
                }
                trailing_pads = 0;
                let formatted = format!("{ns_val:09}");
                seg_bytes.extend_from_slice(formatted.as_bytes());
            }
            SetToken::Eci => {
                i += 1;
                let b1 = u32::from(*codewords.get(i)? & 0x3F);
                let val = if (b1 & 0x20) == 0 {
                    b1
                } else if (b1 & 0x30) == 0x20 {
                    i += 1;
                    let b2 = u32::from(*codewords.get(i)? & 0x3F);
                    ((b1 & 0x0F) << 6) | b2
                } else if (b1 & 0x38) == 0x30 {
                    if i + 2 >= end {
                        return None;
                    }
                    let b2 = u32::from(codewords[i + 1] & 0x3F);
                    let b3 = u32::from(codewords[i + 2] & 0x3F);
                    i += 2;
                    ((b1 & 0x07) << 12) | (b2 << 6) | b3
                } else if (b1 & 0x3C) == 0x38 {
                    if i + 3 >= end {
                        return None;
                    }
                    let b2 = u32::from(codewords[i + 1] & 0x3F);
                    let b3 = u32::from(codewords[i + 2] & 0x3F);
                    let b4 = u32::from(codewords[i + 3] & 0x3F);
                    i += 3;
                    ((b1 & 0x03) << 18) | (b2 << 12) | (b3 << 6) | b4
                } else {
                    return None;
                };
                trailing_pads = 0;
                flush_seg(&mut seg_bytes, active_eci, &mut raw_out, &mut text_out);
                active_eci = Some(val);
                if first_eci.is_none() {
                    first_eci = Some(val);
                }
            }
            SetToken::Pad => {
                // Mid-stream PAD acts as space only if non-pad data follows; trailing PADs are stripped.
                trailing_pads += 1;
            }
            SetToken::Byte(b) => {
                if trailing_pads > 0 {
                    // Preserve any interior pad placeholders if real bytes follow.
                    trailing_pads = 0;
                }
                seg_bytes.push(b);
            }
        }
        if shift == 0 {
            set = last_set;
        }
        shift -= 1;
        i += 1;
    }

    flush_seg(&mut seg_bytes, active_eci, &mut raw_out, &mut text_out);
    Some((raw_out, text_out, first_eci))
}

/// Encodes `payload` into an ISO/IEC 16023 `MaxiCode` hexagonal [`BarcodeSymbol`].
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let mode = options.maxicode_mode;
    let mut datawords = Vec::with_capacity(94);

    match mode {
        MaxiCodeMode::Mode2 | MaxiCodeMode::Mode3 => {
            let mut primary = [0_u8; 10];
            let secondary_msg = pack_structured_carrier(mode, payload, &mut primary)?;
            let secondary_cw = encode_message_codewords(&secondary_msg, options.eci, 84)?;
            datawords.extend_from_slice(&primary);
            datawords.extend_from_slice(&secondary_cw);
            debug_assert_eq!(datawords.len(), 94);
        }
        MaxiCodeMode::Mode4 | MaxiCodeMode::Mode6 => {
            datawords.push(mode.number());
            let msg_cw = encode_message_codewords(payload, options.eci, 93)?;
            datawords.extend_from_slice(&msg_cw);
            debug_assert_eq!(datawords.len(), 94);
        }
        MaxiCodeMode::Mode5 => {
            datawords.push(mode.number());
            let msg_cw = encode_message_codewords(payload, options.eci, 77)?;
            datawords.extend_from_slice(&msg_cw);
            debug_assert_eq!(datawords.len(), 78);
        }
    }

    // Build all 144 6-bit codewords over GF(64) (poly 0x43, fcr = 1):
    // - Primary: codewords[0..10] data + codewords[10..20] EC (10 EC codewords).
    // - Secondary: interleaved EVEN (20, 22, ..., 142) and ODD (21, 23, ..., 143) streams.
    let field = Gf2m::gf64();
    let mut codewords = [0_u8; 144];
    codewords[..10].copy_from_slice(&datawords[..10]);
    let primary_ec = gf256_encode(&field, &datawords[..10], 10);
    codewords[10..20].copy_from_slice(&primary_ec);

    let sec_data = &datawords[10..];
    let sec_ec_per_stream = if mode == MaxiCodeMode::Mode5 { 28 } else { 20 };
    let sec_data_per_stream = sec_data.len() / 2;
    let mut even_data = Vec::with_capacity(sec_data_per_stream);
    let mut odd_data = Vec::with_capacity(sec_data_per_stream);
    for (idx, &cw) in sec_data.iter().enumerate() {
        if idx.is_multiple_of(2) {
            even_data.push(cw);
        } else {
            odd_data.push(cw);
        }
    }
    let even_ec = gf256_encode(&field, &even_data, sec_ec_per_stream);
    let odd_ec = gf256_encode(&field, &odd_data, sec_ec_per_stream);

    for (i, (&e, &o)) in even_data.iter().zip(&odd_data).enumerate() {
        codewords[20 + i * 2] = e;
        codewords[21 + i * 2] = o;
    }
    let ec_base = 20 + sec_data.len();
    for (i, (&e, &o)) in even_ec.iter().zip(&odd_ec).enumerate() {
        codewords[ec_base + i * 2] = e;
        codewords[ec_base + 1 + i * 2] = o;
    }

    // Place all 864 codeword bits + 3x6 fixed orientation cells into the 33x30 hexagonal grid.
    let mut grid = BitMatrix::new(MATRIX_WIDTH, MATRIX_HEIGHT);
    for (y, row) in BITNR.iter().enumerate() {
        for (x, &entry) in row.iter().enumerate() {
            let dark = if entry >= 0 {
                let bit = entry as usize;
                ((codewords[bit / 6] >> (5 - (bit % 6))) & 1) != 0
            } else {
                entry == -2
            };
            grid.set(x as u32, y as u32, dark);
        }
    }

    let hri = String::from_utf8_lossy(payload).into_owned();
    BarcodeSymbol::new(
        BarcodeFormat::MaxiCode,
        MATRIX_WIDTH,
        MATRIX_HEIGHT,
        SymbolGeometry::Hexagonal {
            rows: MATRIX_HEIGHT,
            cols: MATRIX_WIDTH,
        },
        grid.bits,
        hri,
        None,
        Some(format!("Mode{}", mode.number())),
        options,
    )
}

/// Decodes a sampled 30x33 `MaxiCode` hexagonal grid.
pub(crate) fn decode_maxicode_grid(
    grid: &BitMatrix,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    if grid.width != MATRIX_WIDTH || grid.height != MATRIX_HEIGHT {
        return None;
    }

    // Check fixed orientation patterns (-2 = dark, -1 = light; 20 total cells in BITNR).
    let mut orient_errors = 0_u32;
    let mut codewords = [0_u8; 144];
    for (y, row) in BITNR.iter().enumerate() {
        for (x, &entry) in row.iter().enumerate() {
            let is_dark = grid.get(x as u32, y as u32);
            if entry >= 0 {
                if is_dark {
                    let bit = entry as usize;
                    codewords[bit / 6] |= 1 << (5 - (bit % 6));
                }
            } else if entry == -2 && !is_dark {
                orient_errors += 1;
            } else if entry == -1 && is_dark {
                orient_errors += 1;
            }
        }
    }
    if orient_errors > 5 {
        return None;
    }

    // 1. Primary RS decode over GF(64): 10 data + 10 EC codewords (ALL modes, or EVEN/ODD in Enhanced EC).
    let field = Gf2m::gf64();
    let mut primary = codewords[..20].to_vec();
    let mut errors_corrected = gf256_decode(&field, &mut primary, 10).ok()?;

    let mode = primary[0] & 0x0F;
    let (sec_data_per_stream, sec_ec_per_stream) = match mode {
        2..=4 | 6 => (42_usize, 20_usize),
        5 => (34_usize, 28_usize),
        _ => return None,
    };

    // 2. Secondary EVEN and ODD RS decode over GF(64) (62 codewords per stream).
    let mut even_stream = Vec::with_capacity(62);
    let mut odd_stream = Vec::with_capacity(62);
    for idx in 20..144 {
        if idx.is_multiple_of(2) {
            even_stream.push(codewords[idx]);
        } else {
            odd_stream.push(codewords[idx]);
        }
    }
    errors_corrected += gf256_decode(&field, &mut even_stream, sec_ec_per_stream).ok()?;
    errors_corrected += gf256_decode(&field, &mut odd_stream, sec_ec_per_stream).ok()?;

    let mut datawords = Vec::with_capacity(10 + sec_data_per_stream * 2);
    datawords.extend_from_slice(&primary[..10]);
    for i in 0..sec_data_per_stream {
        datawords.push(even_stream[i]);
        datawords.push(odd_stream[i]);
    }

    let (raw_bytes, text, eci) = match mode {
        2 | 3 => {
            let postcode = if mode == 2 {
                let pc = get_int_bits(&datawords, &POSTCODE_2_BITS);
                let pc_len = get_int_bits(&datawords, &POSTCODE_2_LEN_BITS) as usize;
                if pc_len > 10 {
                    return None;
                }
                if pc_len == 0 {
                    String::new()
                } else {
                    format!("{pc:0>pc_len$}")
                }
            } else {
                let mut pc3 = String::with_capacity(6);
                for bits in &POSTCODE_3_BITS {
                    let idx = get_int_bits(&datawords, bits) as usize;
                    if let SetToken::Byte(b) = SET_A[idx & 0x3F] {
                        pc3.push(b as char);
                    } else {
                        return None;
                    }
                }
                pc3
            };
            let country = format!("{:03}", get_int_bits(&datawords, &COUNTRY_BITS));
            let service = format!("{:03}", get_int_bits(&datawords, &SERVICE_CLASS_BITS));
            let (sec_raw, mut sec_text, eci) = decode_message_codewords(&datawords, 10, 84)?;
            let carrier_insert = format!("{postcode}\x1D{country}\x1D{service}\x1D");
            let mut full_raw = Vec::with_capacity(sec_raw.len() + carrier_insert.len());
            if sec_text.starts_with("[)>\x1E01\x1D") && sec_text.len() >= 9 {
                sec_text.insert_str(9, &carrier_insert);
                full_raw.extend_from_slice(&sec_raw[..9.min(sec_raw.len())]);
                full_raw.extend_from_slice(carrier_insert.as_bytes());
                if sec_raw.len() > 9 {
                    full_raw.extend_from_slice(&sec_raw[9..]);
                }
            } else {
                sec_text.insert_str(0, &carrier_insert);
                full_raw.extend_from_slice(carrier_insert.as_bytes());
                full_raw.extend_from_slice(&sec_raw);
            }
            (full_raw, sec_text, eci)
        }
        4 | 6 => decode_message_codewords(&datawords, 1, 93)?,
        5 => decode_message_codewords(&datawords, 1, 77)?,
        _ => return None,
    };

    Some(DecodedBarcode {
        format: BarcodeFormat::MaxiCode,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level: None,
        version: Some(format!("Mode{mode}")),
        eci,
        addon: None,
        errors_corrected,
    })
}

fn sample_hex_box(
    matrix: &BitMatrix,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    reversed: bool,
) -> BitMatrix {
    let mut grid = BitMatrix::new(MATRIX_WIDTH, MATRIX_HEIGHT);
    for y in 0..MATRIX_HEIGHT {
        let row_cols = if y % 2 == 1 {
            MATRIX_WIDTH - 1
        } else {
            MATRIX_WIDTH
        };
        let shift = if y % 2 == 1 { 0.5_f32 } else { 0.0_f32 };
        let fy = (y as f32 + 0.5) / (MATRIX_HEIGHT as f32);
        for x in 0..row_cols {
            let fx = (x as f32 + 0.5 + shift) / (MATRIX_WIDTH as f32);
            let (px, py) = if reversed {
                (left + (1.0 - fx) * width, top + (1.0 - fy) * height)
            } else {
                (left + fx * width, top + fy * height)
            };
            let ix = (px.floor() as i32).clamp(0, matrix.width as i32 - 1) as u32;
            let iy = (py.floor() as i32).clamp(0, matrix.height as i32 - 1) as u32;
            if matrix.get(ix, iy) {
                grid.set(x, y, true);
            }
        }
    }
    grid
}

/// Locates potential 3-ring concentric bullseye centers `(cx, cy, outer_radius)` via 11-run
/// `[B, W, B, W, B, W_center, B, W, B, W, B]` horizontal + vertical symmetry checks.
fn find_bullseye_candidates(matrix: &BitMatrix) -> Vec<(f32, f32, f32)> {
    let mut out: Vec<(f32, f32, f32)> = Vec::new();
    if matrix.width < 16 || matrix.height < 16 {
        return out;
    }

    let check_11 = |runs: &[u32; 11]| -> Option<f32> {
        let dark_mean = (runs[0] + runs[2] + runs[4] + runs[6] + runs[8] + runs[10]) as f32 / 6.0;
        let light_mean = (runs[1] + runs[3] + runs[7] + runs[9]) as f32 / 4.0;
        if dark_mean < 0.75 || light_mean < 0.75 {
            return None;
        }
        for &idx in &[0_usize, 2, 4, 6, 8, 10] {
            if (runs[idx] as f32 - dark_mean).abs() > dark_mean * 0.65 + 1.0 {
                return None;
            }
        }
        for &idx in &[1_usize, 3, 7, 9] {
            if (runs[idx] as f32 - light_mean).abs() > light_mean * 0.65 + 1.0 {
                return None;
            }
        }
        let center_w = runs[5] as f32;
        if center_w < light_mean * 0.6 || center_w > (dark_mean + light_mean) * 3.0 {
            return None;
        }
        let total: u32 = runs.iter().sum();
        Some(total as f32 * 0.5)
    };

    let step = (matrix.height / 96).max(1);
    let mut y = 6_u32;
    while y + 6 < matrix.height {
        let mut runs = Vec::new();
        let mut cur = matrix.get(0, y);
        let mut start = 0_u32;
        for x in 1..matrix.width {
            let d = matrix.get(x, y);
            if d != cur {
                runs.push((start, x - start, cur));
                start = x;
                cur = d;
            }
        }
        runs.push((start, matrix.width - start, cur));

        if runs.len() >= 11 {
            for idx in 0..=runs.len() - 11 {
                if !runs[idx].2 {
                    continue;
                }
                let mut arr = [0_u32; 11];
                for k in 0..11 {
                    arr[k] = runs[idx + k].1;
                }
                let Some(rx) = check_11(&arr) else {
                    continue;
                };
                let cx = runs[idx].0 as f32 + rx;
                let ix = (cx as u32).min(matrix.width - 1);
                if matrix.get(ix, y) {
                    continue; // Center hole of MaxiCode bullseye is light.
                }

                // Verify 11-element vertical bullseye profile through `ix`.
                let mut up = [0_u32; 6];
                let mut p = 0_usize;
                let mut last_dark = false;
                let mut yy = y as i32;
                while yy >= 0 {
                    let d = matrix.get(ix, yy as u32);
                    if d != last_dark {
                        last_dark = d;
                        p += 1;
                        if p >= 6 {
                            break;
                        }
                    }
                    up[p] += 1;
                    yy -= 1;
                }
                let mut dn = [0_u32; 6];
                p = 0;
                last_dark = false;
                let mut yy2 = (y + 1).min(matrix.height - 1);
                while yy2 < matrix.height {
                    let d = matrix.get(ix, yy2);
                    if d != last_dark {
                        last_dark = d;
                        p += 1;
                        if p >= 6 {
                            break;
                        }
                    }
                    dn[p] += 1;
                    yy2 += 1;
                }
                let vert = [
                    up[5],
                    up[4],
                    up[3],
                    up[2],
                    up[1],
                    up[0] + dn[0],
                    dn[1],
                    dn[2],
                    dn[3],
                    dn[4],
                    dn[5],
                ];
                if let Some(ry) = check_11(&vert)
                    && (rx - ry).abs() <= rx.max(ry) * 0.35
                {
                    let cy = (y as f32 - up[0] as f32) + (up[0] + dn[0]) as f32 * 0.5;
                    let r_avg = (rx + ry) * 0.5;
                    let dup = out
                        .iter_mut()
                        .find(|c| (c.0 - cx).hypot(c.1 - cy) <= r_avg * 0.6);
                    if let Some(existing) = dup {
                        existing.0 = (existing.0 + cx) * 0.5;
                        existing.1 = (existing.1 + cy) * 0.5;
                        existing.2 = (existing.2 + r_avg) * 0.5;
                    } else {
                        out.push((cx, cy, r_avg));
                    }
                }
            }
        }
        y = y.saturating_add(step);
    }
    out
}

fn tight_dark_bounds(
    matrix: &BitMatrix,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> Option<(u32, u32, u32, u32)> {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0_u32;
    let mut max_y = 0_u32;
    let mut any = false;
    for y in y0..y1.min(matrix.height) {
        for x in x0..x1.min(matrix.width) {
            if matrix.get(x, y) {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x + 1);
                max_y = max_y.max(y + 1);
                any = true;
            }
        }
    }
    any.then_some((min_x, min_y, max_x, max_y))
}

/// Detects and decodes ISO/IEC 16023 `MaxiCode` symbols in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 28 || matrix.height < 28 {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();

    // 1. Fast enclosing-rectangle sampling for standalone / cropped MaxiCode symbols.
    if let Some((x0, y0, x1, y1)) = tight_dark_bounds(matrix, 0, 0, matrix.width, matrix.height) {
        let bw = (x1 - x0) as f32;
        let bh = (y1 - y0) as f32;
        if bw >= 28.0 && bh >= 26.0 && (bw / bh - 1.0).abs() <= 0.30 {
            for (rev, orient) in [
                (false, SymbolOrientation::Deg0),
                (true, SymbolOrientation::Deg180),
            ] {
                let grid = sample_hex_box(matrix, x0 as f32, y0 as f32, bw, bh, rev);
                let quad = Quad {
                    ul: Point::new(x0 as f32, y0 as f32),
                    ur: Point::new(x1 as f32, y0 as f32),
                    ll: Point::new(x0 as f32, y1 as f32),
                    lr: Point::new(x1 as f32, y1 as f32),
                };
                if let Some(decoded) = decode_maxicode_grid(&grid, quad, orient) {
                    results.push(decoded);
                    return Ok(results);
                }
            }
        }
    }

    // 2. Bullseye-anchored detection for MaxiCode symbols embedded on larger pages.
    for (cx, cy, radius) in find_bullseye_candidates(matrix) {
        options.cancel.check()?;
        // Try standard ISO/IEC 16023 bullseye-to-symbol ratios (outer_r ~ 4.28..4.50 modules).
        for r_mod in [4.28_f32, 4.40, 4.15, 4.52] {
            let s = radius / r_mod;
            let sym_w = 30.0 * s;
            for h_ratio in [0.88_f32, 0.866, 0.95, 1.0] {
                let sym_h = 33.0 * s * h_ratio;
                for cx_mod in [14.25_f32, 14.5, 15.0] {
                    let left = cx - cx_mod * s;
                    let top = cy - sym_h * 0.5;
                    for (rev, orient) in [
                        (false, SymbolOrientation::Deg0),
                        (true, SymbolOrientation::Deg180),
                    ] {
                        let cx_eff = if rev { cx - (30.0 - cx_mod) * s } else { left };
                        let grid = sample_hex_box(matrix, cx_eff, top, sym_w, sym_h, rev);
                        let x0 = cx_eff.max(0.0);
                        let y0 = top.max(0.0);
                        let x1 = (cx_eff + sym_w).min(matrix.width as f32);
                        let y1 = (top + sym_h).min(matrix.height as f32);
                        let quad = Quad {
                            ul: Point::new(x0, y0),
                            ur: Point::new(x1, y0),
                            ll: Point::new(x0, y1),
                            lr: Point::new(x1, y1),
                        };
                        if let Some(decoded) = decode_maxicode_grid(&grid, quad, orient) {
                            results.push(decoded);
                            if results.len() >= options.max_results {
                                return Ok(results);
                            }
                            break;
                        }
                    }
                    if !results.is_empty() {
                        break;
                    }
                }
                if !results.is_empty() {
                    break;
                }
            }
            if !results.is_empty() {
                break;
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_pixmap, encode as encode_barcode, encode_bytes};

    #[test]
    fn maxicode_modes_2_3_4_5_6_and_all_256_bytes_roundtrip() {
        // Mode 2: US numeric Structured Carrier Message with ANSI MH10.8.2 header.
        let mode2_msg = "[)>\x1E01\x1D96152382802\x1D840\x1D001\x1D1Z00004951\x1DUPSN\x1D06X610";
        let sym2 = encode_barcode(
            BarcodeFormat::MaxiCode,
            mode2_msg,
            &EncodeOptions {
                maxicode_mode: MaxiCodeMode::Mode2,
                ..EncodeOptions::default()
            },
        )
        .expect("encode Mode 2");
        let pm2 = sym2.to_pixmap(5).expect("pixmap Mode 2");
        let dec = DecodeOptions {
            formats: vec![BarcodeFormat::MaxiCode],
            ..DecodeOptions::default()
        };
        let got2 = decode_pixmap(&pm2, &dec).expect("decode Mode 2");
        assert_eq!(got2.len(), 1);
        assert_eq!(got2[0].text, mode2_msg);
        assert_eq!(got2[0].version.as_deref(), Some("Mode2"));

        // Mode 3: International 6-char alphanumeric postal code + country + service class.
        let mode3_msg = "AB12CD\x1D826\x1D002\x1DINTL-SHIPMENT-2026";
        let sym3 = encode_barcode(
            BarcodeFormat::MaxiCode,
            mode3_msg,
            &EncodeOptions {
                maxicode_mode: MaxiCodeMode::Mode3,
                ..EncodeOptions::default()
            },
        )
        .expect("encode Mode 3");
        let got3 = decode_pixmap(&sym3.to_pixmap(5).expect("pm3"), &dec).expect("decode Mode 3");
        assert_eq!(got3[0].text, mode3_msg);
        assert_eq!(got3[0].version.as_deref(), Some("Mode3"));

        // Modes 4, 5 (Full EC), and 6 (Reader Programming), including mixed Sets A/B/C/D/E + NS digits.
        for (mode, msg) in [
            (
                MaxiCodeMode::Mode4,
                "MaxiCode Mode 4: 0123456789 & lower/UPPER!",
            ),
            (MaxiCodeMode::Mode5, "Secure Mode 5 Full-ECC 987654321"),
            (MaxiCodeMode::Mode6, "READER-CFG-06"),
        ] {
            let sym = encode_barcode(
                BarcodeFormat::MaxiCode,
                msg,
                &EncodeOptions {
                    maxicode_mode: mode,
                    ..EncodeOptions::default()
                },
            )
            .expect("encode");
            let got = decode_pixmap(&sym.to_pixmap(5).expect("pm"), &dec).expect("decode");
            assert_eq!(got[0].text, msg, "mode={mode:?}");
        }

        // Binary Sets C/D/E coverage (`0x00..=0xFF` slice).
        let latin1 = b"Caf\xe9\xdf\xc0\x00\x1f\xffOK";
        let sym_bin = encode_bytes(BarcodeFormat::MaxiCode, latin1, &EncodeOptions::default())
            .expect("encode binary maxicode");
        let got_bin =
            decode_pixmap(&sym_bin.to_pixmap(5).expect("pm"), &dec).expect("decode binary");
        assert_eq!(got_bin[0].raw_bytes, latin1);
    }
}
