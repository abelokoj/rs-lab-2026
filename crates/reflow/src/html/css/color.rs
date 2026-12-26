//! Colors in every notation of CSS Color Level 4, as sRGB.

use super::token::{Token, as_function, split_at_top, split_commas, split_spaces};
use super::values::{Units, angle, number_or_percent};

/// `color-mix()` nested deeper than this is invalid.
const MAX_NESTING: usize = 8;

/// Red, green, blue, and opacity from 0 to 1, in sRGB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rgba {
    pub(crate) rgb: [f32; 3],
    pub(crate) alpha: f32,
}

impl Rgba {
    pub(crate) const BLACK: Self = Self::opaque([0.0; 3]);
    pub(crate) const WHITE: Self = Self::opaque([1.0; 3]);
    pub(crate) const TRANSPARENT: Self = Self {
        rgb: [0.0; 3],
        alpha: 0.0,
    };

    pub(crate) const fn opaque(rgb: [f32; 3]) -> Self {
        Self { rgb, alpha: 1.0 }
    }

    const fn from_code(code: u32) -> Self {
        let [_, r, g, b] = code.to_be_bytes();
        Self::opaque([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0])
    }
}

/// A color that may be that of the text.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) enum CssColor {
    #[default]
    Current,
    Fixed(Rgba),
}

impl CssColor {
    pub(crate) const fn or_current(self, current: Rgba) -> Rgba {
        match self {
            Self::Current => current,
            Self::Fixed(color) => color,
        }
    }
}

pub(crate) fn parse_color(tokens: &[Token], units: &Units) -> Option<CssColor> {
    parse(tokens, units, 0)
}

fn parse(tokens: &[Token], units: &Units, depth: usize) -> Option<CssColor> {
    if depth > MAX_NESTING {
        return None;
    }
    if let [Token::Hash(digits)] = tokens {
        return hex(digits).map(CssColor::Fixed);
    }
    if let [Token::Ident(name)] = tokens {
        let name = name.to_ascii_lowercase();
        return match name.as_str() {
            "currentcolor" => Some(CssColor::Current),
            "transparent" => Some(CssColor::Fixed(Rgba::TRANSPARENT)),
            name => named(name)
                .or_else(|| system(name))
                .map(|code| CssColor::Fixed(Rgba::from_code(code))),
        };
    }
    let (name, inner) = as_function(tokens)?;
    if name == "color-mix" {
        return mix(inner, units, depth).map(CssColor::Fixed);
    }
    function(&name, inner, units).map(CssColor::Fixed)
}

fn hex(digits: &str) -> Option<Rgba> {
    let values = digits
        .chars()
        .map(|c| c.to_digit(16))
        .collect::<Option<Vec<u32>>>()?;
    let parts: Vec<f32> = match values.len() {
        3 | 4 => values.iter().map(|v| (v * 17) as f32 / 255.0).collect(),
        6 | 8 => values
            .chunks(2)
            .map(|pair| (pair[0] * 16 + pair[1]) as f32 / 255.0)
            .collect(),
        _ => return None,
    };
    Some(Rgba {
        rgb: [parts[0], parts[1], parts[2]],
        alpha: parts.get(3).copied().unwrap_or(1.0),
    })
}

/// Reads a component, where 100% stands for `whole` and `none` for 0.
fn component(tokens: &[Token], units: &Units, whole: f32) -> Option<f32> {
    match tokens {
        [token] if token.is_ident("none") => Some(0.0),
        [Token::Percent(value)] => Some(value / 100.0 * whole),
        _ => number_or_percent(tokens, units),
    }
}

fn hue(tokens: &[Token], units: &Units) -> Option<f32> {
    angle(tokens, units).or_else(|| component(tokens, units, 360.0))
}

