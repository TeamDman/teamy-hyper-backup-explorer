use crate::annicuration::AnnicurationProjectConfig;
use crate::annicuration::EnsureDecompressedRequest;
use crate::annicuration::EventProjection;
use crate::annicuration::IndicationPolarity;
use crate::annicuration::ProjectedIndication;
use crate::hyper::BackupArchive;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
use crate::ui::preview::PreviewCache;
use crate::ui::preview::PreviewCacheStats;
use crate::ui::preview::PreviewLoadResult;
use crate::ui::preview::PreviewWorkspaceState;
use crate::ui::state::BackupTreeState;
use crate::ui::state::HyperBackupUiState;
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
    OutputDestinations,
    ExtractionQueue,
    Inspector,
}

impl HyperBackupUiPane {
    fn title(&self) -> &'static str {
        match self {
            Self::BackupTree => "Backup Tree",
            Self::PreviewWorkspace => "Preview Workspace",
            Self::OutputDestinations => "Output Destinations",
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
    ChangeIndication {
        virtual_paths: Vec<VirtualPath>,
        indication: String,
        polarity: IndicationPolarity,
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

struct IndicationUiContext<'a> {
    project_config: Option<&'a AnnicurationProjectConfig>,
    projection: Option<&'a EventProjection>,
    actions: &'a mut Vec<HyperBackupUiAction>,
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
                draw_backup_tree_pane(ui, self.archive, self.state.backup_tree_mut());
            }
            // ui[impl layout.includes-preview-workspace-pane]
            HyperBackupUiPane::PreviewWorkspace => {
                let latest_selection = self
                    .state
                    .backup_tree()
                    .most_recently_selected_entry()
                    .cloned();
                let selected_entries = self.state.backup_tree().selected_entries();
                let (preview_workspace, preview_cache) = self.state.preview_parts_mut();
                let mut indication_context = IndicationUiContext {
                    project_config: self.project_config,
                    projection: self.projection,
                    actions: self.actions,
                };
                draw_preview_workspace_pane(
                    ui,
                    self.archive,
                    latest_selection.as_ref(),
                    &selected_entries,
                    preview_workspace,
                    preview_cache,
                    &mut indication_context,
                );
            }
            // ui[impl layout.includes-output-destinations-pane]
            HyperBackupUiPane::OutputDestinations => draw_output_destinations_pane(ui),
            // ui[impl layout.includes-queue-pane]
            HyperBackupUiPane::ExtractionQueue => {
                draw_extraction_queue_pane(ui, self.queue_snapshot, self.actions);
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
    let output_destinations = tiles.insert_pane(HyperBackupUiPane::OutputDestinations);
    let extraction_queue = tiles.insert_pane(HyperBackupUiPane::ExtractionQueue);
    let inspector = tiles.insert_pane(HyperBackupUiPane::Inspector);

    let preview_column = tiles.insert_vertical_tile(vec![preview_workspace, inspector]);
    let right_column = tiles.insert_vertical_tile(vec![output_destinations, extraction_queue]);
    let root = tiles.insert_horizontal_tile(vec![backup_tree, preview_column, right_column]);

    egui_tiles::Tree::new("teamy_hyper_backup_explorer_ui", root, tiles)
}

fn draw_backup_tree_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    tree_state: &mut BackupTreeState,
) {
    let root = VirtualPath::default();

    ui.label("Virtual backup tree");
    ui.label("Ctrl-click toggles items. Shift-click selects a visible range.");
    ui.separator();
    tree_state.ensure_loaded(archive, &root);

    egui::ScrollArea::vertical()
        .id_salt("backup_tree_scroll")
        .show(ui, |ui| {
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
                draw_tree_row(ui, archive, tree_state, &visible_entries, visible_entry);
            }
        });
}

fn draw_output_destinations_pane(ui: &mut egui::Ui) {
    ui.label("Output destination management is the next slice.");
    ui.separator();
    ui.label("This pane will hold one or more validated Windows output paths.");
}

