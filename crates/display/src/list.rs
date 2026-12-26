//! Recorded drawing events.

use std::mem;

use rupdf_core::{CancelToken, Matrix, Rect};

use crate::bounds::{ClipTracker, touches};
use crate::{Device, DeviceError, Event};

/// How many events are sent between two checks for cancellation.
const CANCEL_INTERVAL: usize = 64;

/// Extra page area, in output units, that is kept around the requested area for smooth edges.
const AREA_MARGIN: f32 = 1.0;

/// Grid resolution along each axis for coarse 16-bucket (`4 x 4`) spatial filtering.
const GRID_SIDE: usize = 4;

/// Bit set on spatial spans that extend outside `grid_bounds` or have unbounded extent.
const OVERFLOW_BUCKET: u32 = 1 << (GRID_SIDE * GRID_SIDE);

/// Bitmask marking spans containing mandatory state/marker/scope events that must never be skipped.
const MANDATORY_BUCKETS: u32 = u32::MAX;

/// Maximum number of top-level balanced skippable draw units grouped into one spatial span.
const MAX_SPAN_UNITS: usize = 32;

/// What a replay may leave out when an event does not touch the requested area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Skip {
    /// Nothing; the event is always sent.
    Never,
    /// The event itself.
    Event,
    /// Everything up to and including the event with this index.
    To(u32),
}

/// One recorded event.
#[derive(Debug, Clone)]
struct Entry {
    event: Event,
    /// Area the event can touch after clipping, in page space.
    area: Rect,
    skip: Skip,
}

/// Coarse spatial summary of a contiguous top-level slice of `entries`.
#[derive(Debug, Clone, Copy)]
struct SpatialSpan {
    /// First entry index in `entries`.
    start: u32,
    /// One-past-last entry index in `entries`.
    end: u32,
    /// Bounding union of all top-level units in `start..end`, in page space.
    area: Rect,
    /// 16-bucket (`4 x 4`) page-space occupancy bitmask (+ [`OVERFLOW_BUCKET`]), or
    /// [`MANDATORY_BUCKETS`] when the span contains unskippable state/marker entries.
    buckets: u32,
}

/// The recorded drawing events of one page.
///
/// A list never changes, so threads can share one and replay different parts of it at the same
/// time. Its events are always balanced.
#[derive(Debug, Clone)]
pub struct DisplayList {
    bounds: Rect,
    grid_bounds: Rect,
    entries: Vec<Entry>,
    spans: Vec<SpatialSpan>,
}

/// How [`DisplayList::replay`] sends events.
#[derive(Debug, Clone)]
pub struct ReplayOptions {
    /// Applied after the transform of every event.
    pub transform: Matrix,
    /// Leaves out drawing that cannot touch this area, given in output space.
    pub area: Option<Rect>,
    /// Stops the replay early.
    pub cancel: CancelToken,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            transform: Matrix::IDENTITY,
            area: None,
            cancel: CancelToken::new(),
        }
    }
}

impl DisplayList {
    /// Starts recording a page with the given bounds.
    #[must_use]
    pub fn builder(bounds: Rect) -> DisplayListBuilder {
        DisplayListBuilder {
            bounds,
            entries: Vec::new(),
            tracker: ClipTracker::new(),
            scopes: Vec::new(),
            open: [0; ScopeKind::COUNT],
            markers: [0; Marker::COUNT],
        }
    }

    /// Returns the page area.
    #[must_use]
    pub const fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Returns the number of events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when nothing was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns every event in order.
    pub fn events(&self) -> impl ExactSizeIterator<Item = &Event> {
        self.entries.iter().map(|entry| &entry.event)
    }

    /// Sends the events to `device`. It does not call [`Device::finish`].
    ///
    /// # Errors
    ///
    /// Returns the first error of the device, or [`DeviceError::Cancelled`].
    pub fn replay(
        &self,
        device: &mut dyn Device,
        options: &ReplayOptions,
    ) -> Result<(), DeviceError> {
        let moved = options.transform != Matrix::IDENTITY;
        let mut sent = 0;

        if let Some(clip_area) = options.area
            && !self.spans.is_empty()
        {
            let query_mask = query_bucket_mask(self.grid_bounds, options.transform, clip_area);
            for span in &self.spans {
                if sent % CANCEL_INTERVAL == 0 {
                    options.cancel.check()?;
                }
                if span.buckets != MANDATORY_BUCKETS {
                    if (span.buckets & query_mask) == 0 {
                        sent += 1;
                        continue;
                    }
                    if !touches(
                        options.transform.transform_rect(span.area),
                        clip_area,
                        AREA_MARGIN,
                    ) {
                        sent += 1;
                        continue;
                    }
                }
                self.replay_range(
                    span.start as usize,
                    span.end as usize,
                    moved,
                    options,
                    device,
                    &mut sent,
                )?;
            }
            return Ok(());
        }

        self.replay_range(0, self.entries.len(), moved, options, device, &mut sent)
    }

