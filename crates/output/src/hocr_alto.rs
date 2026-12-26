//! `TSV` word tables, `-bbox-layout` `XHTML` (`E-34`), `hOCR` 1.2, and `ALTO` v4.4 `XML` (`E-35`)
//! writers over extracted [`TextPage`] structures.

use std::io::Write;
use std::ops::Range;

use rupdf_core::Rect;
use rupdf_core::number::format_real_f32;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_stext::{Block, BlockContent, Line, Style, TextPage};

use crate::OutputError;

/// Writes a `Poppler`/`Tesseract`-compatible tab-separated word layout table (`E-34`).
///
/// Emits header
/// `level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext`
/// followed by hierarchical rows (`1`=page, `2`=block, `3`=paragraph, `4`=line, `5`=word).
///
/// # Errors
///
/// Returns [`OutputError::Io`] if writing to `out` fails.
pub fn write_tsv_words(pages: &[TextPage], out: &mut impl Write) -> Result<(), OutputError> {
    out.write_all(
        b"level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n",
    )?;

    for (page_idx, page) in pages.iter().enumerate() {
        let page_num = page_idx + 1;
        let bounds = page.bounds();
        writeln!(
            out,
            "1\t{page_num}\t0\t0\t0\t0\t{}\t{}\t{}\t{}\t-1\t",
            format_real_f32(bounds.x0),
            format_real_f32(bounds.y0),
            format_real_f32(bounds.width()),
            format_real_f32(bounds.height()),
        )?;

        let text_blocks = collect_leaf_text_blocks(page);
        for (block_idx, (block_box, line_range)) in text_blocks.iter().enumerate() {
            let block_num = block_idx + 1;
            let par_num = 1_usize;
            writeln!(
                out,
                "2\t{page_num}\t{block_num}\t0\t0\t0\t{}\t{}\t{}\t{}\t-1\t",
                format_real_f32(block_box.x0),
                format_real_f32(block_box.y0),
                format_real_f32(block_box.width()),
                format_real_f32(block_box.height()),
            )?;
            writeln!(
                out,
                "3\t{page_num}\t{block_num}\t{par_num}\t0\t0\t{}\t{}\t{}\t{}\t-1\t",
                format_real_f32(block_box.x0),
                format_real_f32(block_box.y0),
                format_real_f32(block_box.width()),
                format_real_f32(block_box.height()),
            )?;

            let lines = page
                .lines()
                .get(line_range.start as usize..line_range.end as usize)
                .unwrap_or_default();
            for (line_idx, line) in lines.iter().enumerate() {
                let line_num = line_idx + 1;
                writeln!(
                    out,
                    "4\t{page_num}\t{block_num}\t{par_num}\t{line_num}\t0\t{}\t{}\t{}\t{}\t-1\t",
                    format_real_f32(line.bbox.x0),
                    format_real_f32(line.bbox.y0),
                    format_real_f32(line.bbox.width()),
                    format_real_f32(line.bbox.height()),
                )?;

                for (word_idx, word_range) in page.words(line).enumerate() {
                    let word_num = word_idx + 1;
                    let (wbox, wtext, conf) = word_metrics(page, &word_range);
                    let clean_text: String = wtext
                        .chars()
                        .map(|c| {
                            if matches!(c, '\t' | '\r' | '\n') {
                                ' '
                            } else {
                                c
                            }
                        })
                        .collect();
                    writeln!(
                        out,
                        "5\t{page_num}\t{block_num}\t{par_num}\t{line_num}\t{word_num}\t{}\t{}\t{}\t{}\t{conf}\t{clean_text}",
                        format_real_f32(wbox.x0),
                        format_real_f32(wbox.y0),
                        format_real_f32(wbox.width()),
                        format_real_f32(wbox.height()),
                    )?;
                }
            }
        }
    }

    Ok(())
}

