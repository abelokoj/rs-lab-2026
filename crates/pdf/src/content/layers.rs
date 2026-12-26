//! Optional content (ISO 32000-2, 8.11): layers that can be shown or hidden.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rupdf_display::Usage;

use super::read;
use crate::syntax::{Dict, File, Name, ObjRef, Object};

/// Levels of the layer tree and of visibility expressions.
const MAX_DEPTH: usize = 32;

/// Terms of one visibility expression that are looked at.
const MAX_TERMS: usize = 10_000;

/// Layers, and nodes of one layer tree.
const MAX_ITEMS: usize = 100_000;

/// Whether a layer is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayerVisibility {
    /// The layer is on.
    Shown,
    /// The layer is off.
    Hidden,
}

/// How an action changes a layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayerSwitch {
    /// Shows the layer.
    On,
    /// Hides the layer.
    Off,
    /// Shows a hidden layer, and hides a shown one.
    Toggle,
}

/// Whether showing a layer hides the others of its radio-button groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RadioGroups {
    /// At most one layer of each group stays on.
    #[default]
    Keep,
    /// Groups have no effect.
    Ignore,
}

/// A layer: an optional content group.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Layer {
    /// The object of the group.
    pub id: ObjRef,
    /// Name for the user.
    pub name: String,
    /// What the layer is for, such as `View` or `Design`.
    pub intents: Vec<Name>,
    /// Details about the content, such as its language.
    usage: Object,
}

/// An entry of the tree in which a viewer lists the layers.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerNode {
    /// A layer, with the layers listed under it.
    Layer {
        /// The object of the layer.
        id: ObjRef,
        /// Nodes under the layer.
        children: Vec<Self>,
    },
    /// A heading that is not a layer.
    Label {
        /// Text of the heading.
        text: String,
        /// Nodes under the heading.
        children: Vec<Self>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseState {
    On,
    Off,
    Unchanged,
}

/// Groups that follow the circumstances, such as the magnification.
#[derive(Debug, Clone, PartialEq)]
struct UsageRule {
    event: Name,
    groups: Vec<ObjRef>,
    categories: Vec<Name>,
}

/// A set of layer states that the document offers.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LayerConfiguration {
    /// Name for the user.
    pub name: Option<String>,
    /// Program that made the configuration.
    pub creator: Option<String>,
    /// The layers as a viewer should list them. Layers may be missing.
    pub tree: Vec<LayerNode>,
    /// Layers of which at most one should be on at a time.
    pub radio_groups: Vec<Vec<ObjRef>>,
    /// Layers that the user should not be able to switch. Callers have to see to that.
    pub locked: Vec<ObjRef>,
    base: BaseState,
    on: Vec<ObjRef>,
    off: Vec<ObjRef>,
    intents: Vec<Name>,
    rules: Vec<UsageRule>,
}

/// The layers of a document.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layers {
    layers: Vec<Layer>,
    by_number: HashMap<u32, usize>,
    /// The default configuration comes first.
    configurations: Vec<LayerConfiguration>,
}

pub(super) fn references(array: &Object) -> Vec<ObjRef> {
    let items = array.as_array().unwrap_or_default();
    items.iter().filter_map(Object::as_reference).collect()
}

/// Reads a name or an array of names.
fn names(file: &File, dict: &Dict, key: &str) -> Vec<Name> {
    match file.get(dict, key) {
        Object::Name(name) => vec![name],
        Object::Array(names) => names
            .iter()
            .filter_map(|name| file.resolve(name).as_name().cloned())
            .collect(),
        _ => Vec::new(),
    }
}

