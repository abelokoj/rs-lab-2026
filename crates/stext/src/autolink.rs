//! Automatic detection of web `URL`s and email addresses in extracted page text.
//!
//! [`detect_web_links`] scans [`FlatText`](crate::FlatText) across line breaks, rejoins
//! hyphen- and line-wrapped `URL`s, trims trailing sentence punctuation, normalizes `www.` and
//! email addresses into canonical `https://` and `mailto:` `URI`s, and maps exact character
//! ranges back to page-space [`Quad`]s.

use std::cmp::Reverse;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use rupdf_core::Quad;

use crate::{FlattenOptions, TextPage};

/// Maximum consecutive wrapped lines joined into one `URL`.
const MAX_WRAP_LINES: usize = 16;

/// Category of a link detected by [`detect_web_links`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WebLinkKind {
    /// Explicit `http://` or `https://` `URL`.
    HttpUrl,
    /// Email address (normalized to `mailto:`).
    Email,
    /// Bare `www.` web address (normalized to `https://`).
    WwwUrl,
}

/// A web `URL` or email address found on a [`TextPage`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DetectedWebLink {
    /// Normalized target `URI` (`http://...`, `https://...`, or `mailto:...`).
    pub uri: String,
    /// Visible matched text, with line-wrap breaks rejoined cleanly.
    pub display_text: String,
    /// Kind of web link detected.
    pub kind: WebLinkKind,
    /// 0-based page index supplied by the caller.
    pub page: usize,
    /// Page-space quadrilaterals covering the matched text (one per spanned line).
    pub quads: Vec<Quad>,
    /// Character range into [`TextPage::chars`].
    pub char_range: Range<usize>,
}

static HTTP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bhttps?://[^\s<>"'\x00-\x1F]+"#).expect("valid http url regex")
});

static WWW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bwww\.[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*(?::\d+)?(?:/[^\s<>"'\x00-\x1F]*)?"#)
        .expect("valid www url regex")
});

static EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:mailto:)?[A-Za-z0-9._%+\-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+")
        .expect("valid email regex")
});

struct RawCandidate {
    byte_range: Range<usize>,
    kind: WebLinkKind,
    display_text: String,
    uri: String,
}

/// Scans `page` for `http://` / `https://` `URL`s, `www.` addresses, and email addresses.
///
/// Line-wrapped `URL`s within the same paragraph are rejoined across line breaks, trailing
/// sentence punctuation (`.,;:!?)`) is trimmed while respecting balanced parentheses inside
/// `URL`s, and every match is mapped to its exact character range and page-space [`Quad`]s.
#[must_use]
pub fn detect_web_links(page: &TextPage, page_index: usize) -> Vec<DetectedWebLink> {
    if page.chars().is_empty() {
        return Vec::new();
    }
    let flat = page.flatten(&FlattenOptions {
        keep_lines: true,
        keep_paragraphs: true,
        keep_hyphens: true,
    });
    let text = flat.as_str();
    if text.is_empty() {
        return Vec::new();
    }

    let mut candidates: Vec<RawCandidate> = Vec::new();

    // 1. Explicit http:// and https:// URLs (highest priority).
    let mut occupied: Vec<Range<usize>> = Vec::new();
    for m in HTTP_RE.find_iter(text) {
        if overlaps_any(&occupied, m.start()..m.end()) {
            continue;
        }
        let extended_end = extend_wrapped_url(text, m.start(), m.end());
        let trimmed_end = trim_trailing_punctuation(text, m.start(), extended_end);
        if trimmed_end <= m.start() {
            continue;
        }
        let display = rejoin_wrapped_text(&text[m.start()..trimmed_end]);
        if !is_valid_http_url(&display) {
            continue;
        }
        let uri = normalize_http_scheme(&display);
        let range = m.start()..trimmed_end;
        occupied.push(range.clone());
        candidates.push(RawCandidate {
            byte_range: range,
            kind: WebLinkKind::HttpUrl,
            display_text: display,
            uri,
        });
    }

    // 2. Bare www. URLs (normalized to https://).
    for m in WWW_RE.find_iter(text) {
        if overlaps_any(&occupied, m.start()..m.end()) {
            continue;
        }
        if is_preceded_by_url_context(text, m.start()) {
            continue;
        }
        let extended_end = extend_wrapped_url(text, m.start(), m.end());
        let trimmed_end = trim_trailing_punctuation(text, m.start(), extended_end);
        if trimmed_end <= m.start() {
            continue;
        }
        let display = rejoin_wrapped_text(&text[m.start()..trimmed_end]);
        if !is_valid_www_url(&display) {
            continue;
        }
        let uri = format!("https://{display}");
        let range = m.start()..trimmed_end;
        occupied.push(range.clone());
        candidates.push(RawCandidate {
            byte_range: range,
            kind: WebLinkKind::WwwUrl,
            display_text: display,
            uri,
        });
    }

    // 3. Email addresses (normalized to mailto:).
    for m in EMAIL_RE.find_iter(text) {
        if overlaps_any(&occupied, m.start()..m.end()) {
            continue;
        }
        if is_preceded_by_scheme_or_ident(text, m.start()) {
            continue;
        }
        let trimmed_end = trim_trailing_punctuation(text, m.start(), m.end());
        if trimmed_end <= m.start() {
            continue;
        }
        let display = rejoin_wrapped_text(&text[m.start()..trimmed_end]);
        let email_part = strip_mailto_prefix(&display);
        if !is_valid_email(email_part) {
            continue;
        }
        let uri = format!("mailto:{email_part}");
        let range = m.start()..trimmed_end;
        occupied.push(range.clone());
        candidates.push(RawCandidate {
            byte_range: range,
            kind: WebLinkKind::Email,
            display_text: display,
            uri,
        });
    }

    candidates.sort_by_key(|c| (c.byte_range.start, Reverse(c.byte_range.end)));

    let mut out = Vec::with_capacity(candidates.len());
    let mut last_char_end = 0_usize;
    for candidate in candidates {
        let chars_u32 = flat.chars(candidate.byte_range);
        if chars_u32.is_empty() {
            continue;
        }
        let char_range = (chars_u32.start as usize)..(chars_u32.end as usize);
        if char_range.start < last_char_end {
            continue;
        }
        let quads = page.quads(chars_u32);
        if quads.is_empty() {
            continue;
        }
        last_char_end = char_range.end;
        out.push(DetectedWebLink {
            uri: candidate.uri,
            display_text: candidate.display_text,
            kind: candidate.kind,
            page: page_index,
            quads,
            char_range,
        });
    }

    out
}

