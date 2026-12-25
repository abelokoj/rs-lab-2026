//! KF8, the form of a Kindle book with XHTML files, style sheets, and fonts.
//!
//! The text is stored in pieces: a skeleton for each file, and fragments that are put into it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rupdf_core::xml::escape_attribute;

use super::index::{Entry, Index};
use super::records::{Records, Resources, u32_at};
use super::tags::{anchor_place, id_at};
use super::{Content, Header};
use crate::ReflowError;
use crate::html::HtmlSource;

/// Most places that links may lead to.
const MAX_TARGETS: usize = 1_000_000;
/// Most flows that an `FDST` table may list.
const MAX_FLOWS: usize = 65_536;

/// `INDX` tags used by the skeleton, fragment, and contents tables.
mod tag {
    /// Absolute byte offset in classic contents.
    pub(super) const OFFSET: u8 = 1;
    /// Number of fragments belonging to a skeleton entry.
    pub(super) const CHUNK_COUNT: u8 = 1;
    /// Skeleton index referenced by a fragment entry.
    pub(super) const FILE_NUMBER: u8 = 4;
    /// Byte position and length pair `[start, length]`, or `[fid, off]` in KF8 contents.
    pub(super) const POSITION: u8 = 6;
}

/// Reads the KF8 part of a book. `first_image` is the record of the first image or font.
pub(super) fn read(
    records: &Records,
    header: &Header,
    first_image: usize,
    limit: usize,
) -> Result<Content, ReflowError> {
    let _ = first_image;
    let raw = header.unpack(records, limit)?;
    let mut flows = split_flows(records, header, &raw);
    let text = if flows.is_empty() {
        raw
    } else {
        std::mem::take(&mut flows[0])
    };
    let fragments = header
        .fragments
        .and_then(|first| Index::read(records, first))
        .unwrap_or_default();
    let skeletons = header
        .skeletons
        .and_then(|first| Index::read(records, first))
        .unwrap_or_default();
    let (files, starts) = assemble(&text, &skeletons, &fragments, limit)?;
    let mut book = Files {
        files,
        starts,
        ids: HashMap::new(),
        anchors: BTreeMap::new(),
    };
    book.add_targets(records, header);
    let toc = header.contents(records, |entry| {
        let position = book.entry_position(entry)?;
        book.link(position)
    });
    let page = header.fixed_page();
    let chapters = (0..book.files.len())
        .map(|number| {
            let html = header.decode(&book.with_anchors(number));
            let html = replace_references(&html, |reference| book.address(reference));
            let mut source = HtmlSource::xhtml(html, file_name(number));
            source.page = page;
            source
        })
        .collect();
    for flow in &mut flows {
        let replaced = {
            let text = String::from_utf8_lossy(flow);
            text.contains("kindle:").then(|| {
                replace_references(&text, |reference| book.address(reference)).into_bytes()
            })
        };
        if let Some(bytes) = replaced {
            *flow = bytes;
        }
    }
    Ok(Content {
        chapters,
        toc,
        flows,
    })
}

/// Splits the unpacked stream into flows using the `FDST` table.
fn split_flows(records: &Records, header: &Header, raw: &[u8]) -> Vec<Vec<u8>> {
    let Some(table) = header.flows.and_then(|at| records.get(at)) else {
        return Vec::new();
    };
    if !table.starts_with(b"FDST") {
        return Vec::new();
    }
    let Some(start_at) = u32_at(table, 4).and_then(|v| usize::try_from(v).ok()) else {
        return Vec::new();
    };
    let Some(count) = u32_at(table, 8).and_then(|v| usize::try_from(v).ok()) else {
        return Vec::new();
    };
    let count = count.min(MAX_FLOWS);
    let mut flows = Vec::with_capacity(count.min(256));
    for index in 0..count {
        let at = start_at.saturating_add(index.saturating_mul(8));
        let Some((begin, end)) = u32_at(table, at).zip(u32_at(table, at.saturating_add(4))) else {
            break;
        };
        let (Ok(begin), Ok(end)) = (usize::try_from(begin), usize::try_from(end)) else {
            flows.push(Vec::new());
            continue;
        };
        let end = end.min(raw.len());
        let slice = if begin <= end { &raw[begin..end] } else { &[] };
        flows.push(slice.to_vec());
    }
    flows
}

/// Location of a fragment inside the assembled files: `(file_index, byte_offset)`.
type FragmentStart = (usize, usize);