/// Writes `Poppler` `-bbox-layout` compatible `XHTML` (`E-34`) containing `<doc>`, `<page>`,
/// `<flow>`, `<block>`, `<line>`, and `<word xMin yMin xMax yMax>` elements.
///
/// # Errors
///
/// Returns [`OutputError::Io`] if writing to `out` fails.
pub fn write_bbox_layout_xhtml(
    pages: &[TextPage],
    out: &mut impl Write,
) -> Result<(), OutputError> {
    out.write_all(
        b"<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \
          \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\">\n\
          <html xmlns=\"http://www.w3.org/1999/xhtml\">\n\
          <head>\n\
          <title></title>\n\
          </head>\n\
          <body>\n\
          <doc>\n",
    )?;

    for page in pages {
        let bounds = page.bounds();
        writeln!(
            out,
            "  <page width=\"{}\" height=\"{}\">",
            format_real_f32(bounds.width()),
            format_real_f32(bounds.height()),
        )?;
        out.write_all(b"    <flow>\n")?;

        for (block_box, line_range) in collect_leaf_text_blocks(page) {
            writeln!(
                out,
                "      <block xMin=\"{}\" yMin=\"{}\" xMax=\"{}\" yMax=\"{}\">",
                format_real_f32(block_box.x0),
                format_real_f32(block_box.y0),
                format_real_f32(block_box.x1),
                format_real_f32(block_box.y1),
            )?;
            let lines = page
                .lines()
                .get(line_range.start as usize..line_range.end as usize)
                .unwrap_or_default();
            for line in lines {
                writeln!(
                    out,
                    "        <line xMin=\"{}\" yMin=\"{}\" xMax=\"{}\" yMax=\"{}\">",
                    format_real_f32(line.bbox.x0),
                    format_real_f32(line.bbox.y0),
                    format_real_f32(line.bbox.x1),
                    format_real_f32(line.bbox.y1),
                )?;
                for word_range in page.words(line) {
                    let (wbox, wtext, _) = word_metrics(page, &word_range);
                    writeln!(
                        out,
                        "          <word xMin=\"{}\" yMin=\"{}\" xMax=\"{}\" yMax=\"{}\">{}</word>",
                        format_real_f32(wbox.x0),
                        format_real_f32(wbox.y0),
                        format_real_f32(wbox.x1),
                        format_real_f32(wbox.y1),
                        escape_text(&wtext),
                    )?;
                }
                out.write_all(b"        </line>\n")?;
            }
            out.write_all(b"      </block>\n")?;
        }

        out.write_all(b"    </flow>\n  </page>\n")?;
    }

    out.write_all(b"</doc>\n</body>\n</html>\n")?;
    Ok(())
}

