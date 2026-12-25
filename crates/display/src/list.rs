//! Recorded drawing events.

use std::mem;

use rupdf_core::{CancelToken, Matrix, Rect};

use crate::bounds::{ClipTracker, touches};
use crate::{Device, DeviceError, Event};

/// How many events are sent between two checks for cancellation.
const CANCEL_INTERVAL: usize = 64;

/// Extra page area, in output units, that is kept around the requested area for smooth edges.
const AREA_MARGIN: f32 = 1.0;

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

/// The recorded drawing events of one page.
///
/// A list never changes, so threads can share one and replay different parts of it at the same
/// time. Its events are always balanced.
#[derive(Debug, Clone)]
pub struct DisplayList {
    bounds: Rect,
    entries: Vec<Entry>,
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
        let mut index = 0;
        let mut sent = 0;
        while let Some(entry) = self.entries.get(index) {
            if sent % CANCEL_INTERVAL == 0 {
                options.cancel.check()?;
            }
            sent += 1;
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
                    index = last as usize + 1;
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
        DisplayList {
            bounds: self.bounds,
            entries: self.entries,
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
}
