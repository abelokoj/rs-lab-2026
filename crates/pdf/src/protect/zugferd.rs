//! Reading and embedding `ZUGFeRD` (1.0 / 2.x), Factur-X, Order-X, and `XRechnung` structured
//! XML invoices in PDF/A-3 files (EN 16931; ISO 32000-2 `/AF`).

use rupdf_core::xml::{Document as XmlDocument, escape_text};

use super::ProtectError;
use super::attachments::{AfRelationship, AssociatedTarget, add_associated_file, associated_files};
use super::metadata::{apply_metadata, extract_preserved_xmp_descriptions, read_metadata};
use crate::syntax::{Edit, File, FileSpec, PdfDate};

/// Known electronic invoice attachment filenames in priority order.
const KNOWN_FILENAMES: [&str; 6] = [
    "factur-x.xml",
    "zugferd-invoice.xml",
    "ZUGFeRD-invoice.xml",
    "xrechnung.xml",
    "order-x.xml",
    "CII-invoice.xml",
];

/// Hybrid electronic invoice standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InvoiceStandard {
    /// `ZUGFeRD` 1.0 (`ZUGFeRD-invoice.xml`, `urn:ferd:CrossIndustryDocument:invoice:1p0`).
    Zugferd1,
    /// `ZUGFeRD` 2.x (`factur-x.xml` or `zugferd-invoice.xml`, EN 16931).
    Zugferd2,
    /// Factur-X 1.0 (`factur-x.xml`, EN 16931).
    FacturX,
    /// `XRechnung` CII/UBL (`xrechnung.xml`).
    XRechnung,
    /// Order-X (`order-x.xml`).
    OrderX,
}

impl InvoiceStandard {
    /// Default attachment filename mandated by this standard.
    #[must_use]
    pub const fn default_filename(self) -> &'static str {
        match self {
            Self::Zugferd1 => "ZUGFeRD-invoice.xml",
            Self::Zugferd2 | Self::FacturX => "factur-x.xml",
            Self::XRechnung => "xrechnung.xml",
            Self::OrderX => "order-x.xml",
        }
    }

    /// XMP namespace URI, prefix, version string, and document type for PDF/A-3 extension schema.
    const fn xmp_schema(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Zugferd1 => (
                "urn:ferd:pdfa:CrossIndustryDocument:invoice:1p0#",
                "zf",
                "1.0",
                "INVOICE",
            ),
            Self::Zugferd2 | Self::FacturX | Self::XRechnung => (
                "urn:factur-x:pdfa:CrossIndustryDocument:invoice:1p0#",
                "fx",
                "1.0",
                "INVOICE",
            ),
            Self::OrderX => (
                "urn:factur-x:pdfa:CrossIndustryDocument:order:1p0#",
                "fx",
                "1.0",
                "ORDER",
            ),
        }
    }
}

/// Conformance profile of a `ZUGFeRD` / Factur-X / Order-X invoice.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InvoiceProfile {
    /// `MINIMUM`
    Minimum,
    /// `BASIC WL` (Without Lines)
    BasicWl,
    /// `BASIC`
    Basic,
    /// `EN 16931` / `COMFORT`
    En16931,
    /// `EXTENDED`
    Extended,
    /// `XRECHNUNG`
    XRechnung,
    /// Unrecognized or custom profile string.
    Custom(String),
}

