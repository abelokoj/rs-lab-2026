//! Synchronized editing of PDF document metadata: the trailer `/Info` dictionary, XMP
//! `/Metadata` stream (ISO 16684-1; ISO 32000-2, 14.3), and catalog `/Lang`.

use std::collections::BTreeMap;

use rupdf_core::xml::{Document as XmlDocument, Node as XmlNode, escape_text};

use super::read;
use crate::syntax::{Dict, Edit, File, Name, Object, PdfDate, PdfString, Stream};

/// Trapping status of a PDF document (`/Info /Trapped` and `pdf:Trapped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trapped {
    /// Trapping has been applied.
    True,
    /// Trapping has not been applied.
    False,
    /// Trapping status is unknown.
    Unknown,
}

impl Trapped {
    const fn pdf_name(self) -> &'static str {
        match self {
            Self::True => "True",
            Self::False => "False",
            Self::Unknown => "Unknown",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "True" | "true" => Some(Self::True),
            "False" | "false" => Some(Self::False),
            "Unknown" | "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Core and custom document metadata kept synchronized across `/Info`, XMP, and `/Lang`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DocumentMetadata {
    /// Document title (`/Info /Title`, `dc:title`).
    pub title: Option<String>,
    /// Document author (`/Info /Author`, `dc:creator`).
    pub author: Option<String>,
    /// Document subject or description (`/Info /Subject`, `dc:description`).
    pub subject: Option<String>,
    /// Keywords (`/Info /Keywords`, `pdf:Keywords`).
    pub keywords: Option<String>,
    /// Application that created the original document (`/Info /Creator`, `xmp:CreatorTool`).
    pub creator: Option<String>,
    /// Application that produced the PDF (`/Info /Producer`, `pdf:Producer`).
    pub producer: Option<String>,
    /// Creation timestamp (`/Info /CreationDate`, `xmp:CreateDate`).
    pub creation_date: Option<PdfDate>,
    /// Last modification timestamp (`/Info /ModDate`, `xmp:ModifyDate`).
    pub modification_date: Option<PdfDate>,
    /// Trapping flag (`/Info /Trapped`, `pdf:Trapped`).
    pub trapped: Option<Trapped>,
    /// Primary document language tag (`/Catalog /Lang`, BCP 47).
    pub language: Option<String>,
    /// Additional custom key-value properties stored in `/Info` and `pdfx:` XMP namespace.
    pub custom: BTreeMap<String, String>,
}

/// Standard `/Info` keys handled by structured fields of [`DocumentMetadata`].
const STANDARD_INFO_KEYS: [&str; 9] = [
    "Title",
    "Author",
    "Subject",
    "Keywords",
    "Creator",
    "Producer",
    "CreationDate",
    "ModDate",
    "Trapped",
];

/// Reads document metadata from `/Info`, XMP `/Metadata`, and catalog `/Lang`, merging them.
#[must_use]
pub fn read_metadata(file: &File) -> DocumentMetadata {
    let mut meta = DocumentMetadata::default();

    // 1. Read /Info dictionary.
    if let Object::Dict(info) = file.get(file.trailer(), "Info") {
        let non_empty =
            |key: &str| read::text(file, &info, key).filter(|text| !text.trim().is_empty());
        meta.title = non_empty("Title");
        meta.author = non_empty("Author");
        meta.subject = non_empty("Subject");
        meta.keywords = non_empty("Keywords");
        meta.creator = non_empty("Creator");
        meta.producer = non_empty("Producer");
        meta.creation_date = non_empty("CreationDate").and_then(|s| PdfDate::parse(&s));
        meta.modification_date = non_empty("ModDate").and_then(|s| PdfDate::parse(&s));
        meta.trapped = read::name(file, &info, "Trapped")
            .or_else(|| non_empty("Trapped"))
            .and_then(|s| Trapped::parse(&s));

        for (key, value) in info.iter() {
            let key_str = key.to_text();
            if STANDARD_INFO_KEYS.iter().any(|std_key| *std_key == key_str) {
                continue;
            }
            if let Some(text) = file.resolve(value).as_string().map(PdfString::to_text) {
                meta.custom.insert(key_str.into_owned(), text);
            }
        }
    }

    // 2. Fill missing fields from XMP /Metadata.
    if let Object::Stream(xmp) = file.get(&file.root(), "Metadata") {
        let bytes = file.stream_bytes(&xmp).data;
        let doc = XmlDocument::parse_lenient(&bytes);
        if let Some(root) = doc.root() {
            if meta.title.is_none() {
                meta.title = xmp_text(root, "dc:title");
            }
            if meta.author.is_none() {
                meta.author = xmp_creator(root);
            }
            if meta.subject.is_none() {
                meta.subject = xmp_text(root, "dc:description");
            }
            if meta.keywords.is_none() {
                meta.keywords = xmp_text(root, "pdf:Keywords");
            }
            if meta.creator.is_none() {
                meta.creator = xmp_text(root, "xmp:CreatorTool");
            }
            if meta.producer.is_none() {
                meta.producer = xmp_text(root, "pdf:Producer");
            }
            if meta.creation_date.is_none() {
                meta.creation_date =
                    xmp_text(root, "xmp:CreateDate").and_then(|s| parse_xmp_date(&s));
            }
            if meta.modification_date.is_none() {
                meta.modification_date =
                    xmp_text(root, "xmp:ModifyDate").and_then(|s| parse_xmp_date(&s));
            }
            if meta.trapped.is_none() {
                meta.trapped = xmp_text(root, "pdf:Trapped").and_then(|s| Trapped::parse(&s));
            }
            for desc in root
                .descendants()
                .filter(|n| n.is_element() && n.local_name() == "Description")
            {
                for attr in desc.attributes() {
                    if let Some(local) = attr.name().strip_prefix("pdfx:")
                        && !local.is_empty()
                    {
                        meta.custom
                            .entry(local.to_owned())
                            .or_insert_with(|| attr.value().to_owned());
                    }
                }
                for child in desc.elements() {
                    if let Some(local) = child.name().strip_prefix("pdfx:")
                        && !local.is_empty()
                    {
                        let val = child.text().trim().to_owned();
                        if !val.is_empty() {
                            meta.custom.entry(local.to_owned()).or_insert(val);
                        }
                    }
                }
            }
        }
    }

    // 3. Language from /Catalog /Lang.
    meta.language = read::text(file, &file.root(), "Lang").filter(|s| !s.trim().is_empty());

    meta
}

/// Replaces `/Info`, XMP `/Metadata`, and `/Lang` together so they remain synchronized.
///
/// Any extra non-core `<rdf:Description>` blocks (such as PDF/A or Factur-X/`ZUGFeRD` schemas)
/// already present in the existing XMP stream are preserved.
#[must_use]
pub fn set_metadata(file: &File, metadata: &DocumentMetadata) -> File {
    let preserved = extract_preserved_xmp_descriptions(file);
    let mut edit = Edit::new(file);
    apply_metadata(&mut edit, metadata, &preserved);
    edit.commit()
}

/// Reads metadata, applies `change`, and writes synchronized `/Info` and XMP back into a new
/// [`File`].
#[must_use]
pub fn update_metadata(file: &File, change: impl FnOnce(&mut DocumentMetadata)) -> File {
    let mut meta = read_metadata(file);
    change(&mut meta);
    set_metadata(file, &meta)
}

/// Strips `/Info`, catalog `/Metadata`, and `/PieceInfo` from the document and its pages.
#[must_use]
pub fn strip_metadata(file: &File) -> File {
    let mut edit = Edit::new(file);
    edit.set_trailer_entry("Info", None);
    edit.update_root(|root| {
        root.remove("Metadata");
        root.remove("PieceInfo");
    });
    for index in 0..file.page_count() {
        if let Ok(page) = file.page(index)
            && let Some(page_id) = page.id()
        {
            let _ = edit.update_dict(page_id, |dict| {
                dict.remove("Metadata");
                dict.remove("PieceInfo");
            });
        }
    }
    edit.commit()
}

/// Writes `metadata` plus any extra `<rdf:Description>` XML snippets into `edit`.
pub(super) fn apply_metadata(
    edit: &mut Edit,
    metadata: &DocumentMetadata,
    extra_descriptions: &[String],
) {
    // 1. /Info dictionary.
    let mut info = Dict::new();
    if let Some(title) = &metadata.title {
        info.set("Title", PdfString::from_text(title));
    }
    if let Some(author) = &metadata.author {
        info.set("Author", PdfString::from_text(author));
    }
    if let Some(subject) = &metadata.subject {
        info.set("Subject", PdfString::from_text(subject));
    }
    if let Some(keywords) = &metadata.keywords {
        info.set("Keywords", PdfString::from_text(keywords));
    }
    if let Some(creator) = &metadata.creator {
        info.set("Creator", PdfString::from_text(creator));
    }
    if let Some(producer) = &metadata.producer {
        info.set("Producer", PdfString::from_text(producer));
    }
    if let Some(date) = &metadata.creation_date {
        info.set("CreationDate", date.to_pdf_string());
    }
    if let Some(date) = &metadata.modification_date {
        info.set("ModDate", date.to_pdf_string());
    }
    if let Some(trapped) = metadata.trapped {
        info.set("Trapped", Object::name(trapped.pdf_name()));
    }
    for (key, value) in &metadata.custom {
        if !STANDARD_INFO_KEYS.iter().any(|std_key| *std_key == key) {
            info.insert(Name::new(key), PdfString::from_text(value).into());
        }
    }
    if info.is_empty() {
        edit.set_trailer_entry("Info", None);
    } else {
        let info_ref = edit.add(info);
        edit.set_trailer_entry("Info", Some(info_ref.into()));
    }

    // 2. XMP /Metadata stream (always uncompressed UTF-8 per ISO 32000-2, 14.3.2).
    let packet = build_xmp_packet(metadata, extra_descriptions);
    let mut xmp_dict = Dict::new();
    xmp_dict.set("Type", Object::name("Metadata"));
    xmp_dict.set("Subtype", Object::name("XML"));
    let xmp_ref = edit.add(Stream::new(xmp_dict, packet.into_bytes()));
    edit.update_root(|root| {
        root.set("Metadata", xmp_ref);
        match &metadata.language {
            Some(lang) if !lang.trim().is_empty() => {
                root.set("Lang", PdfString::from_text(lang));
            }
            _ => {
                root.remove("Lang");
            }
        }
    });
}

/// Preserves extension `<rdf:Description>` elements (e.g. PDF/A, PDF/UA, Factur-X/`ZUGFeRD`) from
/// an existing XMP packet while stripping core Dublin Core / XMP / PDF / PDFX properties and
/// attributes so [`build_xmp_packet`] never emits duplicate XMP tags.
pub(super) fn extract_preserved_xmp_descriptions(file: &File) -> Vec<String> {
    use rupdf_core::xml::escape_attribute;

    let Object::Stream(xmp) = file.get(&file.root(), "Metadata") else {
        return Vec::new();
    };
    let bytes = file.stream_bytes(&xmp).data;
    let doc = XmlDocument::parse_lenient(&bytes);
    let Some(root) = doc.root() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for desc in root
        .descendants()
        .filter(|n| n.is_element() && n.local_name() == "Description")
    {
        let mut kept_children = Vec::new();
        for child in desc.elements() {
            if !is_stripped_core_xmp_prop(child.name(), child.local_name(), child.namespace()) {
                kept_children.push(child.to_xml());
            }
        }

        let mut kept_regular_attrs: Vec<(&str, &str)> = Vec::new();
        let mut xmlns_attrs: Vec<(&str, &str)> = Vec::new();
        let mut about_val = "";
        for attr in desc.attributes() {
            let name = attr.name();
            if name == "rdf:about" || attr.local_name() == "about" {
                about_val = attr.value();
                continue;
            }
            if name == "xmlns:rdf" {
                continue;
            }
            if name.starts_with("xmlns:") {
                xmlns_attrs.push((name, attr.value()));
                continue;
            }
            if !is_stripped_core_xmp_prop(name, attr.local_name(), attr.namespace()) {
                kept_regular_attrs.push((name, attr.value()));
            }
        }

        if kept_regular_attrs.is_empty() && kept_children.is_empty() {
            continue;
        }

        let mut block = format!(
            "<rdf:Description rdf:about=\"{}\"",
            escape_attribute(about_val)
        );
        for (xmlns_name, xmlns_uri) in xmlns_attrs {
            let prefix = xmlns_name.trim_start_matches("xmlns:");
            let is_core_ns = matches!(
                xmlns_uri,
                "http://purl.org/dc/elements/1.1/"
                    | "http://ns.adobe.com/xap/1.0/"
                    | "http://ns.adobe.com/pdf/1.3/"
                    | "http://ns.adobe.com/pdfx/1.3/"
            );
            let prefix_colon = format!("{prefix}:");
            let used = kept_regular_attrs
                .iter()
                .any(|(n, _)| n.starts_with(&prefix_colon))
                || kept_children.iter().any(|xml| xml.contains(&prefix_colon));
            if !is_core_ns || used {
                block.push_str(&format!(
                    " {xmlns_name}=\"{}\"",
                    escape_attribute(xmlns_uri)
                ));
            }
        }
        for (attr_name, attr_val) in kept_regular_attrs {
            block.push_str(&format!(" {attr_name}=\"{}\"", escape_attribute(attr_val)));
        }

        if kept_children.is_empty() {
            block.push_str("/>");
        } else {
            block.push_str(">\n");
            for child_xml in kept_children {
                block.push_str("  ");
                block.push_str(&child_xml);
                if !child_xml.ends_with('\n') {
                    block.push('\n');
                }
            }
            block.push_str("</rdf:Description>");
        }
        out.push(block);
    }
    out
}

fn is_stripped_core_xmp_prop(qname: &str, local: &str, ns: Option<&str>) -> bool {
    if qname.starts_with("pdfx:") || ns == Some("http://ns.adobe.com/pdfx/1.3/") {
        return true;
    }
    let is_dc = qname.starts_with("dc:") || ns == Some("http://purl.org/dc/elements/1.1/");
    if is_dc
        && matches!(
            local,
            "title" | "creator" | "description" | "subject" | "format"
        )
    {
        return true;
    }
    let is_pdf = qname.starts_with("pdf:") || ns == Some("http://ns.adobe.com/pdf/1.3/");
    if is_pdf && matches!(local, "Keywords" | "Producer" | "Trapped") {
        return true;
    }
    let is_xmp = qname.starts_with("xmp:") || ns == Some("http://ns.adobe.com/xap/1.0/");
    if is_xmp
        && matches!(
            local,
            "CreatorTool" | "CreateDate" | "ModifyDate" | "MetadataDate"
        )
    {
        return true;
    }
    false
}

fn build_xmp_packet(metadata: &DocumentMetadata, extra_descriptions: &[String]) -> String {
    let mut xml = String::new();
    xml.push_str("<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n");
    xml.push_str(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
         <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n",
    );

    // Core Dublin Core / XMP / PDF description.
    xml.push_str(
        "<rdf:Description rdf:about=\"\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" \
         xmlns:pdf=\"http://ns.adobe.com/pdf/1.3/\">\n",
    );
    xml.push_str("  <dc:format>application/pdf</dc:format>\n");
    if let Some(title) = &metadata.title {
        xml.push_str(&format!(
            "  <dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:title>\n",
            escape_text(title)
        ));
    }
    if let Some(author) = &metadata.author {
        xml.push_str("  <dc:creator><rdf:Seq>");
        for part in author.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            xml.push_str(&format!("<rdf:li>{}</rdf:li>", escape_text(part)));
        }
        xml.push_str("</rdf:Seq></dc:creator>\n");
    }
    if let Some(subject) = &metadata.subject {
        xml.push_str(&format!(
            "  <dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:description>\n",
            escape_text(subject)
        ));
    }
    if let Some(keywords) = &metadata.keywords {
        xml.push_str(&format!(
            "  <pdf:Keywords>{}</pdf:Keywords>\n",
            escape_text(keywords)
        ));
    }
    if let Some(creator) = &metadata.creator {
        xml.push_str(&format!(
            "  <xmp:CreatorTool>{}</xmp:CreatorTool>\n",
            escape_text(creator)
        ));
    }
    if let Some(producer) = &metadata.producer {
        xml.push_str(&format!(
            "  <pdf:Producer>{}</pdf:Producer>\n",
            escape_text(producer)
        ));
    }
    if let Some(date) = metadata.creation_date {
        xml.push_str(&format!(
            "  <xmp:CreateDate>{}</xmp:CreateDate>\n",
            format_xmp_date(date)
        ));
    }
    if let Some(date) = metadata.modification_date {
        xml.push_str(&format!(
            "  <xmp:ModifyDate>{}</xmp:ModifyDate>\n",
            format_xmp_date(date)
        ));
    }
    if let Some(trapped) = metadata.trapped {
        xml.push_str(&format!(
            "  <pdf:Trapped>{}</pdf:Trapped>\n",
            trapped.pdf_name()
        ));
    }
    xml.push_str("</rdf:Description>\n");

