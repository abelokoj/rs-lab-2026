//! Reading and changing the tags of HTML that is still bytes, because links are positions in it.

/// How far a tag is searched backward from a place inside it.
const MAX_TAG: usize = 4096;

/// A tag in a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Tag<'t> {
    pub(super) start: usize,
    pub(super) end: usize,
    /// The bytes from `<` to `>`.
    pub(super) bytes: &'t [u8],
}

impl<'t> Tag<'t> {
    pub(super) fn is_closing(&self) -> bool {
        self.bytes.get(1) == Some(&b'/')
    }

    /// Returns the name in lower case; comments and declarations have none.
    pub(super) fn name(&self) -> String {
        let name = self.bytes.get(1..).unwrap_or_default();
        let name = name.strip_prefix(b"/").unwrap_or(name);
        let end = name
            .iter()
            .position(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b':' | b'-' | b'_'))
            .unwrap_or(name.len());
        String::from_utf8_lossy(&name[..end]).to_ascii_lowercase()
    }

    /// Returns the attributes with their names in lower case. Values are as written.
    pub(super) fn attributes(&self) -> Vec<(String, &'t [u8])> {
        let mut found = Vec::new();
        let mut rest = self.bytes.get(1 + self.name().len()..).unwrap_or_default();
        loop {
            let skipped = rest
                .iter()
                .position(|byte| !byte.is_ascii_whitespace() && !matches!(byte, b'/' | b'>'));
            let Some(skipped) = skipped else {
                return found;
            };
            rest = &rest[skipped..];
            let end = rest
                .iter()
                .position(|byte| byte.is_ascii_whitespace() || matches!(byte, b'=' | b'>' | b'/'))
                .unwrap_or(rest.len());
            // An equals sign without a name would stop the search.
            let name = String::from_utf8_lossy(&rest[..end]).to_ascii_lowercase();
            rest = rest[end..].trim_ascii_start();
            let Some(after) = rest.strip_prefix(b"=") else {
                found.push((name, &[][..]));
                continue;
            };
            rest = after.trim_ascii_start();
            let value;
            match rest.first() {
                Some(quote @ (b'"' | b'\'')) => {
                    let inner = &rest[1..];
                    let end = inner.iter().position(|byte| byte == quote);
                    let end = end.unwrap_or(inner.len());
                    value = &inner[..end];
                    rest = inner.get(end + 1..).unwrap_or_default();
                }
                _ => {
                    let end = rest
                        .iter()
                        .position(|byte| byte.is_ascii_whitespace() || *byte == b'>')
                        .unwrap_or(rest.len());
                    value = &rest[..end];
                    rest = &rest[end..];
                }
            }
            if !name.is_empty() {
                found.push((name, value));
            }
        }
    }
}

/// Returns the first tag that starts at `from` or later.
pub(super) fn next_tag(text: &[u8], from: usize) -> Option<Tag<'_>> {
    let mut start = from;
    loop {
        let rest = text.get(start..)?;
        start += rest.iter().position(|&byte| byte == b'<')?;
        // A sign without a name after it is text.
        match text.get(start + 1) {
            Some(byte) if byte.is_ascii_alphabetic() || matches!(byte, b'/' | b'!' | b'?') => break,
            _ => start += 1,
        }
    }
    let rest = &text[start..];
    let length = if rest.starts_with(b"<!--") {
        rest.windows(3)
            .position(|end| end == b"-->")
            .map(|end| end + 3)
    } else {
        let mut quote = None;
        rest.iter()
            .position(|&byte| {
                match (quote, byte) {
                    (None, b'>') => return true,
                    (None, b'"' | b'\'') => quote = Some(byte),
                    (Some(open), _) if open == byte => quote = None,
                    _ => {}
                }
                false
            })
            // A quote that never ends does not hide the rest of the text.
            .or_else(|| rest.iter().position(|&byte| byte == b'>'))
            .map(|end| end + 1)
    };
    let end = start + length.unwrap_or(rest.len());
    Some(Tag {
        start,
        end,
        bytes: &text[start..end],
    })
}

/// Finds the place where an anchor for a position can go: not inside a tag or a character.
pub(super) fn anchor_place(text: &[u8], position: usize) -> usize {
    let mut place = position.min(text.len());
    let before = place.saturating_sub(MAX_TAG);
    let last = text[before..place]
        .iter()
        .rposition(|byte| matches!(byte, b'<' | b'>'))
        .map(|at| at + before);
    if let Some(at) = last.filter(|&at| text[at] == b'<') {
        return at;
    }
    while place > 0 && text.get(place).is_some_and(|byte| byte & 0xC0 == 0x80) {
        place -= 1;
    }
    place
}

/// Returns the `id` of the tag at a place, if there is one.
pub(super) fn id_at(text: &[u8], place: usize) -> Option<String> {
    if text.get(place) != Some(&b'<') {
        return None;
    }
    let tag = next_tag(text, place).filter(|tag| tag.start == place)?;
    let attributes = tag.attributes();
    let (_, id) = attributes.iter().find(|(name, _)| name == "id")?;
    let id = std::str::from_utf8(id).ok()?;
    (!id.is_empty()).then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_found_and_taken_apart() {
        let text = b"a < b <A HREF='x>y' b=1 c>t</a><!-- <p> --><br/>";
        let tag = next_tag(text, 0).expect("a tag");
        assert_eq!((tag.start, tag.name().as_str()), (6, "a"));
        let attributes = tag.attributes();
        assert_eq!(attributes[0], ("href".to_owned(), &b"x>y"[..]));
        assert_eq!(attributes[1].1, b"1");
        assert_eq!(attributes[2].0, "c");
        let tag = next_tag(text, tag.end).expect("the closing tag");
        assert!(tag.is_closing());
        let comment = next_tag(text, tag.end).expect("a comment");
        assert_eq!(comment.name(), "");
        let tag = next_tag(text, comment.end).expect("the last tag");
        assert_eq!((tag.name().as_str(), tag.attributes().len()), ("br", 0));
        assert_eq!(next_tag(text, tag.end), None);
    }

    #[test]
    fn unfinished_tags_end_with_the_text() {
        let text = b"<p a=\"x> y";
        let tag = next_tag(text, 0).expect("a tag");
        assert_eq!(tag.bytes, b"<p a=\"x>");
        assert_eq!(next_tag(b"<p", 0).expect("a tag").end, 2);
        assert!(next_tag(b"<p =", 0).expect("a tag").attributes().is_empty());
    }

    #[test]
    fn anchors_stay_out_of_tags() {
        let text = "<p id=\"x\">\u{e9}t".as_bytes();
        assert_eq!(anchor_place(text, 4), 0);
        assert_eq!(anchor_place(text, 0), 0);
        assert_eq!(anchor_place(text, 11), 10);
        assert_eq!(anchor_place(text, 999), text.len());
        assert_eq!(id_at(text, 0).as_deref(), Some("x"));
        assert_eq!(id_at(text, 10), None);
    }
}