impl InvoiceProfile {
    /// Returns the canonical XMP `ConformanceLevel` string.
    #[must_use]
    pub fn conformance_level(&self) -> &str {
        match self {
            Self::Minimum => "MINIMUM",
            Self::BasicWl => "BASIC WL",
            Self::Basic => "BASIC",
            Self::En16931 => "EN 16931",
            Self::Extended => "EXTENDED",
            Self::XRechnung => "XRECHNUNG",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Infers a profile from a `GuidelineSpecifiedDocumentContextParameter` URN or profile name.
    #[must_use]
    pub fn from_guideline(text: &str) -> Self {
        let upper = text.trim().to_ascii_uppercase();
        if upper.contains("XRECHNUNG") {
            Self::XRechnung
        } else if upper.contains("EXTENDED") {
            Self::Extended
        } else if upper.contains("BASICWL") || upper.contains("BASIC WL") {
            Self::BasicWl
        } else if upper.contains("BASIC") {
            Self::Basic
        } else if upper.contains("MINIMUM") {
            Self::Minimum
        } else if upper.contains("EN16931")
            || upper.contains("EN 16931")
            || upper.contains("COMFORT")
        {
            Self::En16931
        } else {
            Self::Custom(text.trim().to_owned())
        }
    }
}

/// Structured information extracted from an embedded `ZUGFeRD` / Factur-X / Order-X XML invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InvoiceInfo {
    /// Detected standard.
    pub standard: InvoiceStandard,
    /// Detected conformance profile.
    pub profile: InvoiceProfile,
    /// Attachment filename inside the PDF.
    pub filename: String,
    /// Raw XML bytes of the invoice.
    pub xml: Vec<u8>,
    /// Invoice identifier (`ExchangedDocument/ID` or UBL `ID`).
    pub invoice_number: Option<String>,
    /// Issue date text (`DateTimeString` or UBL `IssueDate`).
    pub issue_date: Option<String>,
    /// Seller party name (`SellerTradeParty/Name`).
    pub seller_name: Option<String>,
    /// Buyer party name (`BuyerTradeParty/Name`).
    pub buyer_name: Option<String>,
    /// ISO 4217 invoice currency code (`InvoiceCurrencyCode`).
    pub currency: Option<String>,
    /// Grand total amount text (`GrandTotalAmount`).
    pub grand_total: Option<String>,
    /// Due payable amount text (`DuePayableAmount`).
    pub due_payable: Option<String>,
    /// Whether the embedded file's MD5 checksum matches `xml`, or `None` if no checksum was stored.
    pub checksum_matches: Option<bool>,
}

/// Options for [`embed_invoice`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EmbedInvoiceOptions {
    /// Target standard (determines default filename and XMP schema).
    pub standard: InvoiceStandard,
    /// Conformance profile written to the XMP extension schema.
    pub profile: InvoiceProfile,
    /// Raw UTF-8 XML bytes of the invoice.
    pub xml: Vec<u8>,
    /// Optional custom filename; defaults to [`InvoiceStandard::default_filename`].
    pub filename: Option<String>,
    /// Optional `/AFRelationship` (defaults to [`AfRelationship::Alternative`] for Factur-X /
    /// `ZUGFeRD` 2.x and [`AfRelationship::Data`] for Order-X).
    pub relationship: Option<AfRelationship>,
    /// Optional description stored in `/Desc`.
    pub description: Option<String>,
    /// Optional modification timestamp stored on the embedded file stream.
    pub modified: Option<PdfDate>,
}

impl EmbedInvoiceOptions {
    /// Creates options to embed `xml` as a Factur-X / `ZUGFeRD` invoice with `standard` and
    /// `profile`.
    #[must_use]
    pub fn new(standard: InvoiceStandard, profile: InvoiceProfile, xml: Vec<u8>) -> Self {
        Self {
            standard,
            profile,
            xml,
            filename: None,
            relationship: None,
            description: None,
            modified: None,
        }
    }
}