    fn replay_range(
        &self,
        mut index: usize,
        end: usize,
        moved: bool,
        options: &ReplayOptions,
        device: &mut dyn Device,
        sent: &mut usize,
    ) -> Result<(), DeviceError> {
        while index < end {
            let Some(entry) = self.entries.get(index) else {
                break;
            };
            if (*sent).is_multiple_of(CANCEL_INTERVAL) {
                options.cancel.check()?;
            }
            *sent += 1;
            let visible = options.area.is_none_or(|area| {
                touches(
                    options.transform.transform_rect(entry.area),
                    area,
                    AREA_MARGIN,
                )
            });
            match entry.skip {
                Skip::Event if !visible => {
                    index += 1;
                    continue;
                }
                Skip::To(last) if !visible => {
                    index = (last as usize + 1).min(end);
                    continue;
                }
                Skip::Never | Skip::Event | Skip::To(_) => {}
            }
            if moved {
                device.event(&entry.event.transformed(options.transform))?;
            } else {
                device.event(&entry.event)?;
            }
            index += 1;
        }
        Ok(())
    }
}

/// Scopes that affect painting and must be properly nested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Clip,
    Mask,
    Group,
    Tile,
}

impl ScopeKind {
    const COUNT: usize = 4;
}

/// Pairs of events that describe content and may overlap painting scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    Layer,
    Structure,
    Metatext,
}

impl Marker {
    const COUNT: usize = 3;
}

/// The part an event plays in the structure of a list.
enum Role {
    Draw,
    Open(ScopeKind),
    Close(ScopeKind),
    BeginMarker(Marker),
    EndMarker(Marker),
    State,
}

fn role(event: &Event) -> Role {
    match event {
        Event::FillPath { .. }
        | Event::StrokePath { .. }
        | Event::FillText { .. }
        | Event::StrokeText { .. }
        | Event::IgnoreText { .. }
        | Event::FillShading { .. }
        | Event::FillImage { .. }
        | Event::FillStencil { .. } => Role::Draw,
        Event::ClipPath { .. }
        | Event::ClipStrokePath { .. }
        | Event::ClipText { .. }
        | Event::ClipStrokeText { .. }
        | Event::ClipStencil { .. } => Role::Open(ScopeKind::Clip),
        Event::BeginMask(_) => Role::Open(ScopeKind::Mask),
        Event::BeginGroup(_) => Role::Open(ScopeKind::Group),
        Event::BeginTile(_) => Role::Open(ScopeKind::Tile),
        Event::PopClip => Role::Close(ScopeKind::Clip),
        Event::EndMask => Role::Close(ScopeKind::Mask),
        Event::EndGroup => Role::Close(ScopeKind::Group),
        Event::EndTile => Role::Close(ScopeKind::Tile),
        Event::BeginLayer(_) => Role::BeginMarker(Marker::Layer),
        Event::EndLayer => Role::EndMarker(Marker::Layer),
        Event::BeginStructure { .. } => Role::BeginMarker(Marker::Structure),
        Event::EndStructure => Role::EndMarker(Marker::Structure),
        Event::BeginMetatext { .. } => Role::BeginMarker(Marker::Metatext),
        Event::EndMetatext => Role::EndMarker(Marker::Metatext),
        Event::SetHints(_) | Event::SetDefaultColorSpaces(_) => Role::State,
    }
}

/// A painting scope that has not ended yet.
#[derive(Debug, Clone)]
struct OpenScope {
    kind: ScopeKind,
    /// Index of the event that opened it.
    start: usize,
    /// Number of open markers of each kind when the scope started.
    markers: [usize; Marker::COUNT],
    /// Whether leaving out the whole scope would change anything outside it.
    affects_outside: bool,
}

