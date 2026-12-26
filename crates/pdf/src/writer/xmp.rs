//! Reading, modifying, and writing XMP metadata packets (ISO 16684-1, ISO 19005, ISO 14289).

use std::collections::BTreeMap;

use rupdf_core::xml::{Document as XmlDocument, Node, escape_attribute, escape_text};

use super::error::WritePdfError;
use super::options::{Conformance, DocumentMetadata, PdfALevel, PdfUaLevel, Trapped};
use crate::syntax::{Dict, Edit, File, Object, PdfDate, PdfVersion, Stream};

const NS_RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const NS_DC: &str = "http://purl.org/dc/elements/1.1/";
const NS_XMP: &str = "http://ns.adobe.com/xap/1.0/";
const NS_XMP_MM: &str = "http://ns.adobe.com/xap/1.0/mm/";
const NS_PDF: &str = "http://ns.adobe.com/pdf/1.3/";
const NS_PDFA_ID: &str = "http://www.aiim.org/pdfa/ns/id/";
const NS_PDFUA_ID: &str = "http://www.aiim.org/pdfua/ns/id/";
const NS_PDFA_EXTENSION: &str = "http://www.aiim.org/pdfa/ns/extension/";
const NS_PDFA_SCHEMA: &str = "http://www.aiim.org/pdfa/ns/schema#";
const NS_PDFA_PROPERTY: &str = "http://www.aiim.org/pdfa/ns/property#";

/// A parsed or constructed XMP metadata packet.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct XmpPacket {
    /// Document title (`dc:title`).
    pub title: Option<String>,
    /// Authors in order (`dc:creator`).
    pub creators: Vec<String>,
    /// Description or subject (`dc:description`).
    pub description: Option<String>,
    /// Subject tags (`dc:subject`).
    pub subjects: Vec<String>,
    /// BCP 47 language tags (`dc:language`).
    pub languages: Vec<String>,
    /// MIME media type (`dc:format`), normally `"application/pdf"`.
    pub format: Option<String>,
    /// Creator tool (`xmp:CreatorTool`).
    pub creator_tool: Option<String>,
    /// Creation date in XMP / ISO 8601 form (`xmp:CreateDate`).
    pub create_date: Option<String>,
    /// Modification date in XMP / ISO 8601 form (`xmp:ModifyDate`).
    pub modify_date: Option<String>,
    /// Metadata modification date (`xmp:MetadataDate`).
    pub metadata_date: Option<String>,
    /// PDF producer (`pdf:Producer`).
    pub producer: Option<String>,
    /// PDF keywords (`pdf:Keywords`).
    pub keywords: Option<String>,
    /// PDF version string (`pdf:PDFVersion`).
    pub pdf_version: Option<String>,
    /// Trapped status (`pdf:Trapped`).
    pub trapped: Option<Trapped>,
    /// Document UUID (`xmpMM:DocumentID`).
    pub document_id: Option<String>,
    /// Instance UUID (`xmpMM:InstanceID`).
    pub instance_id: Option<String>,
    /// PDF/A part (`pdfaid:part`), e.g. `1`, `2`, `3`, `4`.
    pub pdfa_part: Option<u8>,
    /// PDF/A conformance level (`pdfaid:conformance`), e.g. `"B"`, `"U"`, `"A"`.
    pub pdfa_conformance: Option<String>,
    /// PDF/A revision (`pdfaid:rev`), e.g. `"2020"` for PDF/A-4.
    pub pdfa_rev: Option<String>,
    /// PDF/UA part (`pdfuaid:part`), e.g. `1` or `2`.
    pub pdfua_part: Option<u8>,
    /// PDF/UA revision (`pdfuaid:rev`), e.g. `"2024"` for PDF/UA-2.
    pub pdfua_rev: Option<String>,
    /// Additional scalar XMP properties keyed by `(namespace_uri, prefix, local_name)`.
    pub custom: BTreeMap<(String, String, String), String>,
}

