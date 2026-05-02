use crate::annicuration::AnnicurationProjectConfig;
use crate::annicuration::EnsureDecompressedRequest;
use crate::annicuration::EventProjection;
use crate::annicuration::IndicationPolarity;
use crate::annicuration::ProjectedIndication;
use crate::annicuration::normalize_indication;
use crate::hyper::BackupArchive;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
use crate::ui::preview::PreviewCache;
use crate::ui::preview::PreviewCacheStats;
use crate::ui::preview::PreviewLoadResult;
use crate::ui::state::BackupTreeState;
use crate::ui::state::HyperBackupUiState;
use crate::ui::state::PreviewWorkspaceState;
use crate::ui::state::SelectedEntry;
use crate::ui::state::SelectionRequest;
use crate::ui::state::VisibleTreeEntry;
use eframe::egui;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum HyperBackupUiPane {
    BackupTree,
    PreviewWorkspace,
    Indications,
    IndicatedItems,
    ExtractionQueue,
    Inspector,
}

impl HyperBackupUiPane {
    fn title(&self) -> &'static str {
        match self {
            Self::BackupTree => "Backup Tree",
            Self::PreviewWorkspace => "Preview Workspace",
            Self::Indications => "Indications",
            Self::IndicatedItems => "Indicated Items",
            Self::ExtractionQueue => "Extraction Queue",
            Self::Inspector => "Inspector",
        }
    }
}

pub struct HyperBackupUiBehavior<'a> {
    archive: &'a BackupArchive,
    state: &'a mut HyperBackupUiState,
    project_config: Option<&'a AnnicurationProjectConfig>,
    projection: Option<&'a EventProjection>,
    queue_snapshot: Option<&'a DecompressionQueueSnapshot>,
    actions: &'a mut Vec<HyperBackupUiAction>,
}

