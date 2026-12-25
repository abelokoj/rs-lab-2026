use rupdf_core::archive::MemoryArchive;
use rupdf_core::{Matrix, Rect};
use rupdf_display::{Event, LineJoin, ShadingKind, TextSpan};

use super::*;
use crate::fixed::testing::font_file;

const PAGE: &str = r#"<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06"
    xmlns:x="http://schemas.microsoft.com/xps/2005/06/resourcedictionary-key"
    Width="96" Height="192" xml:lang="en">"#;

/// Opens a document with these pages, the font `f.ttf`, and extra parts.
fn document(pages: &[&str], extra: &[(&str, &[u8])]) -> Arc<dyn PagedDocument> {
    let mut archive = MemoryArchive::new();
    let start = r#"<Relationships><Relationship Target="/seq.fdseq"
        Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation"/>
        <Relationship Target="core.xml" Type="http://x/metadata/core-properties"/></Relationships>"#;
    archive.insert("_rels/.rels", start.as_bytes());
    archive.insert(
        "seq.fdseq",
        &br#"<FixedDocumentSequence><DocumentReference Source="d/doc.fdoc"/>
            </FixedDocumentSequence>"#[..],
    );
    let mut list = String::from("<FixedDocument>");
    for (number, page) in pages.iter().enumerate() {
        list.push_str(&format!(
            r#"<PageContent Source="{number}.fpage"><PageContent.LinkTargets>
            <LinkTarget Name="place{number}"/></PageContent.LinkTargets></PageContent>"#
        ));
        let page = format!("{PAGE}{page}</FixedPage>");
        archive.insert(&format!("d/{number}.fpage"), page.into_bytes());
    }
    list.push_str("</FixedDocument>");
    archive.insert("d/doc.fdoc", list.into_bytes());
    archive.insert("f.ttf", font_file("abcd"));
    for (name, data) in extra {
        archive.insert(name, *data);
    }
    open_archive(Box::new(archive), &OpenOptions::default()).expect("a document")
}

fn events(page: &str, extra: &[(&str, &[u8])]) -> Vec<Event> {
    let document = document(&[page], extra);
    let list = document
        .display_list(0, &PageOptions::default())
        .expect("a page");
    list.events().cloned().collect()
}

fn names(events: &[Event]) -> Vec<String> {
    let name = |event: &Event| {
        let text = format!("{event:?}");
        let end = text.find(|c: char| !c.is_ascii_alphabetic());
        text[..end.unwrap_or(text.len())].to_owned()
    };
    events.iter().map(name).collect()
}

fn only_span(events: &[Event]) -> &TextSpan {
    let [Event::FillText { text, .. }] = events else {
        panic!("expected one text, got {events:?}");
    };
    &text.spans[0]
}

#[test]
fn paths_are_filled_and_stroked() {
    let events = events(
        r##"<Path Data="M0,0L8,0 8,8Z" Fill="#80FF0000" Opacity="0.5"/>
        <Path Data="M0,0L8,0" Stroke="#0000FF" StrokeThickness="2" StrokeDashArray="1 2"/>"##,
        &[],
    );
    let [
        Event::FillPath {
            transform, paint, ..
        },
        Event::StrokePath { style, .. },
    ] = events.as_slice()
    else {
        panic!("unexpected events: {events:?}");
    };
    assert_eq!(*transform, Matrix::scale(0.75, 0.75));
    assert!((paint.alpha - 64.0 / 255.0).abs() < 1e-5);
    assert_eq!((style.width, style.join), (2.0, LineJoin::MiterClip));
    assert_eq!(*style.dashes, [2.0, 4.0]);
}

#[test]
fn canvases_nest_with_clip_opacity_and_resources() {
    let events = events(
        r##"<Canvas RenderTransform="1,0,0,1,8,0" Clip="M0,0H16V16H0Z" Opacity="0.5">
        <Canvas.Resources><ResourceDictionary Source="/res.dict"/></Canvas.Resources>
        <Path Fill="{StaticResource green}"><Path.Data><PathGeometry Figures="M0,0L4,0 4,4Z"/>
        </Path.Data></Path></Canvas>"##,
        &[(
            "res.dict",
            br##"<ResourceDictionary xmlns:x="http://schemas.microsoft.com/xps/2005/06/resourcedictionary-key">
            <SolidColorBrush x:Key="green" Color="#00FF00" Opacity="0.5"/></ResourceDictionary>"##,
        )],
    );
    assert_eq!(
        names(&events),
        ["ClipPath", "BeginGroup", "FillPath", "EndGroup", "PopClip"]
    );
    let Event::FillPath {
        transform, paint, ..
    } = &events[2]
    else {
        panic!("not a path");
    };
    assert_eq!((transform.e, paint.alpha), (6.0, 0.5));
    assert_eq!(*paint.components, [0.0, 1.0, 0.0]);
}

