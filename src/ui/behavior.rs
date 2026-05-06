use crate::annicuration::AnnicurationPanelLayoutNode;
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
use crate::ui::preview::is_previewable_image_name;
use crate::ui::state::BackupTreeState;
use crate::ui::state::HyperBackupUiState;
use crate::ui::state::PreviewImageTransform;
use crate::ui::state::PreviewWorkspaceState;
use crate::ui::state::SelectedEntry;
use crate::ui::state::SelectionRequest;
use crate::ui::state::VisibleTreeEntry;
use eframe::egui;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum HyperBackupUiPane {
    BackupTree,
    PreviewWorkspace,
    Indications,
    IndicatedItems,
    ExtractionQueue,
    PreviewWorkQueue,
    FileTypes,
    Inspector,
}

impl HyperBackupUiPane {
    fn title(&self) -> &'static str {
        match self {
            Self::BackupTree => "Backup Tree",
            Self::PreviewWorkspace => "Preview",
            Self::Indications => "Indications",
            Self::IndicatedItems => "Indicated Items",
            Self::ExtractionQueue => "Extraction Queue",
            Self::PreviewWorkQueue => "Preview Work Queue",
            Self::FileTypes => "File Types",
            Self::Inspector => "Inspector",
        }
    }

    fn key(&self) -> &'static str {
        match self {
            Self::BackupTree => "backup_tree",
            Self::PreviewWorkspace => "preview_workspace",
            Self::Indications => "indications",
            Self::IndicatedItems => "indicated_items",
            Self::ExtractionQueue => "extraction_queue",
            Self::PreviewWorkQueue => "preview_work_queue",
            Self::FileTypes => "file_types",
            Self::Inspector => "inspector",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            "backup_tree" => Some(Self::BackupTree),
            "preview_workspace" => Some(Self::PreviewWorkspace),
            "indications" => Some(Self::Indications),
            "indicated_items" => Some(Self::IndicatedItems),
            "extraction_queue" => Some(Self::ExtractionQueue),
            "preview_work_queue" => Some(Self::PreviewWorkQueue),
            "file_types" => Some(Self::FileTypes),
            "inspector" => Some(Self::Inspector),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreviewDisplayTarget {
    path: VirtualPath,
    entry: DirectoryEntry,
    source: PreviewDisplaySource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewDisplaySource {
    Selection,
    Hover,
}

impl PreviewDisplayTarget {
    #[must_use]
    pub fn new(path: VirtualPath, entry: DirectoryEntry, source: PreviewDisplaySource) -> Self {
        Self {
            path,
            entry,
            source,
        }
    }

    #[must_use]
    pub fn path(&self) -> &VirtualPath {
        &self.path
    }

    #[must_use]
    pub fn entry(&self) -> &DirectoryEntry {
        &self.entry
    }

    #[must_use]
    pub fn source(&self) -> PreviewDisplaySource {
        self.source
    }
}

#[derive(Debug, Clone)]
pub struct FileTypeSummary {
    pub total_files: u64,
    pub rows: Vec<FileTypeSummaryRow>,
}

#[derive(Debug, Clone)]
pub struct FileTypeSummaryRow {
    pub extension: String,
    pub count: u64,
}

pub struct HyperBackupUiBehavior<'a> {
    archive: &'a BackupArchive,
    state: &'a mut HyperBackupUiState,
    project_config: Option<&'a AnnicurationProjectConfig>,
    preview_concurrent_loading_limit: usize,
    projection: Option<&'a EventProjection>,
    queue_snapshot: Option<&'a DecompressionQueueSnapshot>,
    preview_work_snapshot: &'a PreviewWorkQueueSnapshot,
    preview_target: Option<&'a PreviewDisplayTarget>,
    warming_preview_paths: &'a BTreeSet<String>,
    cached_preview_paths: &'a BTreeSet<String>,
    file_type_summary: Option<&'a FileTypeSummary>,
    file_type_loading: bool,
    file_type_error: Option<&'a str>,
    backup_tree_flatten_loading: bool,
    actions: &'a mut Vec<HyperBackupUiAction>,
}

impl<'a> HyperBackupUiBehavior<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "behavior construction wires together all pane dependencies in one place"
    )]
    pub fn new(
        archive: &'a BackupArchive,
        state: &'a mut HyperBackupUiState,
        project_config: Option<&'a AnnicurationProjectConfig>,
        preview_concurrent_loading_limit: usize,
        projection: Option<&'a EventProjection>,
        queue_snapshot: Option<&'a DecompressionQueueSnapshot>,
        preview_work_snapshot: &'a PreviewWorkQueueSnapshot,
        preview_target: Option<&'a PreviewDisplayTarget>,
        warming_preview_paths: &'a BTreeSet<String>,
        cached_preview_paths: &'a BTreeSet<String>,
        file_type_summary: Option<&'a FileTypeSummary>,
        file_type_loading: bool,
        file_type_error: Option<&'a str>,
        backup_tree_flatten_loading: bool,
        actions: &'a mut Vec<HyperBackupUiAction>,
    ) -> Self {
        Self {
            archive,
            state,
            project_config,
            preview_concurrent_loading_limit,
            projection,
            queue_snapshot,
            preview_work_snapshot,
            preview_target,
            warming_preview_paths,
            cached_preview_paths,
            file_type_summary,
            file_type_loading,
            file_type_error,
            backup_tree_flatten_loading,
            actions,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeViewId {
    BackupTree,
    IndicatedItems,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyperBackupUiAction {
    RequestSelection {
        view: TreeViewId,
        path: VirtualPath,
        entry: DirectoryEntry,
        request: SelectionRequest,
    },
    ToggleExpanded {
        view: TreeViewId,
        path: VirtualPath,
    },
    HoverPreviewCandidate {
        path: VirtualPath,
        entry: DirectoryEntry,
    },
    WarmVisiblePreviewCandidate {
        path: VirtualPath,
        entry: DirectoryEntry,
    },
    ChangeIndication {
        virtual_paths: Vec<VirtualPath>,
        indication: String,
        polarity: IndicationPolarity,
    },
    ClearIndication {
        virtual_paths: Vec<VirtualPath>,
        indication: String,
    },
    AddIndicationPreset {
        indication: String,
    },
    RenameIndicationPreset {
        old_indication: String,
        new_indication: String,
    },
    ToggleDecompressIndication {
        indication: String,
        enabled: bool,
    },
    SyncDecompressionQueue,
    SetDecompressionPaused(bool),
    SetDecompressionConcurrency(usize),
    SetPreviewConcurrentLoadingLimit(usize),
    DequeueDecompression(PathBuf),
    SelectPreviewWorkItem {
        path: VirtualPath,
        entry: DirectoryEntry,
    },
    StartFileTypeScan,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewWorkQueueSnapshot {
    pub rows: Vec<PreviewWorkQueueRow>,
    pub max_size: u64,
    pub running_count: usize,
    pub pending_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewWorkQueueRow {
    pub path: VirtualPath,
    pub entry: DirectoryEntry,
    pub priority: PreviewWorkPriority,
    pub state: PreviewWorkState,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PreviewWorkPriority {
    Visible,
    Hover,
    Selection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewWorkState {
    Pending,
    Running,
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
                draw_backup_tree_pane(
                    ui,
                    self.archive,
                    self.state.backup_tree_mut(),
                    self.backup_tree_flatten_loading,
                    self.project_config
                        .map(|config| config.indication_presets.as_slice()),
                    self.warming_preview_paths,
                    self.cached_preview_paths,
                    self.actions,
                );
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
                    self.preview_target,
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
            HyperBackupUiPane::IndicatedItems => {
                let (tree_state, indicated_items_flatten) =
                    self.state.backup_tree_and_indicated_items_flatten_mut();
                draw_indicated_items_pane(
                    ui,
                    self.archive,
                    tree_state,
                    self.projection,
                    indicated_items_flatten,
                    self.actions,
                );
            }
            // ui[impl layout.includes-queue-pane]
            HyperBackupUiPane::ExtractionQueue => {
                draw_extraction_queue_pane(
                    ui,
                    self.project_config,
                    self.queue_snapshot,
                    self.actions,
                );
            }
            HyperBackupUiPane::PreviewWorkQueue => {
                draw_preview_work_queue_pane(ui, self.preview_work_snapshot, self.actions);
            }
            HyperBackupUiPane::FileTypes => {
                draw_file_types_pane(
                    ui,
                    self.file_type_summary,
                    self.file_type_loading,
                    self.file_type_error,
                    self.actions,
                );
            }
            HyperBackupUiPane::Inspector => {
                self.draw_inspector_ui(ui);
            }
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

impl HyperBackupUiBehavior<'_> {
    fn draw_inspector_ui(&mut self, ui: &mut egui::Ui) {
        let preview_cache_stats = self.state.preview_cache().stats();
        let pending_selection_path = self
            .state
            .backup_tree()
            .pending_selection_path()
            .map(ToOwned::to_owned);
        let (backup_tree, preview_cache, preview_workspace) =
            self.state.backup_tree_preview_cache_and_workspace();
        draw_inspector_pane(
            ui,
            self.archive,
            backup_tree,
            preview_workspace,
            self.preview_target,
            pending_selection_path.as_deref(),
            preview_cache,
            preview_cache_stats,
            self.project_config,
            self.preview_concurrent_loading_limit,
            self.projection,
            self.actions,
        );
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
    let preview_work_queue = tiles.insert_pane(HyperBackupUiPane::PreviewWorkQueue);
    let file_types = tiles.insert_pane(HyperBackupUiPane::FileTypes);
    let inspector = tiles.insert_pane(HyperBackupUiPane::Inspector);

    let preview_column =
        tiles.insert_vertical_tile(vec![preview_workspace, indications, inspector]);
    let right_column = tiles.insert_vertical_tile(vec![
        indicated_items,
        preview_work_queue,
        extraction_queue,
        file_types,
    ]);
    let root = tiles.insert_horizontal_tile(vec![backup_tree, preview_column, right_column]);

    egui_tiles::Tree::new("teamy_hyper_backup_explorer_ui", root, tiles)
}

pub fn capture_tree_layout(
    tree: &egui_tiles::Tree<HyperBackupUiPane>,
) -> Option<AnnicurationPanelLayoutNode> {
    fn node_from_tile(
        tree: &egui_tiles::Tree<HyperBackupUiPane>,
        tile_id: egui_tiles::TileId,
    ) -> AnnicurationPanelLayoutNode {
        match tree.tiles.get(tile_id) {
            Some(egui_tiles::Tile::Pane(pane)) => AnnicurationPanelLayoutNode {
                variant: "pane".to_string(),
                pane: Some(pane.key().to_string()),
                kind: None,
                children: None,
            },
            Some(egui_tiles::Tile::Container(container)) => AnnicurationPanelLayoutNode {
                variant: "container".to_string(),
                pane: None,
                kind: Some(
                    match container.kind() {
                        egui_tiles::ContainerKind::Tabs => "tabs",
                        egui_tiles::ContainerKind::Horizontal => "horizontal",
                        egui_tiles::ContainerKind::Vertical => "vertical",
                        egui_tiles::ContainerKind::Grid => "grid",
                    }
                    .to_string(),
                ),
                children: Some(
                    container
                        .children()
                        .map(|child| node_from_tile(tree, *child))
                        .collect(),
                ),
            },
            None => AnnicurationPanelLayoutNode {
                variant: "container".to_string(),
                pane: None,
                kind: Some("tabs".to_string()),
                children: Some(Vec::new()),
            },
        }
    }

    Some(node_from_tile(tree, tree.root()?))
}

pub fn restore_tree_from_layout(
    tree_id: impl Into<egui::Id>,
    layout: &AnnicurationPanelLayoutNode,
) -> egui_tiles::Tree<HyperBackupUiPane> {
    fn build(
        node: &AnnicurationPanelLayoutNode,
        tiles: &mut egui_tiles::Tiles<HyperBackupUiPane>,
    ) -> egui_tiles::TileId {
        if node.variant == "pane" {
            let pane = node
                .pane
                .as_deref()
                .and_then(HyperBackupUiPane::from_key)
                .unwrap_or(HyperBackupUiPane::BackupTree);
            tiles.insert_pane(pane)
        } else {
            let child_ids = node
                .children
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|child| build(child, tiles))
                .collect::<Vec<_>>();
            match node.kind.as_deref().unwrap_or("tabs") {
                "horizontal" => tiles.insert_horizontal_tile(child_ids),
                "vertical" => tiles.insert_vertical_tile(child_ids),
                "grid" => tiles.insert_grid_tile(child_ids),
                _ => tiles.insert_tab_tile(child_ids),
            }
        }
    }

    let mut tiles = egui_tiles::Tiles::default();
    let root = build(layout, &mut tiles);
    egui_tiles::Tree::new(tree_id, root, tiles)
}

#[expect(
    clippy::too_many_arguments,
    reason = "tree pane rendering needs the active tree state, filters, preview state, and action sink"
)]
fn draw_backup_tree_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    flatten_loading: bool,
    indication_presets: Option<&[String]>,
    warming_preview_paths: &BTreeSet<String>,
    cached_preview_paths: &BTreeSet<String>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    let root = VirtualPath::default();

    ui.horizontal(|ui| {
        let mut show_only_supported = tree_state.show_only_supported_items();
        if ui
            .checkbox(&mut show_only_supported, "Show only supported items")
            .changed()
        {
            tree_state.set_show_only_supported_items(show_only_supported);
        }
        let mut flatten = tree_state.flatten_enabled();
        if ui.checkbox(&mut flatten, "Flatten").changed() {
            tree_state.set_flatten_enabled(flatten);
        }
        if flatten_loading {
            ui.small("Discovering...");
        }
        ui.small("Ctrl-click toggles items. Shift-click selects a visible range.");
    });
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

            let visible_entries = tree_state
                .visible_entries()
                .into_iter()
                .filter(|visible_entry| {
                    !tree_state.show_only_supported_items()
                        || is_supported_tree_entry(visible_entry.entry())
                })
                .collect::<Vec<_>>();
            if visible_entries.is_empty() {
                if tree_state.show_only_supported_items() {
                    ui.label(if flatten_loading {
                        "Discovering supported items..."
                    } else {
                        "No supported items discovered in the loaded tree yet."
                    });
                } else {
                    ui.label(if flatten_loading {
                        "Discovering entries..."
                    } else {
                        "No shares discovered yet."
                    });
                }
                return;
            }

            for visible_entry in &visible_entries {
                draw_tree_row(
                    ui,
                    archive,
                    tree_state,
                    &visible_entries,
                    visible_entry,
                    indication_presets,
                    warming_preview_paths,
                    cached_preview_paths,
                    actions,
                );
            }
        });
    tree_state.set_scroll_offset_y(output.state.offset.y);
}

#[expect(
    clippy::too_many_lines,
    reason = "queue pane rendering keeps the full queue control flow in one place"
)]
fn draw_extraction_queue_pane(
    ui: &mut egui::Ui,
    project_config: Option<&AnnicurationProjectConfig>,
    queue_snapshot: Option<&DecompressionQueueSnapshot>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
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
                    .any(|configured| {
                        normalize_indication(configured) == normalize_indication(indication)
                    });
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

fn draw_preview_work_queue_pane(
    ui: &mut egui::Ui,
    snapshot: &PreviewWorkQueueSnapshot,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    ui.monospace(format!(
        "pending: {}  running: {}",
        snapshot.pending_count, snapshot.running_count
    ));
    ui.separator();

    if snapshot.rows.is_empty() {
        ui.label("No preview work queued.");
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("preview_work_queue_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for row in &snapshot.rows {
                let fraction = if snapshot.max_size == 0 || row.size == 0 {
                    0.0
                } else {
                    (u64_to_f32(row.size) / u64_to_f32(snapshot.max_size)).clamp(0.0, 1.0)
                };
                let response = draw_preview_work_queue_row(ui, row, fraction);
                if response.clicked() {
                    actions.push(HyperBackupUiAction::SelectPreviewWorkItem {
                        path: row.path.clone(),
                        entry: row.entry.clone(),
                    });
                }
            }
        });
}

