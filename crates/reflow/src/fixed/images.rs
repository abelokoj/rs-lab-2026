//! Image files as documents with one page for each picture.

use std::sync::{Arc, OnceLock};

use rupdf_codec::image::ImageFormat;
use rupdf_core::{CancelToken, Diagnostics, DocumentFormat};
use rupdf_display::{DisplayList, Link, MetadataKey, PageError, PageOptions, PagedDocument};

use super::picture::Picture;
use crate::{OpenOptions, ReflowError};

/// Opens an image file of any format that `rupdf_codec::image` reads.
///
/// TIFF, GIF, JBIG2, PNM, and BMP files, and animations in other formats, have one page for each
/// picture. Pages have the size that the resolution of the file asks for, or 96 pixels per inch.
///
/// # Errors
///
/// Fails if the format is unknown or its headers are damaged.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let first = Picture::load(Arc::clone(&data), 0, None, &options.diagnostics)?;
    Ok(Arc::new(ImageDocument {
        others: (1..first.frames()).map(|_| OnceLock::new()).collect(),
        first,
        data,
        diagnostics: options.diagnostics.clone(),
    }))
}

struct ImageDocument {
    data: Arc<[u8]>,
    first: Picture,
    /// The pages after the first; `None` for damaged ones.
    others: Vec<OnceLock<Option<Picture>>>,
    diagnostics: Diagnostics,
}

impl ImageDocument {
    /// Returns a page, or `None` if it exists but cannot be read.
    fn picture(&self, page: usize) -> Result<Option<&Picture>, PageError> {
        let Some(index) = page.checked_sub(1) else {
            return Ok(Some(&self.first));
        };
        let slot = self.others.get(index).ok_or(PageError::NoSuchPage(page))?;
        let picture = slot.get_or_init(|| {
            Picture::load(Arc::clone(&self.data), page, None, &self.diagnostics)
                .map_err(|error| {
                    self.diagnostics
                        .warn(format!("picture {}: {error}", page + 1));
                })
                .ok()
        });
        Ok(picture.as_ref())
    }
}

impl PagedDocument for ImageDocument {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Image
    }

    fn page_count(&self, _cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(self.others.len() + 1)
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        Ok(self.picture(page)?.unwrap_or(&self.first).page_size())
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        options.cancel.check()?;
        let picture = self
            .picture(page)?
            .ok_or(ReflowError::Corrupt("the picture cannot be read"))?;
        Ok(Arc::new(picture.page()))
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        if page > self.others.len() {
            return Err(PageError::NoSuchPage(page));
        }
        Ok(Vec::new())
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        (key == MetadataKey::Format).then(|| format_name(self.first.format()).to_owned())
    }

    fn take_warnings(&self) -> Vec<String> {
        self.diagnostics.take()
    }
}

const fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Bmp => "BMP",
        ImageFormat::Gif => "GIF",
        ImageFormat::Jbig2 => "JBIG2",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Jpeg2000 => "JPEG 2000",
        ImageFormat::JpegXl => "JPEG XL",
        ImageFormat::JpegXr => "JPEG XR",
        ImageFormat::Png => "PNG",
        ImageFormat::Pnm => "PNM",
        ImageFormat::Psd => "PSD",
        ImageFormat::Tiff => "TIFF",
        ImageFormat::WebP => "WebP",
        _ => "Image",
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ImageDocument>();
};

#[cfg(test)]
mod tests {
    use rupdf_display::Event;

    use super::*;

    #[test]
    fn each_picture_is_a_page_of_its_own_size() {
        let file: Arc<[u8]> = Arc::from(&b"P5 4 2 255\n12345678P5 8 8 255\n"[..]);
        let document = open(file, &OpenOptions::default()).expect("an image");
        assert_eq!(document.page_count(&CancelToken::new()).ok(), Some(2));
        assert_eq!(document.page_size(0).ok(), Some((3.0, 1.5)));
        let list = document
            .display_list(0, &PageOptions::default())
            .expect("page 1");
        let events: Vec<&Event> = list.events().collect();
        let [Event::FillImage { transform, .. }] = events.as_slice() else {
            panic!("expected one image, got {events:?}");
        };
        assert_eq!((transform.a, transform.d, transform.f), (3.0, -1.5, 1.5));
        assert_eq!(
            document.metadata(MetadataKey::Format).as_deref(),
            Some("PNM")
        );
        assert!(matches!(
            document.page_size(2),
            Err(PageError::NoSuchPage(2))
        ));
        assert!(open(Arc::from(&b"text"[..]), &OpenOptions::default()).is_err());
    }
}
