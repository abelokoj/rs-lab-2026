//! Live `AccessKit` (`0.24`) screen-reader accessibility tree and action dispatcher.
//!
//! Maps open tabs, toolbar, active sidebar panels, modal dialogs, document reading-order
//! structure (headings, paragraphs, lists, code, tables, images with alt text, links), `AcroForm`
//! widgets (with checked/required/read-only/value states), and polite live status announcements
//! into an [`accesskit::TreeUpdate`].

use std::collections::HashMap;

use accesskit::{
    Action as A11yAction, ActionData, ActionRequest, Live, Node, NodeId, Rect as A11yRect, Role,
    Toggled, Tree, TreeId, TreeUpdate,
};
use rupdf_core::{Point, Rect};
use rupdf_display::LinkTarget;
use rupdf_pdf::content::LayerVisibility;
use rupdf_pdf::interactive::{FieldKind, FieldValue, Form};
use rupdf_pdf::syntax::ObjRef;
use rupdf_stext::{Block, BlockContent, Table, TextPage, TextRole};

use crate::actions::{Action, PanelKind, PlatformCommand};
use crate::panels::{FormsPanel, pdf_rect_to_page_rect};
use crate::tabs::{ModalDialog, STATUS_BAR_HEIGHT, TAB_BAR_HEIGHT, TOOLBAR_HEIGHT, ViewerApp};

/// Fixed root window [`NodeId`].
pub const ROOT_NODE_ID: NodeId = NodeId(1);
/// Fixed tab strip [`NodeId`].
const TABLIST_NODE_ID: NodeId = NodeId(2);
/// Fixed toolbar [`NodeId`].
const TOOLBAR_NODE_ID: NodeId = NodeId(3);
/// Fixed sidebar panel [`NodeId`].
const SIDEBAR_NODE_ID: NodeId = NodeId(4);
/// Fixed active document container [`NodeId`].
const DOCUMENT_NODE_ID: NodeId = NodeId(5);
/// Fixed live-announcement status bar [`NodeId`].
const STATUS_LIVE_NODE_ID: NodeId = NodeId(6);
/// Fixed modal dialog [`NodeId`].
const MODAL_NODE_ID: NodeId = NodeId(7);
/// Starting ID for dynamically allocated nodes.
const FIRST_DYNAMIC_ID: u64 = 100;

/// Target action associated with an interactive node in the built accessibility tree.
#[derive(Debug, Clone, PartialEq)]
pub enum A11yTarget {
    /// Switch to open tab `index`.
    SelectTab(usize),
    /// Trigger a viewer [`Action`].
    ViewerAction(Action),
    /// Activate a link target on the page or in the outline.
    ActivateLink(LinkTarget),
    /// Toggle an outline row's expansion state.
    ToggleOutlineRow(usize),
    /// Jump to thumbnail page `usize`.
    SelectThumbnailPage(usize),
    /// Toggle optional content layer `ObjRef`.
    ToggleLayer(ObjRef),
    /// Jump to search hit index.
    SelectSearchHit(usize),
    /// Focus or interact with an `AcroForm` field.
    FormField {
        /// 0-based page index containing the widget.
        page: usize,
        /// Field object reference.
        field_id: ObjRef,
        /// Widget annotation object reference.
        widget_id: Option<ObjRef>,
        /// Field kind for click/set-value routing.
        kind: FieldKind,
    },
    /// Jump to snapshot history index.
    JumpHistory(usize),
    /// Save unsaved edits and confirm active close/quit modal dialog.
    SaveAndConfirmModal,
    /// Confirm active modal dialog.
    ConfirmModal,
    /// Dismiss active modal dialog.
    DismissModal,
}

/// Stateful builder mapping [`ViewerApp`] state into an [`accesskit::TreeUpdate`] while retaining
/// node-ID to action bindings for incoming assistive technology [`ActionRequest`]s.
#[derive(Debug, Clone, Default)]
pub struct AccessibilityTreeBuilder {
    next_id: u64,
    targets: HashMap<NodeId, A11yTarget>,
}