impl<'a> HyperBackupUiBehavior<'a> {
    pub fn new(
        archive: &'a BackupArchive,
        state: &'a mut HyperBackupUiState,
        project_config: Option<&'a AnnicurationProjectConfig>,
        projection: Option<&'a EventProjection>,
        queue_snapshot: Option<&'a DecompressionQueueSnapshot>,
        actions: &'a mut Vec<HyperBackupUiAction>,
    ) -> Self {
        Self {
            archive,
            state,
            project_config,
            projection,
            queue_snapshot,
            actions,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyperBackupUiAction {
    RequestSelection {
        path: VirtualPath,
        entry: DirectoryEntry,
        request: SelectionRequest,
    },
    ChangeIndication {
        virtual_paths: Vec<VirtualPath>,
        indication: String,
        polarity: IndicationPolarity,
    },
    ToggleDecompressIndication {
        indication: String,
        enabled: bool,
    },
    SyncDecompressionQueue,
    SetDecompressionPaused(bool),
    SetDecompressionConcurrency(usize),
    DequeueDecompression(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecompressionQueueSnapshot {
    pub pending: Vec<EnsureDecompressedRequest>,
    pub running: Vec<EnsureDecompressedRequest>,
    pub completed: Vec<DecompressionJobSummarySnapshot>,
    pub paused: bool,
    pub concurrency_limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecompressionJobSummarySnapshot {
    pub virtual_path: String,
    pub indication: String,
    pub output_path: PathBuf,
    pub status: String,
}

impl egui_tiles::Behavior<HyperBackupUiPane> for HyperBackupUiBehavior<'_> {
    fn tab_title_for_pane(&mut self, pane: &HyperBackupUiPane) -> egui::WidgetText {
        pane.title().into()
    }

    fn pane_ui(
        &mut self,
        ui: &mut egui::Ui,
        _tile_id: egui_tiles::TileId,
        pane: &mut HyperBackupUiPane,
    ) -> egui_tiles::UiResponse {
        match pane {
            // ui[impl layout.includes-backup-tree-pane]
            // ui[impl tree.rooted-at-virtual-root]
            HyperBackupUiPane::BackupTree => {
                draw_backup_tree_pane(ui, self.archive, self.state.backup_tree_mut(), self.actions);
            }
            // ui[impl layout.includes-preview-workspace-pane]
            HyperBackupUiPane::PreviewWorkspace => {
                let latest_selection = self
                    .state
                    .backup_tree()
                    .most_recently_selected_entry()
                    .cloned();
                let pending_selection_path = self
                    .state
                    .backup_tree()
                    .pending_selection_path()
                    .map(ToOwned::to_owned);
                let selected_entries = self.state.backup_tree().selected_entries();
                let (preview_cache, preview_workspace) =
                    self.state.preview_cache_and_workspace_mut();
                draw_preview_workspace_pane(
                    ui,
                    self.archive,
                    latest_selection.as_ref(),
                    pending_selection_path.as_deref(),
                    &selected_entries,
                    preview_cache,
                    preview_workspace,
                );
            }
            HyperBackupUiPane::Indications => draw_indications_pane(
                ui,
                self.state.backup_tree().selected_entries().as_slice(),
                self.project_config,
                self.projection,
                self.actions,
            ),
            HyperBackupUiPane::IndicatedItems => draw_indicated_items_pane(
                ui,
                self.archive,
                self.state.backup_tree_mut(),
                self.projection,
                self.actions,
            ),
            // ui[impl layout.includes-queue-pane]
            HyperBackupUiPane::ExtractionQueue => {
                draw_extraction_queue_pane(
                    ui,
                    self.project_config,
                    self.queue_snapshot,
                    self.actions,
                );
            }
            HyperBackupUiPane::Inspector => draw_inspector_pane(
                ui,
                self.archive,
                self.state.backup_tree(),
                self.state.preview_cache().stats(),
                self.projection,
            ),
        }

        egui_tiles::UiResponse::None
    }

    fn simplification_options(&self) -> egui_tiles::SimplificationOptions {
        egui_tiles::SimplificationOptions {
            all_panes_must_have_tabs: true,
            ..Default::default()
        }
    }
}

// ui[impl layout.uses-egui-tiles]
pub fn create_default_tree() -> egui_tiles::Tree<HyperBackupUiPane> {
    let mut tiles = egui_tiles::Tiles::default();

    let backup_tree = tiles.insert_pane(HyperBackupUiPane::BackupTree);
    let preview_workspace = tiles.insert_pane(HyperBackupUiPane::PreviewWorkspace);
    let indications = tiles.insert_pane(HyperBackupUiPane::Indications);
    let indicated_items = tiles.insert_pane(HyperBackupUiPane::IndicatedItems);
    let extraction_queue = tiles.insert_pane(HyperBackupUiPane::ExtractionQueue);
    let inspector = tiles.insert_pane(HyperBackupUiPane::Inspector);

    let preview_column =
        tiles.insert_vertical_tile(vec![preview_workspace, indications, inspector]);
    let right_column = tiles.insert_vertical_tile(vec![indicated_items, extraction_queue]);
    let root = tiles.insert_horizontal_tile(vec![backup_tree, preview_column, right_column]);

    egui_tiles::Tree::new("teamy_hyper_backup_explorer_ui", root, tiles)
}

fn draw_backup_tree_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    let root = VirtualPath::default();

    ui.label("Virtual backup tree");
    ui.label("Ctrl-click toggles items. Shift-click selects a visible range.");
    ui.separator();
    tree_state.ensure_loaded(archive, &root);

    let output = egui::ScrollArea::vertical()
        .id_salt("backup_tree_scroll")
        .auto_shrink([false, false])
        .vertical_scroll_offset(tree_state.scroll_offset_y())
        .show_viewport(ui, |ui, _viewport| {
            if let Some(error) = tree_state.load_error(&root) {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("Failed to load /: {error}"),
                );
                return;
            }

            let visible_entries = tree_state.visible_entries();
            if visible_entries.is_empty() {
                ui.label("No shares discovered yet.");
                return;
            }

            for visible_entry in &visible_entries {
                draw_tree_row(ui, archive, tree_state, &visible_entries, visible_entry, actions);
            }
        });
    tree_state.set_scroll_offset_y(output.state.offset.y);
}

fn draw_extraction_queue_pane(
    ui: &mut egui::Ui,
    project_config: Option<&AnnicurationProjectConfig>,
    queue_snapshot: Option<&DecompressionQueueSnapshot>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    ui.label("Extraction queue");
    ui.separator();
    let Some(snapshot) = queue_snapshot else {
        ui.label("Open a project to enable decompression queue controls.");
        return;
    };
    if let Some(project_config) = project_config {
        ui.label("Synced indications");
        ui.horizontal_wrapped(|ui| {
            for indication in &project_config.indication_presets {
                let enabled = project_config
                    .decompress_indications
                    .iter()
                    .any(|configured| normalize_indication(configured) == normalize_indication(indication));
                let mut button = egui::Button::new(indication);
                if enabled {
                    button = button
                        .fill(ui.visuals().selection.bg_fill)
                        .stroke(ui.visuals().selection.stroke);
                }
                if ui
                    .add(button)
                    .on_hover_text("Things tagged with this indication are going to be synced.")
                    .clicked()
                {
                    actions.push(HyperBackupUiAction::ToggleDecompressIndication {
                        indication: indication.clone(),
                        enabled: !enabled,
                    });
                }
            }
        });
        ui.separator();
    }
    ui.horizontal(|ui| {
        if ui.button("Sync").clicked() {
            actions.push(HyperBackupUiAction::SyncDecompressionQueue);
        }
        let pause_label = if snapshot.paused { "Resume" } else { "Pause" };
        if ui.button(pause_label).clicked() {
            actions.push(HyperBackupUiAction::SetDecompressionPaused(
                !snapshot.paused,
            ));
        }
    });
    let mut concurrency = u32::try_from(snapshot.concurrency_limit)
        .unwrap_or(1)
        .clamp(1, 16);
    if ui
        .add(egui::Slider::new(&mut concurrency, 1..=16).text("concurrency"))
        .changed()
    {
        actions.push(HyperBackupUiAction::SetDecompressionConcurrency(
            usize::try_from(concurrency).unwrap_or(1),
        ));
    }
    ui.monospace(format!(
        "pending: {}  running: {}  completed: {}",
        snapshot.pending.len(),
        snapshot.running.len(),
        snapshot.completed.len()
    ));
    ui.separator();
    ui.label("Pending");
    egui::ScrollArea::vertical()
        .id_salt("decompression_queue_pending_scroll")
        .max_height(120.0)
        .show(ui, |ui| {
            for request in &snapshot.pending {
                ui.horizontal(|ui| {
                    if ui.small_button("x").clicked() {
                        actions.push(HyperBackupUiAction::DequeueDecompression(
                            request.output_path.clone(),
                        ));
                    }
                    ui.monospace(format!(
                        "{} -> {}",
                        request.virtual_path.render(),
                        request.output_path.display()
                    ));
                });
            }
        });
    ui.separator();
    ui.label("Running");
    for request in &snapshot.running {
        ui.monospace(format!(
            "{} -> {}",
            request.virtual_path.render(),
            request.output_path.display()
        ));
    }
    ui.separator();
    ui.label("Recent results");
    egui::ScrollArea::vertical()
        .id_salt("decompression_queue_completed_scroll")
        .max_height(120.0)
        .show(ui, |ui| {
            for summary in snapshot.completed.iter().rev().take(20) {
                ui.monospace(format!(
                    "{} [{}] {}",
                    summary.virtual_path, summary.indication, summary.status
                ));
            }
        });
}

fn draw_indicated_items_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    projection: Option<&EventProjection>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    ui.label("Indicated items");
    ui.separator();
    let Some(projection) = projection else {
        ui.label("Open a project to browse indicated items.");
        return;
    };

    let roots = build_indicated_item_roots(projection);
    if roots.is_empty() {
        ui.label("No positively indicated items yet.");
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("indicated_items_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (indication, node) in roots {
                egui::CollapsingHeader::new(indication)
                    .default_open(true)
                    .show(ui, |ui| {
                        draw_indicated_item_node(ui, archive, tree_state, &node, actions);
                    });
            }
        });
}

#[derive(Debug, Default)]
struct IndicatedItemNode {
    files: Vec<VirtualPath>,
    children: BTreeMap<String, IndicatedItemNode>,
}

fn build_indicated_item_roots(projection: &EventProjection) -> BTreeMap<String, IndicatedItemNode> {
    let mut roots = BTreeMap::new();
    for (virtual_path, indications) in projection.latest_indications() {
        for projected in indications.values() {
            if projected.polarity != IndicationPolarity::Applied {
                continue;
            }
            let Ok(path) = VirtualPath::default().resolve(virtual_path) else {
                continue;
            };
            let indication_key = normalize_indication(&projected.display_indication);
            roots
                .entry(indication_key)
                .or_insert_with(|| IndicatedItemNode::default())
                .insert_path(&path);
        }
    }

    let mut display_roots = BTreeMap::new();
    for indications in projection.latest_indications().values() {
        for projected in indications.values() {
            if projected.polarity != IndicationPolarity::Applied {
                continue;
            }
            let key = normalize_indication(&projected.display_indication);
            if let Some(node) = roots.remove(&key) {
                display_roots.insert(projected.display_indication.clone(), node);
            }
        }
    }
    display_roots
}

impl IndicatedItemNode {
    fn insert_path(&mut self, path: &VirtualPath) {
        let rendered = path.render();
        let mut cursor = self;
        for component in rendered.trim_start_matches('/').split('/') {
            if component.is_empty() {
                continue;
            }
            cursor = cursor.children.entry(component.to_string()).or_default();
        }
        cursor.files.push(path.clone());
    }
}

fn draw_indicated_item_node(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    node: &IndicatedItemNode,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    for (name, child) in &node.children {
        if child.children.is_empty() && child.files.len() == 1 {
            let path = &child.files[0];
            let selected = tree_state.is_selected(path);
            let pending = tree_state.is_pending_selection(path);
            let button = egui::Button::new(name).selected(selected).fill(if pending {
                ui.visuals().warn_fg_color.gamma_multiply(0.18)
            } else {
                egui::Color32::TRANSPARENT
            });
            if ui.add(button).clicked()
                && let Ok(entry) = archive.resolve_entry(path)
            {
                actions.push(HyperBackupUiAction::RequestSelection {
                    path: path.clone(),
                    entry,
                    request: SelectionRequest {
                        toggle: false,
                        range: false,
                    },
                });
            }
            continue;
        }

        egui::CollapsingHeader::new(name)
            .default_open(false)
            .show(ui, |ui| draw_indicated_item_node(ui, archive, tree_state, child, actions));
    }
}

fn draw_preview_workspace_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    latest_selection: Option<&SelectedEntry>,
    pending_selection_path: Option<&str>,
    selected_entries: &[SelectedEntry],
    preview_cache: &mut PreviewCache,
    preview_workspace: &mut PreviewWorkspaceState,
) {
    ui.label("Preview workspace");
    ui.separator();

    ui.monospace(format!("selected items: {}", selected_entries.len()));
    ui.add_space(6.0);

    // ui[impl preview.shows-most-recent-selection]
    ui.group(|ui| {
        ui.set_min_height(260.0);
        ui.label("Focused preview");
        ui.label("This follows the most recently selected item.");
        if let Some(pending_selection_path) = pending_selection_path {
            ui.small(format!("Loading preview for {pending_selection_path}"));
        }
        if let Some(selection) = latest_selection {
            ui.monospace(selection.path().render());
            ui.separator();
            draw_preview_contents(
                ui,
                archive,
                preview_cache,
                preview_workspace,
                selection.path(),
                selection.entry(),
            );
        } else {
            ui.centered_and_justified(|ui| {
                ui.label("Select a file in the backup tree to preview it here.");
            });
        }
    });

    let selected_files = selected_entries
        .iter()
        .filter(|entry| entry.entry().kind == EntryKind::File)
        .collect::<Vec<_>>();
    if selected_files.len() > 1 {
        ui.add_space(8.0);
        ui.label("Selected files");
        egui::ScrollArea::vertical()
            .id_salt("preview_workspace_selected_files_scroll")
            .max_height(180.0)
            .show(ui, |ui| {
                for selected_entry in selected_files {
                    ui.monospace(selected_entry.path().render());
                }
            });
    }
}