/// Assembles KF8 XHTML files from the skeleton and fragment tables, and records where each
/// fragment begins in its assembled file.
fn assemble(
    text: &[u8],
    skeletons: &Index,
    fragments: &Index,
    limit: usize,
) -> Result<(Vec<Vec<u8>>, Vec<FragmentStart>), ReflowError> {
    if skeletons.entries.is_empty() {
        return Ok((vec![text.to_vec()], Vec::new()));
    }

    let mut starts = vec![(0, 0); fragments.entries.len()];
    let mut files = Vec::with_capacity(skeletons.entries.len());
    let mut total_bytes = 0_usize;
    let mut frag_cursor = 0_usize;

    for (file_index, skeleton) in skeletons.entries.iter().enumerate() {
        let skel_start = skeleton.value(tag::POSITION, 0).unwrap_or(0);
        let skel_len = skeleton.value(tag::POSITION, 1).unwrap_or(0);
        let skel_end = skel_start.saturating_add(skel_len).min(text.len());
        let skel_bytes = text.get(skel_start..skel_end).unwrap_or_default();
        let chunk_count = skeleton.value(tag::CHUNK_COUNT, 0).unwrap_or(0);

        // Collect fragments belonging to this skeleton.
        let mut chunks: Vec<(usize, usize, usize, usize)> = Vec::new();
        for _ in 0..chunk_count {
            let Some(frag) = fragments.entries.get(frag_cursor) else {
                break;
            };
            let fid = frag_cursor;
            frag_cursor += 1;
            let raw_insert = parse_decimal(&frag.label).unwrap_or(skel_start);
            let rel_insert = if raw_insert >= skel_start {
                raw_insert - skel_start
            } else {
                raw_insert
            }
            .min(skel_bytes.len());
            let rel_offset = frag.value(tag::POSITION, 0).unwrap_or(0);
            let frag_len = frag.value(tag::POSITION, 1).unwrap_or(0);
            let frag_start = skel_end.saturating_add(rel_offset);
            let frag_end = frag_start.saturating_add(frag_len).min(text.len());
            chunks.push((rel_insert, fid, frag_start, frag_end));
        }

        // Preserve fragment order at equal insertion points.
        chunks.sort_by_key(|&(rel_insert, fid, _, _)| (rel_insert, fid));

        let extra: usize = chunks
            .iter()
            .map(|&(_, _, start, end)| end.saturating_sub(start))
            .sum();
        let expected = skel_bytes.len().saturating_add(extra);
        total_bytes = total_bytes.saturating_add(expected);
        if total_bytes > limit {
            return Err(ReflowError::LimitExceeded("assembled KF8 book"));
        }

        let mut assembled = Vec::with_capacity(expected);
        let mut cursor = 0_usize;
        for (rel_insert, fid, frag_start, frag_end) in chunks {
            if rel_insert > cursor {
                assembled.extend_from_slice(&skel_bytes[cursor..rel_insert]);
                cursor = rel_insert;
            }
            if let Some(slot) = starts.get_mut(fid) {
                *slot = (file_index, assembled.len());
            }
            if frag_start < frag_end
                && let Some(slice) = text.get(frag_start..frag_end)
            {
                assembled.extend_from_slice(slice);
            }
        }
        if cursor < skel_bytes.len() {
            assembled.extend_from_slice(&skel_bytes[cursor..]);
        }
        files.push(assembled);
    }

    // Handle any remaining fragment entries that pointed explicitly to a file via tag 4.
    for (fid, frag) in fragments.entries.iter().enumerate().skip(frag_cursor) {
        let file_index = frag
            .value(tag::FILE_NUMBER, 0)
            .unwrap_or(0)
            .min(files.len().saturating_sub(1));
        if let Some(slot) = starts.get_mut(fid) {
            *slot = (file_index, 0);
        }
    }

    Ok((files, starts))
}

/// Assembled files together with anchor placement for cross-file links and contents.
struct Files {
    files: Vec<Vec<u8>>,
    starts: Vec<FragmentStart>,
    /// Existing or synthetic anchor IDs for each resolved `(file, offset)`.
    ids: HashMap<(usize, usize), String>,
    /// Synthetic anchor IDs to inject into each file, indexed by `(file, byte_offset)`.
    anchors: BTreeMap<usize, BTreeMap<usize, BTreeSet<String>>>,
}

impl Files {
    /// Resolves a `(file, offset)` pair and ensures an anchor exists at that place.
    fn record_target(&mut self, position: (usize, usize)) {
        if self.ids.len() >= MAX_TARGETS || self.ids.contains_key(&position) {
            return;
        }
        let Some(content) = self.files.get(position.0) else {
            return;
        };
        let place = anchor_place(content, position.1);
        if let Some(existing) = id_at(content, place) {
            self.ids.insert(position, existing);
            return;
        }
        let id = format!("pos_{}_{}", position.0, place);
        self.ids.insert(position, id.clone());
        self.anchors
            .entry(position.0)
            .or_default()
            .entry(place)
            .or_default()
            .insert(id);
    }