impl AccessibilityTreeBuilder {
    /// Creates a new accessibility tree builder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: FIRST_DYNAMIC_ID,
            targets: HashMap::new(),
        }
    }

    fn alloc(&mut self) -> NodeId {
        let id = NodeId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Returns the interactive [`A11yTarget`] bound to `node_id` from the last built tree.
    #[must_use]
    pub fn target_for(&self, node_id: NodeId) -> Option<&A11yTarget> {
        self.targets.get(&node_id)
    }

    /// Builds a complete [`TreeUpdate`] describing the current window, tabs, toolbar, active
    /// sidebar panel, active document page (structured text, tables, images, links, `AcroForm`
    /// widgets), live status region, and any open modal dialog.
    pub fn build_tree(&mut self, app: &mut ViewerApp) -> TreeUpdate {
        self.next_id = FIRST_DYNAMIC_ID;
        self.targets.clear();

        let (win_w, win_h) = app.window_size;
        let win_bounds = A11yRect {
            x0: 0.0,
            y0: 0.0,
            x1: f64::from(win_w),
            y1: f64::from(win_h),
        };
        let scale = f64::from(app.ui_scale);

        let mut nodes: Vec<(NodeId, Node)> = Vec::new();
        let mut root_children: Vec<NodeId> = Vec::new();
        let mut focus_node = ROOT_NODE_ID;

        // 1. Tab strip
        let tab_h = f64::from(TAB_BAR_HEIGHT) * scale;
        let mut tablist = Node::new(Role::TabList);
        tablist.set_label("Open Documents");
        tablist.set_bounds(A11yRect {
            x0: 0.0,
            y0: 0.0,
            x1: f64::from(win_w),
            y1: tab_h,
        });
        let tab_count = app.tabs().len();
        let active_tab_idx = app.active_tab_index();
        for (idx, tab) in app.tabs().iter().enumerate() {
            let id = self.alloc();
            let mut node = Node::new(Role::Tab);
            let dirty = if tab.is_dirty() { " (modified)" } else { "" };
            node.set_label(format!("{}{dirty}", tab.title));
            node.set_selected(idx == active_tab_idx);
            node.set_position_in_set(idx + 1);
            node.set_size_of_set(tab_count);
            node.add_action(A11yAction::Click);
            node.add_action(A11yAction::Focus);
            self.targets.insert(id, A11yTarget::SelectTab(idx));
            tablist.push_child(id);
            nodes.push((id, node));
        }
        nodes.push((TABLIST_NODE_ID, tablist));
        root_children.push(TABLIST_NODE_ID);

        // 2. Toolbar
        let toolbar_h = f64::from(TOOLBAR_HEIGHT) * scale;
        let mut toolbar = Node::new(Role::Toolbar);
        toolbar.set_label("Viewer Toolbar");
        toolbar.set_bounds(A11yRect {
            x0: 0.0,
            y0: tab_h,
            x1: f64::from(win_w),
            y1: tab_h + toolbar_h,
        });
        let toolbar_actions = [
            ("Previous Page", Action::PrevPage),
            ("Next Page", Action::NextPage),
            ("Zoom Out", Action::ZoomOut),
            ("Zoom In", Action::ZoomIn),
            ("Fit Page Width", Action::FitWidth),
            ("Fit Whole Page", Action::FitPage),
            ("Toggle Dark Mode", Action::ToggleDarkMode),
            ("Toggle Outline", Action::ToggleOutline),
            ("Search", Action::FocusSearch),
            ("Help", Action::ToggleHelp),
        ];
        for (label, act) in toolbar_actions {
            let id = self.alloc();
            let mut btn = Node::new(Role::Button);
            btn.set_label(label);
            btn.add_action(A11yAction::Click);
            btn.add_action(A11yAction::Focus);
            self.targets.insert(id, A11yTarget::ViewerAction(act));
            toolbar.push_child(id);
            nodes.push((id, btn));
        }
        nodes.push((TOOLBAR_NODE_ID, toolbar));
        root_children.push(TOOLBAR_NODE_ID);

        // 3. Active Sidebar Panel
        if let Some(panel) = app.active_panel {
            let sidebar_w = f64::from(app.sidebar_width) * scale;
            let status_h = f64::from(STATUS_BAR_HEIGHT) * scale;
            let sidebar_bounds = A11yRect {
                x0: 0.0,
                y0: tab_h + toolbar_h,
                x1: sidebar_w,
                y1: (f64::from(win_h) - status_h).max(tab_h + toolbar_h),
            };
            let sidebar_node = self.build_sidebar_panel(app, panel, sidebar_bounds, &mut nodes);
            nodes.push((SIDEBAR_NODE_ID, sidebar_node));
            root_children.push(SIDEBAR_NODE_ID);
        }

        // 4. Document Content Tree (Structured Reading Order + Links + AcroForm Widgets)
        let origin = app.canvas_origin();
        let (cw, ch) = app.canvas_size();
        let doc_bounds = A11yRect {
            x0: f64::from(origin.x),
            y0: f64::from(origin.y),
            x1: f64::from(origin.x + cw),
            y1: f64::from(origin.y + ch),
        };
        let doc_focus = self.build_document_node(app, origin, doc_bounds, &mut nodes);
        if let Some(focused) = doc_focus {
            focus_node = focused;
        }
        root_children.push(DOCUMENT_NODE_ID);

        // 5. Polite Live Announcement Status Region
        let status_h = f64::from(STATUS_BAR_HEIGHT) * scale;
        let mut status = Node::new(Role::Label);
        status.set_live(Live::Polite);
        status.set_value(app.status_message.clone());
        status.set_bounds(A11yRect {
            x0: 0.0,
            y0: (f64::from(win_h) - status_h).max(0.0),
            x1: f64::from(win_w),
            y1: f64::from(win_h),
        });
        nodes.push((STATUS_LIVE_NODE_ID, status));
        root_children.push(STATUS_LIVE_NODE_ID);

        // 6. Active Modal Dialog
        if let Some(modal) = app.modal.clone() {
            let modal_node = self.build_modal_node(&modal, win_bounds, &mut nodes);
            nodes.push((MODAL_NODE_ID, modal_node));
            root_children.push(MODAL_NODE_ID);
            focus_node = MODAL_NODE_ID;
        }

        // 7. Root Window Node
        let mut root = Node::new(Role::Window);
        root.set_label(app.window_title());
        root.set_bounds(win_bounds);
        root.set_children(root_children);
        nodes.push((ROOT_NODE_ID, root));

        let mut tree = Tree::new(ROOT_NODE_ID);
        tree.toolkit_name = Some("RuPDF Viewer".to_owned());
        tree.toolkit_version = Some(env!("CARGO_PKG_VERSION").to_owned());

        TreeUpdate {
            nodes,
            tree: Some(tree),
            tree_id: TreeId::ROOT,
            focus: focus_node,
        }
    }

    fn build_sidebar_panel(
        &mut self,
        app: &ViewerApp,
        panel: PanelKind,
        bounds: A11yRect,
        nodes: &mut Vec<(NodeId, Node)>,
    ) -> Node {
        let role = match panel {
            PanelKind::Outline | PanelKind::Layers => Role::Tree,
            PanelKind::Search => Role::Search,
            PanelKind::Thumbnails
            | PanelKind::History
            | PanelKind::Annotations
            | PanelKind::AltText
            | PanelKind::Media => Role::List,
            _ => Role::Pane,
        };
        let mut container = Node::new(role);
        container.set_label(panel.title());
        container.set_bounds(bounds);

        let Some(tab) = app.active_tab() else {
            return container;
        };

        match panel {
            PanelKind::Outline => {
                for (idx, row) in tab.outline.rows().iter().enumerate() {
                    let id = self.alloc();
                    let mut item = Node::new(Role::TreeItem);
                    item.set_label(row.title.clone());
                    item.set_level(row.depth + 1);
                    if row.has_children {
                        item.set_expanded(row.expanded);
                        item.add_action(A11yAction::Expand);
                        item.add_action(A11yAction::Collapse);
                    }
                    item.add_action(A11yAction::Click);
                    if let Some(target) = &row.target {
                        self.targets
                            .insert(id, A11yTarget::ActivateLink(target.clone()));
                    } else {
                        self.targets.insert(id, A11yTarget::ToggleOutlineRow(idx));
                    }
                    container.push_child(id);
                    nodes.push((id, item));
                }
            }
            PanelKind::Thumbnails => {
                let total = tab.viewport.page_count();
                let active = tab.viewport.current_page();
                for page in 0..total.min(200) {
                    let id = self.alloc();
                    let mut item = Node::new(Role::ListItem);
                    item.set_label(format!("Page {}", page + 1));
                    item.set_selected(page == active);
                    item.add_action(A11yAction::Click);
                    self.targets
                        .insert(id, A11yTarget::SelectThumbnailPage(page));
                    container.push_child(id);
                    nodes.push((id, item));
                }
            }
            PanelKind::Layers => {
                for row in tab.layers.rows() {
                    let id = self.alloc();
                    let mut item = Node::new(Role::CheckBox);
                    let suffix = if row.locked { " (locked)" } else { "" };
                    item.set_label(format!("{}{suffix}", row.name));
                    if let Some(vis) = row.visibility {
                        item.set_toggled(Toggled::from(vis == LayerVisibility::Shown));
                    }
                    if row.locked {
                        item.set_disabled();
                    } else if let Some(layer_id) = row.id {
                        item.add_action(A11yAction::Click);
                        self.targets.insert(id, A11yTarget::ToggleLayer(layer_id));
                    }
                    container.push_child(id);
                    nodes.push((id, item));
                }
            }
            PanelKind::Search => {
                let query_id = self.alloc();
                let mut search_box = Node::new(Role::SearchInput);
                search_box.set_label("Find in document");
                search_box.set_value(tab.search.query.clone());
                container.push_child(query_id);
                nodes.push((query_id, search_box));

                for (idx, hit) in tab.search.hits.iter().take(100).enumerate() {
                    let id = self.alloc();
                    let mut item = Node::new(Role::ListItem);
                    item.set_label(format!("Match {} on page {}", idx + 1, hit.page + 1));
                    item.set_selected(tab.search.active_hit == Some(idx));
                    item.add_action(A11yAction::Click);
                    self.targets.insert(id, A11yTarget::SelectSearchHit(idx));
                    container.push_child(id);
                    nodes.push((id, item));
                }
            }
            PanelKind::History => {
                if let Some(history) = &tab.history {
                    let cur = history.position();
                    for (idx, entry) in history.entries().iter().enumerate() {
                        let id = self.alloc();
                        let mut item = Node::new(Role::ListItem);
                        item.set_label(entry.name.clone());
                        item.set_selected(idx == cur);
                        item.add_action(A11yAction::Click);
                        self.targets.insert(id, A11yTarget::JumpHistory(idx));
                        container.push_child(id);
                        nodes.push((id, item));
                    }
                }
            }
            PanelKind::Annotations => {
                for annot in &tab.annotations.page_annotations {
                    let id = self.alloc();
                    let mut item = Node::new(Role::ListItem);
                    let desc = if annot.contents.is_empty() {
                        annot.subtype_name.clone()
                    } else {
                        format!("{}: {}", annot.subtype_name, annot.contents)
                    };
                    item.set_label(desc);
                    container.push_child(id);
                    nodes.push((id, item));
                }
            }
            PanelKind::Forms => {
                for field in &tab.forms.fields {
                    let id = self.alloc();
                    let mut item = Node::new(Role::ListItem);
                    item.set_label(field.full_name.clone());
                    container.push_child(id);
                    nodes.push((id, item));
                }
            }
            PanelKind::Signatures => {
                for report in &tab.signatures.reports {
                    let id = self.alloc();
                    let mut item = Node::new(Role::ListItem);
                    let signer = report.signer_name.as_deref().unwrap_or("Unknown signer");
                    item.set_label(format!("{}: {signer}", report.field_name));
                    container.push_child(id);
                    nodes.push((id, item));
                }
            }
            PanelKind::Redaction => {
                let id = self.alloc();
                let mut item = Node::new(Role::Label);
                item.set_value(format!(
                    "{} pending redaction area(s)",
                    tab.redaction.pending_areas.len()
                ));
                container.push_child(id);
                nodes.push((id, item));
            }
            PanelKind::JsConsole => {
                let id = self.alloc();
                let mut log = Node::new(Role::Log);
                log.set_label("JavaScript Console Output");
                let combined: String = tab
                    .js_console
                    .logs
                    .iter()
                    .rev()
                    .take(20)
                    .rev()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                log.set_value(combined);
                container.push_child(id);
                nodes.push((id, log));
            }
            PanelKind::Color => {
                let id = self.alloc();
                let mut info = Node::new(Role::Label);
                info.set_value(format!(
                    "Color filter: {:?}, ICC: {}, Overprint: {}, NightLight: {}",
                    tab.color.settings.filter_mode,
                    tab.color.settings.icc_enabled,
                    tab.color.settings.overprint_emulation,
                    tab.color.settings.night_light.enabled
                ));
                container.push_child(id);
                nodes.push((id, info));
            }
            PanelKind::AltText => {
                for item in &tab.alt_text.items {
                    let id = self.alloc();
                    let mut row = Node::new(Role::ListItem);
                    let desc = item.current_alt.as_deref().unwrap_or(&item.suggested_alt);
                    let status = if item.approved { "approved" } else { "pending" };
                    row.set_label(format!(
                        "Figure {} ({status}): {desc}",
                        item.figure_index + 1
                    ));
                    container.push_child(id);
                    nodes.push((id, row));
                }
            }
            PanelKind::Media => {
                for item in &tab.media.items {
                    let id = self.alloc();
                    let mut row = Node::new(Role::ListItem);
                    row.set_label(format!(
                        "{}: {} ({:?})",
                        item.kind.label(),
                        item.title,
                        item.consent
                    ));
                    container.push_child(id);
                    nodes.push((id, row));
                }
            }
        }
        container
    }

    fn build_document_node(
        &mut self,
        app: &mut ViewerApp,
        origin: Point,
        doc_bounds: A11yRect,
        nodes: &mut Vec<(NodeId, Node)>,
    ) -> Option<NodeId> {
        let mut doc_node = Node::new(Role::PdfRoot);
        doc_node.set_bounds(doc_bounds);

        let Some(tab) = app.active_tab_mut() else {
            doc_node.set_label("No document open");
            nodes.push((DOCUMENT_NODE_ID, doc_node));
            return None;
        };

        let page_idx = tab.viewport.current_page();
        doc_node.set_label(format!("{} - Page {}", tab.title, tab.current_page_label()));

        if tab.document.needs_password() || tab.viewport.page_count() == 0 {
            nodes.push((DOCUMENT_NODE_ID, doc_node));
            return None;
        }

        let placements = tab.viewport.placements();
        let placement = placements.iter().find(|p| p.page == page_idx).copied();
        let (scroll_x, scroll_y) = tab.viewport.scroll();
        let map_rect = |page_rect: Rect| -> A11yRect {
            let Some(placed) = placement else {
                return doc_bounds;
            };
            let p0 = placed.page_to_canvas(Point::new(page_rect.x0, page_rect.y0));
            let p1 = placed.page_to_canvas(Point::new(page_rect.x1, page_rect.y1));
            let x0 = f64::from(origin.x + p0.x.min(p1.x) - scroll_x);
            let y0 = f64::from(origin.y + p0.y.min(p1.y) - scroll_y);
            let x1 = f64::from(origin.x + p0.x.max(p1.x) - scroll_x);
            let y1 = f64::from(origin.y + p0.y.max(p1.y) - scroll_y);
            A11yRect { x0, y0, x1, y1 }
        };

        // 1. Structured reading-order content from `rupdf-stext`.
        if let Ok(text_page) = tab.text_page(page_idx) {
            for block in text_page.blocks() {
                if let Some(child_id) = self.emit_stext_block(&text_page, block, &map_rect, nodes) {
                    doc_node.push_child(child_id);
                }
            }
        }

        // 2. Interactive links on the current page.
        if let Ok(links) = tab.page_links(page_idx) {
            let links_cloned = links.to_vec();
            for link in links_cloned {
                let id = self.alloc();
                let mut node = Node::new(Role::Link);
                let label = link
                    .description
                    .clone()
                    .unwrap_or_else(|| match &link.target {
                        LinkTarget::Internal(dest) => format!("Link to page {}", dest.page + 1),
                        LinkTarget::Uri(u) => u.clone(),
                        LinkTarget::File { path, .. } => format!("File link: {path}"),
                        LinkTarget::Named(name) => format!("Destination {name}"),
                        _ => "Link".to_owned(),
                    });
                node.set_label(label);
                if let LinkTarget::Uri(uri) = &link.target {
                    node.set_url(uri.clone());
                }
                if let Some(first) = link.areas.first() {
                    node.set_bounds(map_rect(first.bounds()));
                }
                node.add_action(A11yAction::Click);
                node.add_action(A11yAction::Focus);
                self.targets
                    .insert(id, A11yTarget::ActivateLink(link.target));
                doc_node.push_child(id);
                nodes.push((id, node));
            }
        }

        // 3. Interactive AcroForm widgets on the current page.
        let mut focused_node: Option<NodeId> = None;
        let focused_widget = tab.forms.interaction.focused();
        if let Some(file) = tab.document.pdf_file().cloned() {
            let form = Form::new(&file);
            for field in form.fields() {
                let Some(kind) = field.kind() else {
                    continue;
                };
                let Some(field_id) = field.id() else {
                    continue;
                };
                for widget in field.widgets() {
                    if widget.page() != Some(page_idx) {
                        continue;
                    }
                    let id = self.alloc();
                    let role = match kind {
                        FieldKind::Text if field.is_password() => Role::PasswordInput,
                        FieldKind::Text if field.is_multiline() => Role::MultilineTextInput,
                        FieldKind::Text => Role::TextInput,
                        FieldKind::CheckBox => Role::CheckBox,
                        FieldKind::RadioGroup => Role::RadioButton,
                        FieldKind::PushButton | FieldKind::Signature => Role::Button,
                        FieldKind::ComboBox if field.is_editable() => Role::EditableComboBox,
                        FieldKind::ComboBox => Role::ComboBox,
                        FieldKind::ListBox => Role::ListBox,
                    };
                    let mut node = Node::new(role);
                    let label = field
                        .alternate_name()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| field.full_name().to_owned());
                    node.set_label(label);
                    if field.is_read_only() {
                        node.set_read_only();
                    }
                    if field.is_required() {
                        node.set_required();
                    }
                    match field.value() {
                        FieldValue::Text(s) => node.set_value(s),
                        FieldValue::Choices(list) => node.set_value(list.join(", ")),
                        FieldValue::Button(_) => {
                            node.set_toggled(Toggled::from(field.is_checked()));
                        }
                        FieldValue::None => {}
                    }
                    let page_rect = pdf_rect_to_page_rect(&file, page_idx, widget.rect());
                    node.set_bounds(map_rect(page_rect));
                    node.add_action(A11yAction::Focus);
                    node.add_action(A11yAction::Click);
                    if matches!(kind, FieldKind::Text | FieldKind::ComboBox)
                        && !field.is_read_only()
                    {
                        node.add_action(A11yAction::SetValue);
                    }
                    if focused_widget == widget.id().map(|wid| (page_idx, wid)) {
                        focused_node = Some(id);
                    }
                    self.targets.insert(
                        id,
                        A11yTarget::FormField {
                            page: page_idx,
                            field_id,
                            widget_id: widget.id(),
                            kind,
                        },
                    );
                    doc_node.push_child(id);
                    nodes.push((id, node));
                }
            }
        }

        nodes.push((DOCUMENT_NODE_ID, doc_node));
        focused_node
    }

    fn emit_stext_block(
        &mut self,
        text_page: &TextPage,
        block: &Block,
        map_rect: &dyn Fn(Rect) -> A11yRect,
        nodes: &mut Vec<(NodeId, Node)>,
    ) -> Option<NodeId> {
        match &block.content {
            BlockContent::Text(tb) => {
                let role = match tb.role {
                    TextRole::Heading(_) => Role::Heading,
                    TextRole::ListItem => Role::ListItem,
                    TextRole::Code => Role::Code,
                    TextRole::Caption => Role::Caption,
                    TextRole::Footnote => Role::Note,
                    TextRole::Header => Role::DocPageHeader,
                    TextRole::Footer => Role::DocPageFooter,
                    _ => Role::Paragraph,
                };
                let container_id = self.alloc();
                let mut container = Node::new(role);
                if let TextRole::Heading(level) = tb.role {
                    container.set_level(usize::from(level.clamp(1, 6)));
                }
                container.set_bounds(map_rect(block.bbox));
                for line in text_page.block_lines(tb) {
                    let line_text = text_page.line_text(line);
                    if line_text.is_empty() {
                        continue;
                    }
                    let run_id = self.alloc();
                    let mut run = Node::new(Role::TextRun);
                    let char_lengths: Box<[u8]> = line_text
                        .chars()
                        .map(|ch| u8::try_from(ch.len_utf8()).unwrap_or(1))
                        .collect();
                    run.set_value(line_text);
                    run.set_character_lengths(char_lengths);
                    run.set_bounds(map_rect(line.bbox));
                    container.push_child(run_id);
                    nodes.push((run_id, run));
                }
                nodes.push((container_id, container));
                Some(container_id)
            }
            BlockContent::Image(img) => {
                let id = self.alloc();
                let mut node = Node::new(Role::Image);
                let alt = img
                    .alternate
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Document image");
                node.set_label(alt.to_owned());
                node.set_bounds(map_rect(block.bbox));
                nodes.push((id, node));
                Some(id)
            }
            BlockContent::Grid(table) => {
                Some(self.emit_table(text_page, table, block.bbox, map_rect, nodes))
            }
            BlockContent::Structure(sb) => {
                let id = self.alloc();
                let mut node = Node::new(Role::Section);
                node.set_label(sb.name.to_string());
                node.set_bounds(map_rect(block.bbox));
                for child in &sb.children {
                    if let Some(cid) = self.emit_stext_block(text_page, child, map_rect, nodes) {
                        node.push_child(cid);
                    }
                }
                nodes.push((id, node));
                Some(id)
            }
            _ => None,
        }
    }

    fn emit_table(
        &mut self,
        text_page: &TextPage,
        table: &Table,
        bbox: Rect,
        map_rect: &dyn Fn(Rect) -> A11yRect,
        nodes: &mut Vec<(NodeId, Node)>,
    ) -> NodeId {
        let table_id = self.alloc();
        let mut table_node = Node::new(Role::Table);
        table_node.set_row_count(table.rows());
        table_node.set_column_count(table.columns());
        table_node.set_bounds(map_rect(bbox));

        for r in 0..table.rows() {
            let row_id = self.alloc();
            let mut row_node = Node::new(Role::Row);
            row_node.set_row_index(r);
            for cell in table.cells.iter().filter(|c| c.row as usize == r) {
                let cell_id = self.alloc();
                let is_header = cell.row < table.header_rows;
                let mut cell_node = Node::new(if is_header {
                    Role::ColumnHeader
                } else {
                    Role::Cell
                });
                cell_node.set_row_index(cell.row as usize);
                cell_node.set_column_index(cell.column as usize);
                cell_node.set_row_span(cell.row_span.max(1) as usize);
                cell_node.set_column_span(cell.column_span.max(1) as usize);
                cell_node.set_bounds(map_rect(cell.bbox));
                for blk in &cell.blocks {
                    if let Some(cid) = self.emit_stext_block(text_page, blk, map_rect, nodes) {
                        cell_node.push_child(cid);
                    }
                }
                row_node.push_child(cell_id);
                nodes.push((cell_id, cell_node));
            }
            table_node.push_child(row_id);
            nodes.push((row_id, row_node));
        }

        nodes.push((table_id, table_node));
        table_id
    }

    fn build_modal_node(
        &mut self,
        modal: &ModalDialog,
        bounds: A11yRect,
        nodes: &mut Vec<(NodeId, Node)>,
    ) -> Node {
        let mut dialog = Node::new(Role::Dialog);
        dialog.set_modal();
        dialog.set_bounds(bounds);
        let title = match modal {
            ModalDialog::Help => "Keyboard Shortcuts Help",
            ModalDialog::DocInfo => "Document Information",
            ModalDialog::PasswordPrompt { .. } => "Password Required",
            ModalDialog::ConfirmExternalUri { .. } => "Confirm External Link",
            ModalDialog::ConfirmRemoteFile { .. } => "Confirm Open Remote File",
            ModalDialog::ConfirmLaunch { .. } => "Confirm Launch Application",
            ModalDialog::ConfirmCloseTab { .. } | ModalDialog::ConfirmQuitUnsaved { .. } => {
                "Unsaved Changes"
            }
            ModalDialog::JsConsentPrompt => "Enable Document JavaScript",
            ModalDialog::Pkcs12PasswordPrompt { .. } => "Certificate Password Required",
        };
        dialog.set_label(title);

        if matches!(
            modal,
            ModalDialog::ConfirmCloseTab { .. } | ModalDialog::ConfirmQuitUnsaved { .. }
        ) {
            let save_id = self.alloc();
            let mut save_btn = Node::new(Role::DefaultButton);
            save_btn.set_label("Save");
            save_btn.add_action(A11yAction::Click);
            self.targets
                .insert(save_id, A11yTarget::SaveAndConfirmModal);
            dialog.push_child(save_id);
            nodes.push((save_id, save_btn));
        }

        let ok_id = self.alloc();
        let mut ok_btn = Node::new(Role::DefaultButton);
        ok_btn.set_label(
            if matches!(
                modal,
                ModalDialog::ConfirmCloseTab { .. } | ModalDialog::ConfirmQuitUnsaved { .. }
            ) {
                "Discard"
            } else {
                "Confirm"
            },
        );
        ok_btn.add_action(A11yAction::Click);
        self.targets.insert(ok_id, A11yTarget::ConfirmModal);
        dialog.push_child(ok_id);
        nodes.push((ok_id, ok_btn));

        let cancel_id = self.alloc();
        let mut cancel_btn = Node::new(Role::Button);
        cancel_btn.set_label("Cancel");
        cancel_btn.add_action(A11yAction::Click);
        self.targets.insert(cancel_id, A11yTarget::DismissModal);
        dialog.push_child(cancel_id);
        nodes.push((cancel_id, cancel_btn));

        dialog
    }

    /// Dispatches an assistive technology [`ActionRequest`] against `app`.
    pub fn handle_action_request(
        &self,
        app: &mut ViewerApp,
        request: &ActionRequest,
    ) -> Vec<PlatformCommand> {
        let Some(target) = self.targets.get(&request.target_node).cloned() else {
            return Vec::new();
        };
        let cancel = app.cancel.clone();
        match target {
            A11yTarget::SelectTab(idx) => {
                app.select_tab(idx);
                vec![
                    PlatformCommand::SetWindowTitle(app.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            A11yTarget::ViewerAction(act) => app.handle_action(act, None),
            A11yTarget::ActivateLink(link) => app.activate_link_target(&link),
            A11yTarget::ToggleOutlineRow(idx) => {
                if let Some(tab) = app.active_tab_mut() {
                    tab.outline.toggle_row(idx);
                }
                vec![
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            A11yTarget::SelectThumbnailPage(page) => {
                if let Some(tab) = app.active_tab_mut() {
                    tab.viewport.jump_to_page_immediate(page);
                    tab.on_page_changed(&cancel);
                }
                app.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(app.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            A11yTarget::ToggleLayer(layer_id) => {
                if let Some(tab) = app.active_tab_mut()
                    && tab.layers.toggle_layer(layer_id).is_ok()
                {
                    tab.cache.bump_generation();
                }
                app.schedule_visible_tiles();
                vec![
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            A11yTarget::SelectSearchHit(idx) => {
                if let Some(tab) = app.active_tab_mut()
                    && let Some(hit) = tab.search.hits.get(idx).cloned()
                {
                    tab.search.active_hit = Some(idx);
                    tab.viewport.jump_to_page_immediate(hit.page);
                    tab.on_page_changed(&cancel);
                }
                app.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(app.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            A11yTarget::FormField { field_id, kind, .. } => {
                if request.action == A11yAction::SetValue
                    && let Some(ActionData::Value(val)) = &request.data
                    && let Some(tab) = app.active_tab_mut()
                    && let Some(file) = tab.document.pdf_file().cloned()
                    && let Ok(updated) = FormsPanel::set_field_value_no_js(
                        &file,
                        field_id,
                        &FieldValue::Text(val.to_string()),
                    )
                {
                    let _ = tab.commit_pdf_snapshot("Accessible form edit", updated, &cancel);
                    app.schedule_visible_tiles();
                    return vec![
                        PlatformCommand::SetWindowTitle(app.window_title()),
                        PlatformCommand::RefreshAccessibility,
                        PlatformCommand::RequestRedraw,
                    ];
                }
                if request.action == A11yAction::Click
                    && kind == FieldKind::CheckBox
                    && let Some(tab) = app.active_tab_mut()
                    && let Some(file) = tab.document.pdf_file().cloned()
                {
                    let checked = Form::new(&file)
                        .find_by_id(field_id)
                        .is_some_and(|f| f.is_checked());
                    let next = if checked {
                        FieldValue::Button("Off".to_owned())
                    } else {
                        FieldValue::Button("Yes".to_owned())
                    };
                    if let Ok(updated) = FormsPanel::set_field_value_no_js(&file, field_id, &next) {
                        let _ = tab.commit_pdf_snapshot("Toggle checkbox", updated, &cancel);
                        app.schedule_visible_tiles();
                        return vec![
                            PlatformCommand::SetWindowTitle(app.window_title()),
                            PlatformCommand::RefreshAccessibility,
                            PlatformCommand::RequestRedraw,
                        ];
                    }
                }
                Vec::new()
            }
            A11yTarget::JumpHistory(idx) => {
                if let Some(tab) = app.active_tab_mut() {
                    let _ = tab.jump_history(idx, &cancel);
                }
                app.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(app.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            A11yTarget::SaveAndConfirmModal => app.save_and_confirm_modal(),
            A11yTarget::ConfirmModal => app.confirm_modal(),
            A11yTarget::DismissModal => app.dismiss_modal(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_pdf::interactive::{Appearances, FormEdit};
    use rupdf_pdf::resource::LoaderOptions;
    use rupdf_pdf::syntax::write::{WriteOptions, write};
    use rupdf_pdf::syntax::{Dict, Edit, File as PdfFile, Object, Stream};

    use super::*;
    use crate::cli::ViewerConfig;

    fn sample_form_and_text_pdf() -> Arc<[u8]> {
        let mut edit = Edit::new(&PdfFile::empty());
        let mut font = Dict::new();
        font.set("Type", Object::name("Font"));
        font.set("Subtype", Object::name("Type1"));
        font.set("BaseFont", Object::name("Helvetica"));
        let font_ref = edit.add(font);
        let content = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 18 Tf 40 720 Td (Accessible Title) Tj ET".to_vec(),
        ));
        let mut fonts = Dict::new();
        fonts.set("F1", font_ref);
        let mut res = Dict::new();
        res.set("Font", fonts);
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(500),
                Object::Int(800),
            ],
        );
        page.set("Resources", res);
        page.set("Contents", content);
        edit.insert_page(0, page).expect("page");

        let mut looks = Appearances::new(LoaderOptions::default());
        FormEdit::new(&mut edit)
            .create_field(
                0,
                "agree",
                FieldKind::CheckBox,
                Rect::new(40.0, 600.0, 60.0, 620.0),
                &mut looks,
            )
            .expect("checkbox");
        looks.finish(&mut edit).expect("fonts");

        let bytes = write(&edit.commit(), &WriteOptions::default()).expect("write");
        Arc::from(bytes)
    }

    #[test]
    fn builds_valid_accesskit_tree_with_text_form_and_live_status() {
        let mut app = ViewerApp::new(ViewerConfig::default());
        app.open_bytes("accessible.pdf", sample_form_and_text_pdf(), None)
            .expect("open");

        let mut builder = AccessibilityTreeBuilder::new();
        let update = builder.build_tree(&mut app);

        assert_eq!(update.tree_id, TreeId::ROOT);
        assert!(update.tree.is_some());
        assert!(
            update
                .nodes
                .iter()
                .any(|(id, n)| *id == ROOT_NODE_ID && n.role() == Role::Window)
        );
        assert!(
            update
                .nodes
                .iter()
                .any(|(id, n)| *id == STATUS_LIVE_NODE_ID && n.live() == Some(Live::Polite))
        );
        // Verify TextRun extracted from page has valid UTF-8 character_lengths.
        let text_run = update
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::TextRun)
            .map(|(_, n)| n);
        assert!(text_run.is_some());
        if let Some(run) = text_run {
            let val = run.value().unwrap_or("");
            let sum: usize = run
                .character_lengths()
                .iter()
                .map(|&b| usize::from(b))
                .sum();
            assert_eq!(sum, val.len());
        }

        // Verify checkbox node exists and responds to Click ActionRequest.
        let (cb_id, _) = update
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::CheckBox)
            .expect("checkbox node");
        let cmds = builder.handle_action_request(
            &mut app,
            &ActionRequest {
                action: A11yAction::Click,
                target_tree: TreeId::ROOT,
                target_node: *cb_id,
                data: None,
            },
        );
        assert!(!cmds.is_empty());
        let checked = Form::new(
            app.active_tab()
                .expect("tab")
                .document
                .pdf_file()
                .expect("pdf"),
        )
        .find("agree")
        .expect("field")
        .is_checked();
        assert!(checked);
    }
}
