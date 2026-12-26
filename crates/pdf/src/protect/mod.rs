//! Digital signatures, true redaction, whole-document transforms, interchange, metadata, and
//! structural auditing (ISO 32000-2, clauses 12.3, 12.7, 12.8, and 14.3; ETSI EN 319 142-1;
//! ISO 19444-1; EN 16931 / Factur-X).
//!
//! Every editing function takes an immutable [`File`](crate::syntax::File), performs all changes
//! through [`Edit`](crate::syntax::Edit) (compatible with [`History`](crate::syntax::History)),
//! and returns a new [`File`](crate::syntax::File):
//!
//! - **Digital signatures & verification:** [`sign_document`], [`add_ltv`],
//!   [`add_document_timestamp`], [`clear_signature`], [`verify`], [`verify_signature`],
//!   [`revisions`], [`extract_revision`], [`open_revision`], and [`diff_revisions`], driven by
//!   [`Signer`], [`KeySigner`], [`TimestampSource`], and [`ValidationSource`].
//! - **True redaction:** [`redact`], [`apply_redact_annotations`], and [`verify_text_absent`].
//! - **Whole-document transforms:** [`bake`], [`trim`], [`poster`], [`recolor`],
//!   [`rewrite_images`], [`resubset_fonts`], and [`deduplicate`].
//! - **Interchange, attachments, navigation & metadata:** [`export_xfdf`], [`import_xfdf`],
//!   [`export_fdf`], [`import_fdf`], [`read_invoice`], [`embed_invoice`], [`list_attachments`],
//!   [`attach_file`], [`remove_attachment`], [`associated_files`], [`add_associated_file`],
//!   [`remove_associated_file`], [`read_collection`], [`set_collection`], [`remove_collection`],
//!   [`page_labels`], [`set_page_labels`], [`set_outline`], [`named_destinations`],
//!   [`set_named_destination`], [`remove_named_destination`], [`set_named_destinations`],
//!   [`read_metadata`], [`set_metadata`], [`update_metadata`], and [`strip_metadata`].
//! - **Structural audit:** [`audit`].

mod assemble;
mod attachments;
mod audit;
mod bake;
mod deduplicate;
mod error;
mod fields;
mod image_rewrite;
mod layers_edit;
mod metadata;
mod navigation;
mod pdfa_convert;
mod poster;
mod read;
mod recolor;
mod redact;
mod redact_search;
mod resubset;
mod sign;
#[cfg(test)]
mod testing;
mod trim;
mod trust_lotl;
mod xfdf;
mod zugferd;

pub use assemble::{
    Anchor, BatesOptions, BindingEdge, BookletMarks, BookletOptions, BookletPagesPerSide,
    CellBorder, CollateOptions, CollateOrder, CutOptions, HeaderFooterBand, HeaderFooterOptions,
    ImagePageOptions, ImagePageSize, NdownOptions, NupOptions, NupReadingOrder, OverlayMode,
    OverlayOptions, PageFormObject, PaperSize, ResizeOptions, ScaleMode, SheetOrientation,
    StampContent, StampFilter, StampId, StampInfo, StampKind, StampLayer, StampOptions,
    StampPlacement, TransformedLink, apply_header_footer, apply_stamp, booklet, collate_interleave,
    collect_pages, copy_page, cut_free_lines, flatten_rotation, image_as_page, list_stamps, ndown,
    nup, overlay, page_as_form, remove_stamps, resize_pages, split_by_bookmarks,
    split_by_max_bytes, split_every_n, underlay,
};

