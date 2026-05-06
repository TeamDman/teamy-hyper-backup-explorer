use crate::annicuration::AnnicurationProject;
use crate::annicuration::DecompressionQueueProjection;
use crate::annicuration::EnsureDecompressedOutcome;
use crate::annicuration::EnsureDecompressedRequest;
use crate::annicuration::ProjectEvent;
use crate::annicuration::RecentProjectsFile;
use crate::annicuration::ensure_decompressed_output_cancellable;
use crate::annicuration::read_recent_projects;
use crate::annicuration::record_recent_project;
use crate::hyper::BackupArchive;
use crate::paths::APP_HOME;
use crate::ui::behavior::DecompressionJobSummarySnapshot;
use crate::ui::behavior::DecompressionQueueSnapshot;
use crate::ui::behavior::FileTypeSummary;
use crate::ui::behavior::FileTypeSummaryRow;
use crate::ui::behavior::HyperBackupUiAction;
use crate::ui::behavior::HyperBackupUiBehavior;
use crate::ui::behavior::HyperBackupUiPane;
use crate::ui::behavior::PreviewDisplaySource;
use crate::ui::behavior::PreviewDisplayTarget;
use crate::ui::behavior::capture_tree_layout;
use crate::ui::behavior::create_default_tree;
use crate::ui::behavior::restore_tree_from_layout;
use crate::ui::preview::LoadedPreviewResult;
use crate::ui::preview::PreviewCancellationToken;
use crate::ui::preview::is_previewable_image_name;
use crate::ui::preview::load_preview_result_cancellable;
use crate::ui::state::HyperBackupUiState;
use crate::ui::state::SelectedEntry;
use crate::ui::state::SelectionRequest;
use crate::ui::state::VisibleTreeEntry;
use crate::hyper::DirectoryEntry;
use crate::hyper::EntryKind;
use crate::hyper::VirtualPath;
use eframe::egui;
use eyre::eyre;
use rfd::FileDialog;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::time::Duration;
use tokio::task::JoinSet;
#[cfg(feature = "tracy")]
use tracing::debug_span;
use tracing::info_span;

const HOVER_PREFETCH_DELAY_SECONDS: f64 = 0.2;
const MAX_RUNNING_PREVIEW_JOBS: usize = 4;

/// # Errors
///
/// This function will return an error if the native eframe UI fails to start.
pub fn run_ui(initial_archive: Option<BackupArchive>) -> eyre::Result<()> {
    let title = "Teamy Hyper Backup Explorer".to_string();
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 720.0]),
        ..Default::default()
    };

    eframe::run_native(
        &title,
        native_options,
        Box::new(move |_cc| Ok(Box::new(HyperBackupUiApp::new(initial_archive.clone())))),
    )
    .map_err(|error| eyre!("Failed to run eframe: {error}"))
}

#[derive(Debug)]
struct HyperBackupUiApp {
    archive: Option<BackupArchive>,
    active_backup_path: Option<PathBuf>,
    project: Option<AnnicurationProject>,
    recent_projects: RecentProjectsFile,
    status_message: Option<String>,
    queue: DecompressionQueueState,
    preview_load: PreviewLoadState,
    file_types: FileTypeState,
    backup_tree_discovery: BackupTreeDiscoveryState,
    selection_history: SelectionHistoryState,
    state: HyperBackupUiState,
    tree: egui_tiles::Tree<HyperBackupUiPane>,
}

impl HyperBackupUiApp {
    fn new(initial_archive: Option<BackupArchive>) -> Self {
        let active_backup_path = initial_archive
            .as_ref()
            .map(|archive| archive.bkpi_path().to_path_buf());
        Self {
            archive: initial_archive,
            active_backup_path,
            project: None,
            recent_projects: read_recent_projects(&APP_HOME).unwrap_or_default(),
            status_message: None,
            queue: DecompressionQueueState::default(),
            preview_load: PreviewLoadState::default(),
            file_types: FileTypeState::default(),
            backup_tree_discovery: BackupTreeDiscoveryState::default(),
            selection_history: SelectionHistoryState::default(),
            state: HyperBackupUiState::default(),
            tree: create_default_tree(),
        }
    }

    fn reset_preview_load_state(&mut self) {
        self.cancel_all_preview_jobs();
        self.preview_load = PreviewLoadState::default();
    }

    fn cancel_background_workers(&mut self) {
        self.cancel_all_preview_jobs();
        self.cancel_file_type_scan();
        self.cancel_backup_tree_discovery();
        self.cancel_decompression_jobs();
    }

    fn open_project(&mut self, path: &Path) {
        match AnnicurationProject::open(path) {
            Ok(mut project) => {
                self.cancel_background_workers();
                let backup_to_open = project.config().last_active_backup.clone();
                if let Err(error) = record_recent_project(&APP_HOME, project.home()) {
                    self.status_message = Some(format!(
                        "Project opened, but recents update failed: {error}"
                    ));
                } else {
                    self.status_message =
                        Some(format!("Opened project {}", project.home().display()));
                }
                self.recent_projects = read_recent_projects(&APP_HOME).unwrap_or_default();
                self.archive = None;
                self.active_backup_path = None;
                self.reset_preview_load_state();
                self.file_types = FileTypeState::default();
                self.backup_tree_discovery = BackupTreeDiscoveryState::default();
                self.selection_history = SelectionHistoryState::default();
                self.state = HyperBackupUiState::default();
                self.queue = DecompressionQueueState::default();
                self.tree = create_default_tree();
                if let Some(path) = backup_to_open {
                    self.open_backup_for_project(&mut project, &path);
                }
                self.project = Some(project);
                self.restore_panel_layout_state();
                self.restore_backup_tree_view_state();
                self.configure_queue_from_project();
                if self.archive.is_some() {
                    self.reconcile_decompression_queue();
                }
            }
            Err(error) => {
                self.status_message = Some(format!("Failed to open project: {error}"));
            }
        }
    }