impl XmpPacket {
    /// Creates an empty packet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses an XMP packet from raw XML bytes (with or without `<?xpacket ...?>` wrappers).
    ///
    /// # Errors
    ///
    /// Returns [`WritePdfError::InvalidInput`] if no valid RDF/XMP XML root can be read.
    pub fn parse(bytes: &[u8]) -> Result<Self, WritePdfError> {
        let stripped = strip_xpacket_wrapper(bytes);
        let xml = XmlDocument::parse(stripped)
            .map_err(|_| WritePdfError::InvalidInput("malformed XMP XML"))?;
        let root = xml
            .root()
            .ok_or(WritePdfError::InvalidInput("empty XMP packet"))?;
        let mut packet = Self::new();
        for desc in root
            .descendants()
            .filter(|node| node.is_element() && node.local_name() == "Description")
        {
            read_description(&mut packet, desc);
        }
        Ok(packet)
    }

    /// Reads the catalog `/Metadata` XMP packet from `file`, if present and parseable.
    #[must_use]
    pub fn from_file(file: &File) -> Option<Self> {
        let Object::Stream(stream) = file.get(&file.root(), "Metadata") else {
            return None;
        };
        let bytes = file.stream_bytes(&stream).data;
        Self::parse(&bytes).ok()
    }

    /// Builds an XMP packet from [`DocumentMetadata`], PDF version, optional conformance claim,
    /// and a 32-byte deterministic seed used for `xmpMM:DocumentID` / `xmpMM:InstanceID`.
    #[must_use]
    pub fn from_metadata(
        meta: &DocumentMetadata,
        version: PdfVersion,
        conformance: Option<Conformance>,
        id_seed: &[u8; 32],
    ) -> Self {
        let mut packet = Self::new();
        packet.title.clone_from(&meta.title);
        if let Some(author) = &meta.author {
            let parts: Vec<String> = author
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if parts.is_empty() && !author.trim().is_empty() {
                packet.creators.push(author.trim().to_owned());
            } else {
                packet.creators = parts;
            }
        }
        packet.description.clone_from(&meta.subject);
        if let Some(keywords) = &meta.keywords {
            packet.keywords = Some(keywords.clone());
            for item in keywords.split([',', ';']).map(str::trim) {
                if !item.is_empty() {
                    packet.subjects.push(item.to_owned());
                }
            }
        }
        if let Some(lang) = &meta.language
            && !lang.trim().is_empty()
        {
            packet.languages.push(lang.trim().to_owned());
        }
        packet.format = Some("application/pdf".to_owned());
        packet.creator_tool.clone_from(&meta.creator);
        packet.producer = Some(meta.producer.clone().unwrap_or_else(|| "RuPDF".to_owned()));
        packet.create_date = meta.created.map(format_xmp_date);
        packet.modify_date = meta.modified.map(format_xmp_date);
        packet.metadata_date = meta.modified.or(meta.created).map(format_xmp_date);
        packet.pdf_version = Some(version.to_string());
        packet.trapped = meta.trapped;
        packet.document_id = Some(uuid_urn(&id_seed[..16]));
        packet.instance_id = Some(uuid_urn(&id_seed[16..32]));
        packet.custom.clone_from(&meta.custom_xmp);

        if let Some(conf) = conformance {
            packet.set_conformance(conf);
        }
        packet
    }

    /// Sets PDF/A and/or PDF/UA identification properties on this packet.
    pub fn set_conformance(&mut self, conformance: Conformance) {
        if let Some(a) = conformance.pdf_a {
            self.pdfa_part = Some(a.part());
            self.pdfa_conformance = a.conformance_letter().map(str::to_owned);
            self.pdfa_rev = a.revision().map(str::to_owned);
        } else {
            self.pdfa_part = None;
            self.pdfa_conformance = None;
            self.pdfa_rev = None;
        }
        if let Some(ua) = conformance.pdf_ua {
            self.pdfua_part = Some(ua.part());
            self.pdfua_rev = ua.revision().map(str::to_owned);
        } else {
            self.pdfua_part = None;
            self.pdfua_rev = None;
        }
    }

