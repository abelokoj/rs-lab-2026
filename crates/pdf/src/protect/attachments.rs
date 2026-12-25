//! Embedded file attachments, associated files (`/AF`), and PDF collections / portfolios
//! (ISO 32000-2, 7.11, 12.3.5, and 14.13).

use std::collections::BTreeMap;

use super::ProtectError;
use super::read;
use crate::syntax::{Dict, Edit, File, FileSpec, Name, ObjRef, Object, PdfDate, PdfString};

/// Relationship of an associated file to the PDF object it is attached to (`/AFRelationship`,
/// ISO 32000-2, table 43).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AfRelationship {
    /// Original source file from which the PDF content was created.
    Source,
    /// Structured data representation (e.g., spreadsheet, XML).
    Data,
    /// Alternative representation (e.g., Factur-X / `ZUGFeRD` invoice XML).
    Alternative,
    /// Supplemental material.
    Supplement,
    /// Encrypted payload wrapper.
    EncryptedPayload,
    /// Form data payload.
    FormData,
    /// Schema describing structured data.
    Schema,
    /// Unspecified relationship.
    Unspecified,
    /// Custom relationship name.
    Custom(String),
}

impl AfRelationship {
    /// Converts to the PDF `/AFRelationship` name.
    #[must_use]
    pub fn to_name(&self) -> Name {
        match self {
            Self::Source => Name::new("Source"),
            Self::Data => Name::new("Data"),
            Self::Alternative => Name::new("Alternative"),
            Self::Supplement => Name::new("Supplement"),
            Self::EncryptedPayload => Name::new("EncryptedPayload"),
            Self::FormData => Name::new("FormData"),
            Self::Schema => Name::new("Schema"),
            Self::Unspecified => Name::new("Unspecified"),
            Self::Custom(name) => Name::new(name),
        }
    }

    /// Parses from a PDF `/AFRelationship` name.
    #[must_use]
    pub fn from_name(name: &Name) -> Self {
        match name.as_bytes() {
            b"Source" => Self::Source,
            b"Data" => Self::Data,
            b"Alternative" => Self::Alternative,
            b"Supplement" => Self::Supplement,
            b"EncryptedPayload" => Self::EncryptedPayload,
            b"FormData" => Self::FormData,
            b"Schema" => Self::Schema,
            b"Unspecified" => Self::Unspecified,
            _ => Self::Custom(name.to_text().into_owned()),
        }
    }
}

/// Initial presentation mode of a PDF collection / portfolio (`/Collection /View`, ISO 32000-2,
/// table 156).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CollectionView {
    /// Details list view (`/D`).
    #[default]
    Details,
    /// Tile/icon view (`/T`).
    Tile,
    /// Collection UI initially hidden (`/H`).
    Hidden,
    /// Custom navigator view (`/C`).
    Custom,
}

impl CollectionView {
    const fn pdf_name(self) -> &'static str {
        match self {
            Self::Details => "D",
            Self::Tile => "T",
            Self::Hidden => "H",
            Self::Custom => "C",
        }
    }

    fn from_pdf(name: &str) -> Self {
        match name {
            "T" => Self::Tile,
            "H" => Self::Hidden,
            "C" => Self::Custom,
            _ => Self::Details,
        }
    }
}

/// Data type of a column in a collection schema (`/CollectionField /Subtype`, table 158).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CollectionFieldKind {
    /// Text string (`/S`).
    #[default]
    Text,
    /// Date (`/D`).
    Date,
    /// Number (`/N`).
    Number,
    /// Embedded file name (`/F`).
    FileName,
    /// File description (`/Desc`).
    Description,
    /// Modification date (`/ModDate`).
    ModDate,
    /// Creation date (`/CreationDate`).
    CreationDate,
    /// Uncompressed file size (`/Size`).
    Size,
}