    fn create_project(&mut self, path: &Path) {
        match AnnicurationProject::create(path) {
            Ok(project) => {
                self.cancel_background_workers();
                if let Err(error) = record_recent_project(&APP_HOME, project.home()) {
                    self.status_message = Some(format!(
                        "Project created, but recents update failed: {error}"
                    ));
                } else {
                    self.status_message =
                        Some(format!("Created project {}", project.home().display()));
                }
                self.recent_projects = read_recent_projects(&APP_HOME).unwrap_or_default();
                self.archive = None;
                self.active_backup_path = None;
                self.reset_preview_load_state();
                self.file_types = FileTypeState::default();
                self.backup_tree_discovery = BackupTreeDiscoveryState::default();
                self.selection_history = SelectionHistoryState::default();
                self.state = HyperBackupUiState::default();
                self.queue = DecompressionQueueState::default();
                self.tree = create_default_tree();
                self.project = Some(project);
                self.restore_panel_layout_state();
                self.configure_queue_from_project();
            }
            Err(error) => {
                self.status_message = Some(format!("Failed to create project: {error}"));
            }
        }
    }

    fn open_backup_for_current_project(&mut self, path: &Path) {
        let Some(mut project) = self.project.take() else {
            self.status_message =
                Some("Open or create a project before opening a backup.".to_string());
            return;
        };
        self.open_backup_for_project(&mut project, path);
        self.project = Some(project);
        self.restore_panel_layout_state();
        self.restore_backup_tree_view_state();
        self.configure_queue_from_project();
        if self.archive.is_some() {
            self.reconcile_decompression_queue();
        }
    }

    fn open_backup_for_project(&mut self, project: &mut AnnicurationProject, path: &Path) {
        match project.record_backup_opened(path).and_then(|canonical| {
            let archive = BackupArchive::open(&canonical)?;
            Ok((canonical, archive))
        }) {
            Ok((canonical, archive)) => {
                self.cancel_background_workers();
                self.active_backup_path = Some(canonical.clone());
                self.archive = Some(archive);
                self.reset_preview_load_state();
                self.file_types = FileTypeState::default();
                self.backup_tree_discovery = BackupTreeDiscoveryState::default();
                self.selection_history = SelectionHistoryState::default();
                self.state = HyperBackupUiState::default();
                self.queue = DecompressionQueueState::default();
                self.tree = create_default_tree();
                self.status_message = Some(format!("Opened backup {}", canonical.display()));
            }
            Err(error) => {
                self.status_message = Some(format!("Failed to open backup: {error}"));
            }
        }
    }
}