fn draw_extraction_queue_pane(
    ui: &mut egui::Ui,
    queue_snapshot: Option<&DecompressionQueueSnapshot>,
    actions: &mut Vec<HyperBackupUiAction>,
) {
    ui.label("Extraction queue");
    ui.separator();
    let Some(snapshot) = queue_snapshot else {
        ui.label("Open a project to enable decompression queue controls.");
        return;
    };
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

fn draw_preview_workspace_pane(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    latest_selection: Option<&SelectedEntry>,
    selected_entries: &[SelectedEntry],
    preview_workspace: &mut PreviewWorkspaceState,
    preview_cache: &mut PreviewCache,
    indication_context: &mut IndicationUiContext<'_>,
) {
    ui.label("Preview workspace");
    ui.separator();

    // ui[impl preview.shows-most-recent-selection]
    ui.group(|ui| {
        ui.set_min_height(220.0);
        ui.label("Selection preview");
        ui.label("This follows the most recently added selected item.");
        if let Some(selection) = latest_selection {
            ui.monospace(selection.path().render());
            ui.separator();
            draw_preview_contents(
                ui,
                archive,
                preview_cache,
                selection.path(),
                selection.entry(),
            );
        } else {
            ui.label("Select an item in the backup tree to preview it here.");
        }
    });

    ui.add_space(8.0);
    draw_indication_controls(
        ui,
        selected_entries,
        indication_context.project_config,
        indication_context.projection,
        indication_context.actions,
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label("Pinned previews");
        let pin_button = ui.add_enabled(
            latest_selection.is_some(),
            egui::Button::new("Pin latest to next slot"),
        );
        if pin_button.clicked()
            && let Some(selection) = latest_selection
        {
            preview_workspace.assign_next_available(selection.path());
        }
    });

    egui::Grid::new("preview_workspace_grid")
        .num_columns(2)
        .spacing([8.0, 8.0])
        .show(ui, |ui| {
            for slot_index in 0..preview_workspace.slot_count() {
                draw_preview_slot(ui, archive, preview_cache, preview_workspace, slot_index);
                if slot_index % 2 == 1 {
                    ui.end_row();
                }
            }
        });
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
    visible_entries: &[VisibleTreeEntry],
    visible_entry: &VisibleTreeEntry,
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

        let label = visible_entry.entry().render();
        let selected = tree_state.is_selected(visible_entry.path());
        let response = ui.selectable_label(selected, label);

        if response.clicked() {
            tree_state.apply_selection(
                visible_entry.path(),
                visible_entry.entry(),
                selection_request,
                visible_entries,
            );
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

fn draw_preview_slot(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    preview_cache: &mut PreviewCache,
    preview_workspace: &mut PreviewWorkspaceState,
    slot_index: usize,
) {
    let assigned_path = preview_workspace.slot_path(slot_index);
    let mut clear_requested = false;
    let frame = egui::Frame::group(ui.style());

    frame.show(ui, |ui| {
        ui.set_min_size(egui::vec2(280.0, 220.0));
        ui.horizontal(|ui| {
            ui.label(format!("Preview Slot {}", slot_index + 1));
            if assigned_path.is_some() && ui.small_button("Clear").clicked() {
                clear_requested = true;
            }
        });
        ui.separator();

        if let Some(path) = assigned_path.as_ref() {
            match archive.resolve_entry(path) {
                Ok(entry) => {
                    ui.monospace(path.render());
                    ui.separator();
                    draw_preview_contents(ui, archive, preview_cache, path, &entry);
                }
                Err(error) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("Failed to resolve {}: {error}", path.render()),
                    );
                }
            }
        } else {
            ui.centered_and_justified(|ui| {
                ui.label("Drop a file here to pin an additional preview.");
            });
        }
    });

    if clear_requested {
        preview_workspace.clear_slot(slot_index);
    }
}

fn draw_preview_contents(
    ui: &mut egui::Ui,
    archive: &BackupArchive,
    preview_cache: &mut PreviewCache,
    path: &VirtualPath,
    entry: &DirectoryEntry,
) {
    match preview_cache.load_preview_for_entry(ui.ctx(), archive, path, entry) {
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
            let available_size = ui.available_size_before_wrap();
            let desired_size = egui::vec2(available_size.x.max(120.0), available_size.y.max(120.0));
            let texture_size = preview_image.texture.size_vec2();
            let scale = (desired_size.x / texture_size.x)
                .min(desired_size.y / texture_size.y)
                .min(1.0);
            ui.centered_and_justified(|ui| {
                ui.image((preview_image.texture.id(), texture_size * scale));
            });
            ui.separator();
            ui.monospace(format!(
                "{} x {} px",
                preview_image.image_size[0], preview_image.image_size[1]
            ));
            ui.monospace(format!("cached bytes: {}", preview_image.byte_len));
        }
    }
}