fn draw_indications_pane(
    ui: &mut egui::Ui,
    selected_entries: &[SelectedEntry],
    project_config: Option<&AnnicurationProjectConfig>,
    projection: Option<&EventProjection>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    ui.label("Indications");
    ui.separator();
    draw_indication_controls(ui, selected_entries, project_config, projection, actions);
}

fn draw_inspector_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &BackupTreeState,
    preview_cache_stats: PreviewCacheStats,
    projection: Option<&EventProjection>,
) {
    let selected_entries = tree_state.selected_entries();

    ui.label("Inspector");
    ui.separator();
    ui.monospace(format!("bkpi: {}", archive.bkpi_path().display()));
    ui.monospace(format!("backup root: {}", archive.backup_root().display()));

    ui.separator();
    ui.monospace(format!("selected count: {}", tree_state.selection_count()));
    if let Some(selected_entry) = tree_state.most_recently_selected_entry() {
        ui.label("Most recent selection");
        ui.monospace(format!("path: {}", selected_entry.path().render()));
        ui.monospace(format!("kind: {:?}", selected_entry.entry().kind));
        ui.monospace(format!("size: {}", selected_entry.entry().size));
        if let Some(off_virtual_file) = selected_entry.entry().off_virtual_file {
            ui.monospace(format!("off_virtual_file: {off_virtual_file}"));
        }
        if let Some(projection) = projection {
            ui.separator();
            ui.label("Indications");
            draw_projected_indications(ui, projection.indications_for_path(selected_entry.path()));
        }
    } else {
        ui.label("No file or directory selected yet.");
    }

    if !selected_entries.is_empty() {
        ui.separator();
        ui.label("Current selection");
        egui::ScrollArea::vertical()
            .id_salt("inspector_current_selection_scroll")
            .max_height(120.0)
            .show(ui, |ui| {
                for selected_entry in &selected_entries {
                    ui.monospace(selected_entry.path().render());
                }
            });
    }

    ui.separator();
    ui.label("Preview cache");
    ui.monospace(format!("entries: {}", preview_cache_stats.entry_count));
    ui.monospace(format!(
        "used bytes: {} / {}",
        preview_cache_stats.used_bytes, preview_cache_stats.max_cache_bytes
    ));
    ui.monospace(format!(
        "max preview file bytes: {}",
        preview_cache_stats.max_preview_file_bytes
    ));
}