fn function(name: &str, inner: &[Token], units: &Units) -> Option<Rgba> {
    // Either `a, b, c, alpha` or `a b c / alpha`.
    let commas = split_commas(inner);
    let (mut parts, alpha) = if commas.len() > 1 {
        let alpha = commas.get(3).copied();
        (commas.into_iter().take(3).collect::<Vec<_>>(), alpha)
    } else {
        let halves = split_at_top(inner, |token| *token == Token::Delim('/'));
        (split_spaces(halves.first()?), halves.get(1).copied())
    };
    let alpha = match alpha {
        Some(alpha) => component(alpha, units, 1.0)?.clamp(0.0, 1.0),
        None => 1.0,
    };
    let mut space = String::new();
    if name == "color" {
        let [Token::Ident(name)] = parts.first()? else {
            return None;
        };
        space = name.to_ascii_lowercase();
        parts.remove(0);
    }
    let &[a, b, c] = parts.as_slice() else {
        return None;
    };
    let share = |tokens| component(tokens, units, 100.0).map(|v| (v / 100.0).clamp(0.0, 1.0));
    let rgb = match name {
        "rgb" | "rgba" => {
            let part = |tokens| component(tokens, units, 255.0).map(|v| v / 255.0);
            [part(a)?, part(b)?, part(c)?]
        }
        "hsl" | "hsla" => hsl_to_rgb(hue(a, units)?, share(b)?, share(c)?),
        "hwb" => {
            let (white, black) = (share(b)?, share(c)?);
            if white + black >= 1.0 {
                [white / (white + black); 3]
            } else {
                hsl_to_rgb(hue(a, units)?, 1.0, 0.5).map(|v| v * (1.0 - white - black) + white)
            }
        }
        "lab" => lab_to_rgb([
            component(a, units, 100.0)?,
            component(b, units, 125.0)?,
            component(c, units, 125.0)?,
        ]),
        "lch" => {
            let (chroma, hue) = (component(b, units, 150.0)?, hue(c, units)?.to_radians());
            lab_to_rgb([
                component(a, units, 100.0)?,
                chroma * hue.cos(),
                chroma * hue.sin(),
            ])
        }
        "oklab" => oklab_to_rgb([
            component(a, units, 1.0)?,
            component(b, units, 0.4)?,
            component(c, units, 0.4)?,
        ]),
        "oklch" => {
            let (chroma, hue) = (component(b, units, 0.4)?, hue(c, units)?.to_radians());
            oklab_to_rgb([
                component(a, units, 1.0)?,
                chroma * hue.cos(),
                chroma * hue.sin(),
            ])
        }
        "color" => {
            let part = |tokens| component(tokens, units, 1.0);
            from_space(&space, [part(a)?, part(b)?, part(c)?])?
        }
        _ => return None,
    };
    Some(Rgba {
        rgb: rgb.map(|v| if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }),
        alpha,
    })
}

/// Evaluates `color-mix(in <space>, <color> p%?, <color> p%?)`.
fn mix(inner: &[Token], units: &Units, depth: usize) -> Option<Rgba> {
    let parts = split_commas(inner);
    let &[method, first, second] = parts.as_slice() else {
        return None;
    };
    let words = split_spaces(method);
    let space = match words.as_slice() {
        [[keyword], [Token::Ident(space)], ..] if keyword.is_ident("in") => {
            space.to_ascii_lowercase()
        }
        _ => return None,
    };
    let operand = |tokens: &[Token]| {
        let mut share = None;
        let mut color = None;
        for part in split_spaces(tokens) {
            match part {
                [Token::Percent(value)] => share = Some((value / 100.0).clamp(0.0, 1.0)),
                _ => color = parse(part, units, depth + 1),
            }
        }
        // shortcut: `currentcolor` counts as black here; keep the mix until painting if a
        // document needs it.
        Some((color?.or_current(Rgba::BLACK), share))
    };
    let ((a, a_share), (b, b_share)) = (operand(first)?, operand(second)?);
    let (a_share, b_share) = match (a_share, b_share) {
        (None, None) => (0.5, 0.5),
        (Some(share), None) => (share, 1.0 - share),
        (None, Some(share)) => (1.0 - share, share),
        (Some(a), Some(b)) => (a, b),
    };
    let total = a_share + b_share;
    if total <= 0.0 {
        return None;
    }
    let (a_part, b_part) = (a_share / total, b_share / total);
    let alpha = a.alpha.mul_add(a_part, b.alpha * b_part);
    type Transform = fn([f32; 3]) -> [f32; 3];
    fn identity(v: [f32; 3]) -> [f32; 3] {
        v
    }
    fn linearize(v: [f32; 3]) -> [f32; 3] {
        v.map(to_linear)
    }
    fn delinearize(v: [f32; 3]) -> [f32; 3] {
        v.map(from_linear)
    }
    // shortcut: spaces with a hue are mixed along a straight line, as in Oklab.
    let (to_space, from_space): (Transform, Transform) = match space.as_str() {
        "srgb" => (identity, identity),
        "srgb-linear" | "xyz" | "xyz-d65" | "xyz-d50" => (linearize, delinearize),
        _ => (rgb_to_oklab, oklab_to_rgb),
    };
    let (first, second) = (to_space(a.rgb), to_space(b.rgb));
    let mut mixed = [0.0; 3];
    if alpha > 0.0 {
        for (out, (x, y)) in mixed.iter_mut().zip(first.into_iter().zip(second)) {
            *out = (x * a.alpha).mul_add(a_part, y * b.alpha * b_part) / alpha;
        }
    }
    Some(Rgba {
        rgb: from_space(mixed).map(|v| v.clamp(0.0, 1.0)),
        alpha: alpha * total.min(1.0),
    })
}