fn overlaps_any(occupied: &[Range<usize>], candidate: Range<usize>) -> bool {
    occupied
        .iter()
        .any(|existing| candidate.start < existing.end && existing.start < candidate.end)
}

fn is_preceded_by_url_context(text: &str, start: usize) -> bool {
    let before = &text[..start];
    before.ends_with("://") || before.ends_with('@') || before.ends_with('.')
}

fn is_preceded_by_scheme_or_ident(text: &str, start: usize) -> bool {
    let before = &text[..start];
    if before.ends_with("://") {
        return true;
    }
    before
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '%'))
}

fn extend_wrapped_url(text: &str, start: usize, mut end: usize) -> usize {
    for _ in 0..MAX_WRAP_LINES {
        let rest = &text[end..];
        let Some(after_nl) = rest.strip_prefix('\n') else {
            break;
        };
        // Never join across a paragraph break (`\n\n`) or leading indentation/whitespace.
        if after_nl.is_empty()
            || after_nl.starts_with('\n')
            || after_nl
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || c.is_control())
        {
            break;
        }
        let token_len = after_nl
            .find(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '\'')
            })
            .unwrap_or(after_nl.len());
        if token_len == 0 {
            break;
        }
        let next_token = &after_nl[..token_len];
        if starts_new_link(next_token) {
            break;
        }
        let current = &text[start..end];
        if !should_join_line(current, next_token) {
            break;
        }
        end += 1 + token_len;
    }
    end
}

fn starts_new_link(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("www.")
}

fn should_join_line(current: &str, next_token: &str) -> bool {
    let Some(last_ch) = current.chars().next_back() else {
        return false;
    };
    let Some(first_next) = next_token.chars().next() else {
        return false;
    };

    // Soft hyphen always indicates an explicit line-wrap continuation.
    if last_ch == '\u{00AD}' {
        return true;
    }
    // Structural URL separator at the end of the line.
    if matches!(
        last_ch,
        '/' | '-' | '_' | '?' | '&' | '=' | '#' | '%' | '+' | '~' | '@'
    ) {
        return true;
    }
    // Colon at EOL continues only into a port number or path.
    if last_ch == ':' {
        return first_next.is_ascii_digit() || first_next == '/';
    }
    // Trailing dot continues only when the next token looks like a domain/file suffix (not a new
    // capitalized sentence).
    if last_ch == '.' {
        let has_host_dot = after_scheme(current).contains('.');
        let looks_like_label = first_next.is_ascii_lowercase() || first_next.is_ascii_digit();
        return !has_host_dot || (looks_like_label && looks_like_url_continuation(next_token));
    }
    // Next line explicitly begins with a URL path/query/fragment delimiter.
    if matches!(first_next, '/' | '?' | '&' | '#' | '=' | '%') {
        return true;
    }
    // Mid-path wrap without a hyphen: join when already inside a path and the next token carries
    // URL structure (slashes, query/fragment markers, percent-encoding, or web extensions).
    let is_sentence_punct = matches!(last_ch, ',' | ';' | '!' | '?' | ')' | ']' | '}');
    if !is_sentence_punct
        && after_scheme(current).contains('/')
        && looks_like_url_continuation(next_token)
    {
        return true;
    }
    false
}

