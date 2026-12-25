//! `@page` rules: page sizes, margins, and the boxes in the margins.

use std::sync::Arc;

use super::media::MediaContext;
use super::sheet::{Condition, Declaration, NestedRule, parse_declarations};
use super::token::{Token, split_commas, split_spaces};
use super::values::{Units, positive_points};

/// The boxes around the content of a page, clockwise from the top left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MarginBox {
    TopLeftCorner,
    TopLeft,
    TopCenter,
    TopRight,
    TopRightCorner,
    RightTop,
    RightMiddle,
    RightBottom,
    BottomRightCorner,
    BottomRight,
    BottomCenter,
    BottomLeft,
    BottomLeftCorner,
    LeftBottom,
    LeftMiddle,
    LeftTop,
}

impl MarginBox {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "top-left-corner" => Self::TopLeftCorner,
            "top-left" => Self::TopLeft,
            "top-center" => Self::TopCenter,
            "top-right" => Self::TopRight,
            "top-right-corner" => Self::TopRightCorner,
            "right-top" => Self::RightTop,
            "right-middle" => Self::RightMiddle,
            "right-bottom" => Self::RightBottom,
            "bottom-right-corner" => Self::BottomRightCorner,
            "bottom-right" => Self::BottomRight,
            "bottom-center" => Self::BottomCenter,
            "bottom-left" => Self::BottomLeft,
            "bottom-left-corner" => Self::BottomLeftCorner,
            "left-bottom" => Self::LeftBottom,
            "left-middle" => Self::LeftMiddle,
            "left-top" => Self::LeftTop,
            _ => return None,
        })
    }

    /// Returns how text is aligned in the box unless a style sheet says otherwise, as
    /// `text-align` and `vertical-align`.
    pub(crate) const fn alignment(self) -> (&'static str, &'static str) {
        match self {
            Self::TopLeftCorner | Self::BottomLeftCorner => ("right", "middle"),
            Self::TopRightCorner | Self::BottomRightCorner => ("left", "middle"),
            Self::TopLeft | Self::BottomLeft => ("left", "middle"),
            Self::TopCenter | Self::BottomCenter => ("center", "middle"),
            Self::TopRight | Self::BottomRight => ("right", "middle"),
            Self::RightTop | Self::LeftTop => ("center", "top"),
            Self::RightMiddle | Self::LeftMiddle => ("center", "middle"),
            Self::RightBottom | Self::LeftBottom => ("center", "bottom"),
        }
    }
}

/// Which page the rules are looked up for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PageQuery<'n> {
    /// Name of the page, or empty.
    pub(crate) name: &'n str,
    pub(crate) is_first: bool,
    pub(crate) is_left: bool,
    pub(crate) is_blank: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PagePseudo {
    First,
    Left,
    Right,
    Blank,
}

/// One selector of an `@page` rule with its declarations.
#[derive(Debug)]
pub(crate) struct PageRule {
    name: Option<Box<str>>,
    pseudos: Vec<PagePseudo>,
    pub(crate) declarations: Arc<[Declaration]>,
    pub(crate) boxes: Vec<(MarginBox, Arc<[Declaration]>)>,
    pub(crate) condition: Option<Arc<Condition>>,
}

