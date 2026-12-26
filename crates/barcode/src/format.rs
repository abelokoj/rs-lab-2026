//! Barcode symbology identifiers and format name parsing.

use std::fmt;
use std::str::FromStr;

use crate::ParseFormatError;

/// Broad geometric family of a barcode symbology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BarcodeFamily {
    /// Single-row 1D bar/space sequence.
    Linear,
    /// Multi-row stacked 1D bar/space rows (`PDF417`, `MicroPDF417`, stacked `DataBar`).
    Stacked,
    /// Two-dimensional module matrix (`QR`, `DataMatrix`, `Aztec`, `MaxiCode`, etc.).
    Matrix,
}

/// Barcode symbology identifiers (14 active ISO/IEC formats and 6 recognized-but-gated formats).
///
/// The 14 active formats in [`Self::SUPPORTED`] are supported for both encoding and decoding.
/// The 6 niche formats (`DataBar`, `DataBarExpanded`, `DataBarLimited`, `MaxiCode`,
/// `MicroPdf417`, and `RmQrCode`) are gated behind [`crate::BarcodeError::Unsupported`].
/// `DX Film Edge` (`dxfilmedge`) is intentionally omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum BarcodeFormat {
    /// Codabar (`NW-7` / `USD-4`).
    Codabar,
    /// Code 39 (ISO/IEC 16388, standard, optional Mod-43 check, and Full ASCII).
    Code39,
    /// Code 93 (Mod-47 C and K check digits and Full ASCII).
    Code93,
    /// Code 128 (ISO/IEC 15417, Sets A/B/C and `GS1-128`).
    Code128,
    /// GS1 `DataBar` Omnidirectional and Stacked (ISO/IEC 24724; gated, returns `Unsupported`).
    DataBar,
    /// GS1 `DataBar` Expanded and Expanded Stacked (ISO/IEC 24724; gated, returns `Unsupported`).
    DataBarExpanded,
    /// GS1 `DataBar` Limited (ISO/IEC 24724; gated, returns `Unsupported`).
    DataBarLimited,
    /// EAN-8 (ISO/IEC 15420).
    Ean8,
    /// EAN-13 (ISO/IEC 15420), including 2-digit and 5-digit add-ons.
    Ean13,
    /// Interleaved 2 of 5 and `ITF-14` (ISO/IEC 16390).
    Itf,
    /// GS1 UPC-A (ISO/IEC 15420).
    UpcA,
    /// GS1 UPC-E zero-suppressed (ISO/IEC 15420).
    UpcE,
    /// Aztec Code compact and full-range (ISO/IEC 24778).
    Aztec,
    /// Data Matrix ECC 200 square and rectangular (ISO/IEC 16022).
    DataMatrix,
    /// `MaxiCode` hexagonal grid (ISO/IEC 16023; gated, returns `Unsupported`).
    MaxiCode,
    /// `PDF417` stacked symbology (ISO/IEC 15438).
    Pdf417,
    /// `MicroPDF417` compact stacked symbology (ISO/IEC 24728; gated, returns `Unsupported`).
    MicroPdf417,
    /// QR Code Versions 1-40 (ISO/IEC 18004).
    QrCode,
    /// Micro QR Code M1-M4 (ISO/IEC 18004).
    MicroQrCode,
    /// Rectangular Micro QR Code `rMQR` (ISO/IEC 23941; gated, returns `Unsupported`).
    RmQrCode,
}

impl BarcodeFormat {
    /// All 20 recognized barcode format identifiers in canonical order.
    pub const ALL: [Self; 20] = [
        Self::Codabar,
        Self::Code39,
        Self::Code93,
        Self::Code128,
        Self::DataBar,
        Self::DataBarExpanded,
        Self::DataBarLimited,
        Self::Ean8,
        Self::Ean13,
        Self::Itf,
        Self::UpcA,
        Self::UpcE,
        Self::Aztec,
        Self::DataMatrix,
        Self::MaxiCode,
        Self::Pdf417,
        Self::MicroPdf417,
        Self::QrCode,
        Self::MicroQrCode,
        Self::RmQrCode,
    ];