/// Reads an embedded `ZUGFeRD`, Factur-X, Order-X, or `XRechnung` XML invoice from `file`, if any.
///
/// Inspects catalog `/AF` associated files first, then `/Names /EmbeddedFiles`.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if a matching invoice attachment is present but its
/// XML cannot be parsed.
pub fn read_invoice(file: &File) -> Result<Option<InvoiceInfo>, ProtectError> {
    let mut candidates: Vec<FileSpec> = associated_files(file, AssociatedTarget::Catalog)?;
    for (_, spec) in file.attachments() {
        if !candidates.iter().any(|c| c.name == spec.name) {
            candidates.push(spec);
        }
    }

    // Prefer well-known filenames first.
    let mut picked: Option<(FileSpec, Vec<u8>)> = None;
    for wanted in KNOWN_FILENAMES {
        if let Some(spec) = candidates
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(wanted))
            && let Some(decoded) = spec.data(file)
        {
            picked = Some((spec.clone(), decoded.data));
            break;
        }
    }

    // Fallback: any XML attachment whose root element is a CII/UBL invoice or order.
    if picked.is_none() {
        for spec in &candidates {
            let is_xml = spec.mime_type.as_deref().is_some_and(|m| {
                m.eq_ignore_ascii_case("text/xml") || m.eq_ignore_ascii_case("application/xml")
            }) || spec.name.to_ascii_lowercase().ends_with(".xml");
            if !is_xml {
                continue;
            }
            if let Some(decoded) = spec.data(file)
                && let Ok(doc) = XmlDocument::parse(&decoded.data)
                && let Some(root) = doc.root()
                && matches!(
                    root.local_name(),
                    "CrossIndustryInvoice"
                        | "CrossIndustryDocument"
                        | "SCRDMCCBDACIOMessageStructure"
                        | "Invoice"
                        | "CreditNote"
                )
            {
                picked = Some((spec.clone(), decoded.data));
                break;
            }
        }
    }

    let Some((spec, xml)) = picked else {
        return Ok(None);
    };
    let checksum_matches = spec.checksum_matches(&xml);
    let doc = XmlDocument::parse(&xml)
        .map_err(|_| ProtectError::InvalidInput("embedded invoice XML is malformed"))?;
    let root = doc.root().ok_or(ProtectError::InvalidInput(
        "embedded invoice XML has no root element",
    ))?;

    let guideline = root
        .find("GuidelineSpecifiedDocumentContextParameter")
        .and_then(|n| n.find("ID"))
        .map(|n| n.text().trim().to_owned())
        .or_else(|| {
            root.find("CustomizationID")
                .map(|n| n.text().trim().to_owned())
        })
        .unwrap_or_default();

    let standard = detect_standard(&spec.name, root.local_name(), &guideline);
    let profile = if guideline.is_empty() {
        InvoiceProfile::En16931
    } else {
        InvoiceProfile::from_guideline(&guideline)
    };

    let invoice_number = root
        .find("ExchangedDocument")
        .and_then(|n| n.child("ID"))
        .or_else(|| root.child("ID"))
        .map(|n| n.text().trim().to_owned())
        .filter(|s| !s.is_empty());

    let issue_date = root
        .find("IssueDateTime")
        .and_then(|n| n.find("DateTimeString"))
        .or_else(|| root.find("IssueDate"))
        .map(|n| n.text().trim().to_owned())
        .filter(|s| !s.is_empty());

    let seller_name = root
        .find("SellerTradeParty")
        .and_then(|n| n.child("Name"))
        .or_else(|| {
            root.find("AccountingSupplierParty")
                .and_then(|n| n.find("Name"))
        })
        .map(|n| n.text().trim().to_owned())
        .filter(|s| !s.is_empty());

    let buyer_name = root
        .find("BuyerTradeParty")
        .and_then(|n| n.child("Name"))
        .or_else(|| {
            root.find("AccountingCustomerParty")
                .and_then(|n| n.find("Name"))
        })
        .map(|n| n.text().trim().to_owned())
        .filter(|s| !s.is_empty());

    let currency = root
        .find("InvoiceCurrencyCode")
        .or_else(|| root.find("DocumentCurrencyCode"))
        .map(|n| n.text().trim().to_owned())
        .filter(|s| !s.is_empty());

    let grand_total = root
        .find("GrandTotalAmount")
        .or_else(|| root.find("TaxInclusiveAmount"))
        .map(|n| n.text().trim().to_owned())
        .filter(|s| !s.is_empty());

    let due_payable = root
        .find("DuePayableAmount")
        .or_else(|| root.find("PayableAmount"))
        .map(|n| n.text().trim().to_owned())
        .filter(|s| !s.is_empty());

    Ok(Some(InvoiceInfo {
        standard,
        profile,
        filename: spec.name,
        xml,
        invoice_number,
        issue_date,
        seller_name,
        buyer_name,
        currency,
        grand_total,
        due_payable,
        checksum_matches,
    }))
}