fn hsl_to_rgb(hue: f32, saturation: f32, lightness: f32) -> [f32; 3] {
    let sector = hue.rem_euclid(360.0) / 30.0;
    let reach = saturation * lightness.min(1.0 - lightness);
    [0.0, 8.0, 4.0].map(|offset| {
        let k = (offset + sector) % 12.0;
        lightness - reach * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    })
}

fn to_linear(value: f32) -> f32 {
    if value.abs() <= 0.040_45 {
        value / 12.92
    } else {
        ((value.abs() + 0.055) / 1.055).powf(2.4).copysign(value)
    }
}

fn from_linear(value: f32) -> f32 {
    if value.abs() <= 0.003_130_8 {
        value * 12.92
    } else {
        value
            .abs()
            .powf(1.0 / 2.4)
            .mul_add(1.055, -0.055)
            .copysign(value)
    }
}

fn multiply(matrix: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    matrix.map(|row| row[0] * v[0] + row[1] * v[1] + row[2] * v[2])
}

const XYZ_TO_RGB: [[f32; 3]; 3] = [
    [3.240_97, -1.537_383_2, -0.498_610_76],
    [-0.969_243_65, 1.875_967_5, 0.041_555_06],
    [0.055_630_08, -0.203_976_96, 1.056_971_5],
];

const D50_TO_D65: [[f32; 3]; 3] = [
    [0.955_473_4, -0.023_098_45, 0.063_259_24],
    [-0.028_369_7, 1.009_995_4, 0.021_041_44],
    [0.012_314_01, -0.020_507_65, 1.330_365_9],
];

fn xyz_to_rgb(xyz: [f32; 3]) -> [f32; 3] {
    multiply(XYZ_TO_RGB, xyz).map(from_linear)
}

fn lab_to_rgb([l, a, b]: [f32; 3]) -> [f32; 3] {
    let fy = (l + 16.0) / 116.0;
    let inverse = |t: f32| {
        if t > 6.0 / 29.0 {
            t * t * t
        } else {
            (116.0 * t - 16.0) * 27.0 / 24389.0
        }
    };
    let xyz = [
        inverse(fy + a / 500.0) * 0.964_295_7,
        inverse(fy),
        inverse(fy - b / 200.0) * 0.825_104_6,
    ];
    xyz_to_rgb(multiply(D50_TO_D65, xyz))
}

fn oklab_to_rgb([l, a, b]: [f32; 3]) -> [f32; 3] {
    let cones = [
        l + 0.396_337_78 * a + 0.215_803_76 * b,
        l - 0.105_561_346 * a - 0.063_854_17 * b,
        l - 0.089_484_18 * a - 1.291_485_5 * b,
    ]
    .map(|v| v * v * v);
    multiply(
        [
            [4.076_741_7, -3.307_711_6, 0.230_969_94],
            [-1.268_438, 2.609_757_4, -0.341_319_38],
            [-0.004_196_086, -0.703_418_6, 1.707_614_7],
        ],
        cones,
    )
    .map(from_linear)
}

fn rgb_to_oklab(rgb: [f32; 3]) -> [f32; 3] {
    let cones = multiply(
        [
            [0.412_221_46, 0.536_332_55, 0.051_445_995],
            [0.211_903_5, 0.680_699_5, 0.107_396_96],
            [0.088_302_46, 0.281_718_85, 0.629_978_7],
        ],
        rgb.map(to_linear),
    )
    .map(f32::cbrt);
    multiply(
        [
            [0.210_454_26, 0.793_617_8, -0.004_072_047],
            [1.977_998_5, -2.428_592_2, 0.450_593_7],
            [0.025_904_037, 0.782_771_77, -0.808_675_77],
        ],
        cones,
    )
}

