//! What the license bits of a font allow.

use read_fonts::TableProvider;

use crate::Font;
use crate::font::Face;

/// How a document may use an embedded copy of a font (`fsType` in the OS/2 table).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EmbeddingLicense {
    /// The font may be embedded and installed by the reader; also the value if nothing is stated.
    #[default]
    Installable,
    /// The document may be edited with the embedded font.
    Editable,
    /// The document may be viewed and printed only.
    PreviewAndPrint,
    /// The font must not be embedded without permission from its owner.
    Restricted,
}

/// The embedding rights a font states.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct EmbeddingRights {
    /// How an embedded copy may be used.
    pub license: EmbeddingLicense,
    /// The whole font has to be embedded, not a subset.
    pub no_subsetting: bool,
    /// Only bitmaps of the font may be embedded, not its outlines.
    pub bitmaps_only: bool,
}

impl EmbeddingRights {
    const fn from_fs_type(flags: u16) -> Self {
        // If a font sets several of these bits, the least restrictive one applies.
        let license = if flags & 0x0008 != 0 {
            EmbeddingLicense::Editable
        } else if flags & 0x0004 != 0 {
            EmbeddingLicense::PreviewAndPrint
        } else if flags & 0x0002 != 0 {
            EmbeddingLicense::Restricted
        } else {
            EmbeddingLicense::Installable
        };
        Self {
            license,
            no_subsetting: flags & 0x0100 != 0,
            bitmaps_only: flags & 0x0200 != 0,
        }
    }

    /// Returns whether the outlines may go into a document at all.
    #[must_use]
    pub fn allows_outlines(self) -> bool {
        self.license != EmbeddingLicense::Restricted && !self.bitmaps_only
    }
}

impl Font {
    /// Returns the embedding rights the font states.
    ///
    /// Type 1 and bare CFF fonts state none here and count as installable.
    #[must_use]
    pub fn embedding_rights(&self) -> EmbeddingRights {
        let Face::Model(face) = self.face() else {
            return EmbeddingRights::default();
        };
        let flags = face.font.tables().os2().map_or(0, |os2| os2.fs_type());
        EmbeddingRights::from_fs_type(flags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn least_restrictive_license_bit_wins() {
        let license = |flags| EmbeddingRights::from_fs_type(flags).license;
        assert_eq!(license(0), EmbeddingLicense::Installable);
        assert_eq!(license(2), EmbeddingLicense::Restricted);
        assert_eq!(license(2 | 4), EmbeddingLicense::PreviewAndPrint);
        assert_eq!(license(4 | 8), EmbeddingLicense::Editable);
    }

    #[test]
    fn extra_flags_limit_outlines() {
        let rights = EmbeddingRights::from_fs_type(0x0300);
        assert!(rights.no_subsetting && rights.bitmaps_only && !rights.allows_outlines());
        assert!(!EmbeddingRights::from_fs_type(2).allows_outlines());
        assert!(EmbeddingRights::from_fs_type(8).allows_outlines());
    }
}