impl LayerConfiguration {
    fn read(file: &File, dict: &Dict) -> Self {
        let mut budget = MAX_ITEMS;
        let base = match read::name(file, dict, "BaseState") {
            Some(name) if name == "OFF" => BaseState::Off,
            Some(name) if name == "Unchanged" => BaseState::Unchanged,
            _ => BaseState::On,
        };
        let rules = file.get(dict, "AS");
        let radio_groups = file.get(dict, "RBGroups");
        Self {
            name: read::text(file, dict, "Name"),
            creator: read::text(file, dict, "Creator"),
            tree: read_tree(file, &file.get(dict, "Order"), 0, &mut budget),
            radio_groups: radio_groups
                .as_array()
                .unwrap_or_default()
                .iter()
                .map(|group| references(&file.resolve(group)))
                .collect(),
            locked: references(&file.get(dict, "Locked")),
            base,
            on: references(&file.get(dict, "ON")),
            off: references(&file.get(dict, "OFF")),
            intents: names(file, dict, "Intent"),
            rules: rules
                .as_array()
                .unwrap_or_default()
                .iter()
                .filter_map(|rule| {
                    let rule = file.resolve(rule);
                    let rule = rule.as_dict()?;
                    Some(UsageRule {
                        event: read::name(file, rule, "Event")?,
                        groups: references(&file.get(rule, "OCGs")),
                        categories: names(file, rule, "Category"),
                    })
                })
                .collect(),
        }
    }
}

fn read_tree(file: &File, order: &Object, depth: usize, budget: &mut usize) -> Vec<LayerNode> {
    let mut nodes: Vec<LayerNode> = Vec::new();
    if depth > MAX_DEPTH {
        return nodes;
    }
    for item in order.as_array().unwrap_or_default() {
        let Some(left) = budget.checked_sub(1) else {
            break;
        };
        *budget = left;
        let resolved = file.resolve(item);
        match (&resolved, item) {
            (Object::Dict(_), Object::Reference(id)) => nodes.push(LayerNode::Layer {
                id: *id,
                children: Vec::new(),
            }),
            (Object::Array(items), _) => {
                let label = items.first().map(|first| file.resolve(first));
                let below = read_tree(file, &resolved, depth + 1, budget);
                if let Some(Object::String(text)) = label {
                    nodes.push(LayerNode::Label {
                        text: text.to_text(),
                        children: below,
                    });
                } else if let Some(LayerNode::Layer { children, .. }) = nodes.last_mut() {
                    // An array without a label belongs to the layer before it.
                    children.extend(below);
                } else {
                    nodes.extend(below);
                }
            }
            _ => {}
        }
    }
    nodes
}

impl Layers {
    /// Reads the layers of a document.
    #[must_use]
    pub fn read(file: &File) -> Self {
        let mut found = Self::default();
        let properties = file.get(&file.root(), "OCProperties");
        let Some(properties) = properties.as_dict() else {
            return found;
        };
        let groups = file.get(properties, "OCGs");
        for id in references(&groups).into_iter().take(MAX_ITEMS) {
            let object = file.object(id);
            let Some(dict) = object.as_dict() else {
                continue;
            };
            if found.by_number.contains_key(&id.number) {
                continue;
            }
            found.by_number.insert(id.number, found.layers.len());
            found.layers.push(Layer {
                id,
                name: read::text(file, dict, "Name").unwrap_or_default(),
                intents: names(file, dict, "Intent"),
                usage: file.get(dict, "Usage"),
            });
        }
        let default = file.get(properties, "D");
        let default = default.as_dict().cloned().unwrap_or_default();
        found
            .configurations
            .push(LayerConfiguration::read(file, &default));
        let others = file.get(properties, "Configs");
        for other in others.as_array().unwrap_or_default().iter().take(MAX_DEPTH) {
            if let Some(other) = file.resolve(other).as_dict() {
                found
                    .configurations
                    .push(LayerConfiguration::read(file, other));
            }
        }
        found
    }

    /// Returns all layers in the order of the document.
    #[must_use]
    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }

    /// Returns `true` if the document has no layers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Returns the configurations. The default one comes first.
    #[must_use]
    pub fn configurations(&self) -> &[LayerConfiguration] {
        &self.configurations
    }

    /// Returns the layer that an object stands for.
    #[must_use]
    pub fn layer(&self, id: ObjRef) -> Option<&Layer> {
        self.layers.get(self.position(id)?)
    }

    fn position(&self, id: ObjRef) -> Option<usize> {
        self.by_number.get(&id.number).copied()
    }
}

/// For whom and how large a document is shown. Layers can depend on it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LayerAudience {
    /// Magnification, where 1 is the real size.
    pub zoom: Option<f32>,
    /// Languages of the reader as BCP 47 tags, best first.
    pub languages: Vec<String>,
    /// Names, titles, and organizations of the reader.
    pub user: Vec<String>,
}