fn draw_preview_work_queue_row(
    ui: &mut egui::Ui,
    row: &PreviewWorkQueueRow,
    fraction: f32,
) -> egui::Response {
    let row_height = ui.spacing().interact_size.y.max(24.0);
    let desired_size = egui::vec2(ui.available_width(), row_height);
    let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::click());
    let visuals = ui.style().interact_selectable(&response, false);

    if response.hovered() {
        ui.painter().rect_filled(rect, 2.0, visuals.bg_fill);
    }

    let fill_width = rect.width() * fraction;
    if fill_width > 0.0 {
        let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(fill_width, rect.height()));
        ui.painter().rect_filled(
            fill_rect,
            2.0,
            ui.visuals().selection.bg_fill.gamma_multiply(0.18),
        );
    }

    let status = match row.state {
        PreviewWorkState::Pending => "pending",
        PreviewWorkState::Running => "running",
    };
    let priority = match row.priority {
        PreviewWorkPriority::Selection => "selection",
        PreviewWorkPriority::Hover => "hover",
        PreviewWorkPriority::Visible => "visible",
    };
    let text = format!(
        "{status:>7} {priority:>9} {:>10} {}",
        humansize::format_size(row.size, humansize::BINARY),
        row.path.render()
    );
    ui.painter().text(
        rect.left_center() + egui::vec2(6.0, 0.0),
        egui::Align2::LEFT_CENTER,
        text,
        egui::TextStyle::Monospace.resolve(ui.style()),
        visuals.text_color(),
    );

    response.on_hover_text("Select and reveal this item in the backup tree.")
}