    /// Scans the table of contents and every `kindle:pos:` reference so anchors are inserted
    /// before decoding.
    fn add_targets(&mut self, records: &Records, header: &Header) {
        if let Some(index) = header
            .contents
            .and_then(|first| Index::read(records, first))
        {
            for entry in &index.entries {
                if let Some(position) = self.entry_position(entry) {
                    self.record_target(position);
                }
            }
        }
        let mut found = Vec::new();
        for file in &self.files {
            let text = String::from_utf8_lossy(file);
            collect_pos_references(&text, &mut found);
        }
        for (fid, off) in found {
            if let Some(position) = self.resolve_pos(fid, off) {
                self.record_target(position);
            }
        }
    }

    /// Converts a `(fid, off)` pair from a `kindle:pos:` URI or NCX entry into `(file, offset)`.
    fn resolve_pos(&self, fid: usize, off: usize) -> Option<(usize, usize)> {
        let (file, base) = if let Some(&start) = self.starts.get(fid) {
            start
        } else if fid < self.files.len() {
            (fid, 0)
        } else {
            return None;
        };
        let length = self.files.get(file)?.len();
        Some((file, base.saturating_add(off).min(length)))
    }

    /// Reads the target position of an NCX `INDX` entry.
    fn entry_position(&self, entry: &Entry) -> Option<(usize, usize)> {
        if let Some((fid, off)) = entry
            .value(tag::POSITION, 0)
            .zip(entry.value(tag::POSITION, 1))
        {
            return self.resolve_pos(fid, off);
        }
        let offset = entry.value(tag::OFFSET, 0)?;
        let length = self.files.first()?.len();
        Some((0, offset.min(length)))
    }

    /// Formats a link address to a recorded `(file, offset)`.
    fn link(&self, position: (usize, usize)) -> Option<String> {
        if position.0 >= self.files.len() {
            return None;
        }
        let path = file_name(position.0);
        match self.ids.get(&position) {
            Some(id) => Some(format!("/{path}#{id}")),
            None => Some(format!("/{path}")),
        }
    }

    /// Copies file `number` with any synthetic `<a id="..."></a>` anchors inserted.
    fn with_anchors(&self, number: usize) -> Vec<u8> {
        let Some(content) = self.files.get(number) else {
            return Vec::new();
        };
        let Some(anchors) = self.anchors.get(&number) else {
            return content.clone();
        };
        let mut out = Vec::with_capacity(content.len() + anchors.len() * 24);
        let mut at = 0_usize;
        for (&place, ids) in anchors {
            let place = place.min(content.len());
            if place > at {
                out.extend_from_slice(&content[at..place]);
                at = place;
            }
            for id in ids {
                out.extend(format!("<a id=\"{}\"></a>", escape_attribute(id)).bytes());
            }
        }
        if at < content.len() {
            out.extend_from_slice(&content[at..]);
        }
        out
    }

    /// Translates a `kindle:` URI into a local archive path or link target.
    fn address(&self, reference: &str) -> Option<String> {
        let rest = reference.strip_prefix("kindle:")?;
        let body = rest.split('?').next().unwrap_or(rest);
        if let Some(code) = body.strip_prefix("embed:") {
            let number = parse_base32(code)?;
            return Some(format!("/{}", Resources::embed_name(number)));
        }
        if let Some(code) = body.strip_prefix("flow:") {
            let number = parse_base32(code)?;
            return Some(format!("/{}", Resources::flow_name(number)));
        }
        if let Some((fid, off)) = parse_kindle_pos(body) {
            return self.resolve_pos(fid, off).and_then(|pos| self.link(pos));
        }
        None
    }
}

fn file_name(number: usize) -> String {
    format!("text/{number}.xhtml")
}

/// Parses an ASCII decimal integer, ignoring leading and trailing whitespace.
fn parse_decimal(bytes: &[u8]) -> Option<usize> {
    std::str::from_utf8(bytes).ok()?.trim().parse().ok()
}

/// Parses a base-32 Kindle identifier (`0-9`, `A-V`, case-insensitive).
fn parse_base32(text: &str) -> Option<usize> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut value = 0_usize;
    for byte in text.bytes() {
        let digit = match byte {
            b'0'..=b'9' => usize::from(byte - b'0'),
            b'A'..=b'V' => usize::from(byte - b'A') + 10,
            b'a'..=b'v' => usize::from(byte - b'a') + 10,
            _ => return None,
        };
        value = value.checked_mul(32)?.checked_add(digit)?;
    }
    Some(value)
}

/// Parses `pos:fid:XXXX:off:YYYY` into `(fid, off)`.
fn parse_kindle_pos(body: &str) -> Option<(usize, usize)> {
    let rest = body.strip_prefix("pos:fid:")?;
    let (fid, off) = rest.split_once(":off:")?;
    let off = off.split([':', '&', '#', '?']).next().unwrap_or(off);
    Some((parse_base32(fid)?, parse_base32(off)?))
}