/// Converts from a space of the `color()` function.
fn from_space(space: &str, v: [f32; 3]) -> Option<[f32; 3]> {
    Some(match space {
        "srgb" => v,
        "srgb-linear" => v.map(from_linear),
        "xyz" | "xyz-d65" => xyz_to_rgb(v),
        "xyz-d50" => xyz_to_rgb(multiply(D50_TO_D65, v)),
        "display-p3" => xyz_to_rgb(multiply(
            [
                [0.486_570_95, 0.265_667_7, 0.198_217_29],
                [0.228_974_56, 0.691_738_5, 0.079_286_91],
                [0.0, 0.045_113_38, 1.043_944_4],
            ],
            v.map(to_linear),
        )),
        "a98-rgb" => xyz_to_rgb(multiply(
            [
                [0.576_669_04, 0.185_558_24, 0.188_228_65],
                [0.297_344_98, 0.627_363_57, 0.075_291_46],
                [0.027_031_36, 0.070_688_85, 0.991_337_54],
            ],
            v.map(|v| v.abs().powf(563.0 / 256.0).copysign(v)),
        )),
        "prophoto-rgb" => {
            let light = v.map(|v| {
                if v.abs() <= 16.0 / 512.0 {
                    v / 16.0
                } else {
                    v.abs().powf(1.8).copysign(v)
                }
            });
            let xyz = multiply(
                [
                    [0.797_760_5, 0.135_185_84, 0.031_349_35],
                    [0.288_071_13, 0.711_843_2, 0.000_085_7],
                    [0.0, 0.0, 0.825_104_6],
                ],
                light,
            );
            xyz_to_rgb(multiply(D50_TO_D65, xyz))
        }
        "rec2020" => {
            const ALPHA: f32 = 1.099_296_8;
            const BETA: f32 = 0.018_053_97;
            let light = v.map(|v| {
                if v.abs() < BETA * 4.5 {
                    v / 4.5
                } else {
                    ((v.abs() + ALPHA - 1.0) / ALPHA)
                        .powf(1.0 / 0.45)
                        .copysign(v)
                }
            });
            xyz_to_rgb(multiply(
                [
                    [0.636_958_05, 0.144_616_9, 0.168_880_98],
                    [0.262_700_2, 0.677_998_1, 0.059_301_72],
                    [0.0, 0.028_072_69, 1.060_985],
                ],
                light,
            ))
        }
        _ => return None,
    })
}

/// Colors that stand for parts of the user interface, as on a plain white page.
fn system(name: &str) -> Option<u32> {
    Some(match name {
        "canvas" | "field" | "window" | "highlighttext" | "accentcolortext"
        | "selecteditemtext" => 0xff_ffff,
        "canvastext" | "fieldtext" | "buttontext" | "windowtext" | "marktext" => 0,
        "linktext" => 0x00_00ee,
        "visitedtext" => 0x55_1a8b,
        "activetext" => 0xff_0000,
        "buttonface" => 0xef_efef,
        "buttonborder" => 0x76_7676,
        "graytext" => 0x80_8080,
        "highlight" | "accentcolor" | "selecteditem" => 0x33_67d1,
        "mark" => 0xff_ff00,
        _ => return None,
    })
}

fn named(name: &str) -> Option<u32> {
    let index = NAMED.binary_search_by_key(&name, |&(name, _)| name).ok()?;
    Some(NAMED[index].1)
}