pub use attachments::{
    AfRelationship, AssociatedTarget, Collection, CollectionField, CollectionFieldKind,
    CollectionSort, CollectionValue, CollectionView, add_associated_file, associated_files,
    attach_file, list_attachments, read_collection, remove_associated_file, remove_attachment,
    remove_collection, set_collection,
};
pub use audit::{AuditReport, CategoryBudget, ObjectBudget, ObjectCategory, audit};
pub use bake::{BakeOptions, BakeReport, bake};
pub use deduplicate::{DeduplicateOptions, DeduplicateReport, StreamDeduplication, deduplicate};
pub use error::{ExternalError, ProtectError};
pub use image_rewrite::{
    ImageClassSettings, ImageCompression, ImageRewriteOptions, ImageRewriteReport,
    ImageSubSettings, KeepLarger, rewrite_images,
};
pub use layers_edit::{
    DeleteLayerMode, FontEmbedReport, LayerDefaultVisibility, LayerLockPolicy, LayerSpec,
    assign_page_content_to_layer, create_layer, delete_layer, embed_missing_fonts, rename_layer,
    replace_font, set_layer_default_visibility,
};
pub use metadata::{
    DocumentMetadata, Trapped, read_metadata, set_metadata, strip_metadata, update_metadata,
};
pub use navigation::{
    named_destinations, page_labels, remove_named_destination, set_named_destination,
    set_named_destinations, set_outline, set_page_labels,
};
pub use pdfa_convert::{
    ActionPolicy, ConversionAction, ConversionBlocker, ConversionReport, ExtendedPdfAProfile,
    PdfAConvertOptions, PolicyFinding, PolicyReport, PolicyRule, check_policy, convert_to_pdfa,
    fix_metadata_sync,
};
pub use poster::{HorizontalOrder, PosterOptions, VerticalOrder, poster};
pub use recolor::{RecolorOptions, recolor};
pub use redact::{
    AttachmentCheck, RedactAnnotations, RedactGraphicsMode, RedactImageMode, RedactOptions,
    RedactOverlay, RedactTextMode, RedactionArea, RedactionReport, apply_redact_annotations,
    redact, verify_text_absent,
};
pub use redact_search::{
    IccRecolorOptions, InkCoverage, OutputIntentSubtype, PiiPattern, RedactionPreviewMatch,
    RedactionQuery, page_ink_coverage, preview_redaction_matches, recolor_to_icc_profile,
    redact_by_queries,
};
pub use resubset::{FormFontPolicy, ResubsetOptions, ResubsetReport, resubset_fonts};
pub use sign::{
    ByteRangeCoverage, Certificate, CertificateChain, Certification, ChainEnd, ChainProblem,
    DigestAlgorithm, FieldLock, KeySigner, LaterChanges, RevisionChange, RevisionDiff,
    RevisionInfo, RevocationStatus, SignOptions, SignatureAlgorithm, SignatureCheck,
    SignatureLevel, SignatureReport, Signer, TimestampReport, TimestampSource, ValidationRequest,
    ValidationSource, VerifyOptions, VisibleAppearance, add_document_timestamp, add_ltv,
    clear_signature, diff_revisions, extract_revision, open_revision, revisions, sign_document,
    verify, verify_signature,
};
pub use trim::{PageBox, TrimOptions, TrimOutside, TrimReport, trim};
pub use trust_lotl::{
    AiaFetchConfig, AiaValidationSource, CertificateLocations, CommandIoFormat,
    CommandSignerBackend, ED25519_OID, ED25519_OID_DER, Ed25519CmsSigner, Ed25519Keypair,
    Ed25519PublicKey, ExternalSignBackend, ExternalSignRequest, ExternalSigner,
    FetchedValidationData, HttpFetcher, HttpSchemePolicy, LotlPointer, PrivateHostPolicy,
    TrustList, TrustServiceProvider, TrustServiceStatus, TrustedService, ed25519_sign,
    ed25519_verify, extract_certificate_locations, parse_trust_list_xml, verify_ed25519_cms,
};
pub use xfdf::{
    ExchangeScope, ExportOptions, ImportOptions, ImportReport, export_fdf, export_xfdf, import_fdf,
    import_xfdf,
};
pub use zugferd::{
    EmbedInvoiceOptions, InvoiceInfo, InvoiceProfile, InvoiceStandard, embed_invoice, read_invoice,
};

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}

    assert_shared::<ExternalError>();
    assert_shared::<ProtectError>();

    assert_shared::<ByteRangeCoverage>();
    assert_shared::<Certificate>();
    assert_shared::<CertificateChain>();
    assert_shared::<ChainEnd>();
    assert_shared::<ChainProblem>();
    assert_shared::<Certification>();
    assert_shared::<DigestAlgorithm>();
    assert_shared::<FieldLock>();
    assert_shared::<KeySigner>();
    assert_shared::<LaterChanges>();
    assert_shared::<RevocationStatus>();
    assert_shared::<RevisionChange>();
    assert_shared::<RevisionDiff>();
    assert_shared::<RevisionInfo>();
    assert_shared::<SignOptions<'static>>();
    assert_shared::<SignatureAlgorithm>();
    assert_shared::<SignatureCheck>();
    assert_shared::<SignatureLevel>();
    assert_shared::<SignatureReport>();
    assert_shared::<TimestampReport>();
    assert_shared::<ValidationRequest>();
    assert_shared::<VerifyOptions>();
    assert_shared::<VisibleAppearance>();
    assert_shared::<Box<dyn Signer>>();
    assert_shared::<Box<dyn TimestampSource>>();
    assert_shared::<Box<dyn ValidationSource>>();

    assert_shared::<AttachmentCheck>();
    assert_shared::<RedactAnnotations>();
    assert_shared::<RedactGraphicsMode>();
    assert_shared::<RedactImageMode>();
    assert_shared::<RedactOptions>();
    assert_shared::<RedactOverlay>();
    assert_shared::<RedactTextMode>();
    assert_shared::<RedactionArea>();
    assert_shared::<RedactionReport>();

    assert_shared::<BakeOptions>();
    assert_shared::<BakeReport>();
    assert_shared::<PageBox>();
    assert_shared::<TrimOptions>();
    assert_shared::<TrimOutside>();
    assert_shared::<TrimReport>();
    assert_shared::<HorizontalOrder>();
    assert_shared::<PosterOptions>();
    assert_shared::<VerticalOrder>();
    assert_shared::<RecolorOptions>();
    assert_shared::<ImageClassSettings>();
    assert_shared::<ImageCompression>();
    assert_shared::<ImageRewriteOptions>();
    assert_shared::<ImageRewriteReport>();
    assert_shared::<ImageSubSettings>();
    assert_shared::<KeepLarger>();
    assert_shared::<FormFontPolicy>();
    assert_shared::<ResubsetOptions>();
    assert_shared::<ResubsetReport>();
    assert_shared::<DeduplicateOptions>();
    assert_shared::<DeduplicateReport>();
    assert_shared::<StreamDeduplication>();

    assert_shared::<ExchangeScope>();
    assert_shared::<ExportOptions>();
    assert_shared::<ImportOptions>();
    assert_shared::<ImportReport>();
    assert_shared::<EmbedInvoiceOptions>();
    assert_shared::<InvoiceInfo>();
    assert_shared::<InvoiceProfile>();
    assert_shared::<InvoiceStandard>();
    assert_shared::<AfRelationship>();
    assert_shared::<AssociatedTarget>();
    assert_shared::<Collection>();
    assert_shared::<CollectionField>();
    assert_shared::<CollectionFieldKind>();
    assert_shared::<CollectionSort>();
    assert_shared::<CollectionValue>();
    assert_shared::<CollectionView>();
    assert_shared::<DocumentMetadata>();
    assert_shared::<Trapped>();

    assert_shared::<AuditReport>();
    assert_shared::<CategoryBudget>();
    assert_shared::<ObjectBudget>();
    assert_shared::<ObjectCategory>();
};

