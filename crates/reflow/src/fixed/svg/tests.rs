use rupdf_core::archive::MemoryArchive;
use rupdf_core::{Point, Rect};
use rupdf_display::{BlendMode, Event, MaskKind, TextSpan};

use super::*;
use crate::fixed::testing;

/// Opens a drawing of 100 by 100 pixels.
fn document(body: &str, options: &OpenOptions) -> Arc<dyn PagedDocument> {
    let file = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink'
        width='100' height='100'>{body}</svg>"
    );
    open(Arc::from(file.into_bytes()), options).expect("a drawing")
}

/// Returns the events of a drawing without the clip around them, and the warnings.
fn drawn(body: &str, options: &OpenOptions) -> (Vec<Event>, Vec<String>) {
    let document = document(body, options);
    let list = document
        .display_list(0, &PageOptions::default())
        .expect("a page");
    let mut events: Vec<Event> = list.events().cloned().collect();
    assert!(matches!(events.first(), Some(Event::ClipPath { .. })));
    assert!(matches!(events.pop(), Some(Event::PopClip)));
    events.remove(0);
    (events, document.take_warnings())
}

/// Returns the events of a drawing that must not cause warnings.
fn events(body: &str) -> Vec<Event> {
    let (events, warnings) = drawn(body, &testing::options("ABCab"));
    assert!(warnings.is_empty(), "{warnings:?}");
    events
}

fn names(events: &[Event]) -> Vec<String> {
    let name = |event: &Event| {
        let text = format!("{event:?}");
        let end = text.find(|c: char| !c.is_ascii_alphabetic());
        text[..end.unwrap_or(text.len())].to_owned()
    };
    events.iter().map(name).collect()
}

/// Returns the area of a filled path in pixels, and its color with the opacity.
fn filled(event: &Event) -> (Rect, [f32; 4]) {
    let Event::FillPath {
        path,
        transform,
        paint,
        ..
    } = event
    else {
        panic!("expected a filled path, got {event:?}");
    };
    let to_pixels = transform.concat(Matrix::scale(1.0 / PIXEL, 1.0 / PIXEL));
    let area = path.transformed(to_pixels).bounds();
    let round = |side: f32| (side * 100.0).round() / 100.0;
    let area = Rect::new(
        round(area.x0),
        round(area.y0),
        round(area.x1),
        round(area.y1),
    );
    let [red, green, blue] = *paint.components else {
        panic!("expected three components");
    };
    (area, [red, green, blue, paint.alpha])
}

fn spans(events: &[Event]) -> Vec<&TextSpan> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::FillText { text, .. } => Some(&text.spans),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Returns the horizontal positions of all glyphs.
fn columns(events: &[Event]) -> Vec<f32> {
    spans(events)
        .iter()
        .flat_map(|span| span.glyphs.iter())
        .map(|glyph| (glyph.origin.x * 100.0).round() / 100.0)
        .collect()
}

#[test]
fn sizes_come_from_the_root() {
    let size = |attributes: &str| {
        let text = format!("<svg {attributes}><rect x='10' width='30' height='20'/></svg>");
        let document = Document::parse(text.as_bytes()).expect("valid XML");
        let natural = natural_size(&document);
        let page = open(Arc::from(text.into_bytes()), &OpenOptions::default())
            .map(|document| document.page_size(0).expect("a page"))
            .expect("a drawing");
        (natural.width, natural.ratio, page)
    };
    assert_eq!(
        size("width='1in' height='72'"),
        (Some(72.0), Some(96.0 / 72.0), (72.0, 54.0))
    );
    assert_eq!(
        size("width='100%' viewBox='0 0 40 20'"),
        (None, Some(2.0), (30.0, 15.0))
    );
    assert_eq!(
        size("width='80' viewBox='0 0 40 20'"),
        (Some(60.0), Some(2.0), (60.0, 30.0))
    );
    // Without any size, the contents decide.
    assert_eq!(size(""), (None, None, (30.0, 15.0)));
    assert!(open(Arc::from(&b"<html/>"[..]), &OpenOptions::default()).is_err());
}