/// Which layers are on. Callers can change it.
#[derive(Debug, Clone)]
pub struct LayerState {
    layers: Arc<Layers>,
    configuration: usize,
    on: Vec<bool>,
    /// Layers that were switched by hand and no longer follow the circumstances.
    switched: HashSet<usize>,
    audience: LayerAudience,
}

impl LayerState {
    /// Creates the state in which a document opens.
    #[must_use]
    pub fn new(layers: Arc<Layers>) -> Self {
        let mut state = Self {
            on: vec![true; layers.layers.len()],
            layers,
            configuration: 0,
            switched: HashSet::new(),
            audience: LayerAudience::default(),
        };
        state.select_configuration(0);
        state
    }

    /// Returns the layers this state is about.
    #[must_use]
    pub fn layers(&self) -> &Layers {
        &self.layers
    }

    /// Returns the configuration in use, or `None` if the document has no layers.
    #[must_use]
    pub fn configuration(&self) -> Option<&LayerConfiguration> {
        self.layers.configurations.get(self.configuration)
    }

    /// Switches to another configuration. Returns `false` if there is no such one.
    pub fn select_configuration(&mut self, index: usize) -> bool {
        let layers = Arc::clone(&self.layers);
        let Some(configuration) = layers.configurations.get(index) else {
            return false;
        };
        match configuration.base {
            BaseState::On => self.on.fill(true),
            BaseState::Off => self.on.fill(false),
            BaseState::Unchanged => {}
        }
        for (groups, is_on) in [(&configuration.on, true), (&configuration.off, false)] {
            for id in groups {
                if let Some(slot) = layers.position(*id).and_then(|at| self.on.get_mut(at)) {
                    *slot = is_on;
                }
            }
        }
        self.configuration = index;
        self.switched.clear();
        true
    }

    /// Returns whether a layer is on, or `None` if there is no such layer.
    ///
    /// Circumstances such as printing can still change what is drawn.
    #[must_use]
    pub fn visibility(&self, id: ObjRef) -> Option<LayerVisibility> {
        let is_on = *self.on.get(self.layers.position(id)?)?;
        Some(if is_on {
            LayerVisibility::Shown
        } else {
            LayerVisibility::Hidden
        })
    }

    /// Shows or hides a layer. Showing one hides the others of its radio-button groups.
    pub fn set_visibility(&mut self, id: ObjRef, visibility: LayerVisibility) {
        let switch = match visibility {
            LayerVisibility::Shown => LayerSwitch::On,
            LayerVisibility::Hidden => LayerSwitch::Off,
        };
        self.apply(&[(id, switch)], RadioGroups::Keep);
    }

    /// Carries out the changes of a `SetOCGState` action in order.
    pub fn apply(&mut self, changes: &[(ObjRef, LayerSwitch)], groups: RadioGroups) {
        for &(id, switch) in changes {
            let Some(at) = self.layers.position(id) else {
                continue;
            };
            let is_on = match switch {
                LayerSwitch::On => true,
                LayerSwitch::Off => false,
                LayerSwitch::Toggle => !self.on.get(at).copied().unwrap_or(true),
            };
            if is_on && groups == RadioGroups::Keep {
                self.hide_rivals(id);
            }
            self.switch(at, is_on);
        }
    }

    fn switch(&mut self, at: usize, is_on: bool) {
        if let Some(slot) = self.on.get_mut(at) {
            *slot = is_on;
            self.switched.insert(at);
        }
    }

    fn hide_rivals(&mut self, id: ObjRef) {
        let layers = Arc::clone(&self.layers);
        let Some(configuration) = layers.configurations.get(self.configuration) else {
            return;
        };
        let groups = configuration.radio_groups.iter();
        for group in groups.filter(|group| group.contains(&id)) {
            for rival in group.iter().filter(|rival| **rival != id) {
                if let Some(at) = layers.position(*rival) {
                    self.switch(at, false);
                }
            }
        }
    }

    /// Returns for whom the document is shown.
    #[must_use]
    pub const fn audience(&self) -> &LayerAudience {
        &self.audience
    }