/// Embeds a `ZUGFeRD` / Factur-X / Order-X / `XRechnung` XML invoice into `file`:
///
/// 1. Validates that `options.xml` is well-formed XML.
/// 2. Attaches it in `/Names /EmbeddedFiles` and associates it in `/Catalog /AF` with
///    `text/xml` MIME type and MD5 checksum.
/// 3. Updates `/Catalog /Metadata` XMP with the PDF/A-3 extension schema and Factur-X / `ZUGFeRD`
///    conformance properties.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `options.xml` is not well-formed XML.
pub fn embed_invoice(file: &File, options: &EmbedInvoiceOptions) -> Result<File, ProtectError> {
    if file.is_encrypted() || file.trailer().contains_key("Encrypt") {
        return Err(ProtectError::InvalidInput(
            "cannot embed an invoice into an encrypted PDF (PDF/A-3b forbids encryption)",
        ));
    }
    if file.version() > crate::syntax::PdfVersion::new(1, 7) {
        return Err(ProtectError::InvalidInput(
            "Factur-X / ZUGFeRD requires PDF/A-3b (PDF version 1.7 or earlier)",
        ));
    }
    XmlDocument::parse(&options.xml)
        .map_err(|_| ProtectError::InvalidInput("invoice XML is not well-formed"))?;

    let filename = options
        .filename
        .clone()
        .unwrap_or_else(|| options.standard.default_filename().to_owned());
    let relationship = options
        .relationship
        .clone()
        .unwrap_or(match options.standard {
            InvoiceStandard::OrderX => AfRelationship::Data,
            _ => AfRelationship::Alternative,
        });
    let mut spec = FileSpec::default();
    spec.name = filename.clone();
    spec.description = options.description.clone().or_else(|| {
        Some(format!(
            "{} electronic invoice ({})",
            options.standard.default_filename(),
            options.profile.conformance_level()
        ))
    });
    spec.mime_type = Some("text/xml".into());
    spec.modified = options.modified;
    spec.created = options.modified;

    let with_af = add_associated_file(
        file,
        AssociatedTarget::Catalog,
        &spec,
        &relationship,
        &options.xml,
    )?;

    // Synchronize XMP metadata with PDF/A-3B identification and the Factur-X / ZUGFeRD extension schema.
    let mut meta = read_metadata(&with_af);
    if meta.producer.is_none() {
        meta.producer = Some("RuPDF".to_owned());
    }
    let mut descriptions: Vec<String> = extract_preserved_xmp_descriptions(&with_af)
        .into_iter()
        .filter(|block| {
            !block.contains("urn:factur-x:pdfa:")
                && !block.contains("urn:ferd:pdfa:")
                && !block.contains("http://www.aiim.org/pdfa/ns/id/")
        })
        .collect();
    descriptions.insert(
        0,
        "<rdf:Description rdf:about=\"\" xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\" \
         pdfaid:part=\"3\" pdfaid:conformance=\"B\"/>"
            .to_owned(),
    );
    descriptions.push(build_invoice_xmp_description(
        options.standard,
        &options.profile,
        &filename,
    ));

    let mut edit = Edit::new(&with_af);
    ensure_pdfa3_output_intent_and_id(&mut edit, &filename);
    apply_metadata(&mut edit, &meta, &descriptions);
    let committed = edit.commit();

    let conf_report = crate::writer::check_conformance(
        &committed,
        crate::writer::Conformance::pdf_a(crate::writer::PdfALevel::A3b),
    );
    if !conf_report.is_conformant() {
        return Err(ProtectError::InvalidInput(
            "document violates PDF/A-3b conformance preconditions required for Factur-X / ZUGFeRD",
        ));
    }

    Ok(committed)
}

fn ensure_pdfa3_output_intent_and_id(edit: &mut Edit, seed_label: &str) {
    use rupdf_codec::crypto::sha256;
    use rupdf_codec::encode_flate;
    use rupdf_color::IccVersion;

    let snap = edit.file().clone();
    let has_id = snap
        .get(snap.trailer(), "ID")
        .as_array()
        .is_some_and(|arr| arr.len() == 2);
    if !has_id {
        let digest = sha256(seed_label.as_bytes());
        let first = PdfString::new_hex(&digest[..16]);
        let second = PdfString::new_hex(&digest[16..]);
        edit.set_trailer_entry("ID", Some(vec![first.into(), second.into()].into()));
    }

    let root = snap.root();
    let has_pdfa_oi = snap
        .get(&root, "OutputIntents")
        .as_array()
        .is_some_and(|arr| {
            arr.iter().any(|item| {
                snap.resolve(item)
                    .as_dict()
                    .and_then(|d| snap.get(d, "S").as_name().cloned())
                    .is_some_and(|s| s == "GTS_PDFA1")
            })
        });
    if !has_pdfa_oi {
        let spec = crate::writer::OutputIntentSpec::srgb(IccVersion::V4);
        let mut icc_dict = Dict::new();
        icc_dict.set("N", 3);
        icc_dict.set("Alternate", Object::name("DeviceRGB"));
        icc_dict.set("Filter", Object::name("FlateDecode"));
        let icc_ref = edit.add(crate::syntax::Stream::new(
            icc_dict,
            encode_flate(&spec.icc_profile, 6),
        ));
        let mut oi = Dict::new();
        oi.set("Type", Object::name("OutputIntent"));
        oi.set("S", Object::name("GTS_PDFA1"));
        oi.set(
            "OutputConditionIdentifier",
            PdfString::from_text(&spec.output_condition_identifier),
        );
        if let Some(cond) = &spec.output_condition {
            oi.set("OutputCondition", PdfString::from_text(cond));
        }
        if let Some(reg) = &spec.registry_name {
            oi.set("RegistryName", PdfString::from_text(reg));
        }
        if let Some(info) = &spec.info {
            oi.set("Info", PdfString::from_text(info));
        }
        oi.set("DestOutputProfile", icc_ref);
        let oi_ref = edit.add(oi);

        let mut intents: Vec<Object> = snap
            .get(&root, "OutputIntents")
            .as_array()
            .unwrap_or_default()
            .to_vec();
        intents.push(Object::Reference(oi_ref));
        edit.update_root(|cat| cat.set("OutputIntents", intents));
    }
}