#[test]
fn styles_and_transforms_are_applied() {
    let events = events(
        "<style>.a { fill: rgb(0 255 0) }</style>
        <g transform='translate(10 20) scale(2)' fill='#f00' opacity='1'>
          <rect width='5' height='5'/>
          <rect class='a' width='5' height='5' opacity='.5'/>
          <rect width='5' height='5' display='none'/>
          <rect width='5' height='5' style='fill:currentColor;color:blue'/>
        </g>",
    );
    let area = Rect::new(10.0, 20.0, 20.0, 30.0);
    let shapes: Vec<(Rect, [f32; 4])> = events.iter().map(filled).collect();
    assert_eq!(
        shapes,
        [
            (area, [1.0, 0.0, 0.0, 1.0]),
            (area, [0.0, 1.0, 0.0, 0.5]),
            (area, [0.0, 0.0, 1.0, 1.0]),
        ]
    );
}

#[test]
fn elements_are_reused() {
    let events = events(
        "<defs><rect id='r' width='4' height='4'/>
        <symbol id='s' viewBox='0 0 10 10' overflow='visible'><use href='#r'/></symbol></defs>
        <use xlink:href='#r' x='3' y='5' fill='red'/>
        <use href='#s' width='20' height='20'/>
        <svg x='50' y='50' width='10' height='10' overflow='visible'>
          <rect width='50%' height='100%'/></svg>
        <switch><foreignObject/><rect systemLanguage='xx' width='1' height='1'/>
          <rect systemLanguage='de, en-GB' width='2' height='2'/><circle r='9'/></switch>",
    );
    let areas: Vec<Rect> = events.iter().map(|event| filled(event).0).collect();
    assert_eq!(
        areas,
        [
            Rect::new(3.0, 5.0, 7.0, 9.0),
            Rect::new(0.0, 0.0, 8.0, 8.0),
            Rect::new(50.0, 50.0, 55.0, 60.0),
            Rect::new(0.0, 0.0, 2.0, 2.0),
        ]
    );
    assert_eq!(filled(&events[0]).1, [1.0, 0.0, 0.0, 1.0]);
}

#[test]
fn cycles_end() {
    let (events, warnings) = drawn(
        "<g id='a'><use href='#b'/></g><g id='b'><use href='#a'/></g>
        <pattern id='p' width='1' height='1'><rect width='5' height='5' fill='url(#p)'/></pattern>
        <rect width='5' height='5' fill='url(#p)'/>
        <clipPath id='c' clip-path='url(#c)'><rect width='5' height='5'/></clipPath>
        <rect width='5' height='5' clip-path='url(#c)'/>
        <linearGradient id='x' href='#y'/><linearGradient id='y' href='#x'/>
        <rect width='5' height='5' fill='url(#x) red'/>",
        &OpenOptions::default(),
    );
    assert!(!warnings.is_empty());
    assert_eq!(filled(events.last().expect("a shape")).1[0], 1.0);
}

#[test]
fn deep_and_growing_drawings_are_cut() {
    let deep = "<g>".repeat(3000) + "<rect width='9' height='9'/>" + &"</g>".repeat(3000);
    let (events, warnings) = drawn(&deep, &OpenOptions::default());
    assert!(events.is_empty() && warnings.len() == 1, "{warnings:?}");
    // Each level draws the one below ten times.
    let mut body = String::from("<defs><g id='g0'><path/></g>");
    for level in 1..12 {
        let uses = format!("<use href='#g{}'/>", level - 1).repeat(10);
        body.push_str(&format!("<g id='g{level}'>{uses}</g>"));
    }
    body.push_str("</defs><use href='#g11'/>");
    let (events, warnings) = drawn(&body, &OpenOptions::default());
    assert!(events.is_empty() && warnings.len() == 1, "{warnings:?}");
}

#[test]
fn strokes_have_their_style() {
    let events = events(
        "<path d='M0 0H50' fill='none' stroke='red' stroke-width='4' stroke-linecap='round'
          stroke-dasharray='1 2 3' stroke-opacity='.5'/>
        <g transform='scale(3)'><path d='M0 0H5' stroke='red' vector-effect='non-scaling-stroke'
          fill='none'/></g>
        <rect width='5' height='5' stroke='blue' paint-order='stroke'/>",
    );
    let [
        Event::StrokePath { style, paint, .. },
        Event::StrokePath {
            path, transform, ..
        },
        Event::StrokePath { .. },
        Event::FillPath { .. },
    ] = events.as_slice()
    else {
        panic!("unexpected events: {:?}", names(&events));
    };
    assert_eq!((style.width, paint.alpha), (4.0, 0.5));
    assert_eq!(*style.dashes, [1.0, 2.0, 3.0, 1.0, 2.0, 3.0]);
    assert_eq!(style.dash_cap, rupdf_display::LineCap::Round);
    assert_eq!(*transform, Matrix::scale(PIXEL, PIXEL));
    assert!((path.bounds().x1 - 15.0).abs() < 1e-4);
}

