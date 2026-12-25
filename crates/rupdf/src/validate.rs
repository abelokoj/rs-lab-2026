//! Structural and profile validation (`PDF/A`, `PDF/UA`) for PDF documents.

use rupdf_pdf::syntax::{CheckReport, check as syntax_check};
use rupdf_pdf::writer::{Conformance, ConformanceReport, ConformanceViolation, check_conformance};

use crate::document::Document;
use crate::error::Error;

/// Combined result of structural PDF validation and profile conformance checking.
#[derive(Debug, Clone)]
pub struct ValidationReport {
    /// Merged conformance report (profile violations plus any structural syntax problems).
    pub conformance: ConformanceReport,
    /// Detailed structural check report including the mended PDF snapshot.
    pub syntax: CheckReport,
}

impl ValidationReport {
    /// Returns `true` when both the PDF syntax check and the requested profile checks passed with
    /// zero problems.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.conformance.is_conformant() && self.syntax.problems.is_empty()
    }
}

/// Validates a PDF [`Document`] against structural PDF rules ([`syntax_check`]) and the requested
/// `PDF/A` / `PDF/UA` [`Conformance`] profile ([`check_conformance`]).
///
/// Pass [`Conformance::default`] to validate PDF syntax structure alone without enforcing archival
/// or accessibility profiles.
///
/// # Errors
///
/// Returns [`Error::PasswordRequired`] if the PDF is locked, [`Error::NotPdf`] if `document` is
/// not a PDF, or [`Error::Syntax`] / [`Error::Cancelled`] if reading objects fails.
pub fn validate_pdf(document: &Document, target: Conformance) -> Result<ConformanceReport, Error> {
    Ok(validate_pdf_detailed(document, target)?.conformance)
}

/// Validates a PDF [`Document`] and returns both the merged [`ConformanceReport`] and the
/// [`CheckReport`] containing any mended structural snapshot.
///
/// # Errors
///
/// Returns [`Error::PasswordRequired`] if locked, [`Error::NotPdf`] for non-PDF documents, or
/// [`Error::Syntax`] / [`Error::Cancelled`] if inspection fails.
pub fn validate_pdf_detailed(
    document: &Document,
    target: Conformance,
) -> Result<ValidationReport, Error> {
    if document.needs_password() {
        return Err(Error::PasswordRequired);
    }
    let file = document.pdf_file().ok_or(Error::NotPdf)?;
    let syntax = syntax_check(file)?;
    let mut conformance = check_conformance(file, target);

    for problem in &syntax.problems {
        conformance.violations.push(ConformanceViolation {
            standard: "PDF",
            clause: "ISO 32000-2, 7.5",
            message: problem.message.clone(),
            object: problem.object,
        });
    }

    Ok(ValidationReport {
        conformance,
        syntax,
    })
}