/// Writes `hOCR` 1.2 `XHTML` (`E-35`) with `ocr_page`, `ocr_carea`, `ocr_par`, `ocr_line`, and
/// `ocrx_word` elements carrying `title="bbox x0 y0 x1 y1"` attributes.
///
/// # Errors
///
/// Returns [`OutputError::Io`] if writing to `out` fails.
pub fn write_hocr(pages: &[TextPage], out: &mut impl Write) -> Result<(), OutputError> {
    out.write_all(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
          <!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \
          \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\">\n\
          <html xmlns=\"http://www.w3.org/1999/xhtml\" xml:lang=\"en\" lang=\"en\">\n\
          <head>\n\
          <title></title>\n\
          <meta http-equiv=\"Content-Type\" content=\"text/html;charset=utf-8\"/>\n\
          <meta name=\"ocr-system\" content=\"RuPDF\"/>\n\
          <meta name=\"ocr-capabilities\" content=\"ocr_page ocr_carea ocr_par ocr_line ocrx_word\"/>\n\
          </head>\n\
          <body>\n",
    )?;

    for (page_idx, page) in pages.iter().enumerate() {
        let p = page_idx + 1;
        let bounds = page.bounds();
        writeln!(
            out,
            "<div class=\"ocr_page\" id=\"page_{p}\" title=\"bbox {} {} {} {}\">",
            round_coord(bounds.x0),
            round_coord(bounds.y0),
            round_coord(bounds.x1),
            round_coord(bounds.y1),
        )?;

        let mut line_counter = 0_usize;
        let mut word_counter = 0_usize;

        for (block_idx, (block_box, line_range)) in
            collect_leaf_text_blocks(page).iter().enumerate()
        {
            let b = block_idx + 1;
            let bbox_attr = hocr_bbox(*block_box);
            writeln!(
                out,
                "  <div class=\"ocr_carea\" id=\"block_{p}_{b}\" title=\"bbox {bbox_attr}\">"
            )?;
            writeln!(
                out,
                "    <p class=\"ocr_par\" id=\"par_{p}_{b}\" title=\"bbox {bbox_attr}\">"
            )?;

            let lines = page
                .lines()
                .get(line_range.start as usize..line_range.end as usize)
                .unwrap_or_default();
            for line in lines {
                line_counter += 1;
                writeln!(
                    out,
                    "      <span class=\"ocr_line\" id=\"line_{p}_{line_counter}\" title=\"bbox {}\">",
                    hocr_bbox(line.bbox),
                )?;
                for word_range in page.words(line) {
                    word_counter += 1;
                    let (wbox, wtext, conf) = word_metrics(page, &word_range);
                    writeln!(
                        out,
                        "        <span class=\"ocrx_word\" id=\"word_{p}_{word_counter}\" \
                         title=\"bbox {}; x_wconf {conf}\">{}</span>",
                        hocr_bbox(wbox),
                        escape_text(&wtext),
                    )?;
                }
                out.write_all(b"      </span>\n")?;
            }

            out.write_all(b"    </p>\n  </div>\n")?;
        }

        out.write_all(b"</div>\n")?;
    }

    out.write_all(b"</body>\n</html>\n")?;
    Ok(())
}