#[test]
fn gradients_take_over_what_they_do_not_set() {
    let events = events(
        "<linearGradient id='a'><stop stop-color='red'/><stop offset='100%' stop-color='blue'/>
        </linearGradient>
        <linearGradient id='b' xlink:href='#a' x2='.5' spreadMethod='reflect'/>
        <radialGradient id='c' href='#b' gradientUnits='userSpaceOnUse' cx='50' cy='50' r='10'/>
        <rect x='10' width='20' height='10' fill='url(#b)'/>
        <rect width='20' height='10' fill='url(#c)'/>",
    );
    assert_eq!(
        names(&events),
        [
            "ClipPath",
            "FillShading",
            "PopClip",
            "ClipPath",
            "FillShading",
            "PopClip"
        ]
    );
    let Event::FillShading { transform, .. } = &events[1] else {
        panic!("expected a gradient");
    };
    // The unit square is the bounds of the shape.
    let end = transform.transform_point(Point::new(1.0, 1.0));
    assert_eq!((end.x / PIXEL, end.y / PIXEL), (30.0, 10.0));
}

#[test]
fn patterns_are_repeated() {
    let events = events(
        "<pattern id='p' x='1' width='10' height='5' patternUnits='userSpaceOnUse'
          patternTransform='scale(2)'><rect width='3' height='3'/></pattern>
        <rect width='40' height='40' fill='url(#p)' fill-opacity='.5'/>",
    );
    assert_eq!(
        names(&events),
        [
            "ClipPath",
            "BeginGroup",
            "BeginTile",
            "FillPath",
            "EndTile",
            "EndGroup",
            "PopClip"
        ]
    );
    let Event::BeginTile(tile) = &events[2] else {
        panic!("expected a pattern");
    };
    assert_eq!(tile.cell, Rect::new(1.0, 0.0, 11.0, 5.0));
    assert_eq!((tile.x_step, tile.y_step), (10.0, 5.0));
    assert_eq!(filled(&events[3]).0, Rect::new(2.0, 0.0, 8.0, 6.0));
}

#[test]
fn clips_and_masks_limit_shapes() {
    let events = events(
        "<clipPath id='a' clipPathUnits='objectBoundingBox'><rect width='.5' height='1'/>
        </clipPath>
        <clipPath id='b'><circle r='5'/><circle cx='5' r='5' opacity='0'/></clipPath>
        <clipPath id='none'/>
        <mask id='m'><rect width='9' height='9' fill='white'/></mask>
        <rect x='10' width='20' height='10' clip-path='url(#a)'/>
        <rect width='20' height='10' clip-path='url(#b)'/>
        <rect width='20' height='10' clip-path='url(#none)'/>
        <rect width='20' height='10' mask='url(#m)'/>",
    );
    assert_eq!(
        names(&events),
        [
            "ClipPath",
            "FillPath",
            "PopClip", // One shape clips directly.
            "BeginMask",
            "FillPath",
            "FillPath",
            "EndMask",
            "FillPath",
            "PopClip", //
            "BeginMask",
            "FillPath",
            "EndMask",
            "FillPath",
            "PopClip",
        ]
    );
    let Event::ClipPath {
        path, transform, ..
    } = &events[0]
    else {
        panic!("expected a clip");
    };
    let area = transform.transform_rect(path.bounds());
    assert_eq!((area.x0, area.x1), (7.5, 15.0));
    let Event::BeginMask(mask) = &events[9] else {
        panic!("expected a mask");
    };
    assert!(matches!(mask.kind, MaskKind::Luminosity(Some(_))));
    assert!((mask.area.x0 + 2.0).abs() < 1e-4 && (mask.area.x1 - 22.0).abs() < 1e-4);
}