#[test]
fn gradients_fill_behind_a_clip() {
    let events = events(
        r##"<Path Data="M0,0H16V16H0Z"><Path.Fill><RadialGradientBrush Center="8,8"
        GradientOrigin="8,8" RadiusX="8" RadiusY="4" MappingMode="Absolute" SpreadMethod="Repeat">
        <RadialGradientBrush.GradientStops><GradientStop Color="#FFFFFF" Offset="1"/>
        <GradientStop Color="#000000" Offset="0"/></RadialGradientBrush.GradientStops>
        </RadialGradientBrush></Path.Fill></Path>"##,
        &[],
    );
    assert_eq!(names(&events), ["ClipPath", "FillShading", "PopClip"]);
    let Event::FillShading {
        shading, transform, ..
    } = &events[1]
    else {
        panic!("not a shading");
    };
    assert_eq!((transform.a, transform.d), (6.0, 3.0));
    let ShadingKind::Radial {
        domain, end_radius, ..
    } = &shading.kind
    else {
        panic!("not radial");
    };
    // The corner is at a distance of one radius across and two down.
    assert_eq!((domain[1], *end_radius), (3.0, 3.0));
}

#[test]
fn image_brushes_are_tiled_and_mirrored() {
    let image: &[(&str, &[u8])] = &[("i.pgm", b"P5 2 2 255\nabcd")];
    let brush = |mode: &str, port: &str| {
        let page = format!(
            r#"<Path Data="M0,0H16V16H0Z"><Path.Fill><ImageBrush ImageSource="/i.pgm"
            Viewbox="0,0,2,2" Viewport="{port}" TileMode="{mode}"/></Path.Fill></Path>"#
        );
        events(&page, image)
    };
    let single = brush("Tile", "0,0,16,16");
    assert_eq!(
        names(&single),
        ["ClipPath", "ClipPath", "FillImage", "PopClip", "PopClip"]
    );
    let Event::FillImage { transform, .. } = &single[2] else {
        panic!("not an image");
    };
    assert_eq!(*transform, Matrix::new(12.0, 0.0, 0.0, -12.0, 0.0, 12.0));
    let mirrored = brush("FlipX", "0,0,4,4");
    let Event::BeginTile(tile) = &mirrored[1] else {
        panic!("not a tile: {mirrored:?}");
    };
    assert_eq!(tile.cell, Rect::new(0.0, 0.0, 8.0, 4.0));
    let images = names(&mirrored)
        .iter()
        .filter(|name| *name == "FillImage")
        .count();
    assert_eq!(images, 2);
}

#[test]
fn opacity_masks_use_the_brush() {
    let events = events(
        r##"<Path Data="M0,0H16V16H0Z" Fill="#000000"><Path.OpacityMask>
        <LinearGradientBrush StartPoint="0,0" EndPoint="16,0" MappingMode="Absolute">
        <LinearGradientBrush.GradientStops><GradientStop Color="#00000000" Offset="0"/>
        <GradientStop Color="#FF000000" Offset="1"/></LinearGradientBrush.GradientStops>
        </LinearGradientBrush></Path.OpacityMask></Path>"##,
        &[],
    );
    let names = names(&events);
    assert_eq!(names.first().map(String::as_str), Some("BeginMask"));
    assert_eq!(names[names.len() - 3..], ["EndMask", "FillPath", "PopClip"]);
}

#[test]
fn glyphs_follow_indices() {
    let events = events(
        r##"<Glyphs FontUri="/f.ttf" FontRenderingEmSize="10" OriginX="4" OriginY="20"
        UnicodeString="{}abc" Indices=",50;4,,10,20" Fill="#000000"/>"##,
        &[],
    );
    let span = only_span(&events);
    assert_eq!((span.text(), span.language.as_deref()), ("abc", Some("en")));
    let placed: Vec<(u32, f32, f32)> = span
        .glyphs
        .iter()
        .map(|glyph| {
            (
                glyph.id.map_or(0, |id| id.0),
                glyph.origin.x,
                glyph.origin.y,
            )
        })
        .collect();
    assert_eq!(placed, [(1, 4.0, 20.0), (4, 10.0, 18.0), (3, 19.0, 20.0)]);
}