/// Records events into a [`DisplayList`].
///
/// Unbalanced input is repaired. An event that ends something also ends the painting scopes opened
/// inside it, an end without a beginning is ignored, and [`DisplayListBuilder::finish`] ends
/// whatever is still open. Layers, structure elements, and metatext may overlap painting scopes.
#[derive(Debug, Clone)]
pub struct DisplayListBuilder {
    bounds: Rect,
    entries: Vec<Entry>,
    tracker: ClipTracker,
    scopes: Vec<OpenScope>,
    /// Number of open scopes of each [`ScopeKind`].
    open: [usize; ScopeKind::COUNT],
    /// Number of open markers of each [`Marker`].
    markers: [usize; Marker::COUNT],
}

impl DisplayListBuilder {
    /// Adds an event.
    pub fn push(&mut self, event: Event) {
        match role(&event) {
            Role::Draw => self.append(event, Skip::Event),
            Role::State => {
                self.append(event, Skip::Never);
                if let Some(scope) = self.scopes.last_mut() {
                    scope.affects_outside = true;
                }
            }
            Role::Open(kind) => {
                self.scopes.push(OpenScope {
                    kind,
                    start: self.entries.len(),
                    markers: self.markers,
                    affects_outside: false,
                });
                self.open[kind as usize] += 1;
                self.append(event, Skip::Never);
            }
            Role::Close(kind) => {
                if self.open[kind as usize] == 0 {
                    return;
                }
                while self.scopes.last().is_some_and(|scope| scope.kind != kind) {
                    self.close_innermost();
                }
                self.close(event, kind);
            }
            Role::BeginMarker(marker) => {
                self.markers[marker as usize] += 1;
                self.append(event, Skip::Never);
            }
            Role::EndMarker(marker) => {
                let count = &mut self.markers[marker as usize];
                if *count == 0 {
                    return;
                }
                *count -= 1;
                let left = *count;
                if let Some(scope) = self.scopes.last_mut() {
                    scope.affects_outside |= left < scope.markers[marker as usize];
                }
                self.append(event, Skip::Never);
            }
        }
    }

    /// Ends everything still open and returns the finished list.
    #[must_use]
    pub fn finish(mut self) -> DisplayList {
        while !self.scopes.is_empty() {
            self.close_innermost();
        }
        for (marker, end) in [
            (Marker::Metatext, Event::EndMetatext),
            (Marker::Structure, Event::EndStructure),
            (Marker::Layer, Event::EndLayer),
        ] {
            for _ in 0..mem::take(&mut self.markers[marker as usize]) {
                self.append(end.clone(), Skip::Never);
            }
        }
        self.entries.shrink_to_fit();
        let (grid_bounds, spans) = build_spatial_index(self.bounds, &self.entries);
        DisplayList {
            bounds: self.bounds,
            grid_bounds,
            entries: self.entries,
            spans,
        }
    }

    fn append(&mut self, event: Event, skip: Skip) {
        let area = self.tracker.accept(&event).area;
        self.entries.push(Entry { event, area, skip });
    }

    fn close_innermost(&mut self) {
        let Some(kind) = self.scopes.last().map(|scope| scope.kind) else {
            return;
        };
        let event = match kind {
            ScopeKind::Clip => Event::PopClip,
            ScopeKind::Mask => Event::EndMask,
            ScopeKind::Group => Event::EndGroup,
            ScopeKind::Tile => Event::EndTile,
        };
        self.close(event, kind);
    }

    /// Appends the event that ends the innermost scope, which must be of `kind`.
    fn close(&mut self, event: Event, kind: ScopeKind) {
        self.append(event, Skip::Never);
        self.open[kind as usize] -= 1;
        if kind == ScopeKind::Mask {
            // A finished mask stays in force as a clip.
            if let Some(scope) = self.scopes.last_mut() {
                scope.kind = ScopeKind::Clip;
                self.open[ScopeKind::Clip as usize] += 1;
            }
            return;
        }
        let Some(scope) = self.scopes.pop() else {
            return;
        };
        if scope.affects_outside || scope.markers != self.markers {
            // Whether this also matters outside the next scope is only known by looking further,
            // so that scope is always replayed too.
            if let Some(outer) = self.scopes.last_mut() {
                outer.affects_outside = true;
            }
            return;
        }
        // Lists too long for the index type are replayed without skipping.
        let last = u32::try_from(self.entries.len() - 1);
        if let (Some(entry), Ok(last)) = (self.entries.get_mut(scope.start), last) {
            entry.skip = Skip::To(last);
        }
    }
}