impl CollectionFieldKind {
    const fn pdf_name(self) -> &'static str {
        match self {
            Self::Text => "S",
            Self::Date => "D",
            Self::Number => "N",
            Self::FileName => "F",
            Self::Description => "Desc",
            Self::ModDate => "ModDate",
            Self::CreationDate => "CreationDate",
            Self::Size => "Size",
        }
    }

    fn from_pdf(name: &str) -> Self {
        match name {
            "D" => Self::Date,
            "N" => Self::Number,
            "F" => Self::FileName,
            "Desc" => Self::Description,
            "ModDate" => Self::ModDate,
            "CreationDate" => Self::CreationDate,
            "Size" => Self::Size,
            _ => Self::Text,
        }
    }
}

/// One column definition in a collection schema (`/Collection /Schema`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CollectionField {
    /// Internal field key name.
    pub key: String,
    /// Display title shown in the portfolio header (`/N`).
    pub label: String,
    /// Column data type (`/Subtype`).
    pub kind: CollectionFieldKind,
    /// Display order (`/O`).
    pub order: Option<i64>,
    /// Whether the column is visible by default (`/V`, default `true`).
    pub visible: bool,
    /// Whether the user may edit values (`/E`, default `false`).
    pub editable: bool,
}

impl CollectionField {
    /// Creates a visible, read-only schema field.
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        label: impl Into<String>,
        kind: CollectionFieldKind,
    ) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind,
            order: None,
            visible: true,
            editable: false,
        }
    }
}

/// Sort specification for a collection (`/Collection /Sort`, table 159).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CollectionSort {
    /// Schema field keys to sort by, in priority order (`/S`).
    pub keys: Vec<String>,
    /// Sort direction per key (`true` = ascending, `false` = descending; `/A`).
    pub ascending: Vec<bool>,
}

impl CollectionSort {
    /// Creates a sort specification from field `keys` and per-key `ascending` directions.
    #[must_use]
    pub const fn new(keys: Vec<String>, ascending: Vec<bool>) -> Self {
        Self { keys, ascending }
    }
}

/// Collection / portfolio configuration (`/Catalog /Collection`, ISO 32000-2, 12.3.5).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Collection {
    /// Initial presentation mode (`/View`).
    pub view: CollectionView,
    /// Optional name of the initially displayed attachment in `/Names /EmbeddedFiles` (`/D`).
    pub initial_document: Option<String>,
    /// Schema columns shown for attached items (`/Schema`).
    pub schema: Vec<CollectionField>,
    /// Optional default sort order (`/Sort`).
    pub sort: Option<CollectionSort>,
}

/// Value stored in a collection item dictionary (`/CI`, ISO 32000-2, 12.3.5).
#[derive(Debug, Clone, PartialEq)]
pub enum CollectionValue {
    /// Text string.
    Text(String),
    /// Date value.
    Date(PdfDate),
    /// Numeric value.
    Number(f64),
}

/// Target object to associate a file with via `/AF`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssociatedTarget {
    /// Document catalog (`/Catalog /AF`).
    Catalog,
    /// Zero-based page dictionary (`/Page /AF`).
    Page(usize),
    /// Arbitrary indirect dictionary or stream object.
    Object(ObjRef),
}

/// Lists all files attached to the document's `/Names /EmbeddedFiles` tree.
#[must_use]
pub fn list_attachments(file: &File) -> Vec<(String, FileSpec)> {
    file.attachments()
}

/// Attaches `data` described by `spec` to the document, with optional collection item (`/CI`)
/// metadata for PDF portfolios, and returns the new [`File`].
#[must_use]
pub fn attach_file(
    file: &File,
    spec: &FileSpec,
    data: &[u8],
    collection_item: Option<&BTreeMap<String, CollectionValue>>,
) -> File {
    let mut edit = Edit::new(file);
    let spec_ref = edit.attach_file(spec, data);
    if let Some(ci) = collection_item
        && !ci.is_empty()
    {
        let mut ci_dict = Dict::new();
        ci_dict.set("Type", Object::name("CollectionItem"));
        for (key, value) in ci {
            let obj: Object = match value {
                CollectionValue::Text(s) => PdfString::from_text(s).into(),
                CollectionValue::Date(d) => d.to_pdf_string().into(),
                CollectionValue::Number(n) => Object::from(*n),
            };
            ci_dict.insert(Name::new(key), obj);
        }
        let _ = edit.update_dict(spec_ref, |dict| dict.set("CI", ci_dict));
    }
    edit.commit()
}