    /// Changes for whom the document is shown.
    pub fn set_audience(&mut self, audience: LayerAudience) {
        self.audience = audience;
    }

    /// Sets the active magnification (`1.0` = `100%`) used when evaluating `/Usage` `/Zoom`
    /// dictionaries.
    pub fn set_zoom(&mut self, zoom: Option<f32>) {
        self.audience.zoom = zoom.filter(|z| z.is_finite() && *z > 0.0);
    }

    /// Sets the ordered BCP 47 reader language preferences used when evaluating `/Usage`
    /// `/Language` dictionaries.
    pub fn set_languages(&mut self, languages: Vec<String>) {
        self.audience.languages = languages;
    }

    /// Populates [`LayerAudience::languages`] from the process environment locale (`LANGUAGE`,
    /// `LC_ALL`, `LC_MESSAGES`, `LANG`) when no explicit reader languages have been set yet.
    pub fn apply_system_locale(&mut self) {
        if self.audience.languages.is_empty() {
            self.audience.languages = Self::system_locale_languages();
        }
    }

    /// Extracts normalized BCP 47 language preferences (such as `["de-AT", "de"]`) from standard
    /// system locale environment variables.
    #[must_use]
    pub fn system_locale_languages() -> Vec<String> {
        let mut raw_values = Vec::new();
        for key in ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Some(val) = std::env::var_os(key) {
                let text = val.to_string_lossy();
                if !text.is_empty() {
                    raw_values.push(text.into_owned());
                }
            }
        }
        parse_locale_tags(raw_values.iter().map(String::as_str))
    }

    /// Returns the effective visibility of layer `id` under `usage` after applying `/Usage` rules
    /// (`Zoom`, `Language`, `View`, `Print`, `Export`), or `None` if `id` is not a layer.
    #[must_use]
    pub fn effective_visibility(
        &self,
        file: &File,
        id: ObjRef,
        usage: Usage,
    ) -> Option<LayerVisibility> {
        let is_on = self.for_usage(file, usage).is_on(id)?;
        Some(if is_on {
            LayerVisibility::Shown
        } else {
            LayerVisibility::Hidden
        })
    }

    /// Returns whether content is drawn that belongs to `membership`: a layer, or a membership
    /// dictionary that combines several.
    #[must_use]
    pub fn is_visible(&self, file: &File, membership: &Object, usage: Usage) -> bool {
        self.for_usage(file, usage).is_visible(file, membership)
    }

    /// Returns whether two layer states have the exact same visibility settings.
    pub(super) fn same_state(&self, other: &Self) -> bool {
        self.configuration == other.configuration
            && self.on == other.on
            && self.switched == other.switched
            && self.audience == other.audience
            && (Arc::ptr_eq(&self.layers, &other.layers) || self.layers == other.layers)
    }

    /// Works out which layers count as on for one use of the document.
    pub(super) fn for_usage(&self, file: &File, usage: Usage) -> ActiveLayers {
        let mut on = self.on.clone();
        if let Some(configuration) = self.configuration() {
            self.follow_rules(file, configuration, usage, &mut on);
            for (layer, is_on) in self.layers.layers.iter().zip(&mut on) {
                if !shares_intent(&layer.intents, &configuration.intents) {
                    // Such a layer has no effect in this configuration.
                    *is_on = true;
                }
            }
        }
        ActiveLayers {
            layers: Arc::clone(&self.layers),
            on,
        }
    }

    fn follow_rules(
        &self,
        file: &File,
        configuration: &LayerConfiguration,
        usage: Usage,
        on: &mut [bool],
    ) {
        let (event, implicit_categories): (&str, &[&str]) = match usage {
            Usage::View => ("View", &["View", "Zoom", "Language", "User"]),
            Usage::Print => ("Print", &["Print"]),
            Usage::Export => ("Export", &["Export"]),
        };
        let mut advice: HashMap<usize, bool> = HashMap::new();
        let mut covered_categories: HashSet<Name> = HashSet::new();
        for rule in configuration
            .rules
            .iter()
            .filter(|rule| rule.event == event)
        {
            let groups: Vec<usize> = rule
                .groups
                .iter()
                .filter_map(|id| self.layers.position(*id))
                .collect();
            for category in &rule.categories {
                covered_categories.insert(category.clone());
                for (at, is_on) in self.advise(file, &groups, category) {
                    // One reason to hide a layer is enough.
                    advice
                        .entry(at)
                        .and_modify(|known| *known &= is_on)
                        .or_insert(is_on);
                }
            }
        }
        // When `/AS` omits a rule for a standard usage category, evaluate any explicit `/Usage`
        // entries on the OCG dictionaries themselves for that category.
        let all_groups: Vec<usize> = (0..self.layers.layers.len()).collect();
        for &cat_str in implicit_categories {
            let category = Name::new(cat_str);
            if covered_categories.contains(&category) {
                continue;
            }
            for (at, is_on) in self.advise(file, &all_groups, &category) {
                advice
                    .entry(at)
                    .and_modify(|known| *known &= is_on)
                    .or_insert(is_on);
            }
        }
        for (at, is_on) in advice {
            if !self.switched.contains(&at)
                && let Some(slot) = on.get_mut(at)
            {
                *slot = is_on;
            }
        }
    }

    /// Returns what one category of the usage dictionaries says about some layers.
    fn advise(&self, file: &File, groups: &[usize], category: &Name) -> Vec<(usize, bool)> {
        let details = |at: usize| -> Option<Object> {
            let usage = self.layers.layers.get(at)?.usage.as_dict()?;
            let details = file.get(usage, &category.to_text());
            details.as_dict().is_some().then_some(details)
        };
        let with_state = |key: &str| -> Vec<(usize, bool)> {
            let state = |at: usize| {
                let details = details(at)?;
                read::name(file, details.as_dict()?, key)
            };
            groups
                .iter()
                .filter_map(|&at| Some((at, state(at)? == "ON")))
                .collect()
        };
        match category.as_bytes() {
            b"View" => with_state("ViewState"),
            b"Print" => with_state("PrintState"),
            b"Export" => with_state("ExportState"),
            b"Zoom" => {
                let Some(zoom) = self.audience.zoom else {
                    return Vec::new();
                };
                let advice = |at: usize| {
                    let details = details(at)?;
                    let details = details.as_dict()?;
                    let least = read::number(file, details, "min").unwrap_or(0.0);
                    let most = read::number(file, details, "max").unwrap_or(f32::INFINITY);
                    Some((at, least <= zoom && zoom < most))
                };
                groups.iter().filter_map(|at| advice(*at)).collect()
            }
            b"User" => {
                if self.audience.user.is_empty() {
                    return Vec::new();
                }
                let advice = |at: usize| {
                    let details = details(at)?;
                    let names: Vec<Object> = match file.get(details.as_dict()?, "Name") {
                        Object::Array(names) => {
                            names.iter().map(|name| file.resolve(name)).collect()
                        }
                        name => vec![name],
                    };
                    let is_named = names
                        .iter()
                        .filter_map(Object::as_string)
                        .any(|name| self.audience.user.contains(&name.to_text()));
                    Some((at, is_named))
                };
                groups.iter().filter_map(|at| advice(*at)).collect()
            }
            b"Language" => self.advise_language(file, groups, &details),
            _ => Vec::new(),
        }
    }

    fn advise_language(
        &self,
        file: &File,
        groups: &[usize],
        details: &dyn Fn(usize) -> Option<Object>,
    ) -> Vec<(usize, bool)> {
        let layers: Vec<(usize, String, bool)> = groups
            .iter()
            .filter_map(|&at| {
                let details = details(at)?;
                let details = details.as_dict()?;
                let language = read::text(file, details, "Lang")?;
                let is_preferred =
                    read::name(file, details, "Preferred").is_some_and(|state| state == "ON");
                Some((at, language, is_preferred))
            })
            .collect();
        let main = |tag: &str| tag.split('-').next().unwrap_or(tag).to_ascii_lowercase();
        for wanted in &self.audience.languages {
            let exact: Vec<(usize, bool)> = layers
                .iter()
                .map(|(at, language, _)| (*at, language.eq_ignore_ascii_case(wanted)))
                .collect();
            // Otherwise the preferred layer in the same language, such as `es-MX` for `es`.
            let close: Vec<(usize, bool)> = layers
                .iter()
                .map(|(at, language, is_preferred)| {
                    (*at, *is_preferred && main(language) == main(wanted))
                })
                .collect();
            for advice in [exact, close] {
                if advice.iter().any(|(_, is_on)| *is_on) {
                    return advice;
                }
            }
        }
        Vec::new()
    }
}