#[cfg(test)]
mod tests {
    use rupdf_core::CancelToken;

    use super::*;
    use crate::syntax::History;

    #[test]
    fn history_undo_redo_across_protect_operations() {
        let base = testing::page_file(
            "/Resources << /Font << /F1 10 0 R >> >>",
            "BT /F1 12 Tf 10 100 Td (Hello) Tj ET",
            "10 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
        );
        let mut history = History::new(base.clone());
        assert!(history.undo_name().is_none());

        let mut meta = read_metadata(&base);
        meta.title = Some("Protected Report".into());
        let with_meta = set_metadata(&base, &meta);
        assert_eq!(
            read_metadata(&with_meta).title.as_deref(),
            Some("Protected Report")
        );

        let (deduped, _) = deduplicate(
            &with_meta,
            &DeduplicateOptions::default(),
            &CancelToken::default(),
        )
        .expect("deduplicates");

        let report = audit(&deduped, 5, &CancelToken::default()).expect("audits");
        assert!(report.total_objects > 0);
        assert!(!report.categories.is_empty());

        let mut edit = history.begin("Update Catalog");
        edit.update_root(|root| {
            root.insert(
                crate::syntax::Name::new("Lang"),
                crate::syntax::Object::String(crate::syntax::PdfString::new(b"en-US")),
            );
        });
        history.commit(edit).expect("commits");
        assert_eq!(history.undo_name(), Some("Update Catalog"));
        assert!(history.undo().is_some());
        assert!(history.undo_name().is_none());
        assert!(history.redo().is_some());
        assert_eq!(history.undo_name(), Some("Update Catalog"));
    }
}