/// Writes `ALTO` v4.4 `XML` (`E-35`) under namespace `http://www.loc.gov/standards/alto/ns-v4#`
/// containing `<Layout>`, `<Page>`, `<PrintSpace>`, `<TextBlock>`, `<TextLine>`, `<String>`, and
/// `<SP>` elements.
///
/// # Errors
///
/// Returns [`OutputError::Io`] if writing to `out` fails.
pub fn write_alto_v4(pages: &[TextPage], out: &mut impl Write) -> Result<(), OutputError> {
    out.write_all(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
          <alto xmlns=\"http://www.loc.gov/standards/alto/ns-v4#\" \
          xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
          xsi:schemaLocation=\"http://www.loc.gov/standards/alto/ns-v4# \
          http://www.loc.gov/standards/alto/v4/alto-4-4.xsd\">\n\
          <Description>\n\
            <MeasurementUnit>point</MeasurementUnit>\n\
            <OCRProcessing ID=\"OCR_0\">\n\
              <ocrProcessingStep>\n\
                <processingSoftware>\n\
                  <softwareName>RuPDF</softwareName>\n\
                </processingSoftware>\n\
              </ocrProcessingStep>\n\
            </OCRProcessing>\n\
          </Description>\n\
          <Layout>\n",
    )?;

    for (page_idx, page) in pages.iter().enumerate() {
        let p = page_idx + 1;
        let bounds = page.bounds();
        let w = format_real_f32(bounds.width());
        let h = format_real_f32(bounds.height());
        writeln!(
            out,
            "  <Page ID=\"PAGE_{p}\" PHYSICAL_IMG_NR=\"{p}\" WIDTH=\"{w}\" HEIGHT=\"{h}\">"
        )?;
        writeln!(
            out,
            "    <PrintSpace HPOS=\"{}\" VPOS=\"{}\" WIDTH=\"{w}\" HEIGHT=\"{h}\">",
            format_real_f32(bounds.x0),
            format_real_f32(bounds.y0),
        )?;

        let mut line_counter = 0_usize;
        let mut string_counter = 0_usize;

        for (block_idx, (block_box, line_range)) in
            collect_leaf_text_blocks(page).iter().enumerate()
        {
            let b = block_idx + 1;
            writeln!(
                out,
                "      <TextBlock ID=\"TB_{p}_{b}\" HPOS=\"{}\" VPOS=\"{}\" WIDTH=\"{}\" HEIGHT=\"{}\">",
                format_real_f32(block_box.x0),
                format_real_f32(block_box.y0),
                format_real_f32(block_box.width()),
                format_real_f32(block_box.height()),
            )?;

            let lines = page
                .lines()
                .get(line_range.start as usize..line_range.end as usize)
                .unwrap_or_default();
            for line in lines {
                line_counter += 1;
                writeln!(
                    out,
                    "        <TextLine ID=\"TL_{p}_{line_counter}\" HPOS=\"{}\" VPOS=\"{}\" WIDTH=\"{}\" HEIGHT=\"{}\">",
                    format_real_f32(line.bbox.x0),
                    format_real_f32(line.bbox.y0),
                    format_real_f32(line.bbox.width()),
                    format_real_f32(line.bbox.height()),
                )?;

                let words: Vec<Range<u32>> = page.words(line).collect();
                for (w_idx, word_range) in words.iter().enumerate() {
                    string_counter += 1;
                    let (wbox, wtext, conf) = word_metrics(page, word_range);
                    let wc = format!("{:.2}", f32::from(conf) / 100.0);
                    writeln!(
                        out,
                        "          <String ID=\"ST_{p}_{string_counter}\" HPOS=\"{}\" VPOS=\"{}\" \
                         WIDTH=\"{}\" HEIGHT=\"{}\" CONTENT=\"{}\" WC=\"{wc}\"/>",
                        format_real_f32(wbox.x0),
                        format_real_f32(wbox.y0),
                        format_real_f32(wbox.width()),
                        format_real_f32(wbox.height()),
                        escape_attribute(&wtext),
                    )?;
                    if let Some(next_range) = words.get(w_idx + 1) {
                        let (next_box, _, _) = word_metrics(page, next_range);
                        let sp_w = (next_box.x0 - wbox.x1).max(0.0);
                        writeln!(
                            out,
                            "          <SP WIDTH=\"{}\" VPOS=\"{}\" HPOS=\"{}\"/>",
                            format_real_f32(sp_w),
                            format_real_f32(wbox.y0),
                            format_real_f32(wbox.x1),
                        )?;
                    }
                }

                out.write_all(b"        </TextLine>\n")?;
            }

            out.write_all(b"      </TextBlock>\n")?;
        }

        out.write_all(b"    </PrintSpace>\n  </Page>\n")?;
    }

    out.write_all(b"</Layout>\n</alto>\n")?;
    Ok(())
}

fn collect_leaf_text_blocks(page: &TextPage) -> Vec<(Rect, Range<u32>)> {
    let mut out = Vec::new();
    for block in page.all_blocks() {
        collect_block_text(block, &mut out);
    }
    if out.is_empty() && !page.lines().is_empty() {
        let bbox = page
            .lines()
            .iter()
            .fold(Rect::INVALID, |acc, l: &Line| acc.enclose(l.bbox));
        out.push((
            if bbox.is_valid() { bbox } else { page.bounds() },
            0..page.lines().len() as u32,
        ));
    }
    out
}

fn collect_block_text(block: &Block, out: &mut Vec<(Rect, Range<u32>)>) {
    if let BlockContent::Text(tb) = &block.content
        && !tb.lines.is_empty()
    {
        out.push((block.bbox, tb.lines.clone()));
    }
}

fn word_metrics(page: &TextPage, range: &Range<u32>) -> (Rect, String, u8) {
    let slice = page
        .chars()
        .get(range.start as usize..range.end as usize)
        .unwrap_or_default();
    let mut bbox = Rect::INVALID;
    let mut text = String::with_capacity(slice.len());
    let mut has_unknown = false;
    for ch in slice {
        bbox = bbox.enclose(ch.quad.bounds());
        text.push(ch.c);
        if ch.style.contains(Style::UNKNOWN) {
            has_unknown = true;
        }
    }
    let bbox = if bbox.is_valid() {
        bbox
    } else {
        Rect::default()
    };
    let conf = if has_unknown { 50 } else { 100 };
    (bbox, text, conf)
}

