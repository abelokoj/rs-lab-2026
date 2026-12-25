//! References between files: relative paths, percent signs, and data URIs.

use rupdf_core::archive::normalize_name;

/// Replaces `%41` and the like. Invalid UTF-8 becomes the replacement character.
pub(crate) fn percent_decode(text: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(text)).into_owned()
}

fn percent_decode_bytes(text: &str) -> Vec<u8> {
    let digit = |byte: Option<&u8>| {
        let value = char::from(*byte?).to_digit(16)?;
        u8::try_from(value).ok()
    };
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        match (
            byte,
            digit(bytes.get(index + 1)),
            digit(bytes.get(index + 2)),
        ) {
            (b'%', Some(high), Some(low)) => {
                out.push(high << 4 | low);
                index += 3;
            }
            _ => {
                out.push(byte);
                index += 1;
            }
        }
    }
    out
}

/// Returns whether a reference names a protocol, as in `https:` or `data:`.
pub(crate) fn has_scheme(reference: &str) -> bool {
    reference.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Splits a reference into the file and the place inside it.
pub(crate) fn split_fragment(reference: &str) -> (&str, Option<&str>) {
    match reference.split_once('#') {
        Some((file, fragment)) => (file, Some(fragment)),
        None => (reference, None),
    }
}

/// Finds the path of a file that is referred to from the file `base`.
///
/// Returns `None` for references that leave the document, such as web addresses. The fragment and
/// the query are left out.
pub(crate) fn resolve(base: &str, reference: &str) -> Option<String> {
    let (file, _) = split_fragment(reference.trim());
    let file = file.split('?').next().unwrap_or_default();
    if has_scheme(file) || file.starts_with("//") {
        return None;
    }
    if file.is_empty() {
        return Some(normalize_name(base));
    }
    let file = percent_decode(file);
    if file.starts_with('/') {
        return Some(normalize_name(&file));
    }
    let folder = base.rsplit_once('/').map_or("", |(folder, _)| folder);
    Some(normalize_name(&format!("{folder}/{file}")))
}

/// Returns the contents of a `data:` URI, or `None` if it is not one.
pub(crate) fn data_uri(reference: &str) -> Option<Vec<u8>> {
    let reference = reference.trim();
    let scheme = reference.get(..5)?;
    if !scheme.eq_ignore_ascii_case("data:") {
        return None;
    }
    let (header, body) = reference.get(5..)?.split_once(',')?;
    let body = percent_decode_bytes(body);
    let is_base64 = header
        .rsplit(';')
        .next()
        .is_some_and(|last| last.trim().eq_ignore_ascii_case("base64"));
    Some(if is_base64 { base64(&body) } else { body })
}

/// Decodes base 64, in the usual or the URL alphabet, and skips everything else.
fn base64(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    let mut bits = 0_u32;
    let mut count = 0;
    for &byte in text {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_uris_are_decoded() {
        let decode = |uri| data_uri(uri).map(|data| String::from_utf8_lossy(&data).into_owned());
        assert_eq!(decode("data:;base64,SGVs bG8=").as_deref(), Some("Hello"));
        assert_eq!(
            decode("data:image/svg+xml,%3Csvg/>").as_deref(),
            Some("<svg/>")
        );
        assert_eq!(
            decode("DATA:text/plain;charset=x,a%2").as_deref(),
            Some("a%2")
        );
        assert_eq!(decode("image.png"), None);
        assert_eq!(decode("äöü"), None);
    }

    #[test]
    fn references_stay_inside_the_document() {
        let resolve = |reference| resolve("a/b/page.svg", reference);
        assert_eq!(resolve("c%20d.png?x#y").as_deref(), Some("a/b/c d.png"));
        assert_eq!(resolve("../../../e.png").as_deref(), Some("e.png"));
        assert_eq!(resolve("/f.png").as_deref(), Some("f.png"));
        assert_eq!(resolve("#here").as_deref(), Some("a/b/page.svg"));
        assert_eq!(resolve("https://example.org/f.png"), None);
        assert_eq!(resolve("//example.org/f.png"), None);
    }
}