#[test]
fn text_runs_left_or_sideways() {
    let left = events(
        r##"<Glyphs FontUri="/f.ttf" FontRenderingEmSize="10" OriginX="50" OriginY="20"
        UnicodeString="ab" BidiLevel="1" Fill="#000000"/>"##,
        &[],
    );
    let span = only_span(&left);
    assert_eq!(span.bidi_level, 1);
    assert_eq!(
        (span.glyphs[0].origin.x, span.glyphs[1].origin.x),
        (40.0, 30.0)
    );
    let sideways = events(
        r##"<Glyphs FontUri="/f.ttf" FontRenderingEmSize="10" OriginX="50" OriginY="20"
        UnicodeString="a" IsSideways="true" Fill="#000000"/>"##,
        &[],
    );
    let span = only_span(&sideways);
    // The glyph starts at the pen with its top and is centered on the line.
    let glyph = &span.glyphs[0];
    let top_center = span
        .glyph_matrix(glyph)
        .transform_point(Point::new(0.5, 0.88));
    assert!((top_center.x - 50.0).abs() < 1e-3, "{top_center:?}");
    assert!((top_center.y - 20.0).abs() < 1e-3, "{top_center:?}");
}

#[test]
fn links_lead_to_places() {
    let document = document(
        &[
            r##"<Path Data="M8,8H16V16H8Z" Fill="#000000" FixedPage.NavigateUri="../d/doc.fdoc#place1"/>
            <Path Data="M0,0H8V8Z" FixedPage.NavigateUri="https://example.org"/>"##,
            r##"<Canvas Name="place1" RenderTransform="1,0,0,1,8,40"/>"##,
        ],
        &[
            (
                "d/_rels/doc.fdoc.rels",
                br#"<Relationships><Relationship Target="s.struct" Type="x/documentstructure"/>
                </Relationships>"#,
            ),
            (
                "d/s.struct",
                br#"<DocumentStructure xmlns="http://schemas.microsoft.com/xps/2005/06/documentstructure">
                <DocumentStructure.Outline><DocumentOutline>
                <OutlineEntry Description="One" OutlineTarget="doc.fdoc#place0"/>
                <OutlineEntry Description="Two" OutlineLevel="2" OutlineTarget="doc.fdoc#place1"/>
                <OutlineEntry Description="Three"/>
                </DocumentOutline></DocumentStructure.Outline></DocumentStructure>"#,
            ),
            ("core.xml", b"<c><title> Name </title></c>"),
        ],
    );
    assert_eq!(document.page_size(1).ok(), Some((72.0, 144.0)));
    let links = document.links(0).expect("links");
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].areas[0].bounds(), Rect::new(6.0, 6.0, 12.0, 12.0));
    let place = Destination {
        page: 1,
        view: DestinationView::Position {
            x: Some(6.0),
            y: Some(30.0),
            zoom: None,
        },
    };
    assert!(matches!(&links[0].target, LinkTarget::Internal(found) if *found == place));
    assert!(matches!(&links[1].target, LinkTarget::Uri(uri) if uri == "https://example.org"));
    assert_eq!(document.named_destination("place1"), Some(place));
    assert_eq!(document.named_destination("nowhere"), None);

    let outline = document.outline();
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].children[0].title, "Two");
    assert!(matches!(
        &outline[0].children[0].target,
        Some(LinkTarget::Internal(Destination { page: 1, .. }))
    ));
    assert_eq!(
        document.metadata(MetadataKey::Title).as_deref(),
        Some("Name")
    );
}

#[test]
fn brushes_that_contain_themselves_end() {
    let events = events(
        r#"<FixedPage.Resources><ResourceDictionary><VisualBrush x:Key="b" Viewbox="0,0,9,9"
        Viewport="0,0,9,9" TileMode="None"><VisualBrush.Visual><Canvas>
        <Path Data="M0,0H9V9Z" Fill="{StaticResource b}"/></Canvas></VisualBrush.Visual>
        </VisualBrush></ResourceDictionary></FixedPage.Resources>
        <Path Data="M0,0H9V9Z" Fill="{StaticResource b}"/>"#,
        &[],
    );
    assert!(events.len() < 1000);
}

#[test]
fn pages_are_found_without_a_start_part() {
    let mut archive = MemoryArchive::new();
    archive.insert("p/2.fpage", &b"<FixedPage Width='4' Height='8'/>"[..]);
    archive.insert("p/10.fpage", &b"<FixedPage/>"[..]);
    let document = open_archive(Box::new(archive), &OpenOptions::default()).expect("a document");
    assert_eq!(document.page_size(0).ok(), Some((3.0, 6.0)));
    assert_eq!(document.page_size(1).ok(), Some(DEFAULT_SIZE));
    assert!(!document.take_warnings().is_empty());
    let empty = open_archive(Box::new(MemoryArchive::new()), &OpenOptions::default());
    assert!(empty.is_err());
}