/// Normalizes POSIX / IETF locale strings (such as `"de_AT.UTF-8:en_US"`) into ordered BCP 47
/// language tags (`["de-AT", "de", "en-US", "en"]`).
fn parse_locale_tags<'a>(inputs: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut push_unique = |candidate: String| {
        if !candidate.is_empty()
            && !tags
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&candidate))
        {
            tags.push(candidate);
        }
    };
    for input in inputs {
        for raw in input.split(':') {
            let trimmed = raw.trim();
            let base = trimmed.split(['.', '@']).next().unwrap_or(trimmed).trim();
            if base.is_empty()
                || base.eq_ignore_ascii_case("C")
                || base.eq_ignore_ascii_case("POSIX")
            {
                continue;
            }
            let normalized = base.replace('_', "-");
            if !normalized
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                continue;
            }
            let primary = normalized
                .split('-')
                .next()
                .unwrap_or(&normalized)
                .to_ascii_lowercase();
            push_unique(normalized);
            push_unique(primary);
        }
    }
    tags
}

/// Returns whether a layer has an effect. Without an intent, both sides mean `View`.
fn shares_intent(layer: &[Name], configuration: &[Name]) -> bool {
    let view = [Name::new("View")];
    let layer = if layer.is_empty() { &view[..] } else { layer };
    let configuration = if configuration.is_empty() {
        &view[..]
    } else {
        configuration
    };
    configuration
        .iter()
        .any(|intent| *intent == "All" || layer.contains(intent))
}