    if !metadata.custom.is_empty() {
        xml.push_str(
            "<rdf:Description rdf:about=\"\" xmlns:pdfx=\"http://ns.adobe.com/pdfx/1.3/\">\n",
        );
        for (key, value) in &metadata.custom {
            let safe_name = sanitize_xml_name(key);
            xml.push_str(&format!(
                "  <pdfx:{safe_name}>{}</pdfx:{safe_name}>\n",
                escape_text(value)
            ));
        }
        xml.push_str("</rdf:Description>\n");
    }

    for extra in extra_descriptions {
        xml.push_str(extra);
        if !extra.ends_with('\n') {
            xml.push('\n');
        }
    }

    xml.push_str("</rdf:RDF>\n</x:xmpmeta>\n");
    xml.push_str("<?xpacket end=\"w\"?>");
    xml
}

fn sanitize_xml_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (idx, ch) in name.chars().enumerate() {
        let valid = if idx == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')
        };
        if valid {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("Custom");
    }
    out
}

fn xmp_text(root: XmlNode<'_>, name: &str) -> Option<String> {
    if let Some(node) = root.find(name) {
        let text = node
            .find_all("li")
            .next()
            .map_or_else(|| node.text(), |li| li.text());
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    root.descendants()
        .filter(|n| n.is_element() && n.local_name() == "Description")
        .find_map(|n| n.attr(name))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn xmp_creator(root: XmlNode<'_>) -> Option<String> {
    let node = root.find("dc:creator")?;
    let items: Vec<String> = node
        .find_all("li")
        .map(|li| li.text().trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if !items.is_empty() {
        return Some(items.join(", "));
    }
    let text = node.text();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(super) fn parse_xmp_date(text: &str) -> Option<PdfDate> {
    let text = text.trim();
    let (date, time) = text.split_once('T').unwrap_or((text, ""));
    let zone_pos = time.find(['Z', '+', '-']).unwrap_or(time.len());
    let (time_part, zone) = time.split_at(zone_pos);
    let time_part = time_part.split('.').next().unwrap_or("");
    let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
    let zone = zone.replace(':', "'");
    PdfDate::parse(&format!("D:{}{}{zone}", digits(date), digits(time_part)))
}

pub(super) fn format_xmp_date(date: PdfDate) -> String {
    let zone = match date.utc_offset {
        None | Some(0) => "Z".to_owned(),
        Some(minutes) => {
            let sign = if minutes < 0 { '-' } else { '+' };
            let abs = minutes.unsigned_abs();
            format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
        }
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{zone}",
        date.year, date.month, date.day, date.hour, date.minute, date.second
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::page_file;

    #[test]
    fn info_and_xmp_stay_synchronized_and_strip_clears_both() {
        let file = page_file("", "", "");
        let date = PdfDate::parse("D:20260102030405Z").expect("date");
        let updated = update_metadata(&file, |meta| {
            meta.title = Some("RuPDF Specification".into());
            meta.author = Some("Ada Lovelace, Charles Babbage".into());
            meta.subject = Some("PDF & XMP".into());
            meta.keywords = Some("rust, pdf".into());
            meta.creator = Some("RuPDF".into());
            meta.producer = Some("RuPDF".into());
            meta.creation_date = Some(date);
            meta.modification_date = Some(date);
            meta.trapped = Some(Trapped::False);
            meta.language = Some("en-US".into());
            meta.custom.insert("Department".into(), "Research".into());
        });

        let read_back = read_metadata(&updated);
        assert_eq!(read_back.title.as_deref(), Some("RuPDF Specification"));
        assert_eq!(
            read_back.author.as_deref(),
            Some("Ada Lovelace, Charles Babbage")
        );
        assert_eq!(read_back.trapped, Some(Trapped::False));
        assert_eq!(read_back.language.as_deref(), Some("en-US"));
        assert_eq!(
            read_back.custom.get("Department").map(String::as_str),
            Some("Research")
        );

        // Verify XMP stream exists and is uncompressed XML containing synced values.
        let Object::Stream(xmp) = updated.get(&updated.root(), "Metadata") else {
            panic!("missing XMP stream");
        };
        assert!(!xmp.dict.contains_key("Filter"));
        let xmp_text = String::from_utf8(updated.stream_bytes(&xmp).data).expect("UTF-8");
        assert!(xmp_text.contains("PDF &amp; XMP"));
        assert!(xmp_text.contains("2026-01-02T03:04:05Z"));

        let stripped = strip_metadata(&updated);
        assert!(stripped.get(stripped.trailer(), "Info").is_null());
        assert!(stripped.get(&stripped.root(), "Metadata").is_null());
    }

    #[test]
    fn updating_mixed_rdf_description_preserves_extensions_without_duplicate_core_tags() {
        use crate::syntax::Edit;

        let mixed_xmp = br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description rdf:about=""
        xmlns:dc="http://purl.org/dc/elements/1.1/"
        xmlns:pdf="http://ns.adobe.com/pdf/1.3/"
        xmlns:xmp="http://ns.adobe.com/xap/1.0/"
        xmlns:pdfaid="http://www.aiim.org/pdfa/ns/id/"
        pdf:Producer="OldProducer"
        xmp:CreatorTool="OldTool"
        xmp:MetadataDate="2020-01-01T00:00:00Z"
        pdfaid:part="3"
        pdfaid:conformance="B">
      <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Old Title</rdf:li></rdf:Alt></dc:title>
      <dc:creator><rdf:Seq><rdf:li>Old Author</rdf:li></rdf:Seq></dc:creator>
      <dc:description><rdf:Alt><rdf:li xml:lang="x-default">Old Desc</rdf:li></rdf:Alt></dc:description>
      <dc:subject><rdf:Bag><rdf:li>oldtag</rdf:li></rdf:Bag></dc:subject>
      <pdf:Keywords>old, keywords</pdf:Keywords>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;

        let mut edit = Edit::new(&page_file("", "", ""));
        let mut xmp_dict = Dict::new();
        xmp_dict.set("Type", Object::name("Metadata"));
        xmp_dict.set("Subtype", Object::name("XML"));
        let xmp_ref = edit.add(Stream::new(xmp_dict, mixed_xmp.to_vec()));
        edit.update_root(|r| r.set("Metadata", xmp_ref));
        let base = edit.commit();

        let updated = update_metadata(&base, |meta| {
            meta.title = Some("New Title".into());
            meta.producer = Some("NewProducer".into());
            meta.creator = Some("NewTool".into());
        });

        let Object::Stream(out_xmp) = updated.get(&updated.root(), "Metadata") else {
            panic!("missing XMP");
        };
        let xml = String::from_utf8(updated.stream_bytes(&out_xmp).data).expect("utf8");
        assert!(xml.contains("pdfaid:part=\"3\"") && xml.contains("pdfaid:conformance=\"B\""));
        assert_eq!(
            xml.matches("dc:title").count(),
            2,
            "only one <dc:title>..</dc:title>: {xml}"
        );
        assert!(
            !xml.contains("Old Title"),
            "stale dc:title must be stripped: {xml}"
        );
        assert!(
            !xml.contains("OldProducer"),
            "stale pdf:Producer must be stripped: {xml}"
        );
        assert!(
            !xml.contains("OldTool"),
            "stale xmp:CreatorTool must be stripped: {xml}"
        );
        assert!(
            !xml.contains("MetadataDate"),
            "stale xmp:MetadataDate must be stripped: {xml}"
        );
        assert!(
            !xml.contains("dc:subject"),
            "stale dc:subject must be stripped: {xml}"
        );
    }
}