#[test]
fn groups_have_opacity_and_blending() {
    let events = events(
        "<g opacity='.5'><path d='M0 0h1v1'/></g>
        <path d='M0 0h1v1' style='mix-blend-mode: multiply'/>",
    );
    let groups: Vec<(f32, BlendMode)> = events
        .iter()
        .filter_map(|event| match event {
            Event::BeginGroup(group) => Some((group.alpha, group.blend_mode)),
            _ => None,
        })
        .collect();
    assert_eq!(
        groups,
        [(0.5, BlendMode::Normal), (1.0, BlendMode::Multiply)]
    );
}

#[test]
fn markers_follow_the_path() {
    let events = events(
        "<marker id='m' markerWidth='2' markerHeight='2' refX='1' refY='1' orient='auto'
          overflow='visible'><rect width='2' height='1' fill='context-stroke'/></marker>
        <path d='M10 10H20V30' fill='none' stroke='red' stroke-width='2'
          marker-start='url(#m)' marker-end='url(#m)'/>",
    );
    let [_, start, end] = events.as_slice() else {
        panic!("unexpected events: {:?}", names(&events));
    };
    assert_eq!(
        filled(start),
        (Rect::new(8.0, 8.0, 12.0, 10.0), [1.0, 0.0, 0.0, 1.0])
    );
    // The path ends downwards, so the upper half of the marker is on the right.
    assert_eq!(filled(end).0, Rect::new(20.0, 28.0, 22.0, 32.0));
}

#[test]
fn text_is_placed() {
    let plain = events("<text x='10' y='20' font-size='10'>  A\n <tspan>B</tspan> </text>");
    assert_eq!(spans(&plain)[0].text(), "A ");
    assert_eq!(columns(&plain), [10.0, 20.0, 30.0]);
    let text = |attributes: &str, body: &str| {
        columns(&events(&format!(
            "<text x='50' font-size='10' {attributes}>{body}</text>"
        )))
    };
    assert_eq!(text("text-anchor='middle'", "AB"), [40.0, 50.0]);
    assert_eq!(text("text-anchor='end'", "AB"), [30.0, 40.0]);
    assert_eq!(text("letter-spacing='2'", "AB"), [50.0, 62.0]);
    assert_eq!(text("dx='1 2'", "AB"), [51.0, 63.0]);
    assert_eq!(text("textLength='40'", "AB"), [50.0, 80.0]);
    assert_eq!(
        text("", "A<tspan x='1 5'>AB</tspan>C"),
        [50.0, 1.0, 5.0, 15.0]
    );
    assert_eq!(text("style='white-space:pre'", "A\nB"), [50.0, 50.0]);
}

#[test]
fn text_is_turned_raised_and_vertical() {
    let events = events(
        "<text font-size='10' rotate='90'>A</text>
        <text font-size='10' y='50'>A<tspan baseline-shift='5'>B</tspan>
        <tspan dominant-baseline='hanging'>C</tspan></text>
        <text font-size='10' x='30' writing-mode='tb'>AB</text>",
    );
    let glyphs: Vec<(Matrix, Point)> = spans(&events)
        .iter()
        .flat_map(|span| span.glyphs.iter().map(|glyph| (span.matrix, glyph.origin)))
        .collect();
    let close = |a: f32, b: f32| (a - b).abs() < 1e-3;
    assert!(close(glyphs[0].0.b, 10.0) && close(glyphs[0].0.a, 0.0));
    assert!(close(glyphs[1].1.y, 50.0) && close(glyphs[2].1.y, 45.0));
    // The ascent of the font is 0.8 em. A space stands before this letter.
    let hanging = glyphs.iter().find(|(_, origin)| close(origin.y, 56.4));
    assert!(hanging.is_some(), "{glyphs:?}");
    // Letters in a vertical line are turned, with their middle on the line.
    let [.., (matrix, first), (_, second)] = glyphs.as_slice() else {
        panic!("missing glyphs");
    };
    assert!(close(matrix.b, 10.0) && close(first.x, 27.0) && close(first.y, 0.0));
    assert!(close(second.y, 10.0));
}