/// The layers that count as on while a page is drawn.
#[derive(Debug, Clone)]
pub(super) struct ActiveLayers {
    layers: Arc<Layers>,
    on: Vec<bool>,
}

impl ActiveLayers {
    fn is_on(&self, id: ObjRef) -> Option<bool> {
        self.on.get(self.layers.position(id)?).copied()
    }

    /// Returns whether content with this `OC` entry or property is drawn.
    pub(super) fn is_visible(&self, file: &File, membership: &Object) -> bool {
        if let Some(is_on) = membership.as_reference().and_then(|id| self.is_on(id)) {
            return is_on;
        }
        let resolved = file.resolve(membership);
        let Some(dict) = resolved.as_dict().filter(|dict| dict.is_type("OCMD")) else {
            return true;
        };
        let expression = file.get(dict, "VE");
        if expression.as_array().is_some() {
            let mut terms = MAX_TERMS;
            return self
                .evaluate(file, &expression, 0, &mut terms)
                .unwrap_or(true);
        }
        let groups: Vec<bool> = match (dict.get("OCGs"), file.get(dict, "OCGs")) {
            (_, Object::Array(groups)) => references(&Object::Array(groups))
                .into_iter()
                .filter_map(|id| self.is_on(id))
                .collect(),
            (Some(Object::Reference(id)), _) => self.is_on(*id).into_iter().collect(),
            _ => Vec::new(),
        };
        if groups.is_empty() {
            return true;
        }
        let policy = read::name(file, dict, "P");
        match policy.as_ref().map(Name::as_bytes) {
            Some(b"AllOn") => groups.iter().all(|is_on| *is_on),
            Some(b"AnyOff") => groups.iter().any(|is_on| !is_on),
            Some(b"AllOff") => groups.iter().all(|is_on| !is_on),
            _ => groups.iter().any(|is_on| *is_on),
        }
    }

    /// Evaluates a visibility expression. Parts that make no sense give `None` and do not count.
    fn evaluate(
        &self,
        file: &File,
        term: &Object,
        depth: usize,
        terms: &mut usize,
    ) -> Option<bool> {
        *terms = terms.checked_sub(1)?;
        if depth > MAX_DEPTH {
            return None;
        }
        if let Some(is_on) = term.as_reference().and_then(|id| self.is_on(id)) {
            return Some(is_on);
        }
        let resolved = file.resolve(term);
        let (operator, operands) = resolved.as_array()?.split_first()?;
        let operator = file.resolve(operator);
        let mut values = operands
            .iter()
            .filter_map(|operand| self.evaluate(file, operand, depth + 1, terms));
        match operator.as_name()?.as_bytes() {
            b"Not" => values.next().map(|value| !value),
            b"And" => Some(values.all(|value| value)),
            b"Or" => Some(values.any(|value| value)),
            _ => None,
        }
    }