/// The named colors of CSS, sorted by name.
const NAMED: [(&str, u32); 148] = [
    ("aliceblue", 0xf0_f8ff),
    ("antiquewhite", 0xfa_ebd7),
    ("aqua", 0x00_ffff),
    ("aquamarine", 0x7f_ffd4),
    ("azure", 0xf0_ffff),
    ("beige", 0xf5_f5dc),
    ("bisque", 0xff_e4c4),
    ("black", 0x00_0000),
    ("blanchedalmond", 0xff_ebcd),
    ("blue", 0x00_00ff),
    ("blueviolet", 0x8a_2be2),
    ("brown", 0xa5_2a2a),
    ("burlywood", 0xde_b887),
    ("cadetblue", 0x5f_9ea0),
    ("chartreuse", 0x7f_ff00),
    ("chocolate", 0xd2_691e),
    ("coral", 0xff_7f50),
    ("cornflowerblue", 0x64_95ed),
    ("cornsilk", 0xff_f8dc),
    ("crimson", 0xdc_143c),
    ("cyan", 0x00_ffff),
    ("darkblue", 0x00_008b),
    ("darkcyan", 0x00_8b8b),
    ("darkgoldenrod", 0xb8_860b),
    ("darkgray", 0xa9_a9a9),
    ("darkgreen", 0x00_6400),
    ("darkgrey", 0xa9_a9a9),
    ("darkkhaki", 0xbd_b76b),
    ("darkmagenta", 0x8b_008b),
    ("darkolivegreen", 0x55_6b2f),
    ("darkorange", 0xff_8c00),
    ("darkorchid", 0x99_32cc),
    ("darkred", 0x8b_0000),
    ("darksalmon", 0xe9_967a),
    ("darkseagreen", 0x8f_bc8f),
    ("darkslateblue", 0x48_3d8b),
    ("darkslategray", 0x2f_4f4f),
    ("darkslategrey", 0x2f_4f4f),
    ("darkturquoise", 0x00_ced1),
    ("darkviolet", 0x94_00d3),
    ("deeppink", 0xff_1493),
    ("deepskyblue", 0x00_bfff),
    ("dimgray", 0x69_6969),
    ("dimgrey", 0x69_6969),
    ("dodgerblue", 0x1e_90ff),
    ("firebrick", 0xb2_2222),
    ("floralwhite", 0xff_faf0),
    ("forestgreen", 0x22_8b22),
    ("fuchsia", 0xff_00ff),
    ("gainsboro", 0xdc_dcdc),
    ("ghostwhite", 0xf8_f8ff),
    ("gold", 0xff_d700),
    ("goldenrod", 0xda_a520),
    ("gray", 0x80_8080),
    ("green", 0x00_8000),
    ("greenyellow", 0xad_ff2f),
    ("grey", 0x80_8080),
    ("honeydew", 0xf0_fff0),
    ("hotpink", 0xff_69b4),
    ("indianred", 0xcd_5c5c),
    ("indigo", 0x4b_0082),
    ("ivory", 0xff_fff0),
    ("khaki", 0xf0_e68c),
    ("lavender", 0xe6_e6fa),
    ("lavenderblush", 0xff_f0f5),
    ("lawngreen", 0x7c_fc00),
    ("lemonchiffon", 0xff_facd),
    ("lightblue", 0xad_d8e6),
    ("lightcoral", 0xf0_8080),
    ("lightcyan", 0xe0_ffff),
    ("lightgoldenrodyellow", 0xfa_fad2),
    ("lightgray", 0xd3_d3d3),
    ("lightgreen", 0x90_ee90),
    ("lightgrey", 0xd3_d3d3),
    ("lightpink", 0xff_b6c1),
    ("lightsalmon", 0xff_a07a),
    ("lightseagreen", 0x20_b2aa),
    ("lightskyblue", 0x87_cefa),
    ("lightslategray", 0x77_8899),
    ("lightslategrey", 0x77_8899),
    ("lightsteelblue", 0xb0_c4de),
    ("lightyellow", 0xff_ffe0),
    ("lime", 0x00_ff00),
    ("limegreen", 0x32_cd32),
    ("linen", 0xfa_f0e6),
    ("magenta", 0xff_00ff),
    ("maroon", 0x80_0000),
    ("mediumaquamarine", 0x66_cdaa),
    ("mediumblue", 0x00_00cd),
    ("mediumorchid", 0xba_55d3),
    ("mediumpurple", 0x93_70db),
    ("mediumseagreen", 0x3c_b371),
    ("mediumslateblue", 0x7b_68ee),
    ("mediumspringgreen", 0x00_fa9a),
    ("mediumturquoise", 0x48_d1cc),
    ("mediumvioletred", 0xc7_1585),
    ("midnightblue", 0x19_1970),
    ("mintcream", 0xf5_fffa),
    ("mistyrose", 0xff_e4e1),
    ("moccasin", 0xff_e4b5),
    ("navajowhite", 0xff_dead),
    ("navy", 0x00_0080),
    ("oldlace", 0xfd_f5e6),
    ("olive", 0x80_8000),
    ("olivedrab", 0x6b_8e23),
    ("orange", 0xff_a500),
    ("orangered", 0xff_4500),
    ("orchid", 0xda_70d6),
    ("palegoldenrod", 0xee_e8aa),
    ("palegreen", 0x98_fb98),
    ("paleturquoise", 0xaf_eeee),
    ("palevioletred", 0xdb_7093),
    ("papayawhip", 0xff_efd5),
    ("peachpuff", 0xff_dab9),
    ("peru", 0xcd_853f),
    ("pink", 0xff_c0cb),
    ("plum", 0xdd_a0dd),
    ("powderblue", 0xb0_e0e6),
    ("purple", 0x80_0080),
    ("rebeccapurple", 0x66_3399),
    ("red", 0xff_0000),
    ("rosybrown", 0xbc_8f8f),
    ("royalblue", 0x41_69e1),
    ("saddlebrown", 0x8b_4513),
    ("salmon", 0xfa_8072),
    ("sandybrown", 0xf4_a460),
    ("seagreen", 0x2e_8b57),
    ("seashell", 0xff_f5ee),
    ("sienna", 0xa0_522d),
    ("silver", 0xc0_c0c0),
    ("skyblue", 0x87_ceeb),
    ("slateblue", 0x6a_5acd),
    ("slategray", 0x70_8090),
    ("slategrey", 0x70_8090),
    ("snow", 0xff_fafa),
    ("springgreen", 0x00_ff7f),
    ("steelblue", 0x46_82b4),
    ("tan", 0xd2_b48c),
    ("teal", 0x00_8080),
    ("thistle", 0xd8_bfd8),
    ("tomato", 0xff_6347),
    ("turquoise", 0x40_e0d0),
    ("violet", 0xee_82ee),
    ("wheat", 0xf5_deb3),
    ("white", 0xff_ffff),
    ("whitesmoke", 0xf5_f5f5),
    ("yellow", 0xff_ff00),
    ("yellowgreen", 0x9a_cd32),
];