    /// Removes any PDF/A and PDF/UA conformance identification claims from this packet.
    pub fn clear_conformance(&mut self) {
        self.pdfa_part = None;
        self.pdfa_conformance = None;
        self.pdfa_rev = None;
        self.pdfua_part = None;
        self.pdfua_rev = None;
    }

    /// Returns the claimed PDF/A level, if any recognized `pdfaid:part` / `conformance` is set.
    #[must_use]
    pub fn claimed_pdf_a(&self) -> Option<PdfALevel> {
        let conf = self
            .pdfa_conformance
            .as_deref()
            .map(str::to_ascii_uppercase);
        match (self.pdfa_part, conf.as_deref()) {
            (Some(1), Some("B" | "A")) => Some(PdfALevel::A1b),
            (Some(2), Some("B")) => Some(PdfALevel::A2b),
            (Some(2), Some("U" | "A")) => Some(PdfALevel::A2u),
            (Some(3), Some("B" | "U" | "A")) => Some(PdfALevel::A3b),
            (Some(4), Some("F")) => Some(PdfALevel::A4f),
            (Some(4), _) => Some(PdfALevel::A4),
            _ => None,
        }
    }

    /// Returns the claimed PDF/UA level, if `pdfuaid:part` is `1` or `2`.
    #[must_use]
    pub fn claimed_pdf_ua(&self) -> Option<PdfUaLevel> {
        match self.pdfua_part {
            Some(1) => Some(PdfUaLevel::Ua1),
            Some(2) => Some(PdfUaLevel::Ua2),
            _ => None,
        }
    }

    /// Serializes this packet as a UTF-8 XMP packet wrapped in `<?xpacket ...?>` instructions.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = String::with_capacity(2048);
        out.push_str("<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n");
        out.push_str("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n");
        out.push_str(&format!(" <rdf:RDF xmlns:rdf=\"{NS_RDF}\">\n"));

        // Dublin Core, XMP Basic, PDF, and XMP Media Management description.
        out.push_str(&format!(
            "  <rdf:Description rdf:about=\"\"\n\
             \x20   xmlns:dc=\"{NS_DC}\"\n\
             \x20   xmlns:xmp=\"{NS_XMP}\"\n\
             \x20   xmlns:xmpMM=\"{NS_XMP_MM}\"\n\
             \x20   xmlns:pdf=\"{NS_PDF}\""
        ));
        if self.pdfa_part.is_some() {
            out.push_str(&format!("\n    xmlns:pdfaid=\"{NS_PDFA_ID}\""));
        }
        if self.pdfua_part.is_some() {
            out.push_str(&format!("\n    xmlns:pdfuaid=\"{NS_PDFUA_ID}\""));
        }
        // Declare any extra custom namespaces cleanly (deduplicated by prefix).
        let mut declared_ns: BTreeMap<&str, &str> = BTreeMap::new();
        for (ns, prefix, _) in self.custom.keys() {
            if !is_builtin_prefix(prefix) && is_valid_xml_name(prefix) {
                declared_ns.entry(prefix.as_str()).or_insert(ns.as_str());
            }
        }
        for (prefix, ns) in &declared_ns {
            out.push_str(&format!(
                "\n    xmlns:{prefix}=\"{}\"",
                escape_attribute(ns)
            ));
        }
        out.push_str(">\n");