fn round_coord(v: f32) -> i32 {
    if v.is_finite() { v.round() as i32 } else { 0 }
}

fn hocr_bbox(rect: Rect) -> String {
    format!(
        "{} {} {} {}",
        round_coord(rect.x0),
        round_coord(rect.y0),
        round_coord(rect.x1),
        round_coord(rect.y1),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::xml::Document as XmlDocument;
    use rupdf_core::{CancelToken, Matrix, Point};
    use rupdf_display::{DisplayList, Event, Paint, Text, TextFont, TextSpan};
    use rupdf_font::WritingMode;
    use rupdf_stext::StextOptions;

    use super::*;
    use crate::webfont::tests::proportional;

    fn sample_page() -> TextPage {
        let font = proportional(
            "TestSans",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789&<>",
        );
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 200.0));
        for &(content, x, y) in &[
            ("Hello World", 20.0_f32, 40.0_f32),
            ("A & B <test>", 20.0, 70.0),
        ] {
            let mut span = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::scale(12.0, -12.0),
                WritingMode::Horizontal,
            );
            let mut cursor = x;
            for ch in content.chars() {
                let id = font.glyph_for_char(ch);
                let adv = id.map_or(0.6, |g| font.advance(g, WritingMode::Horizontal));
                let mut buf = [0_u8; 4];
                span.push(
                    id,
                    Point::new(cursor, y),
                    adv,
                    u32::from(ch),
                    ch.encode_utf8(&mut buf),
                );
                cursor += adv * 12.0;
            }
            builder.push(Event::FillText {
                text: Arc::new(Text { spans: vec![span] }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        let list = builder.finish();
        TextPage::from_display_list(&list, &StextOptions::semantic(), &CancelToken::new())
            .expect("extracts text page")
    }

    #[test]
    fn tsv_words_emits_poppler_compatible_columns() {
        let page = sample_page();
        let mut buf = Vec::new();
        write_tsv_words(&[page], &mut buf).expect("writes tsv");
        let text = String::from_utf8(buf).expect("utf8");
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some(
                "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext"
            )
        );
        assert!(text.contains("\tHello"));
        assert!(text.contains("\tWorld"));
    }

    #[test]
    fn bbox_layout_hocr_and_alto_are_well_formed_xml() {
        let page = sample_page();

        let mut bbox_buf = Vec::new();
        write_bbox_layout_xhtml(std::slice::from_ref(&page), &mut bbox_buf).expect("bbox");
        let bbox_xml = String::from_utf8(bbox_buf).expect("utf8");
        assert!(
            XmlDocument::parse(bbox_xml.as_bytes()).is_ok(),
            "{bbox_xml}"
        );
        assert!(bbox_xml.contains("<doc>") && bbox_xml.contains("<word "));
        assert!(bbox_xml.contains(">&amp;<") && bbox_xml.contains(">&lt;test&gt;<"));

        let mut hocr_buf = Vec::new();
        write_hocr(std::slice::from_ref(&page), &mut hocr_buf).expect("hocr");
        let hocr_xml = String::from_utf8(hocr_buf).expect("utf8");
        assert!(
            XmlDocument::parse(hocr_xml.as_bytes()).is_ok(),
            "{hocr_xml}"
        );
        assert!(hocr_xml.contains("ocr_page"));
        assert!(hocr_xml.contains("ocr_carea"));
        assert!(hocr_xml.contains("ocr_line"));
        assert!(hocr_xml.contains("ocrx_word"));

        let mut alto_buf = Vec::new();
        write_alto_v4(std::slice::from_ref(&page), &mut alto_buf).expect("alto");
        let alto_xml = String::from_utf8(alto_buf).expect("utf8");
        assert!(
            XmlDocument::parse(alto_xml.as_bytes()).is_ok(),
            "{alto_xml}"
        );
        assert!(alto_xml.contains("http://www.loc.gov/standards/alto/ns-v4#"));
        assert!(alto_xml.contains("<PrintSpace "));
        assert!(alto_xml.contains("CONTENT=\"Hello\""));
    }
}