fn draw_indication_controls(
    ui: &mut egui::Ui,
    selected_entries: &[SelectedEntry],
    project_config: Option<&AnnicurationProjectConfig>,
    projection: Option<&EventProjection>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    let Some(project_config) = project_config else {
        return;
    };
    let selected_files = selected_entries
        .iter()
        .filter(|entry| entry.entry().kind == EntryKind::File)
        .collect::<Vec<_>>();
    ui.label(format!(
        "Indications apply to {} selected file(s)",
        selected_files.len()
    ));
    ui.horizontal_wrapped(|ui| {
        for indication in &project_config.indication_presets {
            let state = aggregate_indication_state(&selected_files, indication, projection);
            let mut button = egui::Button::new(indication);
            button = match state {
                AggregateIndicationState::AllApplied => button.fill(ui.visuals().selection.bg_fill),
                AggregateIndicationState::AllNegated => {
                    button.stroke(egui::Stroke::new(1.0, ui.visuals().warn_fg_color))
                }
                AggregateIndicationState::Mixed => {
                    button.stroke(egui::Stroke::new(1.0, ui.visuals().weak_text_color()))
                }
                AggregateIndicationState::None => button,
            };
            let response = ui
                .add_enabled(!selected_files.is_empty(), button)
                .on_hover_text("Left-click apply. Right-click negate.");
            if response.clicked_by(egui::PointerButton::Primary) {
                actions.push(HyperBackupUiAction::ChangeIndication {
                    virtual_paths: selected_files
                        .iter()
                        .map(|entry| entry.path().clone())
                        .collect(),
                    indication: indication.clone(),
                    polarity: IndicationPolarity::Applied,
                });
            }
            if response.clicked_by(egui::PointerButton::Secondary) {
                actions.push(HyperBackupUiAction::ChangeIndication {
                    virtual_paths: selected_files
                        .iter()
                        .map(|entry| entry.path().clone())
                        .collect(),
                    indication: indication.clone(),
                    polarity: IndicationPolarity::Negated,
                });
            }
        }
    });
}