/// Removes the named attachment from `/Names /EmbeddedFiles` and returns `(File, removed)`.
#[must_use]
pub fn remove_attachment(file: &File, name: &str) -> (File, bool) {
    let mut edit = Edit::new(file);
    let removed = edit.remove_attachment(name);
    (edit.commit(), removed)
}

/// Lists all associated files (`/AF`) attached to `target`.
///
/// # Errors
///
/// Fails if `target` refers to a page index out of range.
pub fn associated_files(
    file: &File,
    target: AssociatedTarget,
) -> Result<Vec<FileSpec>, ProtectError> {
    let dict = target_dict(file, target)?;
    let items = read::array(file, &dict, "AF");
    Ok(items
        .iter()
        .filter_map(|item| FileSpec::read(file, item))
        .collect())
}

/// Embeds `data`, registers it in `/Names /EmbeddedFiles`, and associates it with `target`'s
/// `/AF` array using `relationship`.
///
/// # Errors
///
/// Fails if `target` refers to a page out of range or a non-dictionary indirect object.
pub fn add_associated_file(
    file: &File,
    target: AssociatedTarget,
    spec: &FileSpec,
    relationship: &AfRelationship,
    data: &[u8],
) -> Result<File, ProtectError> {
    let mut spec = spec.clone();
    spec.relationship = Some(relationship.to_name());

    let mut edit = Edit::new(file);
    let spec_ref = edit.attach_file(&spec, data);

    let add_to_af = |file: &File, dict: &mut Dict| {
        let mut af = read::array(file, dict, "AF");
        // Replace any prior /AF entry with the same filename.
        af.retain(|item| {
            FileSpec::read(file, item).is_none_or(|existing| existing.name != spec.name)
        });
        af.push(spec_ref.into());
        dict.set("AF", af);
    };

    match target {
        AssociatedTarget::Catalog => {
            let snap = edit.file().clone();
            edit.update_root(|root| add_to_af(&snap, root));
        }
        AssociatedTarget::Page(index) => {
            let snap = edit.file().clone();
            let page = snap.page(index)?;
            let page_id = page
                .id()
                .ok_or(ProtectError::Unsupported("inline page dictionary"))?;
            edit.update_dict(page_id, |dict| add_to_af(&snap, dict))?;
        }
        AssociatedTarget::Object(id) => {
            let snap = edit.file().clone();
            edit.update_dict(id, |dict| add_to_af(&snap, dict))?;
        }
    }

    Ok(edit.commit())
}

/// Removes an associated file named `filename` from `target`'s `/AF` array.
///
/// # Errors
///
/// Fails if `target` refers to a page out of range or a non-dictionary indirect object.
pub fn remove_associated_file(
    file: &File,
    target: AssociatedTarget,
    filename: &str,
) -> Result<(File, bool), ProtectError> {
    let mut edit = Edit::new(file);
    let mut removed = false;
    let strip = |snap: &File, dict: &mut Dict, flag: &mut bool| {
        let mut af = read::array(snap, dict, "AF");
        let before = af.len();
        af.retain(|item| {
            FileSpec::read(snap, item).is_none_or(|existing| existing.name != filename)
        });
        *flag = af.len() < before;
        if *flag {
            if af.is_empty() {
                dict.remove("AF");
            } else {
                dict.set("AF", af);
            }
        }
    };

    match target {
        AssociatedTarget::Catalog => {
            let snap = edit.file().clone();
            edit.update_root(|root| strip(&snap, root, &mut removed));
        }
        AssociatedTarget::Page(index) => {
            let snap = edit.file().clone();
            let page = snap.page(index)?;
            let page_id = page
                .id()
                .ok_or(ProtectError::Unsupported("inline page dictionary"))?;
            edit.update_dict(page_id, |dict| strip(&snap, dict, &mut removed))?;
        }
        AssociatedTarget::Object(id) => {
            let snap = edit.file().clone();
            edit.update_dict(id, |dict| strip(&snap, dict, &mut removed))?;
        }
    }
    Ok((edit.commit(), removed))
}