impl Device for DisplayListBuilder {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        self.push(event.clone());
        Ok(())
    }
}

fn resolve_grid_bounds(page_bounds: Rect, entries: &[Entry]) -> Rect {
    if page_bounds.is_valid() && !page_bounds.is_empty() && !page_bounds.is_infinite() {
        return page_bounds;
    }
    let mut union = Rect::INVALID;
    for entry in entries {
        if entry.area.is_valid() && !entry.area.is_infinite() {
            union = union.enclose(entry.area);
        }
    }
    union
}

fn rect_bucket_mask(grid: Rect, area: Rect) -> u32 {
    if !area.is_valid() {
        return 0;
    }
    let width = grid.width();
    let height = grid.height();
    if area.is_infinite()
        || !grid.is_valid()
        || grid.is_infinite()
        || !(width > 0.0 && height > 0.0)
    {
        return OVERFLOW_BUCKET;
    }

    let mut mask = 0_u32;
    if area.x0 < grid.x0 || area.x1 > grid.x1 || area.y0 < grid.y0 || area.y1 > grid.y1 {
        mask |= OVERFLOW_BUCKET;
    }
    if area.x1 < grid.x0 || area.x0 > grid.x1 || area.y1 < grid.y0 || area.y0 > grid.y1 {
        return mask;
    }

    let side = GRID_SIDE as f32;
    let col_min = (((area.x0 - grid.x0) / width) * side)
        .floor()
        .clamp(0.0, side - 1.0) as usize;
    let col_max = (((area.x1 - grid.x0) / width) * side)
        .floor()
        .clamp(0.0, side - 1.0) as usize;
    let row_min = (((area.y0 - grid.y0) / height) * side)
        .floor()
        .clamp(0.0, side - 1.0) as usize;
    let row_max = (((area.y1 - grid.y0) / height) * side)
        .floor()
        .clamp(0.0, side - 1.0) as usize;

    for gy in row_min..=row_max {
        for gx in col_min..=col_max {
            mask |= 1_u32 << (gy * GRID_SIDE + gx);
        }
    }
    mask
}

fn query_bucket_mask(grid: Rect, transform: Matrix, clip_area: Rect) -> u32 {
    let is_axis_preserving =
        (transform.b == 0.0 && transform.c == 0.0) || (transform.a == 0.0 && transform.d == 0.0);
    let width = grid.width();
    let height = grid.height();
    if !is_axis_preserving
        || !grid.is_valid()
        || grid.is_infinite()
        || !(width > 0.0 && height > 0.0)
    {
        return (1_u32 << (GRID_SIDE * GRID_SIDE + 1)) - 1;
    }

    let mut mask = OVERFLOW_BUCKET;
    let dx = width / GRID_SIDE as f32;
    let dy = height / GRID_SIDE as f32;
    for gy in 0..GRID_SIDE {
        let y0 = grid.y0 + gy as f32 * dy;
        let y1 = if gy + 1 == GRID_SIDE {
            grid.y1
        } else {
            grid.y0 + (gy + 1) as f32 * dy
        };
        for gx in 0..GRID_SIDE {
            let x0 = grid.x0 + gx as f32 * dx;
            let x1 = if gx + 1 == GRID_SIDE {
                grid.x1
            } else {
                grid.x0 + (gx + 1) as f32 * dx
            };
            let cell = Rect::new(x0, y0, x1, y1);
            if touches(transform.transform_rect(cell), clip_area, AREA_MARGIN) {
                mask |= 1_u32 << (gy * GRID_SIDE + gx);
            }
        }
    }
    mask
}

