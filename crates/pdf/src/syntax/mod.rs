//! The syntax of PDF files (ISO 32000-2, clause 7): objects, files, encryption, page trees,
//! edits, and writing.
//!
//! [`File`] is an immutable snapshot. [`Edit`] turns one snapshot into the next, [`History`] keeps
//! them for undo and redo, and [`write`](mod@write) stores one.
//!
//! # Examples
//!
//! ```
//! use rupdf_pdf::syntax::write::{WriteOptions, write};
//! use rupdf_pdf::syntax::{Dict, Edit, File, OpenOptions};
//!
//! let mut edit = Edit::new(&File::empty());
//! edit.insert_page(0, Dict::new())?;
//! let bytes = write(&edit.commit(), &WriteOptions::default())?;
//! let file = File::open(bytes.into(), &OpenOptions::default())?;
//! assert_eq!(file.page_count(), 1);
//! # Ok::<(), rupdf_pdf::syntax::SyntaxError>(())
//! ```

mod check;
mod content;
mod crypt;
mod edit;
mod error;
mod file;
mod filespec;
mod filters;
mod graft;
mod lexer;
mod linearize;
pub(crate) mod object;
mod page_edit;
mod pages;
mod parser;
mod repair;
mod security_ext;
mod serialize;
mod stream_end;
mod string;
mod trees;
pub mod write;
mod xref;

pub use check::{CheckReport, Problem, check};
pub use content::{ContentItem, ContentParser};
pub use crypt::{Access, EncryptionMethod, EncryptionSettings, Permissions};
pub use edit::{Edit, History};
pub use error::SyntaxError;
pub use file::{File, OpenOptions};
pub use filespec::FileSpec;
pub use filters::{PartlyDecoded, StreamFilter};
pub use graft::{Graft, merge_files};
pub use lexer::{Lexer, Token, is_delimiter, is_regular, is_whitespace};
pub use object::{
    Dict, MAX_OBJECT_NUMBER, Name, ObjRef, Object, PdfVersion, Real, Stream, StreamData,
};
pub use pages::Page;
pub use parser::Parser;
pub use security_ext::{
    AttachmentAuthHandler, EncryptMetadataPolicy, MacLocation, PdfMacInfo, ProgressiveOutcome,
    ProgressivePdfLoader, ProtectedAttachmentOptions, PubSecOptions, PubSecRecipient,
    RecipientEnvelope, RecipientKey, attach_protected_file, compute_pdf_mac,
    decrypt_with_recipient_key, embed_pdf_mac, encrypt_for_certificates, read_protected_attachment,
    verify_pdf_mac,
};
pub use string::{PdfDate, PdfString, decode_pdf_doc, encode_pdf_doc};
pub use trees::{
    LabelRange, LabelStyle, find_in_name_tree, find_in_number_tree, label_from, read_name_tree,
    read_number_tree, write_name_tree, write_number_tree,
};
pub use write::{EncryptionChange, WriteOptions};
pub use xref::{Available, Linearization};