/// Finds every `kindle:pos:fid:...:off:...` URI inside `text`.
fn collect_pos_references(text: &str, out: &mut Vec<(usize, usize)>) {
    let mut rest = text;
    while let Some(at) = rest.find("kindle:pos:fid:") {
        let tail = &rest[at + "kindle:".len()..];
        let end = tail
            .find(['"', '\'', ')', '>', ' ', '\t', '\r', '\n'])
            .unwrap_or(tail.len());
        if let Some(pair) = parse_kindle_pos(&tail[..end]) {
            out.push(pair);
        }
        rest = &tail[end..];
    }
}

/// Replaces every `kindle:...` URI in HTML attributes or CSS `url(...)` values.
fn replace_references(text: &str, resolve: impl Fn(&str) -> Option<String>) -> String {
    if !text.contains("kindle:") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("kindle:") {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail
            .find(['"', '\'', ')', '>', '<', ' ', '\t', '\r', '\n'])
            .unwrap_or(tail.len());
        let uri = &tail[..end];
        match resolve(uri) {
            Some(replacement) => out.push_str(&escape_attribute(&replacement)),
            None => out.push_str(uri),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::super::index::testing::index;
    use super::super::testing::{database, header};
    use super::*;

    #[test]
    fn base32_and_pos_uris_are_parsed() {
        assert_eq!(parse_base32("0001"), Some(1));
        assert_eq!(parse_base32("0010"), Some(32));
        assert_eq!(parse_base32("000V"), Some(31));
        assert_eq!(parse_base32(""), None);
        assert_eq!(parse_base32("00W0"), None);
        assert_eq!(parse_kindle_pos("pos:fid:0001:off:000A"), Some((1, 10)));
    }

    #[test]
    fn skeletons_fragments_and_flows_are_assembled() {
        let mut fdst = b"FDST".to_vec();
        fdst.extend(12_u32.to_be_bytes());
        fdst.extend(2_u32.to_be_bytes());
        let skel = b"<html><head><link href=\"kindle:flow:0001?mime=text/css\"/></head><body></body></html>";
        let frag = b"<p>Hello <img src=\"kindle:embed:0001?mime=image/png\"/> <a href=\"kindle:pos:fid:0000:off:0000\">top</a></p>";
        let css = b"body { background: url(kindle:embed:0002?mime=image/jpeg); }";
        let flow0_len = (skel.len() + frag.len()) as u32;
        let total_len = flow0_len + css.len() as u32;
        fdst.extend(0_u32.to_be_bytes());
        fdst.extend(flow0_len.to_be_bytes());
        fdst.extend(flow0_len.to_be_bytes());
        fdst.extend(total_len.to_be_bytes());

        let mut raw = Vec::new();
        raw.extend_from_slice(skel);
        raw.extend_from_slice(frag);
        raw.extend_from_slice(css);

        let body_end = skel
            .windows(7)
            .position(|w| w == b"</body>")
            .expect("body close");
        let insert_label = format!("{body_end:010}");
        let frag_records = index(
            &[(tag::FILE_NUMBER, 1), (tag::POSITION, 2)],
            &[(insert_label.as_bytes(), &[0, 0, frag.len() as u32])],
            &[],
        );
        let skel_records = index(
            &[(tag::CHUNK_COUNT, 1), (tag::POSITION, 2)],
            &[(b"SKEL000000", &[1, 0, skel.len() as u32])],
            &[],
        );

        // Record layout: 0=header, 1=text, 2=FDST, 3..=4=FRAG, 5..=6=SKEL.
        let head = header(
            1,
            &[
                (36, 8),  // KF8 version
                (192, 2), // FDST
                (248, 3), // FRAG
                (252, 5), // SKEL
            ],
            &[],
        );
        let mut all = vec![head, raw, fdst];
        all.extend(frag_records);
        all.extend(skel_records);
        let file = database(&all);
        let records = Records::parse(file).expect("valid database");
        let parsed = Header::read(&records, 0).expect("valid header");

        let content = read(&records, &parsed, all.len(), 1_000_000).expect("readable KF8");
        assert_eq!(content.chapters.len(), 1);
        let html = &content.chapters[0].html;
        assert!(html.contains("/flow/1"), "{html}");
        assert!(html.contains("/embed/1"), "{html}");
        assert!(html.contains("/text/0.xhtml#pos_0_"), "{html}");
        assert!(html.contains("<p>Hello "), "{html}");
        let css_flow = String::from_utf8_lossy(&content.flows[1]);
        assert!(css_flow.contains("/embed/2"), "{css_flow}");
    }
}