fn build_spatial_index(page_bounds: Rect, entries: &[Entry]) -> (Rect, Vec<SpatialSpan>) {
    let grid = resolve_grid_bounds(page_bounds, entries);
    if entries.is_empty() || u32::try_from(entries.len()).is_err() {
        return (grid, Vec::new());
    }

    let mut spans = Vec::new();
    let mut index = 0_usize;
    while index < entries.len() {
        let entry = &entries[index];
        if entry.skip == Skip::Never {
            let start = index;
            index += 1;
            while index < entries.len() && entries[index].skip == Skip::Never {
                index += 1;
            }
            spans.push(SpatialSpan {
                start: start as u32,
                end: index as u32,
                area: Rect::INFINITE,
                buckets: MANDATORY_BUCKETS,
            });
            continue;
        }

        let span_start = index;
        let mut span_end = match entry.skip {
            Skip::Event => index + 1,
            Skip::To(last) => (last as usize + 1).min(entries.len()),
            Skip::Never => unreachable!(),
        };
        let mut span_area = entry.area;
        let mut span_buckets = rect_bucket_mask(grid, entry.area);
        let mut units = 1_usize;

        while span_end < entries.len() && units < MAX_SPAN_UNITS {
            let next = &entries[span_end];
            let unit_end = match next.skip {
                Skip::Never => break,
                Skip::Event => span_end + 1,
                Skip::To(last) => (last as usize + 1).min(entries.len()),
            };
            let next_buckets = rect_bucket_mask(grid, next.area);
            let combined_buckets = span_buckets | next_buckets;
            // Start a fresh span when drawing jumps to a disjoint part of the page grid so each
            // span retains a tight spatial bounding box.
            if units >= 4
                && span_buckets != 0
                && next_buckets != 0
                && (span_buckets & next_buckets) == 0
                && combined_buckets.count_ones() > span_buckets.count_ones() + 2
            {
                break;
            }
            span_area = span_area.enclose(next.area);
            span_buckets = combined_buckets;
            span_end = unit_end;
            units += 1;
        }

        spans.push(SpatialSpan {
            start: span_start as u32,
            end: span_end as u32,
            area: span_area,
            buckets: span_buckets,
        });
        index = span_end;
    }

    spans.shrink_to_fit();
    (grid, spans)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::Path;

    use super::*;
    use crate::{FillRule, Mask, MaskKind, Paint};

    /// Collects the names of the events it receives.
    #[derive(Default)]
    struct Names(Vec<&'static str>);

    impl Device for Names {
        fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
            self.0.push(match event {
                Event::FillPath { .. } => "fill",
                Event::ClipPath { .. } => "clip",
                Event::PopClip => "pop",
                Event::BeginMask(_) => "mask",
                Event::EndMask => "endmask",
                Event::BeginLayer(_) => "layer",
                Event::EndLayer => "endlayer",
                _ => "other",
            });
            Ok(())
        }
    }

    fn square(x: f32) -> Arc<Path> {
        let mut path = Path::new();
        path.rect(Rect::new(x, 0.0, x + 10.0, 10.0));
        Arc::new(path)
    }

    fn fill(x: f32) -> Event {
        Event::FillPath {
            path: square(x),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        }
    }

    fn clip(x: f32) -> Event {
        Event::ClipPath {
            path: square(x),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        }
    }

    fn record(events: impl IntoIterator<Item = Event>) -> DisplayList {
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 200.0, 200.0));
        for event in events {
            builder.push(event);
        }
        builder.finish()
    }

    fn names(list: &DisplayList, area: Option<Rect>) -> Vec<&'static str> {
        let mut device = Names::default();
        let options = ReplayOptions {
            area,
            ..ReplayOptions::default()
        };
        list.replay(&mut device, &options)
            .expect("replay cannot fail");
        device.0
    }

    #[test]
    fn a_tile_replays_only_what_touches_it() {
        let list = record([
            fill(0.0),
            clip(100.0),
            fill(100.0),
            Event::PopClip,
            fill(5.0),
        ]);
        let left = Some(Rect::new(0.0, 0.0, 20.0, 20.0));
        assert_eq!(names(&list, left), ["fill", "fill"]);
        assert_eq!(names(&list, None).len(), 5);
    }

    #[test]
    fn unbalanced_input_is_repaired() {
        let mask = Event::BeginMask(Arc::new(Mask {
            area: Rect::new(0.0, 0.0, 10.0, 10.0),
            transform: Matrix::IDENTITY,
            kind: MaskKind::Alpha,
            transfer: None,
        }));
        let list = record([Event::PopClip, Event::EndGroup, mask, fill(0.0)]);
        assert_eq!(names(&list, None), ["mask", "fill", "endmask", "pop"]);
    }

    #[test]
    fn a_clip_that_overlaps_a_layer_is_never_skipped() {
        let list = record([
            clip(100.0),
            Event::BeginLayer(Arc::from("a")),
            Event::PopClip,
            fill(0.0),
            Event::EndLayer,
        ]);
        let left = Some(Rect::new(0.0, 0.0, 20.0, 20.0));
        assert_eq!(
            names(&list, left),
            ["clip", "layer", "pop", "fill", "endlayer"]
        );
    }

    #[test]
    fn a_cancelled_replay_stops() {
        let options = ReplayOptions::default();
        options.cancel.cancel();
        let result = record([fill(0.0)]).replay(&mut Names::default(), &options);
        assert!(matches!(result, Err(DeviceError::Cancelled)));
    }

    #[derive(Default)]
    struct EventRecorder(Vec<String>);

    impl Device for EventRecorder {
        fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
            self.0.push(format!("{event:?}"));
            Ok(())
        }
    }

    fn rect_path(x0: f32, y0: f32, x1: f32, y1: f32) -> Arc<Path> {
        let mut path = Path::new();
        path.rect(Rect::new(x0, y0, x1, y1));
        Arc::new(path)
    }

    #[test]
    fn tiled_spatial_replay_is_identical_to_unindexed_clipped_replay() {
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 400.0));
        for row in 0..8 {
            for col in 0..8 {
                let x = col as f32 * 50.0 + 5.0;
                let y = row as f32 * 50.0 + 5.0;
                if (row + col) % 5 == 0 {
                    builder.push(Event::ClipPath {
                        path: rect_path(x, y, x + 30.0, y + 30.0),
                        rule: FillRule::NonZero,
                        transform: Matrix::IDENTITY,
                    });
                    builder.push(Event::FillPath {
                        path: rect_path(x + 2.0, y + 2.0, x + 28.0, y + 28.0),
                        rule: FillRule::NonZero,
                        transform: Matrix::IDENTITY,
                        paint: Paint::gray(((row * 8 + col) as f32) / 64.0),
                    });
                    builder.push(Event::PopClip);
                } else {
                    builder.push(Event::FillPath {
                        path: rect_path(x, y, x + 20.0, y + 20.0),
                        rule: FillRule::NonZero,
                        transform: Matrix::IDENTITY,
                        paint: Paint::gray(((row * 8 + col) as f32) / 64.0),
                    });
                }
            }
            if row == 3 {
                builder.push(Event::BeginLayer(Arc::from("mid-layer")));
                builder.push(Event::FillPath {
                    path: rect_path(-20.0, 180.0, 420.0, 195.0),
                    rule: FillRule::NonZero,
                    transform: Matrix::IDENTITY,
                    paint: Paint::gray(0.5),
                });
                builder.push(Event::EndLayer);
            }
        }
        let list = builder.finish();
        assert!(
            list.spans.len() > 2,
            "expected multiple spatial spans, got {}",
            list.spans.len()
        );

        for transform in [
            Matrix::IDENTITY,
            Matrix::rotate(90.0).concat(Matrix::translate(400.0, 0.0)),
            Matrix::rotate(27.0),
        ] {
            let out_bounds = transform.transform_rect(list.bounds());
            let tile_w = out_bounds.width() / 4.0;
            let tile_h = out_bounds.height() / 4.0;
            for ty in 0..4 {
                for tx in 0..4 {
                    let tile = Rect::new(
                        out_bounds.x0 + tx as f32 * tile_w,
                        out_bounds.y0 + ty as f32 * tile_h,
                        out_bounds.x0 + (tx + 1) as f32 * tile_w,
                        out_bounds.y0 + (ty + 1) as f32 * tile_h,
                    );
                    let options = ReplayOptions {
                        transform,
                        area: Some(tile),
                        cancel: CancelToken::new(),
                    };

                    let mut indexed = EventRecorder::default();
                    list.replay(&mut indexed, &options)
                        .expect("indexed replay succeeds");

                    let mut unindexed = EventRecorder::default();
                    let mut sent = 0;
                    list.replay_range(
                        0,
                        list.entries.len(),
                        transform != Matrix::IDENTITY,
                        &options,
                        &mut unindexed,
                        &mut sent,
                    )
                    .expect("unindexed replay succeeds");

                    assert_eq!(
                        indexed.0, unindexed.0,
                        "mismatch on tile ({tx}, {ty}) under {transform:?}"
                    );
                }
            }
        }
    }
}
