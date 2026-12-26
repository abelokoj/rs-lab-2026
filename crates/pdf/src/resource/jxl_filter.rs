//! Opt-in `/JXLDecode` PDF stream filter support.
//!
//! PDF 2.0 (ISO 32000-2) does not standardize `/JXLDecode`; enabling it is therefore strictly
//! opt-in via [`JxlFilterPolicy::Enabled`]. When disabled (the default), any attempt to decode a
//! `/JXLDecode` stream is refused with [`ResourceError::Unsupported`].

use rupdf_codec::image::{self, DecodeOptions, ImageData, ImageFormat};

use super::ResourceError;

/// Policy controlling whether non-standard `/JXLDecode` PDF image streams are accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum JxlFilterPolicy {
    /// Refuse `/JXLDecode` streams (default, strict PDF 2.0 compliance).
    #[default]
    Disabled,
    /// Permit decoding `/JXLDecode` streams through `rupdf_codec::image`.
    Enabled,
}

/// Decodes a PDF image stream compressed with the opt-in `/JXLDecode` filter using default
/// [`DecodeOptions`].
///
/// # Errors
///
/// - Returns [`ResourceError::Unsupported`] unless `policy` is [`JxlFilterPolicy::Enabled`].
/// - Returns [`ResourceError::Invalid`] if `data` does not carry a `JPEG XL` signature.
/// - Returns [`ResourceError::Codec`] if `JPEG XL` decoding fails or exceeds resource limits.
pub fn decode_jxl_pdf_stream(
    data: &[u8],
    policy: JxlFilterPolicy,
) -> Result<ImageData, ResourceError> {
    decode_jxl_pdf_stream_with_options(data, policy, &DecodeOptions::default())
}

/// Decodes a PDF image stream compressed with the opt-in `/JXLDecode` filter using caller-provided
/// [`DecodeOptions`].
///
/// # Errors
///
/// - Returns [`ResourceError::Unsupported`] unless `policy` is [`JxlFilterPolicy::Enabled`].
/// - Returns [`ResourceError::Invalid`] if `data` does not carry a `JPEG XL` signature.
/// - Returns [`ResourceError::Codec`] if `JPEG XL` decoding fails or exceeds `options.limit`.
pub fn decode_jxl_pdf_stream_with_options(
    data: &[u8],
    policy: JxlFilterPolicy,
    options: &DecodeOptions,
) -> Result<ImageData, ResourceError> {
    if policy != JxlFilterPolicy::Enabled {
        return Err(ResourceError::Unsupported(
            "/JXLDecode filter is disabled by default; enable JxlFilterPolicy::Enabled to decode",
        ));
    }
    if image::detect(data) != Some(ImageFormat::JpegXl) {
        return Err(ResourceError::Invalid(
            "/JXLDecode stream data does not have a valid JPEG XL signature",
        ));
    }
    let decoded = image::decode_image(data, options)?;
    Ok(decoded)
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<JxlFilterPolicy>();
};

#[cfg(test)]
mod tests {
    use rupdf_codec::CodecError;

    use super::*;

    /// Bare `JPEG XL` codestream signature prefix (`0xFF 0x0A`).
    const JXL_BARE_PREFIX: &[u8] = b"\xff\x0a\x00\x90\x00";

    /// `ISOBMFF` `JPEG XL` container signature prefix.
    const JXL_CONTAINER_PREFIX: &[u8] = b"\x00\x00\x00\x0cJXL \r\n\x87\n\x00\x00\x00\x14ftypjxl ";

    #[test]
    fn default_policy_is_disabled_and_refuses_jxl_streams() {
        assert_eq!(JxlFilterPolicy::default(), JxlFilterPolicy::Disabled);

        let err = decode_jxl_pdf_stream(JXL_BARE_PREFIX, JxlFilterPolicy::default())
            .expect_err("disabled policy must refuse /JXLDecode");
        assert!(matches!(err, ResourceError::Unsupported(_)));
        assert!(
            err.to_string().contains("/JXLDecode"),
            "error message should mention /JXLDecode, got: {err}"
        );

        let container_err = decode_jxl_pdf_stream(JXL_CONTAINER_PREFIX, JxlFilterPolicy::Disabled)
            .expect_err("disabled policy must refuse container JXL too");
        assert!(matches!(container_err, ResourceError::Unsupported(_)));
    }

    #[test]
    fn enabled_policy_rejects_non_jxl_payloads() {
        let pnm = b"P5 1 1 255\n\x80";
        let err = decode_jxl_pdf_stream(pnm, JxlFilterPolicy::Enabled)
            .expect_err("non-JXL payload must be rejected");
        assert!(matches!(err, ResourceError::Invalid(_)));

        let empty_err = decode_jxl_pdf_stream(b"", JxlFilterPolicy::Enabled)
            .expect_err("empty payload must be rejected");
        assert!(matches!(empty_err, ResourceError::Invalid(_)));
    }

    #[test]
    fn enabled_policy_dispatches_jxl_streams_to_codec() {
        let options = DecodeOptions {
            limit: 1 << 16,
            ..DecodeOptions::default()
        };
        let bare_err =
            decode_jxl_pdf_stream_with_options(JXL_BARE_PREFIX, JxlFilterPolicy::Enabled, &options)
                .expect_err("truncated JXL codestream should fail in codec");
        assert!(
            matches!(bare_err, ResourceError::Codec(CodecError::Corrupt(_))),
            "expected codec error after passing policy gate, got: {bare_err:?}"
        );

        let box_err = decode_jxl_pdf_stream_with_options(
            JXL_CONTAINER_PREFIX,
            JxlFilterPolicy::Enabled,
            &options,
        )
        .expect_err("truncated JXL container should fail in codec");
        assert!(
            matches!(box_err, ResourceError::Codec(CodecError::Corrupt(_))),
            "expected codec error for JXL container, got: {box_err:?}"
        );
    }
}