impl PageRule {
    pub(crate) fn parse(
        prelude: &[Token],
        declarations: Vec<Declaration>,
        nested: &[NestedRule<'_>],
    ) -> Option<Vec<Self>> {
        let declarations: Arc<[Declaration]> = declarations.into();
        let boxes: Vec<(MarginBox, Arc<[Declaration]>)> = nested
            .iter()
            .filter_map(|(name, block)| {
                let declarations = parse_declarations(block).0;
                Some((MarginBox::from_name(name)?, declarations.into()))
            })
            .collect();
        split_commas(prelude)
            .into_iter()
            .map(|selector| {
                let (name, mut rest) = match selector {
                    [Token::Ident(name), rest @ ..] => (Some(name.clone()), rest),
                    rest => (None, rest),
                };
                let mut pseudos = Vec::new();
                while let [Token::Colon, Token::Ident(pseudo), after @ ..] = rest {
                    pseudos.push(match pseudo.to_ascii_lowercase().as_str() {
                        "first" => PagePseudo::First,
                        "left" => PagePseudo::Left,
                        "right" => PagePseudo::Right,
                        "blank" => PagePseudo::Blank,
                        _ => return None,
                    });
                    rest = after;
                }
                rest.is_empty().then(|| Self {
                    name,
                    pseudos,
                    declarations: Arc::clone(&declarations),
                    boxes: boxes.clone(),
                    condition: None,
                })
            })
            .collect()
    }

    pub(crate) fn matches(&self, query: &PageQuery<'_>, context: &MediaContext) -> bool {
        self.name.as_deref().is_none_or(|name| name == query.name)
            && self.pseudos.iter().all(|pseudo| match pseudo {
                PagePseudo::First => query.is_first,
                PagePseudo::Left => query.is_left,
                PagePseudo::Right => !query.is_left,
                PagePseudo::Blank => query.is_blank,
            })
            && self
                .condition
                .as_ref()
                .is_none_or(|condition| condition.holds(context))
    }

    /// Returns how strongly the selector counts: names, then `:first` and `:blank`, then sides.
    pub(crate) fn specificity(&self) -> u32 {
        let pseudos: u32 = self
            .pseudos
            .iter()
            .map(|pseudo| match pseudo {
                PagePseudo::First | PagePseudo::Blank => 1 << 10,
                PagePseudo::Left | PagePseudo::Right => 1,
            })
            .sum();
        pseudos + if self.name.is_some() { 1 << 20 } else { 0 }
    }
}

/// The `size` property of a page, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PageSize {
    Fixed(f32, f32),
    /// The size of the reader, turned to this orientation.
    Portrait,
    Landscape,
}

pub(crate) fn parse_size(tokens: &[Token], units: &Units) -> Option<PageSize> {
    let mut size = None;
    let mut landscape = None;
    let mut lengths = Vec::new();
    for part in split_spaces(tokens) {
        if let Some(points) = positive_points(part, units) {
            lengths.push(points);
            continue;
        }
        let [Token::Ident(word)] = part else {
            return None;
        };
        const MM: f32 = 72.0 / 25.4;
        match word.to_ascii_lowercase().as_str() {
            "portrait" => landscape = Some(false),
            "landscape" => landscape = Some(true),
            "a3" => size = Some((297.0 * MM, 420.0 * MM)),
            "a4" => size = Some((210.0 * MM, 297.0 * MM)),
            "a5" => size = Some((148.0 * MM, 210.0 * MM)),
            "b4" => size = Some((250.0 * MM, 353.0 * MM)),
            "b5" => size = Some((176.0 * MM, 250.0 * MM)),
            "jis-b4" => size = Some((257.0 * MM, 364.0 * MM)),
            "jis-b5" => size = Some((182.0 * MM, 257.0 * MM)),
            "letter" => size = Some((612.0, 792.0)),
            "legal" => size = Some((612.0, 1008.0)),
            "ledger" => size = Some((792.0, 1224.0)),
            _ => return None,
        }
    }
    match (lengths.as_slice(), size, landscape) {
        ([side], None, None) => Some(PageSize::Fixed(*side, *side)),
        ([width, height], None, None) => Some(PageSize::Fixed(*width, *height)),
        ([], Some((width, height)), Some(true)) => Some(PageSize::Fixed(height, width)),
        ([], Some((width, height)), _) => Some(PageSize::Fixed(width, height)),
        ([], None, Some(true)) => Some(PageSize::Landscape),
        ([], None, Some(false)) => Some(PageSize::Portrait),
        _ => None,
    }
}

/// Everything that `@page` rules say about one page.
#[derive(Debug, Clone)]
pub(crate) struct PageStyle {
    /// Margins, borders, padding, and background of the page.
    pub(crate) style: Arc<super::style::Style>,
    pub(crate) size: Option<PageSize>,
    pub(crate) boxes: Vec<(MarginBox, Arc<super::style::Style>)>,
}