    /// The 14 active ISO/IEC-compliant barcode formats supported for encoding and decoding.
    pub const SUPPORTED: [Self; 14] = [
        Self::Codabar,
        Self::Code39,
        Self::Code93,
        Self::Code128,
        Self::Ean8,
        Self::Ean13,
        Self::Itf,
        Self::UpcA,
        Self::UpcE,
        Self::Aztec,
        Self::DataMatrix,
        Self::Pdf417,
        Self::QrCode,
        Self::MicroQrCode,
    ];

    /// Returns `true` if encoding and decoding are actively supported for this symbology,
    /// or `false` if this format is gated behind [`crate::BarcodeError::Unsupported`].
    #[must_use]
    pub const fn is_supported(self) -> bool {
        !matches!(
            self,
            Self::DataBar
                | Self::DataBarExpanded
                | Self::DataBarLimited
                | Self::MaxiCode
                | Self::MicroPdf417
                | Self::RmQrCode
        )
    }

    /// Parses a barcode format name, accepting all `mutool barcode` names and standard aliases.
    ///
    /// Matching is case-insensitive and ignores ASCII spaces, hyphens, and underscores.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized: String = name
            .chars()
            .filter(|ch| !matches!(ch, ' ' | '-' | '_' | '.'))
            .map(|ch| ch.to_ascii_lowercase())
            .collect();
        match normalized.as_str() {
            "codabar" | "nw7" | "usd4" | "ames" | "monarch" | "2of7" => Some(Self::Codabar),
            "code39" | "code3of9" | "3of9" | "usd3" | "alpha39" => Some(Self::Code39),
            "code93" | "uss93" => Some(Self::Code93),
            "code128" | "gs1128" | "ean128" | "ucc128" | "ucc" => Some(Self::Code128),
            "databar"
            | "gs1databar"
            | "databar14"
            | "databaromni"
            | "databaromnidirectional"
            | "databarstacked"
            | "databarstackedomni"
            | "rss14" => Some(Self::DataBar),
            "databarexpanded" | "gs1databarexpanded" | "databarexpandedstacked" | "rssexpanded" => {
                Some(Self::DataBarExpanded)
            }
            "databarlimited" | "gs1databarlimited" | "rsslimited" => Some(Self::DataBarLimited),
            "ean8" | "jan8" => Some(Self::Ean8),
            "ean13" | "jan13" | "ean" => Some(Self::Ean13),
            "itf" | "itf14" | "i2of5" | "interleaved2of5" | "2of5" => Some(Self::Itf),
            "upca" | "upc" => Some(Self::UpcA),
            "upce" => Some(Self::UpcE),
            "aztec" | "azteccode" => Some(Self::Aztec),
            "datamatrix" | "dm" | "dmtx" | "ecc200" => Some(Self::DataMatrix),
            "maxicode" | "upsmaxicode" => Some(Self::MaxiCode),
            "pdf417" => Some(Self::Pdf417),
            "micropdf417" | "micropdf" => Some(Self::MicroPdf417),
            "qrcode" | "qr" => Some(Self::QrCode),
            "microqrcode" | "microqr" | "mqr" => Some(Self::MicroQrCode),
            "rmqrcode" | "rmqr" | "rectangularmicroqr" | "rectangularmicroqrcode" => {
                Some(Self::RmQrCode)
            }
            _ => None,
        }
    }

    /// Returns the canonical `mutool barcode` lowercase format identifier.
    #[must_use]
    pub const fn mutool_name(self) -> &'static str {
        match self {
            Self::Codabar => "codabar",
            Self::Code39 => "code39",
            Self::Code93 => "code93",
            Self::Code128 => "code128",
            Self::DataBar => "databar",
            Self::DataBarExpanded => "databarexpanded",
            Self::DataBarLimited => "databarlimited",
            Self::Ean8 => "ean8",
            Self::Ean13 => "ean13",
            Self::Itf => "itf",
            Self::UpcA => "upca",
            Self::UpcE => "upce",
            Self::Aztec => "aztec",
            Self::DataMatrix => "datamatrix",
            Self::MaxiCode => "maxicode",
            Self::Pdf417 => "pdf417",
            Self::MicroPdf417 => "micropdf417",
            Self::QrCode => "qrcode",
            Self::MicroQrCode => "microqrcode",
            Self::RmQrCode => "rmqrcode",
        }
    }

    /// Returns the human-readable standard name of this symbology.
    #[must_use]
    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::Codabar => "Codabar",
            Self::Code39 => "Code 39",
            Self::Code93 => "Code 93",
            Self::Code128 => "Code 128",
            Self::DataBar => "GS1 DataBar",
            Self::DataBarExpanded => "GS1 DataBar Expanded",
            Self::DataBarLimited => "GS1 DataBar Limited",
            Self::Ean8 => "EAN-8",
            Self::Ean13 => "EAN-13",
            Self::Itf => "ITF",
            Self::UpcA => "UPC-A",
            Self::UpcE => "UPC-E",
            Self::Aztec => "Aztec Code",
            Self::DataMatrix => "Data Matrix",
            Self::MaxiCode => "MaxiCode",
            Self::Pdf417 => "PDF417",
            Self::MicroPdf417 => "MicroPDF417",
            Self::QrCode => "QR Code",
            Self::MicroQrCode => "Micro QR Code",
            Self::RmQrCode => "rMQR Code",
        }
    }

    /// Returns the geometric family of this symbology.
    #[must_use]
    pub const fn family(self) -> BarcodeFamily {
        match self {
            Self::Codabar
            | Self::Code39
            | Self::Code93
            | Self::Code128
            | Self::DataBar
            | Self::DataBarExpanded
            | Self::DataBarLimited
            | Self::Ean8
            | Self::Ean13
            | Self::Itf
            | Self::UpcA
            | Self::UpcE => BarcodeFamily::Linear,
            Self::Pdf417 | Self::MicroPdf417 => BarcodeFamily::Stacked,
            Self::Aztec
            | Self::DataMatrix
            | Self::MaxiCode
            | Self::QrCode
            | Self::MicroQrCode
            | Self::RmQrCode => BarcodeFamily::Matrix,
        }
    }

    /// Returns `true` for the 12 1D linear symbologies (including GS1 `DataBar` variants).
    #[must_use]
    pub const fn is_linear(self) -> bool {
        matches!(self.family(), BarcodeFamily::Linear)
    }

    /// Returns `true` for the 8 2D stacked and matrix symbologies.
    #[must_use]
    pub const fn is_two_dimensional(self) -> bool {
        !self.is_linear()
    }

    /// Returns the standard minimum quiet zone width in modules for this symbology.
    #[must_use]
    pub const fn default_quiet_zone(self) -> u32 {
        match self {
            Self::Codabar | Self::Code39 | Self::Code93 | Self::Code128 | Self::Itf => 10,
            Self::Ean8 | Self::Ean13 | Self::UpcA | Self::UpcE => 9,
            Self::DataBar | Self::DataBarExpanded | Self::DataBarLimited => 2,
            Self::QrCode => 4,
            Self::MicroQrCode | Self::RmQrCode => 2,
            Self::DataMatrix | Self::Aztec | Self::MaxiCode => 2,
            Self::Pdf417 => 2,
            Self::MicroPdf417 => 1,
        }
    }
}