        if let Some(title) = &self.title {
            write_alt_text(&mut out, "dc:title", title);
        }
        if !self.creators.is_empty() {
            out.push_str("   <dc:creator>\n    <rdf:Seq>\n");
            for creator in &self.creators {
                out.push_str(&format!("     <rdf:li>{}</rdf:li>\n", escape_text(creator)));
            }
            out.push_str("    </rdf:Seq>\n   </dc:creator>\n");
        }
        if let Some(desc) = &self.description {
            write_alt_text(&mut out, "dc:description", desc);
        }
        if !self.subjects.is_empty() {
            out.push_str("   <dc:subject>\n    <rdf:Bag>\n");
            for subject in &self.subjects {
                out.push_str(&format!("     <rdf:li>{}</rdf:li>\n", escape_text(subject)));
            }
            out.push_str("    </rdf:Bag>\n   </dc:subject>\n");
        }
        if !self.languages.is_empty() {
            out.push_str("   <dc:language>\n    <rdf:Bag>\n");
            for lang in &self.languages {
                out.push_str(&format!("     <rdf:li>{}</rdf:li>\n", escape_text(lang)));
            }
            out.push_str("    </rdf:Bag>\n   </dc:language>\n");
        }
        if let Some(format) = &self.format {
            write_simple(&mut out, "dc:format", format);
        }
        if let Some(tool) = &self.creator_tool {
            write_simple(&mut out, "xmp:CreatorTool", tool);
        }
        if let Some(date) = &self.create_date {
            write_simple(&mut out, "xmp:CreateDate", date);
        }
        if let Some(date) = &self.modify_date {
            write_simple(&mut out, "xmp:ModifyDate", date);
        }
        if let Some(date) = &self.metadata_date {
            write_simple(&mut out, "xmp:MetadataDate", date);
        }
        if let Some(producer) = &self.producer {
            write_simple(&mut out, "pdf:Producer", producer);
        }
        if let Some(keywords) = &self.keywords {
            write_simple(&mut out, "pdf:Keywords", keywords);
        }
        if let Some(version) = &self.pdf_version {
            // PDF/A-1 forbids pdf:PDFVersion outside declared extensions unless standard;
            // PDF 1.3 schema defines pdf:PDFVersion, pdf:Producer, pdf:Keywords.
            write_simple(&mut out, "pdf:PDFVersion", version);
        }
        if let Some(trapped) = self.trapped.and_then(Trapped::xmp_value) {
            write_simple(&mut out, "pdf:Trapped", trapped);
        }
        if let Some(doc_id) = &self.document_id {
            write_simple(&mut out, "xmpMM:DocumentID", doc_id);
        }
        if let Some(inst_id) = &self.instance_id {
            write_simple(&mut out, "xmpMM:InstanceID", inst_id);
        }
        if let Some(part) = self.pdfa_part {
            write_simple(&mut out, "pdfaid:part", &part.to_string());
            if let Some(conf) = &self.pdfa_conformance {
                write_simple(&mut out, "pdfaid:conformance", conf);
            }
            if let Some(rev) = &self.pdfa_rev {
                write_simple(&mut out, "pdfaid:rev", rev);
            }
        }
        if let Some(part) = self.pdfua_part {
            write_simple(&mut out, "pdfuaid:part", &part.to_string());
            if let Some(rev) = &self.pdfua_rev {
                write_simple(&mut out, "pdfuaid:rev", rev);
            }
        }
        for ((_, prefix, local), value) in &self.custom {
            if is_valid_xml_name(prefix) && is_valid_xml_name(local) {
                let tag = format!("{prefix}:{local}");
                write_simple(&mut out, &tag, value);
            }
        }
        out.push_str("  </rdf:Description>\n");

        // PDF/A-1/2/3 require an explicit PDF/A Extension Schema declaration for pdfuaid
        // whenever PDF/A and PDF/UA are combined in one document.
        if matches!(self.pdfa_part, Some(1..=3)) && self.pdfua_part.is_some() {
            write_pdfua_extension_schema(&mut out, self.pdfua_rev.is_some());
        }

        out.push_str(" </rdf:RDF>\n");
        out.push_str("</x:xmpmeta>\n");
        out.push_str("<?xpacket end=\"w\"?>\n");
        out.into_bytes()
    }

    /// Builds an uncompressed PDF `/Metadata` stream holding this XMP packet.
    ///
    /// Metadata streams stay uncompressed so external tools can scan for `<?xpacket` directly
    /// (ISO 32000-2, 14.3.2; ISO 19005-1, 6.7.2).
    #[must_use]
    pub fn to_stream(&self) -> Stream {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Metadata"));
        dict.set("Subtype", Object::name("XML"));
        Stream::new(dict, self.to_bytes())
    }

    /// Stores this XMP packet as the catalog `/Metadata` stream of `edit`.
    pub fn write_to_edit(&self, edit: &mut Edit) {
        let stream_ref = edit.add(self.to_stream());
        edit.update_root(|root| root.set("Metadata", stream_ref));
    }
}