/// Reads the `/Catalog /Collection` portfolio dictionary, if present.
#[must_use]
pub fn read_collection(file: &File) -> Option<Collection> {
    let root = file.root();
    let col = file.get(&root, "Collection");
    let dict = col.as_dict()?;

    let view = read::name(file, dict, "View").map_or(CollectionView::Details, |name| {
        CollectionView::from_pdf(&name)
    });
    let initial_document = read::text(file, dict, "D");

    let mut schema = Vec::new();
    if let Object::Dict(schema_dict) = file.get(dict, "Schema") {
        for (key, value) in schema_dict.iter() {
            if *key == "Type" {
                continue;
            }
            let resolved = file.resolve(value);
            let Some(field_dict) = resolved.as_dict() else {
                continue;
            };
            let kind = read::name(file, field_dict, "Subtype")
                .map_or(CollectionFieldKind::Text, |n| {
                    CollectionFieldKind::from_pdf(&n)
                });
            let label =
                read::text(file, field_dict, "N").unwrap_or_else(|| key.to_text().into_owned());
            let order = read::int(file, field_dict, "O");
            let visible = file.get(field_dict, "V").as_bool().unwrap_or(true);
            let editable = file.get(field_dict, "E").as_bool().unwrap_or(false);
            schema.push(CollectionField {
                key: key.to_text().into_owned(),
                label,
                kind,
                order,
                visible,
                editable,
            });
        }
        schema.sort_by_key(|f| f.order.unwrap_or(i64::MAX));
    }

    let sort = match file.get(dict, "Sort") {
        Object::Dict(sort_dict) => {
            let keys = match file.get(&sort_dict, "S") {
                Object::Name(n) => vec![n.to_text().into_owned()],
                Object::Array(items) => items
                    .iter()
                    .filter_map(|i| file.resolve(i).as_name().map(|n| n.to_text().into_owned()))
                    .collect(),
                _ => Vec::new(),
            };
            let ascending = match file.get(&sort_dict, "A") {
                Object::Bool(b) => vec![b],
                Object::Array(items) => items
                    .iter()
                    .filter_map(|i| file.resolve(i).as_bool())
                    .collect(),
                _ => vec![true; keys.len()],
            };
            (!keys.is_empty()).then_some(CollectionSort { keys, ascending })
        }
        _ => None,
    };

    Some(Collection {
        view,
        initial_document,
        schema,
        sort,
    })
}