#[test]
fn text_follows_a_path() {
    let events = events(
        "<path id='p' d='M10 0V100' display='none'/><text font-size='10'>
        <textPath href='#p' startOffset='50%'>AB</textPath></text>
        <text font-size='10'><textPath path='M0 0H12'>AB</textPath></text>",
    );
    let spans = spans(&events);
    let first = &spans[0].glyphs[0];
    assert!((first.origin.x - 10.0).abs() < 1e-3 && (first.origin.y - 50.0).abs() < 1e-3);
    assert!((spans[0].matrix.b - 10.0).abs() < 1e-3);
    // The middle of the second letter is past the end of the short path.
    assert_eq!(spans[1].text(), "A");
}

#[test]
fn text_is_decorated_or_hidden() {
    let events = events(
        "<text font-size='10' text-decoration='underline' fill='red'><tspan fill='none'>AB
        </tspan></text>",
    );
    assert_eq!(names(&events), ["FillPath", "IgnoreText"]);
    let (area, color) = filled(&events[0]);
    assert_eq!((area.x0, area.x1, color[0]), (0.0, 20.0, 1.0));
}

#[test]
fn images_are_embedded() {
    let mut archive = MemoryArchive::new();
    archive.insert("a/b.ppm", &b"P6 2 1 255\n123456"[..]);
    archive.insert(
        "a/c.svg",
        &b"<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'>
        <rect width='10' height='10'/><image href='c.svg' width='5' height='5'/></svg>"[..],
    );
    let options = OpenOptions {
        resources: Some(Arc::new(archive)),
        ..OpenOptions::default()
    };
    let (events, warnings) = drawn(
        "<image href='a/b.ppm' x='10' width='20' height='20'/>
        <image href='data:image/x-portable-graymap,P5 1 1 255%0Aa' width='5'/>
        <image href='a/c.svg' x='20' width='20' height='20' opacity='.5'/>
        <image href='http://example.org/x.png' width='5' height='5'/>",
        &options,
    );
    // The drawing that contains itself ends, and nothing comes from the network.
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    let [
        Event::FillImage { transform, .. },
        Event::FillImage { .. },
        Event::BeginGroup(group),
        Event::ClipPath { .. },
        shape,
        ..,
    ] = events.as_slice()
    else {
        panic!("unexpected events: {:?}", names(&events));
    };
    let area = transform.transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
    assert_eq!(area, Rect::new(7.5, 3.75, 22.5, 11.25));
    assert_eq!(group.alpha, 0.5);
    assert_eq!(filled(shape).0, Rect::new(20.0, 0.0, 40.0, 20.0));
}

#[test]
fn links_have_areas() {
    let document = document(
        "<a xlink:href='https://example.org/' title='Out'><rect x='10' width='20' height='8'/></a>
        <text y='50' font-size='10'>A<a href='#x'>B</a></text>",
        &testing::options("AB"),
    );
    let links = document.links(0).expect("links");
    let [outer, inner] = links.as_slice() else {
        panic!("expected two links, got {links:?}");
    };
    assert_eq!(
        outer.target,
        LinkTarget::Uri("https://example.org/".to_owned())
    );
    assert_eq!(outer.description.as_deref(), Some("Out"));
    assert_eq!(outer.areas[0].bounds(), Rect::new(7.5, 0.0, 22.5, 6.0));
    assert_eq!(inner.target, LinkTarget::Internal(Destination::page_top(0)));
    let area = inner.areas[0].bounds();
    assert!((area.x0 - 7.5).abs() < 1e-3 && (area.x1 - 15.0).abs() < 1e-3);
}

const SHADOW: &str = "<filter id='f' filterUnits='userSpaceOnUse' x='0' y='0' width='100'
    height='100'><feDropShadow dx='4' dy='0' stdDeviation='DEVIATION' flood-color='#f00'/></filter>
    <rect width='10' height='10' filter='url(#f)'/>";

