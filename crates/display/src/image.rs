//! Images referred to by drawing events.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use rupdf_codec::{CcittParams, CodecError};
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, Cancelled};

/// Why an image could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageSourceError {
    /// The image data is damaged, too large, or unsupported.
    Codec(CodecError),
    /// The caller cancelled the work.
    Cancelled,
    /// The image description contradicts itself.
    Invalid(&'static str),
}

impl fmt::Display for ImageSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(error) => write!(f, "cannot decode image: {error}"),
            Self::Cancelled => f.write_str("image decoding was cancelled"),
            Self::Invalid(what) => write!(f, "invalid image: {what}"),
        }
    }
}

impl Error for ImageSourceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Codec(error) => Some(error),
            Self::Cancelled | Self::Invalid(_) => None,
        }
    }
}

impl From<CodecError> for ImageSourceError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<Cancelled> for ImageSourceError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// What a consumer needs from an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRequest {
    /// Smallest useful size is the full size divided by two to this power.
    pub reduce: u8,
    /// Greatest number of bytes the decoded image may use.
    pub limit: usize,
}

/// Decodes one image. Sources may be called from several threads at once.
pub trait ImageSource: Send + Sync {
    /// Decodes the image, applying its `/Decode` array and color-key mask.
    ///
    /// The result may be larger than requested, but never smaller.
    ///
    /// # Errors
    ///
    /// Returns [`ImageSourceError`] when no usable samples can be produced.
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError>;

    /// Returns the original compressed data when a writer can store it unchanged.
    fn encoded(&self) -> Option<EncodedImage> {
        None
    }
}

/// Compressed image data that some output formats can store as it is.
#[derive(Debug, Clone)]
pub struct EncodedImage {
    /// How the data is compressed.
    pub kind: EncodedKind,
    /// The compressed bytes.
    pub data: Arc<[u8]>,
}

/// Compression of an [`EncodedImage`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodedKind {
    /// A complete JPEG file.
    Jpeg,
    /// A JP2 file or JPEG 2000 codestream.
    Jpeg2000,
    /// A complete PNG file.
    Png,
    /// JBIG2 segments with their shared segments.
    Jbig2 {
        /// Contents of `/JBIG2Globals`.
        globals: Option<Arc<[u8]>>,
    },
    /// CCITT fax data.
    Ccitt(CcittParams),
}

/// Decoded samples, rows from top to bottom with no padding.
#[derive(Debug, Clone, PartialEq)]
pub struct Raster {
    /// Width in samples.
    pub width: u32,
    /// Height in samples.
    pub height: u32,
    /// Color components per pixel, without alpha.
    pub components: u8,
    /// Whether an unpremultiplied alpha sample follows the color components.
    pub has_alpha: bool,
    /// The samples.
    pub samples: RasterSamples,
}

/// Sample storage of a [`Raster`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RasterSamples {
    /// 8 bits per sample.
    Eight(Vec<u8>),
    /// 16 bits per sample.
    Sixteen(Vec<u16>),
}

/// How enlarged images are smoothed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Interpolation {
    /// The renderer decides.
    #[default]
    Automatic,
    /// Sharp pixel edges.
    Nearest,
    /// Smooth.
    Smooth,
}

/// Whether an image has its own colors.
#[derive(Debug, Clone)]
pub enum ImageKind {
    /// Samples are colors in this space.
    Color(ColorSpace),
    /// Samples are one coverage value per pixel, painted with the current color.
    Stencil,
}

/// Everything known about an image without decoding it.
struct Inner {
    width: u32,
    height: u32,
    bits_per_component: u8,
    kind: ImageKind,
    interpolation: Interpolation,
    soft_mask: Option<Image>,
    matte: Option<Arc<[f32]>>,
    source: Arc<dyn ImageSource>,
}

/// An image; cheap to clone.
///
/// Images occupy the unit square: the top row is at y = 1 and the bottom row at y = 0, as in PDF.
#[derive(Clone)]
pub struct Image(Arc<Inner>);

impl Image {
    /// Describes an image of `width` by `height` samples that `source` can decode.
    #[must_use]
    pub fn new(
        (width, height): (u32, u32),
        bits_per_component: u8,
        kind: ImageKind,
        source: Arc<dyn ImageSource>,
    ) -> Self {
        Self(Arc::new(Inner {
            width,
            height,
            bits_per_component,
            kind,
            interpolation: Interpolation::Automatic,
            soft_mask: None,
            matte: None,
            source,
        }))
    }

    fn change(self, change: impl FnOnce(&mut Inner)) -> Self {
        let mut inner = Arc::try_unwrap(self.0).unwrap_or_else(|shared| Inner {
            width: shared.width,
            height: shared.height,
            bits_per_component: shared.bits_per_component,
            kind: shared.kind.clone(),
            interpolation: shared.interpolation,
            soft_mask: shared.soft_mask.clone(),
            matte: shared.matte.clone(),
            source: Arc::clone(&shared.source),
        });
        change(&mut inner);
        Self(Arc::new(inner))
    }

    /// Returns this image with the given smoothing.
    #[must_use]
    pub fn with_interpolation(self, interpolation: Interpolation) -> Self {
        self.change(|inner| inner.interpolation = interpolation)
    }

    /// Returns this image with a mask whose samples are opacity.
    ///
    /// `matte` is the color the image was already blended with, if any.
    #[must_use]
    pub fn with_soft_mask(self, mask: Self, matte: Option<Arc<[f32]>>) -> Self {
        self.change(|inner| {
            inner.soft_mask = Some(mask);
            inner.matte = matte;
        })
    }

    /// Returns the full width in samples.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.0.width
    }

    /// Returns the full height in samples.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.0.height
    }

    /// Returns the bits per component of the stored image.
    #[must_use]
    pub fn bits_per_component(&self) -> u8 {
        self.0.bits_per_component
    }

    /// Returns whether the image has colors or is a stencil.
    #[must_use]
    pub fn kind(&self) -> &ImageKind {
        &self.0.kind
    }

    /// Returns the color space, or `None` for a stencil.
    #[must_use]
    pub fn color_space(&self) -> Option<&ColorSpace> {
        match &self.0.kind {
            ImageKind::Color(space) => Some(space),
            ImageKind::Stencil => None,
        }
    }

    /// Returns how enlarged pixels are smoothed.
    #[must_use]
    pub fn interpolation(&self) -> Interpolation {
        self.0.interpolation
    }

    /// Returns the opacity mask.
    #[must_use]
    pub fn soft_mask(&self) -> Option<&Self> {
        self.0.soft_mask.as_ref()
    }

    /// Returns the color this image was already blended with.
    #[must_use]
    pub fn matte(&self) -> Option<&[f32]> {
        self.0.matte.as_deref()
    }

    /// Returns a value that is equal for clones of the same image, for use as a cache key.
    ///
    /// It is only unique while the image is alive, so a cache must also hold the image.
    #[must_use]
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// Decodes the samples.
    ///
    /// # Errors
    ///
    /// Returns [`ImageSourceError`] when no usable samples can be produced.
    pub fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        self.0.source.decode(request, cancel)
    }

    /// Returns the original compressed data when a writer can store it unchanged.
    #[must_use]
    pub fn encoded(&self) -> Option<EncodedImage> {
        self.0.source.encoded()
    }
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Image")
            .field("width", &self.0.width)
            .field("height", &self.0.height)
            .field("bits_per_component", &self.0.bits_per_component)
            .field("kind", &self.0.kind)
            .field("soft_mask", &self.0.soft_mask)
            .finish_non_exhaustive()
    }
}