fn draw_projected_indications(
    ui: &mut egui::Ui,
    indications: Option<&BTreeMap<String, ProjectedIndication>>,
) {
    let Some(indications) = indications else {
        ui.label("No indications recorded for this path.");
        return;
    };
    if indications.is_empty() {
        ui.label("No indications recorded for this path.");
        return;
    }
    for indication in indications.values() {
        ui.monospace(format!(
            "{}: {:?} at {}",
            indication.display_indication, indication.polarity, indication.occurred_at
        ));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggregateIndicationState {
    None,
    AllApplied,
    AllNegated,
    Mixed,
}

fn aggregate_indication_state(
    selected_files: &[&SelectedEntry],
    indication: &str,
    projection: Option<&EventProjection>,
) -> AggregateIndicationState {
    let Some(projection) = projection else {
        return AggregateIndicationState::None;
    };
    if selected_files.is_empty() {
        return AggregateIndicationState::None;
    }
    let mut applied = 0;
    let mut negated = 0;
    let mut unknown = 0;
    for entry in selected_files {
        match projection
            .indications_for_path(entry.path())
            .and_then(|indications| {
                indications.get(&crate::annicuration::normalize_indication(indication))
            })
            .map(|indication| indication.polarity)
        {
            Some(IndicationPolarity::Applied) => applied += 1,
            Some(IndicationPolarity::Negated) => negated += 1,
            None => unknown += 1,
        }
    }
    if applied == selected_files.len() {
        AggregateIndicationState::AllApplied
    } else if negated == selected_files.len() {
        AggregateIndicationState::AllNegated
    } else if unknown == selected_files.len() {
        AggregateIndicationState::None
    } else {
        AggregateIndicationState::Mixed
    }
}

fn draw_tree_row(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    _visible_entries: &[VisibleTreeEntry],
    visible_entry: &VisibleTreeEntry,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    let selection_request = ui.input(|input| SelectionRequest {
        toggle: input.modifiers.ctrl || input.modifiers.command,
        range: input.modifiers.shift,
    });
    let row_indent =
        u16::try_from(visible_entry.depth()).map_or(f32::from(u16::MAX), f32::from) * 18.0;

    ui.horizontal(|ui| {
        ui.add_space(row_indent);

        if visible_entry.entry().kind == EntryKind::Directory {
            let arrow = if tree_state.is_expanded(visible_entry.path()) {
                "▼"
            } else {
                "▶"
            };
            if ui.small_button(arrow).clicked() {
                tree_state.toggle_expanded(archive, visible_entry.path());
            }
        } else {
            ui.add_space(22.0);
        }

        let label = tree_label(visible_entry.entry());
        let size_fraction = tree_state.sibling_size_fraction(visible_entry.path(), visible_entry.entry());
        let selected = tree_state.is_selected(visible_entry.path());
        let pending = tree_state.is_pending_selection(visible_entry.path());
        let desired_size = egui::vec2(
            ui.available_width(),
            ui.spacing().interact_size.y.max(ui.text_style_height(&egui::TextStyle::Button)),
        );
        let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::click());

        if ui.is_rect_visible(rect) {
            if selected {
                ui.painter()
                    .rect_filled(rect, 2.0, ui.visuals().selection.bg_fill.gamma_multiply(0.4));
            } else if pending {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    ui.visuals().warn_fg_color.gamma_multiply(0.18),
                );
            } else if response.hovered() {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    ui.visuals().widgets.hovered.bg_fill.gamma_multiply(0.35),
                );
            }

            if let Some(size_fraction) = size_fraction {
                let fill_width = (rect.width() * size_fraction).clamp(1.0, rect.width());
                let fill_rect = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2(rect.min.x + fill_width, rect.max.y),
                );
                let fill_color = if selected {
                    ui.visuals().selection.bg_fill.gamma_multiply(0.8)
                } else if pending {
                    ui.visuals().warn_fg_color.gamma_multiply(0.4)
                } else {
                    ui.visuals().widgets.active.weak_bg_fill.gamma_multiply(0.7)
                };
                ui.painter().rect_filled(fill_rect, 2.0, fill_color);
            }

            let text_color = if selected {
                ui.visuals().selection.stroke.color
            } else if pending {
                ui.visuals().warn_fg_color
            } else {
                ui.visuals().text_color()
            };
            ui.painter().text(
                egui::pos2(rect.min.x + 6.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                label,
                egui::TextStyle::Button.resolve(ui.style()),
                text_color,
            );
        }

        if response.clicked() {
            actions.push(HyperBackupUiAction::RequestSelection {
                path: visible_entry.path().clone(),
                entry: visible_entry.entry().clone(),
                request: selection_request,
            });
        }
    });

    if visible_entry.entry().kind == EntryKind::Directory
        && tree_state.is_expanded(visible_entry.path())
        && let Some(error) = tree_state.load_error(visible_entry.path())
    {
        ui.horizontal(|ui| {
            let depth = u16::try_from(visible_entry.depth()).map_or(f32::from(u16::MAX), f32::from);
            ui.add_space((depth + 1.0) * 18.0);
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("Failed to load {}: {error}", visible_entry.path().render()),
            );
        });
    }
}

