//! The base of `RuPDF`: geometry, paths, limits, cancellation, caching, options, and formats.
//!
//! Page space has (0, 0) at the top left and y pointing down. Everything here is safe to share
//! between threads.

pub mod archive;
mod bits;
mod cache;
mod cancel;
mod color;
mod diagnostics;
mod format;
mod geometry;
mod limits;
mod natural;
pub mod number;
pub mod options;
pub mod page_space;
mod path;
pub mod text;
pub mod xml;

pub use bits::BitReader;
pub use cache::Cache;
pub use cancel::{CancelToken, Cancelled};
pub use color::ColorRgba8;
pub use diagnostics::Diagnostics;
pub use format::DocumentFormat;
pub use geometry::{IntRect, Matrix, Point, Quad, Rect};
pub use limits::Limits;
pub use natural::natural_cmp;
pub use path::{Path, PathSegment};

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BitReader<'static>>();
    assert_send_sync::<Cache<String, Vec<u8>>>();
    assert_send_sync::<CancelToken>();
    assert_send_sync::<Cancelled>();
    assert_send_sync::<ColorRgba8>();
    assert_send_sync::<Diagnostics>();
    assert_send_sync::<DocumentFormat>();
    assert_send_sync::<IntRect>();
    assert_send_sync::<Limits>();
    assert_send_sync::<Matrix>();
    assert_send_sync::<Path>();
    assert_send_sync::<Quad>();
    assert_send_sync::<Rect>();
    assert_send_sync::<options::OptionError>();
    assert_send_sync::<options::Options>();
    assert_send_sync::<page_space::PageGeometry>();
};
