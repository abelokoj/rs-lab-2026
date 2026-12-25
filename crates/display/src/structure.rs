//! Roles of tagged content.

/// Defines [`StructureRole`] with its PDF names.
macro_rules! structure_roles {
    ($($variant:ident = $name:literal,)+) => {
        /// A standard structure type of PDF 1.7 or 2.0.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum StructureRole {
            $(
                #[doc = concat!("`", $name, "` in PDF.")]
                $variant,
            )+
        }

        impl StructureRole {
            /// Every role, in the order of the standard.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// Returns the PDF name of this role.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }

            /// Finds a role by its PDF name.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

structure_roles! {
    Document = "Document",
    DocumentFragment = "DocumentFragment",
    Part = "Part",
    Art = "Art",
    Sect = "Sect",
    Div = "Div",
    BlockQuote = "BlockQuote",
    Caption = "Caption",
    Toc = "TOC",
    TocItem = "TOCI",
    Index = "Index",
    NonStruct = "NonStruct",
    Private = "Private",
    Aside = "Aside",
    Title = "Title",
    FeNote = "FENote",
    Sub = "Sub",
    Paragraph = "P",
    Heading = "H",
    H1 = "H1",
    H2 = "H2",
    H3 = "H3",
    H4 = "H4",
    H5 = "H5",
    H6 = "H6",
    List = "L",
    ListItem = "LI",
    Label = "Lbl",
    ListBody = "LBody",
    Table = "Table",
    TableRow = "TR",
    TableHeader = "TH",
    TableData = "TD",
    TableHead = "THead",
    TableBody = "TBody",
    TableFoot = "TFoot",
    Span = "Span",
    Quote = "Quote",
    Note = "Note",
    Reference = "Reference",
    BibEntry = "BibEntry",
    Code = "Code",
    Link = "Link",
    Annot = "Annot",
    Em = "Em",
    Strong = "Strong",
    Ruby = "Ruby",
    RubyBase = "RB",
    RubyText = "RT",
    RubyPunctuation = "RP",
    Warichu = "Warichu",
    WarichuText = "WT",
    WarichuPunctuation = "WP",
    Figure = "Figure",
    Formula = "Formula",
    Form = "Form",
    Artifact = "Artifact",
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for role in StructureRole::ALL {
            assert_eq!(StructureRole::from_name(role.name()), Some(*role));
        }
        assert_eq!(StructureRole::from_name("Chapter"), None);
    }
}