#[cfg(test)]
mod tests {
    use super::super::token::tokenize;
    use super::*;

    const UNITS: Units = Units {
        font_size: 12.0,
        root_font_size: 12.0,
        line_height: 14.0,
        viewport: (400.0, 600.0),
    };

    fn codes(text: &str) -> Option<[u8; 4]> {
        match parse_color(&tokenize(text), &UNITS)? {
            CssColor::Current => None,
            CssColor::Fixed(color) => {
                let [r, g, b] = color.rgb;
                Some([r, g, b, color.alpha].map(|v| (v * 255.0).round() as u8))
            }
        }
    }

    #[test]
    fn table_is_sorted() {
        assert!(NAMED.is_sorted());
    }

    #[test]
    fn notations_agree() {
        for text in [
            "red",
            "#f00",
            "#ff0000ff",
            "rgb(255, 0, 0)",
            "rgb(100% 0% 0% / 1)",
            "hsl(0 100% 50%)",
            "hsla(360deg, 100%, 50%, 1)",
            "hwb(0 0% 0%)",
            "color(srgb 1 0 0)",
            "lab(54.29 80.81 69.89)",
            "lch(54.29 106.84 40.86)",
            "oklab(0.628 0.2249 0.1258)",
            "oklch(0.628 0.2577 29.23)",
            "color(xyz 0.4124 0.2126 0.0193)",
        ] {
            let [r, g, b, a] = codes(text).unwrap_or_default();
            assert!(
                r >= 252 && g <= 8 && b <= 8 && a == 255,
                "{text}: {r} {g} {b} {a}"
            );
        }
        assert_eq!(codes("rgb(1 2 3 / 50%)"), Some([1, 2, 3, 128]));
        assert_eq!(codes("transparent"), Some([0; 4]));
        assert_eq!(codes("#12"), None);
        assert_eq!(codes("nocolor"), None);
    }

    #[test]
    fn colors_mix() {
        assert_eq!(
            codes("color-mix(in srgb, red, blue 25%)"),
            Some([191, 0, 64, 255])
        );
        assert_eq!(
            codes("color-mix(in srgb, red, transparent)"),
            Some([255, 0, 0, 128])
        );
    }
}