    /// Returns the name of the layer that content belongs to, if it belongs to just one.
    pub(super) fn name(&self, file: &File, membership: &Object) -> Option<Arc<str>> {
        let by_id = |id: ObjRef| -> Option<Arc<str>> {
            let layer = self.layers.layer(id)?;
            Some(Arc::from(layer.name.as_str()))
        };
        if let Some(name) = membership.as_reference().and_then(by_id) {
            return Some(name);
        }
        let resolved = file.resolve(membership);
        let groups = resolved.as_dict()?.get("OCGs")?;
        if let Some(name) = groups.as_reference().and_then(by_id) {
            return Some(name);
        }
        match references(&file.resolve(groups))[..] {
            [id] => by_id(id),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::testing::{file_with, id};

    /// Layers 10 to 13; 11 is off, 12 and 13 exclude each other.
    fn sample() -> File {
        file_with(
            "/OCProperties << /OCGs [10 0 R 11 0 R 12 0 R 13 0 R] \
             /D << /OFF [11 0 R 13 0 R] /RBGroups [[12 0 R 13 0 R]] /Locked [10 0 R] \
             /Order [10 0 R [11 0 R] [(Languages) 12 0 R 13 0 R]] \
             /AS [<< /Event /Print /OCGs [10 0 R] /Category [/Print] >> \
             << /Event /View /OCGs [12 0 R 13 0 R] /Category [/Language] >>] >> \
             /Configs [<< /Name (None) /BaseState /OFF >>] >>",
            &[
                (
                    10,
                    "<< /Type /OCG /Name (Draft) /Usage << /Print << /PrintState /OFF >> >> >>",
                ),
                (11, "<< /Type /OCG /Name (Notes) >>"),
                (
                    12,
                    "<< /Type /OCG /Name (en) /Usage << /Language << /Lang (en) /Preferred /ON >> >> >>",
                ),
                (
                    13,
                    "<< /Type /OCG /Name (de) /Usage << /Language << /Lang (de-AT) /Preferred /ON >> >> >>",
                ),
                (20, "<< /Type /OCMD /OCGs [10 0 R 11 0 R] /P /AllOn >>"),
                (21, "<< /Type /OCMD /OCGs [10 0 R 11 0 R] /P /AnyOff >>"),
                (
                    22,
                    "<< /Type /OCMD /VE [/And 10 0 R [/Not 11 0 R] [/Or 11 0 R 12 0 R]] >>",
                ),
                (23, "<< /Type /OCMD /OCGs [] >>"),
                (24, "24 0 R"),
            ],
        )
    }

    #[test]
    fn states_come_from_the_configuration() {
        let file = sample();
        let mut state = LayerState::new(Arc::new(Layers::read(&file)));
        assert_eq!(state.visibility(id(10)), Some(LayerVisibility::Shown));
        assert_eq!(state.visibility(id(11)), Some(LayerVisibility::Hidden));
        assert_eq!(state.visibility(id(99)), None);
        assert!(state.select_configuration(1));
        assert_eq!(state.visibility(id(10)), Some(LayerVisibility::Hidden));
        assert!(!state.select_configuration(2));
    }

    #[test]
    fn the_tree_has_labels_and_nesting() {
        let layers = Layers::read(&sample());
        let tree = &layers.configurations()[0].tree;
        let [
            LayerNode::Layer { children, .. },
            LayerNode::Label {
                text,
                children: languages,
            },
        ] = &tree[..]
        else {
            panic!("{tree:?}");
        };
        assert_eq!(children.len(), 1);
        assert_eq!((text.as_str(), languages.len()), ("Languages", 2));
    }

    #[test]
    fn memberships_combine_layers() {
        let file = sample();
        let state = LayerState::new(Arc::new(Layers::read(&file)));
        let visible = |number| state.is_visible(&file, &Object::Reference(id(number)), Usage::View);
        assert!(!visible(20));
        assert!(visible(21));
        assert!(visible(22));
        assert!(visible(23));
        assert!(visible(24));
    }

    #[test]
    fn printing_and_language_follow_usage() {
        let file = sample();
        let mut state = LayerState::new(Arc::new(Layers::read(&file)));
        let draft = Object::Reference(id(10));
        assert!(state.is_visible(&file, &draft, Usage::View));
        assert!(!state.is_visible(&file, &draft, Usage::Print));
        state.set_audience(LayerAudience {
            languages: vec!["fr".into(), "de".into()],
            ..LayerAudience::default()
        });
        assert!(state.is_visible(&file, &Object::Reference(id(13)), Usage::View));
        assert!(!state.is_visible(&file, &Object::Reference(id(12)), Usage::View));
        // What the user switches stays that way.
        state.set_visibility(id(10), LayerVisibility::Shown);
        assert!(state.is_visible(&file, &draft, Usage::Print));
    }

    #[test]
    fn showing_a_layer_hides_its_rivals() {
        let mut state = LayerState::new(Arc::new(Layers::read(&sample())));
        state.set_visibility(id(13), LayerVisibility::Shown);
        assert_eq!(state.visibility(id(12)), Some(LayerVisibility::Hidden));
        state.apply(&[(id(12), LayerSwitch::Toggle)], RadioGroups::Ignore);
        assert_eq!(state.visibility(id(13)), Some(LayerVisibility::Shown));
        assert_eq!(state.visibility(id(12)), Some(LayerVisibility::Shown));
    }

    #[test]
    fn zoom_export_view_and_locale_usage_evaluate_even_without_as_array() {
        let file = file_with(
            "/OCProperties << /OCGs [10 0 R 11 0 R 12 0 R 13 0 R] /D << /BaseState /ON >> >>",
            &[
                (
                    10,
                    "<< /Type /OCG /Name (Detail) /Usage << /Zoom << /min 1.5 /max 3.0 >> >> >>",
                ),
                (
                    11,
                    "<< /Type /OCG /Name (NoExport) /Usage << /Export << /ExportState /OFF >> /View << /ViewState /ON >> >> >>",
                ),
                (
                    12,
                    "<< /Type /OCG /Name (English) /Usage << /Language << /Lang (en) /Preferred /ON >> >> >>",
                ),
                (
                    13,
                    "<< /Type /OCG /Name (German) /Usage << /Language << /Lang (de) /Preferred /ON >> >> >>",
                ),
            ],
        );
        let mut state = LayerState::new(Arc::new(Layers::read(&file)));

        // Zoom at 1.0x hides Detail (`min 1.5`); zoom at 2.0x shows Detail; zoom at 3.5x hides it (`max 3.0`).
        state.set_zoom(Some(1.0));
        assert_eq!(
            state.effective_visibility(&file, id(10), Usage::View),
            Some(LayerVisibility::Hidden)
        );
        state.set_zoom(Some(2.0));
        assert_eq!(
            state.effective_visibility(&file, id(10), Usage::View),
            Some(LayerVisibility::Shown)
        );
        state.set_zoom(Some(3.5));
        assert_eq!(
            state.effective_visibility(&file, id(10), Usage::View),
            Some(LayerVisibility::Hidden)
        );

        // Export vs View usage states.
        assert_eq!(
            state.effective_visibility(&file, id(11), Usage::View),
            Some(LayerVisibility::Shown)
        );
        assert_eq!(
            state.effective_visibility(&file, id(11), Usage::Export),
            Some(LayerVisibility::Hidden)
        );

        // Locale parsing & Language usage evaluation.
        let parsed = parse_locale_tags(["de_AT.UTF-8:en_US", "C.UTF-8"]);
        assert_eq!(parsed, ["de-AT", "de", "en-US", "en"]);
        state.set_languages(parsed);
        assert_eq!(
            state.effective_visibility(&file, id(13), Usage::View),
            Some(LayerVisibility::Shown)
        );
        assert_eq!(
            state.effective_visibility(&file, id(12), Usage::View),
            Some(LayerVisibility::Hidden)
        );
    }
}
