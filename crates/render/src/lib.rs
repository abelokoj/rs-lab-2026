//! Turns display lists into pixels.
//!
//! [`Renderer`] draws a [`DisplayList`](rupdf_display::DisplayList) into a [`Pixmap`], whole, in
//! bands, or in tiles on several threads; the pixels are the same each time. [`RasterDevice`] draws
//! events one by one. Coverage of edges and soft masks has 8 bits, also in 16-bit pixmaps.
//!
//! [`Pixmap::to_bitmap`] and [`Pixmap::to_diffused_bitmap`] make one-bit images for printers.
//! [`deskew`], [`warp`], and [`autowarp`] straighten scans and photos, and [`Transition`] animates
//! the change of a page.

mod bitmap;
mod blend;
mod cache;
mod clip;
mod color_glyph;
mod coverage;
mod device;
mod error;
mod geom;
mod image;
mod inks;
mod layer;
mod mesh;
mod options;
mod pattern;
mod photo;
mod pixmap;
mod raster;
mod renderer;
mod sample;
mod shading;
mod stroke;
mod text;
mod transition;

pub use bitmap::{Bitmap, Halftone, Screen};
pub use device::RasterDevice;
pub use error::{PixmapError, RenderError};
pub use options::{
    Dithering, ImageFilter, OverprintMode, Progress, ProgressListener, RenderOptions, Splitting,
    SvgGlyphs,
};
pub use photo::{autowarp, deskew, detect_document, detect_skew, warp};
pub use pixmap::{AlphaChannel, Background, PixelFormat, Pixmap};
pub use raster::AntiAliasing;
pub use renderer::Renderer;
pub use sample::{Depth, Samples};
pub use transition::{Direction, Transition};

const _: () = {
    const fn assert_shared<T: Send + Sync>() {}
    assert_shared::<Bitmap>();
    assert_shared::<Halftone>();
    assert_shared::<Pixmap>();
    assert_shared::<PixmapError>();
    assert_shared::<RasterDevice>();
    assert_shared::<RenderError>();
    assert_shared::<RenderOptions>();
    assert_shared::<Renderer>();
    assert_shared::<Transition>();
};