/// Configures `/Catalog /Collection` to present the document as a PDF portfolio.
#[must_use]
pub fn set_collection(file: &File, collection: &Collection) -> File {
    let mut edit = Edit::new(file);
    let mut dict = Dict::new();
    dict.set("Type", Object::name("Collection"));
    dict.set("View", Object::name(collection.view.pdf_name()));
    if let Some(initial) = &collection.initial_document {
        dict.set("D", PdfString::from_text(initial));
    }
    if !collection.schema.is_empty() {
        let mut schema = Dict::new();
        schema.set("Type", Object::name("CollectionSchema"));
        for (idx, field) in collection.schema.iter().enumerate() {
            let mut fdict = Dict::new();
            fdict.set("Type", Object::name("CollectionField"));
            fdict.set("Subtype", Object::name(field.kind.pdf_name()));
            fdict.set("N", PdfString::from_text(&field.label));
            fdict.set("O", field.order.unwrap_or(idx as i64));
            if !field.visible {
                fdict.set("V", false);
            }
            if field.editable {
                fdict.set("E", true);
            }
            schema.insert(Name::new(&field.key), fdict.into());
        }
        dict.set("Schema", schema);
    }
    if let Some(sort) = &collection.sort
        && !sort.keys.is_empty()
    {
        let mut sdict = Dict::new();
        sdict.set("Type", Object::name("CollectionSort"));
        if sort.keys.len() == 1 {
            sdict.set("S", Object::name(&sort.keys[0]));
        } else {
            let arr: Vec<Object> = sort.keys.iter().map(Object::name).collect();
            sdict.set("S", arr);
        }
        if !sort.ascending.is_empty() {
            if sort.ascending.len() == 1 {
                sdict.set("A", sort.ascending[0]);
            } else {
                let arr: Vec<Object> = sort.ascending.iter().map(|&b| Object::Bool(b)).collect();
                sdict.set("A", arr);
            }
        }
        dict.set("Sort", sdict);
    }
    let col_ref = edit.add(dict);
    edit.update_root(|root| {
        root.set("Collection", col_ref);
        root.set("PageMode", Object::name("UseAttachments"));
    });
    edit.commit()
}

/// Removes the `/Collection` portfolio configuration from the catalog.
#[must_use]
pub fn remove_collection(file: &File) -> File {
    let mut edit = Edit::new(file);
    edit.update_root(|root| {
        root.remove("Collection");
    });
    edit.commit()
}

fn target_dict(file: &File, target: AssociatedTarget) -> Result<Dict, ProtectError> {
    match target {
        AssociatedTarget::Catalog => Ok(file.root()),
        AssociatedTarget::Page(index) => Ok(file.page(index)?.dict().clone()),
        AssociatedTarget::Object(id) => file
            .object(id)
            .as_dict()
            .cloned()
            .ok_or_else(|| ProtectError::NotFound(format!("object {id}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::page_file;

    #[test]
    fn associated_files_and_collections_round_trip() {
        let file = page_file("", "", "");
        let mut spec = FileSpec::default();
        spec.name = "data.csv".into();
        spec.mime_type = Some("text/csv".into());
        spec.description = Some("Quarterly data".into());
        let with_af = add_associated_file(
            &file,
            AssociatedTarget::Page(0),
            &spec,
            &AfRelationship::Data,
            b"a,b\n1,2\n",
        )
        .expect("adds AF");
        let afs = associated_files(&with_af, AssociatedTarget::Page(0)).expect("lists AF");
        assert_eq!(afs.len(), 1);
        assert_eq!(afs[0].name, "data.csv");
        assert_eq!(
            afs[0].relationship.as_ref().map(AfRelationship::from_name),
            Some(AfRelationship::Data)
        );

        let col = Collection {
            view: CollectionView::Tile,
            initial_document: Some("data.csv".into()),
            schema: vec![
                CollectionField::new("FileName", "Name", CollectionFieldKind::FileName),
                CollectionField::new("Size", "Size", CollectionFieldKind::Size),
            ],
            sort: Some(CollectionSort {
                keys: vec!["FileName".into()],
                ascending: vec![true],
            }),
        };
        let portfolio = set_collection(&with_af, &col);
        let read_col = read_collection(&portfolio).expect("collection");
        assert_eq!(read_col.view, CollectionView::Tile);
        assert_eq!(read_col.initial_document.as_deref(), Some("data.csv"));
        assert_eq!(read_col.schema.len(), 2);
        assert!(read_col.sort.is_some());

        let (without_af, removed) =
            remove_associated_file(&portfolio, AssociatedTarget::Page(0), "data.csv")
                .expect("removes AF");
        assert!(removed);
        assert!(
            associated_files(&without_af, AssociatedTarget::Page(0))
                .expect("empty")
                .is_empty()
        );
    }
}