fn tree_label(entry: &DirectoryEntry) -> String {
    match entry.kind {
        EntryKind::Directory => format!("DIR  {}", entry.name),
        EntryKind::File => format!("FILE {}", entry.name),
    }
}

fn draw_preview_contents(
    ui: &mut egui::Ui,
    _archive: &BackupArchive,
    preview_cache: &mut PreviewCache,
    preview_workspace: &mut PreviewWorkspaceState,
    path: &VirtualPath,
    entry: &DirectoryEntry,
) {
    if entry.kind != EntryKind::File {
        ui.label("Directory selected. File previews are shown only for files.");
        return;
    }

    let Some(result) = preview_cache.cached_result(path) else {
        ui.small("Preview is still being prepared.");
        return;
    };

    match result {
        PreviewLoadResult::Directory => {
            ui.label("Directory selected. File previews are shown only for files.");
        }
        PreviewLoadResult::UnsupportedType(reason) => {
            ui.label(reason);
        }
        PreviewLoadResult::TooLarge { size, max_size } => {
            ui.label(format!(
                "Preview skipped because the file is too large for the preview cache: {size} > {max_size} bytes."
            ));
        }
        PreviewLoadResult::Error(error) => {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        PreviewLoadResult::Image(preview_image) => {
            preview_workspace.sync_to_path(path);

            let available_size = ui.available_size_before_wrap();
            let desired_size = egui::vec2(
                available_size.x.max(120.0),
                (available_size.y - 48.0).max(120.0),
            );
            let (viewport_rect, response) =
                ui.allocate_exact_size(desired_size, egui::Sense::drag());
            let painter = ui.painter_at(viewport_rect);
            let texture_size = preview_image.texture.size_vec2();
            let fit_scale = (viewport_rect.width() / texture_size.x)
                .min(viewport_rect.height() / texture_size.y)
                .min(1.0);

            let base_size = texture_size * fit_scale;
            let mut zoom_factor = preview_workspace.zoom_factor();
            let mut pan = preview_workspace.pan();

            if response.hovered() {
                let scroll_delta = ui.ctx().input(|input| input.raw_scroll_delta.y);
                if scroll_delta.abs() > f32::EPSILON {
                    let pointer = response.hover_pos().unwrap_or(viewport_rect.center());
                    let old_display_size = base_size * zoom_factor;
                    let old_rect = egui::Rect::from_center_size(viewport_rect.center() + pan, old_display_size);
                    let normalized = if old_rect.width() > 0.0 && old_rect.height() > 0.0 {
                        egui::vec2(
                            (pointer.x - old_rect.min.x) / old_rect.width(),
                            (pointer.y - old_rect.min.y) / old_rect.height(),
                        )
                    } else {
                        egui::vec2(0.5, 0.5)
                    };

                    let zoom_multiplier = (scroll_delta / 240.0).exp();
                    let new_zoom_factor = (zoom_factor * zoom_multiplier).clamp(1.0, 24.0);
                    let new_display_size = base_size * new_zoom_factor;
                    let new_min = egui::pos2(
                        pointer.x - (normalized.x * new_display_size.x),
                        pointer.y - (normalized.y * new_display_size.y),
                    );
                    let new_center = egui::pos2(
                        new_min.x + (new_display_size.x * 0.5),
                        new_min.y + (new_display_size.y * 0.5),
                    );
                    zoom_factor = new_zoom_factor;
                    pan = new_center - viewport_rect.center();
                }
            }

            if response.dragged_by(egui::PointerButton::Primary) {
                pan += response.drag_delta();
            }

            let display_size = base_size * zoom_factor;
            pan = clamp_preview_pan(viewport_rect.size(), display_size, pan);
            preview_workspace.set_view(zoom_factor, pan);

            let image_rect = egui::Rect::from_center_size(viewport_rect.center() + pan, display_size);
            painter.rect_filled(viewport_rect, 4.0, ui.visuals().extreme_bg_color);
            painter.image(
                preview_image.texture.id(),
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
            painter.rect_stroke(
                viewport_rect,
                4.0,
                ui.visuals().widgets.noninteractive.bg_stroke,
                egui::StrokeKind::Middle,
            );

            if response.hovered() {
                ui.ctx().set_cursor_icon(if response.dragged_by(egui::PointerButton::Primary) {
                    egui::CursorIcon::Grabbing
                } else {
                    egui::CursorIcon::Grab
                });
            }

            ui.separator();
            ui.monospace(format!("zoom: {:.0}%", zoom_factor * 100.0));
            ui.monospace(format!(
                "{} x {} px",
                preview_image.image_size[0], preview_image.image_size[1]
            ));
            ui.monospace(format!("cached bytes: {}", preview_image.byte_len));
            ui.small("Scroll to zoom. Drag with left mouse to pan.");
        }
    }
}

fn clamp_preview_pan(viewport_size: egui::Vec2, image_size: egui::Vec2, pan: egui::Vec2) -> egui::Vec2 {
    let overflow_x = ((image_size.x - viewport_size.x) * 0.5).max(0.0);
    let overflow_y = ((image_size.y - viewport_size.y) * 0.5).max(0.0);
    egui::vec2(
        pan.x.clamp(-overflow_x, overflow_x),
        pan.y.clamp(-overflow_y, overflow_y),
    )
}