fn u64_to_f32(value: u64) -> f32 {
    value.to_string().parse::<f32>().unwrap_or(f32::MAX)
}

fn draw_indicated_items_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    projection: Option<&EventProjection>,
    flatten: &mut bool,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    let Some(projection) = projection else {
        ui.label("Open a project to browse indicated items.");
        return;
    };

    let roots = build_indicated_item_roots(projection);
    if roots.is_empty() {
        ui.label("No positively indicated items yet.");
        return;
    }

    ui.horizontal(|ui| {
        ui.checkbox(flatten, "Flatten");
    });
    ui.separator();

    egui::ScrollArea::vertical()
        .id_salt("indicated_items_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (indication, node) in roots {
                egui::CollapsingHeader::new(indication)
                    .default_open(true)
                    .show(ui, |ui| {
                        if *flatten {
                            let mut flattened_paths = Vec::new();
                            collect_indicated_item_paths(&node, &mut flattened_paths);
                            for path in flattened_paths {
                                let label = path.render();
                                draw_indicated_item_leaf(
                                    ui, archive, tree_state, &path, &label, actions,
                                );
                            }
                        } else {
                            draw_indicated_item_node(ui, archive, tree_state, &node, actions);
                        }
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
                .or_insert_with(IndicatedItemNode::default)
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
            draw_indicated_item_leaf(ui, archive, tree_state, &child.files[0], name, actions);
            continue;
        }

        egui::CollapsingHeader::new(name)
            .default_open(false)
            .show(ui, |ui| {
                draw_indicated_item_node(ui, archive, tree_state, child, actions);
            });
    }
}