impl eframe::App for HyperBackupUiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_preview_results(ctx);
        self.poll_backup_tree_discovery();
        self.poll_file_types();
        self.sync_backup_tree_flatten_discovery();
        self.handle_history_pointer_buttons(ctx);
        self.handle_random_selection_hotkey(ctx);
        self.preview_load.hover_seen_this_frame = false;
        self.preview_load.visible_candidates.clear();

        egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                let project_label = self.project.as_ref().map_or_else(
                    || "No project".to_string(),
                    |project| format!("Project: {}", project.home().display()),
                );
                ui.label(project_label);

                if let Some(path) = &self.active_backup_path {
                    ui.separator();
                    ui.label(format!("Backup: {}", path.display()));
                }

                if self.project.is_some() {
                    ui.separator();
                    if ui.button("Save Panels").clicked() {
                        self.save_panel_layout_state();
                    }
                    if ui.button("Reset Panels").clicked() {
                        self.reset_panel_layout_state();
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Quit").clicked() {
                        self.cancel_background_workers();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });
        });

        egui::TopBottomPanel::bottom("status_panel").show(ctx, |ui| {
            if let Some(message) = &self.status_message {
                ui.label(message);
            } else {
                ui.label("Ready");
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| match (&self.project, &self.archive) {
            (None, _) => draw_project_picker(ui, self),
            (Some(_), None) => draw_backup_picker(ui, self),
            (Some(project), Some(archive)) => {
                let mut actions = Vec::new();
                let queue_snapshot = self.queue.snapshot();
                let preview_target = self.preview_display_target();
                let warming_preview_paths = self.preview_load.warming_paths();
                let cached_preview_paths = self.state.preview_cache().cached_result_paths();
                let mut behavior = HyperBackupUiBehavior::new(
                    archive,
                    &mut self.state,
                    Some(project.config()),
                    Some(project.projection()),
                    Some(&queue_snapshot),
                    preview_target.as_ref(),
                    &warming_preview_paths,
                    &cached_preview_paths,
                    self.file_types.summary.as_ref(),
                    self.file_types.loading,
                    self.file_types.error.as_deref(),
                    self.backup_tree_discovery.loading,
                    &mut actions,
                );
                self.tree.ui(&mut behavior, ui);
                self.apply_ui_actions(ctx, actions);
                self.drive_hover_prefetch(ctx);
                self.cancel_stale_preview_jobs();
                self.spawn_preview_jobs(ctx);
            }
        });

    self.persist_panel_layout_state();
    self.persist_backup_tree_view_state();

        self.poll_decompression_results();
        self.spawn_decompression_jobs();
        if self.preview_load.pending_selection.is_some()
            || self.preview_load.hover_candidate.is_some()
            || self.preview_load.has_active_jobs()
            || self.file_types.loading
            || self.backup_tree_discovery.loading
        {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

#[derive(Debug, Default)]
struct PreviewLoadState {
    pending_selection: Option<PendingPreviewSelection>,
    hover_candidate: Option<HoveredPreviewCandidate>,
    hover_seen_this_frame: bool,
    visible_candidates: BTreeMap<String, VisiblePreviewCandidate>,
    jobs: BTreeMap<String, PreviewJobHandle>,
    join_set: JoinSet<PreviewJobResult>,
}

#[derive(Debug, Default)]
struct FileTypeState {
    summary: Option<FileTypeSummary>,
    error: Option<String>,
    loading: bool,
    receiver: Option<Receiver<FileTypeScanUpdate>>,
    cancel: Option<CancellationFlag>,
}

#[derive(Debug, Default)]
struct BackupTreeDiscoveryState {
    started: bool,
    loading: bool,
    receiver: Option<Receiver<BackupTreeDiscoveryUpdate>>,
    cancel: Option<CancellationFlag>,
}

#[derive(Debug, Clone)]
struct PendingPreviewSelection {
    path: VirtualPath,
    entry: DirectoryEntry,
    request: SelectionRequest,
}

#[derive(Debug, Clone)]
struct HoveredPreviewCandidate {
    path: VirtualPath,
    entry: DirectoryEntry,
    hover_started_at: f64,
}

#[derive(Debug, Clone)]
struct VisiblePreviewCandidate {
    path: VirtualPath,
    entry: DirectoryEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PreviewJobPriority {
    Visible,
    Hover,
    Selection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewJobState {
    Pending,
    Running,
}

#[derive(Debug, Clone)]
struct PreviewJobRequest {
    path: VirtualPath,
    entry: DirectoryEntry,
    priority: PreviewJobPriority,
}

#[derive(Debug)]
struct PreviewJobHandle {
    request: PreviewJobRequest,
    state: PreviewJobState,
    cancel: PreviewCancellationToken,
}

#[derive(Debug)]
struct PreviewJobResult {
    path: VirtualPath,
    result: LoadedPreviewResult,
    cancelled: bool,
}

#[derive(Clone, Debug, Default)]
struct CancellationFlag {
    cancelled: Arc<AtomicBool>,
}

impl CancellationFlag {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Default)]
struct SelectionHistoryState {
    events: Vec<SelectionHistoryEvent>,
    cursor: Option<usize>,
}

#[derive(Debug, Clone)]
struct SelectionHistoryEvent {
    entries: Vec<SelectedEntry>,
}

#[derive(Debug, Default)]
struct DecompressionQueueState {
    projection: DecompressionQueueProjection,
    running: BTreeMap<PathBuf, RunningDecompressionJob>,
    completed: Vec<DecompressionJobSummary>,
    join_set: JoinSet<DecompressionJobResult>,
    paused: bool,
    concurrency_limit: usize,
}

#[derive(Debug, Clone)]
struct RunningDecompressionJob {
    request: EnsureDecompressedRequest,
    cancel: CancellationFlag,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DecompressionJobSummary {
    virtual_path: String,
    indication: String,
    output_path: PathBuf,
    status: DecompressionJobStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DecompressionJobStatus {
    Completed { bytes_copied: u64 },
    Failed { error: String },
}

#[derive(Debug)]
struct DecompressionJobResult {
    request: EnsureDecompressedRequest,
    result: eyre::Result<EnsureDecompressedOutcome>,
}

#[derive(Debug, Clone)]
enum FileTypeScanUpdate {
    Progress(FileTypeSummary),
    Completed(FileTypeSummary),
    Failed(String),
}

#[derive(Debug, Clone)]
enum BackupTreeDiscoveryUpdate {
    DirectoryLoaded {
        path: VirtualPath,
        entries: Vec<DirectoryEntry>,
    },
    DirectoryFailed {
        path: VirtualPath,
        error: String,
    },
    Finished,
}

impl HyperBackupUiApp {
    fn preview_display_target(&self) -> Option<PreviewDisplayTarget> {
        if let Some(candidate) = self.preview_load.hover_candidate.as_ref() {
            return Some(PreviewDisplayTarget::new(
                candidate.path.clone(),
                candidate.entry.clone(),
                PreviewDisplaySource::Hover,
            ));
        }

        self.state
            .backup_tree()
            .most_recently_selected_entry()
            .cloned()
            .map(|selection| {
                PreviewDisplayTarget::new(
                    selection.path().clone(),
                    selection.entry().clone(),
                    PreviewDisplaySource::Selection,
                )
            })
    }

    fn apply_ui_actions(&mut self, ctx: &egui::Context, actions: Vec<HyperBackupUiAction>) {
        for action in actions {
            match action {
                HyperBackupUiAction::RequestSelection {
                    path,
                    entry,
                    request,
                } => self.request_selection(ctx, path, entry, request),
                HyperBackupUiAction::HoverPreviewCandidate { path, entry } => {
                    self.observe_hover_preview_candidate(ctx, path, entry);
                }
                HyperBackupUiAction::WarmVisiblePreviewCandidate { path, entry } => {
                    self.observe_visible_preview_candidate(path, entry);
                }
                HyperBackupUiAction::ChangeIndication {
                    virtual_paths,
                    indication,
                    polarity,
                } => {
                    let Some(project) = self.project.as_mut() else {
                        return;
                    };
                    let Some(source_bkpi_path) = self.active_backup_path.clone() else {
                        return;
                    };
                    for virtual_path in virtual_paths {
                        if let Err(error) = project.change_indication(
                            &virtual_path,
                            &indication,
                            polarity,
                            &source_bkpi_path,
                        ) {
                            self.status_message =
                                Some(format!("Failed to write indication: {error}"));
                            return;
                        }
                    }
                    self.status_message =
                        Some(format!("Recorded {polarity:?} indication {indication}"));
                    self.reconcile_decompression_queue();
                }
                HyperBackupUiAction::ClearIndication {
                    virtual_paths,
                    indication,
                } => {
                    let Some(project) = self.project.as_mut() else {
                        return;
                    };
                    let Some(source_bkpi_path) = self.active_backup_path.clone() else {
                        return;
                    };
                    for virtual_path in virtual_paths {
                        if let Err(error) =
                            project.clear_indication(&virtual_path, &indication, &source_bkpi_path)
                        {
                            self.status_message =
                                Some(format!("Failed to clear indication: {error}"));
                            return;
                        }
                    }
                    self.status_message = Some(format!("Cleared indication {indication}"));
                    self.reconcile_decompression_queue();
                }
                HyperBackupUiAction::AddIndicationPreset { indication } => {
                    let Some(project) = self.project.as_mut() else {
                        return;
                    };
                    if let Err(error) = project.add_indication_preset(&indication) {
                        self.status_message =
                            Some(format!("Failed to add indication preset {indication}: {error}"));
                        return;
                    }
                    self.status_message = Some(format!("Added indication preset {indication}"));
                }
                HyperBackupUiAction::RenameIndicationPreset {
                    old_indication,
                    new_indication,
                } => {
                    let Some(project) = self.project.as_mut() else {
                        return;
                    };
                    if let Err(error) =
                        project.rename_indication_preset(&old_indication, &new_indication)
                    {
                        self.status_message = Some(format!(
                            "Failed to rename indication preset {old_indication} to {new_indication}: {error}"
                        ));
                        return;
                    }
                    self.configure_queue_from_project();
                    self.status_message = Some(format!(
                        "Renamed indication preset {old_indication} to {new_indication}"
                    ));
                    self.reconcile_decompression_queue();
                }
                HyperBackupUiAction::ToggleDecompressIndication {
                    indication,
                    enabled,
                } => {
                    let Some(project) = self.project.as_mut() else {
                        return;
                    };
                    if let Err(error) = project.set_decompress_indication_enabled(&indication, enabled)
                    {
                        self.status_message = Some(format!(
                            "Failed to update synced indication {indication}: {error}"
                        ));
                        return;
                    }
                    self.configure_queue_from_project();
                    self.status_message = Some(if enabled {
                        format!("{indication} will now sync into the project indicated directory")
                    } else {
                        format!("{indication} will no longer sync into the project indicated directory")
                    });
                    self.reconcile_decompression_queue();
                }
                HyperBackupUiAction::SyncDecompressionQueue => self.reconcile_decompression_queue(),
                HyperBackupUiAction::SetDecompressionPaused(paused) => {
                    self.queue.paused = paused;
                    self.status_message = Some(if paused {
                        "Decompression queue paused".to_string()
                    } else {
                        "Decompression queue resumed".to_string()
                    });
                }
                HyperBackupUiAction::SetDecompressionConcurrency(limit) => {
                    self.queue.concurrency_limit = limit.clamp(1, 16);
                    self.status_message = Some(format!(
                        "Decompression concurrency set to {}",
                        self.queue.concurrency_limit
                    ));
                }
                HyperBackupUiAction::DequeueDecompression(output_path) => {
                    if self.queue.projection.dequeue_output(&output_path).is_some() {
                        self.status_message = Some(format!("Dequeued {}", output_path.display()));
                    }
                }
                HyperBackupUiAction::StartFileTypeScan => self.ensure_file_type_scan(),
            }
        }
    }

    fn configure_queue_from_project(&mut self) {
        let Some(project) = self.project.as_ref() else {
            return;
        };
        self.queue.concurrency_limit = project.config().decompression_concurrency_limit.max(1);
    }

    fn request_selection(
        &mut self,
        _ctx: &egui::Context,
        path: VirtualPath,
        entry: DirectoryEntry,
        request: SelectionRequest,
    ) {
        let _span = info_span!("request_preview_selection").entered();

        if entry.kind != EntryKind::File || request.toggle || request.range {
            self.apply_selection_now(&path, &entry, request);
            return;
        }

        if self.state.preview_cache().has_cached_result(&path) {
            self.apply_selection_now(&path, &entry, request);
            return;
        }

        if self.archive.is_none() {
            self.apply_selection_now(&path, &entry, request);
            return;
        }

        self.preview_load.pending_selection = Some(PendingPreviewSelection {
            path: path.clone(),
            entry,
            request,
        });
        self.state.backup_tree_mut().set_pending_selection(&path);
        self.enqueue_preview_request(path, PreviewJobPriority::Selection);
    }

    fn apply_selection_now(
        &mut self,
        path: &VirtualPath,
        entry: &DirectoryEntry,
        request: SelectionRequest,
    ) {
        let visible_entries = self.state.backup_tree().visible_entries();
        self.state.backup_tree_mut().clear_pending_selection();
        self.state
            .backup_tree_mut()
            .apply_selection(path, entry, request, &visible_entries);
        self.record_selection_history_event();
    }

    fn poll_preview_results(&mut self, ctx: &egui::Context) {
        let () = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("poll_preview_results").entered();

            loop {
                let Some(join_result) = self.preview_load.join_set.try_join_next() else {
                    break;
                };
                match join_result {
                    Ok(job_result) => self.handle_preview_result(ctx, job_result),
                    Err(error) => {
                        self.state.backup_tree_mut().clear_pending_selection();
                        self.preview_load.pending_selection = None;
                        self.status_message = Some(format!("Preview worker failed: {error}"));
                    }
                }
            }
        };
    }

    fn handle_preview_result(&mut self, ctx: &egui::Context, job_result: PreviewJobResult) {
        self.preview_load.jobs.remove(&job_result.path.render());
        if job_result.cancelled || matches!(job_result.result, LoadedPreviewResult::Cancelled) {
            return;
        }

        self.state
            .preview_cache_mut()
            .store_loaded_result(ctx, &job_result.path, job_result.result);

        let should_commit = self
            .preview_load
            .pending_selection
            .as_ref()
            .is_some_and(|pending| pending.path == job_result.path);
        if !should_commit {
            return;
        }

        let Some(pending) = self.preview_load.pending_selection.take() else {
            return;
        };
        self.apply_selection_now(&pending.path, &pending.entry, pending.request);
    }

    fn observe_hover_preview_candidate(
        &mut self,
        ctx: &egui::Context,
        path: VirtualPath,
        entry: DirectoryEntry,
    ) {
        self.preview_load.hover_seen_this_frame = true;
        let now = ctx.input(|input| input.time);
        match self.preview_load.hover_candidate.as_mut() {
            Some(candidate) if candidate.path == path => {}
            Some(candidate) => {
                *candidate = HoveredPreviewCandidate {
                    path,
                    entry,
                    hover_started_at: now,
                };
            }
            None => {
                self.preview_load.hover_candidate = Some(HoveredPreviewCandidate {
                    path,
                    entry,
                    hover_started_at: now,
                });
            }
        }
    }

    fn observe_visible_preview_candidate(&mut self, path: VirtualPath, entry: DirectoryEntry) {
        if entry.kind != EntryKind::File || !is_previewable_image_name(&entry.name) {
            return;
        }

        self.preview_load.visible_candidates.insert(
            path.render(),
            VisiblePreviewCandidate { path, entry },
        );
    }

    fn drive_hover_prefetch(&mut self, ctx: &egui::Context) {
        if !self.preview_load.hover_seen_this_frame {
            self.preview_load.hover_candidate = None;
            return;
        }

        let Some(candidate) = self.preview_load.hover_candidate.clone() else {
            return;
        };
        if self.state.preview_cache().has_cached_result(&candidate.path) {
            return;
        }

        let now = ctx.input(|input| input.time);
        if now - candidate.hover_started_at < HOVER_PREFETCH_DELAY_SECONDS {
            return;
        }

        self.enqueue_preview_request(candidate.path, PreviewJobPriority::Hover);
    }

    fn enqueue_preview_request(&mut self, path: VirtualPath, priority: PreviewJobPriority) {
        if self.state.preview_cache().has_cached_result(&path) {
            return;
        }

        let entry = if let Some(pending) = self.preview_load.pending_selection.as_ref()
            && pending.path == path
        {
            pending.entry.clone()
        } else if let Some(candidate) = self.preview_load.hover_candidate.as_ref()
            && candidate.path == path
        {
            candidate.entry.clone()
        } else if let Some(candidate) = self.preview_load.visible_candidates.get(&path.render()) {
            candidate.entry.clone()
        } else {
            return;
        };

        let key = path.render();
        if let Some(handle) = self.preview_load.jobs.get_mut(&key) {
            if priority > handle.request.priority {
                handle.request.priority = priority;
            }
            handle.request.entry = entry;
            return;
        }

        self.preview_load.jobs.insert(
            key,
            PreviewJobHandle {
                request: PreviewJobRequest {
                    path,
                    entry,
                    priority,
                },
                state: PreviewJobState::Pending,
                cancel: PreviewCancellationToken::new(),
            },
        );
    }

    fn cancel_stale_preview_jobs(&mut self) {
        let desired_paths = self.desired_preview_paths();
        let stale_pending_paths = self
            .preview_load
            .jobs
            .iter_mut()
            .filter_map(|(path, handle)| {
                if desired_paths.contains(path) {
                    return None;
                }

                if handle.state == PreviewJobState::Running {
                    handle.cancel.cancel();
                    None
                } else {
                    Some(path.clone())
                }
            })
            .collect::<Vec<_>>();

        for path in stale_pending_paths {
            self.preview_load.jobs.remove(&path);
        }
    }

    fn desired_preview_paths(&self) -> BTreeSet<String> {
        let mut paths = self
            .preview_load
            .visible_candidates
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();

        if self.preview_load.hover_seen_this_frame
            && let Some(candidate) = self.preview_load.hover_candidate.as_ref()
        {
            paths.insert(candidate.path.render());
        }

        if let Some(pending) = self.preview_load.pending_selection.as_ref() {
            paths.insert(pending.path.render());
        }

        paths
    }

    fn spawn_preview_jobs(&mut self, ctx: &egui::Context) {
        let Some(archive) = self.archive.clone() else {
            return;
        };

        let visible_paths = self
            .preview_load
            .visible_candidates
            .values()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>();
        for path in visible_paths {
            self.enqueue_preview_request(path, PreviewJobPriority::Visible);
        }

        self.preempt_preview_jobs();

        let running = self
            .preview_load
            .jobs
            .values()
            .filter(|handle| {
                handle.state == PreviewJobState::Running && !handle.cancel.is_cancelled()
            })
            .count();
        if running >= MAX_RUNNING_PREVIEW_JOBS {
            return;
        }

        let max_texture_side = ctx.input(|input| input.max_texture_side);
        let mut pending_paths = self
            .preview_load
            .jobs
            .iter()
            .filter(|(_, handle)| handle.state == PreviewJobState::Pending)
            .map(|(path, handle)| (path.clone(), handle.request.priority))
            .collect::<Vec<_>>();
        pending_paths.sort_by(|left, right| right.1.cmp(&left.1));

        let capacity = MAX_RUNNING_PREVIEW_JOBS.saturating_sub(running);
        let () = {
            #[cfg(feature = "tracy")]
            let _span = debug_span!("spawn_preview_jobs").entered();

            for (path, _) in pending_paths.into_iter().take(capacity) {
                let Some(handle) = self.preview_load.jobs.get_mut(&path) else {
                    continue;
                };
                let request = handle.request.clone();
                let cancel = handle.cancel.clone();
                handle.state = PreviewJobState::Running;

                let worker_archive = archive.clone();
                self.preview_load.join_set.spawn_blocking(move || {
                    let () = {
                        #[cfg(feature = "tracy")]
                        let _span = debug_span!("load_preview_job").entered();
                        let _ = &request;
                    };

                    let result = load_preview_result_cancellable(
                        &worker_archive,
                        &request.path,
                        &request.entry,
                        max_texture_side,
                        Some(&cancel),
                    );
                    PreviewJobResult {
                        path: request.path,
                        cancelled: cancel.is_cancelled(),
                        result,
                    }
                });
            }
        };
    }

    fn preempt_preview_jobs(&mut self) {
        let highest_pending_priority = self
            .preview_load
            .jobs
            .values()
            .filter(|handle| handle.state == PreviewJobState::Pending)
            .map(|handle| handle.request.priority)
            .max();
        let Some(highest_pending_priority) = highest_pending_priority else {
            return;
        };

        for handle in self.preview_load.jobs.values_mut() {
            if handle.state == PreviewJobState::Running
                && handle.request.priority < highest_pending_priority
            {
                handle.cancel.cancel();
            }
        }
    }

    fn cancel_all_preview_jobs(&mut self) {
        self.preview_load.pending_selection = None;
        self.preview_load.hover_candidate = None;
        self.preview_load.visible_candidates.clear();
        self.state.backup_tree_mut().clear_pending_selection();
        for handle in self.preview_load.jobs.values_mut() {
            handle.cancel.cancel();
        }
    }

    fn cancel_file_type_scan(&mut self) {
        if let Some(cancel) = self.file_types.cancel.take() {
            cancel.cancel();
        }
        self.file_types.loading = false;
        self.file_types.receiver = None;
    }

    fn cancel_backup_tree_discovery(&mut self) {
        if let Some(cancel) = self.backup_tree_discovery.cancel.take() {
            cancel.cancel();
        }
        self.backup_tree_discovery.loading = false;
        self.backup_tree_discovery.started = false;
        self.backup_tree_discovery.receiver = None;
    }

    fn cancel_decompression_jobs(&mut self) {
        for running_job in self.queue.running.values() {
            running_job.cancel.cancel();
        }
        self.queue.paused = true;
    }

    fn record_selection_history_event(&mut self) {
        let entries = self.state.backup_tree().selected_entries();
        if entries.is_empty() {
            return;
        }

        if let Some(cursor) = self.selection_history.cursor
            && self.selection_history.events.get(cursor).is_some_and(|event| event.entries == entries)
        {
            return;
        }

        if let Some(cursor) = self.selection_history.cursor {
            self.selection_history.events.truncate(cursor + 1);
        }
        self.selection_history.events.push(SelectionHistoryEvent { entries });
        self.selection_history.cursor = self.selection_history.events.len().checked_sub(1);
    }

    fn handle_history_pointer_buttons(&mut self, ctx: &egui::Context) {
        let go_back = ctx.input(|input| input.pointer.button_pressed(egui::PointerButton::Extra1));
        let go_forward = ctx.input(|input| input.pointer.button_pressed(egui::PointerButton::Extra2));
        if go_back {
            self.navigate_selection_history(-1);
        }
        if go_forward {
            self.navigate_selection_history(1);
        }
    }

    fn navigate_selection_history(&mut self, delta: isize) {
        let Some(current) = self.selection_history.cursor else {
            return;
        };
        let Some(next_index) = current.checked_add_signed(delta) else {
            return;
        };
        let Some(event) = self.selection_history.events.get(next_index).cloned() else {
            return;
        };

        self.selection_history.cursor = Some(next_index);
        self.state.backup_tree_mut().restore_selection(&event.entries);
        self.state.backup_tree_mut().clear_pending_selection();
        self.preview_load.pending_selection = None;
    }

    fn handle_random_selection_hotkey(&mut self, ctx: &egui::Context) {
        let pressed = ctx.input(|input| input.key_pressed(egui::Key::F2));
        if !pressed {
            return;
        }

        let visible_entries = visible_backup_tree_entries(self.state.backup_tree());
        if visible_entries.is_empty() {
            return;
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.subsec_nanos());
        let index = usize::try_from(now).unwrap_or(0) % visible_entries.len();
        let entry = visible_entries[index].clone();
        self.request_selection(
            ctx,
            entry.path().clone(),
            entry.entry().clone(),
            SelectionRequest {
                toggle: false,
                range: false,
            },
        );
    }

    fn sync_backup_tree_flatten_discovery(&mut self) {
        if !self.state.backup_tree().flatten_enabled() {
            self.cancel_backup_tree_discovery();
            return;
        }
        if self.backup_tree_discovery.started {
            return;
        }

        let Some(archive) = self.archive.clone() else {
            return;
        };

        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationFlag::default();
        self.backup_tree_discovery.started = true;
        self.backup_tree_discovery.loading = true;
        self.backup_tree_discovery.receiver = Some(receiver);
        self.backup_tree_discovery.cancel = Some(cancel.clone());
        thread::spawn(move || discover_backup_tree_flatten(archive, sender, cancel));
    }

    fn poll_backup_tree_discovery(&mut self) {
        let mut finished = false;
        let Some(receiver) = self.backup_tree_discovery.receiver.as_ref() else {
            return;
        };

        loop {
            match receiver.try_recv() {
                Ok(update) => match update {
                    BackupTreeDiscoveryUpdate::DirectoryLoaded { path, entries } => {
                        self.state
                            .backup_tree_mut()
                            .apply_directory_load_result(&path, Ok(entries));
                    }
                    BackupTreeDiscoveryUpdate::DirectoryFailed { path, error } => {
                        self.state
                            .backup_tree_mut()
                            .apply_directory_load_result(&path, Err(error));
                    }
                    BackupTreeDiscoveryUpdate::Finished => {
                        finished = true;
                        break;
                    }
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }

        if finished {
            self.backup_tree_discovery.loading = false;
            self.backup_tree_discovery.receiver = None;
            self.backup_tree_discovery.cancel = None;
            self.backup_tree_discovery.started = false;
        }
    }

    fn ensure_file_type_scan(&mut self) {
        if self.file_types.loading
            || self.file_types.summary.is_some()
            || self.file_types.error.is_some()
        {
            return;
        }

        let Some(archive) = self.archive.clone() else {
            return;
        };

        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationFlag::default();
        self.file_types.loading = true;
        self.file_types.receiver = Some(receiver);
        self.file_types.cancel = Some(cancel.clone());
        thread::spawn(move || scan_file_types_progressively(archive, sender, cancel));
    }

    fn poll_file_types(&mut self) {
        let mut finished = false;
        let Some(receiver) = self.file_types.receiver.as_ref() else {
            return;
        };

        loop {
            match receiver.try_recv() {
                Ok(FileTypeScanUpdate::Progress(summary)) => {
                    self.file_types.summary = Some(summary);
                    self.file_types.error = None;
                }
                Ok(FileTypeScanUpdate::Completed(summary)) => {
                    self.file_types.summary = Some(summary);
                    self.file_types.error = None;
                    finished = true;
                    break;
                }
                Ok(FileTypeScanUpdate::Failed(error)) => {
                    self.file_types.summary = None;
                    self.file_types.error = Some(error);
                    finished = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }

        if finished {
            self.file_types.loading = false;
            self.file_types.receiver = None;
            self.file_types.cancel = None;
        }
    }

    fn restore_backup_tree_view_state(&mut self) {
        let (Some(project), Some(archive)) = (self.project.as_ref(), self.archive.as_ref()) else {
            return;
        };
        self.state.backup_tree_mut().restore_persisted_view(
            archive,
            &project.config().ui_state.backup_tree_expanded_paths,
            project.config().ui_state.backup_tree_scroll_offset_px as f32,
        );
    }

    fn restore_panel_layout_state(&mut self) {
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let Some(layout) = project.config().ui_state.panel_layout.as_ref() else {
            return;
        };
        self.tree = restore_tree_from_layout(self.tree.id(), layout);
    }

    fn save_panel_layout_state(&mut self) {
        let Some(project) = self.project.as_mut() else {
            return;
        };
        let layout = capture_tree_layout(&self.tree);
        match project.set_panel_layout(layout) {
            Ok(true) => {
                self.status_message = Some("Saved panel layout".to_string());
            }
            Ok(false) => {
                self.status_message = Some("Panel layout already saved".to_string());
            }
            Err(error) => {
                self.status_message = Some(format!("Failed to save panel layout: {error}"));
            }
        }
    }

    fn reset_panel_layout_state(&mut self) {
        self.tree = create_default_tree();
        let Some(project) = self.project.as_mut() else {
            return;
        };
        match project.set_panel_layout(capture_tree_layout(&self.tree)) {
            Ok(_) => {
                self.status_message = Some("Reset panel layout".to_string());
            }
            Err(error) => {
                self.status_message = Some(format!("Failed to reset panel layout: {error}"));
            }
        }
    }

    fn persist_panel_layout_state(&mut self) {
        let Some(project) = self.project.as_mut() else {
            return;
        };
        let layout = capture_tree_layout(&self.tree);
        if let Err(error) = project.set_panel_layout(layout) {
            self.status_message = Some(format!("Failed to persist panel layout: {error}"));
        }
    }

    fn persist_backup_tree_view_state(&mut self) {
        let Some(project) = self.project.as_mut() else {
            return;
        };
        if self.archive.is_none() {
            return;
        }

        let expanded_paths = self.state.backup_tree().expanded_paths_for_persistence();
        let scroll_offset_px = self.state.backup_tree().scroll_offset_y().round().max(0.0) as u32;
        if let Err(error) = project.set_backup_tree_view_state(expanded_paths, scroll_offset_px) {
            self.status_message = Some(format!("Failed to persist tree view state: {error}"));
        }
    }

    fn reconcile_decompression_queue(&mut self) {
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let known_outputs = self.queue.running.keys().cloned().collect();
        let requests = project.missing_decompression_requests(&known_outputs);
        let pending = self.queue.projection.replace_pending(requests);
        self.status_message = Some(format!("Sync found {pending} decompression job(s)"));
    }

    fn spawn_decompression_jobs(&mut self) {
        if self.queue.paused {
            return;
        }
        let Some(archive) = self.archive.clone() else {
            return;
        };
        let limit = self.queue.concurrency_limit.max(1);
        while self.queue.running.len() < limit {
            let Some(request) = self.queue.projection.pop_front() else {
                break;
            };
            let output_path = request.output_path.clone();
            let cancel = CancellationFlag::default();
            self.queue.running.insert(
                output_path,
                RunningDecompressionJob {
                    request: request.clone(),
                    cancel: cancel.clone(),
                },
            );
            let archive = archive.clone();
            self.queue.join_set.spawn_blocking(move || {
                let result = ensure_decompressed_output_cancellable(&archive, &request, || {
                    cancel.is_cancelled()
                });
                DecompressionJobResult { request, result }
            });
        }
    }

    fn poll_decompression_results(&mut self) {
        loop {
            let Some(join_result) = self.queue.join_set.try_join_next() else {
                break;
            };
            match join_result {
                Ok(job_result) => self.handle_decompression_result(job_result),
                Err(error) => {
                    self.status_message = Some(format!("Decompression worker failed: {error}"));
                }
            }
        }
    }

    fn handle_decompression_result(&mut self, job_result: DecompressionJobResult) {
        self.queue.running.remove(&job_result.request.output_path);
        let Some(project) = self.project.as_mut() else {
            return;
        };
        let Some(source_bkpi_path) = self.active_backup_path.clone() else {
            return;
        };
        match job_result.result {
            Ok(outcome) => {
                let event = ProjectEvent::EnsureDecompressed {
                    occurred_at: chrono::Utc::now().to_rfc3339(),
                    virtual_path: outcome.virtual_path.render(),
                    indication: outcome.indication.clone(),
                    source_bkpi_path,
                    output_path: outcome.output_path.clone(),
                    bytes_copied: outcome.bytes_copied,
                };
                if let Err(error) = project.append_event(&event) {
                    self.status_message =
                        Some(format!("Failed to record decompression event: {error}"));
                } else {
                    self.status_message = Some(format!(
                        "Ensured {} for {} ({} bytes copied)",
                        outcome.output_path.display(),
                        outcome.indication,
                        outcome.bytes_copied
                    ));
                }
                self.queue.completed.push(DecompressionJobSummary {
                    virtual_path: outcome.virtual_path.render(),
                    indication: outcome.indication,
                    output_path: outcome.output_path,
                    status: DecompressionJobStatus::Completed {
                        bytes_copied: outcome.bytes_copied,
                    },
                });
            }
            Err(error) => {
                let error_text = error.to_string();
                let event = ProjectEvent::EnsureDecompressedFailed {
                    occurred_at: chrono::Utc::now().to_rfc3339(),
                    virtual_path: job_result.request.virtual_path.render(),
                    indication: job_result.request.indication.clone(),
                    source_bkpi_path,
                    output_path: job_result.request.output_path.clone(),
                    error: error_text.clone(),
                };
                if let Err(write_error) = project.append_event(&event) {
                    self.status_message = Some(format!(
                        "Failed to record decompression failure: {write_error}"
                    ));
                } else {
                    self.status_message = Some(format!("Decompression failed: {error_text}"));
                }
                self.queue.completed.push(DecompressionJobSummary {
                    virtual_path: job_result.request.virtual_path.render(),
                    indication: job_result.request.indication,
                    output_path: job_result.request.output_path,
                    status: DecompressionJobStatus::Failed { error: error_text },
                });
            }
        }
    }
}

fn scan_file_types_progressively(
    archive: BackupArchive,
    sender: mpsc::Sender<FileTypeScanUpdate>,
    cancel: CancellationFlag,
) {
    let mut counts = BTreeMap::<String, u64>::new();
    let mut total_files = 0_u64;
    let mut directories_scanned = 0_u64;
    let mut stack = vec![VirtualPath::default()];

    while let Some(path) = stack.pop() {
        if cancel.is_cancelled() {
            return;
        }

        let entries = match archive.list_directory(&path) {
            Ok(entries) => entries,
            Err(error) => {
                let _ = sender.send(FileTypeScanUpdate::Failed(format!(
                    "Failed to scan file types: {error}"
                )));
                return;
            }
        };

        for entry in entries {
            if cancel.is_cancelled() {
                return;
            }

            let child_path = path
                .resolve(&entry.name)
                .expect("directory entry names should resolve from their parent path");
            match entry.kind {
                EntryKind::Directory => stack.push(child_path),
                EntryKind::File => {
                    total_files += 1;
                    let extension = entry
                        .name
                        .rsplit_once('.')
                        .map(|(_, extension)| extension.to_ascii_lowercase())
                        .filter(|extension| !extension.is_empty())
                        .unwrap_or_else(|| "<no extension>".to_string());
                    *counts.entry(extension).or_default() += 1;
                }
            }
        }

        directories_scanned += 1;
        if directories_scanned == 1 || directories_scanned % 32 == 0 {
            let _ = sender.send(FileTypeScanUpdate::Progress(build_file_type_summary(
                total_files,
                &counts,
            )));
        }
    }

    let _ = sender.send(FileTypeScanUpdate::Completed(build_file_type_summary(
        total_files,
        &counts,
    )));
}

fn build_file_type_summary(
    total_files: u64,
    counts: &BTreeMap<String, u64>,
) -> FileTypeSummary {
    let mut rows = counts
        .iter()
        .map(|(extension, count)| FileTypeSummaryRow {
            extension: extension.clone(),
            count: *count,
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.extension.cmp(&right.extension))
    });

    FileTypeSummary { total_files, rows }
}

fn discover_backup_tree_flatten(
    archive: BackupArchive,
    sender: mpsc::Sender<BackupTreeDiscoveryUpdate>,
    cancel: CancellationFlag,
) {
    let mut stack = vec![VirtualPath::default()];

    while let Some(path) = stack.pop() {
        if cancel.is_cancelled() {
            return;
        }

        match archive.list_directory(&path) {
            Ok(entries) => {
                for entry in &entries {
                    if cancel.is_cancelled() {
                        return;
                    }

                    if entry.kind == EntryKind::Directory
                        && let Ok(child_path) = path.resolve(&entry.name)
                    {
                        stack.push(child_path);
                    }
                }
                if sender
                    .send(BackupTreeDiscoveryUpdate::DirectoryLoaded { path, entries })
                    .is_err()
                {
                    return;
                }
            }
            Err(error) => {
                if sender
                    .send(BackupTreeDiscoveryUpdate::DirectoryFailed {
                        path,
                        error: error.to_string(),
                    })
                    .is_err()
                {
                    return;
                }
            }
        }
    }

    let _ = sender.send(BackupTreeDiscoveryUpdate::Finished);
}

fn visible_backup_tree_entries(tree_state: &crate::ui::state::BackupTreeState) -> Vec<VisibleTreeEntry> {
    tree_state
        .visible_entries()
        .into_iter()
        .filter(|visible_entry| {
            !tree_state.show_only_supported_items() || is_supported_visible_entry(visible_entry)
        })
        .collect()
}

fn is_supported_visible_entry(visible_entry: &VisibleTreeEntry) -> bool {
    let entry = visible_entry.entry();
    entry.kind == EntryKind::Directory || is_previewable_image_name(&entry.name)
}

impl DecompressionQueueState {
    fn snapshot(&self) -> DecompressionQueueSnapshot {
        DecompressionQueueSnapshot {
            pending: self.projection.pending_requests(),
            running: self
                .running
                .values()
                .map(|running_job| running_job.request.clone())
                .collect(),
            completed: self
                .completed
                .iter()
                .map(DecompressionJobSummary::to_snapshot)
                .collect(),
            paused: self.paused,
            concurrency_limit: self.concurrency_limit.max(1),
        }
    }
}

impl PreviewLoadState {
    fn has_active_jobs(&self) -> bool {
        !self.jobs.is_empty()
    }

    fn warming_paths(&self) -> BTreeSet<String> {
        self.jobs
            .iter()
            .filter(|(_, handle)| {
                handle.request.priority == PreviewJobPriority::Visible
                    && !handle.cancel.is_cancelled()
            })
            .map(|(path, _)| path.clone())
            .collect()
    }
}

impl Drop for HyperBackupUiApp {
    fn drop(&mut self) {
        self.cancel_background_workers();
    }
}

impl DecompressionJobSummary {
    fn to_snapshot(&self) -> DecompressionJobSummarySnapshot {
        DecompressionJobSummarySnapshot {
            virtual_path: self.virtual_path.clone(),
            indication: self.indication.clone(),
            output_path: self.output_path.clone(),
            status: match &self.status {
                DecompressionJobStatus::Completed { bytes_copied } => {
                    format!("completed, {bytes_copied} bytes copied")
                }
                DecompressionJobStatus::Failed { error } => format!("failed: {error}"),
            },
        }
    }
}

fn draw_project_picker(ui: &mut egui::Ui, app: &mut HyperBackupUiApp) {
    ui.heading("Open annicuration project");
    ui.horizontal(|ui| {
        if ui.button("Open project folder").clicked()
            && let Some(path) = FileDialog::new().pick_folder()
        {
            app.open_project(&path);
        }
        if ui.button("Create project folder").clicked()
            && let Some(path) = FileDialog::new().pick_folder()
        {
            app.create_project(&path);
        }
    });
    ui.separator();
    ui.label("Recent projects");
    let recent_projects = app.recent_projects.recent_projects.clone();
    if recent_projects.is_empty() {
        ui.label("No recent projects yet.");
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("recent_projects_scroll")
        .show(ui, |ui| {
            for recent in recent_projects {
                if ui.button(recent.path.display().to_string()).clicked() {
                    app.open_project(&recent.path);
                }
                ui.small(format!("Last opened: {}", recent.last_opened_at));
            }
        });
}

fn draw_backup_picker(ui: &mut egui::Ui, app: &mut HyperBackupUiApp) {
    ui.heading("Open Hyper Backup source");
    if ui.button("Open .bkpi file").clicked()
        && let Some(path) = FileDialog::new()
            .add_filter("Synology Hyper Backup", &["bkpi"])
            .pick_file()
    {
        app.open_backup_for_current_project(&path);
    }
    ui.separator();
    let recent_backups = app
        .project
        .as_ref()
        .map(|project| project.config().recent_backups.clone())
        .unwrap_or_default();
    ui.label("Recent backups for this project");
    if recent_backups.is_empty() {
        ui.label("No backups opened in this project yet.");
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("recent_backups_scroll")
        .show(ui, |ui| {
            for path in recent_backups {
                if ui.button(path.display().to_string()).clicked() {
                    app.open_backup_for_current_project(&path);
                }
            }
        });
}
