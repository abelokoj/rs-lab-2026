//! Extracts, searches, selects, and writes pages that are built by hand.

use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::{CancelToken, Cancelled, Matrix, Path, Point, Rect};
use rupdf_display::{
    DisplayList, DisplayListBuilder, Event, FillRule, GlyphDrawing, GlyphProgram, Image, ImageKind,
    ImageRequest, ImageSource, ImageSourceError, MetatextKind, Paint, Raster, RasterSamples,
    StructureRole, Text, TextFont, TextSpan,
};
use rupdf_font::{GlyphId, WritingMode};
use rupdf_stext::{
    BlockContent, FlattenOptions, ImageOutput, IndexError, NeedleSyntax, OutputFormat,
    OutputOptions, SearchDirection, SearchIndex, SearchOptions, Searcher, SelectionMode,
    StextOptions, Style, TableKind, TextPage, TextRole, TextWriter, Tuning, join_tables,
};

/// A font whose glyphs are half an em wide and draw nothing.
struct Tiny(&'static str);

impl GlyphProgram for Tiny {
    fn name(&self) -> &str {
        self.0
    }

    fn glyph_bounds(&self, _: GlyphId) -> Rect {
        Rect::new(0.0, 0.0, 0.5, 0.7)
    }

    fn glyph(&self, _: GlyphId) -> Option<GlyphDrawing> {
        None
    }
}

/// A page under construction.
struct Canvas {
    list: DisplayListBuilder,
    font: TextFont,
}

impl Canvas {
    fn new() -> Self {
        Self {
            list: DisplayList::builder(Rect::new(0.0, 0.0, 600.0, 800.0)),
            font: TextFont::Program(Arc::new(Tiny("Tiny"))),
        }
    }

    fn with_font(name: &'static str) -> Self {
        Self {
            font: TextFont::Program(Arc::new(Tiny(name))),
            ..Self::new()
        }
    }

    /// Lays out one glyph for each character except spaces, which only leave a gap.
    fn layout(&self, x: f32, y: f32, size: f32, text: &str) -> Arc<Text> {
        let matrix = Matrix {
            a: size,
            b: 0.0,
            c: 0.0,
            d: -size,
            e: 0.0,
            f: 0.0,
        };
        let mut span = TextSpan::new(self.font.clone(), matrix, WritingMode::Horizontal);
        for (index, c) in text.chars().enumerate() {
            if c != ' ' {
                let origin = Point::new(x + index as f32 * size / 2.0, y);
                span.push(Some(GlyphId(1)), origin, 0.5, 1, &c.to_string());
            }
        }
        Arc::new(Text { spans: vec![span] })
    }

    fn paint(&mut self, text: Arc<Text>, transform: Matrix, paint: Paint) {
        self.list.push(Event::FillText {
            text,
            transform,
            paint,
        });
    }

    fn text(&mut self, x: f32, y: f32, size: f32, text: &str) {
        let text = self.layout(x, y, size, text);
        self.paint(text, Matrix::IDENTITY, Paint::gray(0.0));
    }

    fn fill(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        let mut path = Path::new();
        path.rect(Rect::new(x0, y0, x1, y1));
        self.list.push(Event::FillPath {
            path: Arc::new(path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
    }

    fn tag(&mut self, role: StructureRole, index: u32) {
        self.list.push(Event::BeginStructure {
            role: Some(role),
            name: Arc::from(role.name()),
            index,
        });
    }

    fn page(self, options: &StextOptions) -> TextPage {
        TextPage::from_display_list(&self.list.finish(), options, &CancelToken::new())
            .expect("a page")
    }
}

fn lines(page: &TextPage) -> Vec<String> {
    page.lines()
        .iter()
        .map(|line| page.line_text(line))
        .collect()
}

fn output(page: &TextPage, format: OutputFormat) -> String {
    let mut out = Vec::new();
    page.write_to(&mut out, format, 0, &OutputOptions::default())
        .expect("writing to memory");
    String::from_utf8(out).expect("UTF-8")
}

/// A table with a merged header cell and lines around every cell.
fn ruled_table() -> TextPage {
    let mut canvas = Canvas::new();
    for y in [200.0, 220.0, 240.0, 260.0] {
        canvas.fill(100.0, y - 0.5, 300.0, y + 0.5);
    }
    for (x, top) in [(100.0, 200.0), (200.0, 220.0), (300.0, 200.0)] {
        canvas.fill(x - 0.5, top, x + 0.5, 260.0);
    }
    canvas.text(110.0, 214.0, 10.0, "Fruit");
    canvas.text(110.0, 234.0, 10.0, "Apple");
    canvas.text(210.0, 234.0, 10.0, "1");
    canvas.text(110.0, 254.0, 10.0, "Pear, ripe");
    canvas.text(210.0, 254.0, 10.0, "2");
    canvas.page(&StextOptions::semantic())
}

fn two_lines() -> TextPage {
    let mut canvas = Canvas::new();
    canvas.text(50.0, 100.0, 10.0, "one two");
    canvas.text(50.0, 112.0, 10.0, "three four");
    canvas.page(&StextOptions::default())
}

#[test]
fn characters_have_places_and_gaps_become_spaces() {
    let build = |options: &StextOptions| {
        let mut canvas = Canvas::with_font("Tiny Bold");
        canvas.text(50.0, 100.0, 10.0, "one two");
        canvas.page(options)
    };
    let page = build(&StextOptions::default());
    assert_eq!(lines(&page), ["one two"]);
    let first = page.chars()[0];
    assert_eq!(first.origin, Point::new(50.0, 100.0));
    let area = first.quad.bounds();
    for (side, want) in [
        (area.x0, 50.0),
        (area.y0, 92.0),
        (area.x1, 55.0),
        (area.y1, 102.0),
    ] {
        assert!((side - want).abs() < 0.01, "{side} instead of {want}");
    }
    assert!(first.style.contains(Style::BOLD | Style::FILLED));
    assert!(page.chars()[3].style.contains(Style::SYNTHETIC));
    let words: Vec<_> = page.words(&page.lines()[0]).collect();
    assert_eq!(words, [0..3, 4..7]);

    let tight = build(&StextOptions {
        inhibit_spaces: true,
        ..StextOptions::default()
    });
    assert_eq!(lines(&tight), ["onetwo"]);
}

#[test]
fn broken_words_are_joined() {
    let mut canvas = Canvas::new();
    canvas.text(50.0, 100.0, 10.0, "an exam-");
    canvas.text(50.0, 112.0, 10.0, "ple here");
    let page = canvas.page(&StextOptions::semantic());
    assert_eq!(page.blocks().len(), 1);
    assert_eq!(output(&page, OutputFormat::Text), "an example\nhere\n\n");
    assert_eq!(output(&page, OutputFormat::FlatText), "an example here\n");
    let kept = page.flatten(&FlattenOptions {
        keep_lines: true,
        keep_hyphens: true,
        ..FlattenOptions::default()
    });
    assert_eq!(kept.as_str(), "an exam-\nple here");
}

#[test]
fn right_to_left_text_is_in_logical_order() {
    let mut canvas = Canvas::new();
    // Alef, bet, and gimel, painted from left to right as they appear.
    canvas.text(50.0, 100.0, 10.0, "\u{5D2}\u{5D1}\u{5D0}");
    let page = canvas.page(&StextOptions::default());
    assert_eq!(lines(&page), ["\u{5D0}\u{5D1}\u{5D2}"]);
    assert_eq!(page.chars()[0].bidi_level % 2, 1);
    assert_eq!(page.quads(0..3).len(), 1);
}

#[test]
fn vertical_and_turned_lines_are_read() {
    let mut canvas = Canvas::new();
    let matrix = Matrix {
        a: 10.0,
        b: 0.0,
        c: 0.0,
        d: -10.0,
        e: 0.0,
        f: 0.0,
    };
    let mut span = TextSpan::new(canvas.font.clone(), matrix, WritingMode::Vertical);
    for (index, c) in ["縦", "書", "き"].into_iter().enumerate() {
        let origin = Point::new(300.0, 100.0 + index as f32 * 10.0);
        span.push(Some(GlyphId(1)), origin, 1.0, 1, c);
    }
    let text = Arc::new(Text { spans: vec![span] });
    canvas.paint(text, Matrix::IDENTITY, Paint::gray(0.0));
    let page = canvas.page(&StextOptions::default());
    assert_eq!(lines(&page), ["縦書き"]);
    assert_eq!(page.lines()[0].writing_mode, WritingMode::Vertical);
    assert!(output(&page, OutputFormat::Html).contains("writing-mode:vertical-rl"));

    let mut canvas = Canvas::new();
    let text = canvas.layout(0.0, 0.0, 10.0, "going up");
    let turned = Matrix {
        a: 0.0,
        b: -1.0,
        c: 1.0,
        d: 0.0,
        e: 100.0,
        f: 300.0,
    };
    canvas.paint(text, turned, Paint::gray(0.0));
    let page = canvas.page(&StextOptions::default());
    assert_eq!(lines(&page), ["going up"]);
    assert_eq!(page.lines()[0].direction, Point::new(0.0, -1.0));
    assert!(output(&page, OutputFormat::Html).contains("transform:rotate(-"));
}

#[test]
fn superscripts_and_underlines_are_marked() {
    let mut canvas = Canvas::new();
    canvas.text(50.0, 100.0, 10.0, "x");
    canvas.text(55.0, 96.0, 6.0, "2");
    canvas.text(50.0, 200.0, 10.0, "word");
    canvas.fill(50.0, 200.8, 70.0, 201.2);
    let page = canvas.page(&StextOptions::semantic());
    assert_eq!(
        output(&page, OutputFormat::Xhtml),
        "<div id=\"page0\">\n<p>x<sup>2</sup></p>\n<p><u>word</u></p>\n</div>\n"
    );
}

#[test]
fn drop_caps_start_their_line() {
    let mut canvas = Canvas::new();
    canvas.text(50.0, 124.0, 30.0, "T");
    canvas.text(68.0, 110.0, 10.0, "his is");
    canvas.text(68.0, 122.0, 10.0, "a story");
    let page = canvas.page(&StextOptions::default());
    assert_eq!(lines(&page), ["This is", "a story"]);
}

#[test]
fn text_painted_twice_counts_once() {
    let build = |offset: f32, level: f32| {
        let mut canvas = Canvas::new();
        let shadow = canvas.layout(50.0 + offset, 100.0, 10.0, "Hi");
        canvas.paint(shadow, Matrix::IDENTITY, Paint::gray(level));
        canvas.text(50.0, 100.0, 10.0, "Hi");
        canvas.page(&StextOptions::semantic())
    };
    let bold = build(0.3, 0.0);
    assert_eq!(lines(&bold), ["Hi"]);
    assert!(bold.chars()[0].style.contains(Style::BOLD));
    let shadow = build(0.8, 0.7);
    assert_eq!(lines(&shadow), ["Hi"]);
    assert!(!shadow.chars()[0].style.contains(Style::BOLD));
}

#[test]
fn replacement_text_wins_unless_ignored() {
    let build = |ignore_actual_text: bool| {
        let mut canvas = Canvas::new();
        canvas.list.push(Event::BeginMetatext {
            kind: MetatextKind::ActualText,
            text: Arc::from("abc"),
        });
        canvas.text(50.0, 100.0, 10.0, "?");
        canvas.list.push(Event::EndMetatext);
        canvas.page(&StextOptions {
            ignore_actual_text,
            ..StextOptions::default()
        })
    };
    let page = build(false);
    assert_eq!(lines(&page), ["abc"]);
    assert_eq!(page.metatext().len(), 1);
    assert_eq!(lines(&build(true)), ["?"]);
}

#[test]
fn clipped_text_is_marked_or_left_out() {
    let build = |clip: bool| {
        let mut canvas = Canvas::new();
        let mut path = Path::new();
        path.rect(Rect::new(0.0, 0.0, 200.0, 200.0));
        canvas.list.push(Event::ClipPath {
            path: Arc::new(path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        });
        canvas.text(50.0, 100.0, 10.0, "in");
        canvas.text(300.0, 100.0, 10.0, "out");
        canvas.list.push(Event::PopClip);
        canvas.text(50.0, 300.0, 10.0, "after");
        canvas.page(&StextOptions {
            clip,
            ..StextOptions::default()
        })
    };
    assert_eq!(lines(&build(true)), ["in", "after"]);
    let page = build(false);
    let clipped: String = page
        .chars()
        .iter()
        .filter(|ch| ch.style.contains(Style::CLIPPED))
        .map(|ch| ch.c)
        .collect();
    assert_eq!(clipped, "out");
}

#[test]
fn columns_are_read_one_after_another() {
    let mut canvas = Canvas::new();
    for row in 0..5 {
        let y = 100.0 + 12.0 * row as f32;
        canvas.text(
            50.0,
            y,
            10.0,
            &format!("left column with its line no {row}"),
        );
        canvas.text(
            300.0,
            y,
            10.0,
            &format!("right column and its line no {row}"),
        );
    }
    let page = canvas.page(&StextOptions::semantic());
    let lines = lines(&page);
    assert_eq!(lines.len(), 10);
    assert!(lines[..5].iter().all(|line| line.starts_with("left")));
    assert_eq!(page.tables().count(), 0);
}

#[test]
fn tags_decide_the_reading_order() {
    let build = |structured: bool| {
        let mut canvas = Canvas::new();
        canvas.tag(StructureRole::Document, 0);
        canvas.tag(StructureRole::Paragraph, 1);
        canvas.text(50.0, 100.0, 10.0, "second");
        canvas.list.push(Event::EndStructure);
        canvas.tag(StructureRole::H1, 0);
        canvas.text(50.0, 200.0, 10.0, "first");
        canvas.list.push(Event::EndStructure);
        canvas.list.push(Event::EndStructure);
        canvas.page(&StextOptions {
            structured,
            ..StextOptions::default()
        })
    };
    let page = build(false);
    assert_eq!(lines(&page), ["first", "second"]);
    assert!(matches!(
        &page.blocks()[0].content,
        BlockContent::Text(text) if text.role == TextRole::Heading(1)
    ));
    let nested = build(true);
    let BlockContent::Structure(document) = &nested.blocks()[0].content else {
        panic!("no structure in {nested:?}");
    };
    assert_eq!(document.role, Some(StructureRole::Document));
    assert_eq!(document.children.len(), 2);
}

#[test]
fn ruled_tables_have_merged_cells() {
    let page = ruled_table();
    let table = page.tables().next().expect("a table");
    assert_eq!(
        (table.rows(), table.columns(), table.kind),
        (3, 2, TableKind::Ruled)
    );
    assert_eq!(table.cells[0].column_span, 2);
    assert_eq!(table.cell(0, 1).map(|cell| cell.column), Some(0));
    assert_eq!(
        output(&page, OutputFormat::Csv),
        "Fruit,\r\nApple,1\r\n\"Pear, ripe\",2\r\n"
    );
    assert_eq!(
        output(&page, OutputFormat::Markdown),
        "| Fruit |  |\n| --- | --- |\n| Apple | 1 |\n| Pear, ripe | 2 |\n"
    );
    assert!(output(&page, OutputFormat::Xhtml).contains("<td colspan=\"2\">Fruit</td>"));
}

#[test]
fn aligned_text_makes_a_table() {
    let mut canvas = Canvas::new();
    let rows = [
        ["Name", "Age", "City"],
        ["Ann", "31", "Rome"],
        ["Bert", "7", "Oslo"],
        ["Cleo", "54", "Lagos"],
    ];
    for (row, texts) in rows.iter().enumerate() {
        for (column, text) in texts.iter().enumerate() {
            let (x, y) = (100.0 + 100.0 * column as f32, 200.0 + 14.0 * row as f32);
            canvas.text(x, y, 10.0, text);
        }
    }
    let page = canvas.page(&StextOptions::semantic());
    assert_eq!(
        page.tables().next().map(|t| t.kind),
        Some(TableKind::Unruled)
    );
    assert_eq!(
        output(&page, OutputFormat::Csv),
        "Name,Age,City\r\nAnn,31,Rome\r\nBert,7,Oslo\r\nCleo,54,Lagos\r\n"
    );
}

#[test]
fn tables_continue_on_the_next_page() {
    let (first, second) = (ruled_table(), ruled_table());
    let joined = join_tables(&[&first, &second], &Tuning::DEFAULT);
    assert_eq!(joined.len(), 1);
    let parts: Vec<_> = joined[0]
        .iter()
        .map(|part| (part.page, part.repeated_rows))
        .collect();
    assert_eq!(parts, [(0, 0), (1, 1)]);

    let mut writer = TextWriter::new(Vec::new(), OutputFormat::Csv, OutputOptions::default())
        .expect("writing to memory");
    writer.write_page(&first, 0).expect("writing to memory");
    writer.write_page(&second, 1).expect("writing to memory");
    assert_eq!(
        writer.finish().expect("writing to memory"),
        b"Fruit,\r\nApple,1\r\n\"Pear, ripe\",2\r\nApple,1\r\n\"Pear, ripe\",2\r\n"
    );
}

#[test]
fn search_ignores_case_accents_and_line_breaks() {
    let mut canvas = Canvas::new();
    canvas.text(50.0, 100.0, 10.0, "The Caf\u{E9} exam-");
    canvas.text(50.0, 112.0, 10.0, "ple at the cafe");
    let page = canvas.page(&StextOptions::default());
    let options = SearchOptions {
        ignore_case: true,
        ignore_diacritics: true,
        ..SearchOptions::default()
    };
    let find = |needle: &str, options: &SearchOptions| {
        Searcher::new([needle], options)
            .expect("a needle")
            .search_page(&page, 3)
    };
    assert_eq!(find("CAFE", &options).len(), 2);
    assert_eq!(find("cafe", &SearchOptions::default()).len(), 1);
    let accented = SearchOptions {
        ignore_diacritics: false,
        ..options
    };
    assert_eq!(find("cafe", &accented).len(), 1);
    assert_eq!(find("caf\u{E9}", &accented).len(), 1);
    let hits = find("example at", &options);
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].page, hits[0].quads.len()), (3, 2));
    let whole = SearchOptions {
        whole_words: true,
        ..options
    };
    assert!(find("caf", &whole).is_empty());
    assert_eq!(find("the", &whole).len(), 2);
    let regexp = SearchOptions {
        syntax: NeedleSyntax::Regexp,
        ..options
    };
    assert_eq!(find("c.f[e]", &regexp).len(), 2);
    assert!(Searcher::new(["("], &regexp).is_err());
    assert!(Searcher::new([" "], &options).is_err());
}

#[test]
fn searches_run_over_all_pages_and_can_be_cancelled() {
    let pages = [two_lines(), ruled_table(), two_lines()];
    let searcher = Searcher::new(
        ["two", "apple"],
        &SearchOptions {
            ignore_case: true,
            ..SearchOptions::default()
        },
    )
    .expect("needles");
    let load = |number: usize| Ok::<_, Cancelled>(&pages[number]);
    let cancel = CancelToken::new();
    let hits = searcher
        .search_all(0..pages.len(), &cancel, load)
        .expect("not cancelled");
    let found: Vec<_> = hits.iter().map(|hit| (hit.page, hit.needle)).collect();
    assert_eq!(found, [(0, 0), (1, 1), (2, 0)]);

    let next = searcher
        .hits([2, 1, 0], SearchDirection::Backward, &cancel, load)
        .next();
    assert_eq!(next.map(|hit| hit.expect("not cancelled").page), Some(2));

    cancel.cancel();
    assert!(searcher.search_all(0..3, &cancel, load).is_err());
    let rest: Vec<_> = searcher
        .hits(0..3, SearchDirection::Forward, &cancel, load)
        .collect();
    assert!(matches!(rest[..], [Err(_)]));
}

#[test]
fn a_saved_index_rules_out_pages() {
    let mut index = SearchIndex::new();
    index.insert(0, &two_lines());
    index.insert(1, &ruled_table());
    let mut saved = Vec::new();
    index
        .write_to([7; 16], &mut saved)
        .expect("writing to memory");
    let index = SearchIndex::read_from([7; 16], &saved[..]).expect("the same index");
    let searcher = Searcher::new(["apple"], &SearchOptions::default()).expect("a needle");
    assert!(!index.may_match(0, &searcher));
    assert!(index.may_match(1, &searcher) && index.may_match(2, &searcher));
    assert!(matches!(
        SearchIndex::read_from([8; 16], &saved[..]),
        Err(IndexError::OtherDocument)
    ));
    let cut = &saved[..saved.len() - 1];
    assert!(SearchIndex::read_from([7; 16], cut).is_err());
}

#[test]
fn selections_grow_to_words_lines_and_blocks() {
    let page = two_lines();
    let copy = |a: Point, b: Point, mode| page.copy(page.select(a, b, mode).chars);
    let (start, two) = (Point::new(50.0, 98.0), Point::new(76.0, 98.0));
    let one_end = Point::new(65.0, 98.0);
    assert_eq!(copy(start, one_end, SelectionMode::Character), "one");
    assert_eq!(copy(one_end, start, SelectionMode::Character), "one");
    assert_eq!(copy(two, two, SelectionMode::Character), "");
    assert_eq!(copy(two, two, SelectionMode::Word), "two");
    assert_eq!(copy(two, two, SelectionMode::Line), "one two");
    assert_eq!(copy(two, two, SelectionMode::Block), "one two\nthree four");
    assert_eq!(page.highlight(start, Point::new(80.0, 110.0)).len(), 2);
    assert_eq!(page.copy_area(Rect::new(48.0, 90.0, 66.0, 103.0)), "one");
    let mut html = Vec::new();
    page.write_selection(4..12, &mut html)
        .expect("writing to memory");
    assert_eq!(html, b"<p>two three</p>\n");
}

#[test]
fn headings_and_lists_keep_their_meaning() {
    let mut canvas = Canvas::new();
    canvas.text(50.0, 110.0, 20.0, "Title");
    canvas.text(50.0, 150.0, 10.0, "Some ordinary body text");
    canvas.text(50.0, 180.0, 10.0, "1. first");
    canvas.text(50.0, 192.0, 10.0, "2. second");
    let page = canvas.page(&StextOptions::semantic());
    assert_eq!(
        output(&page, OutputFormat::Markdown),
        "# Title\n\nSome ordinary body text\n\n1. first\n2. second\n"
    );
    assert_eq!(
        output(&page, OutputFormat::Xhtml),
        "<div id=\"page0\">\n<h1>Title</h1>\n<p>Some ordinary body text</p>\n<ol>\n\
         <li value=\"1\">first</li>\n<li value=\"2\">second</li>\n</ol>\n</div>\n"
    );
}

#[test]
fn xml_and_json_state_places_and_fonts() {
    let mut canvas = Canvas::with_font("ABCDEF+Tiny");
    canvas.text(50.0, 100.0, 10.0, "<S>");
    let page = canvas.page(&StextOptions::default());
    let xml = output(&page, OutputFormat::Xml);
    assert!(xml.starts_with("<page id=\"page0\" width=\"600\" height=\"800\">\n<block "));
    assert!(xml.contains("<font name=\"Tiny\" size=\"10\">"), "{xml}");
    assert!(xml.contains("x=\"50\" y=\"100\" color=\"#000000\" c=\"&lt;\"/>"));
    let json: serde_json::Value =
        serde_json::from_str(&output(&page, OutputFormat::Json)).expect("valid JSON");
    let line = &json["blocks"][0]["lines"][0];
    assert_eq!(line["text"], "<S>");
    assert_eq!(line["font"]["family"], "sans-serif");
    assert_eq!(line["x"], 50);
    assert!(output(&page, OutputFormat::Html).contains(">&lt;S&gt;</span></p>"));
}

/// An image with one red pixel.
struct Pixel;

impl ImageSource for Pixel {
    fn decode(&self, _: ImageRequest, _: &CancelToken) -> Result<Arc<Raster>, ImageSourceError> {
        Ok(Arc::new(Raster {
            width: 1,
            height: 1,
            components: 3,
            has_alpha: false,
            samples: RasterSamples::Eight(vec![255, 0, 0]),
        }))
    }
}

#[test]
fn images_are_embedded_or_described() {
    let mut canvas = Canvas::new();
    canvas.list.push(Event::BeginMetatext {
        kind: MetatextKind::Alternate,
        text: Arc::from("a dot"),
    });
    canvas.list.push(Event::FillImage {
        image: Image::new(
            (1, 1),
            8,
            ImageKind::Color(ColorSpace::device_rgb()),
            Arc::new(Pixel),
        ),
        transform: Matrix {
            a: 20.0,
            b: 0.0,
            c: 0.0,
            d: -30.0,
            e: 50.0,
            f: 130.0,
        },
        alpha: 1.0,
        params: ColorParams::default(),
    });
    canvas.list.push(Event::EndMetatext);
    let page = canvas.page(&StextOptions::semantic());
    let html = output(&page, OutputFormat::Html);
    assert!(
        html.contains("top:100pt;left:50pt;width:20pt;height:30pt\" src=\"data:image/png;base64,"),
        "{html}"
    );
    let options = OutputOptions {
        images: ImageOutput::Describe,
        ..OutputOptions::default()
    };
    let mut out = Vec::new();
    page.write_to(&mut out, OutputFormat::Markdown, 0, &options)
        .expect("writing to memory");
    assert_eq!(out, b"a dot\n");
}

/// A 1x1 stencil mask with full coverage.
struct MaskPixel;

impl ImageSource for MaskPixel {
    fn decode(&self, _: ImageRequest, _: &CancelToken) -> Result<Arc<Raster>, ImageSourceError> {
        Ok(Arc::new(Raster {
            width: 1,
            height: 1,
            components: 1,
            has_alpha: false,
            samples: RasterSamples::Eight(vec![255]),
        }))
    }
}

#[test]
fn stencils_embed_with_their_paint_color() {
    let stencil = Image::new((1, 1), 8, ImageKind::Stencil, Arc::new(MaskPixel));
    let transform = Matrix {
        a: 20.0,
        b: 0.0,
        c: 0.0,
        d: -20.0,
        e: 50.0,
        f: 120.0,
    };
    let render = |paint: Paint| {
        let mut canvas = Canvas::new();
        canvas.list.push(Event::FillStencil {
            image: stencil.clone(),
            transform,
            paint,
        });
        let page = canvas.page(&StextOptions::semantic());
        output(&page, OutputFormat::Html)
    };
    let red = render(Paint::rgb(1.0, 0.0, 0.0));
    let black = render(Paint::gray(0.0));
    assert!(red.contains("src=\"data:image/png;base64,"), "{red}");
    assert!(black.contains("src=\"data:image/png;base64,"), "{black}");
    assert_ne!(red, black);
}

#[test]
fn absurd_numbers_do_no_harm() {
    let mut canvas = Canvas::new();
    for (x, y, size) in [
        (f32::NAN, 1.0, 10.0),
        (f32::INFINITY, 1.0, 10.0),
        (1e30, -1e30, 10.0),
        (1.0, 1.0, 1e30),
        (1.0, 1.0, 1e-30),
        (1.0, 1.0, f32::NAN),
        (1.0, 1.0, 0.0),
    ] {
        canvas.text(x, y, size, "text, 1. more");
        canvas.fill(x, y, size, 2.0);
    }
    canvas.list.push(Event::EndMetatext);
    let page = canvas.page(&StextOptions {
        vectors: true,
        segment: true,
        ..StextOptions::semantic()
    });
    for format in [
        OutputFormat::Text,
        OutputFormat::FlatText,
        OutputFormat::Html,
        OutputFormat::Xhtml,
        OutputFormat::Xml,
        OutputFormat::Json,
        OutputFormat::Markdown,
        OutputFormat::Csv,
    ] {
        output(&page, format);
    }
    let selection = page.select(
        Point::new(f32::NAN, 0.0),
        Point::new(0.0, f32::INFINITY),
        SelectionMode::Word,
    );
    assert!(selection.chars.end as usize <= page.chars().len());
}

#[test]
fn sideways_rotated_tables_are_detected_and_mapped_back_to_page_space() {
    for angle in [-90.0_f32, 90.0_f32] {
        // Build a 3-row x 2-column ruled table in local (0..200, 0..60) space and rotate it onto
        // the portrait page around (300, 400).
        let rot = Matrix::translate(-100.0, -30.0)
            .concat(Matrix::rotate(angle))
            .concat(Matrix::translate(300.0, 400.0));
        let mut canvas = Canvas::new();
        for y in [0.0, 20.0, 40.0, 60.0] {
            let mut path = Path::new();
            path.rect(Rect::new(0.0, y - 0.5, 200.0, y + 0.5));
            canvas.list.push(Event::FillPath {
                path: Arc::new(path),
                rule: FillRule::NonZero,
                transform: rot,
                paint: Paint::gray(0.0),
            });
        }
        for x in [0.0, 100.0, 200.0] {
            let mut path = Path::new();
            path.rect(Rect::new(x - 0.5, 0.0, x + 0.5, 60.0));
            canvas.list.push(Event::FillPath {
                path: Arc::new(path),
                rule: FillRule::NonZero,
                transform: rot,
                paint: Paint::gray(0.0),
            });
        }
        for (x, y, label) in [
            (10.0, 14.0, "Item"),
            (110.0, 14.0, "Count"),
            (10.0, 34.0, "Alpha"),
            (110.0, 34.0, "10"),
            (10.0, 54.0, "Beta"),
            (110.0, 54.0, "20"),
        ] {
            let text = canvas.layout(x, y, 10.0, label);
            canvas.paint(text, rot, Paint::gray(0.0));
        }

        let page = canvas.page(&StextOptions::semantic());
        let tables: Vec<_> = page.tables().collect();
        assert_eq!(
            tables.len(),
            1,
            "expected 1 rotated table for angle {angle}"
        );
        let table = tables[0];
        assert_eq!((table.rows(), table.columns()), (3, 2));
        let csv = output(&page, OutputFormat::Csv);
        assert_eq!(csv, "Item,Count\r\nAlpha,10\r\nBeta,20\r\n");

        // Verify cell bounding boxes were mapped back into the rotated page region around (300, 400).
        for cell in &table.cells {
            assert!(
                cell.bbox.x0 >= 260.0
                    && cell.bbox.x1 <= 340.0
                    && cell.bbox.y0 >= 290.0
                    && cell.bbox.y1 <= 510.0,
                "cell bbox {:?} not in rotated page space for angle {angle}",
                cell.bbox
            );
        }
    }
}

#[test]
fn tagged_borderless_tables_extract_directly_from_structure_tags() {
    // Only 2 rows with no borders (below the untagged heuristic min-rows threshold of 3), tagged
    // with `Table` / `TR` / `TH` / `TD`.
    let mut canvas = Canvas::new();
    canvas.tag(StructureRole::Table, 0);

    canvas.tag(StructureRole::TableRow, 0);
    canvas.tag(StructureRole::TableHeader, 0);
    canvas.text(60.0, 100.0, 10.0, "Metric");
    canvas.list.push(Event::EndStructure);
    canvas.tag(StructureRole::TableHeader, 1);
    canvas.text(240.0, 100.0, 10.0, "Value");
    canvas.list.push(Event::EndStructure);
    canvas.list.push(Event::EndStructure);

    canvas.tag(StructureRole::TableRow, 1);
    canvas.tag(StructureRole::TableData, 0);
    canvas.text(60.0, 120.0, 10.0, "Latency");
    canvas.list.push(Event::EndStructure);
    canvas.tag(StructureRole::TableData, 1);
    canvas.text(240.0, 120.0, 10.0, "4ms");
    canvas.list.push(Event::EndStructure);
    canvas.list.push(Event::EndStructure);

    canvas.list.push(Event::EndStructure);

    let page = canvas.page(&StextOptions::semantic());
    let tables: Vec<_> = page.tables().collect();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].header_rows, 1);
    assert_eq!(tables[0].kind, TableKind::Unruled);
    assert_eq!(
        output(&page, OutputFormat::Csv),
        "Metric,Value\r\nLatency,4ms\r\n"
    );
}