fn collect_indicated_item_paths(node: &IndicatedItemNode, paths: &mut Vec<VirtualPath>) {
    paths.extend(node.files.iter().cloned());
    for child in node.children.values() {
        collect_indicated_item_paths(child, paths);
    }
}

fn draw_indicated_item_leaf(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    path: &VirtualPath,
    label: &str,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    let selected = tree_state.is_selected(path);
    let pending = tree_state.is_pending_selection(path);
    let button = egui::Button::new(label)
        .selected(selected)
        .fill(if pending {
            ui.visuals().warn_fg_color.gamma_multiply(0.18)
        } else {
            egui::Color32::TRANSPARENT
        });
    let response = ui.add(button);
    if response.hovered()
        && let Ok(entry) = archive.resolve_entry(path)
        && entry.kind == EntryKind::File
    {
        actions.push(HyperBackupUiAction::HoverPreviewCandidate {
            path: path.clone(),
            entry: entry.clone(),
        });
    }
    if response.clicked()
        && let Ok(entry) = archive.resolve_entry(path)
    {
        actions.push(HyperBackupUiAction::RequestSelection {
            view: TreeViewId::IndicatedItems,
            path: path.clone(),
            entry,
            request: SelectionRequest {
                toggle: false,
                range: false,
            },
        });
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "preview workspace rendering needs selection state, cache state, and preview target inputs"
)]
fn draw_preview_workspace_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    preview_target: Option<&PreviewDisplayTarget>,
    latest_selection: Option<&SelectedEntry>,
    pending_selection_path: Option<&str>,
    selected_entries: &[SelectedEntry],
    preview_cache: &mut PreviewCache,
    preview_workspace: &mut PreviewWorkspaceState,
) {
    ui.horizontal(|ui| {
        ui.monospace(format!("selected items: {}", selected_entries.len()));
        let debug_info = render_preview_debug_info(
            archive,
            preview_target,
            latest_selection,
            pending_selection_path,
            selected_entries,
            preview_cache,
        );
        let copy_enabled = !selected_entries.is_empty() || pending_selection_path.is_some();
        if ui
            .add_enabled(copy_enabled, egui::Button::new("Copy"))
            .on_hover_text("Copy preview debug info to the clipboard.")
            .clicked()
        {
            ui.ctx().copy_text(debug_info);
        }
    });
    ui.add_space(6.0);

    // ui[impl preview.shows-most-recent-selection]
    ui.group(|ui| {
        ui.set_min_height(260.0);
        let preview_target_ready =
            preview_target.is_some_and(|target| preview_cache.has_cached_result(target.path()));
        if let Some(preview_target) = preview_target {
            let title = match preview_target.source() {
                PreviewDisplaySource::Selection => "Focused preview",
                PreviewDisplaySource::Hover => "Hover preview",
            };
            ui.label(title);
            ui.monospace(preview_target.path().render());
        } else {
            ui.label("Focused preview");
        }
        if let Some(preview_target) = preview_target {
            if !preview_target_ready {
                let message = match preview_target.source() {
                    PreviewDisplaySource::Selection => {
                        format!("Loading preview for {}", preview_target.path().render())
                    }
                    PreviewDisplaySource::Hover => {
                        format!(
                            "Prefetching hover preview for {}",
                            preview_target.path().render()
                        )
                    }
                };
                ui.small(message);
            }
        } else if let Some(pending_selection_path) = pending_selection_path {
            ui.small(format!("Loading preview for {pending_selection_path}"));
        }
        if preview_target.is_none()
            && let Some(selection) = latest_selection
        {
            ui.monospace(selection.path().render());
        }
        if let Some(preview_target) = preview_target {
            ui.separator();
            draw_preview_contents(
                ui,
                archive,
                preview_cache,
                preview_workspace,
                preview_target.path(),
                preview_target.entry(),
            );
        } else if let Some(selection) = latest_selection {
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

fn render_preview_debug_info(
    archive: &BackupArchive,
    preview_target: Option<&PreviewDisplayTarget>,
    latest_selection: Option<&SelectedEntry>,
    pending_selection_path: Option<&str>,
    selected_entries: &[SelectedEntry],
    preview_cache: &mut PreviewCache,
) -> String {
    let mut lines = vec![format!("bkpi: {}", archive.bkpi_path().display())];

    if let Some(selection) = latest_selection {
        lines.push(format!("focused path: {}", selection.path().render()));
        lines.push(format!("focused kind: {:?}", selection.entry().kind));
        lines.push(format!("focused size: {}", selection.entry().size));
    } else {
        lines.push("focused path: <none>".to_string());
    }

    if let Some(preview_target) = preview_target {
        lines.push(format!(
            "displayed path: {}",
            preview_target.path().render()
        ));
        lines.push(format!("displayed source: {:?}", preview_target.source()));
    }

    if let Some(pending_selection_path) = pending_selection_path {
        lines.push(format!("pending path: {pending_selection_path}"));
    }

    lines.push(format!("selected count: {}", selected_entries.len()));
    for selected_entry in selected_entries {
        lines.push(format!("selected path: {}", selected_entry.path().render()));
    }

    if let Some(preview_path) = preview_target
        .map(PreviewDisplayTarget::path)
        .or_else(|| latest_selection.map(SelectedEntry::path))
    {
        match preview_cache.cached_result(preview_path) {
            Some(PreviewLoadResult::Directory) => {
                lines.push("preview result: directory".to_string());
            }
            Some(PreviewLoadResult::UnsupportedType(reason)) => {
                lines.push("preview result: unsupported".to_string());
                lines.push(format!("preview message: {reason}"));
            }
            Some(PreviewLoadResult::TooLarge { size, max_size }) => {
                lines.push("preview result: too_large".to_string());
                lines.push(format!("preview size: {size}"));
                lines.push(format!("preview max_size: {max_size}"));
            }
            Some(PreviewLoadResult::Error(error)) => {
                lines.push("preview result: error".to_string());
                lines.push(format!("preview message: {error}"));
            }
            Some(PreviewLoadResult::Image(image)) => {
                lines.push("preview result: image".to_string());
                lines.push(format!(
                    "preview image_size: {}x{}",
                    image.image_size[0], image.image_size[1]
                ));
                lines.push(format!("preview byte_len: {}", image.byte_len));
            }
            None => {
                lines.push("preview result: pending_or_not_loaded".to_string());
            }
        }
    }

    lines.join("\n")
}

fn draw_indications_pane(
    ui: &mut egui::Ui,
    selected_entries: &[SelectedEntry],
    project_config: Option<&AnnicurationProjectConfig>,
    projection: Option<&EventProjection>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    draw_indication_controls(ui, selected_entries, project_config, projection, actions);
}

#[expect(
    clippy::too_many_arguments,
    reason = "inspector rendering combines tree, preview, cache, and projection context"
)]
fn draw_inspector_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &BackupTreeState,
    preview_workspace: &PreviewWorkspaceState,
    preview_target: Option<&PreviewDisplayTarget>,
    pending_selection_path: Option<&str>,
    preview_cache: &mut PreviewCache,
    preview_cache_stats: PreviewCacheStats,
    project_config: Option<&AnnicurationProjectConfig>,
    preview_concurrent_loading_limit: usize,
    projection: Option<&EventProjection>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    let selected_entries = tree_state.selected_entries();

    egui::ScrollArea::vertical()
        .id_salt("inspector_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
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
                    draw_projected_indications(
                        ui,
                        projection.indications_for_path(selected_entry.path()),
                    );
                }
            } else {
                ui.label("No file or directory selected yet.");
            }

            ui.separator();
            draw_preview_inspector_section(
                ui,
                preview_workspace,
                preview_target,
                pending_selection_path,
                preview_cache,
                project_config,
                preview_concurrent_loading_limit,
                actions,
            );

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
        });
}