impl fmt::Display for BarcodeFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.mutool_name())
    }
}

impl FromStr for BarcodeFormat {
    type Err = ParseFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_name(s).ok_or_else(|| ParseFormatError::new(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_formats_round_trip_names() {
        assert_eq!(BarcodeFormat::ALL.len(), 20);
        for format in BarcodeFormat::ALL {
            let name = format.mutool_name();
            assert_eq!(
                BarcodeFormat::from_name(name),
                Some(format),
                "mutool name {name}"
            );
            assert_eq!(
                BarcodeFormat::from_name(format.canonical_name()),
                Some(format),
                "canonical name {}",
                format.canonical_name()
            );
            assert_eq!(
                name.parse::<BarcodeFormat>().ok(),
                Some(format),
                "FromStr {name}"
            );
        }
        assert_eq!(
            BarcodeFormat::from_name("GS1-128"),
            Some(BarcodeFormat::Code128)
        );
        assert_eq!(BarcodeFormat::from_name("ITF-14"), Some(BarcodeFormat::Itf));
        assert_eq!(
            BarcodeFormat::from_name("rMQR"),
            Some(BarcodeFormat::RmQrCode)
        );
        assert_eq!(BarcodeFormat::from_name("dxfilmedge"), None);
        assert_eq!(BarcodeFormat::from_name("unknown-sym"), None);
        assert_eq!(BarcodeFormat::SUPPORTED.len(), 14);
        assert_eq!(
            BarcodeFormat::ALL
                .into_iter()
                .filter(|f| f.is_supported())
                .count(),
            14
        );
    }
}
