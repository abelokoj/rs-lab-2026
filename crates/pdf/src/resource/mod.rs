//! The resources of PDF pages (ISO 32000-2, clauses 7.10, 8.6 to 8.9, and 9): functions, color
//! spaces, images, shadings, and fonts, turned into the types that drawing uses.
//!
//! [`Loader`] is the way in. It reads a resource once and then shares it between all pages and
//! threads.
//!
//! # Examples
//!
//! ```
//! use rupdf_pdf::resource::{Loader, LoaderOptions};
//! use rupdf_pdf::syntax::{Dict, File, Object};
//!
//! let loader = Loader::new(File::empty(), LoaderOptions::default());
//! let space = loader.color_space(&Object::name("DeviceCMYK"), &Dict::new())?;
//! assert_eq!(space.components(), 4);
//! # Ok::<(), rupdf_pdf::resource::ResourceError>(())
//! ```

mod color;
mod error;
mod font;
mod function;
mod image;
pub mod jxl_filter;
mod loader;
mod shading;

pub use color::PaintSpace;
pub use error::ResourceError;
pub use font::{CharCode, CharText, PdfFont, Type3Font, VerticalMetrics};
pub use function::Function;
pub use jxl_filter::{JxlFilterPolicy, decode_jxl_pdf_stream, decode_jxl_pdf_stream_with_options};
pub use loader::{Loader, LoaderOptions};

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<CharCode>();
    assert_shared::<Function>();
    assert_shared::<JxlFilterPolicy>();
    assert_shared::<Loader>();
    assert_shared::<LoaderOptions>();
    assert_shared::<PaintSpace>();
    assert_shared::<PdfFont>();
    assert_shared::<ResourceError>();
    assert_shared::<Type3Font>();
};