#[expect(
    clippy::too_many_arguments,
    reason = "preview inspector rendering combines preview state, settings, cache, and actions"
)]
fn draw_preview_inspector_section(
    ui: &mut egui::Ui,
    preview_workspace: &PreviewWorkspaceState,
    preview_target: Option<&PreviewDisplayTarget>,
    pending_selection_path: Option<&str>,
    preview_cache: &mut PreviewCache,
    project_config: Option<&AnnicurationProjectConfig>,
    preview_concurrent_loading_limit: usize,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    ui.label("Preview details");
    if let Some(project_config) = project_config {
        let mut configured_limit = project_config.preview_concurrent_loading_limit;
        ui.horizontal(|ui| {
            ui.label("preview concurrent loading limit");
            let response = ui.add(egui::DragValue::new(&mut configured_limit).range(0..=64));
            if response.changed() {
                actions.push(HyperBackupUiAction::SetPreviewConcurrentLoadingLimit(
                    configured_limit,
                ));
            }
        });
        if configured_limit == 0 {
            ui.small(format!(
                "0 = auto; current effective limit: {preview_concurrent_loading_limit}"
            ));
        }
    }

    if let Some(preview_target) = preview_target {
        ui.monospace(format!("path: {}", preview_target.path().render()));
        ui.monospace(format!("source: {:?}", preview_target.source()));
        ui.monospace(format!("kind: {:?}", preview_target.entry().kind));
        ui.monospace(format!("size: {}", preview_target.entry().size));
        if let Some(pending_selection_path) = pending_selection_path {
            ui.monospace(format!("pending path: {pending_selection_path}"));
        }
        match preview_cache.cached_result(preview_target.path()) {
            Some(PreviewLoadResult::Directory) => {
                ui.monospace("preview result: directory");
            }
            Some(PreviewLoadResult::UnsupportedType(reason)) => {
                ui.monospace("preview result: unsupported");
                ui.label(reason);
            }
            Some(PreviewLoadResult::TooLarge { size, max_size }) => {
                ui.monospace("preview result: too large");
                ui.monospace(format!("size: {size}"));
                ui.monospace(format!("max size: {max_size}"));
            }
            Some(PreviewLoadResult::Error(error)) => {
                ui.monospace("preview result: error");
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            Some(PreviewLoadResult::Image(image)) => {
                ui.monospace("preview result: image");
                ui.monospace(format!(
                    "zoom: {:.0}%",
                    preview_workspace.zoom_factor() * 100.0
                ));
                ui.monospace(format!(
                    "image size: {} x {} px",
                    image.image_size[0], image.image_size[1]
                ));
                ui.monospace(format!("cached bytes: {}", image.byte_len));
                ui.small("Scroll to zoom. Drag with left mouse to pan.");
            }
            None => {
                ui.monospace("preview result: pending_or_not_loaded");
            }
        }
    } else if let Some(pending_selection_path) = pending_selection_path {
        ui.monospace(format!("pending path: {pending_selection_path}"));
        ui.label("Preview is still being prepared.");
    } else if let Some(focused_path) = preview_workspace.focused_path() {
        ui.monospace(format!("last focused path: {focused_path}"));
        ui.label("Hover a cached file or select a file to inspect its preview details.");
    } else {
        ui.label("Hover a cached file or select a file to inspect its preview details.");
    }
}

fn draw_file_types_pane(
    ui: &mut egui::Ui,
    file_type_summary: Option<&FileTypeSummary>,
    file_type_loading: bool,
    file_type_error: Option<&str>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    if !file_type_loading {
        let button_label = "load file types summary";
        if ui.button(button_label).clicked() {
            actions.push(HyperBackupUiAction::StartFileTypeScan);
        }
        ui.separator();
    }

    if let Some(error) = file_type_error {
        ui.colored_label(ui.visuals().error_fg_color, error);
        return;
    }

    let Some(file_type_summary) = file_type_summary else {
        if file_type_loading {
            ui.label("Scanning file types...");
        } else {
            ui.label("File type summary has not been loaded yet.");
        }
        return;
    };

    if file_type_loading {
        ui.small("Scanning file types...");
    }
    ui.monospace(format!("files: {}", file_type_summary.total_files));
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt("file_types_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for row in &file_type_summary.rows {
                ui.horizontal(|ui| {
                    ui.monospace(format!("{:>8}", row.count));
                    ui.label(&row.extension);
                });
            }
        });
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
    let selected_items = selected_entries.iter().collect::<Vec<_>>();
    ui.label(format!(
        "Indications apply to {} selected item(s)",
        selected_items.len()
    ));
    ui.horizontal_wrapped(|ui| {
        for indication in &project_config.indication_presets {
            let state = aggregate_indication_state(&selected_items, indication, projection);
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
                .add_enabled(!selected_items.is_empty(), button)
                .on_hover_text("Left-click apply. Middle-click clear. Right-click negate.");
            if response.clicked_by(egui::PointerButton::Primary) {
                actions.push(HyperBackupUiAction::ChangeIndication {
                    virtual_paths: selected_items
                        .iter()
                        .map(|entry| entry.path().clone())
                        .collect(),
                    indication: indication.clone(),
                    polarity: IndicationPolarity::Applied,
                });
            }
            if response.clicked_by(egui::PointerButton::Middle) {
                actions.push(HyperBackupUiAction::ClearIndication {
                    virtual_paths: selected_items
                        .iter()
                        .map(|entry| entry.path().clone())
                        .collect(),
                    indication: indication.clone(),
                });
            }
            if response.clicked_by(egui::PointerButton::Secondary) {
                actions.push(HyperBackupUiAction::ChangeIndication {
                    virtual_paths: selected_items
                        .iter()
                        .map(|entry| entry.path().clone())
                        .collect(),
                    indication: indication.clone(),
                    polarity: IndicationPolarity::Negated,
                });
            }
        }
    });

    ui.separator();
    draw_indication_management_controls(ui, &project_config.indication_presets, actions);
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
    selected_items: &[&SelectedEntry],
    indication: &str,
    projection: Option<&EventProjection>,
) -> AggregateIndicationState {
    let Some(projection) = projection else {
        return AggregateIndicationState::None;
    };
    if selected_items.is_empty() {
        return AggregateIndicationState::None;
    }
    let mut applied = 0;
    let mut negated = 0;
    let mut unknown = 0;
    for entry in selected_items {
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
    if applied == selected_items.len() {
        AggregateIndicationState::AllApplied
    } else if negated == selected_items.len() {
        AggregateIndicationState::AllNegated
    } else if unknown == selected_items.len() {
        AggregateIndicationState::None
    } else {
        AggregateIndicationState::Mixed
    }
}

fn draw_indication_management_controls(
    ui: &mut egui::Ui,
    indication_presets: &[String],
    actions: &mut Vec<HyperBackupUiAction>,
) {
    ui.collapsing("Manage indications", |ui| {
        ui.horizontal(|ui| {
            let add_id = ui.make_persistent_id("indication_add_text");
            let mut add_text = ui
                .data_mut(|data| data.get_persisted::<String>(add_id))
                .unwrap_or_default();
            let response = ui.add(
                egui::TextEdit::singleline(&mut add_text)
                    .hint_text("New indication")
                    .desired_width(180.0),
            );
            let should_add = ui.button("Add").clicked()
                || (response.lost_focus()
                    && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    && !add_text.trim().is_empty());
            if should_add {
                actions.push(HyperBackupUiAction::AddIndicationPreset {
                    indication: add_text.trim().to_string(),
                });
                add_text.clear();
            }
            ui.data_mut(|data| data.insert_persisted(add_id, add_text));
        });

        for indication in indication_presets {
            ui.horizontal(|ui| {
                let rename_id = ui.make_persistent_id(format!("rename_indication::{indication}"));
                let mut rename_text = ui
                    .data_mut(|data| data.get_persisted::<String>(rename_id))
                    .unwrap_or_else(|| indication.clone());
                let response =
                    ui.add(egui::TextEdit::singleline(&mut rename_text).desired_width(180.0));
                let should_rename = ui.button("Rename").clicked()
                    || (response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                        && rename_text.trim() != indication);
                if should_rename {
                    actions.push(HyperBackupUiAction::RenameIndicationPreset {
                        old_indication: indication.clone(),
                        new_indication: rename_text.trim().to_string(),
                    });
                }
                ui.data_mut(|data| data.insert_persisted(rename_id, rename_text));
            });
        }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "tree row rendering needs row metadata, view identity, and action sink state"
)]
#[expect(
    clippy::too_many_lines,
    reason = "tree row rendering keeps interaction and status visuals together"
)]
fn draw_tree_row(
    ui: &mut egui::Ui,
    _archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
    _visible_entries: &[VisibleTreeEntry],
    visible_entry: &VisibleTreeEntry,
    indication_presets: Option<&[String]>,
    warming_preview_paths: &BTreeSet<String>,
    cached_preview_paths: &BTreeSet<String>,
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
            let restoring = tree_state.is_directory_loading(visible_entry.path());
            let arrow = if restoring {
                "..."
            } else if tree_state.is_expanded(visible_entry.path()) {
                "▼"
            } else {
                "▶"
            };
            if ui.small_button(arrow).clicked() {
                actions.push(HyperBackupUiAction::ToggleExpanded {
                    view: TreeViewId::BackupTree,
                    path: visible_entry.path().clone(),
                });
            }
        } else {
            ui.add_space(22.0);
        }

        let label = tree_label(visible_entry.entry());
        let size_fraction =
            tree_state.sibling_size_fraction(visible_entry.path(), visible_entry.entry());
        let selected = tree_state.is_selected(visible_entry.path());
        let pending = tree_state.is_pending_selection(visible_entry.path());
        let auto_expand_pending = tree_state.is_auto_expand_pending(visible_entry.path());
        let loading_directory = tree_state.is_directory_loading(visible_entry.path());
        let prefetched = cached_preview_paths.contains(&visible_entry.path().render());
        let warming = warming_preview_paths.contains(&visible_entry.path().render());
        let desired_size = egui::vec2(
            ui.available_width(),
            ui.spacing()
                .interact_size
                .y
                .max(ui.text_style_height(&egui::TextStyle::Button)),
        );
        let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::click());

        if ui.is_rect_visible(rect) {
            if selected {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    ui.visuals().selection.bg_fill.gamma_multiply(0.4),
                );
            } else if loading_directory {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    egui::Color32::from_rgb(66, 108, 166).gamma_multiply(0.28),
                );
            } else if auto_expand_pending {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    egui::Color32::from_rgb(78, 134, 92).gamma_multiply(0.24),
                );
            } else if pending {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    ui.visuals().warn_fg_color.gamma_multiply(0.18),
                );
            } else if prefetched {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    egui::Color32::from_rgb(104, 74, 164).gamma_multiply(0.34),
                );
            } else if warming {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    egui::Color32::from_rgb(84, 55, 122).gamma_multiply(0.28),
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
                } else if loading_directory {
                    egui::Color32::from_rgb(104, 156, 224).gamma_multiply(0.5)
                } else if auto_expand_pending {
                    egui::Color32::from_rgb(116, 182, 128).gamma_multiply(0.45)
                } else if pending {
                    ui.visuals().warn_fg_color.gamma_multiply(0.4)
                } else if prefetched {
                    egui::Color32::from_rgb(157, 110, 235).gamma_multiply(0.55)
                } else if warming {
                    egui::Color32::from_rgb(132, 85, 196).gamma_multiply(0.45)
                } else {
                    ui.visuals().widgets.active.weak_bg_fill.gamma_multiply(0.7)
                };
                ui.painter().rect_filled(fill_rect, 2.0, fill_color);
            }

            let text_color = if selected {
                ui.visuals().selection.stroke.color
            } else if loading_directory {
                egui::Color32::from_rgb(220, 236, 255)
            } else if auto_expand_pending {
                egui::Color32::from_rgb(220, 246, 226)
            } else if pending {
                ui.visuals().warn_fg_color
            } else if prefetched {
                egui::Color32::from_rgb(232, 219, 255)
            } else if warming {
                egui::Color32::from_rgb(210, 182, 255)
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
                view: TreeViewId::BackupTree,
                path: visible_entry.path().clone(),
                entry: visible_entry.entry().clone(),
                request: selection_request,
            });
        }

        response.context_menu(|ui| {
            if let Some(indication_presets) = indication_presets {
                if indication_presets.is_empty() {
                    ui.label("No indications configured.");
                } else {
                    ui.label("Apply indication");
                    ui.separator();
                    for indication in indication_presets {
                        if ui.button(indication).clicked() {
                            actions.push(HyperBackupUiAction::ChangeIndication {
                                virtual_paths: vec![visible_entry.path().clone()],
                                indication: indication.clone(),
                                polarity: IndicationPolarity::Applied,
                            });
                            ui.close();
                        }
                    }
                }
            } else {
                ui.label("Open a project to apply indications.");
            }
        });

        if response.hovered() && visible_entry.entry().kind == EntryKind::File {
            actions.push(HyperBackupUiAction::HoverPreviewCandidate {
                path: visible_entry.path().clone(),
                entry: visible_entry.entry().clone(),
            });
        }

        if ui.is_rect_visible(rect)
            && visible_entry.entry().kind == EntryKind::File
            && is_previewable_image_name(&visible_entry.entry().name)
        {
            actions.push(HyperBackupUiAction::WarmVisiblePreviewCandidate {
                path: visible_entry.path().clone(),
                entry: visible_entry.entry().clone(),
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
    } else if visible_entry.entry().kind == EntryKind::Directory
        && tree_state.is_directory_loading(visible_entry.path())
    {
        ui.horizontal(|ui| {
            let depth = u16::try_from(visible_entry.depth()).map_or(f32::from(u16::MAX), f32::from);
            ui.add_space((depth + 1.0) * 18.0);
            ui.small(format!(
                "Restoring expanded directory {}...",
                visible_entry.path().render()
            ));
        });
    }
}

fn tree_label(entry: &DirectoryEntry) -> String {
    match entry.kind {
        EntryKind::Directory => format!("DIR  {}", entry.name),
        EntryKind::File => format!("FILE {}", entry.name),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "preview content rendering keeps all preview states in one branchy function"
)]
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
            preview_workspace.sync_to_image(path, preview_image.image_size, preview_image.byte_len);

            ui.horizontal_wrapped(|ui| {
                if ui.button("Rotate Left").clicked() {
                    preview_workspace.rotate_left();
                }
                if ui.button("Rotate Right").clicked() {
                    preview_workspace.rotate_right();
                }
                if ui.button("Flip Horizontally").clicked() {
                    preview_workspace.flip_horizontally();
                }
                if ui.button("Flip Vertically").clicked() {
                    preview_workspace.flip_vertically();
                }
            });
            ui.add_space(6.0);

            let available_size = ui.available_size_before_wrap();
            let desired_size = egui::vec2(
                available_size.x.max(120.0),
                (available_size.y - 48.0).max(120.0),
            );
            let (viewport_rect, response) =
                ui.allocate_exact_size(desired_size, egui::Sense::drag());
            let painter = ui.painter_at(viewport_rect);
            let texture_size = preview_image.texture.size_vec2();
            let transform = preview_workspace.transform();
            let oriented_texture_size = transformed_texture_size(texture_size, transform);
            let fit_scale = (viewport_rect.width() / oriented_texture_size.x)
                .min(viewport_rect.height() / oriented_texture_size.y)
                .min(1.0);

            let base_size = oriented_texture_size * fit_scale;
            let mut zoom_factor = preview_workspace.zoom_factor();
            let mut pan = preview_workspace.pan();

            if response.hovered() {
                let scroll_delta = ui.ctx().input(|input| input.raw_scroll_delta.y);
                if scroll_delta.abs() > f32::EPSILON {
                    let hover_pos = response.hover_pos().unwrap_or(viewport_rect.center());
                    let old_display_size = base_size * zoom_factor;
                    let old_rect = egui::Rect::from_center_size(
                        viewport_rect.center() + pan,
                        old_display_size,
                    );
                    let normalized = if old_rect.width() > 0.0 && old_rect.height() > 0.0 {
                        egui::vec2(
                            (hover_pos.x - old_rect.min.x) / old_rect.width(),
                            (hover_pos.y - old_rect.min.y) / old_rect.height(),
                        )
                    } else {
                        egui::vec2(0.5, 0.5)
                    };

                    let zoom_multiplier = (scroll_delta / 240.0).exp();
                    let new_zoom_factor = (zoom_factor * zoom_multiplier).clamp(1.0, 24.0);
                    let new_display_size = base_size * new_zoom_factor;
                    let new_min = egui::pos2(
                        hover_pos.x - (normalized.x * new_display_size.x),
                        hover_pos.y - (normalized.y * new_display_size.y),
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

            let image_rect =
                egui::Rect::from_center_size(viewport_rect.center() + pan, display_size);
            painter.rect_filled(viewport_rect, 4.0, ui.visuals().extreme_bg_color);
            paint_transformed_preview_image(
                &painter,
                preview_image.texture.id(),
                image_rect,
                transform,
            );
            painter.rect_stroke(
                viewport_rect,
                4.0,
                ui.visuals().widgets.noninteractive.bg_stroke,
                egui::StrokeKind::Middle,
            );

            if response.hovered() {
                ui.ctx()
                    .set_cursor_icon(if response.dragged_by(egui::PointerButton::Primary) {
                        egui::CursorIcon::Grabbing
                    } else {
                        egui::CursorIcon::Grab
                    });
            }
        }
    }
}

fn is_supported_tree_entry(entry: &DirectoryEntry) -> bool {
    entry.kind == EntryKind::Directory || is_previewable_image_name(&entry.name)
}

fn clamp_preview_pan(
    viewport_size: egui::Vec2,
    image_size: egui::Vec2,
    pan: egui::Vec2,
) -> egui::Vec2 {
    let overflow_x = ((image_size.x - viewport_size.x) * 0.5).max(0.0);
    let overflow_y = ((image_size.y - viewport_size.y) * 0.5).max(0.0);
    egui::vec2(
        pan.x.clamp(-overflow_x, overflow_x),
        pan.y.clamp(-overflow_y, overflow_y),
    )
}

fn transformed_texture_size(
    texture_size: egui::Vec2,
    transform: PreviewImageTransform,
) -> egui::Vec2 {
    if transform.swaps_axes() {
        egui::vec2(texture_size.y, texture_size.x)
    } else {
        texture_size
    }
}

fn paint_transformed_preview_image(
    painter: &egui::Painter,
    texture_id: egui::TextureId,
    image_rect: egui::Rect,
    transform: PreviewImageTransform,
) {
    let mut mesh = egui::epaint::Mesh::with_texture(texture_id);
    let uv_corners = transform.uv_corners();
    let positions = [
        image_rect.left_top(),
        image_rect.right_top(),
        image_rect.right_bottom(),
        image_rect.left_bottom(),
    ];

    let start = u32::try_from(mesh.vertices.len()).unwrap_or(0);
    for (position, uv) in positions.into_iter().zip(uv_corners) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: position,
            uv,
            color: egui::Color32::WHITE,
        });
    }
    mesh.indices
        .extend_from_slice(&[start, start + 1, start + 2, start, start + 2, start + 3]);
    painter.add(egui::Shape::mesh(mesh));
}