#[test]
fn markdown_joins_continued_multi_page_tables_and_indents_nested_lists_like_xhtml() {
    let make_table_page = |rows: &[(&str, &str)]| {
        let mut canvas = Canvas::new();
        let bottom = 200.0 + rows.len() as f32 * 20.0;
        for idx in 0..=rows.len() {
            let y = 200.0 + idx as f32 * 20.0;
            canvas.fill(100.0, y - 0.5, 300.0, y + 0.5);
        }
        for x in [100.0, 200.0, 300.0] {
            canvas.fill(x - 0.5, 200.0, x + 0.5, bottom);
        }
        for (idx, (left, right)) in rows.iter().enumerate() {
            let y = 214.0 + idx as f32 * 20.0;
            canvas.text(110.0, y, 10.0, left);
            canvas.text(210.0, y, 10.0, right);
        }
        canvas.page(&StextOptions::semantic())
    };

    let page1 = make_table_page(&[("Name", "Qty"), ("Bolts", "12")]);
    let page2 = make_table_page(&[("Name", "Qty"), ("Nuts", "24")]);

    let mut writer = TextWriter::new(Vec::new(), OutputFormat::Markdown, OutputOptions::default())
        .expect("markdown writer");
    writer.write_page(&page1, 0).expect("page 1");
    writer.write_page(&page2, 1).expect("page 2");
    let md = String::from_utf8(writer.finish().expect("finish")).expect("UTF-8");
    assert_eq!(
        md,
        "| Name | Qty |\n| --- | --- |\n| Bolts | 12 |\n| Nuts | 24 |\n"
    );

    // Nested list items (depth 0 -> depth 1 -> depth 2 -> depth 0).
    let mut list_canvas = Canvas::new();
    list_canvas.text(50.0, 100.0, 10.0, "- Outer one");
    list_canvas.text(70.0, 118.0, 10.0, "- Inner a");
    list_canvas.text(90.0, 136.0, 10.0, "1. Deep i");
    list_canvas.text(50.0, 154.0, 10.0, "- Outer two");
    let list_page = list_canvas.page(&StextOptions::semantic());

    assert_eq!(
        output(&list_page, OutputFormat::Markdown),
        "- Outer one\n  - Inner a\n    1. Deep i\n- Outer two\n"
    );
    let xhtml = output(&list_page, OutputFormat::Xhtml);
    assert_eq!(
        xhtml,
        "<div id=\"page0\">\n<ul>\n<li>Outer one\n<ul>\n<li>Inner a\n<ol>\n\
         <li value=\"1\">Deep i</li>\n</ol>\n</li>\n</ul>\n</li>\n<li>Outer two</li>\n</ul>\n</div>\n"
    );
}