fn after_scheme(url: &str) -> &str {
    match url.find("://") {
        Some(pos) => &url[pos + 3..],
        None => url,
    }
}

fn looks_like_url_continuation(token: &str) -> bool {
    if token
        .chars()
        .any(|c| matches!(c, '/' | '?' | '=' | '&' | '#' | '%' | '_' | '~'))
    {
        return true;
    }
    let lower = token
        .trim_end_matches(['.', ',', ';', ':', '!', '?', ')'])
        .to_ascii_lowercase();
    [
        ".html", ".htm", ".pdf", ".php", ".asp", ".aspx", ".jsp", ".json", ".xml", ".md", ".txt",
        ".org", ".com", ".net", ".edu", ".gov", ".io", ".dev",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn trim_trailing_punctuation(text: &str, start: usize, mut end: usize) -> usize {
    loop {
        let slice = &text[start..end];
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        let trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '>' | '\n' | '\r' | ' ' => true,
            ')' => count_char(slice, ')') > count_char(slice, '('),
            ']' => count_char(slice, ']') > count_char(slice, '['),
            '}' => count_char(slice, '}') > count_char(slice, '{'),
            _ => false,
        };
        if trim {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn count_char(s: &str, target: char) -> usize {
    s.chars().filter(|&c| c == target).count()
}

fn rejoin_wrapped_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut lines = raw.split('\n').peekable();
    while let Some(part) = lines.next() {
        let has_more = lines.peek().is_some();
        if has_more && let Some(stripped) = part.strip_suffix('\u{00AD}') {
            out.push_str(stripped);
        } else {
            out.push_str(part);
        }
    }
    out
}

fn normalize_http_scheme(url: &str) -> String {
    if let Some(pos) = url.find("://") {
        let mut out = String::with_capacity(url.len());
        out.push_str(&url[..pos].to_ascii_lowercase());
        out.push_str(&url[pos..]);
        out
    } else {
        url.to_owned()
    }
}

fn strip_mailto_prefix(text: &str) -> &str {
    if text
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
    {
        &text[7..]
    } else {
        text
    }
}

fn is_valid_http_url(url: &str) -> bool {
    let rest = after_scheme(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    !host.is_empty() && !host.starts_with('.') && !host.ends_with('.')
}

fn is_valid_www_url(url: &str) -> bool {
    let host_port = url.split(['/', '?', '#']).next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() >= 3
        && labels.iter().all(|label| !label.is_empty())
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
}

fn is_valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    labels.len() >= 2
        && labels
            .iter()
            .all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-'))
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<WebLinkKind>();
    assert_shared::<DetectedWebLink>();
};

#[cfg(test)]
mod tests {
    use rupdf_core::{ColorRgba8, Point, Rect};
    use rupdf_font::WritingMode;

    use super::*;
    use crate::{Block, BlockContent, FontId, Line, Style, TextBlock, TextChar, TextRole};

    /// Builds a synthetic `TextPage` from `(text, starts_block)` line tuples.
    fn make_page(lines_spec: &[(&str, bool)]) -> TextPage {
        let mut chars = Vec::new();
        let mut lines = Vec::new();
        let size = 12.0_f32;
        let advance = 7.0_f32;
        for (line_idx, &(line_text, starts_block)) in lines_spec.iter().enumerate() {
            let start = chars.len() as u32;
            let y = 30.0 + (line_idx as f32) * 16.0;
            let mut x = 20.0;
            for ch in line_text.chars() {
                let rect = Rect::new(x, y - 10.0, x + advance, y + 2.0);
                chars.push(TextChar {
                    c: ch,
                    origin: Point::new(x, y),
                    quad: Quad::from_rect(rect),
                    size,
                    color: ColorRgba8::BLACK,
                    style: Style::default(),
                    bidi_level: 0,
                    font: FontId(0),
                    language: None,
                    structure: None,
                });
                x += advance;
            }
            let end = chars.len() as u32;
            lines.push(Line {
                chars: start..end,
                bbox: Rect::new(20.0, y - 10.0, x, y + 2.0),
                direction: Point::new(1.0, 0.0),
                writing_mode: WritingMode::Horizontal,
                size,
                starts_block,
                is_joined: false,
            });
        }
        let block = Block {
            bbox: Rect::new(0.0, 0.0, 600.0, 800.0),
            content: BlockContent::Text(TextBlock {
                lines: 0..(lines.len() as u32),
                role: TextRole::Body,
            }),
        };
        TextPage {
            bounds: Rect::new(0.0, 0.0, 600.0, 800.0),
            blocks: vec![block],
            lines,
            chars,
            ..TextPage::default()
        }
    }

    #[test]
    fn detects_http_https_www_and_email_links_with_normalization() {
        let page = make_page(&[(
            "See https://example.com/docs, http://test.org:8080/a?b=1, www.rust-lang.org/learn, and dev+ops@example.co.uk.",
            true,
        )]);
        let links = detect_web_links(&page, 3);
        assert_eq!(links.len(), 4);

        assert_eq!(links[0].kind, WebLinkKind::HttpUrl);
        assert_eq!(links[0].uri, "https://example.com/docs");
        assert_eq!(links[0].page, 3);
        assert_eq!(links[0].quads.len(), 1);

        assert_eq!(links[1].kind, WebLinkKind::HttpUrl);
        assert_eq!(links[1].uri, "http://test.org:8080/a?b=1");

        assert_eq!(links[2].kind, WebLinkKind::WwwUrl);
        assert_eq!(links[2].display_text, "www.rust-lang.org/learn");
        assert_eq!(links[2].uri, "https://www.rust-lang.org/learn");

        assert_eq!(links[3].kind, WebLinkKind::Email);
        assert_eq!(links[3].display_text, "dev+ops@example.co.uk");
        assert_eq!(links[3].uri, "mailto:dev+ops@example.co.uk");
    }

    #[test]
    fn trims_trailing_sentence_punctuation_while_preserving_balanced_parens() {
        let page = make_page(&[
            (
                "(Check https://en.wikipedia.org/wiki/Rust_(programming_language)).",
                true,
            ),
            (
                "Contact info@example.org; or visit www.example.com!?",
                false,
            ),
        ]);
        let links = detect_web_links(&page, 0);
        assert_eq!(links.len(), 3);
        assert_eq!(
            links[0].uri,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(links[1].uri, "mailto:info@example.org");
        assert_eq!(links[2].uri, "https://www.example.com");
    }

    #[test]
    fn rejoins_line_wrapped_and_hyphen_wrapped_urls_with_multi_line_quads() {
        let page = make_page(&[
            ("Read https://example.com/very/long/", true),
            ("path/guide.html for details.", false),
            ("Also see www.rust-", false),
            ("lang.org/tools today.", false),
            ("Soft wrap https://example.com/doc\u{00AD}", false),
            ("ument.pdf done.", false),
        ]);
        let links = detect_web_links(&page, 1);
        assert_eq!(links.len(), 3);

        assert_eq!(
            links[0].uri,
            "https://example.com/very/long/path/guide.html"
        );
        assert_eq!(links[0].quads.len(), 2);

        assert_eq!(links[1].kind, WebLinkKind::WwwUrl);
        assert_eq!(links[1].uri, "https://www.rust-lang.org/tools");
        assert_eq!(links[1].quads.len(), 2);

        assert_eq!(links[2].uri, "https://example.com/document.pdf");
        assert_eq!(links[2].quads.len(), 2);

        // Verify character range maps back cleanly to the first character of the link.
        assert_eq!(page.chars()[links[0].char_range.start].c, 'h');
        assert_eq!(page.chars()[links[0].char_range.end - 1].c, 'l');
    }

    #[test]
    fn does_not_merge_across_paragraph_breaks_or_sentence_ends() {
        let page = make_page(&[
            ("Visit https://example.com.", true),
            ("Next sentence here.", false),
            ("Broken https://example.com/", false),
            ("NewParagraphBlock", true),
        ]);
        let links = detect_web_links(&page, 0);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].uri, "https://example.com");
        assert_eq!(links[0].quads.len(), 1);
        assert_eq!(links[1].uri, "https://example.com/");
        assert_eq!(links[1].quads.len(), 1);
    }

    #[test]
    fn does_not_duplicate_www_or_email_inside_http_url() {
        let page = make_page(&[("https://www.example.com/user@domain", true)]);
        let links = detect_web_links(&page, 0);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].kind, WebLinkKind::HttpUrl);
        assert_eq!(links[0].uri, "https://www.example.com/user@domain");
    }
}