#[test]
fn filters_without_pixels_stay_drawings() {
    let events = events(&SHADOW.replace("DEVIATION", "0"));
    assert_eq!(
        names(&events),
        [
            "BeginMask",
            "FillPath",
            "EndMask",
            "FillPath",
            "PopClip",
            "FillPath"
        ]
    );
    // The mask of the shadow is the moved shape, and the shape itself lies on top.
    assert_eq!(filled(&events[1]).0, Rect::new(4.0, 0.0, 14.0, 10.0));
    assert_eq!(filled(&events[3]).1, [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(filled(&events[5]).0, Rect::new(0.0, 0.0, 10.0, 10.0));
}

/// Draws nothing but black in the area of filled paths.
struct Boxes;

impl Rasterizer for Boxes {
    fn rasterize(
        &self,
        list: &DisplayList,
        transform: Matrix,
        (width, height): (u32, u32),
        _cancel: &CancelToken,
    ) -> Option<Vec<u8>> {
        let mut pixels = vec![0; width as usize * height as usize * 4];
        for event in list.events() {
            let area = transform.transform_rect(event.bounds());
            for y in 0..height {
                for x in 0..width {
                    if area.contains(Point::new(x as f32 + 0.5, y as f32 + 0.5)) {
                        pixels[(y as usize * width as usize + x as usize) * 4 + 3] = 255;
                    }
                }
            }
        }
        Some(pixels)
    }
}

#[test]
fn blurs_become_images() {
    let body = SHADOW.replace("DEVIATION", "2");
    let (events, warnings) = drawn(&body, &OpenOptions::default());
    assert_eq!(names(&events).len(), 6);
    assert_eq!(warnings.len(), 1);

    let options = OpenOptions {
        rasterizer: Some(Arc::new(Boxes)),
        ..OpenOptions::default()
    };
    let (events, warnings) = drawn(&body, &options);
    assert!(warnings.is_empty(), "{warnings:?}");
    let [Event::FillImage { image, .. }, Event::FillPath { .. }] = events.as_slice() else {
        panic!("unexpected events: {:?}", names(&events));
    };
    assert_eq!((image.width(), image.height()), (225, 225));
    let request = rupdf_display::ImageRequest {
        reduce: 0,
        limit: usize::MAX,
    };
    let raster = image
        .decode(request, &CancelToken::new())
        .expect("a picture");
    let rupdf_display::RasterSamples::Eight(samples) = &raster.samples else {
        panic!("expected bytes");
    };
    let pixel = |x: f32, y: f32| {
        let (x, y) = ((x * 2.25) as usize, (y * 2.25) as usize);
        &samples[(y * 225 + x) * 4..][..4]
    };
    // The middle of the shadow is red, its edge half as strong, and far away is nothing.
    assert_eq!(pixel(9.0, 5.0)[..3], [255, 0, 0]);
    assert!(pixel(9.0, 5.0)[3] > 200, "{:?}", pixel(9.0, 5.0));
    assert!((90..166).contains(&pixel(14.0, 5.0)[3]));
    assert_eq!(pixel(50.0, 50.0)[3], 0);
}

#[test]
fn fe_image_turbulence_convolve_and_hsl_blend_work_end_to_end() {
    // 1. Vector feImage (#id) + HSL feBlend produces zero warnings.
    let vec_events = events(
        "<defs>
          <rect id='stamp' x='10' y='15' width='20' height='25' fill='#00ff00'/>
          <filter id='fimg' color-interpolation-filters='sRGB' filterUnits='userSpaceOnUse' x='0' y='0' width='60' height='60'>
            <feImage href='#stamp' result='img'/>
            <feFlood flood-color='#3366cc' result='bg'/>
            <feBlend in='img' in2='bg' mode='luminosity'/>
          </filter>
        </defs>
        <rect width='60' height='60' filter='url(#fimg)'/>",
    );
    assert!(
        vec_events
            .iter()
            .any(|e| matches!(e, Event::BeginGroup(g) if g.blend_mode == BlendMode::Luminosity)),
        "expected Luminosity group, got {:?}",
        names(&vec_events)
    );

    // 2. feTurbulence + feConvolveMatrix + data-URI feImage decode into non-empty rasters.
    let options = OpenOptions {
        rasterizer: Some(Arc::new(Boxes)),
        ..OpenOptions::default()
    };
    let (pix_events, warnings) = drawn(
        "<defs>
          <filter id='fturb' filterUnits='userSpaceOnUse' x='0' y='0' width='20' height='20'>
            <feTurbulence type='fractalNoise' baseFrequency='0.1' numOctaves='2' seed='7' stitchTiles='stitch' result='t'/>
            <feConvolveMatrix in='t' order='3' kernelMatrix='0 -1 0 -1 5 -1 0 -1 0' preserveAlpha='true'/>
          </filter>
          <filter id='fdata' filterUnits='userSpaceOnUse' x='0' y='0' width='10' height='10'>
            <feImage href='data:image/x-portable-pixmap,P6 1 1 255%0A%FF%00%00' result='px'/>
            <feConvolveMatrix in='px' order='1' kernelMatrix='1'/>
          </filter>
        </defs>
        <g filter='url(#fturb)'/>
        <g filter='url(#fdata)'/>",
        &options,
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let images: Vec<&rupdf_display::Image> = pix_events
        .iter()
        .filter_map(|e| match e {
            Event::FillImage { image, .. } => Some(image),
            _ => None,
        })
        .collect();
    assert_eq!(images.len(), 2);
    let req = rupdf_display::ImageRequest {
        reduce: 0,
        limit: usize::MAX,
    };
    let turb_raster = images[0]
        .decode(req, &CancelToken::new())
        .expect("turbulence raster");
    let rupdf_display::RasterSamples::Eight(turb_bytes) = &turb_raster.samples else {
        panic!("expected 8-bit samples");
    };
    assert!(turb_bytes.as_chunks::<4>().0.iter().any(|px| px[3] > 0));

    let data_raster = images[1]
        .decode(req, &CancelToken::new())
        .expect("feImage data raster");
    let rupdf_display::RasterSamples::Eight(data_bytes) = &data_raster.samples else {
        panic!("expected 8-bit samples");
    };
    assert!(
        data_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[0] > 240 && px[1] == 0 && px[2] == 0 && px[3] == 255),
        "expected red pixel from data-URI feImage"
    );
}

#[test]
fn fe_displacement_diffuse_specular_lighting_and_css_clip_path_shapes_work_end_to_end() {
    let options = OpenOptions {
        rasterizer: Some(Arc::new(Boxes)),
        ..OpenOptions::default()
    };
    let (svg_events, warnings) = drawn(
        "<defs>
          <filter id='flight' color-interpolation-filters='sRGB' filterUnits='userSpaceOnUse' x='0' y='0' width='20' height='20'>
            <feTurbulence type='fractalNoise' baseFrequency='0.1' numOctaves='1' seed='3' result='bump'/>
            <feDiffuseLighting in='bump' surfaceScale='2' diffuseConstant='1' lighting-color='#80c0ff' result='diff'>
              <fePointLight x='10' y='10' z='20'/>
            </feDiffuseLighting>
            <feSpecularLighting in='bump' surfaceScale='2' specularConstant='0.8' specularExponent='12' lighting-color='#ffffff' result='spec'>
              <feDistantLight azimuth='45' elevation='60'/>
            </feSpecularLighting>
            <feDisplacementMap in='diff' in2='spec' scale='4' xChannelSelector='R' yChannelSelector='A'/>
          </filter>
        </defs>
        <rect x='0' y='0' width='20' height='20' filter='url(#flight)'/>
        <rect x='30' y='0' width='20' height='20' style='clip-path: inset(2px 4px round 2px)'/>
        <rect x='60' y='0' width='20' height='20' style='clip-path: circle(8px at 50% 50%)'/>
        <rect x='90' y='0' width='20' height='20' style='clip-path: ellipse(40% 25% at center)'/>
        <rect x='120' y='0' width='20' height='20' style='clip-path: polygon(evenodd, 0% 0%, 100% 0%, 50% 100%)'/>",
        &options,
    );
    assert!(
        warnings.is_empty(),
        "expected zero warnings, got {warnings:?}"
    );

    let clip_count = svg_events
        .iter()
        .filter(|e| matches!(e, Event::ClipPath { .. }))
        .count();
    assert_eq!(clip_count, 4, "expected 4 CSS basic-shape ClipPath events");

    let image = svg_events
        .iter()
        .find_map(|e| match e {
            Event::FillImage { image, .. } => Some(image),
            _ => None,
        })
        .expect("expected lighting + displacement FillImage");
    let raster = image
        .decode(
            rupdf_display::ImageRequest {
                reduce: 0,
                limit: usize::MAX,
            },
            &CancelToken::new(),
        )
        .expect("lighting raster decodes");
    let rupdf_display::RasterSamples::Eight(bytes) = &raster.samples else {
        panic!("expected 8-bit samples");
    };
    assert!(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[2] > px[0] && px[3] == 255),
        "expected bluish lit opaque pixels"
    );
}