fn detect_standard(filename: &str, root_local: &str, guideline: &str) -> InvoiceStandard {
    let lower_name = filename.to_ascii_lowercase();
    let lower_guide = guideline.to_ascii_lowercase();
    if lower_name == "order-x.xml" || root_local == "SCRDMCCBDACIOMessageStructure" {
        InvoiceStandard::OrderX
    } else if lower_name == "xrechnung.xml" || lower_guide.contains("xrechnung") {
        InvoiceStandard::XRechnung
    } else if root_local == "CrossIndustryDocument"
        || lower_guide.contains("ferd:crossindustrydocument:invoice:1p0")
    {
        InvoiceStandard::Zugferd1
    } else if lower_name == "zugferd-invoice.xml" || lower_guide.contains("zugferd") {
        InvoiceStandard::Zugferd2
    } else {
        InvoiceStandard::FacturX
    }
}

fn build_invoice_xmp_description(
    standard: InvoiceStandard,
    profile: &InvoiceProfile,
    filename: &str,
) -> String {
    let (ns, prefix, version, doc_type) = standard.xmp_schema();
    let level = escape_text(profile.conformance_level());
    let file_esc = escape_text(filename);
    format!(
        "<rdf:Description rdf:about=\"\" \
         xmlns:pdfaExtension=\"http://www.aiim.org/pdfa/ns/extension/\" \
         xmlns:pdfaSchema=\"http://www.aiim.org/pdfa/ns/schema#\" \
         xmlns:pdfaProperty=\"http://www.aiim.org/pdfa/ns/property#\">\n\
           <pdfaExtension:schemas>\n\
             <rdf:Bag>\n\
               <rdf:li rdf:parseType=\"Resource\">\n\
                 <pdfaSchema:schema>Factur-X PDFA Extension Schema</pdfaSchema:schema>\n\
                 <pdfaSchema:namespaceURI>{ns}</pdfaSchema:namespaceURI>\n\
                 <pdfaSchema:prefix>{prefix}</pdfaSchema:prefix>\n\
                 <pdfaSchema:property>\n\
                   <rdf:Seq>\n\
                     <rdf:li rdf:parseType=\"Resource\">\n\
                       <pdfaProperty:name>DocumentFileName</pdfaProperty:name>\n\
                       <pdfaProperty:valueType>Text</pdfaProperty:valueType>\n\
                       <pdfaProperty:category>external</pdfaProperty:category>\n\
                       <pdfaProperty:description>name of the embedded XML invoice file</pdfaProperty:description>\n\
                     </rdf:li>\n\
                     <rdf:li rdf:parseType=\"Resource\">\n\
                       <pdfaProperty:name>DocumentType</pdfaProperty:name>\n\
                       <pdfaProperty:valueType>Text</pdfaProperty:valueType>\n\
                       <pdfaProperty:category>external</pdfaProperty:category>\n\
                       <pdfaProperty:description>INVOICE</pdfaProperty:description>\n\
                     </rdf:li>\n\
                     <rdf:li rdf:parseType=\"Resource\">\n\
                       <pdfaProperty:name>Version</pdfaProperty:name>\n\
                       <pdfaProperty:valueType>Text</pdfaProperty:valueType>\n\
                       <pdfaProperty:category>external</pdfaProperty:category>\n\
                       <pdfaProperty:description>version of the Factur-X / ZUGFeRD standard</pdfaProperty:description>\n\
                     </rdf:li>\n\
                     <rdf:li rdf:parseType=\"Resource\">\n\
                       <pdfaProperty:name>ConformanceLevel</pdfaProperty:name>\n\
                       <pdfaProperty:valueType>Text</pdfaProperty:valueType>\n\
                       <pdfaProperty:category>external</pdfaProperty:category>\n\
                       <pdfaProperty:description>conformance profile</pdfaProperty:description>\n\
                     </rdf:li>\n\
                   </rdf:Seq>\n\
                 </pdfaSchema:property>\n\
               </rdf:li>\n\
             </rdf:Bag>\n\
           </pdfaExtension:schemas>\n\
         </rdf:Description>\n\
         <rdf:Description rdf:about=\"\" xmlns:{prefix}=\"{ns}\">\n\
           <{prefix}:DocumentType>{doc_type}</{prefix}:DocumentType>\n\
           <{prefix}:DocumentFileName>{file_esc}</{prefix}:DocumentFileName>\n\
           <{prefix}:Version>{version}</{prefix}:Version>\n\
           <{prefix}:ConformanceLevel>{level}</{prefix}:ConformanceLevel>\n\
         </rdf:Description>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::page_file;
    use crate::syntax::Object;

    const SAMPLE_FACTUR_X: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<rsm:CrossIndustryInvoice
    xmlns:rsm="urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100"
    xmlns:ram="urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100"
    xmlns:udt="urn:un:unece:uncefact:data:standard:UnqualifiedDataType:100">
  <rsm:ExchangedDocumentContext>
    <ram:GuidelineSpecifiedDocumentContextParameter>
      <ram:ID>urn:cen.eu:en16931:2017#compliant#urn:factur-x.eu:1p0:en16931</ram:ID>
    </ram:GuidelineSpecifiedDocumentContextParameter>
  </rsm:ExchangedDocumentContext>
  <rsm:ExchangedDocument>
    <ram:ID>INV-2026-0042</ram:ID>
    <ram:IssueDateTime><udt:DateTimeString format="102">20260102</udt:DateTimeString></ram:IssueDateTime>
  </rsm:ExchangedDocument>
  <rsm:SupplyChainTradeTransaction>
    <ram:ApplicableHeaderTradeAgreement>
      <ram:SellerTradeParty><ram:Name>Analytical Engines Ltd</ram:Name></ram:SellerTradeParty>
      <ram:BuyerTradeParty><ram:Name>Royal Society</ram:Name></ram:BuyerTradeParty>
    </ram:ApplicableHeaderTradeAgreement>
    <ram:ApplicableHeaderTradeSettlement>
      <ram:InvoiceCurrencyCode>EUR</ram:InvoiceCurrencyCode>
      <ram:SpecifiedTradeSettlementHeaderMonetarySummation>
        <ram:GrandTotalAmount>119.00</ram:GrandTotalAmount>
        <ram:DuePayableAmount>119.00</ram:DuePayableAmount>
      </ram:SpecifiedTradeSettlementHeaderMonetarySummation>
    </ram:ApplicableHeaderTradeSettlement>
  </rsm:SupplyChainTradeTransaction>
</rsm:CrossIndustryInvoice>"#;

    #[test]
    fn embeds_and_reads_factur_x_invoice_with_xmp_schema() {
        let file = page_file("", "", "");
        let opts = EmbedInvoiceOptions::new(
            InvoiceStandard::FacturX,
            InvoiceProfile::En16931,
            SAMPLE_FACTUR_X.to_vec(),
        );
        let embedded = embed_invoice(&file, &opts).expect("embeds");
        let info = read_invoice(&embedded)
            .expect("reads")
            .expect("invoice present");
        assert_eq!(info.standard, InvoiceStandard::FacturX);
        assert_eq!(info.profile, InvoiceProfile::En16931);
        assert_eq!(info.filename, "factur-x.xml");
        assert_eq!(info.invoice_number.as_deref(), Some("INV-2026-0042"));
        assert_eq!(info.issue_date.as_deref(), Some("20260102"));
        assert_eq!(info.seller_name.as_deref(), Some("Analytical Engines Ltd"));
        assert_eq!(info.buyer_name.as_deref(), Some("Royal Society"));
        assert_eq!(info.currency.as_deref(), Some("EUR"));
        assert_eq!(info.grand_total.as_deref(), Some("119.00"));
        assert_eq!(info.due_payable.as_deref(), Some("119.00"));
        assert_eq!(info.checksum_matches, Some(true));

        let Object::Stream(xmp) = embedded.get(&embedded.root(), "Metadata") else {
            panic!("XMP missing");
        };
        let xmp_str = String::from_utf8(embedded.stream_bytes(&xmp).data).expect("UTF-8");
        assert!(xmp_str.contains("fx:DocumentFileName>factur-x.xml<"));
        assert!(xmp_str.contains("fx:ConformanceLevel>EN 16931<"));
    }
}