/// Converts a [`PdfDate`] into an XMP / ISO 8601 date string.
#[must_use]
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

/// Parses an ISO 8601 / XMP date string into a [`PdfDate`].
#[must_use]
pub(super) fn parse_xmp_date(text: &str) -> Option<PdfDate> {
    let text = text.trim();
    let (date, time) = text.split_once('T').unwrap_or((text, ""));
    let zone_pos = time.find(['Z', 'z', '+', '-']).unwrap_or(time.len());
    let (time, zone) = time.split_at(zone_pos);
    let time = time.split('.').next().unwrap_or("");
    let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
    let zone = zone.replace(':', "'");
    PdfDate::parse(&format!("D:{}{}{zone}", digits(date), digits(time)))
}

fn uuid_urn(bytes: &[u8]) -> String {
    let mut b = [0u8; 16];
    let len = bytes.len().min(16);
    b[..len].copy_from_slice(&bytes[..len]);
    // Set RFC 4122 version 4 and variant bits deterministically from the hash bytes.
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    format!(
        "uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

fn write_alt_text(out: &mut String, tag: &str, text: &str) {
    out.push_str(&format!(
        "   <{tag}>\n    <rdf:Alt>\n     <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    </rdf:Alt>\n   </{tag}>\n",
        escape_text(text)
    ));
}

fn write_simple(out: &mut String, tag: &str, value: &str) {
    out.push_str(&format!("   <{tag}>{}</{tag}>\n", escape_text(value)));
}

fn write_pdfua_extension_schema(out: &mut String, include_rev: bool) {
    out.push_str(&format!(
        "  <rdf:Description rdf:about=\"\"\n\
         \x20   xmlns:pdfaExtension=\"{NS_PDFA_EXTENSION}\"\n\
         \x20   xmlns:pdfaSchema=\"{NS_PDFA_SCHEMA}\"\n\
         \x20   xmlns:pdfaProperty=\"{NS_PDFA_PROPERTY}\">\n\
         \x20  <pdfaExtension:schemas>\n\
         \x20   <rdf:Bag>\n\
         \x20    <rdf:li rdf:parseType=\"Resource\">\n\
         \x20     <pdfaSchema:schema>PDF/UA Universal Accessibility Schema</pdfaSchema:schema>\n\
         \x20     <pdfaSchema:namespaceURI>{NS_PDFUA_ID}</pdfaSchema:namespaceURI>\n\
         \x20     <pdfaSchema:prefix>pdfuaid</pdfaSchema:prefix>\n\
         \x20     <pdfaSchema:property>\n\
         \x20      <rdf:Seq>\n\
         \x20       <rdf:li rdf:parseType=\"Resource\">\n\
         \x20        <pdfaProperty:name>part</pdfaProperty:name>\n\
         \x20        <pdfaProperty:valueType>Integer</pdfaProperty:valueType>\n\
         \x20        <pdfaProperty:category>internal</pdfaProperty:category>\n\
         \x20        <pdfaProperty:description>Part of ISO 14289 standard</pdfaProperty:description>\n\
         \x20       </rdf:li>\n"
    ));
    if include_rev {
        out.push_str(
            "       <rdf:li rdf:parseType=\"Resource\">\n\
             \x20       <pdfaProperty:name>rev</pdfaProperty:name>\n\
             \x20       <pdfaProperty:valueType>Text</pdfaProperty:valueType>\n\
             \x20       <pdfaProperty:category>internal</pdfaProperty:category>\n\
             \x20       <pdfaProperty:description>Revision year of ISO 14289</pdfaProperty:description>\n\
             \x20      </rdf:li>\n",
        );
    }
    out.push_str(
        "      </rdf:Seq>\n\
         \x20    </pdfaSchema:property>\n\
         \x20   </rdf:li>\n\
         \x20  </rdf:Bag>\n\
         \x20 </pdfaExtension:schemas>\n\
         \x20</rdf:Description>\n",
    );
}

fn is_builtin_prefix(prefix: &str) -> bool {
    matches!(
        prefix,
        "rdf" | "dc" | "xmp" | "xmpMM" | "pdf" | "pdfaid" | "pdfuaid" | "xml" | "xmlns"
    )
}

fn is_valid_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn strip_xpacket_wrapper(bytes: &[u8]) -> &[u8] {
    let mut slice = bytes;
    // Strip UTF-8 BOM if present before the packet.
    if let Some(rest) = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        slice = rest;
    }
    // Trim trailing <?xpacket end=...?> if present so strict XML parsing sees clean root.
    if let Some(pos) = find_subsequence(slice, b"<?xpacket end") {
        slice = &slice[..pos];
    }
    // Advance past leading <?xpacket begin=...?> processing instruction.
    if let Some(start) = find_subsequence(slice, b"<?xpacket")
        && let Some(end) = find_subsequence(&slice[start..], b"?>")
    {
        slice = &slice[start + end + 2..];
    }
    slice
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_description(packet: &mut XmpPacket, desc: Node<'_>) {
    // Attributes on rdf:Description hold shorthand simple properties.
    for attr in desc.attributes() {
        let name = attr.name();
        if name == "xmlns" || name.starts_with("xmlns:") || name == "rdf:about" {
            continue;
        }
        let ns = attr.namespace().unwrap_or("");
        let local = attr.local_name();
        let prefix = name.split_once(':').map_or("", |(p, _)| p);
        assign_scalar(packet, ns, prefix, local, attr.value());
    }

    // Child elements of rdf:Description hold structured or scalar properties.
    for child in desc.elements() {
        let ns = child.namespace().unwrap_or("");
        let local = child.local_name();
        let prefix = child.prefix().unwrap_or("");
        if ns == NS_PDFA_EXTENSION {
            continue;
        }
        match (ns, local) {
            (NS_DC, "title") => {
                if let Some(text) = read_alt_or_text(child) {
                    packet.title = Some(text);
                }
            }
            (NS_DC, "description") => {
                if let Some(text) = read_alt_or_text(child) {
                    packet.description = Some(text);
                }
            }
            (NS_DC, "creator") => {
                let items = read_list(child);
                if !items.is_empty() {
                    packet.creators = items;
                }
            }
            (NS_DC, "subject") => {
                let items = read_list(child);
                if !items.is_empty() {
                    packet.subjects = items;
                }
            }
            (NS_DC, "language") => {
                let items = read_list(child);
                if !items.is_empty() {
                    packet.languages = items;
                }
            }
            _ => {
                let value = child.text();
                let value = value.trim();
                if !value.is_empty() {
                    assign_scalar(packet, ns, prefix, local, value);
                }
            }
        }
    }
}

fn assign_scalar(packet: &mut XmpPacket, ns: &str, prefix: &str, local: &str, value: &str) {
    let val = value.trim();
    if val.is_empty() {
        return;
    }
    match (ns, local) {
        (NS_DC, "title") => packet.title = Some(val.to_owned()),
        (NS_DC, "description") => packet.description = Some(val.to_owned()),
        (NS_DC, "format") => packet.format = Some(val.to_owned()),
        (NS_DC, "creator") => packet.creators = vec![val.to_owned()],
        (NS_XMP, "CreatorTool") => packet.creator_tool = Some(val.to_owned()),
        (NS_XMP, "CreateDate") => packet.create_date = Some(val.to_owned()),
        (NS_XMP, "ModifyDate") => packet.modify_date = Some(val.to_owned()),
        (NS_XMP, "MetadataDate") => packet.metadata_date = Some(val.to_owned()),
        (NS_PDF, "Producer") => packet.producer = Some(val.to_owned()),
        (NS_PDF, "Keywords") => packet.keywords = Some(val.to_owned()),
        (NS_PDF, "PDFVersion") => packet.pdf_version = Some(val.to_owned()),
        (NS_PDF, "Trapped") => {
            packet.trapped = match val {
                "True" | "true" => Some(Trapped::True),
                "False" | "false" => Some(Trapped::False),
                _ => Some(Trapped::Unknown),
            };
        }
        (NS_XMP_MM, "DocumentID") => packet.document_id = Some(val.to_owned()),
        (NS_XMP_MM, "InstanceID") => packet.instance_id = Some(val.to_owned()),
        (NS_PDFA_ID, "part") => packet.pdfa_part = val.parse::<u8>().ok(),
        (NS_PDFA_ID, "conformance") => packet.pdfa_conformance = Some(val.to_owned()),
        (NS_PDFA_ID, "rev") => packet.pdfa_rev = Some(val.to_owned()),
        (NS_PDFUA_ID, "part") => packet.pdfua_part = val.parse::<u8>().ok(),
        (NS_PDFUA_ID, "rev") => packet.pdfua_rev = Some(val.to_owned()),
        _ if !ns.is_empty() && !prefix.is_empty() => {
            packet.custom.insert(
                (ns.to_owned(), prefix.to_owned(), local.to_owned()),
                val.to_owned(),
            );
        }
        _ => {}
    }
}

fn read_alt_or_text(node: Node<'_>) -> Option<String> {
    let mut first = None;
    for li in node.find_all("li") {
        let text = li.text();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if li.attr("xml:lang") == Some("x-default") {
            return Some(trimmed.to_owned());
        }
        if first.is_none() {
            first = Some(trimmed.to_owned());
        }
    }
    first.or_else(|| {
        let text = node.text();
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn read_list(node: Node<'_>) -> Vec<String> {
    let items: Vec<String> = node
        .find_all("li")
        .map(|li| li.text().trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if !items.is_empty() {
        return items;
    }
    let text = node.text();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Vec::new()
    } else {
        vec![trimmed.to_owned()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmp_round_trips_standard_conformance_and_custom_fields() {
        let mut meta = DocumentMetadata {
            title: Some("Archival & Accessible <Report>".to_owned()),
            author: Some("Ada Lovelace; Alan Turing".to_owned()),
            subject: Some("Annual summary".to_owned()),
            keywords: Some("pdf, archive".to_owned()),
            creator: Some("RuPDF Tests".to_owned()),
            producer: Some("RuPDF".to_owned()),
            created: PdfDate::parse("D:20260115102030Z"),
            modified: PdfDate::parse("D:20260115102500+02'00'"),
            language: Some("en-US".to_owned()),
            trapped: Some(Trapped::False),
            ..DocumentMetadata::default()
        };
        meta.custom_xmp.insert(
            (
                "http://example.org/ns/".to_owned(),
                "ex".to_owned(),
                "department".to_owned(),
            ),
            "Engineering".to_owned(),
        );

        let seed = [0x42u8; 32];
        let packet = XmpPacket::from_metadata(
            &meta,
            PdfVersion::new(1, 7),
            Some(Conformance::both(PdfALevel::A2u, PdfUaLevel::Ua1)),
            &seed,
        );
        let bytes = packet.to_bytes();
        let text = std::str::from_utf8(&bytes).expect("UTF-8");
        assert!(text.contains("pdfaExtension:schemas"));
        assert!(text.contains("pdfuaid:part"));

        let parsed = XmpPacket::parse(&bytes).expect("parses");
        assert_eq!(
            parsed.title.as_deref(),
            Some("Archival & Accessible <Report>")
        );
        assert_eq!(parsed.creators, vec!["Ada Lovelace", "Alan Turing"]);
        assert_eq!(parsed.description.as_deref(), Some("Annual summary"));
        assert_eq!(parsed.languages, vec!["en-US"]);
        assert_eq!(parsed.claimed_pdf_a(), Some(PdfALevel::A2u));
        assert_eq!(parsed.claimed_pdf_ua(), Some(PdfUaLevel::Ua1));
        assert_eq!(
            parsed
                .custom
                .get(&(
                    "http://example.org/ns/".to_owned(),
                    "ex".to_owned(),
                    "department".to_owned()
                ))
                .map(String::as_str),
            Some("Engineering")
        );
    }
}
